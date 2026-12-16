//! VIcious visual brand ("After Sunset") color contract, transfer math,
//! layout grid, and typography metrics.
//!
//! Straight sRGB RGBA8 values are authoritative. All linear BT.709, BT.2020,
//! ST 2084 PQ10, scRGB, and contrast helpers operate strictly in linear light
//! with single premultiplication after linearization.

/// Straight sRGB RGBA8 color token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rgba8(pub u8, pub u8, pub u8, pub u8);

impl Rgba8 {
    /// Pack as `0xAABBGGRR` (`R` in low byte) for GPU instance records.
    pub const fn pack(self) -> u32 {
        (self.0 as u32) | ((self.1 as u32) << 8) | ((self.2 as u32) << 16) | ((self.3 as u32) << 24)
    }

    pub const fn with_alpha(self, alpha: u8) -> Self {
        Self(self.0, self.1, self.2, alpha)
    }

    /// Straight linear BT.709 RGB and unit alpha.
    pub fn linear(self) -> [f32; 4] {
        [
            srgb_u8_to_linear(self.0),
            srgb_u8_to_linear(self.1),
            srgb_u8_to_linear(self.2),
            self.3 as f32 / 255.0,
        ]
    }

    /// Premultiplied linear BT.709 RGBA.
    pub fn premul_linear(self) -> [f32; 4] {
        let [r, g, b, a] = self.linear();
        [r * a, g * a, b * a, a]
    }
}

// ---------------------------------------------------------------------------
// 22-token "After Sunset" color contract (straight sRGB, D65)
// ---------------------------------------------------------------------------

pub const CANVAS: Rgba8 = Rgba8(17, 10, 34, 255); // #110A22
pub const SCRIM: Rgba8 = Rgba8(17, 10, 34, 166); // #110A22 @ 166
pub const GLASS: Rgba8 = Rgba8(28, 17, 54, 230); // #1C1136 @ 230
pub const RAIL: Rgba8 = Rgba8(17, 10, 34, 240); // #110A22 @ 240
pub const INK: Rgba8 = Rgba8(23, 14, 46, 255); // #170E2E (opaque reading field)
pub const RAISED: Rgba8 = Rgba8(33, 20, 62, 255); // #21143E (opaque group field)
pub const SELECTED: Rgba8 = Rgba8(43, 26, 82, 255); // #2B1A52 (opaque active row)
pub const HAIRLINE: Rgba8 = Rgba8(101, 84, 139, 148); // #65548B @ 148
pub const GRID: Rgba8 = Rgba8(142, 126, 187, 76); // #8E7EBB @ 76
pub const BOUNDARY: Rgba8 = Rgba8(162, 146, 204, 255); // #A292CC
pub const TEXT: Rgba8 = Rgba8(248, 246, 255, 255); // #F8F6FF
pub const DUSK: Rgba8 = Rgba8(184, 173, 216, 255); // #B8ADD8
pub const FOCUS: Rgba8 = Rgba8(255, 46, 147, 255); // #FF2E93
pub const PINK: Rgba8 = Rgba8(255, 77, 184, 255); // #FF4DB8
pub const HALO: Rgba8 = Rgba8(255, 46, 147, 26); // #FF2E93 @ 26
pub const AQUA: Rgba8 = Rgba8(0, 229, 255, 255); // #00E5FF
pub const TRACE: Rgba8 = Rgba8(24, 216, 240, 255); // #18D8F0
pub const LIVE: Rgba8 = Rgba8(82, 245, 196, 255); // #52F5C4
pub const RESET: Rgba8 = Rgba8(255, 209, 102, 255); // #FFD166
pub const RESTART: Rgba8 = Rgba8(255, 138, 91, 255); // #FF8A5B
pub const DANGER: Rgba8 = Rgba8(255, 70, 133, 255); // #FF4685
pub const SUN: Rgba8 = Rgba8(255, 175, 120, 255); // #FFAF78

// ---------------------------------------------------------------------------
// Logical grid & geometry constants (1920x1080 design coordinates, 4-unit grid)
// ---------------------------------------------------------------------------

pub const SAFE_MARGIN: f32 = 24.0;
pub const PANEL_PAD: f32 = 20.0;
pub const SECTION_GAP: f32 = 16.0;
pub const ROW_PAD_X: f32 = 12.0;
pub const ICON_GAP: f32 = 8.0;
pub const UNIT_GAP: f32 = 4.0;

pub const RADIUS_CARD: f32 = 16.0;
pub const RADIUS_GROUP: f32 = 10.0;
pub const RADIUS_ROW: f32 = 8.0;
pub const RADIUS_KEYCAP: f32 = 6.0;

pub const FOCUS_BAR_W: f32 = 3.0;
pub const HALO_BAND_W: f32 = 4.0;
pub const MODIFIED_DOT_D: f32 = 6.0;

/// Compute isotropic UI scale from client height and DPI, then apply output ratio.
pub fn base_scale(client_h: u32, dpi: u32, output_h: u32) -> f32 {
    let ch = if client_h > 0 { client_h } else { output_h.max(1) };
    let d = if dpi > 0 { dpi } else { 96 };
    let client_scale = (ch as f32 / 1080.0).max(d as f32 / 96.0);
    let stretch = if client_h > 0 { output_h as f32 / client_h as f32 } else { 1.0 };
    (client_scale * stretch).clamp(0.5, 4.0)
}

/// Apply HUD user scale eighths (`4..=16`, `8` = `1.0x`) on top of `base_scale`.
pub fn hud_scale(client_h: u32, dpi: u32, output_h: u32, user_eighths: u32) -> f32 {
    let mult = user_eighths.clamp(4, 16) as f32 / 8.0;
    (base_scale(client_h, dpi, output_h) * mult).clamp(0.375, 4.0)
}

// ---------------------------------------------------------------------------
// Transfer functions & color math (matching `crates/larp-gpu/src/hdr/composite.hlsl`)
// ---------------------------------------------------------------------------

/// Row-major BT.709 -> BT.2020 linear matrix.
pub const BT709_TO_BT2020: [[f64; 3]; 3] = [
    [0.6274039, 0.3292830, 0.0433131],
    [0.0690973, 0.9195404, 0.0113623],
    [0.0163914, 0.0880133, 0.8955953],
];

const PQ_M1: f64 = 2610.0 / 16384.0;
const PQ_M2: f64 = 2523.0 / 32.0;
const PQ_C1: f64 = 3424.0 / 4096.0;
const PQ_C2: f64 = 2413.0 / 128.0;
const PQ_C3: f64 = 2392.0 / 128.0;

#[inline]
pub fn srgb_to_linear_f64(s: f64) -> f64 {
    let s = s.clamp(0.0, 1.0);
    if s <= 0.04045 {
        s / 12.92
    } else {
        ((s + 0.055) / 1.055).powf(2.4)
    }
}

#[inline]
pub fn linear_to_srgb_f64(c: f64) -> f64 {
    let c = c.clamp(0.0, 1.0);
    if c <= 0.0031308 {
        c * 12.92
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    }
}

#[inline]
pub fn srgb_u8_to_linear(b: u8) -> f32 {
    srgb_to_linear_f64(f64::from(b) / 255.0) as f32
}

#[inline]
pub fn linear_to_srgb_u8(c: f32) -> u8 {
    (linear_to_srgb_f64(f64::from(c)) * 255.0).round().clamp(0.0, 255.0) as u8
}

#[inline]
pub fn bt709_to_bt2020_nits(linear_709: [f64; 3], ui_white_nits: f64) -> [f64; 3] {
    let mut out = [0.0; 3];
    for (row, dst) in BT709_TO_BT2020.iter().zip(&mut out) {
        *dst = (row[0] * linear_709[0] + row[1] * linear_709[1] + row[2] * linear_709[2]) * ui_white_nits;
    }
    out
}

#[inline]
pub fn nits_to_pq(nits: f64) -> f64 {
    let y = (nits / 10_000.0).clamp(0.0, 1.0).powf(PQ_M1);
    ((PQ_C1 + PQ_C2 * y) / (1.0 + PQ_C3 * y)).powf(PQ_M2)
}

#[inline]
pub fn pq_to_nits(e: f64) -> f64 {
    let p = e.clamp(0.0, 1.0).powf(1.0 / PQ_M2);
    let num = (p - PQ_C1).max(0.0);
    let den = (PQ_C2 - PQ_C3 * p).max(1e-12);
    (num / den).powf(1.0 / PQ_M1) * 10_000.0
}

#[inline]
pub fn rgba8_to_pq10(c: Rgba8, ui_white_nits: f64) -> [u16; 3] {
    let lin = [
        srgb_to_linear_f64(f64::from(c.0) / 255.0),
        srgb_to_linear_f64(f64::from(c.1) / 255.0),
        srgb_to_linear_f64(f64::from(c.2) / 255.0),
    ];
    let nits = bt709_to_bt2020_nits(lin, ui_white_nits);
    [
        (nits_to_pq(nits[0]) * 1023.0).round().clamp(0.0, 1023.0) as u16,
        (nits_to_pq(nits[1]) * 1023.0).round().clamp(0.0, 1023.0) as u16,
        (nits_to_pq(nits[2]) * 1023.0).round().clamp(0.0, 1023.0) as u16,
    ]
}

/// Relative luminance `Y` in linear BT.709.
pub fn relative_luminance(c: Rgba8) -> f64 {
    let r = srgb_to_linear_f64(f64::from(c.0) / 255.0);
    let g = srgb_to_linear_f64(f64::from(c.1) / 255.0);
    let b = srgb_to_linear_f64(f64::from(c.2) / 255.0);
    0.2126 * r + 0.7152 * g + 0.0722 * b
}

/// WCAG 2.2 contrast ratio between two opaque colors.
pub fn contrast_ratio(a: Rgba8, b: Rgba8) -> f64 {
    let ya = relative_luminance(a);
    let yb = relative_luminance(b);
    let (hi, lo) = if ya >= yb { (ya, yb) } else { (yb, ya) };
    (hi + 0.05) / (lo + 0.05)
}

/// Generate the 256-entry linear-interpolated Sunset Rule RGBA8 strip (sRGB
/// encoded for upload to an `R8G8B8A8_UNORM_SRGB` 256x1 LUT texture).
///
/// Stops: Focus (0.00) -> Pink (0.23) -> Restart (0.55) -> Sun (0.78) -> Reset (1.00).
pub fn build_sunset_strip_srgb() -> [u8; 256 * 4] {
    const STOPS: [(f32, Rgba8); 5] = [
        (0.00, FOCUS),
        (0.23, PINK),
        (0.55, RESTART),
        (0.78, SUN),
        (1.00, RESET),
    ];
    let lin_stops: [(f32, [f32; 4]); 5] = STOPS.map(|(t, c)| (t, c.linear()));
    let mut out = [0u8; 256 * 4];
    for i in 0..256usize {
        let t = i as f32 / 255.0;
        let seg = lin_stops
            .windows(2)
            .find(|w| t <= w[1].0)
            .unwrap_or(&lin_stops[lin_stops.len() - 2..]);
        let (t0, c0) = seg[0];
        let (t1, c1) = seg[1];
        let u = if t1 > t0 { ((t - t0) / (t1 - t0)).clamp(0.0, 1.0) } else { 0.0 };
        let r = c0[0] + (c1[0] - c0[0]) * u;
        let g = c0[1] + (c1[1] - c0[1]) * u;
        let b = c0[2] + (c1[2] - c0[2]) * u;
        out[i * 4] = linear_to_srgb_u8(r);
        out[i * 4 + 1] = linear_to_srgb_u8(g);
        out[i * 4 + 2] = linear_to_srgb_u8(b);
        out[i * 4 + 3] = 255;
    }
    out
}

/// CPU reference composite for validating GPU shader output on nonlinear targets.
/// `scene_pq` is normalized `[0..1]` PQ, `ui_premul_709` is premultiplied linear BT.709 + alpha.
pub fn composite_pq_reference(scene_pq: [f64; 3], ui_premul_709: [f64; 4], ui_white_nits: f64) -> [f64; 3] {
    let a = ui_premul_709[3].clamp(0.0, 1.0);
    if a <= 0.0 {
        return scene_pq;
    }
    let ui_nits = bt709_to_bt2020_nits(
        [ui_premul_709[0], ui_premul_709[1], ui_premul_709[2]],
        ui_white_nits,
    );
    let mut out = [0.0; 3];
    for c in 0..3 {
        let dst_nits = if a >= 1.0 { 0.0 } else { pq_to_nits(scene_pq[c]) * (1.0 - a) };
        out[c] = nits_to_pq(dst_nits + ui_nits[c]);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_22_brand_tokens_match_pq10_test_vectors_at_203_nits() {
        let expected: &[(Rgba8, [u16; 3], &str)] = &[
            (CANVAS, [156, 134, 218], "Canvas"),
            (SCRIM, [156, 134, 218], "Scrim"),
            (GLASS, [198, 167, 277], "Glass"),
            (RAIL, [156, 134, 218], "Rail"),
            (INK, [180, 154, 255], "Ink"),
            (RAISED, [214, 180, 298], "Raised"),
            (SELECTED, [246, 205, 344], "Selected"),
            (HAIRLINE, [384, 361, 448], "Hairline"),
            (GRID, [456, 438, 514], "Grid"),
            (BOUNDARY, [484, 468, 535], "Boundary"),
            (TEXT, [587, 586, 593], "Text"),
            (DUSK, [515, 505, 550], "Dusk"),
            (FOCUS, [548, 364, 463], "Focus"),
            (PINK, [552, 399, 511], "Pink"),
            (HALO, [548, 364, 463], "Halo"),
            (AQUA, [470, 561, 590], "Aqua"),
            (TRACE, [459, 547, 576], "Trace"),
            (LIVE, [493, 577, 536], "Live"),
            (RESET, [576, 550, 426], "Reset"),
            (RESTART, [559, 471, 392], "Restart"),
            (DANGER, [550, 389, 445], "Danger"),
            (SUN, [567, 514, 440], "Sun"),
        ];
        for &(tok, pq, name) in expected {
            assert_eq!(rgba8_to_pq10(tok, 203.0), pq, "{name}");
        }
    }

    #[test]
    fn wcag_aaa_contrast_holds_across_opaque_reading_fields() {
        for bg in [INK, RAISED, SELECTED] {
            assert!(contrast_ratio(TEXT, bg) >= 14.29);
            assert!(contrast_ratio(DUSK, bg) >= 7.29);
            assert!(contrast_ratio(AQUA, bg) >= 9.94);
            assert!(contrast_ratio(TRACE, bg) >= 8.83);
            assert!(contrast_ratio(LIVE, bg) >= 11.08);
            assert!(contrast_ratio(RESET, bg) >= 10.61);
            assert!(contrast_ratio(BOUNDARY, bg) >= 5.47);
        }
    }

    #[test]
    fn sunset_strip_endpoints_and_pq_zero_alpha_passthrough() {
        let strip = build_sunset_strip_srgb();
        assert_eq!(&strip[0..4], &[FOCUS.0, FOCUS.1, FOCUS.2, 255]);
        assert_eq!(&strip[255 * 4..256 * 4], &[RESET.0, RESET.1, RESET.2, 255]);
        let scene = [0.42, 0.61, 0.77];
        assert_eq!(composite_pq_reference(scene, [0.0, 0.0, 0.0, 0.0], 203.0), scene);
        // Opaque UI ignores scene completely and matches exact PQ encoding.
        let pq_text = composite_pq_reference([0.95, 0.95, 0.95], TEXT.premul_linear().map(f64::from), 203.0);
        let codes = pq_text.map(|v| (v * 1023.0).round() as u16);
        assert_eq!(codes, [587, 586, 593]);
    }

    #[test]
    fn scaling_rules_match_design_table() {
        assert!((base_scale(1080, 96, 1080) - 1.0).abs() < 1e-4);
        assert!((base_scale(1440, 96, 1440) - 1.3333).abs() < 1e-3);
        assert!((base_scale(2160, 96, 2160) - 2.0).abs() < 1e-4);
        assert!((base_scale(2160, 192, 2160) - 2.0).abs() < 1e-4);
        assert!((hud_scale(1080, 96, 1080, 8) - 1.0).abs() < 1e-4);
        assert!((hud_scale(1080, 96, 1080, 12) - 1.5).abs() < 1e-4);
    }
}
