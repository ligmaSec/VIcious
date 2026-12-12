//! Clean-up of a finished module before it is written: the lowering emits
//! one instruction after another as the console code names them, and
//! nothing stands between it and the driver's compiler. Every pass here is
//! exact: the module computes the same values and has the same effects for
//! every input.
//!
//! - [`DEAD`]: instructions without an effect whose result nothing reads
//!   are left out (the lowering computes every dword of every register a
//!   console instruction writes; a guarded write reads the register's old
//!   value whether anything reads the new one or not).
//! - [`FOLD`]: integer arithmetic on constants is done here, and identities
//!   (`x + 0`, `x & -1`, a select between a value and itself, a cast there
//!   and back, a join of one value) give their operand. Float arithmetic is
//!   left alone: `x + 0.0` and `x * 1.0` are not `x` for every `x`.
//! - [`REUSE`]: an instruction without an effect whose operands are those
//!   of an earlier one that every path to it has run gives that one's
//!   result (a descriptor handle made again in each block, an index clamped
//!   again, a register read as a float again).
//! - [`FACTS`]: in the blocks only one side of a branch leads to, the
//!   branch's condition is that side's constant, and so is what the
//!   condition was made of (both terms of an `and` that held, the opposite
//!   comparison). The lowering branches on a lane's condition and then
//!   guards each instruction behind the branch with the same condition.
//! - [`LOADS`]: within a block, a read of the same place as an earlier read
//!   gives that one's result while no store, atomic, barrier or other call
//!   with an effect stands between them (another thread's unsynchronised
//!   store may fall between any two reads or before both: the title's code
//!   cannot tell which).
//! - [`FIXED`]: a read of a buffer the program cannot change gives the
//!   result of the same read in a block above it (one every path to it has
//!   run), as a value without an effect does: in a program that stores to
//!   no buffer, every buffer read; in any program, the reads of the host's
//!   own tables (the lists of view slots, the views' shifts and strides).
//!   The handles and bounds made from a slot so read are then one value
//!   for [`REUSE`]. A read whose first place is inside a branch or a loop
//!   stays there. Not by the view's kind alone: a program can hold a
//!   writable view of memory its read-only views lie in (one of the whole
//!   graphics heap, where its constants are).
//!
//! Which passes run is `emit::shader_opt()` (`LARP_SHADER_OPT`), part of
//! the translation and so of the shader cache's key.

use std::collections::HashMap;

use super::{
    Attr, Bin, Cast, Const, Func, MdDef, Module, Op, Term, Ty, TypeDef, V, fnz, for_each_operand,
    pred, successors,
};
use crate::emit::shader::{ROOT_CBV_SPACE, SLOT_SHIFTS, SLOT_STRIDES, SLOT_TABLES};

/// Dead-code elimination.
pub const DEAD: u32 = 1;
/// Constants folded, identities removed.
pub const FOLD: u32 = 2;
/// One instruction for one value.
pub const REUSE: u32 = 4;
/// What a branch taken says about its condition.
pub const FACTS: u32 = 8;
/// One read for one place within a block, while nothing is stored.
pub const LOADS: u32 = 16;
/// One read for one place of a buffer the program cannot change, over the
/// blocks above it.
pub const FIXED: u32 = 64;
/// Not a pass over the module: the lowering of a first-lane read in a
/// wave64 program run as two host waves skips the exchange that asks which
/// half has a lane where every lane is in EXEC (`lower.rs`,
/// `v_readfirstlane_b32`).
pub const FIRST: u32 = 32;
/// The passes over the module.
pub const MODULE: u32 = DEAD | FOLD | REUSE | FACTS | LOADS | FIXED;
/// Every pass.
pub const ALL: u32 = MODULE | FIRST;

/// What the instructions a module writes use, of the features a shader
/// declares by flag (the validator's "flags must match usage").
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Usage {
    /// A wave or quad operation.
    pub wave_ops: bool,
    /// A 64-bit integer, as a result or an operand.
    pub int64: bool,
    /// A typed load of several components from a UAV.
    pub typed_uav_loads: bool,
    /// A handle from the view heap.
    pub heap_views: bool,
    /// A handle from the sampler heap.
    pub heap_samplers: bool,
    /// A 64-bit atomic.
    pub atomic64: bool,
    /// A native 16-bit type (half or i16), as a result or an operand.
    pub native16: bool,
}

/// What makes two instructions without an effect the same value.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Key {
    Bin(u8, V, V),
    Cast(u8, Ty, V),
    Cmp(u8, V, V),
    Select(V, V, V),
    Extract(V, u32),
    Call(u32, Vec<V>),
    Gep(Ty, V, Vec<V>),
    Load(V),
}

/// The blocks reached from the entry, each after the blocks that dominate
/// it, and each block's children in the dominator tree.
struct Tree {
    order: Vec<usize>,
    children: Vec<Vec<usize>>,
    /// Per block: the reached blocks that branch to it, once per edge.
    preds: Vec<Vec<usize>>,
}

/// The comparison that holds exactly when `p` does not (floats 0-15,
/// integers 32-41).
fn opposite(p: u8) -> u8 {
    match p {
        0..=15 => 15 - p,
        pred::EQ => pred::NE,
        pred::NE => pred::EQ,
        pred::IUGT => pred::IULE,
        pred::IULE => pred::IUGT,
        pred::IUGE => pred::IULT,
        pred::IULT => pred::IUGE,
        pred::SGT => pred::SLE,
        pred::SLE => pred::SGT,
        pred::SGE => pred::SLT,
        _ => pred::SGE,
    }
}

/// What holds in the block being walked: values that are a known bit there,
/// and comparisons (by their operands) with a known outcome.
#[derive(Default)]
struct Facts {
    bits: HashMap<V, bool>,
    compares: HashMap<(u8, V, V), bool>,
}

/// The facts a block added, to forget when its part of the tree is done.
#[derive(Default)]
struct Learned {
    bits: Vec<V>,
    compares: Vec<(u8, V, V)>,
}

fn mask(bits: u32) -> u64 {
    if bits >= 64 { !0 } else { (1 << bits) - 1 }
}

/// `x` of `bits` bits as a signed number.
fn signed(bits: u32, x: u64) -> i64 {
    if bits < 64 && x >> (bits - 1) & 1 != 0 {
        (x | !mask(bits)) as i64
    } else {
        x as i64
    }
}

/// What `v` stands for after the replacements so far.
fn resolve(repl: &[Option<V>], mut v: V) -> V {
    while let V::Inst(i) = v {
        match repl[i as usize] {
            Some(r) => v = r,
            None => break,
        }
    }
    v
}

/// Replaces every value `op` reads by `f` of it.
fn map_operands(op: &mut Op, mut f: impl FnMut(V) -> V) {
    match op {
        Op::Bin(_, a, b) | Op::Cmp(_, a, b) | Op::Store(a, b) | Op::AtomicRmw(_, a, b) => {
            *a = f(*a);
            *b = f(*b);
        }
        Op::Cast(_, v) | Op::Extract(v, _) | Op::Load(v) => *v = f(*v),
        Op::Select(a, b, c) | Op::CmpXchg(a, b, c) => {
            *a = f(*a);
            *b = f(*b);
            *c = f(*c);
        }
        Op::Call(_, args) => args.iter_mut().for_each(|a| *a = f(*a)),
        Op::Phi(inc) => inc.iter_mut().for_each(|x| x.0 = f(x.0)),
        Op::Gep(_, p, idx) => {
            *p = f(*p);
            idx.iter_mut().for_each(|i| *i = f(*i));
        }
    }
}

/// What a call does besides returning its result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Effect {
    /// Nothing, and the result depends on the arguments alone for the whole
    /// run of the shader (arithmetic, handles, inputs, constant buffers,
    /// resource sizes).
    Pure,
    /// Nothing, but the result depends on memory a store may change
    /// (buffer and texture reads).
    Reads,
    /// Nothing, but the result depends on which lanes run the instruction
    /// (wave and quad operations).
    Lanes,
    /// Stores, atomics, barriers, outputs, discards: always kept.
    Writes,
}

pub(super) fn effect(f: &Func) -> Effect {
    let name = f.name.strip_prefix("dx.op.").unwrap_or(&f.name);
    match f.attr {
        Some(Attr::ReadNone) => Effect::Pure,
        // A shader cannot write a constant buffer or resize a resource.
        Some(Attr::ReadOnly)
            if name.starts_with("cbufferLoadLegacy") || name.starts_with("getDimensions") =>
        {
            Effect::Pure
        }
        Some(Attr::ReadOnly) if name.starts_with("wave") => Effect::Lanes,
        Some(Attr::ReadOnly) => Effect::Reads,
        // Declared with the attribute of calls that have effects, and have
        // none: they read the other lanes' values.
        _ if name.starts_with("wave") || name.starts_with("quad") => Effect::Lanes,
        _ => Effect::Writes,
    }
}

impl Module {
    /// Runs the clean-up passes named in `passes` ([`ALL`]: every one).
    pub(crate) fn optimise(&mut self, passes: u32) {
        if passes & (FOLD | REUSE | FACTS | LOADS | FIXED) != 0 {
            // Values merged in one round can make two joins the same in
            // the next (a loop's registers that only go round), and a
            // branch that goes one way leaves blocks with one way in.
            for _ in 0..4 {
                let mut changed = self.merge(passes);
                if passes & FOLD != 0 {
                    changed |= self.prune();
                    changed |= self.merge_blocks();
                }
                if !changed {
                    break;
                }
            }
        }
        if passes & DEAD != 0 {
            self.drop_dead();
        }
    }

    /// Per function: what a call of it does.
    pub(super) fn effects(&self) -> Vec<Effect> {
        self.funcs.iter().map(effect).collect()
    }

    /// The blocks reached from the entry.
    pub(super) fn reached(&self) -> Vec<bool> {
        let mut seen = vec![false; self.blocks.len()];
        if self.blocks.is_empty() {
            return seen;
        }
        let mut stack = vec![0usize];
        seen[0] = true;
        while let Some(b) = stack.pop() {
            for &s in successors(self.blocks[b].term).iter() {
                if !seen[s] {
                    seen[s] = true;
                    stack.push(s);
                }
            }
        }
        seen
    }

    fn dominator_tree(&self) -> Tree {
        let n = self.blocks.len();
        let succs = |b: usize| successors(self.blocks[b].term);
        // Reverse postorder, as `write` lays the blocks out.
        let mut seen = vec![false; n];
        let mut post = Vec::new();
        let mut stack = vec![(0usize, 0usize)];
        seen[0] = true;
        while let Some(top) = stack.last_mut() {
            let (b, k) = *top;
            top.1 += 1;
            match succs(b).get(k) {
                Some(&s) if !seen[s] => {
                    seen[s] = true;
                    stack.push((s, 0));
                }
                Some(_) => {}
                None => {
                    post.push(b);
                    stack.pop();
                }
            }
        }
        post.reverse();
        let order = post;
        let mut number = vec![usize::MAX; n];
        for (k, &b) in order.iter().enumerate() {
            number[b] = k;
        }
        let mut preds = vec![Vec::new(); n];
        for &b in &order {
            for &s in succs(b).iter() {
                preds[s].push(b);
            }
        }
        // Immediate dominators (Cooper, Harvey and Kennedy's iteration).
        let mut idom = vec![usize::MAX; n];
        idom[0] = 0;
        let mut changed = true;
        while changed {
            changed = false;
            for &b in &order[1..] {
                let mut new = usize::MAX;
                for &p in &preds[b] {
                    if idom[p] == usize::MAX {
                        continue;
                    }
                    if new == usize::MAX {
                        new = p;
                        continue;
                    }
                    let (mut x, mut y) = (p, new);
                    while x != y {
                        while number[x] > number[y] {
                            x = idom[x];
                        }
                        while number[y] > number[x] {
                            y = idom[y];
                        }
                    }
                    new = x;
                }
                if idom[b] != new {
                    idom[b] = new;
                    changed = true;
                }
            }
        }
        let mut children = vec![Vec::new(); n];
        for &b in &order[1..] {
            children[idom[b]].push(b);
        }
        Tree {
            order,
            children,
            preds,
        }
    }

    /// Notes that `v` (an i1) is `holds` in the block being walked, and what
    /// follows from it for the values `v` was made of.
    fn learn(&self, v: V, holds: bool, facts: &mut Facts, learned: &mut Learned, depth: u32) {
        let V::Inst(i) = v else { return };
        if facts.bits.contains_key(&v) {
            return;
        }
        facts.bits.insert(v, holds);
        learned.bits.push(v);
        if depth == 0 {
            return;
        }
        match self.insts[i as usize].op {
            // Both terms of an `and` that holds hold; neither of an `or`
            // that does not.
            Op::Bin(Bin::And, a, b) if holds => {
                self.learn(a, true, facts, learned, depth - 1);
                self.learn(b, true, facts, learned, depth - 1);
            }
            Op::Bin(Bin::Or, a, b) if !holds => {
                self.learn(a, false, facts, learned, depth - 1);
                self.learn(b, false, facts, learned, depth - 1);
            }
            Op::Bin(Bin::Xor, a, b) => {
                let (x, k) = match (self.int_k(a), self.int_k(b)) {
                    (None, Some((1, k))) => (a, k),
                    (Some((1, k)), None) => (b, k),
                    _ => return,
                };
                self.learn(x, holds != (k != 0), facts, learned, depth - 1);
            }
            // The opposite comparison of the same operands.
            Op::Cmp(p, a, b) => {
                let key = (opposite(p), a, b);
                if let std::collections::hash_map::Entry::Vacant(e) = facts.compares.entry(key) {
                    e.insert(!holds);
                    learned.compares.push(key);
                }
            }
            _ => {}
        }
    }

    fn int_bits(&self, ty: Ty) -> Option<u32> {
        match self.types[ty.0 as usize] {
            TypeDef::Int(bits) => Some(bits),
            _ => None,
        }
    }

    /// An integer constant's width and value (the bits of that width).
    pub(super) fn int_k(&self, v: V) -> Option<(u32, u64)> {
        let V::Const(i) = v else { return None };
        let (ty, Const::Int(x)) = &self.consts[i as usize] else {
            return None;
        };
        let bits = self.int_bits(*ty)?;
        Some((bits, *x as u64 & mask(bits)))
    }

    /// The constant `x` of the integer type `ty`, kept sign-extended as
    /// [`Module::i32`] and [`Module::bool`] keep theirs.
    fn k(&mut self, ty: Ty, bits: u32, x: u64) -> V {
        self.int_const(ty, signed(bits, x & mask(bits)))
    }

    /// Whether `v` is a call to `dx.op.binary.i32(40)` (`UMin`), returning its
    /// two data operands.
    fn umin_args(&self, v: V) -> Option<(V, V)> {
        let V::Inst(i) = v else { return None };
        let Op::Call(f, args) = &self.insts[i as usize].op else {
            return None;
        };
        if args.len() == 3
            && self.funcs[*f as usize].name == "dx.op.binary.i32"
            && self.int_k(args[0]).is_some_and(|(_, op)| op == 40)
        {
            Some((args[1], args[2]))
        } else {
            None
        }
    }

    /// A provable unsigned 32-bit upper bound for `v` (at most `u32::MAX`).
    fn u32_max(&self, v: V, depth: u32) -> u32 {
        if let Some((bits, k)) = self.int_k(v) {
            return if bits <= 32 { k as u32 } else { u32::MAX };
        }
        if depth == 0 {
            return u32::MAX;
        }
        let V::Inst(i) = v else { return u32::MAX };
        let inst = &self.insts[i as usize];
        if self.int_bits(inst.ty) != Some(32) {
            return u32::MAX;
        }
        match &inst.op {
            Op::Bin(Bin::And, a, b) => {
                self.u32_max(*a, depth - 1).min(self.u32_max(*b, depth - 1))
            }
            Op::Bin(Bin::LShr, a, b) => match self.int_k(*b) {
                Some((_, k)) if k < 32 => self.u32_max(*a, depth - 1) >> k,
                _ => u32::MAX,
            },
            Op::Bin(Bin::Shl, a, b) => match self.int_k(*b) {
                Some((_, k)) if k < 32 => {
                    let m = self.u32_max(*a, depth - 1);
                    if m <= (u32::MAX >> k) {
                        m << k
                    } else {
                        u32::MAX
                    }
                }
                _ => u32::MAX,
            },
            Op::Bin(Bin::Add, a, b) => self
                .u32_max(*a, depth - 1)
                .checked_add(self.u32_max(*b, depth - 1))
                .unwrap_or(u32::MAX),
            Op::Bin(Bin::Or, a, b) => {
                let ma = self.u32_max(*a, depth - 1);
                let mb = self.u32_max(*b, depth - 1);
                let bit_ceil = |x: u32| if x == 0 { 0 } else { u32::MAX >> x.leading_zeros() };
                (bit_ceil(ma) | bit_ceil(mb)).min(ma.saturating_add(mb))
            }
            Op::Cast(Cast::ZExt, x) => match self.int_bits(self.type_of(*x)) {
                Some(b) if b < 32 => (1u32 << b) - 1,
                _ => u32::MAX,
            },
            Op::Select(_, t, f) => self.u32_max(*t, depth - 1).max(self.u32_max(*f, depth - 1)),
            _ => match self.umin_args(v) {
                Some((a, b)) => self.u32_max(a, depth - 1).min(self.u32_max(b, depth - 1)),
                None => u32::MAX,
            },
        }
    }

    /// The value instruction `i` is known to have without it, if any: a
    /// constant or an earlier value. May instead give `i` simpler operands
    /// (`changed` says so).
    fn simplify(&mut self, i: u32, float_facts: Option<&fnz::FloatFacts>, changed: &mut bool) -> Option<V> {
        let ty = self.insts[i as usize].ty;
        match &self.insts[i as usize].op {
            &Op::Bin(op, a, b) => {
                // Floats: `x + 0.0`, `x * 1.0` and the like are not `x` for
                // every `x` (a negative zero, a signalling NaN).
                let bits = self.int_bits(ty)?;
                let (ka, kb) = (self.int_k(a).map(|k| k.1), self.int_k(b).map(|k| k.1));
                let all = mask(bits);
                if let (Some(x), Some(y)) = (ka, kb) {
                    // A shift by the width or more and a division by zero
                    // have no defined result: left as they are.
                    let amount = u32::try_from(y).ok().filter(|&y| y < bits);
                    let r = match op {
                        Bin::Add => x.wrapping_add(y),
                        Bin::Sub => x.wrapping_sub(y),
                        Bin::Mul => x.wrapping_mul(y),
                        Bin::And => x & y,
                        Bin::Or => x | y,
                        Bin::Xor => x ^ y,
                        Bin::Shl => x << amount?,
                        Bin::LShr => x >> amount?,
                        Bin::AShr => (signed(bits, x) >> amount?) as u64,
                        Bin::UDiv if y != 0 => x / y,
                        Bin::URem if y != 0 => x % y,
                        _ => return None,
                    };
                    return Some(self.k(ty, bits, r));
                }
                let direct = match (op, ka, kb) {
                    (
                        Bin::Add | Bin::Sub | Bin::Or | Bin::Xor | Bin::Shl | Bin::LShr | Bin::AShr,
                        _,
                        Some(0),
                    ) => Some(a),
                    (Bin::Add | Bin::Or | Bin::Xor, Some(0), _) => Some(b),
                    (Bin::Mul | Bin::UDiv, _, Some(1)) => Some(a),
                    (Bin::Mul, Some(1), _) => Some(b),
                    (Bin::Mul | Bin::And, _, Some(0)) => Some(b),
                    (Bin::Mul | Bin::And, Some(0), _) => Some(a),
                    (Bin::And, _, Some(m)) if m == all => Some(a),
                    (Bin::And, Some(m), _) if m == all => Some(b),
                    (Bin::Or, _, Some(m)) if m == all => Some(b),
                    (Bin::Or, Some(m), _) if m == all => Some(a),
                    (Bin::And | Bin::Or, _, _) if a == b => Some(a),
                    (Bin::Xor | Bin::Sub, _, _) if a == b => Some(self.k(ty, bits, 0)),
                    _ => None,
                };
                if direct.is_some() {
                    return direct;
                }
                // Associative constant chains: `(x op c1) op c2 -> x op (c1 op c2)`.
                // Also folds `xor(xor(x, true), true) -> x` when `c1 ^ c2 == 0`.
                if matches!(op, Bin::Add | Bin::And | Bin::Or | Bin::Xor) {
                    let (inner_v, c2) = match (ka, kb) {
                        (None, Some(c2)) => (a, c2),
                        (Some(c2), None) => (b, c2),
                        _ => return None,
                    };
                    if let V::Inst(j) = inner_v
                        && let Op::Bin(op2, x1, x2) = self.insts[j as usize].op
                        && op2 == op
                    {
                        let inner_pair = match (self.int_k(x1), self.int_k(x2)) {
                            (None, Some((_, c1))) => Some((x1, c1)),
                            (Some((_, c1)), None) => Some((x2, c1)),
                            _ => None,
                        };
                        if let Some((x, c1)) = inner_pair {
                            let c = match op {
                                Bin::Add => c1.wrapping_add(c2) & all,
                                Bin::And => (c1 & c2) & all,
                                Bin::Or => (c1 | c2) & all,
                                Bin::Xor => (c1 ^ c2) & all,
                                _ => unreachable!(),
                            };
                            if matches!(op, Bin::Add | Bin::Or | Bin::Xor) && c == 0 {
                                return Some(x);
                            }
                            if op == Bin::And && c == 0 {
                                return Some(self.k(ty, bits, 0));
                            }
                            if op == Bin::And && c == all {
                                return Some(x);
                            }
                            if op == Bin::Or && c == all {
                                return Some(self.k(ty, bits, all));
                            }
                            let kc = self.k(ty, bits, c);
                            self.insts[i as usize].op = Op::Bin(op, x, kc);
                            *changed = true;
                            return None;
                        }
                    }
                } else if matches!(op, Bin::Shl | Bin::LShr)
                    && let Some(c2) = kb
                    && c2 < u64::from(bits)
                    && let V::Inst(j) = a
                    && let Op::Bin(op2, x, c1_v) = self.insts[j as usize].op
                    && op2 == op
                    && let Some((_, c1)) = self.int_k(c1_v)
                    && c1 < u64::from(bits)
                    && c1 + c2 < u64::from(bits)
                {
                    let kc = self.k(ty, bits, c1 + c2);
                    self.insts[i as usize].op = Op::Bin(op, x, kc);
                    *changed = true;
                    return None;
                }
                None
            }
            &Op::Cmp(p, a, b) if p <= pred::TRUE => {
                // Two float constants compare one way (`v_mul_legacy` asks
                // whether its constant factor is zero).
                if let (V::Const(x), V::Const(y)) = (a, b)
                    && let (Const::Float(x), Const::Float(y)) =
                        (&self.consts[x as usize].1, &self.consts[y as usize].1)
                {
                    let (x, y) = (f32::from_bits(*x), f32::from_bits(*y));
                    // Do not fold comparisons involving subnormals: under FTZ a
                    // subnormal compares equal to zero, whereas IEEE preserves it.
                    if x.is_subnormal() || y.is_subnormal() {
                        return None;
                    }
                    let unordered = x.is_nan() || y.is_nan();
                    // Bits 0-2 of a predicate: equal, greater, less; bit 3:
                    // or unordered.
                    let holds = if unordered {
                        p & 8 != 0
                    } else {
                        (p & 1 != 0 && x == y) || (p & 2 != 0 && x > y) || (p & 4 != 0 && x < y)
                    };
                    return Some(self.bool(holds));
                }
                // `OEQ(x, ±0.0)` is unconditionally false when `x` is provably
                // neither zero nor subnormal (even under FTZ).
                if p == pred::OEQ
                    && let Some(ff) = float_facts
                    && ((fnz::is_any_zero(self, b) && ff.of(self, a).no_zero())
                        || (fnz::is_any_zero(self, a) && ff.of(self, b).no_zero()))
                {
                    return Some(self.bool(false));
                }
                None
            }
            &Op::Cmp(p, a, b) => {
                if !(pred::EQ..=pred::SLE).contains(&p) {
                    return None;
                }
                let holds = |x: u64, y: u64, bits: u32| {
                    let (sx, sy) = (signed(bits, x), signed(bits, y));
                    match p {
                        pred::EQ => x == y,
                        pred::NE => x != y,
                        pred::IUGT => x > y,
                        pred::IUGE => x >= y,
                        pred::IULT => x < y,
                        pred::IULE => x <= y,
                        pred::SGT => sx > sy,
                        pred::SGE => sx >= sy,
                        pred::SLT => sx < sy,
                        _ => sx <= sy,
                    }
                };
                if let (Some((bits, x)), Some((_, y))) = (self.int_k(a), self.int_k(b)) {
                    return Some(self.bool(holds(x, y, bits)));
                }
                if a == b {
                    return Some(self.bool(holds(0, 0, 32)));
                }
                // A bit widened and tested again is the bit.
                if p == pred::NE
                    && self.int_k(b).is_some_and(|k| k.1 == 0)
                    && let V::Inst(z) = a
                    && let Op::Cast(Cast::ZExt, x) = self.insts[z as usize].op
                    && self.type_of(x) == ty
                {
                    return Some(x);
                }
                None
            }
            &Op::Select(mut c, mut t, mut f) => {
                if let Some((_, c)) = self.int_k(c) {
                    return Some(if c != 0 { t } else { f });
                }
                let mut inner = false;
                // `select(xor(c, true), t, f) -> select(c, f, t)`.
                if let V::Inst(x) = c
                    && let Op::Bin(Bin::Xor, a, b) = self.insts[x as usize].op
                {
                    let inner_c = match (self.int_k(a), self.int_k(b)) {
                        (None, Some((1, 1))) => Some(a),
                        (Some((1, 1)), None) => Some(b),
                        _ => None,
                    };
                    if let Some(ic) = inner_c {
                        c = ic;
                        std::mem::swap(&mut t, &mut f);
                        inner = true;
                    }
                }
                // Under the same condition an inner select is one of its
                // operands (two guarded writes of one register in a row).
                while let V::Inst(x) = t
                    && let Op::Select(c2, t2, _) = self.insts[x as usize].op
                    && c2 == c
                {
                    (t, inner) = (t2, true);
                }
                while let V::Inst(x) = f
                    && let Op::Select(c2, _, f2) = self.insts[x as usize].op
                    && c2 == c
                {
                    (f, inner) = (f2, true);
                }
                if t == f {
                    return Some(t);
                }
                if let Some(ff) = float_facts
                    && let Some(folded) = fnz::fold_finite_non_neg_legacy_mul(self, ff, c, t, f)
                {
                    return Some(folded);
                }
                if self.int_bits(ty) == Some(1) {
                    if self.int_k(t).is_some_and(|k| k.1 == 1)
                        && self.int_k(f).is_some_and(|k| k.1 == 0)
                    {
                        return Some(c);
                    }
                    // `select(c, false, true) -> xor(c, true)`.
                    if self.int_k(t).is_some_and(|k| k.1 == 0)
                        && self.int_k(f).is_some_and(|k| k.1 == 1)
                    {
                        let one = self.bool(true);
                        self.insts[i as usize].op = Op::Bin(Bin::Xor, c, one);
                        *changed = true;
                        return None;
                    }
                }
                if inner {
                    self.insts[i as usize].op = Op::Select(c, t, f);
                    *changed = true;
                }
                None
            }
            &Op::Cast(op, x) => {
                let from = self.type_of(x);
                let through = match x {
                    V::Inst(y) => match self.insts[y as usize].op {
                        Op::Cast(op2, z) => Some((op2, z)),
                        _ => None,
                    },
                    _ => None,
                };
                match op {
                    Cast::Bitcast => {
                        if from == ty {
                            return Some(x);
                        }
                        // There and back: the bits are the same.
                        if let Some((Cast::Bitcast, z)) = through
                            && self.type_of(z) == ty
                        {
                            return Some(z);
                        }
                        let V::Const(c) = x else { return None };
                        let to_float = matches!(self.types[ty.0 as usize], TypeDef::Float);
                        match self.consts[c as usize].1 {
                            Const::Int(bits) if to_float && self.int_bits(from) == Some(32) => {
                                Some(self.f32(bits as u32))
                            }
                            Const::Float(bits) if self.int_bits(ty) == Some(32) => {
                                Some(self.int_const(ty, i64::from(bits as i32)))
                            }
                            _ => None,
                        }
                    }
                    Cast::ZExt | Cast::SExt | Cast::Trunc => {
                        let to = self.int_bits(ty)?;
                        if let Some((bits, k)) = self.int_k(x) {
                            let k = if op == Cast::SExt {
                                signed(bits, k) as u64
                            } else {
                                k
                            };
                            return Some(self.k(ty, to, k));
                        }
                        // Widened and narrowed again.
                        if op == Cast::Trunc
                            && let Some((Cast::ZExt | Cast::SExt, z)) = through
                            && self.type_of(z) == ty
                        {
                            return Some(z);
                        }
                        None
                    }
                    _ => None,
                }
            }
            Op::Call(f, args)
                if args.len() == 3
                    && self.funcs[*f as usize].name == "dx.op.binary.i32"
                    && self.int_bits(ty) == Some(32) =>
            {
                let (f, op_v, a, b) = (*f, args[0], args[1], args[2]);
                if !self.int_k(op_v).is_some_and(|(_, op)| op == 40) {
                    return None;
                }
                if a == b {
                    return Some(a);
                }
                let (ka, kb) = (self.int_k(a).map(|k| k.1), self.int_k(b).map(|k| k.1));
                if let (Some(x), Some(y)) = (ka, kb) {
                    return Some(self.k(ty, 32, x.min(y)));
                }
                let (x, c) = match (ka, kb) {
                    (None, Some(c)) => (a, c),
                    (Some(c), None) => (b, c),
                    _ => return None,
                };
                if c == 0 {
                    return Some(self.k(ty, 32, 0));
                }
                if c == u64::from(u32::MAX) {
                    return Some(x);
                }
                // Nested `UMin(UMin(y, c1), c) -> UMin(y, min(c1, c))`.
                if let Some((a2, b2)) = self.umin_args(x) {
                    let inner_pair = match (self.int_k(a2), self.int_k(b2)) {
                        (None, Some((_, c1))) => Some((a2, c1)),
                        (Some((_, c1)), None) => Some((b2, c1)),
                        _ => None,
                    };
                    if let Some((y, c1)) = inner_pair {
                        if c1 <= c {
                            return Some(x);
                        }
                        if u64::from(self.u32_max(y, 6)) <= c {
                            return Some(y);
                        }
                        let kc = self.k(ty, 32, c);
                        self.insts[i as usize].op = Op::Call(f, vec![op_v, y, kc]);
                        *changed = true;
                        return None;
                    }
                }
                // Known-upper-bound elimination: `x <= c` implies `UMin(x, c) == x`.
                if u64::from(self.u32_max(x, 6)) <= c {
                    return Some(x);
                }
                None
            }
            _ => None,
        }
    }

    /// What kind of instruction `i` is for merging.
    fn class(&self, effects: &[Effect], i: u32) -> Effect {
        match &self.insts[i as usize].op {
            Op::Bin(..)
            | Op::Cast(..)
            | Op::Cmp(..)
            | Op::Select(..)
            | Op::Extract(..)
            | Op::Gep(..) => Effect::Pure,
            Op::Load(p) => {
                // A constant table reads the same whatever is stored.
                let base = match *p {
                    V::Inst(g) => match &self.insts[g as usize].op {
                        Op::Gep(_, base, _) => *base,
                        _ => *p,
                    },
                    _ => *p,
                };
                match base {
                    V::Global(g) if self.globals[g as usize].init.is_some() => Effect::Pure,
                    _ => Effect::Reads,
                }
            }
            Op::Store(..) | Op::AtomicRmw(..) | Op::CmpXchg(..) => Effect::Writes,
            Op::Phi(_) => Effect::Lanes,
            Op::Call(f, _) => effects[*f as usize],
        }
    }

    /// Whether the program holds a store to a buffer or an atomic (texture
    /// stores change no buffer).
    fn stores_to_buffers(&self) -> bool {
        self.blocks.iter().flat_map(|blk| &blk.body).any(|&i| {
            let Op::Call(f, _) = &self.insts[i as usize].op else {
                return false;
            };
            let name = self.funcs[*f as usize].name.as_str();
            let name = name.strip_prefix("dx.op.").unwrap_or(name);
            name.starts_with("bufferStore") || name.starts_with("rawBufferStore") || name.starts_with("atomic")
        })
    }

    /// [`FIXED`]: whether `i` reads a buffer the program cannot change:
    /// any buffer read where the program stores to none (`every`), else a
    /// read of one of the host's own tables, which no view of the title's
    /// lies in.
    fn fixed_read(&self, i: u32, every: bool) -> bool {
        let call = |v: V, name: &str| -> Option<&[V]> {
            let V::Inst(a) = v else { return None };
            let Op::Call(f, args) = &self.insts[a as usize].op else {
                return None;
            };
            (self.funcs[*f as usize].name == name).then_some(&args[..])
        };
        let Op::Call(f, args) = &self.insts[i as usize].op else {
            return false;
        };
        let name = self.funcs[*f as usize].name.as_str();
        let name = name.strip_prefix("dx.op.").unwrap_or(name);
        if !(name.starts_with("rawBufferLoad") || name.starts_with("bufferLoad")) {
            return false;
        }
        if every {
            return true;
        }
        // The handle's binding: (first, last, space, class), class 0 an SRV.
        let binding = || -> Option<bool> {
            let annotated = call(*args.get(1)?, "dx.op.annotateHandle")?;
            let made = call(*annotated.get(1)?, "dx.op.createHandleFromBinding")?;
            let V::Const(bind) = *made.get(1)? else {
                return None;
            };
            let Const::Aggregate(fields) = &self.consts[bind as usize].1 else {
                return None;
            };
            let field = |n: usize| match self.consts[*fields.get(n)? as usize].1 {
                Const::Int(x) => Some(x as u64 & 0xffff_ffff),
                _ => None,
            };
            let tables = [SLOT_TABLES, SLOT_SHIFTS, SLOT_STRIDES].map(u64::from);
            Some(tables.contains(&field(0)?) && field(2)? == u64::from(ROOT_CBV_SPACE) && field(3)? == 0)
        };
        binding().unwrap_or(false)
    }

    fn key(&self, i: u32) -> Option<Key> {
        let inst = &self.insts[i as usize];
        Some(match &inst.op {
            Op::Bin(op, a, b) => {
                // Integer sums, products and bit operations whichever way
                // round; float ones as written (which NaN an operation of
                // two NaNs gives is the hardware's choice by operand).
                let commutes = matches!(op, Bin::Add | Bin::Mul | Bin::And | Bin::Or | Bin::Xor)
                    && self.int_bits(inst.ty).is_some();
                let (a, b) = if commutes && b < a {
                    (*b, *a)
                } else {
                    (*a, *b)
                };
                Key::Bin(*op as u8, a, b)
            }
            Op::Cast(op, v) => Key::Cast(*op as u8, inst.ty, *v),
            Op::Cmp(p, a, b) => Key::Cmp(*p, *a, *b),
            Op::Select(c, t, f) => Key::Select(*c, *t, *f),
            Op::Extract(a, n) => Key::Extract(*a, *n),
            Op::Call(f, args) => Key::Call(*f, args.clone()),
            Op::Gep(ty, p, idx) => Key::Gep(*ty, *p, idx.clone()),
            Op::Load(p) => Key::Load(*p),
            _ => return None,
        })
    }

    /// [`FOLD`], [`REUSE`], [`FACTS`], [`LOADS`] and [`FIXED`]: one walk over the
    /// dominator tree. Returns whether anything changed.
    fn merge(&mut self, passes: u32) -> bool {
        if self.blocks.is_empty() {
            return false;
        }
        let effects = self.effects();
        let tree = self.dominator_tree();
        let fixed = (passes & FIXED != 0).then(|| !self.stores_to_buffers());
        let float_facts = (passes & FOLD != 0).then(|| fnz::analyze(self, &tree.order));
        let mut repl: Vec<Option<V>> = vec![None; self.insts.len()];
        let mut changed = false;
        // Joins of one value: until none is left (one gone can leave
        // another with one value).
        if passes & FOLD != 0 {
            let mut again = true;
            while again {
                again = false;
                for &b in &tree.order {
                    for &p in &self.blocks[b].phis {
                        if repl[p as usize].is_some() {
                            continue;
                        }
                        let Op::Phi(incoming) = &self.insts[p as usize].op else {
                            continue;
                        };
                        let mut one = None;
                        let mut same = true;
                        for &(v, _) in incoming {
                            let v = resolve(&repl, v);
                            if v == V::Inst(p) {
                                continue;
                            }
                            match one {
                                None => one = Some(v),
                                Some(o) if o == v => {}
                                Some(_) => same = false,
                            }
                        }
                        if let (true, Some(v)) = (same, one) {
                            repl[p as usize] = Some(v);
                            again = true;
                            changed = true;
                        }
                    }
                }
            }
        }
        // The values every path to the block being walked has computed
        // (those of the blocks above it in the tree, and its own so far).
        let mut known: HashMap<Key, V> = HashMap::new();
        // The reads of the block being walked since its last store.
        let mut read: HashMap<Key, V> = HashMap::new();
        let mut facts = Facts::default();
        let (yes, no) = (self.bool(true), self.bool(false));
        enum Step {
            Enter(usize),
            Leave(Vec<Key>, Learned),
        }
        let mut steps = vec![Step::Enter(0)];
        while let Some(step) = steps.pop() {
            let b = match step {
                Step::Enter(b) => b,
                Step::Leave(keys, learned) => {
                    for k in keys {
                        known.remove(&k);
                    }
                    for v in learned.bits {
                        facts.bits.remove(&v);
                    }
                    for k in learned.compares {
                        facts.compares.remove(&k);
                    }
                    continue;
                }
            };
            let mut added = Vec::new();
            // Reached from one block alone, by one side of its branch: the
            // condition is that side's, here and in every block below.
            let mut learned = Learned::default();
            if passes & FACTS != 0
                && let [p] = tree.preds[b][..]
                && let Some(Term::CondBr(c, t, f)) = self.blocks[p].term
                && t != f
            {
                self.learn(resolve(&repl, c), b == t, &mut facts, &mut learned, 8);
            }
            let known_bit = |facts: &Facts, v: V| match facts.bits.get(&v) {
                Some(true) => yes,
                Some(false) => no,
                None => v,
            };
            read.clear();
            // Two joins of the same values from the same blocks are one.
            if passes & REUSE != 0 && self.blocks[b].phis.len() > 1 {
                let mut joins: HashMap<Vec<(usize, V)>, V> = HashMap::new();
                for &p in &self.blocks[b].phis {
                    if repl[p as usize].is_some() {
                        continue;
                    }
                    let ty = self.insts[p as usize].ty;
                    let Op::Phi(incoming) = &self.insts[p as usize].op else {
                        continue;
                    };
                    let mut key: Vec<(usize, V)> = incoming
                        .iter()
                        .map(|&(v, from)| (from, resolve(&repl, v)))
                        .collect();
                    key.sort();
                    // The type too: an undefined value of one type is not
                    // that of another.
                    key.push((ty.0 as usize, V::Global(u32::MAX)));
                    match joins.get(&key) {
                        Some(&first) => {
                            repl[p as usize] = Some(first);
                            changed = true;
                        }
                        None => {
                            joins.insert(key, V::Inst(p));
                        }
                    }
                }
            }
            let body = std::mem::take(&mut self.blocks[b].body);
            let mut kept = Vec::with_capacity(body.len());
            for i in body {
                map_operands(&mut self.insts[i as usize].op, |v| {
                    let v = resolve(&repl, v);
                    let bit = known_bit(&facts, v);
                    changed |= bit != v;
                    bit
                });
                if let Op::Cmp(p, x, y) = self.insts[i as usize].op
                    && let Some(&holds) = facts.compares.get(&(p, x, y))
                {
                    repl[i as usize] = Some(if holds { yes } else { no });
                    changed = true;
                    continue;
                }
                if passes & FOLD != 0
                    && let Some(v) = self.simplify(i, float_facts.as_ref(), &mut changed)
                {
                    repl[i as usize] = Some(v);
                    changed = true;
                    continue;
                }
                let class = self.class(&effects, i);
                let unchanging = match class {
                    Effect::Pure => passes & REUSE != 0,
                    Effect::Reads => fixed.is_some_and(|every| self.fixed_read(i, every)),
                    _ => false,
                };
                if unchanging && let Some(key) = self.key(i) {
                    if let Some(&first) = known.get(&key) {
                        repl[i as usize] = Some(first);
                        changed = true;
                        continue;
                    }
                    known.insert(key.clone(), V::Inst(i));
                    added.push(key);
                }
                // Reads of memory, and wave operations (the same lanes run
                // the whole block): the block's own earlier one.
                if passes & LOADS != 0
                    && matches!(class, Effect::Reads | Effect::Lanes)
                    && let Some(key) = self.key(i)
                {
                    if let Some(&first) = read.get(&key) {
                        repl[i as usize] = Some(first);
                        changed = true;
                        continue;
                    }
                    read.insert(key, V::Inst(i));
                }
                if class == Effect::Writes {
                    read.clear();
                }
                kept.push(i);
            }
            self.blocks[b].body = kept;
            if let Some(Term::CondBr(c, t, f)) = self.blocks[b].term {
                let c = known_bit(&facts, resolve(&repl, c));
                self.blocks[b].term = Some(Term::CondBr(c, t, f));
            }
            steps.push(Step::Leave(added, learned));
            for &c in tree.children[b].iter().rev() {
                steps.push(Step::Enter(c));
            }
        }
        if !changed {
            return false;
        }
        // Everything that read a replaced value reads its replacement
        // (joins read values from blocks walked after them).
        for blk in &mut self.blocks {
            blk.phis.retain(|&p| repl[p as usize].is_none());
            if let Some(Term::CondBr(c, t, f)) = blk.term {
                blk.term = Some(Term::CondBr(resolve(&repl, c), t, f));
            }
        }
        let (blocks, insts) = (&self.blocks, &mut self.insts);
        for blk in blocks {
            for &i in blk.phis.iter().chain(&blk.body) {
                map_operands(&mut insts[i as usize].op, |v| resolve(&repl, v));
            }
        }
        true
    }

    /// [`FOLD`]: a branch on a constant goes one way. The side not taken
    /// loses the branching block's values at its joins, and so do the joins
    /// of blocks that nothing reaches any more. Returns whether a branch
    /// changed.
    fn prune(&mut self) -> bool {
        let mut changed = false;
        for b in 0..self.blocks.len() {
            let Some(Term::CondBr(c, t, f)) = self.blocks[b].term else {
                continue;
            };
            // Both sides one block: two edges into it, left as they are.
            if t == f {
                continue;
            }
            let Some((_, k)) = self.int_k(c) else {
                continue;
            };
            let (taken, not) = if k != 0 { (t, f) } else { (f, t) };
            self.blocks[b].term = Some(Term::Br(taken));
            changed = true;
            for n in 0..self.blocks[not].phis.len() {
                let p = self.blocks[not].phis[n];
                if let Op::Phi(incoming) = &mut self.insts[p as usize].op {
                    incoming.retain(|&(_, from)| from != b);
                }
            }
        }
        if !changed {
            return false;
        }
        let reached = self.reached();
        let (blocks, insts) = (&self.blocks, &mut self.insts);
        for (_, blk) in blocks.iter().enumerate().filter(|(b, _)| reached[*b]) {
            for &p in &blk.phis {
                if let Op::Phi(incoming) = &mut insts[p as usize].op {
                    incoming.retain(|&(_, from)| reached[from]);
                }
            }
        }
        true
    }

    /// [`FOLD`]: merges trivial single-predecessor `A -> Br(B)` chains into `A`,
    /// folding any single-edge PHIs in `B` and rewriting successor PHI incoming
    /// block references from `B` to `A`.
    fn merge_blocks(&mut self) -> bool {
        let n = self.blocks.len();
        if n < 2 {
            return false;
        }
        let reached = self.reached();
        let mut pred_count = vec![0usize; n];
        for (b, blk) in self.blocks.iter().enumerate() {
            if !reached[b] {
                continue;
            }
            for &s in successors(blk.term).iter() {
                pred_count[s] += 1;
            }
        }
        let mut dead = vec![false; n];
        let mut repl: Vec<Option<V>> = vec![None; self.insts.len()];
        let mut any_repl = false;
        let mut changed = false;

        for b in 0..n {
            if !reached[b] || dead[b] {
                continue;
            }
            while let Some(Term::Br(next)) = self.blocks[b].term {
                if next == b || next == 0 || dead[next] || pred_count[next] != 1 {
                    break;
                }
                // Verify any PHIs in `next` have a unique value from `b`.
                let mut phi_vals = Vec::with_capacity(self.blocks[next].phis.len());
                let mut phis_ok = true;
                for &p in &self.blocks[next].phis {
                    let Op::Phi(incoming) = &self.insts[p as usize].op else {
                        phis_ok = false;
                        break;
                    };
                    let mut found = None;
                    for &(v, from) in incoming {
                        if from == b {
                            if found.is_some() {
                                phis_ok = false;
                                break;
                            }
                            found = Some(v);
                        }
                    }
                    match found {
                        Some(v) if v != V::Inst(p) => phi_vals.push((p, v)),
                        _ => {
                            phis_ok = false;
                            break;
                        }
                    }
                }
                if !phis_ok {
                    break;
                }
                for (p, v) in phi_vals {
                    repl[p as usize] = Some(v);
                    any_repl = true;
                }
                self.blocks[next].phis.clear();
                let mut next_body = std::mem::take(&mut self.blocks[next].body);
                self.blocks[b].body.append(&mut next_body);
                let next_term = self.blocks[next].term.take();
                self.blocks[b].term = next_term;
                dead[next] = true;
                changed = true;

                // Rewrite successor PHIs that named `next` to now name `b`.
                let succs = successors(next_term);
                for (idx, &s) in succs.iter().enumerate() {
                    if idx > 0 && succs[..idx].contains(&s) {
                        continue;
                    }
                    for k in 0..self.blocks[s].phis.len() {
                        let p = self.blocks[s].phis[k];
                        if let Op::Phi(incoming) = &mut self.insts[p as usize].op {
                            for (_, from) in incoming.iter_mut() {
                                if *from == next {
                                    *from = b;
                                }
                            }
                        }
                    }
                }
            }
        }
        if any_repl {
            for blk in &mut self.blocks {
                blk.phis.retain(|&p| repl[p as usize].is_none());
                if let Some(Term::CondBr(c, t, f)) = blk.term {
                    blk.term = Some(Term::CondBr(resolve(&repl, c), t, f));
                }
            }
            let (blocks, insts) = (&self.blocks, &mut self.insts);
            for blk in blocks {
                for &i in blk.phis.iter().chain(&blk.body) {
                    map_operands(&mut insts[i as usize].op, |v| resolve(&repl, v));
                }
            }
        }
        changed
    }

    /// Whether instruction `i` must stay whatever reads it.
    fn has_effect(&self, effects: &[Effect], i: u32) -> bool {
        match &self.insts[i as usize].op {
            Op::Store(..) | Op::AtomicRmw(..) | Op::CmpXchg(..) => true,
            Op::Call(f, _) => effects[*f as usize] == Effect::Writes,
            _ => false,
        }
    }

    /// [`DEAD`]: keeps the instructions with an effect, the branch
    /// conditions, and what they read, transitively; the rest leave their
    /// blocks. Blocks no branch reaches are emptied (they are not written).
    fn drop_dead(&mut self) {
        let effects = self.effects();
        let reached = self.reached();
        let mut live = vec![false; self.insts.len()];
        let mut work: Vec<u32> = Vec::new();
        let mark = |live: &mut [bool], work: &mut Vec<u32>, v: V| {
            if let V::Inst(i) = v
                && !live[i as usize]
            {
                live[i as usize] = true;
                work.push(i);
            }
        };
        for (b, blk) in self.blocks.iter().enumerate() {
            if !reached[b] {
                continue;
            }
            for &i in &blk.body {
                if self.has_effect(&effects, i) {
                    mark(&mut live, &mut work, V::Inst(i));
                }
            }
            if let Some(Term::CondBr(c, ..)) = blk.term {
                mark(&mut live, &mut work, c);
            }
        }
        while let Some(i) = work.pop() {
            for_each_operand(&self.insts[i as usize].op, |v| {
                mark(&mut live, &mut work, v)
            });
        }
        for (b, blk) in self.blocks.iter_mut().enumerate() {
            if reached[b] {
                blk.body.retain(|&i| live[i as usize]);
                blk.phis.retain(|&i| live[i as usize]);
            } else {
                blk.body.clear();
                blk.phis.clear();
            }
        }
        self.drop_unused_functions();
        self.drop_unused_tables();
    }

    /// See [`Usage`]: over the blocks reached from the entry.
    pub(crate) fn usage(&self) -> Usage {
        let mut u = Usage::default();
        let reached = self.reached();
        let wide = |ty: Ty| self.types[ty.0 as usize] == TypeDef::Int(64);
        let narrow = |ty: Ty| matches!(self.types[ty.0 as usize], TypeDef::Half | TypeDef::Int(16));
        // The first field of a handle's annotation: its kind, with the UAV
        // bit; the second: the component type and count.
        let annotation = |h: V| -> Option<(i64, i64)> {
            let V::Inst(a) = h else { return None };
            let Op::Call(f, args) = &self.insts[a as usize].op else {
                return None;
            };
            if self.funcs[*f as usize].name != "dx.op.annotateHandle" {
                return None;
            }
            let V::Const(props) = *args.get(2)? else {
                return None;
            };
            let Const::Aggregate(fields) = &self.consts[props as usize].1 else {
                return None;
            };
            match (
                &self.consts[fields[0] as usize].1,
                &self.consts[fields[1] as usize].1,
            ) {
                (Const::Int(kind), Const::Int(components)) => Some((*kind, *components)),
                _ => None,
            }
        };
        for (_, blk) in self.blocks.iter().enumerate().filter(|(b, _)| reached[*b]) {
            for &i in blk.phis.iter().chain(&blk.body) {
                let inst = &self.insts[i as usize];
                u.int64 |= wide(inst.ty);
                for_each_operand(&inst.op, |v| u.int64 |= wide(self.type_of(v)));
                u.native16 |= narrow(inst.ty);
                for_each_operand(&inst.op, |v| u.native16 |= narrow(self.type_of(v)));
                let Op::Call(f, args) = &inst.op else {
                    continue;
                };
                let name = self.funcs[*f as usize].name.as_str();
                let name = name.strip_prefix("dx.op.").unwrap_or(name);
                if name.starts_with("wave") || name.starts_with("quad") {
                    u.wave_ops = true;
                } else if name == "createHandleFromHeap" {
                    match args.get(2).and_then(|&s| self.int_k(s)) {
                        Some((_, 0)) => u.heap_views = true,
                        _ => u.heap_samplers = true,
                    }
                } else if name.starts_with("atomic") && name.ends_with(".i64") {
                    u.atomic64 = true;
                } else if name.starts_with("textureLoad") || name.starts_with("bufferLoad") {
                    u.typed_uav_loads |= args.get(1).and_then(|&h| annotation(h)).is_none_or(
                        |(kind, components)| kind & 0x1000 != 0 && components >> 8 & 0xff > 1,
                    );
                }
            }
        }
        u
    }

    /// A constant table no remaining load reads leaves the module (the
    /// validator refuses an internal declaration nothing uses). Shared
    /// memory stays declared whether it is read or not.
    fn drop_unused_tables(&mut self) {
        let mut used: Vec<bool> = self.globals.iter().map(|g| g.init.is_none()).collect();
        if used.iter().all(|&u| u) {
            return;
        }
        for blk in &self.blocks {
            for &i in blk.phis.iter().chain(&blk.body) {
                for_each_operand(&self.insts[i as usize].op, |v| {
                    if let V::Global(g) = v {
                        used[g as usize] = true;
                    }
                });
            }
        }
        for md in &self.mds {
            if let MdDef::Value(_, V::Global(g)) = md {
                used[*g as usize] = true;
            }
        }
        if used.iter().all(|&u| u) {
            return;
        }
        let mut new = vec![u32::MAX; used.len()];
        for (next, (old, _)) in used.iter().enumerate().filter(|u| *u.1).enumerate() {
            new[old] = next as u32;
        }
        let mut old = 0;
        self.globals.retain(|_| {
            old += 1;
            used[old - 1]
        });
        let renumber = |v: V| match v {
            V::Global(g) if used[g as usize] => V::Global(new[g as usize]),
            v => v,
        };
        for inst in &mut self.insts {
            map_operands(&mut inst.op, renumber);
        }
        for md in &mut self.mds {
            if let MdDef::Value(_, v) = md {
                *v = renumber(*v);
            }
        }
    }

    /// Declarations no remaining call names leave the module (the validator
    /// refuses an external function nothing uses); the others keep their
    /// order, so `main` stays function 0.
    fn drop_unused_functions(&mut self) {
        let mut used: Vec<bool> = self.funcs.iter().map(|f| f.body).collect();
        for blk in &self.blocks {
            for &i in blk.phis.iter().chain(&blk.body) {
                if let Op::Call(f, _) = self.insts[i as usize].op {
                    used[f as usize] = true;
                }
            }
        }
        for md in &self.mds {
            if let MdDef::Value(_, V::Func(f)) = md {
                used[*f as usize] = true;
            }
        }
        if used.iter().all(|&u| u) {
            return;
        }
        let mut new = vec![u32::MAX; used.len()];
        for (next, (old, _)) in used.iter().enumerate().filter(|u| *u.1).enumerate() {
            new[old] = next as u32;
        }
        let mut old = 0;
        self.funcs.retain(|_| {
            old += 1;
            used[old - 1]
        });
        self.func_ids = self
            .funcs
            .iter()
            .enumerate()
            .map(|(i, f)| (f.name.clone(), i as u32))
            .collect();
        // Instructions that left their block keep a stale number: nothing
        // reads them again.
        for inst in &mut self.insts {
            if let Op::Call(f, _) = &mut inst.op
                && used[*f as usize]
            {
                *f = new[*f as usize];
            }
        }
        for md in &mut self.mds {
            if let MdDef::Value(_, V::Func(f)) = md {
                *f = new[*f as usize];
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new_mod() -> (Module, usize, Ty, Ty, V, V) {
        let mut m = Module::default();
        let void = m.void();
        let i32t = m.int(32);
        let i1t = m.int(1);
        let main_ty = m.func_ty(void, vec![]);
        m.function("main", main_ty, None, true);
        let entry = m.new_block();
        let g = m.global("mem", i32t, 3);
        let sink_ty = m.func_ty(void, vec![i32t]);
        let sink = m.function("dx.op.storeOutput.i32", sink_ty, None, false);
        (m, entry, i32t, i1t, g, sink)
    }

    fn umin_fn(m: &mut Module, i32t: Ty) -> V {
        let ty = m.func_ty(i32t, vec![i32t, i32t, i32t]);
        m.function("dx.op.binary.i32", ty, Some(Attr::ReadNone), false)
    }

    fn umin(m: &mut Module, b: usize, f: V, a: V, bb: V) -> V {
        let op = m.i32(40);
        m.call(b, f, vec![op, a, bb])
    }

    fn sink_val(m: &mut Module, b: usize, sink: V, v: V) {
        m.call(b, sink, vec![v]);
    }

    fn sink_arg(m: &Module, b: usize, idx: usize) -> V {
        let mut n = 0;
        for &i in &m.blocks[b].body {
            if let Op::Call(f, args) = &m.insts[i as usize].op
                && m.funcs[*f as usize].name == "dx.op.storeOutput.i32"
            {
                if n == idx {
                    return args[0];
                }
                n += 1;
            }
        }
        panic!("missing sink {idx}");
    }

    #[test]
    fn umin_const_nested_and_known_bounds() {
        let (mut m, b, i32t, _, g, sink) = new_mod();
        let f = umin_fn(&mut m, i32t);
        let x = m.load(b, g);

        // 1. Constant folding: UMin(200, 100) -> 100; UMin(0x8000_0000, 5) -> 5 (unsigned!)
        let k200 = m.i32(200);
        let k100 = m.i32(100);
        let c1 = umin(&mut m, b, f, k200, k100);
        let khi = m.i32(0x8000_0000);
        let k5 = m.i32(5);
        let c2 = umin(&mut m, b, f, khi, k5);

        // 2. Nested: UMin(UMin(x, 999_000), 1_000_000) -> UMin(x, 999_000)
        //            UMin(UMin(x, 1_000_000), 500) -> UMin(x, 500)
        let k999k = m.i32(999_000);
        let k1m = m.i32(1_000_000);
        let k500 = m.i32(500);
        let inner1 = umin(&mut m, b, f, x, k999k);
        let nested1 = umin(&mut m, b, f, inner1, k1m);
        let inner2 = umin(&mut m, b, f, x, k1m);
        let nested2 = umin(&mut m, b, f, inner2, k500);

        // 3. Known upper bound: ((x >> 5) << 2) <= 0x1fff_fffc < 0x7fff_ffc0 -> eliminated!
        let k2 = m.i32(2);
        let k7ff = m.i32(0x7fff_ffc0);
        let shr5 = m.bin(b, Bin::LShr, x, k5);
        let shl2 = m.bin(b, Bin::Shl, shr5, k2);
        let bound_ok = umin(&mut m, b, f, shl2, k7ff);

        // 4. Shl overflow case: ((x >> 1) << 2) may exceed 0x7fff_ffc0 -> NOT eliminated!
        let k1 = m.i32(1);
        let shr1 = m.bin(b, Bin::LShr, x, k1);
        let shl2_ovf = m.bin(b, Bin::Shl, shr1, k2);
        let bound_ovf = umin(&mut m, b, f, shl2_ovf, k7ff);

        // 5. Or upper bound edge case:
        let k30 = m.i32(30);
        let s30 = m.bin(b, Bin::LShr, x, k30);
        let m4 = m.i32(4);
        let a4 = m.bin(b, Bin::And, x, m4);
        let or_val = m.bin(b, Bin::Or, s30, a4); // max <= 7
        let k6 = m.i32(6);
        let k7 = m.i32(7);
        let or_kept = umin(&mut m, b, f, or_val, k6);
        let or_elim = umin(&mut m, b, f, or_val, k7);

        for v in [c1, c2, nested1, nested2, bound_ok, bound_ovf, or_kept, or_elim] {
            sink_val(&mut m, b, sink, v);
        }
        m.terminate(b, Term::Ret);
        m.optimise(MODULE);

        assert_eq!(m.int_k(sink_arg(&m, b, 0)), Some((32, 100)));
        assert_eq!(m.int_k(sink_arg(&m, b, 1)), Some((32, 5)));
        // nested1 -> UMin(x, 999_000)
        assert_eq!(m.umin_args(sink_arg(&m, b, 2)), Some((x, k999k)));
        // nested2 -> UMin(x, 500)
        assert_eq!(m.umin_args(sink_arg(&m, b, 3)), Some((x, k500)));
        // bound_ok -> eliminated directly to shl2!
        assert_eq!(sink_arg(&m, b, 4), shl2);
        // bound_ovf -> kept as UMin
        assert!(m.umin_args(sink_arg(&m, b, 5)).is_some());
        // or_kept (<=7 vs 6) -> kept; or_elim (<=7 vs 7) -> eliminated!
        assert!(m.umin_args(sink_arg(&m, b, 6)).is_some());
        assert_eq!(sink_arg(&m, b, 7), or_val);
    }

    #[test]
    fn algebraic_chains_and_select_peepholes() {
        let (mut m, b, i32t, i1t, g, sink) = new_mod();
        let x = m.load(b, g);
        let k3 = m.i32(3);
        let k5 = m.i32(5);
        let k16 = m.i32(16);
        let k20 = m.i32(20);
        let kf0 = m.i32(0xF0);
        let k3f = m.i32(0x3F);

        // Associative Add: (x + 3) + 5 -> x + 8
        let a1 = m.bin(b, Bin::Add, x, k3);
        let a2 = m.bin(b, Bin::Add, a1, k5);
        // Associative And: (x & 0xF0) & 0x3F -> x & 0x30
        let n1 = m.bin(b, Bin::And, x, kf0);
        let n2 = m.bin(b, Bin::And, n1, k3f);
        // Associative Or: (x | 3) | 5 -> x | 7
        let o1 = m.bin(b, Bin::Or, x, k3);
        let o2 = m.bin(b, Bin::Or, o1, k5);
        // Associative Xor canceling: (x ^ 5) ^ 5 -> x
        let x1 = m.bin(b, Bin::Xor, x, k5);
        let x2 = m.bin(b, Bin::Xor, x1, k5);
        // Shift chain < 32: (x << 3) << 5 -> x << 8; (x >> 3) >> 5 -> x >> 8
        let sl1 = m.bin(b, Bin::Shl, x, k3);
        let sl2 = m.bin(b, Bin::Shl, sl1, k5);
        let sr1 = m.bin(b, Bin::LShr, x, k3);
        let sr2 = m.bin(b, Bin::LShr, sr1, k5);
        // Shift chain >= 32: MUST NOT fold to an out-of-range shift!
        let ovf1 = m.bin(b, Bin::Shl, x, k20);
        let ovf2 = m.bin(b, Bin::Shl, ovf1, k16);
        let ovf3 = m.bin(b, Bin::LShr, x, k16);
        let ovf4 = m.bin(b, Bin::LShr, ovf3, k16);

        // Bool peepholes:
        let k0 = m.i32(0);
        let c = m.cmp(b, pred::NE, x, k0);
        let t = m.bool(true);
        let f = m.bool(false);
        // xor(xor(c, true), true) -> c
        let nc = m.bin(b, Bin::Xor, c, t);
        let nnc = m.bin(b, Bin::Xor, nc, t);
        let nnc_i32 = m.cast(b, Cast::ZExt, nnc, i32t);
        // select(xor(c, true), k3, k5) -> select(c, k5, k3)
        let sel_not = m.select(b, nc, k3, k5);
        // select(c, false, true) -> xor(c, true)
        let sel_inv = m.select(b, c, f, t);
        let sel_inv_i32 = m.cast(b, Cast::ZExt, sel_inv, i32t);
        // select(xor(c, true), false, true) -> c
        let sel_dbl = m.select(b, nc, f, t);
        let sel_dbl_i32 = m.cast(b, Cast::ZExt, sel_dbl, i32t);
        let _ = i1t;

        for v in [a2, n2, o2, x2, sl2, sr2, ovf2, ovf4, nnc_i32, sel_not, sel_inv_i32, sel_dbl_i32] {
            sink_val(&mut m, b, sink, v);
        }
        m.terminate(b, Term::Ret);
        m.optimise(MODULE);

        let expect_bin = |idx: usize, op: Bin, rhs: u64| {
            let V::Inst(i) = sink_arg(&m, b, idx) else { panic!("expected inst at {idx}") };
            match m.insts[i as usize].op {
                Op::Bin(o, lhs, r) => {
                    assert_eq!(o, op, "idx {idx}");
                    assert_eq!(lhs, x, "idx {idx}");
                    assert_eq!(m.int_k(r), Some((32, rhs)), "idx {idx}");
                }
                ref other => panic!("idx {idx}: expected Bin, got {other:?}"),
            }
        };
        expect_bin(0, Bin::Add, 8);
        expect_bin(1, Bin::And, 0x30);
        expect_bin(2, Bin::Or, 7);
        assert_eq!(sink_arg(&m, b, 3), x);
        expect_bin(4, Bin::Shl, 8);
        expect_bin(5, Bin::LShr, 8);
        // Overflowing shifts remain two separate shifts with amounts < 32:
        for idx in [6usize, 7] {
            let V::Inst(i) = sink_arg(&m, b, idx) else { panic!("expected inst at {idx}") };
            let Op::Bin(_, lhs, r) = m.insts[i as usize].op else { panic!() };
            assert_ne!(lhs, x, "shift >= 32 must not fold into single shift at {idx}");
            assert!(m.int_k(r).unwrap().1 < 32);
        }
        // xor(xor(c, true), true) -> c
        let V::Inst(z0) = sink_arg(&m, b, 8) else { panic!() };
        assert!(matches!(m.insts[z0 as usize].op, Op::Cast(Cast::ZExt, v) if v == c));
        // select(xor(c, true), 3, 5) -> select(c, 5, 3)
        let V::Inst(s0) = sink_arg(&m, b, 9) else { panic!() };
        assert!(matches!(m.insts[s0 as usize].op, Op::Select(cc, tt, ff) if cc == c && tt == k5 && ff == k3));
        // select(c, false, true) -> xor(c, true)
        let V::Inst(z1) = sink_arg(&m, b, 10) else { panic!() };
        let Op::Cast(Cast::ZExt, V::Inst(inv)) = m.insts[z1 as usize].op else { panic!() };
        assert!(matches!(m.insts[inv as usize].op, Op::Bin(Bin::Xor, cc, tt) if cc == c && tt == t));
        // select(xor(c, true), false, true) -> c
        let V::Inst(z2) = sink_arg(&m, b, 11) else { panic!() };
        assert!(matches!(m.insts[z2 as usize].op, Op::Cast(Cast::ZExt, v) if v == c));
    }

    #[test]
    fn merge_single_pred_blocks_rewrites_successor_phis() {
        // Entry -> CondBr(c, A, D)
        // A -> Br(B) (single-pred chain with PHI in B) -> Br(Join)
        // D -> Br(Join)
        // Join: PHI [(v_b, B), (v_d, D)] -> sink -> Ret
        let (mut m, entry, i32t, _, g, sink) = new_mod();
        let x = m.load(entry, g);
        let k0 = m.i32(0);
        let k1 = m.i32(1);
        let k2 = m.i32(2);
        let cond = m.cmp(entry, pred::NE, x, k0);

        let a = m.new_block();
        let b = m.new_block();
        let d = m.new_block();
        let join = m.new_block();

        m.terminate(entry, Term::CondBr(cond, a, d));

        let va = m.bin(a, Bin::Add, x, k1);
        m.terminate(a, Term::Br(b));

        let phi_b = m.phi(b, i32t);
        m.set_phi(phi_b, vec![(va, a)]);
        let vb = m.bin(b, Bin::Add, phi_b, k2);
        m.terminate(b, Term::Br(join));

        let vd = m.bin(d, Bin::Xor, x, k2);
        m.terminate(d, Term::Br(join));

        let phi_j = m.phi(join, i32t);
        m.set_phi(phi_j, vec![(vb, b), (vd, d)]);
        sink_val(&mut m, join, sink, phi_j);
        m.terminate(join, Term::Ret);

        m.optimise(MODULE);

        // B was merged into A!
        let reached = m.reached();
        assert!(reached[a] && reached[d] && reached[join]);
        assert!(!reached[b], "single-pred B must be merged into A");
        assert!(matches!(m.blocks[a].term, Some(Term::Br(t)) if t == join));

        // Join's PHI must now reference A instead of B, and its incoming value
        // must be vb (with phi_b folded away to va, and (x+1)+2 folded to x+3!).
        let V::Inst(pj) = phi_j else { panic!() };
        let Op::Phi(inc) = &m.insts[pj as usize].op else { panic!() };
        assert_eq!(inc.len(), 2);
        assert!(inc.iter().any(|&(_, from)| from == a), "PHI pred B must be rewritten to A: {inc:?}");
        assert!(inc.iter().any(|&(_, from)| from == d));
        assert!(!inc.iter().any(|&(_, from)| from == b));

        // Bitcode serialization succeeds with valid block/SSA numbering.
        let bc = m.write();
        assert!(!bc.is_empty());
    }
}
