//! Forward monotone IEEE-754 + FTZ-safe float classification over DXIL SSA
//! `f32` values (`FloatClass`).
//!
//! Used by `bitcode::opt` (`FOLD`) to fold redundant `OEQ(x, ±0.0)` checks and
//! `legacy_mul(a, b)` zero-guards when operands are provably non-zero (and
//! non-subnormal) or provably finite non-negative (sign bit 0), while keeping
//! bit-exact behavior across `-0.0`, denormal flush-to-zero (FTZ), `±Inf`, and
//! `NaN`.

use super::{Bin, Cast, Const, Module, Op, TypeDef, V, pred};

/// Monotone bitset of proven IEEE-754 + FTZ-safe properties of an `f32` value.
///
/// Lattice join (at `Select` and `Phi`) is bitwise AND (`&`), with `0` =
/// [`FloatClass::UNKNOWN`] (bottom) and [`FloatClass::ALL`] (top). Every
/// transfer function is monotone in the bit-subset order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct FloatClass(u8);

impl FloatClass {
    /// Never `NaN`.
    pub(super) const NO_NAN: u8 = 1 << 0;
    /// Never `+Inf` or `-Inf`.
    pub(super) const NO_INF: u8 = 1 << 1;
    /// Sign bit is always `0` (never `-0.0`, never negative, never `-Inf`, never negative-sign `NaN`).
    pub(super) const NO_NEG: u8 = 1 << 2;
    /// Never strictly negative (`< 0.0`); allows `-0.0` (e.g. `saturate`) and `NaN`.
    pub(super) const NO_NEG_NZ: u8 = 1 << 3;
    /// Never `±0.0` and never subnormal (`|x| >= f32::MIN_POSITIVE`, `±Inf`, or `NaN`),
    /// so `OEQ(x, ±0.0)` is unconditionally `false` under both IEEE-754 and FTZ.
    pub(super) const NO_ZERO: u8 = 1 << 4;
    /// Never a subnormal (`0 < |x| < f32::MIN_POSITIVE`): only `±0.0`, normal, `±Inf`, or `NaN`.
    pub(super) const NO_SUBNORMAL: u8 = 1 << 5;

    pub(super) const UNKNOWN: Self = Self(0);
    const ALL: Self = Self(
        Self::NO_NAN
            | Self::NO_INF
            | Self::NO_NEG
            | Self::NO_NEG_NZ
            | Self::NO_ZERO
            | Self::NO_SUBNORMAL,
    );

    #[inline]
    pub(super) const fn from_bits(bits: u8) -> Self {
        Self(bits)
    }

    #[inline]
    pub(super) const fn has(self, flag: u8) -> bool {
        self.0 & flag == flag
    }

    #[inline]
    pub(super) const fn no_nan(self) -> bool {
        self.has(Self::NO_NAN)
    }

    #[inline]
    pub(super) const fn no_inf(self) -> bool {
        self.has(Self::NO_INF)
    }

    #[inline]
    pub(super) const fn no_neg(self) -> bool {
        self.has(Self::NO_NEG)
    }

    #[inline]
    pub(super) const fn no_neg_nz(self) -> bool {
        self.has(Self::NO_NEG_NZ)
    }

    #[inline]
    pub(super) const fn no_zero(self) -> bool {
        self.has(Self::NO_ZERO)
    }

    #[inline]
    pub(super) const fn no_subnormal(self) -> bool {
        self.has(Self::NO_SUBNORMAL)
    }

    /// Finite, sign bit 0, and never subnormal (`+0.0` or positive normal):
    /// never `-0.0`, never subnormal, never negative, never `±Inf`, never `NaN`.
    /// Safe for `legacy_mul` guard removal under both FTZ and preserve-denorm modes.
    #[inline]
    pub(super) const fn is_finite_non_neg_no_subnormal(self) -> bool {
        self.has(Self::NO_NAN | Self::NO_INF | Self::NO_NEG | Self::NO_SUBNORMAL)
    }

    /// Lattice join (greatest lower bound / meet of proven facts).
    #[inline]
    pub(super) const fn join(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }

    pub(super) fn from_f32_bits(bits: u32) -> Self {
        let f = f32::from_bits(bits);
        let mut flags = 0u8;
        if !f.is_nan() {
            flags |= Self::NO_NAN;
        }
        if !f.is_infinite() {
            flags |= Self::NO_INF;
        }
        let sign_zero = bits & 0x8000_0000 == 0;
        let mag = bits & 0x7FFF_FFFF;
        if sign_zero {
            flags |= Self::NO_NEG | Self::NO_NEG_NZ;
        } else if mag == 0 {
            // `-0.0` is not strictly `< 0.0`, though its sign bit is 1.
            flags |= Self::NO_NEG_NZ;
        }
        if f.is_normal() || f.is_infinite() || f.is_nan() {
            flags |= Self::NO_ZERO;
        }
        if !f.is_subnormal() {
            flags |= Self::NO_SUBNORMAL;
        }
        Self(flags)
    }
}

/// Analyzed `FloatClass` facts per instruction in a [`Module`].
pub(super) struct FloatFacts {
    insts: Vec<FloatClass>,
}

impl FloatFacts {
    /// Class of any DXIL value `v` (constant or instruction).
    pub(super) fn of(&self, m: &Module, v: V) -> FloatClass {
        match v {
            V::Const(i) => match m.consts[i as usize].1 {
                Const::Float(bits) => FloatClass::from_f32_bits(bits),
                _ => FloatClass::UNKNOWN,
            },
            V::Inst(i) => self.insts.get(i as usize).copied().unwrap_or(FloatClass::UNKNOWN),
            V::Global(_) | V::Func(_) => FloatClass::UNKNOWN,
        }
    }
}

fn class_fadd(a: FloatClass, b: FloatClass) -> FloatClass {
    let mut out = 0u8;
    let both_no_nan = a.no_nan() && b.no_nan();
    let both_non_neg_nz = a.no_neg_nz() && b.no_neg_nz();
    let any_no_zero = a.no_zero() || b.no_zero();
    // Neither can be `NaN`, and `(+Inf) + (-Inf)` is impossible if both are
    // finite or neither can be strictly negative (so neither can be `-Inf`).
    if both_no_nan && ((a.no_inf() && b.no_inf()) || both_non_neg_nz) {
        out |= FloatClass::NO_NAN;
    }
    if both_no_nan && a.no_neg() && b.no_neg() {
        out |= FloatClass::NO_NEG | FloatClass::NO_NEG_NZ;
    } else if both_no_nan && both_non_neg_nz {
        out |= FloatClass::NO_NEG_NZ;
        // `(-0.0) + (+normal/+Inf)` is strictly positive (sign bit 0).
        if any_no_zero {
            out |= FloatClass::NO_NEG;
        }
    }
    // Sum of two `>= -0.0` (or NaN) operands where at least one is `>= MIN_POSITIVE`
    // (or `+Inf`/NaN) is always `>= MIN_POSITIVE`, `+Inf`, or `NaN`.
    if both_non_neg_nz && any_no_zero {
        out |= FloatClass::NO_ZERO | FloatClass::NO_SUBNORMAL;
    } else if both_non_neg_nz && a.no_subnormal() && b.no_subnormal() {
        // Without negative operands, cancellation into a subnormal is impossible.
        out |= FloatClass::NO_SUBNORMAL;
    }
    FloatClass::from_bits(out)
}

fn class_fmul(a: FloatClass, b: FloatClass) -> FloatClass {
    let mut out = 0u8;
    let both_no_nan = a.no_nan() && b.no_nan();
    // `NaN` from non-NaN inputs requires `±0 * ±Inf`, which is impossible if
    // both are finite, both are non-zero, or either is finite non-zero.
    let no_zero_inf = (a.no_inf() && b.no_inf())
        || (a.no_zero() && b.no_zero())
        || (a.no_inf() && a.no_zero())
        || (b.no_inf() && b.no_zero());
    if both_no_nan && no_zero_inf {
        out |= FloatClass::NO_NAN;
        // Gate sign/non-negativity on `no_zero_inf` too: `+0 * +Inf` may
        // produce a negative-sign canonical `NaN`.
        if a.no_neg() && b.no_neg() {
            out |= FloatClass::NO_NEG | FloatClass::NO_NEG_NZ;
        } else if a.no_neg_nz() && b.no_neg_nz() {
            out |= FloatClass::NO_NEG_NZ;
        }
    }
    FloatClass::from_bits(out)
}

fn class_fmax(a: FloatClass, b: FloatClass) -> FloatClass {
    let mut out = 0u8;
    let any_no_nan = a.no_nan() || b.no_nan();
    if any_no_nan {
        out |= FloatClass::NO_NAN;
    }
    if a.no_inf() && b.no_inf() {
        out |= FloatClass::NO_INF;
    }
    let a_pos_nz = a.no_nan() && a.no_neg_nz() && a.no_zero();
    let b_pos_nz = b.no_nan() && b.no_neg_nz() && b.no_zero();
    if (any_no_nan && a.no_neg() && b.no_neg()) || a_pos_nz || b_pos_nz {
        out |= FloatClass::NO_NEG | FloatClass::NO_NEG_NZ;
    } else if a.no_neg_nz() && b.no_neg_nz() {
        // Require BOTH operands to exclude `< 0`: DXIL `FMax` returns the
        // numeric operand when the other is `NaN`, and under FTZ a `+0.0`
        // vs negative-subnormal tie could also leak the negative operand.
        out |= FloatClass::NO_NEG_NZ;
    }
    if a_pos_nz || b_pos_nz || (a.no_zero() && b.no_zero()) {
        out |= FloatClass::NO_ZERO | FloatClass::NO_SUBNORMAL;
    } else if a.no_subnormal() && b.no_subnormal() {
        out |= FloatClass::NO_SUBNORMAL;
    }
    FloatClass::from_bits(out)
}

fn class_fmin(a: FloatClass, b: FloatClass) -> FloatClass {
    let mut out = 0u8;
    let any_no_nan = a.no_nan() || b.no_nan();
    if any_no_nan {
        out |= FloatClass::NO_NAN;
    }
    // `min(x, finite)` cannot be `+Inf`; if `x` cannot be `-Inf` (`no_neg_nz`),
    // it cannot be `-Inf` either.
    let bounded_from_both = (a.no_inf() && b.no_inf())
        || (a.no_neg_nz() && b.no_nan() && b.no_inf())
        || (b.no_neg_nz() && a.no_nan() && a.no_inf());
    if bounded_from_both {
        out |= FloatClass::NO_INF;
    }
    if any_no_nan && a.no_neg() && b.no_neg() {
        out |= FloatClass::NO_NEG | FloatClass::NO_NEG_NZ;
    } else if a.no_neg_nz() && b.no_neg_nz() {
        out |= FloatClass::NO_NEG_NZ;
    }
    if a.no_zero() && b.no_zero() {
        out |= FloatClass::NO_ZERO | FloatClass::NO_SUBNORMAL;
    } else if a.no_subnormal() && b.no_subnormal() {
        out |= FloatClass::NO_SUBNORMAL;
    }
    FloatClass::from_bits(out)
}

fn is_neg_zero(m: &Module, v: V) -> bool {
    m.f32_bits(v) == Some(0x8000_0000)
}

pub(super) fn is_any_zero(m: &Module, v: V) -> bool {
    m.f32_bits(v).is_some_and(|bits| bits & 0x7FFF_FFFF == 0)
}

fn eval_inst(m: &Module, i: u32, facts: &FloatFacts, reachable: &[bool]) -> FloatClass {
    let inst = &m.insts[i as usize];
    if !matches!(m.types[inst.ty.0 as usize], TypeDef::Float) {
        return FloatClass::UNKNOWN;
    }
    match &inst.op {
        Op::Phi(incoming) => {
            let mut acc = FloatClass::ALL;
            let mut any = false;
            for &(v, from) in incoming {
                if !reachable.get(from).copied().unwrap_or(false) {
                    continue;
                }
                if v == V::Inst(i) {
                    continue;
                }
                any = true;
                acc = acc.join(facts.of(m, v));
            }
            if any { acc } else { FloatClass::UNKNOWN }
        }
        Op::Select(_, t, f) => facts.of(m, *t).join(facts.of(m, *f)),
        Op::Cast(Cast::UiToFp, _) => {
            // `u64::MAX` fits in finite positive `f32` (`~1.84e19 < f32::MAX`);
            // `0` converts to `+0.0` (sign bit 0), all non-zero integers are `>= 1.0`.
            FloatClass::from_bits(
                FloatClass::NO_NAN
                    | FloatClass::NO_INF
                    | FloatClass::NO_NEG
                    | FloatClass::NO_NEG_NZ
                    | FloatClass::NO_SUBNORMAL,
            )
        }
        Op::Cast(Cast::SiToFp, _) => {
            FloatClass::from_bits(FloatClass::NO_NAN | FloatClass::NO_INF | FloatClass::NO_SUBNORMAL)
        }
        Op::Cast(Cast::Bitcast, v) => match m.int_k(*v) {
            Some((32, bits)) => FloatClass::from_f32_bits(bits as u32),
            _ => FloatClass::UNKNOWN,
        },
        Op::Bin(Bin::Add, a, b) => class_fadd(facts.of(m, *a), facts.of(m, *b)),
        Op::Bin(Bin::Sub, a, b) => {
            let cb = facts.of(m, *b);
            if is_neg_zero(m, *a) {
                // Exact IEEE-754 negation `fsub(-0.0, b)` flips only the sign bit.
                FloatClass::from_bits(
                    cb.0 & (FloatClass::NO_NAN | FloatClass::NO_INF | FloatClass::NO_ZERO | FloatClass::NO_SUBNORMAL),
                )
            } else {
                let ca = facts.of(m, *a);
                if ca.no_nan() && cb.no_nan() && ca.no_inf() && cb.no_inf() {
                    FloatClass::from_bits(FloatClass::NO_NAN)
                } else {
                    FloatClass::UNKNOWN
                }
            }
        }
        Op::Bin(Bin::Mul, a, b) => class_fmul(facts.of(m, *a), facts.of(m, *b)),
        Op::Call(f, args) => {
            let name = m.funcs[*f as usize].name.as_str();
            let Some((_, opcode)) = args.first().and_then(|&v| m.int_k(v)) else {
                return FloatClass::UNKNOWN;
            };
            match (name, opcode, args.len()) {
                ("dx.op.unary.f32", 6, 2) => {
                    // `FAbs`: clears sign bit on numeric values; DXIL leaves the
                    // NaN bit pattern unspecified, so gate `NO_NEG` on `no_nan`.
                    let cx = facts.of(m, args[1]);
                    let mut out = FloatClass::NO_NEG_NZ
                        | (cx.0
                            & (FloatClass::NO_NAN
                                | FloatClass::NO_INF
                                | FloatClass::NO_ZERO
                                | FloatClass::NO_SUBNORMAL));
                    if cx.no_nan() {
                        out |= FloatClass::NO_NEG;
                    }
                    FloatClass::from_bits(out)
                }
                ("dx.op.unary.f32", 7, 2) => {
                    // `Saturate`: DXIL clamps to `[0.0, 1.0]` with `NaN -> 0.0`;
                    // keep `NO_NEG` unset conservatively in case `-0.0` survives,
                    // and preserve `NO_SUBNORMAL` only when input cannot be subnormal.
                    let cx = facts.of(m, args[1]);
                    FloatClass::from_bits(
                        FloatClass::NO_NAN
                            | FloatClass::NO_INF
                            | FloatClass::NO_NEG_NZ
                            | (cx.0 & FloatClass::NO_SUBNORMAL),
                    )
                }
                ("dx.op.unary.f32", 12 | 13, 2) => {
                    // `Cos` / `Sin`: finite input -> finite output in `[-1, 1]`.
                    let cx = facts.of(m, args[1]);
                    if cx.no_nan() && cx.no_inf() {
                        FloatClass::from_bits(FloatClass::NO_NAN | FloatClass::NO_INF)
                    } else {
                        FloatClass::UNKNOWN
                    }
                }
                ("dx.op.unary.f32", 21, 2) => {
                    // `Exp` (`2^x`): non-NaN input -> `[+0.0, +Inf]` (sign bit 0; may be subnormal).
                    let cx = facts.of(m, args[1]);
                    if cx.no_nan() {
                        FloatClass::from_bits(FloatClass::NO_NAN | FloatClass::NO_NEG | FloatClass::NO_NEG_NZ)
                    } else {
                        FloatClass::UNKNOWN
                    }
                }
                ("dx.op.unary.f32", 22, 2) => {
                    // `Frc`: finite input -> `[0.0, 1.0)` (may be subnormal).
                    let cx = facts.of(m, args[1]);
                    if cx.no_nan() && cx.no_inf() {
                        FloatClass::from_bits(FloatClass::NO_NAN | FloatClass::NO_INF | FloatClass::NO_NEG_NZ)
                    } else {
                        FloatClass::UNKNOWN
                    }
                }
                ("dx.op.unary.f32", 24, 2) => {
                    // `Sqrt`: `sqrt(2^-149) = 2^-74.5 >> MIN_POSITIVE`, so output is
                    // never subnormal for any `f32` input; `sqrt(>= 0)` is never NaN.
                    let cx = facts.of(m, args[1]);
                    let mut out = FloatClass::NO_SUBNORMAL;
                    if cx.no_nan() && cx.no_neg_nz() {
                        out |= FloatClass::NO_NAN | FloatClass::NO_NEG_NZ;
                        if cx.no_neg() {
                            out |= FloatClass::NO_NEG;
                        }
                    }
                    if cx.no_inf() {
                        out |= FloatClass::NO_INF;
                    }
                    if cx.no_zero() {
                        out |= FloatClass::NO_ZERO;
                    }
                    FloatClass::from_bits(out)
                }
                ("dx.op.unary.f32", 25, 2) => {
                    // `Rsqrt`: for finite `x` with sign bit 0 (`[+0.0, f32::MAX]`),
                    // `rsqrt(x) >= 5.42e-20` or `+Inf` (never NaN, negative, zero, or subnormal).
                    let cx = facts.of(m, args[1]);
                    if cx.no_nan() && cx.no_inf() && cx.no_neg() {
                        FloatClass::from_bits(
                            FloatClass::NO_NAN
                                | FloatClass::NO_NEG
                                | FloatClass::NO_NEG_NZ
                                | FloatClass::NO_ZERO
                                | FloatClass::NO_SUBNORMAL,
                        )
                    } else {
                        FloatClass::UNKNOWN
                    }
                }
                ("dx.op.unary.f32", 26..=29, 2) => {
                    // `Round_ne`, `Round_ni` (floor), `Round_pi` (ceil), `Round_z` (trunc):
                    // integral values are never subnormal; gate `NO_NEG` on `no_nan` in case
                    // canonical `NaN` carries sign bit 1.
                    let cx = facts.of(m, args[1]);
                    let mut out = FloatClass::NO_SUBNORMAL
                        | (cx.0 & (FloatClass::NO_NAN | FloatClass::NO_INF | FloatClass::NO_NEG_NZ));
                    if cx.no_nan() && cx.no_neg() {
                        out |= FloatClass::NO_NEG;
                    }
                    FloatClass::from_bits(out)
                }
                ("dx.op.binary.f32", 35, 3) => class_fmax(facts.of(m, args[1]), facts.of(m, args[2])),
                ("dx.op.binary.f32", 36, 3) => class_fmin(facts.of(m, args[1]), facts.of(m, args[2])),
                ("dx.op.tertiary.f32", 46, 4) => {
                    // `FMad(a, b, c) = a * b + c`
                    class_fadd(class_fmul(facts.of(m, args[1]), facts.of(m, args[2])), facts.of(m, args[3]))
                }
                _ => FloatClass::UNKNOWN,
            }
        }
        _ => FloatClass::UNKNOWN,
    }
}

/// Forward monotone fixed-point analysis over reachable blocks in reverse
/// postorder (`order`). Bounded to a fixed iteration cap; any non-converged
/// phi conservatively falls back to [`FloatClass::UNKNOWN`].
pub(super) fn analyze(m: &Module, order: &[usize]) -> FloatFacts {
    let mut reachable = vec![false; m.blocks.len()];
    for &b in order {
        reachable[b] = true;
    }
    let mut facts = FloatFacts { insts: vec![FloatClass::UNKNOWN; m.insts.len()] };
    // Optimistically seed all reachable `f32` instructions at `ALL` (top of
    // the monotone bitset lattice) so loop-carried invariants (e.g.
    // `x = phi(1.0, x + 1.0)`) converge to their greatest sound fixed point.
    for &b in order {
        for &i in m.blocks[b].phis.iter().chain(&m.blocks[b].body) {
            if matches!(m.types[m.insts[i as usize].ty.0 as usize], TypeDef::Float) {
                facts.insts[i as usize] = FloatClass::ALL;
            }
        }
    }
    const MAX_ITERS: usize = 16;
    let mut converged = false;
    for _ in 0..MAX_ITERS {
        let mut changed = false;
        for &b in order {
            for &p in &m.blocks[b].phis {
                let next = eval_inst(m, p, &facts, &reachable);
                if next != facts.insts[p as usize] {
                    facts.insts[p as usize] = next;
                    changed = true;
                }
            }
            for &i in &m.blocks[b].body {
                let next = eval_inst(m, i, &facts, &reachable);
                if next != facts.insts[i as usize] {
                    facts.insts[i as usize] = next;
                    changed = true;
                }
            }
        }
        if !changed {
            converged = true;
            break;
        }
    }
    if !converged {
        // Conservative fallback if a deeply nested phi cycle did not stabilize
        // within the cap: reset all instructions to UNKNOWN and run one forward sweep.
        facts.insts.fill(FloatClass::UNKNOWN);
        for &b in order {
            for &i in &m.blocks[b].body {
                facts.insts[i as usize] = eval_inst(m, i, &facts, &reachable);
            }
        }
    }
    facts
}

/// If `v` is `Op::Cmp(pred::OEQ, x, ±0.0)` (or `Op::Cmp(pred::OEQ, ±0.0, x)`),
/// returns `Some(x)`.
fn oeq_zero_operand(m: &Module, v: V) -> Option<V> {
    let V::Inst(i) = v else { return None };
    let Op::Cmp(pred::OEQ, a, b) = m.insts[i as usize].op else {
        return None;
    };
    if is_any_zero(m, a) {
        Some(b)
    } else if is_any_zero(m, b) {
        Some(a)
    } else {
        None
    }
}

/// Whether `select(cond, +0.0, fmul(a, b))` is a `legacy_mul` guard whose two
/// operands `a` and `b` are both proven finite, non-negative (sign bit 0), and
/// non-subnormal (`is_finite_non_neg_no_subnormal`), making plain `fmul(a, b)`
/// bit-exact under both FTZ and preserve-denorm modes.
pub(super) fn fold_finite_non_neg_legacy_mul(
    m: &Module,
    facts: &FloatFacts,
    cond: V,
    t: V,
    f: V,
) -> Option<V> {
    if m.f32_bits(t) != Some(0) {
        return None;
    }
    let V::Inst(fi) = f else { return None };
    if !matches!(m.types[m.insts[fi as usize].ty.0 as usize], TypeDef::Float) {
        return None;
    }
    let Op::Bin(Bin::Mul, a, b) = m.insts[fi as usize].op else {
        return None;
    };
    if !(facts.of(m, a).is_finite_non_neg_no_subnormal()
        && facts.of(m, b).is_finite_non_neg_no_subnormal())
    {
        return None;
    }
    // Single-operand zero guard: `select(OEQ(x, ±0.0), +0.0, fmul(a, b))` with `x == a || x == b`.
    if let Some(x) = oeq_zero_operand(m, cond)
        && (x == a || x == b)
    {
        return Some(f);
    }
    // Two-operand zero guard: `select(OEQ(a, ±0.0) | OEQ(b, ±0.0), +0.0, fmul(a, b))`.
    if let V::Inst(ci) = cond
        && let Op::Bin(Bin::Or, c1, c2) = m.insts[ci as usize].op
        && let (Some(x1), Some(x2)) = (oeq_zero_operand(m, c1), oeq_zero_operand(m, c2))
        && ((x1 == a && x2 == b) || (x1 == b && x2 == a))
    {
        return Some(f);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::emit::bitcode::{Attr, Term, opt};

    fn make_legacy_mul(m: &mut Module, b: usize, a: V, y: V) -> V {
        let zero = m.f32(0);
        let mul = m.bin(b, Bin::Mul, a, y);
        let az = m.cmp(b, pred::OEQ, a, zero);
        let bz = m.cmp(b, pred::OEQ, y, zero);
        let or = m.bin(b, Bin::Or, az, bz);
        m.select(b, or, zero, mul)
    }

    #[test]
    fn float_class_constants_and_monotone_phi_loops() {
        // Constants: +2.0, -2.0, +0.0, -0.0, +subnormal, +Inf, NaN
        let pos = FloatClass::from_f32_bits(2.0f32.to_bits());
        assert!(pos.is_finite_non_neg_no_subnormal() && pos.no_zero());
        let neg = FloatClass::from_f32_bits((-2.0f32).to_bits());
        assert!(
            neg.no_nan()
                && neg.no_inf()
                && !neg.no_neg()
                && !neg.no_neg_nz()
                && neg.no_zero()
                && neg.no_subnormal()
        );
        let pzero = FloatClass::from_f32_bits(0);
        assert!(pzero.is_finite_non_neg_no_subnormal() && !pzero.no_zero());
        let nzero = FloatClass::from_f32_bits(0x8000_0000);
        assert!(
            nzero.no_nan()
                && nzero.no_inf()
                && !nzero.no_neg()
                && nzero.no_neg_nz()
                && !nzero.no_zero()
                && nzero.no_subnormal()
        );
        let psub = FloatClass::from_f32_bits(1);
        assert!(
            psub.no_nan()
                && psub.no_inf()
                && psub.no_neg()
                && psub.no_neg_nz()
                && !psub.no_zero()
                && !psub.no_subnormal()
                && !psub.is_finite_non_neg_no_subnormal()
        );
        let pinf = FloatClass::from_f32_bits(f32::INFINITY.to_bits());
        assert!(pinf.no_nan() && !pinf.no_inf() && pinf.no_neg() && pinf.no_zero() && pinf.no_subnormal());
        let nan = FloatClass::from_f32_bits(f32::NAN.to_bits());
        assert!(!nan.no_nan() && nan.no_inf() && nan.no_zero() && nan.no_subnormal());

        // Finding #3: `+0 * +Inf` may produce a negative-sign NaN -> must NOT set `NO_NEG` or `NO_NEG_NZ`.
        let zero_times_inf = class_fmul(pzero, pinf);
        assert!(!zero_times_inf.no_nan() && !zero_times_inf.no_neg() && !zero_times_inf.no_neg_nz());

        // Finding #1: `FMax(abs(NaN), -1.0)` returns `-1.0` -> must NOT set `NO_NEG_NZ`.
        let abs_unk = FloatClass::from_bits(FloatClass::NO_NEG | FloatClass::NO_NEG_NZ);
        let neg_one = FloatClass::from_f32_bits((-1.0f32).to_bits());
        let fmax_nan_neg = class_fmax(abs_unk, neg_one);
        assert!(!fmax_nan_neg.no_neg_nz() && !fmax_nan_neg.no_neg());
        // `FMax(+0.0, unknown)` must also NOT set `NO_NEG_NZ` (FTZ negative-subnormal tie).
        assert!(!class_fmax(pzero, FloatClass::UNKNOWN).no_neg_nz());
        // `FMax(pos_NaN, pos_NaN)` may return a negative-sign canonical NaN -> must NOT set `NO_NEG`.
        let pos_nan = FloatClass::from_f32_bits(0x7FC0_0000);
        assert!(!class_fmax(pos_nan, pos_nan).no_neg());
        assert!(!class_fmin(pos_nan, pos_nan).no_neg());

        // Loop phis:
        // - `p_inc = phi(1.0, p_inc + 1.0)` -> NO_NAN | NO_NEG | NO_NEG_NZ | NO_ZERO (not NO_INF!)
        // - `p_sub = phi(1.0, p_sub - 1.0)` -> UNKNOWN
        // - `p_halve = phi(1.0, p_halve * 0.5)` -> NO_NAN | NO_NEG | NO_NEG_NZ (drops NO_ZERO due to underflow!)
        // - `p_unk = phi(1.0, load)` -> UNKNOWN
        let mut m = Module::default();
        let f32t = m.float();
        let i1t = m.int(1);
        let void = m.void();
        let src_ty = m.func_ty(f32t, vec![]);
        let cond_ty = m.func_ty(i1t, vec![]);
        let sink_ty = m.func_ty(void, vec![f32t]);
        let src = m.function("test.src", src_ty, None, false);
        let cond_fn = m.function("test.cond", cond_ty, None, false);
        let sink = m.function("test.sink", sink_ty, None, false);

        let entry = m.new_block();
        let header = m.new_block();
        let exit = m.new_block();
        let one = m.f32(1.0f32.to_bits());
        let half = m.f32(0.5f32.to_bits());
        let unk = m.call(entry, src, vec![]);
        m.terminate(entry, Term::Br(header));

        let p_inc = m.phi(header, f32t);
        let p_sub = m.phi(header, f32t);
        let p_halve = m.phi(header, f32t);
        let p_unk = m.phi(header, f32t);
        let inc_next = m.bin(header, Bin::Add, p_inc, one);
        let sub_next = m.bin(header, Bin::Sub, p_sub, one);
        let halve_next = m.bin(header, Bin::Mul, p_halve, half);
        let c = m.call(header, cond_fn, vec![]);
        m.terminate(header, Term::CondBr(c, header, exit));
        m.set_phi(p_inc, vec![(one, entry), (inc_next, header)]);
        m.set_phi(p_sub, vec![(one, entry), (sub_next, header)]);
        m.set_phi(p_halve, vec![(one, entry), (halve_next, header)]);
        m.set_phi(p_unk, vec![(one, entry), (unk, header)]);
        for v in [p_inc, p_sub, p_halve, p_unk] {
            m.call(exit, sink, vec![v]);
        }
        m.terminate(exit, Term::Ret);

        let facts = analyze(&m, &[entry, header, exit]);
        let c_inc = facts.of(&m, p_inc);
        assert!(c_inc.no_nan() && !c_inc.no_inf() && c_inc.no_neg() && c_inc.no_zero());
        assert_eq!(facts.of(&m, p_sub), FloatClass::UNKNOWN);
        let c_halve = facts.of(&m, p_halve);
        assert!(c_halve.no_nan() && !c_halve.no_inf() && c_halve.no_neg() && !c_halve.no_zero());
        assert_eq!(facts.of(&m, p_unk), FloatClass::UNKNOWN);
    }

    #[test]
    fn opt_folds_legacy_mul_from_fnz_and_finite_non_neg_producers() {
        let mut m = Module::default();
        let f32t = m.float();
        let i32t = m.int(32);
        let i1t = m.int(1);
        let void = m.void();
        let src_f_ty = m.func_ty(f32t, vec![]);
        let src_i_ty = m.func_ty(i32t, vec![]);
        let src_b_ty = m.func_ty(i1t, vec![]);
        let sink_ty = m.func_ty(void, vec![f32t]);
        let unary_ty = m.func_ty(f32t, vec![i32t, f32t]);
        let binary_ty = m.func_ty(f32t, vec![i32t, f32t, f32t]);
        let src_f = m.function("test.f", src_f_ty, None, false);
        let src_i = m.function("test.i", src_i_ty, None, false);
        let src_b = m.function("test.b", src_b_ty, None, false);
        let sink = m.function("test.sink", sink_ty, None, false);
        let unary = m.function("dx.op.unary.f32", unary_ty, Some(Attr::ReadNone), false);
        let binary = m.function("dx.op.binary.f32", binary_ty, Some(Attr::ReadNone), false);

        let b = m.new_block();
        let x = m.call(b, src_f, vec![]);
        let y = m.call(b, src_f, vec![]);
        let u0 = m.call(b, src_i, vec![]);
        let u1 = m.call(b, src_i, vec![]);
        let cond = m.call(b, src_b, vec![]);
        let one = m.f32(1.0f32.to_bits());
        let eps = m.f32(1e-5f32.to_bits());
        let k_abs = m.i32(6);
        let k_sat = m.i32(7);
        let k_fmax = m.i32(35);

        // 1. Both NO_ZERO (`max(x, 1.0)` and `abs(y) + 1e-5`) -> plain FMul (0 cmp/select).
        let nz_a = m.call(b, binary, vec![k_fmax, x, one]);
        let abs_y = m.call(b, unary, vec![k_abs, y]);
        let nz_b = m.bin(b, Bin::Add, abs_y, eps);
        let r_both_nz = make_legacy_mul(&mut m, b, nz_a, nz_b);

        // 2. One NO_ZERO (`saturate(x) + 1e-5`) and one UNKNOWN (`y`) -> single OEQ(y, 0.0) + Select.
        let sat_x = m.call(b, unary, vec![k_sat, x]);
        let nz_sat = m.bin(b, Bin::Add, sat_x, eps);
        let r_one_nz = make_legacy_mul(&mut m, b, nz_sat, y);

        // 3. Both FINITE | NO_NEG (`uitofp(u0)` and `uitofp(u1)`) -> plain FMul (0 cmp/select).
        let fp_u0 = m.cast(b, Cast::UiToFp, u0, f32t);
        let fp_u1 = m.cast(b, Cast::UiToFp, u1, f32t);
        let r_both_u = make_legacy_mul(&mut m, b, fp_u0, fp_u1);

        // 4. Signed `sitofp(u0)` * `sitofp(u1)` -> stays 2-OEQ + Or + Select (`-1.0 * +0.0` sign!).
        let fp_s0 = m.cast(b, Cast::SiToFp, u0, f32t);
        let fp_s1 = m.cast(b, Cast::SiToFp, u1, f32t);
        let r_signed = make_legacy_mul(&mut m, b, fp_s0, fp_s1);

        // 5. `select(cond, max(x, 1.0), y)` joins NO_ZERO & UNKNOWN -> UNKNOWN -> stays 2-OEQ + Or + Select.
        let joined = m.select(b, cond, nz_a, y);
        let r_joined = make_legacy_mul(&mut m, b, joined, x);

        // 6. Regression (Finding #1): `max(abs(x), -1.0) + 1.0` can be `0.0` when `x = NaN`!
        //    `legacy_mul(max(abs(x), -1.0) + 1.0, y)` MUST keep its 2-OEQ + Or guard.
        let abs_x = m.call(b, unary, vec![k_abs, x]);
        let neg_one = m.f32((-1.0f32).to_bits());
        let max_nan_neg = m.call(b, binary, vec![k_fmax, abs_x, neg_one]);
        let maybe_zero = m.bin(b, Bin::Add, max_nan_neg, one);
        let r_fmax_nan = make_legacy_mul(&mut m, b, maybe_zero, y);

        // 7. Regression (Finding #2): positive subnormal (`2^-127`, `0x0040_0000`) joined with `1.0`
        //    is finite and sign-bit 0, but NOT `NO_SUBNORMAL` -> `legacy_mul(sub, 2.0)` MUST keep guard!
        let sub_const = m.f32(0x0040_0000);
        let two = m.f32(2.0f32.to_bits());
        let maybe_sub = m.select(b, cond, sub_const, one);
        let r_subnormal = make_legacy_mul(&mut m, b, maybe_sub, two);

        // 8. Regression (Round 2): `FAbs(NaN)` leaves NaN sign bit unspecified -> must NOT set `NO_NEG`.
        let nan_const = m.f32(f32::NAN.to_bits());
        let fabs_nan = m.call(b, unary, vec![k_abs, nan_const]);
        let facts_before = analyze(&m, &[b]);
        assert!(!facts_before.of(&m, fabs_nan).no_neg());
        assert!(facts_before.of(&m, fabs_nan).no_neg_nz());

        // 9. Regression (Round 2): constant `OEQ(subnormal, +0.0)` must NOT fold under IEEE semantics
        //    because FTZ treats the subnormal as zero (`subnormal * +Inf` must keep its zero guard).
        let pinf = m.f32(f32::INFINITY.to_bits());
        let r_const_sub_inf = make_legacy_mul(&mut m, b, sub_const, pinf);

        for v in [
            r_both_nz,
            r_one_nz,
            r_both_u,
            r_signed,
            r_joined,
            r_fmax_nan,
            r_subnormal,
            r_const_sub_inf,
        ] {
            m.call(b, sink, vec![v]);
        }
        m.terminate(b, Term::Ret);
        m.optimise(opt::MODULE);

        let sink_args: Vec<V> = m.blocks[b]
            .body
            .iter()
            .filter_map(|&i| match &m.insts[i as usize].op {
                Op::Call(f, args) if m.funcs[*f as usize].name == "test.sink" => Some(args[0]),
                _ => None,
            })
            .collect();
        assert_eq!(sink_args.len(), 8);

        // 1 & 3: folded directly to `Op::Bin(Bin::Mul, ..)`.
        assert!(matches!(sink_args[0], V::Inst(i) if matches!(m.insts[i as usize].op, Op::Bin(Bin::Mul, ..))));
        assert!(matches!(sink_args[2], V::Inst(i) if matches!(m.insts[i as usize].op, Op::Bin(Bin::Mul, ..))));

        // 2, 7, & 8: single `OEQ(..., 0.0)` select (NO `Or`).
        // - For 7, `2.0` is NO_ZERO while `OEQ(maybe_sub, 0.0)` MUST remain.
        // - For 8, `+Inf` is NO_ZERO while `OEQ(sub_const, 0.0)` MUST NOT constant-fold!
        for idx in [1usize, 6, 7] {
            let V::Inst(si) = sink_args[idx] else { panic!("expected select for idx {idx}") };
            let Op::Select(ci, _, _) = m.insts[si as usize].op else { panic!("expected select for idx {idx}") };
            assert!(matches!(ci, V::Inst(oi) if matches!(m.insts[oi as usize].op, Op::Cmp(pred::OEQ, ..))));
        }

        // 4, 5, & 6: kept 2-OEQ `Or` guard.
        for idx in [3usize, 4, 5] {
            let V::Inst(si) = sink_args[idx] else { panic!("expected select for idx {idx}") };
            let Op::Select(ci, _, _) = m.insts[si as usize].op else { panic!("expected select for idx {idx}") };
            assert!(matches!(ci, V::Inst(oi) if matches!(m.insts[oi as usize].op, Op::Bin(Bin::Or, ..))));
        }
    }
}
