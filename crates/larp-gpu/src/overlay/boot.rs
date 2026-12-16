//! Full-screen true-black OLED boot visual shown while initial pipelines
//! compile and while waiting for the first button press to enter the game.
//!
//! Design:
//! - True `#000000` OLED canvas (`ClearRenderTargetView` in SDR and HDR10 PQ10).
//! - Upright, anchored Event Horizon emblem (exact 5-circle SDF matching
//!   `docs/assets/logo.svg`) brought to life with a smooth entrance reveal,
//!   an orbiting accretion specular light sweep across the ruby crescent and
//!   silver horizon rim, a whisper-fine outer gravitational caustic arc, and a
//!   noise-free linear-light crimson-to-plum eclipse corona.
//! - Precision hairline progress rail with a soft gliding specular sheen and
//!   left/right-aligned analytical vector typography (zero horizontal jitter).
//! - Linear-light `[f32; 3]` rendering with a fast precomputed 4096-entry
//!   BT.2020 PQ10 LUT (zero per-pixel `powf`, zero dark-tone OLED banding).
//!
//! Disable with `LARP_BOOT_SCREEN=0`.

use std::f32::consts::{PI, TAU};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;

use super::Texel;

const PHASE_COMPILING: u8 = 0;
const PHASE_READY: u8 = 1;
const PHASE_FADING: u8 = 2;
const PHASE_DONE: u8 = 3;

/// Hold briefly after dismiss while the title transitions off its initial
/// screen, then dissolve smoothly to black.
const FADE_HOLD: Duration = Duration::from_millis(100);
const FADE_DURATION: Duration = Duration::from_millis(360);
/// Up to ~120 Hz animation cadence.
const FRAME_STEP: Duration = Duration::from_millis(8);

static ACTIVE: AtomicBool = AtomicBool::new(true);
static PHASE: AtomicU8 = AtomicU8::new(PHASE_COMPILING);
static MADE: AtomicU64 = AtomicU64::new(0);
static TOTAL: AtomicU64 = AtomicU64::new(0);

struct State {
    started: Instant,
    ready_at: Option<Instant>,
    fade_at: Option<Instant>,
    last_draw: Option<Instant>,
    last_frame: Option<Instant>,
    display_frac: f32,
    linear: Vec<[f32; 3]>,
    pq_lut: Option<(u32, Vec<u16>)>,
    output: (u32, u32, i32, Texel, u32),
    buffer: Option<(ID3D12Resource, D3D12_PLACED_SUBRESOURCE_FOOTPRINT)>,
}

// SAFETY: `ID3D12Resource` is free-threaded; all fields are guarded by `STATE`.
unsafe impl Send for State {}

static STATE: Mutex<Option<State>> = Mutex::new(None);

static ENABLED: OnceLock<bool> = OnceLock::new();

fn resolve_enabled(default_on: bool) -> bool {
    let on = match std::env::var("LARP_BOOT_SCREEN")
        .ok()
        .map(|v| v.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("0" | "off" | "false" | "no") => false,
        Some("1" | "on" | "true" | "yes") => true,
        _ => default_on,
    };
    if !on {
        PHASE.store(PHASE_DONE, Ordering::Release);
        ACTIVE.store(false, Ordering::Release);
        super::update_visible(0, super::VIS_BOOT);
    } else if PHASE.load(Ordering::Acquire) != PHASE_DONE {
        super::update_visible(super::VIS_BOOT, 0);
    }
    on
}

/// Configures whether the boot screen runs by default before the first present.
/// Unless `LARP_BOOT_SCREEN` explicitly overrides it, the boot screen is only
/// enabled when `-skipToIIS` is passed (auto-disabled when playing the intro).
pub fn configure(skip_to_iis: bool) {
    let _ = ENABLED.get_or_init(|| resolve_enabled(skip_to_iis));
}

/// Whether the boot screen feature is enabled (`LARP_BOOT_SCREEN`).
pub fn enabled() -> bool {
    *ENABLED.get_or_init(|| resolve_enabled(true))
}

/// Fast lock-free check for the present path.
#[inline]
pub fn active() -> bool {
    if ENABLED.get().is_none() {
        let _ = enabled();
    }
    super::visible().boot()
}

/// True once initial pipeline compilation has finished and the boot screen is
/// waiting for the user's first button/key/mouse press.
#[inline]
pub fn is_ready() -> bool {
    active() && PHASE.load(Ordering::Acquire) == PHASE_READY
}

/// Updates the shader/pipeline progress shown on the boot screen.
pub(crate) fn set_progress(made: u64, total: u64) {
    MADE.store(made, Ordering::Relaxed);
    TOTAL.store(total, Ordering::Relaxed);
}

/// Called when initial pipeline warmup finishes: transitions from compiling to
/// the ready prompt ("PRESS ANY BUTTON TO CONTINUE").
pub(crate) fn mark_ready() {
    if !enabled() {
        return;
    }
    if PHASE
        .compare_exchange(PHASE_COMPILING, PHASE_READY, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
    {
        let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(s) = guard.as_mut() {
            s.ready_at = Some(Instant::now());
        }
    }
}

/// Dismisses the boot screen after the user presses a button/key while ready.
pub fn dismiss() {
    if !enabled() {
        return;
    }
    let prev = PHASE.swap(PHASE_FADING, Ordering::AcqRel);
    if prev == PHASE_DONE {
        PHASE.store(PHASE_DONE, Ordering::Release);
        return;
    }
    if prev != PHASE_FADING {
        let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(s) = guard.as_mut() {
            s.fade_at = Some(Instant::now());
        }
    }
}

/// Clears `back` (in `D3D12_RESOURCE_STATE_RENDER_TARGET`) to pure `#000000`.
pub(crate) fn clear_black(host: &crate::host::Host, list: &ID3D12GraphicsCommandList, back: &ID3D12Resource) {
    let target = host.rtv(0, Some(back), None);
    // SAFETY: `back` is in render-target state and `target` is this thread's RTV slot 0.
    unsafe { list.ClearRenderTargetView(target, &[0.0, 0.0, 0.0, 1.0], None) };
}

/// Copies the centered animated boot widget into `back` (which must be in
/// `D3D12_RESOURCE_STATE_COPY_DEST`). Returns the upload buffer to retire once
/// the command list completes.
pub(crate) fn record(
    host: &crate::host::Host,
    list: &ID3D12GraphicsCommandList,
    back: &ID3D12Resource,
    format: DXGI_FORMAT,
    width: u32,
    height: u32,
    vis: super::Visible,
) -> Option<ID3D12Resource> {
    if !vis.boot() {
        return None;
    }
    let texel = texel(format)?;
    let now = Instant::now();
    let phase = PHASE.load(Ordering::Acquire);

    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let hdr_bits = crate::hdr::panel_look();
    let output = (width, height, format.0, texel, hdr_bits);
    let state = guard.get_or_insert_with(|| State {
        started: now,
        ready_at: (phase == PHASE_READY).then_some(now),
        fade_at: None,
        last_draw: None,
        last_frame: None,
        display_frac: 0.0,
        linear: Vec::new(),
        pq_lut: None,
        output,
        buffer: None,
    });

    if phase == PHASE_READY && state.ready_at.is_none() {
        state.ready_at = Some(now);
    }

    // Compute dissolve fade and release all memory once done.
    let fade = if phase == PHASE_FADING {
        let since = *state.fade_at.get_or_insert(now);
        let elapsed = now.saturating_duration_since(since);
        if elapsed >= FADE_HOLD + FADE_DURATION {
            PHASE.store(PHASE_DONE, Ordering::Release);
            ACTIVE.store(false, Ordering::Release);
            super::update_visible(0, super::VIS_BOOT);
            *guard = None;
            return None;
        }
        if elapsed <= FADE_HOLD {
            1.0
        } else {
            let u = (elapsed - FADE_HOLD).as_secs_f32() / FADE_DURATION.as_secs_f32();
            let eased = 1.0 - u.clamp(0.0, 1.0);
            eased * eased * eased
        }
    } else if phase == PHASE_DONE {
        ACTIVE.store(false, Ordering::Release);
        super::update_visible(0, super::VIS_BOOT);
        *guard = None;
        return None;
    } else {
        1.0
    };

    if state.output != output {
        state.output = output;
        state.buffer = None;
        state.last_draw = None;
    }

    let scale = (height as f32 / 1080.0).clamp(0.65, 2.5);
    let box_w = ((520.0 * scale).round() as u32).min(width);
    let box_h = ((400.0 * scale).round() as u32).min(height);
    if box_w < 64 || box_h < 64 {
        return None;
    }

    let need_redraw =
        state.buffer.is_none() || state.last_draw.is_none_or(|t| now.saturating_duration_since(t) >= FRAME_STEP);
    if need_redraw {
        let dt = state
            .last_frame
            .map_or(0.016, |t| now.saturating_duration_since(t).as_secs_f32().clamp(0.001, 0.1));
        state.last_frame = Some(now);
        state.last_draw = Some(now);

        let made = MADE.load(Ordering::Relaxed);
        let total = TOTAL.load(Ordering::Relaxed);
        let target_frac = if phase != PHASE_COMPILING {
            1.0
        } else if total > 0 {
            (made as f64 / total as f64).clamp(0.0, 1.0) as f32
        } else {
            0.0
        };
        let alpha = 1.0 - (-dt * 9.0).exp();
        if target_frac < state.display_frac && phase == PHASE_COMPILING {
            state.display_frac = target_frac;
        } else {
            state.display_frac += (target_frac - state.display_frac) * alpha;
        }

        let t = now.saturating_duration_since(state.started).as_secs_f32();
        let ready_t = state.ready_at.map(|r| now.saturating_duration_since(r).as_secs_f32());

        render_widget_linear(
            &mut state.linear,
            box_w,
            box_h,
            scale,
            t,
            ready_t,
            phase,
            made,
            total,
            state.display_frac,
            fade,
        );

        let pq_lut: Option<&[u16]> = if texel == Texel::Pq10 {
            if state.pq_lut.as_ref().is_none_or(|(b, _)| *b != hdr_bits) {
                let white = f32::from_bits(hdr_bits).max(80.0);
                state.pq_lut = Some((hdr_bits, build_pq_lut(white)));
            }
            state.pq_lut.as_ref().map(|(_, v)| v.as_slice())
        } else {
            None
        };

        let pitch = (u64::from(box_w) * texel.bytes() as u64)
            .next_multiple_of(u64::from(D3D12_TEXTURE_DATA_PITCH_ALIGNMENT));
        let (resource, data) = host.upload_buffer(crate::hostmem::Pool::Upload, pitch * u64::from(box_h))?;
        let footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
            Offset: 0,
            Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                Format: format,
                Width: box_w,
                Height: box_h,
                Depth: 1,
                RowPitch: pitch as u32,
            },
        };
        // SAFETY: `data` points to the mapped upload buffer of `pitch * box_h` bytes.
        unsafe { encode_linear(&state.linear, box_w, box_h, texel, pq_lut, data, pitch as usize) };
        state.buffer = Some((resource, footprint));
    }

    let (buffer, footprint) = state.buffer.as_ref()?;
    let f = footprint.Footprint;
    if f.Width > width || f.Height > height {
        return None;
    }
    let dst_x = (width - f.Width) / 2;
    let dst_y = (height - f.Height) / 2;
    let from = D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: borrowed pointer; caller keeps the cloned resource alive until GPU finishes.
        pResource: unsafe { std::mem::transmute_copy(buffer) },
        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: *footprint },
    };
    let to = D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: borrowed pointer to the active swap chain back buffer.
        pResource: unsafe { std::mem::transmute_copy(back) },
        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
    };
    // SAFETY: `list` is open and `back` is in `D3D12_RESOURCE_STATE_COPY_DEST`.
    unsafe { list.CopyTextureRegion(&to, dst_x, dst_y, 0, &from, None) };
    Some(buffer.clone())
}

fn texel(format: DXGI_FORMAT) -> Option<Texel> {
    Some(match format {
        DXGI_FORMAT_R8G8B8A8_UNORM => Texel::Rgba8,
        DXGI_FORMAT_B8G8R8A8_UNORM => Texel::Bgra8,
        DXGI_FORMAT_R10G10B10A2_UNORM if crate::hdr::back_is_pq() => Texel::Pq10,
        DXGI_FORMAT_R10G10B10A2_UNORM => Texel::Rgb10a2,
        DXGI_FORMAT_R16G16B16A16_FLOAT => Texel::Rgba16f,
        _ => return None,
    })
}

// ============================================================================
// Fast Linear-Light -> SDR / HDR10 (PQ10) Encoder (zero per-pixel powf)
// ============================================================================

/// Maximum linear intensity relative to UI white (allows subtle HDR highlights
/// up to 1.4x UI white on the silver glint and ember crest).
const PQ_LUT_MAX_LIN: f32 = 1.5;
const PQ_LUT_SIZE: usize = 4096;

/// Precomputes a sqrt-warped 4096-entry ST 2084 PQ10 LUT for `white_nits`.
/// Sqrt warping packs extra resolution into dark OLED tones where PQ is steepest.
fn build_pq_lut(white_nits: f32) -> Vec<u16> {
    const M1: f32 = 0.159_301_76;
    const M2: f32 = 78.843_75;
    const C1: f32 = 0.835_937_5;
    const C2: f32 = 18.851_562;
    const C3: f32 = 18.6875;

    let mut lut = vec![0u16; PQ_LUT_SIZE];
    let inv = 1.0 / (PQ_LUT_SIZE - 1) as f32;
    for (i, slot) in lut.iter_mut().enumerate() {
        let u = i as f32 * inv;
        let lin = u * u * PQ_LUT_MAX_LIN;
        let nits = (lin * white_nits).clamp(0.0, 10_000.0);
        let y = (nits / 10_000.0).powf(M1);
        let pq = ((C1 + C2 * y) / (1.0 + C3 * y)).powf(M2);
        *slot = (pq * 1023.0).round().clamp(0.0, 1023.0) as u16;
    }
    lut
}

/// Fast 4096-entry linear-to-sRGB LUT (sqrt-warped) for zero-powf SDR encoding.
fn srgb_lut() -> &'static [f32; 4096] {
    static LUT: OnceLock<[f32; 4096]> = OnceLock::new();
    LUT.get_or_init(|| {
        let mut t = [0.0f32; 4096];
        let inv = 1.0 / 4095.0;
        for (i, slot) in t.iter_mut().enumerate() {
            let u = i as f32 * inv;
            let c = u * u;
            *slot = if c <= 0.003_130_8 {
                12.92 * c
            } else {
                1.055 * c.powf(1.0 / 2.4) - 0.055
            };
        }
        t
    })
}

#[inline]
fn srgb_from_linear(lut: &[f32; 4096], c: f32) -> f32 {
    if c <= 0.0 {
        return 0.0;
    }
    if c >= 1.0 {
        return 1.0;
    }
    let idx = (c.sqrt() * 4095.0).round() as usize;
    lut[idx.min(4095)]
}

#[inline]
fn pq_from_linear(lut: &[u16], c: f32) -> u32 {
    if c <= 0.0 {
        return 0;
    }
    let u = (c / PQ_LUT_MAX_LIN).min(1.0).sqrt();
    let idx = (u * (PQ_LUT_SIZE - 1) as f32).round() as usize;
    u32::from(lut[idx.min(PQ_LUT_SIZE - 1)])
}

/// IEEE 754 binary16 for non-negative finite linear light values.
#[inline]
fn half(v: f32) -> u16 {
    let bits = v.to_bits();
    let exp = ((bits >> 23) & 0xff) as i32 - 127;
    let frac = bits & 0x007f_ffff;
    if exp < -14 {
        0
    } else if exp > 15 {
        0x7c00
    } else {
        (((exp + 15) as u16) << 10) | ((frac >> 13) as u16)
    }
}

/// 4x4 Bayer ordered dither in [-0.5, 0.5] to eliminate 8-bit dark OLED banding.
#[inline]
fn bayer(x: usize, y: usize) -> f32 {
    const M: [u8; 16] = [0, 8, 2, 10, 12, 4, 14, 6, 3, 11, 1, 9, 15, 7, 13, 5];
    (f32::from(M[((y & 3) << 2) | (x & 3)]) + 0.5) / 16.0 - 0.5
}

/// Encodes linear BT.709 `[f32; 3]` pixels into the swap chain's exact texel format.
///
/// # Safety
/// `to` must point to at least `height * pitch` writable bytes, with `pitch >= width * texel.bytes()`.
unsafe fn encode_linear(
    linear: &[[f32; 3]],
    width: u32,
    height: u32,
    texel: Texel,
    pq_lut: Option<&[u16]>,
    to: *mut u8,
    pitch: usize,
) {
    // BT.709 -> BT.2020 linear matrix (matches `crate::hdr`).
    const M00: f32 = 0.627_403_9;
    const M01: f32 = 0.329_283;
    const M02: f32 = 0.043_313_1;
    const M10: f32 = 0.069_097_3;
    const M11: f32 = 0.919_540_4;
    const M12: f32 = 0.011_362_3;
    const M20: f32 = 0.016_391_4;
    const M21: f32 = 0.088_013_3;
    const M22: f32 = 0.895_595_3;

    let srgb = srgb_lut();
    let w = width as usize;
    let h = height as usize;

    for y in 0..h {
        let row = &linear[y * w..(y + 1) * w];
        // SAFETY: within caller's `height * pitch` allocation.
        let out = unsafe { to.add(y * pitch) };
        match texel {
            Texel::Pq10 => {
                let lut = pq_lut.expect("pq_lut required for Pq10");
                for (x, &[lr, lg, lb]) in row.iter().enumerate() {
                    let v = if lr <= 0.0 && lg <= 0.0 && lb <= 0.0 {
                        3u32 << 30
                    } else {
                        let r20 = (M00 * lr + M01 * lg + M02 * lb).max(0.0);
                        let g20 = (M10 * lr + M11 * lg + M12 * lb).max(0.0);
                        let b20 = (M20 * lr + M21 * lg + M22 * lb).max(0.0);
                        pq_from_linear(lut, r20)
                            | (pq_from_linear(lut, g20) << 10)
                            | (pq_from_linear(lut, b20) << 20)
                            | (3 << 30)
                    };
                    // SAFETY: `x < w` and `pitch >= 4 * w`.
                    unsafe { out.add(4 * x).cast::<u32>().write_unaligned(v) };
                }
            }
            Texel::Rgba8 | Texel::Bgra8 => {
                let bgra = texel == Texel::Bgra8;
                for (x, &[lr, lg, lb]) in row.iter().enumerate() {
                    let [r, g, b] = if lr <= 0.0 && lg <= 0.0 && lb <= 0.0 {
                        [0, 0, 0]
                    } else {
                        let d = bayer(x, y) * 0.75;
                        let q = |c: f32| (srgb_from_linear(srgb, c) * 255.0 + d).round().clamp(0.0, 255.0) as u8;
                        [q(lr), q(lg), q(lb)]
                    };
                    let px = if bgra { [b, g, r, 255] } else { [r, g, b, 255] };
                    // SAFETY: `x < w` and `pitch >= 4 * w`.
                    unsafe { out.add(4 * x).cast::<[u8; 4]>().write_unaligned(px) };
                }
            }
            Texel::Rgb10a2 => {
                for (x, &[lr, lg, lb]) in row.iter().enumerate() {
                    let v = if lr <= 0.0 && lg <= 0.0 && lb <= 0.0 {
                        3u32 << 30
                    } else {
                        let q = |c: f32| (srgb_from_linear(srgb, c) * 1023.0).round().clamp(0.0, 1023.0) as u32;
                        q(lr) | (q(lg) << 10) | (q(lb) << 20) | (3 << 30)
                    };
                    // SAFETY: `x < w` and `pitch >= 4 * w`.
                    unsafe { out.add(4 * x).cast::<u32>().write_unaligned(v) };
                }
            }
            Texel::Rgba16f => {
                for (x, &[lr, lg, lb]) in row.iter().enumerate() {
                    let v = [half(lr.max(0.0)), half(lg.max(0.0)), half(lb.max(0.0)), half(1.0)];
                    // SAFETY: `x < w` and `pitch >= 8 * w`.
                    unsafe { out.add(8 * x).cast::<[u16; 4]>().write_unaligned(v) };
                }
            }
        }
    }
}

// ============================================================================
// Math & Color Helpers (Linear Light)
// ============================================================================

#[inline]
fn sd_circle(x: f32, y: f32, cx: f32, cy: f32, r: f32) -> f32 {
    (x - cx).hypot(y - cy) - r
}

#[inline]
fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

#[inline]
fn ease_out_cubic(x: f32) -> f32 {
    let u = 1.0 - x.clamp(0.0, 1.0);
    1.0 - u * u * u
}

/// Signed angular difference wrapped to `[-PI, PI]`.
#[inline]
fn angle_diff(a: f32, b: f32) -> f32 {
    let mut d = (a - b + PI) % TAU;
    if d < 0.0 {
        d += TAU;
    }
    d - PI
}

#[inline]
fn blend_lin(dst: [f32; 3], src: [f32; 3], alpha: f32) -> [f32; 3] {
    let a = alpha.clamp(0.0, 1.0);
    if a <= 0.0 {
        return dst;
    }
    [
        dst[0] * (1.0 - a) + src[0] * a,
        dst[1] * (1.0 - a) + src[1] * a,
        dst[2] * (1.0 - a) + src[2] * a,
    ]
}

#[inline]
fn add_lin(dst: [f32; 3], src: [f32; 3], weight: f32) -> [f32; 3] {
    if weight <= 0.0001 {
        return dst;
    }
    [dst[0] + src[0] * weight, dst[1] + src[1] * weight, dst[2] + src[2] * weight]
}

fn format_commas(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

// ============================================================================
// Studio-Grade Event Horizon Boot Renderer (Linear Light)
// ============================================================================

#[allow(clippy::too_many_arguments)]
fn render_widget_linear(
    pixels: &mut Vec<[f32; 3]>,
    w: u32,
    h: u32,
    scale: f32,
    t: f32,
    ready_t: Option<f32>,
    phase: u8,
    made: u64,
    total: u64,
    display_frac: f32,
    fade: f32,
) {
    let count = (w as usize) * (h as usize);
    pixels.clear();
    pixels.resize(count, [0.0, 0.0, 0.0]);
    if fade <= 0.001 {
        return;
    }

    let wf = w as f32;
    let cx = wf * 0.5;

    // Choreographed cinematic entrance (first ~1.1 s).
    let intro_silver = ease_out_cubic((t / 0.65).clamp(0.0, 1.0));
    let intro_ruby = ease_out_cubic(((t - 0.14) / 0.85).clamp(0.0, 1.0));
    let intro_ui = ease_out_cubic(((t - 0.35) / 0.65).clamp(0.0, 1.0));
    let ui_settle = (1.0 - intro_ui) * 5.0 * scale;

    // ------------------------------------------------------------------------
    // 1. Upright Event Horizon Emblem — Living Light, Depth & Caustic Arc
    // ------------------------------------------------------------------------
    let logo_cy = 122.0 * scale;
    let logo_size = 188.0 * scale; // maps 160x160 SVG coordinate space
    let svg_per_px = 160.0 / logo_size;
    let aa = svg_per_px * 0.82;

    // Exact circle parameters solved from `docs/assets/logo.svg` (upright!).
    const RUBY_OUT: (f32, f32, f32) = (80.406_18, 79.775_055, 51.0);
    const RUBY_IN1: (f32, f32, f32) = (69.179_924, 80.554_84, 55.0);
    const RUBY_IN2: (f32, f32, f32) = (74.025_67, 86.602_07, 50.0);
    const SILV_OUT: (f32, f32, f32) = (79.461_54, 80.307_69, 50.0);
    const SILV_IN: (f32, f32, f32) = (75.179_16, 84.037_5, 47.0);

    // Calm harmonic breathing + orbital accretion light angles.
    let breath = 0.5 + 0.5 * (t * 1.15 - PI * 0.5).sin();
    // Primary specular light gliding smoothly around the perimeter (~5.6 s period).
    let sweep_ang = (t * (TAU / 5.6)) % TAU;
    // Whisper-fine outer gravitational caustic arc (~7.2 s period, counter-drifting slowly).
    let caustic_ang = (t * (TAU / 7.2) + 0.9) % TAU;
    // Brief celebratory luminance swell when compilation hits 100%.
    let ready_flash = ready_t.map_or(0.0, |rt| {
        let up = smoothstep(0.0, 0.14, rt);
        let down = 1.0 - smoothstep(0.14, 0.85, rt);
        up * down
    });

    // Linear-light palette (BT.709 linear, calibrated for both OLED SDR & HDR10).
    const DEEP_GARNET: [f32; 3] = [0.28, 0.014, 0.018];
    const RUBY_CORE: [f32; 3] = [0.88, 0.056, 0.058];
    const EMBER_SPEC: [f32; 3] = [1.18, 0.34, 0.24];
    const SILVER_BASE: [f32; 3] = [0.76, 0.78, 0.82];
    const SILVER_GLINT: [f32; 3] = [1.32, 1.32, 1.36];

    let logo_half = (logo_size * 0.50).ceil() as i32;
    let lx0 = ((cx as i32) - logo_half).max(0) as u32;
    let lx1 = ((cx as i32) + logo_half).min(w as i32) as u32;
    let ly0 = ((logo_cy as i32) - logo_half).max(0) as u32;
    let ly1 = ((logo_cy as i32) + logo_half).min(h as i32) as u32;

    for y in ly0..ly1 {
        let dy_svg = ((y as f32 + 0.5) - logo_cy) * svg_per_px;
        let sy = 80.0 + dy_svg;
        let row = (y as usize) * (w as usize);
        for x in lx0..lx1 {
            let dx_svg = ((x as f32 + 0.5) - cx) * svg_per_px;
            let r_center = dx_svg.hypot(dy_svg);
            if r_center > 78.5 {
                continue;
            }
            let sx = 80.0 + dx_svg;
            let ang = dy_svg.atan2(dx_svg); // [-PI, PI]

            // Directional light wave gliding around the upright eclipse.
            let d_sweep = angle_diff(ang, sweep_ang);
            let light_wave = (-d_sweep * d_sweep / 0.52).exp(); // crisp, smooth specular lobe
            let broad_wave = 0.5 + 0.5 * d_sweep.cos();

            let mut col = [0.0f32; 3];

            // (a) Silky linear-light asymmetric eclipse corona (fades to exact 0 by r=78).
            if r_center > 45.0 {
                let ring_d = (r_center - 51.0).max(0.0);
                let outer_zero = 1.0 - smoothstep(63.0, 78.0, r_center);
                let inner_clip = smoothstep(46.5, 51.5, r_center);
                // Bias glow naturally toward the ruby crescent side (top-right: -35 deg).
                let d_crescent = angle_diff(ang, -0.58);
                let side_bias = 0.28 + 0.72 * (0.5 + 0.5 * d_crescent.cos()).powf(1.4);
                let halo_falloff = (-ring_d * ring_d / 125.0).exp();
                let halo_strength =
                    halo_falloff * outer_zero * inner_clip * side_bias * (0.042 + 0.022 * breath + 0.032 * light_wave + 0.035 * ready_flash) * intro_ruby * fade;
                if halo_strength > 0.0002 {
                    let violet_mix = smoothstep(3.0, 20.0, ring_d);
                    let halo_col = [
                        0.92 * (1.0 - violet_mix) + 0.36 * violet_mix,
                        0.06 * (1.0 - violet_mix) + 0.04 * violet_mix,
                        0.08 * (1.0 - violet_mix) + 0.58 * violet_mix,
                    ];
                    col = add_lin(col, halo_col, halo_strength);
                }

                // (b) Ultra-fine outer gravitational caustic arc (hairline at r=59.5).
                let d_orbit = (r_center - 59.5).abs();
                if d_orbit < 2.2 {
                    let d_caustic = angle_diff(ang, caustic_ang);
                    let arc_env = (-d_caustic * d_caustic / 0.24).exp();
                    let line_cov = 1.0 - smoothstep(0.32, 1.15, d_orbit);
                    let caustic_amp = arc_env * line_cov * (0.34 + 0.14 * breath + 0.25 * ready_flash) * intro_ui * fade;
                    if caustic_amp > 0.0005 {
                        // Subtle ruby-to-cool-silver transition along the hairline arc.
                        let cool = smoothstep(-0.7, 0.7, d_caustic);
                        let arc_col = [
                            0.95 * (1.0 - cool) + 0.78 * cool,
                            0.18 * (1.0 - cool) + 0.76 * cool,
                            0.24 * (1.0 - cool) + 0.90 * cool,
                        ];
                        col = add_lin(col, arc_col, caustic_amp);
                    }
                }
            }

            // (c) Upright ruby crescent with dimensional radial & orbital shading.
            let d_ro = sd_circle(sx, sy, RUBY_OUT.0, RUBY_OUT.1, RUBY_OUT.2);
            let d_ri1 = sd_circle(sx, sy, RUBY_IN1.0, RUBY_IN1.1, RUBY_IN1.2);
            let d_ri2 = sd_circle(sx, sy, RUBY_IN2.0, RUBY_IN2.1, RUBY_IN2.2);
            let d_ruby = d_ro.max(-(d_ri1.max(d_ri2)));
            let cov_ruby = 1.0 - smoothstep(-aa, aa, d_ruby);
            if cov_ruby > 0.0 && intro_ruby > 0.001 {
                // Entrance wipe gracefully reveals the crescent from its outer limb inward.
                let d_crest = angle_diff(ang, -0.58).abs();
                let reveal = smoothstep(0.0, 0.45, intro_ruby * 1.45 - d_crest * 0.22);
                // Subtle radial gradient: deeper garnet near the inner shadow, luminous ruby at the outer horizon.
                let rim_factor = smoothstep(-7.0, 0.0, d_ro);
                let base_mix = (0.35 + 0.50 * rim_factor + 0.15 * broad_wave).clamp(0.0, 1.0);
                let mut ruby_col = [
                    DEEP_GARNET[0] + (RUBY_CORE[0] - DEEP_GARNET[0]) * base_mix,
                    DEEP_GARNET[1] + (RUBY_CORE[1] - DEEP_GARNET[1]) * base_mix,
                    DEEP_GARNET[2] + (RUBY_CORE[2] - DEEP_GARNET[2]) * base_mix,
                ];
                // Orbiting specular highlight gliding across the crescent surface.
                let spec = light_wave * (0.28 + 0.34 * rim_factor) + ready_flash * 0.42;
                ruby_col = blend_lin(ruby_col, EMBER_SPEC, spec.clamp(0.0, 0.72));
                let a = cov_ruby * reveal * fade;
                col = blend_lin(col, ruby_col, a);
            }

            // (d) Upright fine silver horizon rim with gliding cool-white specular glint.
            let d_so = sd_circle(sx, sy, SILV_OUT.0, SILV_OUT.1, SILV_OUT.2);
            let d_si = sd_circle(sx, sy, SILV_IN.0, SILV_IN.1, SILV_IN.2);
            let d_silv = d_si.max(-d_so);
            let cov_silv = 1.0 - smoothstep(-aa, aa, d_silv);
            if cov_silv > 0.0 && intro_silver > 0.001 {
                let d_arc = angle_diff(ang, 2.35).abs();
                let reveal = smoothstep(0.0, 0.4, intro_silver * 1.4 - d_arc * 0.3);
                let glint = (light_wave * 0.85 + ready_flash * 0.65).clamp(0.0, 1.0);
                let silv_col = blend_lin(SILVER_BASE, SILVER_GLINT, glint);
                col = blend_lin(col, silv_col, cov_silv * reveal * fade);
            }

            pixels[row + x as usize] = col;
        }
    }

    // ------------------------------------------------------------------------
    // 2. Stacked Brand Lockup
    // ------------------------------------------------------------------------
    let bar_ui_alpha = intro_ui * fade;
    if bar_ui_alpha > 0.01 {
        let title = "MYTHICAL - LARP";
        let subtitle = "FORMERLY LARP-LINUX";
        let title_h = (13.0 * scale).clamp(9.5, 32.0);
        let sub_h = (8.4 * scale).clamp(6.5, 20.0);
        let title_w = measure_vec_text(title, title_h, 0.34);
        let sub_w = measure_vec_text(subtitle, sub_h, 0.30);
        draw_vec_text(
            pixels,
            w,
            h,
            cx - title_w * 0.5,
            224.0 * scale + ui_settle,
            title_h,
            0.34,
            title,
            [0.80, 0.81, 0.85],
            bar_ui_alpha,
        );
        draw_vec_text(
            pixels,
            w,
            h,
            cx - sub_w * 0.5,
            246.0 * scale + ui_settle,
            sub_h,
            0.30,
            subtitle,
            [0.22, 0.23, 0.27],
            bar_ui_alpha,
        );
    }

    // ------------------------------------------------------------------------
    // 3. Architectural Hairline Progress Rail
    // ------------------------------------------------------------------------
    let bar_w = (368.0 * scale).min(wf - 36.0 * scale).max(120.0);
    let bar_h = (2.6 * scale).max(2.0);
    let bar_r = bar_h * 0.5;
    let bar_x0 = cx - bar_w * 0.5;
    let bar_x1 = cx + bar_w * 0.5;
    let bar_cy = 296.0 * scale + ui_settle;

    // Smooth cross-fade when entering `Ready`: bar completes to 100%, flashes
    // subtly, then settles to a calm dim hairline while the prompt eases in.
    let ready_settle = ready_t.map_or(0.0, |rt| smoothstep(0.22, 0.85, rt));

    let indeterminate = phase == PHASE_COMPILING && total == 0;
    let (fill_a, fill_b) = if indeterminate {
        let cycle = (t * 0.58) % 1.0;
        let eased = cycle * cycle * (3.0 - 2.0 * cycle);
        let head = eased * 1.32;
        let tail = (head - 0.32).max(0.0);
        (tail.min(1.0), head.min(1.0))
    } else if phase == PHASE_COMPILING {
        (0.0, display_frac.clamp(0.0, 1.0))
    } else {
        (0.0, 1.0)
    };

    // Traveling liquid-specular sheen gliding along the filled rail (~2.4 s).
    let sheen_pos = ((t * 0.42) % 1.35) - 0.18;
    let fill_px_a = bar_x0 + fill_a * bar_w;
    let fill_px_b = bar_x0 + fill_b * bar_w;
    let fill_intensity = 1.0 - 0.58 * ready_settle;

    let glow_pad = (10.0 * scale).ceil() as i32;
    let bx0 = (bar_x0.floor() as i32 - glow_pad).max(0) as u32;
    let bx1 = (bar_x1.ceil() as i32 + glow_pad).min(w as i32) as u32;
    let by0 = ((bar_cy - bar_r).floor() as i32 - glow_pad).max(0) as u32;
    let by1 = ((bar_cy + bar_r).ceil() as i32 + glow_pad).min(h as i32) as u32;

    for y in by0..by1 {
        let py = y as f32 + 0.5;
        let dy = (py - bar_cy).abs();
        let row = (y as usize) * (w as usize);
        for x in bx0..bx1 {
            let px = x as f32 + 0.5;
            let qx = px.clamp(bar_x0 + bar_r, bar_x1 - bar_r);
            let d_track = (px - qx).hypot(py - bar_cy) - bar_r;
            let cov_track = 1.0 - smoothstep(-0.65, 0.65, d_track);

            let mut col = pixels[row + x as usize];

            // Soft ambient crimson reflection directly beneath the filled rail.
            if fill_b > fill_a + 0.002 && bar_ui_alpha > 0.001 {
                let gx = px.clamp(fill_px_a, fill_px_b);
                let gdist = (px - gx).hypot(dy);
                if gdist < 9.5 * scale {
                    let g = (-gdist * gdist / (14.0 * scale * scale)).exp()
                        * 0.045
                        * fill_intensity
                        * (1.0 + 0.9 * ready_flash)
                        * bar_ui_alpha;
                    col = add_lin(col, [0.92, 0.055, 0.065], g);
                }
            }

            if cov_track > 0.0 && bar_ui_alpha > 0.001 {
                // Dark obsidian rail.
                let track = [0.014, 0.014, 0.018];
                col = blend_lin(col, track, cov_track * bar_ui_alpha);

                if fill_b > fill_a + 0.001 && px >= fill_px_a - 1.0 && px <= fill_px_b + 1.0 {
                    let cov_l = smoothstep(fill_px_a - 0.75, fill_px_a + 0.75, px);
                    let cov_r = 1.0 - smoothstep(fill_px_b - 0.75, fill_px_b + 0.75, px);
                    let cov_fill = cov_track * cov_l * cov_r;
                    if cov_fill > 0.0 {
                        let u_bar = ((px - bar_x0) / bar_w).clamp(0.0, 1.0);
                        let u_fill = ((px - fill_px_a) / (fill_px_b - fill_px_a).max(1.0)).clamp(0.0, 1.0);
                        // Smooth traveling specular wave along the bar.
                        let d_sh = u_bar - sheen_pos;
                        let sheen = if phase == PHASE_COMPILING {
                            (-d_sh * d_sh / 0.014).exp() * 0.48
                        } else {
                            ready_flash * 0.65
                        };
                        let mut fill_col = [
                            (0.42 + 0.48 * u_fill) * fill_intensity,
                            (0.022 + 0.038 * u_fill) * fill_intensity,
                            (0.026 + 0.036 * u_fill) * fill_intensity,
                        ];
                        fill_col = blend_lin(fill_col, EMBER_SPEC, sheen.clamp(0.0, 0.75));
                        col = blend_lin(col, fill_col, cov_fill * bar_ui_alpha);
                    }
                }
            }

            pixels[row + x as usize] = col;
        }
    }

    // ------------------------------------------------------------------------
    // 4. Precision Tracked Geometric Vector Typography
    // ------------------------------------------------------------------------
    let cap_h = (10.5 * scale).clamp(8.0, 26.0);
    let text_y = 316.0 * scale + ui_settle;
    let tracking = 0.26; // crisp architectural small-caps tracking

    // Cross-fade compiling status out as ready prompt fades in cleanly.
    let compiling_alpha = if phase == PHASE_COMPILING {
        bar_ui_alpha
    } else {
        bar_ui_alpha * (1.0 - ready_settle)
    };
    let ready_alpha = if phase == PHASE_COMPILING {
        0.0
    } else {
        bar_ui_alpha * ready_settle
    };

    if compiling_alpha > 0.01 {
        let label_col = [0.24, 0.25, 0.29];
        let count_col = [0.68, 0.69, 0.74];
        if total > 0 {
            let pct = ((made.saturating_mul(100)) / total).min(100);
            let counts = format!("{} / {} · {pct}%", format_commas(made), format_commas(total));
            // Left-aligned label + right-aligned counter locked to the exact rail width.
            draw_vec_text(pixels, w, h, bar_x0, text_y, cap_h, tracking, "COMPILING PIPELINES", label_col, compiling_alpha);
            let counts_w = measure_vec_text(&counts, cap_h, tracking);
            draw_vec_text(
                pixels,
                w,
                h,
                (bar_x1 - counts_w).max(bar_x0),
                text_y,
                cap_h,
                tracking,
                &counts,
                count_col,
                compiling_alpha,
            );
        } else {
            let msg = "PREPARING SHADERS";
            let msg_w = measure_vec_text(msg, cap_h, tracking);
            let pulse = 0.72 + 0.28 * breath;
            draw_vec_text(
                pixels,
                w,
                h,
                cx - msg_w * 0.5,
                text_y,
                cap_h,
                tracking,
                msg,
                [0.42 * pulse, 0.44 * pulse, 0.48 * pulse],
                compiling_alpha,
            );
        }
    }

    if ready_alpha > 0.01 {
        let msg = "PRESS ANY BUTTON TO CONTINUE";
        let msg_w = measure_vec_text(msg, cap_h, tracking + 0.04);
        let pulse = 0.58 + 0.42 * (0.5 + 0.5 * (t * 1.9).sin());
        let col = [0.78 * pulse, 0.79 * pulse, 0.84 * pulse];
        draw_vec_text(pixels, w, h, cx - msg_w * 0.5, text_y, cap_h, tracking + 0.04, msg, col, ready_alpha);
    }
}

// ============================================================================
// Analytical SDF Geometric Vector Micro-Font (Zero Pixelation at Any Scale)
// ============================================================================

#[derive(Clone, Copy)]
enum Stroke {
    /// Line segment from `(x0, y0)` to `(x1, y1)` in normalized `[0..w] x [0..1]` space.
    Seg(f32, f32, f32, f32),
    /// Circular/elliptical arc centered at `(cx, cy)` with radii `(rx, ry)` from
    /// angle `a0` to `a1` (radians, standard screen coords: 0=+x, PI/2=+y, sweeping CCW/CW from a0->a1).
    Arc(f32, f32, f32, f32, f32, f32),
    /// Filled circular dot at `(cx, cy)` with radius `r`.
    Dot(f32, f32, f32),
}

struct VecGlyph {
    width: f32,
    strokes: &'static [Stroke],
}

#[inline]
fn sd_segment(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let pax = px - ax;
    let pay = py - ay;
    let bax = bx - ax;
    let bay = by - ay;
    let denom = bax * bax + bay * bay;
    let h = if denom > 1e-6 { ((pax * bax + pay * bay) / denom).clamp(0.0, 1.0) } else { 0.0 };
    (pax - bax * h).hypot(pay - bay * h)
}

/// Distance to an elliptical arc sampled analytically (exact for circular arcs,
/// near-exact for mild aspect ratios like `O`/`0`/`C`).
#[inline]
fn sd_arc(px: f32, py: f32, cx: f32, cy: f32, rx: f32, ry: f32, a0: f32, a1: f32) -> f32 {
    let nx = (px - cx) / rx;
    let ny = (py - cy) / ry;
    let mut ang = ny.atan2(nx);
    // Normalize `ang` into `[a0, a0 + TAU)` to test containment in `[a0, a1]`.
    while ang < a0 {
        ang += TAU;
    }
    while ang >= a0 + TAU {
        ang -= TAU;
    }
    let clamped = if ang <= a1 {
        ang
    } else {
        // Snap to closer endpoint.
        let d0 = angle_diff(ang, a0).abs();
        let d1 = angle_diff(ang, a1).abs();
        if d0 < d1 { a0 } else { a1 }
    };
    let qx = cx + rx * clamped.cos();
    let qy = cy + ry * clamped.sin();
    (px - qx).hypot(py - qy)
}

fn glyph_def(c: char) -> VecGlyph {
    use Stroke::{Arc, Dot, Seg};
    const HPI: f32 = PI * 0.5;
    match c.to_ascii_uppercase() {
        ' ' => VecGlyph { width: 0.44, strokes: &[] },
        '·' => VecGlyph { width: 0.24, strokes: &[Dot(0.12, 0.50, 0.065)] },
        '.' => VecGlyph { width: 0.20, strokes: &[Dot(0.10, 0.94, 0.065)] },
        ',' => VecGlyph { width: 0.24, strokes: &[Seg(0.13, 0.90, 0.07, 1.08)] },
        ':' => VecGlyph { width: 0.22, strokes: &[Dot(0.11, 0.34, 0.06), Dot(0.11, 0.84, 0.06)] },
        '-' => VecGlyph { width: 0.46, strokes: &[Seg(0.06, 0.52, 0.40, 0.52)] },
        '/' => VecGlyph { width: 0.48, strokes: &[Seg(0.08, 1.00, 0.40, 0.00)] },
        '(' => VecGlyph { width: 0.34, strokes: &[Arc(0.36, 0.50, 0.26, 0.54, PI * 0.65, PI * 1.35)] },
        ')' => VecGlyph { width: 0.34, strokes: &[Arc(-0.02, 0.50, 0.26, 0.54, -PI * 0.35, PI * 0.35)] },
        '%' => VecGlyph {
            width: 0.78,
            strokes: &[
                Seg(0.14, 0.98, 0.64, 0.02),
                Arc(0.18, 0.20, 0.14, 0.16, 0.0, TAU),
                Arc(0.60, 0.80, 0.14, 0.16, 0.0, TAU),
            ],
        },
        '0' => VecGlyph {
            width: 0.62,
            strokes: &[
                Seg(0.06, 0.30, 0.06, 0.70),
                Seg(0.56, 0.30, 0.56, 0.70),
                Arc(0.31, 0.30, 0.25, 0.28, PI, TAU),
                Arc(0.31, 0.70, 0.25, 0.28, 0.0, PI),
            ],
        },
        '1' => VecGlyph { width: 0.42, strokes: &[Seg(0.24, 0.02, 0.24, 0.98), Seg(0.08, 0.18, 0.24, 0.02)] },
        '2' => VecGlyph {
            width: 0.58,
            strokes: &[
                Arc(0.29, 0.27, 0.24, 0.25, PI * 1.08, TAU + 0.22),
                Seg(0.52, 0.33, 0.06, 0.98),
                Seg(0.06, 0.98, 0.54, 0.98),
            ],
        },
        '3' => VecGlyph {
            width: 0.58,
            strokes: &[
                Arc(0.28, 0.26, 0.24, 0.24, PI * 1.12, TAU + HPI),
                Arc(0.28, 0.74, 0.25, 0.24, -HPI, PI * 0.88),
            ],
        },
        '4' => VecGlyph {
            width: 0.62,
            strokes: &[
                Seg(0.44, 0.98, 0.44, 0.02),
                Seg(0.44, 0.02, 0.04, 0.68),
                Seg(0.04, 0.68, 0.58, 0.68),
            ],
        },
        '5' => VecGlyph {
            width: 0.58,
            strokes: &[
                Seg(0.50, 0.02, 0.10, 0.02),
                Seg(0.10, 0.02, 0.08, 0.46),
                Arc(0.28, 0.70, 0.25, 0.28, -PI * 0.75, PI * 0.88),
            ],
        },
        '6' => VecGlyph {
            width: 0.60,
            strokes: &[
                Arc(0.30, 0.68, 0.25, 0.30, 0.0, TAU),
                Seg(0.05, 0.68, 0.05, 0.34),
                Arc(0.31, 0.34, 0.26, 0.32, PI, PI * 1.82),
            ],
        },
        '7' => VecGlyph { width: 0.56, strokes: &[Seg(0.04, 0.02, 0.52, 0.02), Seg(0.52, 0.02, 0.18, 0.98)] },
        '8' => VecGlyph {
            width: 0.60,
            strokes: &[
                Arc(0.30, 0.25, 0.22, 0.23, 0.0, TAU),
                Arc(0.30, 0.73, 0.25, 0.25, 0.0, TAU),
            ],
        },
        '9' => VecGlyph {
            width: 0.60,
            strokes: &[
                Arc(0.30, 0.32, 0.25, 0.30, 0.0, TAU),
                Seg(0.55, 0.32, 0.55, 0.66),
                Arc(0.29, 0.66, 0.26, 0.32, 0.0, PI * 0.82),
            ],
        },
        'A' => VecGlyph {
            width: 0.68,
            strokes: &[
                Seg(0.04, 0.98, 0.34, 0.02),
                Seg(0.34, 0.02, 0.64, 0.98),
                Seg(0.15, 0.66, 0.53, 0.66),
            ],
        },
        'B' => VecGlyph {
            width: 0.60,
            strokes: &[
                Seg(0.06, 0.02, 0.06, 0.98),
                Seg(0.06, 0.02, 0.32, 0.02),
                Seg(0.06, 0.49, 0.34, 0.49),
                Seg(0.06, 0.98, 0.34, 0.98),
                Arc(0.32, 0.255, 0.22, 0.235, -HPI, HPI),
                Arc(0.34, 0.735, 0.23, 0.245, -HPI, HPI),
            ],
        },
        'C' => VecGlyph {
            width: 0.64,
            strokes: &[Arc(0.36, 0.50, 0.31, 0.48, PI * 0.25, PI * 1.75)],
        },
        'D' => VecGlyph {
            width: 0.66,
            strokes: &[
                Seg(0.06, 0.02, 0.06, 0.98),
                Seg(0.06, 0.02, 0.26, 0.02),
                Seg(0.06, 0.98, 0.26, 0.98),
                Arc(0.26, 0.50, 0.36, 0.48, -HPI, HPI),
            ],
        },
        'E' => VecGlyph {
            width: 0.56,
            strokes: &[
                Seg(0.06, 0.02, 0.06, 0.98),
                Seg(0.06, 0.02, 0.52, 0.02),
                Seg(0.06, 0.49, 0.46, 0.49),
                Seg(0.06, 0.98, 0.52, 0.98),
            ],
        },
        'F' => VecGlyph {
            width: 0.54,
            strokes: &[
                Seg(0.06, 0.02, 0.06, 0.98),
                Seg(0.06, 0.02, 0.50, 0.02),
                Seg(0.06, 0.49, 0.44, 0.49),
            ],
        },
        'G' => VecGlyph {
            width: 0.68,
            strokes: &[
                Arc(0.37, 0.50, 0.32, 0.48, PI * 0.14, PI * 1.78),
                Seg(0.66, 0.72, 0.66, 0.54),
                Seg(0.38, 0.54, 0.66, 0.54),
            ],
        },
        'H' => VecGlyph {
            width: 0.64,
            strokes: &[
                Seg(0.06, 0.02, 0.06, 0.98),
                Seg(0.58, 0.02, 0.58, 0.98),
                Seg(0.06, 0.49, 0.58, 0.49),
            ],
        },
        'I' => VecGlyph { width: 0.20, strokes: &[Seg(0.10, 0.02, 0.10, 0.98)] },
        'J' => VecGlyph {
            width: 0.50,
            strokes: &[
                Seg(0.44, 0.02, 0.44, 0.72),
                Arc(0.24, 0.72, 0.20, 0.26, 0.0, PI * 0.92),
            ],
        },
        'K' => VecGlyph {
            width: 0.62,
            strokes: &[
                Seg(0.06, 0.02, 0.06, 0.98),
                Seg(0.56, 0.02, 0.06, 0.54),
                Seg(0.24, 0.38, 0.58, 0.98),
            ],
        },
        'L' => VecGlyph {
            width: 0.52,
            strokes: &[Seg(0.06, 0.02, 0.06, 0.98), Seg(0.06, 0.98, 0.48, 0.98)],
        },
        'M' => VecGlyph {
            width: 0.78,
            strokes: &[
                Seg(0.06, 0.98, 0.06, 0.02),
                Seg(0.06, 0.02, 0.39, 0.64),
                Seg(0.39, 0.64, 0.72, 0.02),
                Seg(0.72, 0.02, 0.72, 0.98),
            ],
        },
        'N' => VecGlyph {
            width: 0.66,
            strokes: &[
                Seg(0.06, 0.98, 0.06, 0.02),
                Seg(0.06, 0.02, 0.60, 0.98),
                Seg(0.60, 0.98, 0.60, 0.02),
            ],
        },
        'O' => VecGlyph { width: 0.72, strokes: &[Arc(0.36, 0.50, 0.32, 0.48, 0.0, TAU)] },
        'P' => VecGlyph {
            width: 0.58,
            strokes: &[
                Seg(0.06, 0.02, 0.06, 0.98),
                Seg(0.06, 0.02, 0.32, 0.02),
                Seg(0.06, 0.54, 0.32, 0.54),
                Arc(0.32, 0.28, 0.23, 0.26, -HPI, HPI),
            ],
        },
        'Q' => VecGlyph {
            width: 0.72,
            strokes: &[
                Arc(0.36, 0.50, 0.32, 0.48, 0.0, TAU),
                Seg(0.46, 0.74, 0.68, 1.02),
            ],
        },
        'R' => VecGlyph {
            width: 0.60,
            strokes: &[
                Seg(0.06, 0.02, 0.06, 0.98),
                Seg(0.06, 0.02, 0.32, 0.02),
                Seg(0.06, 0.54, 0.32, 0.54),
                Arc(0.32, 0.28, 0.23, 0.26, -HPI, HPI),
                Seg(0.35, 0.54, 0.56, 0.98),
            ],
        },
        'S' => VecGlyph {
            width: 0.58,
            strokes: &[
                Arc(0.29, 0.26, 0.23, 0.24, PI * 0.5, PI * 1.85),
                Arc(0.29, 0.74, 0.24, 0.24, -HPI, PI * 0.85),
            ],
        },
        'T' => VecGlyph {
            width: 0.60,
            strokes: &[Seg(0.02, 0.02, 0.58, 0.02), Seg(0.30, 0.02, 0.30, 0.98)],
        },
        'U' => VecGlyph {
            width: 0.64,
            strokes: &[
                Seg(0.06, 0.02, 0.06, 0.64),
                Seg(0.58, 0.02, 0.58, 0.64),
                Arc(0.32, 0.64, 0.26, 0.34, 0.0, PI),
            ],
        },
        'V' => VecGlyph {
            width: 0.64,
            strokes: &[Seg(0.04, 0.02, 0.32, 0.98), Seg(0.32, 0.98, 0.60, 0.02)],
        },
        'W' => VecGlyph {
            width: 0.88,
            strokes: &[
                Seg(0.04, 0.02, 0.22, 0.98),
                Seg(0.22, 0.98, 0.44, 0.28),
                Seg(0.44, 0.28, 0.66, 0.98),
                Seg(0.66, 0.98, 0.84, 0.02),
            ],
        },
        'X' => VecGlyph {
            width: 0.60,
            strokes: &[Seg(0.04, 0.02, 0.56, 0.98), Seg(0.56, 0.02, 0.04, 0.98)],
        },
        'Y' => VecGlyph {
            width: 0.60,
            strokes: &[
                Seg(0.04, 0.02, 0.30, 0.50),
                Seg(0.56, 0.02, 0.30, 0.50),
                Seg(0.30, 0.50, 0.30, 0.98),
            ],
        },
        'Z' => VecGlyph {
            width: 0.58,
            strokes: &[
                Seg(0.04, 0.02, 0.54, 0.02),
                Seg(0.54, 0.02, 0.04, 0.98),
                Seg(0.04, 0.98, 0.54, 0.98),
            ],
        },
        _ => VecGlyph { width: 0.40, strokes: &[] },
    }
}

fn measure_vec_text(text: &str, cap_h: f32, tracking: f32) -> f32 {
    let mut x = 0.0f32;
    let mut first = true;
    for ch in text.chars() {
        if !first {
            x += tracking * cap_h;
        }
        first = false;
        x += glyph_def(ch).width * cap_h;
    }
    x
}

#[allow(clippy::too_many_arguments)]
fn draw_vec_text(
    pixels: &mut [[f32; 3]],
    width: u32,
    height: u32,
    start_x: f32,
    top_y: f32,
    cap_h: f32,
    tracking: f32,
    text: &str,
    colour: [f32; 3],
    alpha: f32,
) {
    if alpha <= 0.002 {
        return;
    }
    // Thin, clean geometric stroke (~1.25px at 1080p) with exact 1px AA ramp.
    let stroke_r = (0.062 * cap_h).max(0.58);
    let aa = 0.72f32;
    let pad = (stroke_r + aa + 1.5).ceil() as i32;

    let mut cursor = start_x;
    for ch in text.chars() {
        let g = glyph_def(ch);
        let gw = g.width * cap_h;
        if !g.strokes.is_empty() {
            let x0 = (cursor.floor() as i32 - pad).clamp(0, width as i32) as u32;
            let x1 = ((cursor + gw).ceil() as i32 + pad).clamp(0, width as i32) as u32;
            let y0 = (top_y.floor() as i32 - pad).clamp(0, height as i32) as u32;
            let y1 = ((top_y + cap_h * 1.1).ceil() as i32 + pad).clamp(0, height as i32) as u32;
            let inv_h = 1.0 / cap_h;

            for y in y0..y1 {
                let ny = ((y as f32 + 0.5) - top_y) * inv_h;
                let row = (y as usize) * (width as usize);
                for x in x0..x1 {
                    let nx = ((x as f32 + 0.5) - cursor) * inv_h;
                    let mut d = f32::MAX;
                    for &st in g.strokes {
                        let ds = match st {
                            Stroke::Seg(ax, ay, bx, by) => sd_segment(nx, ny, ax, ay, bx, by) * cap_h - stroke_r,
                            Stroke::Arc(cx, cy, rx, ry, a0, a1) => sd_arc(nx, ny, cx, cy, rx, ry, a0, a1) * cap_h - stroke_r,
                            Stroke::Dot(cx, cy, r) => (nx - cx).hypot(ny - cy) * cap_h - r * cap_h,
                        };
                        if ds < d {
                            d = ds;
                        }
                    }
                    let cov = 1.0 - smoothstep(-aa, aa, d);
                    if cov > 0.002 {
                        pixels[row + x as usize] = blend_lin(pixels[row + x as usize], colour, cov * alpha);
                    }
                }
            }
        }
        cursor += gw + tracking * cap_h;
    }
}
