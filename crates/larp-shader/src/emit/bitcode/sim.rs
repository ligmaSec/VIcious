//! Tests only: a written module's `main` run on the CPU, for what only a run on a card would
//! otherwise show (which lanes store, whether the host waves of a group pass the same group
//! barriers).
//!
//! A thread group runs as host waves of `wave` lanes. The lanes of a wave go in lockstep and
//! meet again at the immediate post-dominator of the branch where they parted (as structured
//! control flow has them); a wave operation sees the lanes of its wave that are there. A
//! group barrier holds a wave until every wave of the group that has not ended stands at one;
//! a barrier that some wave of the group can no longer reach (it has ended) is a hang, as on
//! the card (Xid 109: the group never leaves the barrier).
//!
//! Only what the translator's compute programs use is modelled: integer and float arithmetic,
//! group memory, raw buffer stores and loads (memory starts zeroed), the thread ids, the wave
//! operations, the barrier. Anything else panics with its name, so a test never passes on a
//! value made up here.

use super::{Bin, Block, Cast, Const, Inst, Module, Op, Rmw, Term, TypeDef, V, pred};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;

/// The module as [`Module::write`] wrote it.
#[derive(Clone)]
pub(crate) struct Snapshot {
    types: Vec<TypeDef>,
    consts: Vec<(u32, Const)>,
    /// (pointee type, address space, initialiser constant)
    globals: Vec<(u32, u32, Option<u32>)>,
    funcs: Vec<String>,
    insts: Vec<Inst>,
    blocks: Vec<Block>,
}

/// What the lowering said of a module it wrote ([`note_form`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Form {
    pub wave: Option<u32>,
    pub exchange: bool,
    pub local: bool,
}

/// A module written while [`capturing`]: its snapshot, its bytes, and its form.
pub(crate) struct Taken {
    pub snap: Snapshot,
    pub bytes: Vec<u8>,
    pub form: Option<Form>,
}

thread_local! {
    static ON: Cell<bool> = const { Cell::new(false) };
    static FORM: Cell<Option<Form>> = const { Cell::new(None) };
    static TAKEN: RefCell<Vec<Taken>> = const { RefCell::new(Vec::new()) };
}

/// `f`, with every module written meanwhile on this thread kept.
pub(crate) fn capturing<T>(f: impl FnOnce() -> T) -> (T, Vec<Taken>) {
    TAKEN.with_borrow_mut(Vec::clear);
    FORM.set(None);
    let was = ON.replace(true);
    let r = f();
    ON.set(was);
    (r, TAKEN.take())
}

/// The form of the module about to be written (called by the lowering).
pub(crate) fn note_form(form: Form) {
    if ON.get() {
        FORM.set(Some(form));
    }
}

/// Called by [`Module::write`].
pub(super) fn capture(m: &Module, bytes: &[u8]) {
    if !ON.get() {
        return;
    }
    let snap = Snapshot {
        types: m.types.clone(),
        consts: m.consts.iter().map(|(t, c)| (t.0, c.clone())).collect(),
        globals: m
            .globals
            .iter()
            .map(|g| (g.ty.0, g.space, g.init))
            .collect(),
        funcs: m.funcs.iter().map(|f| f.name.clone()).collect(),
        insts: m.insts.clone(),
        blocks: m.blocks.clone(),
    };
    TAKEN.with_borrow_mut(|t| {
        t.push(Taken {
            snap,
            bytes: bytes.to_vec(),
            form: FORM.take(),
        })
    });
}

#[derive(Clone, Debug, PartialEq)]
enum Val {
    S(u64),
    A(Vec<u64>),
}

impl Val {
    fn s(&self) -> u64 {
        match self {
            Val::S(x) => *x,
            Val::A(_) => panic!("an aggregate used as a scalar"),
        }
    }
}

/// The dx.op calls of `s` (name and opcode), for what a run would need.
pub(crate) fn ops(s: &Snapshot) -> std::collections::BTreeSet<(String, u64)> {
    let mut out = std::collections::BTreeSet::new();
    for inst in &s.insts {
        if let Op::Call(f, args) = &inst.op
            && let Some(&V::Const(i)) = args.first()
            && let Const::Int(op) = s.consts[i as usize].1
        {
            out.insert((s.funcs[*f as usize].clone(), op as u64));
        }
    }
    out
}

/// What a run did.
#[derive(Debug, Default)]
pub(crate) struct Outcome {
    /// Every raw buffer store: (thread, byte address, value), in the order made.
    pub stores: Vec<(usize, u64, u32)>,
    /// Per thread: the group barriers it passed.
    pub barriers: Vec<u32>,
    /// Barriers a wave reached with some of its live lanes elsewhere.
    pub divergent: u32,
    /// Why the group never finished, if it did not.
    pub hang: Option<String>,
    /// Group memory at the end, per global.
    pub lds: HashMap<u32, Vec<u32>>,
    /// Per barrier instruction: how often each host wave passed it.
    pub sites: std::collections::BTreeMap<u32, Vec<u32>>,
    /// Every write to a resource (raw and typed buffer stores, texture stores, atomics):
    /// (thread, resource, address, value), in the order made.
    pub log: Vec<(usize, u64, u64, u32)>,
    /// Resource memory at the end: what was written over what [`run_with`]'s `fill` gave.
    pub mem: HashMap<(u64, u64), u32>,
    /// The dx.op calls of the traced thread, in order.
    pub trace: Vec<String>,
}

impl Outcome {
    /// The last value stored to each byte address.
    pub fn memory(&self) -> HashMap<u64, u32> {
        self.stores.iter().map(|&(_, a, v)| (a, v)).collect()
    }
}

const STARTED: usize = usize::MAX;

#[derive(Clone, Copy)]
struct Entry {
    pc: usize,
    /// The block where these lanes meet the others again.
    rpc: usize,
    mask: u64,
    /// The next instruction of `pc`'s body ([`STARTED`]: its phis not yet run).
    at: usize,
}

enum Yield {
    Barrier(u64, u32),
    Done,
}

struct Run<'a> {
    s: &'a Snapshot,
    wave: usize,
    regs: Vec<Vec<Option<Val>>>,
    prev: Vec<usize>,
    lds: HashMap<u32, Vec<u32>>,
    mem: HashMap<(u64, u64), u32>,
    fill: &'a dyn Fn(u64, u64) -> u32,
    out: Outcome,
    ipdom: Vec<usize>,
    steps: u64,
    limit: u64,
    /// The thread and instruction being run, for messages.
    cur: (usize, u32),
    /// Optional per-thread `flattenedThreadIdInGroup` override for testing
    /// non-contiguous host wave thread layouts.
    flat_ids: Option<&'a [u32]>,
    /// The thread whose dx.op calls go to [`Outcome::trace`] (`AVJK_TRACE`).
    trace: Option<usize>,
}

/// Runs `s` as one thread group of `threads` threads in host waves of `wave` lanes.
pub(crate) fn run(s: &Snapshot, threads: usize, wave: usize) -> Outcome {
    run_with_layout(s, threads, wave, 50_000_000, None, &|_, _| 0)
}

/// [`run`] with an explicit per-thread `flattenedThreadIdInGroup` mapping (one
/// entry per simulated thread `0..threads`) to test non-contiguous wave layouts.
pub(crate) fn run_with_flat_ids(s: &Snapshot, threads: usize, wave: usize, flat_ids: &[u32]) -> Outcome {
    assert_eq!(flat_ids.len(), threads);
    run_with_layout(s, threads, wave, 50_000_000, Some(flat_ids), &|_, _| 0)
}

/// [`run`] with every resource's memory (by a key of how it is bound, and an address)
/// reading `fill` until written, at most `limit` instructions per wave between barriers.
/// Texture reads and samples give `fill` at a key of their operands: a model, the same
/// for every form of a program, not the hardware's filtering.
pub(crate) fn run_with(
    s: &Snapshot,
    threads: usize,
    wave: usize,
    limit: u64,
    fill: &dyn Fn(u64, u64) -> u32,
) -> Outcome {
    run_with_layout(s, threads, wave, limit, None, fill)
}

fn run_with_layout(
    s: &Snapshot,
    threads: usize,
    wave: usize,
    limit: u64,
    flat_ids: Option<&[u32]>,
    fill: &dyn Fn(u64, u64) -> u32,
) -> Outcome {
    assert!(wave <= 64);
    let n = s.blocks.len();
    let mut r = Run {
        s,
        wave,
        regs: vec![vec![None; s.insts.len()]; threads],
        prev: vec![usize::MAX; threads],
        lds: HashMap::new(),
        mem: HashMap::new(),
        fill,
        limit,
        out: Outcome {
            barriers: vec![0; threads],
            ..Default::default()
        },
        ipdom: ipdoms(s),
        steps: 0,
        cur: (0, 0),
        flat_ids,
        trace: std::env::var("AVJK_TRACE")
            .ok()
            .and_then(|t| t.parse().ok()),
    };
    for (g, &(ty, space, _)) in s.globals.iter().enumerate() {
        if space == 3 {
            let len = match &s.types[ty as usize] {
                TypeDef::Array(len, _) => *len as usize,
                _ => 1,
            };
            r.lds.insert(g as u32, vec![0; len]);
        }
    }
    let waves = threads.div_ceil(wave);
    let mut stacks: Vec<Vec<Entry>> = (0..waves)
        .map(|w| {
            let lanes = (threads - w * wave).min(wave);
            let mask = if lanes == 64 { !0 } else { (1u64 << lanes) - 1 };
            vec![Entry {
                pc: 0,
                rpc: n,
                mask,
                at: STARTED,
            }]
        })
        .collect();
    let mut live: Vec<u64> = stacks.iter().map(|s| s[0].mask).collect();
    // per wave: None running, Some((mask, site)) at a barrier with these lanes, done
    let mut at_barrier: Vec<Option<(u64, u32)>> = vec![None; waves];
    let mut done = vec![false; waves];
    loop {
        for w in 0..waves {
            if done[w] || at_barrier[w].is_some() {
                continue;
            }
            match r.run_wave(w, &mut stacks[w], &mut live[w]) {
                Ok(Yield::Done) => done[w] = true,
                Ok(Yield::Barrier(m, i)) => {
                    r.out.sites.entry(i).or_insert_with(|| vec![0; waves])[w] += 1;
                    if m != live[w] {
                        r.out.divergent += 1;
                    }
                    at_barrier[w] = Some((m, i));
                }
                Err(e) => {
                    r.out.hang = Some(e);
                    return r.finish();
                }
            }
        }
        if done.iter().all(|&d| d) {
            return r.finish();
        }
        let waiting: Vec<usize> = (0..waves).filter(|&w| at_barrier[w].is_some()).collect();
        let ended: Vec<usize> = (0..waves).filter(|&w| done[w]).collect();
        if !ended.is_empty() {
            r.out.hang = Some(format!(
                "waves {waiting:?} wait at a barrier, waves {ended:?} have ended"
            ));
            return r.finish();
        }
        if let Some((_, first_site)) = waiting.first().and_then(|&w| at_barrier[w])
            && waiting
                .iter()
                .any(|&w| at_barrier[w].is_some_and(|(_, s)| s != first_site))
        {
            let sites: Vec<(usize, u32)> = waiting
                .iter()
                .map(|&w| (w, at_barrier[w].unwrap().1))
                .collect();
            r.out.hang = Some(format!("waves wait at different barrier sites: {sites:?}"));
            return r.finish();
        }
        for w in waiting {
            let (m, _) = at_barrier[w].take().unwrap();
            for l in 0..wave {
                if m >> l & 1 == 1 {
                    r.out.barriers[w * wave + l] += 1;
                }
            }
        }
    }
}

/// Immediate post-dominators (a virtual exit `n` after every return).
fn ipdoms(s: &Snapshot) -> Vec<usize> {
    let n = s.blocks.len();
    let succ = |b: usize| -> Vec<usize> {
        match s.blocks[b].term {
            Some(Term::Br(t)) => vec![t],
            Some(Term::CondBr(_, t, f)) => vec![t, f],
            Some(Term::Ret) | None => vec![n],
        }
    };
    let mut pdom: Vec<Vec<bool>> = (0..=n)
        .map(|b| (0..=n).map(|c| b != n || c == n).collect())
        .collect();
    let mut changed = true;
    while changed {
        changed = false;
        for b in (0..n).rev() {
            let mut v = vec![true; n + 1];
            for t in succ(b) {
                for c in 0..=n {
                    v[c] &= pdom[t][c];
                }
            }
            v[b] = true;
            if v != pdom[b] {
                pdom[b] = v;
                changed = true;
            }
        }
    }
    (0..n)
        .map(|b| {
            let strict: Vec<usize> = (0..=n).filter(|&c| c != b && pdom[b][c]).collect();
            // the strict post-dominator every other one post-dominates
            *strict
                .iter()
                .find(|&&c| strict.iter().all(|&d| pdom[c][d]))
                .unwrap_or(&n)
        })
        .collect()
}

impl Run<'_> {
    fn finish(mut self) -> Outcome {
        self.out.lds = std::mem::take(&mut self.lds);
        self.out.mem = std::mem::take(&mut self.mem);
        self.out
    }

    fn width(&self, ty: u32) -> u32 {
        match &self.s.types[ty as usize] {
            TypeDef::Int(w) => *w,
            TypeDef::Half => 16,
            TypeDef::Float => 32,
            TypeDef::Double => 64,
            _ => 64,
        }
    }

    fn is_float(&self, ty: u32) -> bool {
        matches!(self.s.types[ty as usize], TypeDef::Float)
    }

    fn type_of(&self, v: V) -> u32 {
        match v {
            V::Const(i) => self.s.consts[i as usize].0,
            V::Inst(i) => self.s.insts[i as usize].ty.0,
            _ => u32::MAX,
        }
    }

    fn konst(&self, i: u32) -> Val {
        let (ty, c) = &self.s.consts[i as usize];
        match c {
            Const::Int(x) => Val::S(*x as u64 & mask(self.width(*ty))),
            Const::Float(b) => Val::S(*b as u64),
            Const::Undef => match &self.s.types[*ty as usize] {
                TypeDef::Struct(_, f) => Val::A(vec![0; f.len()]),
                TypeDef::Array(n, _) => Val::A(vec![0; *n as usize]),
                _ => Val::S(0),
            },
            Const::Aggregate(ids) => Val::A(ids.iter().map(|&e| self.konst(e).s()).collect()),
        }
    }

    fn get(&self, t: usize, v: V) -> Val {
        match v {
            V::Const(i) => self.konst(i),
            V::Inst(i) => self.regs[t][i as usize].clone().unwrap_or_else(|| {
                panic!(
                    "thread {t}: %{i} read before it is written ({:?})",
                    self.s.insts[i as usize].op
                )
            }),
            V::Global(g) => Val::S((g as u64) << 32),
            V::Func(_) => panic!("a function as a value"),
        }
    }

    fn opcode(&self, args: &[V]) -> u64 {
        match args.first() {
            Some(&V::Const(i)) => self.konst(i).s(),
            _ => panic!("a dx.op call without its opcode"),
        }
    }

    /// Runs wave `w` until it reaches a barrier or ends.
    fn run_wave(
        &mut self,
        w: usize,
        stack: &mut Vec<Entry>,
        live: &mut u64,
    ) -> Result<Yield, String> {
        let n = self.s.blocks.len();
        loop {
            let Some(&e) = stack.last() else {
                return Ok(Yield::Done);
            };
            let m = e.mask & *live;
            if m == 0 || e.pc == e.rpc || e.pc == n {
                stack.pop();
                continue;
            }
            let top = stack.len() - 1;
            let s = self.s;
            let block = &s.blocks[e.pc];
            if e.at == STARTED {
                // phis: every one from the values before the block
                let mut new = Vec::new();
                for &i in &block.phis {
                    let Op::Phi(inc) = &self.s.insts[i as usize].op else {
                        unreachable!()
                    };
                    for l in lanes(m) {
                        let t = w * self.wave + l;
                        let &(v, _) =
                            inc.iter()
                                .find(|(_, b)| *b == self.prev[t])
                                .unwrap_or_else(|| {
                                    panic!(
                                        "phi %{i} in block {} has nothing from block {}",
                                        e.pc, self.prev[t]
                                    )
                                });
                        new.push((t, i, self.get(t, v)));
                    }
                }
                for (t, i, v) in new {
                    self.regs[t][i as usize] = Some(v);
                }
                stack[top].at = 0;
            }
            while stack[top].at < block.body.len() {
                let i = block.body[stack[top].at];
                stack[top].at += 1;
                self.steps += 1;
                if self.steps > self.limit {
                    return Err(format!("no end after {} instructions", self.limit));
                }
                if self.exec(w, m, i) {
                    return Ok(Yield::Barrier(m, i));
                }
            }
            for l in lanes(m) {
                self.prev[w * self.wave + l] = e.pc;
            }
            match block.term {
                Some(Term::Br(t)) => {
                    stack[top].pc = t;
                    stack[top].at = STARTED;
                }
                Some(Term::CondBr(c, t, f)) => {
                    let mut mt = 0;
                    for l in lanes(m) {
                        if self.get(w * self.wave + l, c).s() & 1 == 1 {
                            mt |= 1 << l;
                        }
                    }
                    let mf = m & !mt;
                    if mf == 0 || mt == 0 {
                        stack[top].pc = if mf == 0 { t } else { f };
                        stack[top].at = STARTED;
                    } else {
                        let r = self.ipdom[e.pc];
                        stack[top].pc = r;
                        stack[top].at = STARTED;
                        stack.push(Entry {
                            pc: f,
                            rpc: r,
                            mask: mf,
                            at: STARTED,
                        });
                        stack.push(Entry {
                            pc: t,
                            rpc: r,
                            mask: mt,
                            at: STARTED,
                        });
                    }
                }
                Some(Term::Ret) | None => {
                    *live &= !m;
                    stack.pop();
                }
            }
        }
    }

    /// Runs instruction `i` for the lanes `m` of wave `w`; true at a barrier.
    fn exec(&mut self, w: usize, m: u64, i: u32) -> bool {
        let s = self.s;
        let inst = &s.insts[i as usize];
        let ty = inst.ty.0;
        let base = w * self.wave;
        if let Op::Call(f, args) = &inst.op {
            let name = &s.funcs[*f as usize];
            assert!(name.starts_with("dx.op."), "a call of {name}");
            let op = self.opcode(args);
            if op == 80 {
                return true;
            }
            if let Some(vals) = self.wave_op(op, w, m, ty, args) {
                for (l, v) in vals {
                    self.regs[base + l][i as usize] = Some(v);
                }
                return false;
            }
            for l in lanes(m) {
                let v = self.call(base + l, op, ty, args, name);
                self.regs[base + l][i as usize] = v;
            }
            return false;
        }
        for l in lanes(m) {
            let t = base + l;
            self.cur = (t, i as u32);
            let v = self.lane_op(t, ty, &inst.op);
            self.regs[t][i as usize] = v;
        }
        false
    }

    fn lane_op(&mut self, t: usize, ty: u32, op: &Op) -> Option<Val> {
        let w = self.width(ty);
        Some(match op {
            Op::Bin(b, x, y) => {
                let (a, c) = (self.get(t, *x).s(), self.get(t, *y).s());
                if self.is_float(ty) {
                    let (a, c) = (f32::from_bits(a as u32), f32::from_bits(c as u32));
                    let r = match b {
                        Bin::Add => a + c,
                        Bin::Sub => a - c,
                        Bin::Mul => a * c,
                        Bin::SDiv => a / c,
                        b => panic!("float {b:?}"),
                    };
                    Val::S(r.to_bits() as u64)
                } else {
                    let sx = |v: u64| sext(v, w);
                    let r = match b {
                        Bin::Add => a.wrapping_add(c),
                        Bin::Sub => a.wrapping_sub(c),
                        Bin::Mul => a.wrapping_mul(c),
                        Bin::UDiv => a.checked_div(c).unwrap_or(u64::MAX),
                        Bin::SDiv => sx(a).checked_div(sx(c)).unwrap_or(-1) as u64,
                        Bin::URem => a.checked_rem(c).unwrap_or(0),
                        Bin::Shl => a.wrapping_shl(c as u32),
                        Bin::LShr => a.wrapping_shr(c as u32),
                        Bin::AShr => (sx(a) >> (c as u32).min(63)) as u64,
                        Bin::And => a & c,
                        Bin::Or => a | c,
                        Bin::Xor => a ^ c,
                    };
                    Val::S(r & mask(w))
                }
            }
            Op::Cast(c, x) => {
                let a = self.get(t, *x).s();
                let from = self.width(self.type_of(*x));
                Val::S(match c {
                    Cast::Trunc | Cast::ZExt | Cast::Bitcast => a & mask(w),
                    Cast::SExt => sext(a, from) as u64 & mask(w),
                    Cast::FpTrunc => u64::from(half_bits(a as u32)),
                    Cast::FpExt => u64::from(half(a as u16).to_bits()),
                    Cast::FpToUi => f32::from_bits(a as u32) as u32 as u64,
                    Cast::FpToSi => f32::from_bits(a as u32) as i32 as u32 as u64,
                    Cast::UiToFp => (a as u32 as f32).to_bits() as u64,
                    Cast::SiToFp => (a as u32 as i32 as f32).to_bits() as u64,
                })
            }
            Op::Cmp(p, x, y) => {
                let (a, c) = (self.get(t, *x).s(), self.get(t, *y).s());
                let wi = self.width(self.type_of(*x));
                let (fa, fc) = (f32::from_bits(a as u32), f32::from_bits(c as u32));
                let uno = fa.is_nan() || fc.is_nan();
                let r = match *p {
                    pred::OEQ => !uno && fa == fc,
                    pred::OGT => !uno && fa > fc,
                    pred::OGE => !uno && fa >= fc,
                    pred::OLT => !uno && fa < fc,
                    pred::OLE => !uno && fa <= fc,
                    pred::ORD => !uno,
                    pred::UNO => uno,
                    pred::UEQ => uno || fa == fc,
                    pred::UGT => uno || fa > fc,
                    pred::UGE => uno || fa >= fc,
                    pred::ULT => uno || fa < fc,
                    pred::ULE => uno || fa <= fc,
                    pred::UNE => uno || fa != fc,
                    pred::EQ => a == c,
                    pred::NE => a != c,
                    pred::IUGT => a > c,
                    pred::IUGE => a >= c,
                    pred::IULT => a < c,
                    pred::IULE => a <= c,
                    pred::SGT => sext(a, wi) > sext(c, wi),
                    pred::SGE => sext(a, wi) >= sext(c, wi),
                    pred::SLT => sext(a, wi) < sext(c, wi),
                    pred::SLE => sext(a, wi) <= sext(c, wi),
                    p => panic!("compare {p}"),
                };
                Val::S(r as u64)
            }
            Op::Select(c, x, y) => {
                if self.get(t, *c).s() & 1 == 1 {
                    self.get(t, *x)
                } else {
                    self.get(t, *y)
                }
            }
            Op::Extract(a, k) => match self.get(t, *a) {
                Val::A(v) => Val::S(v[*k as usize]),
                Val::S(_) => panic!("extractvalue of a scalar"),
            },
            Op::Gep(_, p, idx) => {
                let last = *idx.last().expect("an index");
                Val::S(self.get(t, *p).s() + self.get(t, last).s())
            }
            Op::Load(p) => Val::S(self.read(self.get(t, *p).s()) as u64),
            Op::Store(p, v) => {
                let (a, v) = (self.get(t, *p).s(), self.get(t, *v).s() as u32);
                *self.lds_at(a) = v;
                return None;
            }
            Op::AtomicRmw(r, p, v) => {
                let (a, v) = (self.get(t, *p).s(), self.get(t, *v).s() as u32);
                let old = *self.lds_at(a);
                *self.lds_at(a) = rmw(*r, old, v);
                Val::S(old as u64)
            }
            Op::CmpXchg(p, e, nv) => {
                let a = self.get(t, *p).s();
                let (e, nv) = (self.get(t, *e).s() as u32, self.get(t, *nv).s() as u32);
                let old = *self.lds_at(a);
                if old == e {
                    *self.lds_at(a) = nv;
                }
                Val::A(vec![old as u64, (old == e) as u64])
            }
            Op::Phi(_) | Op::Call(..) => unreachable!(),
        })
    }

    fn read(&self, a: u64) -> u32 {
        let (g, e) = ((a >> 32) as u32, (a & 0xFFFF_FFFF) as usize);
        if let Some(mem) = self.lds.get(&g) {
            return *mem.get(e).unwrap_or_else(|| {
                panic!(
                    "group memory read past its end: global {g} element {e} of {} ({})",
                    mem.len(),
                    self.chain(V::Inst(self.cur.1), 7)
                )
            });
        }
        let (_, _, init) = self.s.globals[g as usize];
        match self.konst(init.expect("a load from a global with no initialiser")) {
            Val::A(v) => v[e] as u32,
            Val::S(_) => panic!("a constant table that is not an array"),
        }
    }

    fn lds_at(&mut self, a: u64) -> &mut u32 {
        let (g, e) = ((a >> 32) as u32, (a & 0xFFFF_FFFF) as usize);
        let mem = self
            .lds
            .get_mut(&g)
            .expect("a store to a global that is not group memory");
        let len = mem.len();
        mem.get_mut(e)
            .unwrap_or_else(|| panic!("group memory written past its end: {e} of {len}"))
    }

    /// `v` and what it was made of, with thread `cur`'s values, `depth` deep.
    fn chain(&self, v: V, depth: u32) -> String {
        let t = self.cur.0;
        match v {
            V::Inst(i) if depth > 0 => {
                let val = self.regs[t][i as usize]
                    .as_ref()
                    .map(|v| format!("{v:?}"))
                    .unwrap_or("-".into());
                let op = &self.s.insts[i as usize].op;
                let subs: Vec<String> = op_args(op)
                    .into_iter()
                    .map(|a| self.chain(a, depth - 1))
                    .collect();
                format!(
                    "%{i}={val}:{}[{}]",
                    format!("{op:?}").split(['(', ' ']).next().unwrap_or(""),
                    subs.join(" ")
                )
            }
            V::Const(c) => format!("c{:?}", self.konst(c)),
            other => format!("{other:?}"),
        }
    }

    fn load(&self, h: u64, a: u64) -> u32 {
        self.mem
            .get(&(h, a))
            .copied()
            .unwrap_or_else(|| (self.fill)(h, a))
    }

    fn write(&mut self, t: usize, h: u64, a: u64, v: u32) {
        self.mem.insert((h, a), v);
        self.out.log.push((t, h, a, v));
    }

    /// A dx.op that is not a wave operation, for thread `t`.
    fn call(&mut self, t: usize, op: u64, ty: u32, args: &[V], name: &str) -> Option<Val> {
        let v = self.call_one(t, op, ty, args, name);
        if Some(t) == self.trace {
            let a: Vec<String> = args[1..]
                .iter()
                .map(|&a| match a {
                    V::Const(_) | V::Inst(_) => format!("{:?}", self.get(t, a)),
                    other => format!("{other:?}"),
                })
                .collect();
            self.out
                .trace
                .push(format!("{name} {} -> {v:?}", a.join(",")));
        }
        v
    }

    fn call_one(&mut self, t: usize, op: u64, ty: u32, args: &[V], name: &str) -> Option<Val> {
        let arg = |k: usize| self.get(t, args[k]).s();
        let void = matches!(self.s.types[ty as usize], TypeDef::Void);
        let v = match op {
            // handles: a key of the binding (a heap index, a binding and its index)
            216 => self.get(t, args[1]),
            217 => {
                let bind = match args[1] {
                    V::Const(i) => match self.konst(i) {
                        Val::A(v) => v,
                        Val::S(x) => vec![x],
                    },
                    _ => panic!("a binding that is not a constant"),
                };
                Val::S(key(&[&bind[..], &[arg(2), 217]].concat()))
            }
            218 => Val::S(key(&[arg(1), arg(2), 218])),
            57 => Val::S(key(&[arg(1), arg(2), arg(3), 57])),
            59 => {
                let (h, row) = (arg(1), arg(2));
                Val::A(
                    (0..4)
                        .map(|k| self.load(h, row * 16 + 4 * k) as u64)
                        .collect(),
                )
            }
            // buffer loads: four dwords from the address (coordinate, offset), and a status
            68 | 139 => {
                let h = arg(1);
                let a = arg(2) + if is_undef(self.s, args[3]) { 0 } else { arg(3) };
                let mut v: Vec<u64> = (0..4).map(|k| self.load(h, a + 4 * k) as u64).collect();
                v.push(1);
                Val::A(v)
            }
            69 | 140 => {
                // (handle, coordinate, coordinate or offset, four values, write mask)
                let h = arg(1);
                let a = arg(2) + if is_undef(self.s, args[3]) { 0 } else { arg(3) };
                let maskv = arg(8);
                let vals: Vec<(u64, u32)> = (0..4u64)
                    .filter(|k| maskv >> k & 1 == 1)
                    .map(|k| (a + 4 * k, arg(4 + k as usize) as u32))
                    .collect();
                for (a, v) in vals {
                    self.write(t, h, a, v);
                    self.out.stores.push((t, a, v));
                }
                return None;
            }
            // texture reads: `fill` at a key of every operand (coordinates, offsets, level)
            60..=65 | 66 | 73 | 74 => {
                let h = arg(1);
                let ops: Vec<u64> = (2..args.len())
                    .map(|k| if is_undef(self.s, args[k]) { 0 } else { arg(k) })
                    .collect();
                let at = key(&ops) << 4;
                let mut v: Vec<u64> = (0..4).map(|k| self.load(h, at + 4 * k) as u64).collect();
                v.push(1);
                Val::A(v)
            }
            67 => {
                // (handle, three coordinates, four values, write mask)
                let h = arg(1);
                let c: Vec<u64> = (2..5)
                    .map(|k| if is_undef(self.s, args[k]) { 0 } else { arg(k) })
                    .collect();
                let at = key(&c) << 4;
                let maskv = arg(9);
                let vals: Vec<(u64, u32)> = (0..4u64)
                    .filter(|k| maskv >> k & 1 == 1)
                    .map(|k| (at + 4 * k, arg(5 + k as usize) as u32))
                    .collect();
                for (a, v) in vals {
                    self.write(t, h, a, v);
                }
                return None;
            }
            72 => Val::A(vec![64, 64, 1, 1]),
            // atomics on a resource: (handle, op, three coordinates, value); the old value
            78 => {
                let h = arg(1);
                let a = arg(3) + if is_undef(self.s, args[4]) { 0 } else { arg(4) };
                let old = self.load(h, a);
                let v = arg(6) as u32;
                let new = match arg(2) {
                    0 => old.wrapping_add(v),
                    1 => old & v,
                    2 => old | v,
                    3 => old ^ v,
                    4 => (old as i32).min(v as i32) as u32,
                    5 => (old as i32).max(v as i32) as u32,
                    6 => old.min(v),
                    7 => old.max(v),
                    8 => v,
                    op => panic!("atomic op {op}"),
                };
                self.write(t, h, a, new);
                Val::S(old as u64)
            }
            79 => {
                let h = arg(1);
                let a = arg(2) + if is_undef(self.s, args[3]) { 0 } else { arg(3) };
                let old = self.load(h, a);
                let (cmp, nv) = (arg(5) as u32, arg(6) as u32);
                if old == cmp {
                    self.write(t, h, a, nv);
                }
                Val::S(old as u64)
            }
            94 => Val::S(0),
            131 => Val::S(half(arg(1) as u16).to_bits() as u64),
            // float math
            6..=29 | 35 | 36 | 46 | 47 => {
                let f = |k: usize| f32::from_bits(arg(k) as u32);
                let x = f(1);
                let r = match op {
                    6 => x.abs(),
                    7 => x.clamp(0.0, 1.0),
                    8 => return Some(Val::S(x.is_nan() as u64)),
                    9 => return Some(Val::S(x.is_infinite() as u64)),
                    10 => return Some(Val::S(x.is_finite() as u64)),
                    12 => x.cos(),
                    13 => x.sin(),
                    14 => x.tan(),
                    15 => x.acos(),
                    16 => x.asin(),
                    17 => x.atan(),
                    21 => x.exp2(),
                    22 => x - x.floor(),
                    23 => x.log2(),
                    24 => x.sqrt(),
                    25 => 1.0 / x.sqrt(),
                    26 => x.round_ties_even(),
                    27 => x.floor(),
                    28 => x.ceil(),
                    29 => x.trunc(),
                    35 => x.max(f(2)),
                    36 => x.min(f(2)),
                    46 => x * f(2) + f(3),
                    47 => x.mul_add(f(2), f(3)),
                    _ => panic!("{name} (dx.op {op}) is not run here"),
                };
                Val::S(r.to_bits() as u64)
            }
            34 => Val::S(match arg(1) as u32 as i32 {
                0 | -1 => u32::MAX,
                x if x < 0 => 31 - (!x as u32).leading_zeros(),
                x => 31 - (x as u32).leading_zeros(),
            } as u64),
            51 | 52 => {
                let (w, o, v) = (arg(1) as u32 & 31, arg(2) as u32 & 31, arg(3) as u32);
                Val::S(if w == 0 {
                    0
                } else if w + o < 32 {
                    if op == 51 {
                        (((v << (32 - w - o)) as i32) >> (32 - w)) as u32
                    } else {
                        (v << (32 - w - o)) >> (32 - w)
                    }
                } else if op == 51 {
                    ((v as i32) >> o) as u32
                } else {
                    v >> o
                } as u64)
            }
            53 => {
                let (w, o, ins, base) = (
                    arg(1) as u32 & 31,
                    arg(2) as u32 & 31,
                    arg(3) as u32,
                    arg(4) as u32,
                );
                let m = ((1u64 << w) - 1) as u32;
                Val::S(((base & !(m << o)) | ((ins & m) << o)) as u64)
            }
            93 => Val::S(if arg(1) == 0 { t as u64 } else { 0 }),
            95 => Val::S(if arg(1) == 0 { t as u64 } else { 0 }),
            96 => Val::S(self.flat_ids.map_or(t as u64, |ids| u64::from(ids[t]))),
            // unary and binary integer math the lowering uses
            30 => Val::S((arg(1) as u32).reverse_bits() as u64),
            31 => Val::S((arg(1) as u32).count_ones() as u64),
            32 => Val::S(match arg(1) as u32 {
                0 => u32::MAX,
                x => x.trailing_zeros(),
            } as u64),
            33 => Val::S(match arg(1) as u32 {
                0 => u32::MAX,
                x => 31 - x.leading_zeros(),
            } as u64),
            37 => Val::S((arg(1) as i32).max(arg(2) as i32) as u32 as u64),
            38 => Val::S((arg(1) as i32).min(arg(2) as i32) as u32 as u64),
            39 => Val::S((arg(1) as u32).max(arg(2) as u32) as u64),
            40 => Val::S((arg(1) as u32).min(arg(2) as u32) as u64),
            48 | 49 => Val::S(
                (arg(1) as u32)
                    .wrapping_mul(arg(2) as u32)
                    .wrapping_add(arg(3) as u32) as u64,
            ),
            _ => panic!("{name} (dx.op {op}) is not run here"),
        };
        if void { None } else { Some(v) }
    }

    /// A wave operation over the lanes `m` of wave `w`: each lane's result.
    fn wave_op(&self, op: u64, w: usize, m: u64, ty: u32, args: &[V]) -> Option<Vec<(usize, Val)>> {
        let base = w * self.wave;
        let at = |l: usize| self.get(base + l, args[1]).s();
        let ls: Vec<usize> = lanes(m).collect();
        let all = |v: Val| ls.iter().map(|&l| (l, v.clone())).collect::<Vec<_>>();
        let float = self.is_float(ty);
        Some(match op {
            110 => ls
                .iter()
                .map(|&l| (l, Val::S((l == ls[0]) as u64)))
                .collect(),
            111 => ls.iter().map(|&l| (l, Val::S(l as u64))).collect(),
            112 => all(Val::S(self.wave as u64)),
            113 => all(Val::S(ls.iter().any(|&l| at(l) & 1 == 1) as u64)),
            114 => all(Val::S(ls.iter().all(|&l| at(l) & 1 == 1) as u64)),
            115 => all(Val::S(ls.iter().all(|&l| at(l) == at(ls[0])) as u64)),
            116 => {
                let mut bits = 0u64;
                for &l in &ls {
                    if at(l) & 1 == 1 {
                        bits |= 1 << l;
                    }
                }
                all(Val::A(vec![bits & 0xFFFF_FFFF, bits >> 32, 0, 0]))
            }
            117 => ls
                .iter()
                .map(|&l| {
                    let from = self.get(base + l, args[2]).s() as usize % self.wave;
                    (
                        l,
                        self.regs[base + from][match args[1] {
                            V::Inst(i) => i as usize,
                            _ => return (l, self.get(base + l, args[1])),
                        }]
                        .clone()
                        .unwrap_or(Val::S(0)),
                    )
                })
                .collect(),
            118 => all(self.get(base + ls[0], args[1])),
            119 | 121 => {
                let kind = self.get(base + ls[0], args[2]).s();
                let signed = self.get(base + ls[0], args[3]).s() == 0;
                let fold = |vals: &mut dyn Iterator<Item = u64>| -> u64 {
                    let mut acc: Option<u64> = None;
                    for x in vals {
                        acc = Some(match acc {
                            None => x,
                            Some(a) => wave_fold(kind, signed, float, a, x),
                        });
                    }
                    acc.unwrap_or(match (kind, float) {
                        (0, false) => 0,
                        (0, true) => 0f32.to_bits() as u64,
                        (1, false) => 1,
                        (1, true) => 1f32.to_bits() as u64,
                        _ => 0,
                    })
                };
                if op == 119 {
                    all(Val::S(fold(&mut ls.iter().map(|&l| at(l)))))
                } else {
                    ls.iter()
                        .map(|&l| {
                            (
                                l,
                                Val::S(fold(&mut ls.iter().filter(|&&k| k < l).map(|&k| at(k)))),
                            )
                        })
                        .collect()
                }
            }
            120 => {
                let kind = self.get(base + ls[0], args[2]).s();
                let mut acc = match kind {
                    0 => u32::MAX as u64,
                    _ => 0,
                };
                for &l in &ls {
                    acc = match kind {
                        0 => acc & at(l),
                        1 => acc | at(l),
                        _ => acc ^ at(l),
                    };
                }
                all(Val::S(acc))
            }
            135 => all(Val::S(ls.iter().filter(|&&l| at(l) & 1 == 1).count() as u64)),
            136 => ls
                .iter()
                .map(|&l| {
                    (
                        l,
                        Val::S(ls.iter().filter(|&&k| k < l && at(k) & 1 == 1).count() as u64),
                    )
                })
                .collect(),
            _ => return None,
        })
    }
}

fn wave_fold(kind: u64, signed: bool, float: bool, a: u64, x: u64) -> u64 {
    if float {
        let (a, x) = (f32::from_bits(a as u32), f32::from_bits(x as u32));
        return match kind {
            0 => a + x,
            1 => a * x,
            2 => a.min(x),
            _ => a.max(x),
        }
        .to_bits() as u64;
    }
    let (sa, sx) = (a as u32 as i32, x as u32 as i32);
    (match kind {
        0 => (a as u32).wrapping_add(x as u32),
        1 => (a as u32).wrapping_mul(x as u32),
        2 if signed => sa.min(sx) as u32,
        2 => (a as u32).min(x as u32),
        _ if signed => sa.max(sx) as u32,
        _ => (a as u32).max(x as u32),
    }) as u64
}

/// A key of `v` (FNV-1a), for resources and texture coordinates.
fn key(v: &[u64]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for x in v {
        for b in x.to_le_bytes() {
            h ^= b as u64;
            h = h.wrapping_mul(0x100_0000_01b3);
        }
    }
    h >> 8
}

fn is_undef(s: &Snapshot, v: V) -> bool {
    matches!(v, V::Const(i) if matches!(s.consts[i as usize].1, Const::Undef))
}

/// Native fptrunc to half, round to nearest even. Subnormal half
/// significands are integral multiples of 2^-24.
fn half_bits(bits: u32) -> u16 {
    let sign = (bits >> 16) as u16 & 0x8000;
    let a = bits & 0x7fff_ffff;
    let magnitude = match a {
        0x7f80_0001.. => 0x7e00 | (a >> 13) as u16 & 0x3ff,
        0x4780_0000.. => 0x7c00,
        0..0x3880_0000 => (f32::from_bits(a) * 16_777_216.0).round_ties_even() as u16,
        _ => ((a - 0x3800_0000 + 0xfff + ((a >> 13) & 1)) >> 13) as u16,
    };
    sign | magnitude
}

#[test]
fn native_half_casts_preserve_values_and_round_ties() {
    for h in 0..=u16::MAX {
        let f = half(h);
        assert_eq!(half_bits(f.to_bits()), if f.is_nan() { h | 0x200 } else { h });
    }
    assert_eq!(half_bits((1.0 + 2f32.powi(-11)).to_bits()), 0x3c00);
    assert_eq!(half_bits(2f32.powi(-25).to_bits()), 0);
    assert_eq!(half_bits(65520f32.to_bits()), 0x7c00);
}

fn half(h: u16) -> f32 {
    let (sign, e, m) = ((h >> 15) as u32, ((h >> 10) & 31) as u32, (h & 1023) as u32);
    let bits = match (e, m) {
        (0, 0) => sign << 31,
        (0, m) => return if sign == 1 { -1.0 } else { 1.0 } * m as f32 * 2f32.powi(-24),
        (31, 0) => sign << 31 | 0xFF << 23,
        (31, m) => sign << 31 | 0xFF << 23 | m << 13,
        (e, m) => sign << 31 | (e + 112) << 23 | m << 13,
    };
    f32::from_bits(bits)
}

fn rmw(r: Rmw, old: u32, v: u32) -> u32 {
    match r {
        Rmw::Xchg => v,
        Rmw::Add => old.wrapping_add(v),
        Rmw::Sub => old.wrapping_sub(v),
        Rmw::And => old & v,
        Rmw::Or => old | v,
        Rmw::Xor => old ^ v,
        Rmw::Max => (old as i32).max(v as i32) as u32,
        Rmw::Min => (old as i32).min(v as i32) as u32,
        Rmw::UMax => old.max(v),
        Rmw::UMin => old.min(v),
    }
}

fn mask(w: u32) -> u64 {
    if w >= 64 { u64::MAX } else { (1u64 << w) - 1 }
}

fn sext(v: u64, w: u32) -> i64 {
    if w >= 64 {
        v as i64
    } else {
        ((v << (64 - w)) as i64) >> (64 - w)
    }
}

fn lanes(m: u64) -> impl Iterator<Item = usize> {
    (0..64).filter(move |l| m >> l & 1 == 1)
}

/// The operands of `op` (none for a phi, whose inputs depend on the edge taken).
fn op_args(op: &Op) -> Vec<V> {
    match op {
        Op::Bin(_, a, b) | Op::Cmp(_, a, b) | Op::Store(a, b) | Op::AtomicRmw(_, a, b) => {
            vec![*a, *b]
        }
        Op::Cast(_, a) | Op::Extract(a, _) | Op::Load(a) => vec![*a],
        Op::Select(a, b, c) | Op::CmpXchg(a, b, c) => vec![*a, *b, *c],
        Op::Call(_, args) => args.clone(),
        Op::Gep(_, p, idx) => std::iter::once(*p).chain(idx.iter().copied()).collect(),
        Op::Phi(_) => vec![],
    }
}
