//! `LARP_F16_NATIVE`: the console's 16-bit float results, narrowed from the
//! f32 the lowering computes them in, by a shorter sequence that gives the
//! same bits as the emulation (`Lower::f16_emulated`) for every input.
//!
//! Ported from `skuza-oss/vodka` (`8c65543`, GPL-3.0-or-later).
//!
//! What the emulation costs: 43 operations per narrowing (round to nearest
//! even; 27 toward zero), most of them the path of results below the
//! smallest normal half (a variable shift with a sticky bit and a tie test),
//! and the infinity, overflow and NaN selects.
//!
//! The short form uses only operations whose result D3D fixes exactly:
//! integer arithmetic, bit casts, `Round_ne` / `Round_z` (to an integer,
//! exact by definition) and `fptoui` of an integer-valued float under 2^11.
//! It needs no device feature beyond SM 6.6.
//!
//! Modes (`LARP_F16_NATIVE`):
//! - unset, `""`, `1`, `on` (default): short exact form (19–24 ops).
//! - `0`, `off` (or any unrecognized value): 43-op / 27-op emulation.

#[cfg(test)]
use std::cell::Cell;

/// The mode of [`f16_native`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum F16Native {
    Off,
    Live,
}

impl F16Native {
    /// The switch's value for this mode.
    pub fn name(self) -> &'static str {
        match self {
            F16Native::Off => "0",
            F16Native::Live => "1",
        }
    }
}

/// The mode of a switch value (`None`: unset -> ON by default); the second is
/// the value when it is none of the known ones (then off).
fn parse(v: Option<&str>) -> (F16Native, Option<String>) {
    let Some(v) = v else {
        return (F16Native::Live, None);
    };
    let v = v.trim().to_ascii_lowercase();
    match v.as_str() {
        "0" | "off" => (F16Native::Off, None),
        "" | "1" | "on" => (F16Native::Live, None),
        _ => (F16Native::Off, Some(v)),
    }
}

/// The switch as set (read once), and the value it was set to when that is
/// none of the known ones (then off).
pub fn f16_native_setting() -> (F16Native, Option<&'static str>) {
    static SET: std::sync::OnceLock<(F16Native, Option<&'static str>)> = std::sync::OnceLock::new();
    *SET.get_or_init(|| {
        let v = std::env::var_os("LARP_F16_NATIVE");
        let (mode, unknown) = parse(v.as_ref().map(|v| v.to_string_lossy()).as_deref());
        (mode, unknown.map(|u| &*Box::leak(u.into_boxed_str())))
    })
}

#[cfg(test)]
thread_local! {
    static OVERRIDE: Cell<Option<F16Native>> = const { Cell::new(None) };
}

/// Temporarily overrides [`f16_native`] on the current thread for unit tests.
#[cfg(test)]
pub(crate) fn with_f16_native<R>(mode: F16Native, f: impl FnOnce() -> R) -> R {
    struct Reset(Option<F16Native>);
    impl Drop for Reset {
        fn drop(&mut self) {
            OVERRIDE.with(|c| c.set(self.0));
        }
    }
    let prev = OVERRIDE.with(|c| c.replace(Some(mode)));
    let _reset = Reset(prev);
    f()
}

/// The mode translations run in (`LARP_F16_NATIVE`).
pub fn f16_native() -> F16Native {
    #[cfg(test)]
    if let Some(m) = OVERRIDE.with(Cell::get) {
        return m;
    }
    f16_native_setting().0
}

/// Producing operations whose f32 result is always a half (or an infinity or
/// a NaN) when no output modifier scales it.
pub(crate) const EXACT_KINDS: &[&str] = &[
    "v_max_f16",
    "v_min_f16",
    "v_max3_f16",
    "v_min3_f16",
    "v_med3_f16",
    "v_trunc_f16",
    "v_floor_f16",
    "v_ceil_f16",
    "v_rndne_f16",
    "v_pk_max_f16",
    "v_pk_min_f16",
];

/// CPU models of the two emitted sequences, operation for operation as
/// `Lower::f16_emulated` and `Lower::f16_short` emit them (u32 wrapping
/// arithmetic; shifts as the hardware takes them, by the low 5 bits).
#[cfg(test)]
pub(crate) mod model {
    pub fn emulated(x: u32, rtz: bool) -> u32 {
        let t = x >> 16;
        let sign = t & 0x8000;
        let a = x & 0x7FFF_FFFF;
        let rebased = a.wrapping_sub(0x3800_0000);
        let normal = if rtz {
            rebased >> 13
        } else {
            let lsb = (rebased >> 13) & 1;
            let up = rebased.wrapping_add(0xFFF).wrapping_add(lsb);
            up >> 13
        };
        let (inf, big) = (0x7C00, if rtz { 0x7BFF } else { 0x7C00 });
        let normal = if normal >= inf { big } else { normal };
        let normal = if a == 0x7F80_0000 { inf } else { normal };
        let e = a >> 23;
        let s = 126u32.wrapping_sub(e);
        let s = if s > 31 { 31 } else { s };
        let mant = (a & 0x7F_FFFF) | 0x80_0000;
        let mant = if e == 0 { 0 } else { mant };
        let q = mant.wrapping_shr(s);
        let den = if rtz {
            q
        } else {
            let s1 = s.wrapping_sub(1);
            let half = mant.wrapping_shr(s1) & 1;
            let below = 1u32.wrapping_shl(s1).wrapping_sub(1);
            let rest = u32::from(mant & below != 0);
            let lsb = q & 1;
            let tie = rest | lsb;
            let up = half & tie;
            q.wrapping_add(up)
        };
        let small = a < 0x3880_0000;
        let r = if small { den } else { normal };
        let is_nan = a > 0x7F80_0000;
        let nan = ((a >> 13) & 0x3FF) | 0x7E00;
        let r = if is_nan { nan } else { r };
        r | sign
    }

    pub fn short(x: u32, rtz: bool, exact: bool) -> u32 {
        let t = x >> 16;
        let sign = t & 0x8000;
        let a = x & 0x7FFF_FFFF;
        let rebased = a.wrapping_sub(0x3800_0000);
        let normal = if exact || rtz {
            rebased >> 13
        } else {
            let lsb = (rebased >> 13) & 1;
            let up = rebased.wrapping_add(0xFFF).wrapping_add(lsb);
            up >> 13
        };
        let inf = 0x7C00;
        let over = normal >= inf;
        let normal = if rtz && !exact {
            let big = if over { 0x7BFF } else { normal };
            if a == 0x7F80_0000 { inf } else { big }
        } else if over {
            inf
        } else {
            normal
        };
        let small = a < 0x3880_0000;
        let scaled_bits = if small { a.wrapping_add(0x0C00_0000) } else { 0 };
        let f = f32::from_bits(scaled_bits);
        let f = if exact {
            f
        } else if rtz {
            f.trunc()
        } else {
            f.round_ties_even()
        };
        debug_assert!(
            f.is_finite() && (0.0..=1024.0).contains(&f),
            "fptoui input out of [0, 1024] for x={x:#010x}: {f}"
        );
        let den = f as u32;
        let r = if small { den } else { normal };
        let is_nan = a > 0x7F80_0000;
        let nan = ((a >> 13) & 0x3FF) | 0x7E00;
        let r = if is_nan { nan } else { r };
        r | sign
    }
}

#[cfg(test)]
mod tests {
    use super::model::{emulated, short};
    use super::{F16Native, parse};

    #[test]
    fn the_switch_parses_with_live_default() {
        assert_eq!(parse(None).0, F16Native::Live);
        assert_eq!(parse(Some("")).0, F16Native::Live);
        assert_eq!(parse(Some("0")).0, F16Native::Off);
        assert_eq!(parse(Some("off")).0, F16Native::Off);
        assert_eq!(parse(Some(" 1 ")).0, F16Native::Live);
        assert_eq!(parse(Some("ON")).0, F16Native::Live);
        let (mode, unknown) = parse(Some("yes"));
        assert_eq!(mode, F16Native::Off);
        assert_eq!(unknown.as_deref(), Some("yes"));
    }

    /// The f32 of half `h`, exactly, built in f64 (independent of both forms).
    fn widen(h: u32) -> u32 {
        let sign = (h & 0x8000) << 16;
        let e = (h >> 10) & 0x1F;
        let m = h & 0x3FF;
        if e == 0x1F {
            return sign | 0x7F80_0000 | m << 13;
        }
        let v = if e == 0 {
            f64::from(m) * 2f64.powi(-24)
        } else {
            f64::from(m + 1024) * 2f64.powi(e as i32 - 25)
        };
        (v as f32).to_bits() | sign
    }

    /// IEEE binary16 of the f32 `x`, from its exact value in f64: to nearest
    /// even, or toward zero (`rtz`: an overflow gives the largest half). As the
    /// console narrows: an f32 denormal reads as zero; a NaN keeps the top of
    /// its payload, quieted.
    fn ieee(x: u32, rtz: bool) -> u32 {
        let sign = (x >> 16) & 0x8000;
        let a = x & 0x7FFF_FFFF;
        if a > 0x7F80_0000 {
            return sign | 0x7E00 | ((a >> 13) & 0x3FF);
        }
        if a == 0x7F80_0000 {
            return sign | 0x7C00;
        }
        if a < 0x80_0000 {
            return sign;
        }
        sign | ieee_magnitude(f64::from(f32::from_bits(a)), rtz)
    }

    /// The binary16 bits of a finite `v >= 0` (no sign), rounded once from `v`.
    fn ieee_magnitude(v: f64, rtz: bool) -> u32 {
        if v.is_infinite() {
            return 0x7C00;
        }
        let round = |q: f64| if rtz { q.trunc() } else { q.round_ties_even() };
        if v < 2f64.powi(-14) {
            return round(v * 2f64.powi(24)) as u32;
        }
        let mut e = v.log2().floor() as i32;
        // (log2 of a value just under a power of two may round up)
        if 2f64.powi(e) > v {
            e -= 1;
        }
        let mut m = round(v / 2f64.powi(e - 10)) as u32;
        if m == 2048 {
            m = 1024;
            e += 1;
        }
        if e > 15 {
            return if rtz { 0x7BFF } else { 0x7C00 };
        }
        ((e + 15) as u32) << 10 | (m - 1024)
    }

    /// Every half, widened, narrows back to itself in every form; NaNs as the console's.
    #[test]
    fn every_half_round_trips_in_every_form() {
        for h in 0..=0xFFFFu32 {
            let x = widen(h);
            let nan = (h & 0x7FFF) > 0x7C00;
            let want = if nan { (h & 0x8000) | 0x7E00 | (h & 0x3FF) } else { h };
            for rtz in [false, true] {
                assert_eq!(ieee(x, rtz), want, "reference h={h:#06x} rtz={rtz}");
                assert_eq!(emulated(x, rtz), want, "emulation h={h:#06x} rtz={rtz}");
                assert_eq!(short(x, rtz, false), want, "short h={h:#06x} rtz={rtz}");
                assert_eq!(short(x, rtz, true), want, "short exact h={h:#06x} rtz={rtz}");
            }
        }
    }

    /// A fixed sample of f32 bit patterns: every top 19 bits (sign, exponent,
    /// top 10 mantissa bits) with the low 13 bits at the rounding edges and
    /// two pseudo-random values.
    fn sample() -> impl Iterator<Item = u32> {
        const LOW: [u32; 12] = [0, 1, 0x7FF, 0x800, 0x801, 0xFFE, 0xFFF, 0x1000, 0x1001, 0x17FF, 0x1800, 0x1FFF];
        let mut seed = 0x9E37_79B9u32;
        (0..1u32 << 19).flat_map(move |hi| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let r = seed >> 19;
            LOW.iter().copied().chain([r, r ^ 0x1555]).map(move |lo| hi << 13 | lo)
        })
    }

    /// The emulation is IEEE (to nearest even and toward zero) and the short
    /// form is the emulation, bit for bit, on the sample.
    #[test]
    fn sampled_f32_short_form_is_the_emulation_is_ieee() {
        for x in sample() {
            for rtz in [false, true] {
                let e = emulated(x, rtz);
                assert_eq!(e, ieee(x, rtz), "emulation vs IEEE x={x:#010x} rtz={rtz}");
                assert_eq!(short(x, rtz, false), e, "short vs emulation x={x:#010x} rtz={rtz}");
            }
        }
    }

    /// The exact form equals the emulation on every NaN payload (sampled) and infinity.
    #[test]
    fn exact_form_on_nans_and_infinities() {
        for m in (1..0x80_0000u32).step_by(7).chain([0x40_0000, 0x7F_FFFF, 0x1FFF, 0x2000]) {
            for s in [0, 0x8000_0000] {
                let x = s | 0x7F80_0000 | m;
                for rtz in [false, true] {
                    assert_eq!(short(x, rtz, true), emulated(x, rtz), "x={x:#010x} rtz={rtz}");
                }
            }
        }
        for x in [0x7F80_0000u32, 0xFF80_0000] {
            for rtz in [false, true] {
                assert_eq!(short(x, rtz, true), emulated(x, rtz));
            }
        }
    }

    /// Per producing operation: f32 results made as the lowering makes them
    /// (from halves, in f32), narrowed by both forms; the IEEE half operation
    /// on the exact values for sums, differences and products.
    #[test]
    fn per_operation_kind_sampled() {
        let f = |h: u32| f32::from_bits(widen(h));
        let mut seed = 0x1234_5678u32;
        let mut next = || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            seed >> 16
        };
        for _ in 0..400_000 {
            let (ha, hb, hc) = (next(), next(), next());
            let (a, b, c) = (f(ha), f(hb), f(hc));
            let nan_in = [ha, hb, hc].iter().any(|h| (h & 0x7FFF) > 0x7C00);
            let rounded: [(&str, f32); 7] = [
                ("v_add_f16", a + b),
                ("v_sub_f16", a - b),
                ("v_mul_f16", a * b),
                ("v_fma_f16", a.mul_add(b, c)),
                ("v_mad_f16", a * b + c),
                ("v_rcp_f16", 1.0 / a),
                ("v_sqrt_f16", a.abs().sqrt()),
            ];
            for (kind, r) in rounded {
                let x = r.to_bits();
                for rtz in [false, true] {
                    assert_eq!(short(x, rtz, false), emulated(x, rtz), "{kind} x={x:#010x} rtz={rtz}");
                }
                // Sums, differences and products of halves are exact in f64; f32 holds
                // 2 x 11 + 2 bits, so its rounding then ours is the IEEE half result.
                if !nan_in && matches!(kind, "v_add_f16" | "v_sub_f16" | "v_mul_f16") {
                    let (a, b) = (f64::from(a), f64::from(b));
                    let exact = match kind {
                        "v_add_f16" => a + b,
                        "v_sub_f16" => a - b,
                        _ => a * b,
                    };
                    if !exact.is_nan() {
                        let s = if exact.is_sign_negative() { 0x8000 } else { 0 };
                        let want = s | ieee_magnitude(exact.abs(), false);
                        assert_eq!(short(x, false, false), want, "{kind} IEEE x={x:#010x}");
                    }
                }
            }
            let exact_kinds: [(&str, f32); 7] = [
                ("v_max_f16", a.max(b)),
                ("v_min_f16", a.min(b)),
                ("v_med3_f16", a.max(b).min(a.min(b).max(c))),
                ("v_trunc_f16", a.trunc()),
                ("v_floor_f16", a.floor()),
                ("v_ceil_f16", a.ceil()),
                ("v_rndne_f16", a.round_ties_even()),
            ];
            for (kind, r) in exact_kinds {
                let x = r.to_bits();
                for rtz in [false, true] {
                    let e = emulated(x, rtz);
                    assert_eq!(short(x, rtz, true), e, "{kind} exact x={x:#010x} rtz={rtz}");
                    assert_eq!(short(x, rtz, false), e, "{kind} x={x:#010x} rtz={rtz}");
                }
            }
            // Any f32 (v_cvt_f16_f32, d16 loads, interpolation, v_cvt_pkrtz toward zero).
            let any = next() << 16 | next();
            for rtz in [false, true] {
                assert_eq!(short(any, rtz, false), emulated(any, rtz), "any x={any:#010x} rtz={rtz}");
            }
        }
    }

    /// Every f32 bit pattern, both roundings: `cargo test --release -p larp-shader
    /// -- --ignored f16_every_f32`.
    #[test]
    #[ignore = "2^32 inputs; run with --release"]
    fn f16_every_f32() {
        for x in 0..=u32::MAX {
            for rtz in [false, true] {
                assert_eq!(short(x, rtz, false), emulated(x, rtz), "x={x:#010x} rtz={rtz}");
            }
        }
    }
}
