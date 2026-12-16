//! Retained unit-quad GPU overlay renderer: 48-byte instances, 512x512 R8
//! Inter + brand mark/icon shelf atlas, 4-slot fence-protected upload ring,
//! bounded per-surface `DEFAULT` UI caches, and SDR/HDR10/scRGB compositing.

use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;

use super::style::{self, Rgba8};
use crate::barriers::resource_barrier;
use crate::host::transition;

/// Compiled SM 6.0 DXIL blobs produced by `crates/larp-gpu/build.rs`.
/// Empty slices when `dxc` was unavailable on the build host.
const UI_VS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/ui_vs.dxil"));
const UI_PS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/ui_ps.dxil"));
const CORNER_VS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/ui_corner_vs.dxil"));
const OVER_PS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/ui_over_ps.dxil"));

/// True when embedded UI DXIL shaders are compiled into this binary.
#[inline]
pub(crate) fn shaders_available() -> bool {
    !UI_VS.is_empty() && !UI_PS.is_empty() && !CORNER_VS.is_empty() && !OVER_PS.is_empty()
}

/// Runtime readiness of the retained GPU UI renderer:
/// `0` = not yet prepared, `1` = ready, `2` = failed (fall back to legacy painter).
const RENDERER_UNKNOWN: u8 = 0;
const RENDERER_READY_OK: u8 = 1;
const RENDERER_FAILED: u8 = 2;
static RENDERER_READY: AtomicU8 = AtomicU8::new(RENDERER_UNKNOWN);

/// True when embedded UI shaders are present AND off-Present GPU UI preparation
/// has succeeded without a runtime device/PSO/resource failure.
#[allow(dead_code)]
#[inline]
pub(crate) fn retained_ready() -> bool {
    shaders_available() && RENDERER_READY.load(Ordering::Acquire) == RENDERER_READY_OK
}

static FALLBACK_NOTIFY_PENDING: AtomicBool = AtomicBool::new(false);
static PROGRESS_REPUBLISH_PENDING: AtomicBool = AtomicBool::new(false);
static FALLBACK_COORD: OnceLock<Arc<PrepCoordinator>> = OnceLock::new();
/// Registry of pre-started `PrepCoordinator` instances (touched ONLY off-Present
/// during `Host::new` and `boot-ui` teardown) so post-boot cleanup strips Boot
/// resources from any unpolled `PrepQueue.completed` slot in every presenter.
static PREP_COORDS: Mutex<Vec<Weak<PrepCoordinator>>> = Mutex::new(Vec::new());

/// Off-Present post-boot cleanup (called when `boot-ui` exits on `PHASE_DONE`):
/// strips `Surface::Boot` caches and upload rings from any completed-but-unpolled
/// `PreparedOutput` across every presenter coordinator (including hidden or
/// inactive secondary presenters).
pub(crate) fn reclaim_queued_boot_resources_off_present() {
    let mut reg = PREP_COORDS.lock().unwrap_or_else(|e| e.into_inner());
    reg.retain(|w| {
        if let Some(coord) = w.upgrade() {
            coord.release_queued_boot();
            true
        } else {
            false
        }
    });
}

/// True when retained GPU UI initialization permanently failed for this process.
#[inline]
pub(crate) fn renderer_failed() -> bool {
    RENDERER_READY.load(Ordering::Acquire) == RENDERER_FAILED
}

/// True when retained GPU UI cannot run (embedded shaders absent or runtime
/// device/PSO initialization failed) and legacy off-Present fallback is active.
#[inline]
pub(crate) fn use_legacy_fallback() -> bool {
    !shaders_available() || renderer_failed()
}

/// Lock-free, zero-allocation Present-safe wake requesting an off-Present
/// `Surface::Progress` / legacy progress rebuild (on swapchain format, size,
/// or HDR state change). Coalesces duplicate wakes until the worker consumes
/// the pending flag.
pub(crate) fn wake_progress_republish_nonblocking() {
    if !PROGRESS_REPUBLISH_PENDING.swap(true, Ordering::AcqRel)
        && let Some(coord) = FALLBACK_COORD.get()
    {
        coord.unpark_worker();
    }
}

/// Atomically consume a pending progress-republish request (used by both
/// `larp-ui-prep` and `pipeline::make::progress()` fallback recovery).
pub(crate) fn take_progress_republish_pending() -> bool {
    PROGRESS_REPUBLISH_PENDING.swap(false, Ordering::AcqRel)
}

/// Lock-free, zero-allocation Present-safe failure publication: atomically
/// disables the retained renderer and unparks the pre-started off-Present
/// `larp-ui-prep` worker via a sticky permit token (zero lost-wakeup race).
pub(crate) fn mark_renderer_failed_atomic() {
    RENDERER_READY.store(RENDERER_FAILED, Ordering::Release);
    FALLBACK_NOTIFY_PENDING.store(true, Ordering::Release);
    if let Some(coord) = FALLBACK_COORD.get() {
        coord.notify_fallback_nonblocking();
    }
}

/// Off-Present fallback recovery (ONLY called from the `larp-ui-prep` worker
/// thread, never from Present): wakes boot, progress, and HUD workers.
fn notify_renderer_failed_off_present() {
    super::boot::wake_worker();
    super::republish_progress_on_fallback();
    super::perf::wake_on_fallback();
}

// ---------------------------------------------------------------------------
// Core geometry & surface contracts
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Surface {
    Boot = 0,
    Menu = 1,
    Hud = 2,
    Progress = 3,
    Notice = 4,
}

pub(crate) const SURFACE_COUNT: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub(crate) enum Transfer {
    /// Hardware sRGB RTV view (`*_UNORM_SRGB`) or linear SDR back buffer.
    LinearSdr = 0,
    /// Linear BT.709 FP16 scRGB (1.0 = 80 nits, preserves extended range & negatives).
    ScRgb = 1,
    /// ST 2084 PQ / BT.2020 10-bit HDR10 back buffer (requires bounded scratch copy).
    Pq2020 = 2,
    /// Gamma 2.2 10-bit SDR back buffer (requires bounded scratch copy).
    G22 = 3,
    /// Software piecewise sRGB when hardware SRGB RTV view is unavailable (bounded scratch).
    SrgbSw = 4,
}

impl Transfer {
    /// True when the swapchain back buffer supports direct hardware linear blending.
    #[inline]
    pub(crate) fn is_direct(self) -> bool {
        matches!(self, Self::LinearSdr | Self::ScRgb)
    }

    /// Resolve the effective output transfer from swapchain format and HDR state.
    pub(crate) fn resolve(format: DXGI_FORMAT, back_is_pq: bool, hdr_active: bool) -> Self {
        match format {
            DXGI_FORMAT_R16G16B16A16_FLOAT if hdr_active => Self::ScRgb,
            DXGI_FORMAT_R16G16B16A16_FLOAT => Self::LinearSdr,
            DXGI_FORMAT_R10G10B10A2_UNORM if back_is_pq => Self::Pq2020,
            DXGI_FORMAT_R10G10B10A2_UNORM => Self::G22,
            DXGI_FORMAT_R8G8B8A8_UNORM | DXGI_FORMAT_B8G8R8A8_UNORM => Self::LinearSdr,
            _ => Self::SrgbSw,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Rect {
    pub(crate) x: u32,
    pub(crate) y: u32,
    pub(crate) w: u32,
    pub(crate) h: u32,
}

impl Rect {
    pub(crate) const fn new(x: u32, y: u32, w: u32, h: u32) -> Self {
        Self { x, y, w, h }
    }

    pub(crate) const fn is_empty(self) -> bool {
        self.w == 0 || self.h == 0
    }

    pub(crate) fn to_d3d(self) -> RECT {
        RECT {
            left: self.x as i32,
            top: self.y as i32,
            right: self.x.saturating_add(self.w) as i32,
            bottom: self.y.saturating_add(self.h) as i32,
        }
    }
}

pub(crate) const KIND_RECT: u32 = 0;
pub(crate) const KIND_BORDER: u32 = 1;
pub(crate) const KIND_SEGMENT: u32 = 2;
pub(crate) const KIND_MASK: u32 = 3;
pub(crate) const KIND_SUNSET: u32 = 4;
pub(crate) const KIND_MARK_GRAD: u32 = 5;

/// 48-byte unit-quad UI instance record read by `ui_vs` via `ByteAddressBuffer`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Instance {
    /// `[x, y, w, h]` in surface cache pixels.
    pub(crate) bounds: [f32; 4],
    /// UV rect `[u0, v0, u1, v1]` (`KIND_MASK`), local segment endpoints
    /// `[x0, y0, x1, y1]` (`KIND_SEGMENT`), or gradient range `[t0, t1, 0, 0]` (`KIND_SUNSET`).
    pub(crate) uv_or_line: [f32; 4],
    /// Straight sRGB packed `0xAABBGGRR`.
    pub(crate) rgba8: u32,
    /// Primitive kind (`KIND_*`).
    pub(crate) kind: u32,
    /// Corner radius in cache pixels.
    pub(crate) radius: f32,
    /// Border or line stroke width in cache pixels.
    pub(crate) stroke: f32,
}

const _: () = assert!(std::mem::size_of::<Instance>() == 48);

impl Instance {
    pub(crate) const fn rect(x: f32, y: f32, w: f32, h: f32, color: Rgba8, radius: f32) -> Self {
        Self {
            bounds: [x, y, w, h],
            uv_or_line: [0.0; 4],
            rgba8: color.pack(),
            kind: KIND_RECT,
            radius,
            stroke: 0.0,
        }
    }

    pub(crate) const fn border(x: f32, y: f32, w: f32, h: f32, color: Rgba8, radius: f32, stroke: f32) -> Self {
        Self {
            bounds: [x, y, w, h],
            uv_or_line: [0.0; 4],
            rgba8: color.pack(),
            kind: KIND_BORDER,
            radius,
            stroke,
        }
    }

    pub(crate) fn segment(x0: f32, y0: f32, x1: f32, y1: f32, color: Rgba8, stroke: f32) -> Self {
        let pad = stroke.max(1.0) * 0.5 + 1.5;
        let min_x = x0.min(x1) - pad;
        let min_y = y0.min(y1) - pad;
        let max_x = x0.max(x1) + pad;
        let max_y = y0.max(y1) + pad;
        Self {
            bounds: [min_x, min_y, max_x - min_x, max_y - min_y],
            uv_or_line: [x0 - min_x, y0 - min_y, x1 - min_x, y1 - min_y],
            rgba8: color.pack(),
            kind: KIND_SEGMENT,
            radius: 0.0,
            stroke,
        }
    }

    pub(crate) const fn mask(x: f32, y: f32, w: f32, h: f32, uv: [f32; 4], color: Rgba8) -> Self {
        Self {
            bounds: [x, y, w, h],
            uv_or_line: uv,
            rgba8: color.pack(),
            kind: KIND_MASK,
            radius: 0.0,
            stroke: 0.0,
        }
    }

    pub(crate) const fn mark_grad(x: f32, y: f32, w: f32, h: f32, uv: [f32; 4]) -> Self {
        Self {
            bounds: [x, y, w, h],
            uv_or_line: uv,
            rgba8: Rgba8(255, 255, 255, 255).pack(),
            kind: KIND_MARK_GRAD,
            radius: 0.0,
            stroke: 0.0,
        }
    }

    pub(crate) const fn sunset_bar(x: f32, y: f32, w: f32, h: f32, t0: f32, t1: f32, radius: f32) -> Self {
        Self {
            bounds: [x, y, w, h],
            uv_or_line: [t0, t1, 0.0, 0.0],
            rgba8: Rgba8(255, 255, 255, 255).pack(),
            kind: KIND_SUNSET,
            radius,
            stroke: 0.0,
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Region {
    pub(crate) clip: Rect,
    pub(crate) first: u32,
    pub(crate) count: u32,
    #[allow(dead_code)]
    pub(crate) version: u64,
}

// ---------------------------------------------------------------------------
// 512x512 R8 Inter + procedural brand mark/icon shelf atlas
// ---------------------------------------------------------------------------

const INTER_BIN: &[u8] = include_bytes!("hud/inter.bin");
pub(crate) const ATLAS_DIM: u32 = 512;
pub(crate) const GLYPH_COUNT: usize = 4 * 95;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Face {
    Label = 0,
    Value = 1,
    #[allow(dead_code)] // Consumed by Child 2B F9 HUD large FPS figures.
    Figure = 2,
    Display = 3,
}

impl Face {
    #[inline]
    pub(crate) fn factor(self) -> f32 {
        match self {
            Self::Display => 0.5,
            _ => 2.0 / 3.0,
        }
    }

    #[inline]
    pub(crate) fn index(self, ch: u8) -> usize {
        let c = if (32..=126).contains(&ch) { ch } else { b'?' };
        self as usize * 95 + (c - 32) as usize
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct GlyphMetric {
    pub(crate) w: u8,
    pub(crate) h: u8,
    pub(crate) left: i8,
    pub(crate) top: i8,
    pub(crate) advance_64: u16,
    pub(crate) uv: [f32; 4],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Icon {
    MarkUpper = 0,
    MarkLower = 1,
    MarkHorizon = 2,
    Check = 3,
    BrokenCircle = 4,
    ReturnArrow = 5,
    WarningDiamond = 6,
    Lock = 7,
    CloseX = 8,
}

const ICON_COUNT: usize = 9;

/// Packed 512x512 R8 atlas plus glyph and baked brand-mark/icon metrics.
pub(crate) struct AtlasData {
    pub(crate) pixels: Vec<u8>,
    pub(crate) glyphs: [GlyphMetric; GLYPH_COUNT],
    pub(crate) icons: [[f32; 4]; ICON_COUNT],
    #[allow(dead_code)]
    pub(crate) glyph_rows_used: u32,
}

static ATLAS_DATA: OnceLock<AtlasData> = OnceLock::new();

pub(crate) fn atlas_data() -> &'static AtlasData {
    ATLAS_DATA.get_or_init(AtlasData::build)
}

impl AtlasData {
    fn build() -> Self {
        let dim = ATLAS_DIM as usize;
        let mut pixels = vec![0u8; dim * dim];
        let mut glyphs = [GlyphMetric::default(); GLYPH_COUNT];
        let pad = 2usize;
        let mut pen_x = pad;
        let mut pen_y = pad;
        let mut shelf_h = 0usize;

        for (idx, metric) in glyphs.iter_mut().enumerate() {
            let rec = &INTER_BIN[idx * 10..idx * 10 + 10];
            let w = rec[0] as usize;
            let h = rec[1] as usize;
            let left = rec[2] as i8;
            let top = rec[3] as i8;
            let advance_64 = u16::from_le_bytes([rec[4], rec[5]]);
            let offset = u32::from_le_bytes([rec[6], rec[7], rec[8], rec[9]]) as usize;

            let mut uv = [0.0f32; 4];
            if w > 0 && h > 0 {
                if pen_x + w + pad > dim {
                    pen_x = pad;
                    pen_y += shelf_h + pad;
                    shelf_h = 0;
                }
                assert!(pen_y + h + pad <= dim, "Inter atlas overflow at glyph {idx}");
                let src = &INTER_BIN[offset..offset + w * h];
                for row in 0..h {
                    let dst_off = (pen_y + row) * dim + pen_x;
                    pixels[dst_off..dst_off + w].copy_from_slice(&src[row * w..(row + 1) * w]);
                }
                let inv = 1.0 / ATLAS_DIM as f32;
                uv = [
                    pen_x as f32 * inv,
                    pen_y as f32 * inv,
                    (pen_x + w) as f32 * inv,
                    (pen_y + h) as f32 * inv,
                ];
                pen_x += w + pad;
                shelf_h = shelf_h.max(h);
            }
            *metric = GlyphMetric {
                w: w as u8,
                h: h as u8,
                left,
                top,
                advance_64,
                uv,
            };
        }

        let glyph_rows_used = (pen_y + shelf_h + pad) as u32;
        let mut icons = [[0.0f32; 4]; ICON_COUNT];

        // Bake 4x4 supersampled procedural Split-V brand mark (64x64) and status icons (32x32)
        // in free rows below the Inter glyphs.
        let icon_y = (glyph_rows_used as usize + 4).max(324);
        let mut ix = pad;
        let mut bake = |slot: Icon, size: usize, eval: &dyn Fn(f32, f32) -> bool| {
            assert!(ix + size + pad <= dim && icon_y + size + pad <= dim, "icon atlas overflow");
            for py in 0..size {
                for px in 0..size {
                    let mut hits = 0u32;
                    for sy in 0..4 {
                        for sx in 0..4 {
                            // Map to canonical 32x32 design space.
                            let gx = ((px as f32 + (sx as f32 + 0.5) * 0.25) / size as f32) * 32.0;
                            let gy = ((py as f32 + (sy as f32 + 0.5) * 0.25) / size as f32) * 32.0;
                            if eval(gx, gy) {
                                hits += 1;
                            }
                        }
                    }
                    pixels[(icon_y + py) * dim + (ix + px)] = ((hits * 255 + 8) / 16) as u8;
                }
            }
            let inv = 1.0 / ATLAS_DIM as f32;
            icons[slot as usize] = [
                ix as f32 * inv,
                icon_y as f32 * inv,
                (ix + size) as f32 * inv,
                (icon_y + size) as f32 * inv,
            ];
            ix += size + pad;
        };

        // Split-V mark upper halves: (2,5)(8,5)(14,17)(8,17) and (24,5)(30,5)(24,17)(18,17)
        bake(Icon::MarkUpper, 64, &|x, y| {
            point_in_quad(x, y, [(2.0, 5.0), (8.0, 5.0), (14.0, 17.0), (8.0, 17.0)])
                || point_in_quad(x, y, [(24.0, 5.0), (30.0, 5.0), (24.0, 17.0), (18.0, 17.0)])
        });
        // Split-V mark lower V: (9,19)(23,19)(18,28)(14,28)
        bake(Icon::MarkLower, 64, &|x, y| {
            point_in_quad(x, y, [(9.0, 19.0), (23.0, 19.0), (18.0, 28.0), (14.0, 28.0)])
        });
        // Split-V horizon strokes: x=2..7 and x=25..30, y=18..20
        bake(Icon::MarkHorizon, 64, &|x, y| {
            (18.0..=20.0).contains(&y) && ((2.0..=7.0).contains(&x) || (25.0..=30.0).contains(&x))
        });

        // Status & UI icons (32x32)
        bake(Icon::Check, 32, &|x, y| {
            dist_seg(x, y, 6.0, 17.0, 13.0, 24.0) <= 2.2 || dist_seg(x, y, 13.0, 24.0, 26.0, 9.0) <= 2.2
        });
        bake(Icon::BrokenCircle, 32, &|x, y| {
            let dx = x - 16.0;
            let dy = y - 16.0;
            let r = (dx * dx + dy * dy).sqrt();
            let ang = dy.atan2(dx);
            // Ring with clean gap in upper-right quadrant + arrowhead tip.
            let ring = (r - 10.0).abs() <= 2.1 && !(-0.85..0.15).contains(&ang);
            let arrow = dist_seg(x, y, 22.0, 7.0, 27.0, 9.0) <= 1.8 || dist_seg(x, y, 22.0, 7.0, 20.0, 12.5) <= 1.8;
            ring || arrow
        });
        bake(Icon::ReturnArrow, 32, &|x, y| {
            let shaft = dist_seg(x, y, 8.0, 20.0, 23.0, 20.0) <= 2.0
                || dist_seg(x, y, 23.0, 20.0, 23.0, 10.0) <= 2.0
                || dist_seg(x, y, 23.0, 10.0, 14.0, 10.0) <= 2.0;
            let head = dist_seg(x, y, 8.0, 20.0, 13.5, 15.0) <= 2.0
                || dist_seg(x, y, 8.0, 20.0, 13.5, 25.0) <= 2.0;
            shaft || head
        });
        bake(Icon::WarningDiamond, 32, &|x, y| {
            let d = (x - 16.0).abs() + (y - 16.0).abs();
            let border = (10.5..=14.0).contains(&d);
            let stem = (14.4..=17.6).contains(&x) && (9.5..=18.5).contains(&y);
            let dot = (x - 16.0).powi(2) + (y - 22.5).powi(2) <= 2.0 * 2.0;
            border || stem || dot
        });
        bake(Icon::Lock, 32, &|x, y| {
            let body = (7.0..=25.0).contains(&x) && (15.0..=27.0).contains(&y);
            let dx = x - 16.0;
            let dy = y - 15.0;
            let r = (dx * dx + dy * dy).sqrt();
            let shackle = dy <= 0.0 && (r - 6.0).abs() <= 2.0;
            body || shackle
        });
        bake(Icon::CloseX, 32, &|x, y| {
            dist_seg(x, y, 8.0, 8.0, 24.0, 24.0) <= 2.1 || dist_seg(x, y, 24.0, 8.0, 8.0, 24.0) <= 2.1
        });

        Self {
            pixels,
            glyphs,
            icons,
            glyph_rows_used,
        }
    }

    /// Measure exact text advance width in logical units (same math as `typeface.rs`).
    pub(crate) fn measure(&self, face: Face, text: &str, scale: f32) -> f32 {
        let factor = face.factor() / 64.0 * scale;
        text.bytes().map(|c| f32::from(self.glyphs[face.index(c)].advance_64) * factor).sum()
    }

    /// Emit text glyph instances into `out`, returning the final pen X in cache pixels.
    pub(crate) fn emit_text(
        &self,
        out: &mut Vec<Instance>,
        face: Face,
        text: &str,
        x_px: f32,
        baseline_px: f32,
        scale: f32,
        color: Rgba8,
    ) -> f32 {
        let k = scale * face.factor();
        let adv_k = k / 64.0;
        let mut pen = x_px;
        let base = baseline_px.round();
        for c in text.bytes() {
            let g = self.glyphs[face.index(c)];
            if g.w > 0 && g.h > 0 {
                let gx = pen.round() + (f32::from(g.left) * k).round();
                let gy = base + (f32::from(g.top) * k).round();
                let gw = (f32::from(g.w) * k).max(1.0);
                let gh = (f32::from(g.h) * k).max(1.0);
                out.push(Instance::mask(gx, gy, gw, gh, g.uv, color));
            }
            pen += f32::from(g.advance_64) * adv_k;
        }
        pen
    }

    /// Emit the procedural "After Sunset" split-V brand mark at `(x, y, size)`.
    /// At `>= 24 px`, uses the horizontal Pink-to-Restart linear gradient on the
    /// upper pieces plus the Reset horizon strokes; at `16..24 px`, solid Pink + Aqua.
    pub(crate) fn emit_brand_mark(&self, out: &mut Vec<Instance>, x: f32, y: f32, size: f32) {
        if size >= 24.0 {
            out.push(Instance::mark_grad(x, y, size, size, self.icons[Icon::MarkUpper as usize]));
            out.push(Instance::mask(x, y, size, size, self.icons[Icon::MarkLower as usize], style::AQUA));
            out.push(Instance::mask(x, y, size, size, self.icons[Icon::MarkHorizon as usize], style::RESET));
        } else {
            out.push(Instance::mask(x, y, size, size, self.icons[Icon::MarkUpper as usize], style::PINK));
            out.push(Instance::mask(x, y, size, size, self.icons[Icon::MarkLower as usize], style::AQUA));
        }
    }

    /// Emit a geometric status icon.
    pub(crate) fn emit_icon(&self, out: &mut Vec<Instance>, icon: Icon, x: f32, y: f32, size: f32, color: Rgba8) {
        out.push(Instance::mask(x, y, size, size, self.icons[icon as usize], color));
    }
}

fn point_in_quad(px: f32, py: f32, q: [(f32, f32); 4]) -> bool {
    let mut pos = 0u32;
    let mut neg = 0u32;
    for i in 0..4 {
        let (x0, y0) = q[i];
        let (x1, y1) = q[(i + 1) % 4];
        let cross = (x1 - x0) * (py - y0) - (y1 - y0) * (px - x0);
        if cross >= 0.0 {
            pos += 1;
        }
        if cross <= 0.0 {
            neg += 1;
        }
    }
    pos == 4 || neg == 4
}

fn dist_seg(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let pax = px - ax;
    let pay = py - ay;
    let bax = bx - ax;
    let bay = by - ay;
    let denom = (bax * bax + bay * bay).max(1e-6);
    let h = ((pax * bax + pay * bay) / denom).clamp(0.0, 1.0);
    ((pax - bax * h).powi(2) + (pay - bay * h).powi(2)).sqrt()
}

// ---------------------------------------------------------------------------
// Bounded 4-slot upload ring (Free -> Writing -> Ready -> Recording -> InFlight -> Free)
// ---------------------------------------------------------------------------

pub(crate) const UPLOAD_SLOTS: usize = 4;
pub(crate) const UPLOAD_CAPACITY_INSTANCES: usize = 8192;
pub(crate) const UPLOAD_SLOT_BYTES: u64 = (UPLOAD_CAPACITY_INSTANCES * std::mem::size_of::<Instance>()) as u64;

const SLOT_FREE: u8 = 0;
const SLOT_WRITING: u8 = 1;
const SLOT_READY: u8 = 2;
const SLOT_RECORDING: u8 = 3;
const SLOT_IN_FLIGHT: u8 = 4;

struct UploadRingInner {
    states: [AtomicU8; UPLOAD_SLOTS],
    versions: [AtomicU64; UPLOAD_SLOTS],
    counts: [AtomicU32; UPLOAD_SLOTS],
    /// Monotonic highest version already claimed by the presenter; older Ready
    /// slots (`version <= last_taken`) are reclaimed instead of delivered out of order.
    last_taken: AtomicU64,
    /// GPU resources and persistently mapped write-combined pointers.
    /// Length is `UPLOAD_SLOTS` when backed by D3D12, or empty in pure unit tests.
    buffers: Vec<(ID3D12Resource, *mut u8)>,
}

// SAFETY: `ID3D12Resource` is free-threaded; mapped pointers are strictly
// synchronized via the `states` atomic state machine (no concurrent CPU writes
// or GPU reads on any slot).
unsafe impl Send for UploadRingInner {}
unsafe impl Sync for UploadRingInner {}

pub(crate) struct UploadRing {
    inner: Arc<UploadRingInner>,
}

/// Fence-protected lease keeping a recorded upload slot in `InFlight` until
/// the command list's GPU fence completes and drops this lease.
pub(crate) struct SlotLease {
    inner: Arc<UploadRingInner>,
    slot: usize,
    len: u32,
}

impl SlotLease {
    #[allow(dead_code)]
    #[inline]
    pub(crate) fn slot_index(&self) -> usize {
        self.slot
    }

    #[inline]
    pub(crate) fn len(&self) -> u32 {
        self.len
    }

    pub(crate) fn gpu_va(&self) -> u64 {
        // SAFETY: `self.slot` is held in `Recording`/`InFlight` and backed by `buffers`.
        unsafe { self.inner.buffers[self.slot].0.GetGPUVirtualAddress() }
    }
}

impl Drop for SlotLease {
    fn drop(&mut self) {
        self.inner.states[self.slot].store(SLOT_FREE, Ordering::Release);
    }
}

impl UploadRing {
    pub(crate) fn new_gpu(host: &crate::host::Host) -> Option<Self> {
        let mut buffers = Vec::with_capacity(UPLOAD_SLOTS);
        for _ in 0..UPLOAD_SLOTS {
            let (res, ptr) = host.upload_buffer(crate::hostmem::Pool::Upload, UPLOAD_SLOT_BYTES)?;
            buffers.push((res, ptr));
        }
        Some(Self {
            inner: Arc::new(UploadRingInner {
                states: [const { AtomicU8::new(SLOT_FREE) }; UPLOAD_SLOTS],
                versions: [const { AtomicU64::new(0) }; UPLOAD_SLOTS],
                counts: [const { AtomicU32::new(0) }; UPLOAD_SLOTS],
                last_taken: AtomicU64::new(0),
                buffers,
            }),
        })
    }

    #[cfg(test)]
    fn new_mock() -> Self {
        Self {
            inner: Arc::new(UploadRingInner {
                states: [const { AtomicU8::new(SLOT_FREE) }; UPLOAD_SLOTS],
                versions: [const { AtomicU64::new(0) }; UPLOAD_SLOTS],
                counts: [const { AtomicU32::new(0) }; UPLOAD_SLOTS],
                last_taken: AtomicU64::new(0),
                buffers: Vec::new(),
            }),
        }
    }

    /// Producer: acquire a free (or unclaimed Ready) slot, write `instances`
    /// once without reading write-combined memory, and publish `Ready`.
    /// Returns `None` if all 4 slots are `Recording`/`InFlight` (caller coalesces).
    pub(crate) fn publish(&self, version: u64, instances: &[Instance]) -> Option<usize> {
        if version == 0 || instances.len() > UPLOAD_CAPACITY_INSTANCES {
            return None;
        }
        let slot = self.claim_writable()?;
        if !self.inner.buffers.is_empty() && !instances.is_empty() {
            let dst = self.inner.buffers[slot].1;
            let bytes = std::mem::size_of_val(instances);
            // SAFETY: `slot` is exclusively owned in `SLOT_WRITING`, and `bytes <= UPLOAD_SLOT_BYTES`.
            unsafe {
                std::ptr::copy_nonoverlapping(instances.as_ptr().cast::<u8>(), dst, bytes);
            }
        }
        self.inner.versions[slot].store(version, Ordering::Relaxed);
        self.inner.counts[slot].store(instances.len() as u32, Ordering::Relaxed);
        self.inner.states[slot].store(SLOT_READY, Ordering::Release);
        Some(slot)
    }

    fn claim_writable(&self) -> Option<usize> {
        for i in 0..UPLOAD_SLOTS {
            if self.inner.states[i]
                .compare_exchange(SLOT_FREE, SLOT_WRITING, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
            {
                return Some(i);
            }
        }
        // Reclaim the oldest unclaimed Ready slot if no Free slot is available.
        let mut oldest: Option<(usize, u64)> = None;
        for i in 0..UPLOAD_SLOTS {
            if self.inner.states[i].load(Ordering::Acquire) == SLOT_READY {
                let v = self.inner.versions[i].load(Ordering::Relaxed);
                if oldest.is_none_or(|(_, best)| v < best) {
                    oldest = Some((i, v));
                }
            }
        }
        if let Some((i, _)) = oldest
            && self.inner.states[i]
                .compare_exchange(SLOT_READY, SLOT_WRITING, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
        {
            return Some(i);
        }
        None
    }

    /// Reset or roll back the monotonicity floor after resize or unsubmitted rollback.
    pub(crate) fn set_floor(&self, floor: u64) {
        self.inner.last_taken.store(floor, Ordering::Release);
    }

    /// Presenter: claim the newest `Ready` slot strictly newer than `last_taken`
    /// (`Ready -> Recording -> InFlight`), reclaiming obsolete older `Ready`
    /// slots back to `Free` so stale revisions are never delivered out of order.
    pub(crate) fn take_latest(&self) -> Option<(u64, SlotLease)> {
        for _ in 0..UPLOAD_SLOTS {
            let floor = self.inner.last_taken.load(Ordering::Acquire);
            let mut best: Option<(usize, u64)> = None;
            for i in 0..UPLOAD_SLOTS {
                if self.inner.states[i].load(Ordering::Acquire) == SLOT_READY {
                    let v = self.inner.versions[i].load(Ordering::Relaxed);
                    if v <= floor {
                        // Obsolete Ready slot; try to recycle to Free (only if still that stale version).
                        if self.inner.states[i]
                            .compare_exchange(SLOT_READY, SLOT_RECORDING, Ordering::Acquire, Ordering::Relaxed)
                            .is_ok()
                        {
                            let actual_v = self.inner.versions[i].load(Ordering::Relaxed);
                            if actual_v <= floor {
                                self.inner.states[i].store(SLOT_FREE, Ordering::Release);
                            } else {
                                // Producer published a newer revision before our CAS; put it back Ready.
                                self.inner.states[i].store(SLOT_READY, Ordering::Release);
                            }
                        }
                        continue;
                    }
                    if best.is_none_or(|(_, bv)| v > bv) {
                        best = Some((i, v));
                    }
                }
            }
            let (slot, _) = best?;
            if self.inner.states[slot]
                .compare_exchange(SLOT_READY, SLOT_RECORDING, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
            {
                // Re-read version and count under exclusive `SLOT_RECORDING` ownership.
                let version = self.inner.versions[slot].load(Ordering::Relaxed);
                let len = self.inner.counts[slot].load(Ordering::Relaxed);
                if version <= self.inner.last_taken.load(Ordering::Acquire) {
                    self.inner.states[slot].store(SLOT_FREE, Ordering::Release);
                    continue;
                }
                self.inner.last_taken.fetch_max(version, Ordering::AcqRel);
                self.inner.states[slot].store(SLOT_IN_FLIGHT, Ordering::Release);
                // Reclaim any older Ready slots superseded by `version`.
                for j in 0..UPLOAD_SLOTS {
                    if j != slot && self.inner.states[j].load(Ordering::Acquire) == SLOT_READY {
                        let v = self.inner.versions[j].load(Ordering::Relaxed);
                        if v <= version
                            && self.inner.states[j]
                                .compare_exchange(SLOT_READY, SLOT_RECORDING, Ordering::Acquire, Ordering::Relaxed)
                                .is_ok()
                        {
                            if self.inner.versions[j].load(Ordering::Relaxed) <= version {
                                self.inner.states[j].store(SLOT_FREE, Ordering::Release);
                            } else {
                                self.inner.states[j].store(SLOT_READY, Ordering::Release);
                            }
                        }
                    }
                }
                return Some((
                    version,
                    SlotLease {
                        inner: Arc::clone(&self.inner),
                        slot,
                        len,
                    },
                ));
            }
        }
        None
    }
}

// ---------------------------------------------------------------------------
// Inline fence-protected Hold (embedded in `host.rs` `ahead` and `dlssfg::OwnList`)
// ---------------------------------------------------------------------------

/// Maximum distinct SRV heaps that can be bound during one recorded command
/// list (`SURFACE_COUNT` raster resizes + 1 scratch resize).
const HOLD_HEAP_CAP: usize = SURFACE_COUNT + 1;

/// Fence-protected lifetime pin for everything referenced by one recorded UI
/// command list. Stored inline (`Option<Hold>`) on the owning command list so
/// zero `Vec<Held>` or boxed retirement allocation occurs on Present.
pub(crate) struct Hold {
    pub(crate) epoch: Option<Arc<UiDevice>>,
    pub(crate) srv_heaps: [Option<Arc<ID3D12DescriptorHeap>>; HOLD_HEAP_CAP],
    pub(crate) slots: [Option<SlotLease>; SURFACE_COUNT],
    pub(crate) caches: [Option<Arc<SurfaceCache>>; SURFACE_COUNT],
    pub(crate) scratch: Option<Arc<ScratchTex>>,
    /// One-shot atlas+sunset upload staging buffer retained through the first
    /// UI list's proven submission on the existing graphics queue (zero UI fence).
    pub(crate) atlas_init_staging: Option<ID3D12Resource>,
    pub(crate) atlas_init_pending: bool,
    pub(crate) composited: bool,
    pub(crate) legacy_boot: Option<ID3D12Resource>,
    pub(crate) legacy_progress: Option<ID3D12Resource>,
    pub(crate) legacy_panels: Option<Vec<super::Held>>,
    #[cfg(test)]
    pub(crate) test_drop_tx: Option<std::sync::mpsc::Sender<std::thread::ThreadId>>,
}

// SAFETY: Every field is `Send` (`ID3D12Resource` / `ID3D12DescriptorHeap` are free-threaded).
unsafe impl Send for Hold {}

impl Drop for Hold {
    fn drop(&mut self) {
        if self.atlas_init_pending {
            self.quarantine_uncertain();
        }
        #[cfg(test)]
        if let Some(tx) = self.test_drop_tx.take() {
            let _ = tx.send(std::thread::current().id());
        }
    }
}

impl Hold {
    pub(crate) fn is_empty(&self) -> bool {
        let base = self.epoch.is_none()
            && self.srv_heaps.iter().all(Option::is_none)
            && self.slots.iter().all(Option::is_none)
            && self.caches.iter().all(Option::is_none)
            && self.scratch.is_none()
            && self.atlas_init_staging.is_none()
            && !self.atlas_init_pending
            && self.legacy_boot.is_none()
            && self.legacy_progress.is_none()
            && self.legacy_panels.is_none();
        #[cfg(test)]
        {
            base && self.test_drop_tx.is_none()
        }
        #[cfg(not(test))]
        {
            base
        }
    }

    pub(crate) fn empty() -> Self {
        Self {
            epoch: None,
            srv_heaps: [const { None }; HOLD_HEAP_CAP],
            slots: [const { None }; SURFACE_COUNT],
            caches: [const { None }; SURFACE_COUNT],
            scratch: None,
            atlas_init_staging: None,
            atlas_init_pending: false,
            composited: false,
            legacy_boot: None,
            legacy_progress: None,
            legacy_panels: None,
            #[cfg(test)]
            test_drop_tx: None,
        }
    }

    /// Commit any one-shot atlas initialization recorded in this list AFTER
    /// confirmed submission on the existing graphics queue.
    pub(crate) fn confirm_submitted(&mut self) {
        if self.atlas_init_pending {
            self.atlas_init_pending = false;
            if let Some(dev) = &self.epoch {
                dev.confirm_atlas_init_submitted();
            }
        }
    }

    /// Quarantine any uncommitted one-shot atlas initialization if recording or
    /// submission failed/became uncertain (never sample uninitialized textures).
    pub(crate) fn quarantine_uncertain(&mut self) {
        if self.atlas_init_pending {
            self.atlas_init_pending = false;
            if let Some(dev) = &self.epoch {
                dev.quarantine_atlas_init();
            }
        }
    }

    /// Pin `heap` for this command list without displacing any earlier bound heap.
    fn pin_srv_heap(&mut self, heap: &Arc<ID3D12DescriptorHeap>) {
        for slot in &mut self.srv_heaps {
            match slot {
                Some(existing) if Arc::ptr_eq(existing, heap) => return,
                None => {
                    *slot = Some(Arc::clone(heap));
                    return;
                }
                _ => {}
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Immutable per-device retained renderer assets (`UiDevice`)
// ---------------------------------------------------------------------------

/// Atlas+sunset first-draw upload state machine (no dedicated UI queue/fence):
/// `PENDING -> RECORDING -> SUBMITTED` on first proven graphics submission, or
/// `RECORDING -> QUARANTINED` if recording/submission fails or is uncertain.
const ATLAS_INIT_PENDING: u8 = 0;
const ATLAS_INIT_RECORDING: u8 = 1;
const ATLAS_INIT_SUBMITTED: u8 = 2;
const ATLAS_INIT_QUARANTINED: u8 = 3;

struct PendingAtlasInit {
    staging_buf: ID3D12Resource,
    atlas_footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    sunset_footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
}

// SAFETY: `ID3D12Resource` is free-threaded; moved into the first UI `Hold`.
unsafe impl Send for PendingAtlasInit {}

pub(crate) struct UiDevice {
    raster_root: ID3D12RootSignature,
    raster_pso: ID3D12PipelineState,
    comp_root: ID3D12RootSignature,
    comp_psos: Mutex<Vec<(i32, bool, Option<ID3D12PipelineState>)>>,
    atlas_tex: ID3D12Resource,
    sunset_tex: ID3D12Resource,
    /// Staged atlas+sunset upload recorded onto the first UI draw's existing
    /// graphics command list (never creates a dedicated UI queue or fence).
    atlas_init_state: AtomicU8,
    pending_atlas_init: Mutex<Option<PendingAtlasInit>>,
}

// SAFETY: D3D12 device objects are free-threaded; mutable fields are guarded.
unsafe impl Send for UiDevice {}
unsafe impl Sync for UiDevice {}

static UI_DEVICE: Mutex<Option<Arc<UiDevice>>> = Mutex::new(None);

impl UiDevice {
    pub(crate) fn get_or_init(host: &crate::host::Host) -> Option<Arc<Self>> {
        if !shaders_available() {
            return None;
        }
        let mut guard = UI_DEVICE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(dev) = guard.as_ref() {
            return Some(Arc::clone(dev));
        }
        match Self::create(host) {
            Ok(dev) => {
                let arc = Arc::new(dev);
                *guard = Some(Arc::clone(&arc));
                Some(arc)
            }
            Err(e) => {
                tracing::warn!(error = %e, "overlay: retained GPU UI initialization failed; keeping fallback");
                None
            }
        }
    }

    fn create(host: &crate::host::Host) -> windows::core::Result<Self> {
        let device = &host.device;
        let raster_root = make_raster_root(device)?;
        let raster_pso = make_raster_pso(device, &raster_root)?;
        let comp_root = make_composite_root(device)?;

        let atlas_tex = create_default_tex2d(
            device,
            ATLAS_DIM,
            ATLAS_DIM,
            DXGI_FORMAT_R8_UNORM,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_COPY_DEST,
        )?;
        let sunset_tex = create_default_tex2d(
            device,
            256,
            1,
            DXGI_FORMAT_R8G8B8A8_UNORM_SRGB,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_COPY_DEST,
        )?;

        // Pack atlas (512x512 R8, row pitch 512) + sunset strip (256x1 RGBA8, row pitch 1024)
        // into one staging upload buffer. The copy + barrier are recorded directly
        // onto the first UI draw's existing presenter command list (zero extra queue/fence).
        let atlas_pitch = (ATLAS_DIM as u64).next_multiple_of(u64::from(D3D12_TEXTURE_DATA_PITCH_ALIGNMENT));
        let atlas_bytes = atlas_pitch * u64::from(ATLAS_DIM);
        let sunset_off = atlas_bytes.next_multiple_of(u64::from(D3D12_TEXTURE_DATA_PLACEMENT_ALIGNMENT));
        let sunset_pitch = (256u64 * 4).next_multiple_of(u64::from(D3D12_TEXTURE_DATA_PITCH_ALIGNMENT));
        let total_staging = sunset_off + sunset_pitch;

        let (staging_buf, staging_ptr) = host
            .upload_buffer(crate::hostmem::Pool::Upload, total_staging)
            .ok_or_else(windows::core::Error::empty)?;
        let atlas = atlas_data();
        let sunset = style::build_sunset_strip_srgb();
        // SAFETY: `staging_ptr` spans `total_staging` mapped writable bytes.
        unsafe {
            for row in 0..ATLAS_DIM as usize {
                std::ptr::copy_nonoverlapping(
                    atlas.pixels.as_ptr().add(row * ATLAS_DIM as usize),
                    staging_ptr.add(row * atlas_pitch as usize),
                    ATLAS_DIM as usize,
                );
            }
            std::ptr::copy_nonoverlapping(
                sunset.as_ptr(),
                staging_ptr.add(sunset_off as usize),
                sunset.len(),
            );
        }

        let atlas_footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
            Offset: 0,
            Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                Format: DXGI_FORMAT_R8_UNORM,
                Width: ATLAS_DIM,
                Height: ATLAS_DIM,
                Depth: 1,
                RowPitch: atlas_pitch as u32,
            },
        };
        let sunset_footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
            Offset: sunset_off,
            Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                Format: DXGI_FORMAT_R8G8B8A8_UNORM_SRGB,
                Width: 256,
                Height: 1,
                Depth: 1,
                RowPitch: sunset_pitch as u32,
            },
        };

        Ok(Self {
            raster_root,
            raster_pso,
            comp_root,
            comp_psos: Mutex::new(Vec::new()),
            atlas_tex,
            sunset_tex,
            atlas_init_state: AtomicU8::new(ATLAS_INIT_PENDING),
            pending_atlas_init: Mutex::new(Some(PendingAtlasInit {
                staging_buf,
                atlas_footprint,
                sunset_footprint,
            })),
        })
    }

    fn composite_pso(&self, device: &ID3D12Device, format: DXGI_FORMAT, direct: bool) -> Option<ID3D12PipelineState> {
        let mut guard = self.comp_psos.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, _, pso)) = guard.iter().find(|(f, d, _)| *f == format.0 && *d == direct) {
            return pso.clone();
        }
        let pso = make_composite_pso(device, &self.comp_root, format, direct)
            .map_err(|e| tracing::warn!(error = %e, format = format.0, direct, "overlay: composite PSO failed"))
            .ok();
        guard.push((format.0, direct, pso.clone()));
        pso
    }

    /// Fast-path decision for `record_atlas_init_if_needed`:
    /// - `Some(true)` when already submitted, or when `hold` itself already
    ///   recorded the pending atlas upload earlier in this same command list.
    /// - `Some(false)` when quarantined or recording in an unrelated `Hold`.
    /// - `None` when `ATLAS_INIT_PENDING` (caller must record the upload).
    #[inline]
    fn atlas_init_reuse(state: u8, hold_owns_pending_init: bool) -> Option<bool> {
        match state {
            ATLAS_INIT_SUBMITTED => Some(true),
            ATLAS_INIT_RECORDING => Some(hold_owns_pending_init),
            ATLAS_INIT_QUARANTINED => Some(false),
            _ => None,
        }
    }

    /// Record the one-time atlas + sunset texture upload directly onto the first
    /// UI draw's existing graphics command list, pinning the staging buffer in
    /// `hold` through the caller's existing fence. Zero extra queues or fences.
    fn record_atlas_init_if_needed(
        self: &Arc<Self>,
        list: &ID3D12GraphicsCommandList,
        hold: &mut Hold,
    ) -> bool {
        let same_hold = hold.atlas_init_pending
            && hold.epoch.as_ref().is_some_and(|e| Arc::ptr_eq(e, self));
        if let Some(ready) = Self::atlas_init_reuse(self.atlas_init_state.load(Ordering::Acquire), same_hold) {
            return ready;
        }
        // Acquire exclusive ownership of the one-shot atlas upload via lock-free
        // CAS BEFORE touching `pending_atlas_init` so Present never blocks on a mutex.
        match self.atlas_init_state.compare_exchange(
            ATLAS_INIT_PENDING,
            ATLAS_INIT_RECORDING,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => {}
            Err(cur) => return Self::atlas_init_reuse(cur, same_hold).unwrap_or(false),
        }
        let Ok(mut guard) = self.pending_atlas_init.try_lock() else {
            self.atlas_init_state.store(ATLAS_INIT_PENDING, Ordering::Release);
            return false;
        };
        let Some(init) = guard.take() else {
            self.atlas_init_state.store(ATLAS_INIT_QUARANTINED, Ordering::Release);
            mark_renderer_failed_atomic();
            return false;
        };
        drop(guard);
        // SAFETY: `list` is an open direct graphics command list; `atlas_tex` and
        // `sunset_tex` start in `COPY_DEST`, and `init.staging_buf` stays pinned
        // in `hold` until the caller's existing graphics fence completes.
        unsafe {
            let src_a = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&init.staging_buf),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: init.atlas_footprint,
                },
            };
            let dst_a = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&self.atlas_tex),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
            };
            list.CopyTextureRegion(&dst_a, 0, 0, 0, &src_a, None);

            let src_s = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&init.staging_buf),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: init.sunset_footprint,
                },
            };
            let dst_s = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&self.sunset_tex),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
            };
            list.CopyTextureRegion(&dst_s, 0, 0, 0, &src_s, None);

            resource_barrier(
                list,
                &[
                    transition(
                        &self.atlas_tex,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                        D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
                    ),
                    transition(
                        &self.sunset_tex,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                        D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
                    ),
                ],
            );
        }
        hold.epoch = Some(Arc::clone(self));
        hold.atlas_init_staging = Some(init.staging_buf);
        hold.atlas_init_pending = true;
        true
    }

    fn confirm_atlas_init_submitted(&self) {
        let _ = self.atlas_init_state.compare_exchange(
            ATLAS_INIT_RECORDING,
            ATLAS_INIT_SUBMITTED,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }

    fn quarantine_atlas_init(&self) {
        let _ = self.atlas_init_state.compare_exchange(
            ATLAS_INIT_RECORDING,
            ATLAS_INIT_QUARANTINED,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
        mark_renderer_failed_atomic();
    }
}

// ---------------------------------------------------------------------------
// Per-owner retained surface caches & scratch (`UiOutput`)
// ---------------------------------------------------------------------------

pub(crate) struct SurfaceCache {
    pub(crate) resource: ID3D12Resource,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

// SAFETY: `ID3D12Resource` is free-threaded.
unsafe impl Send for SurfaceCache {}
unsafe impl Sync for SurfaceCache {}

pub(crate) struct ScratchTex {
    pub(crate) resource: ID3D12Resource,
    pub(crate) format: DXGI_FORMAT,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

// SAFETY: `ID3D12Resource` is free-threaded.
unsafe impl Send for ScratchTex {}
unsafe impl Sync for ScratchTex {}

/// Pre-allocated `DEFAULT` cache ceilings covering every HUD view (`1..=8`) up
/// to the maximum `200%` user scale (`user_scale_eighths = 16`), plus Boot
/// (`640x344`) and Progress (`420x64`), preventing synchronous texture or
/// descriptor-heap creation on Present.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PreparedExtents {
    pub(crate) boot: (u32, u32),
    pub(crate) hud: (u32, u32),
    pub(crate) progress: (u32, u32),
    pub(crate) scratch: (u32, u32),
}

pub(crate) fn prepared_surface_extents(back_w: u32, back_h: u32, dpi: u32, client_h: u32) -> PreparedExtents {
    let bw = back_w.max(64);
    let bh = back_h.max(64);
    let base = style::base_scale(client_h, dpi, bh.max(1080));
    let max_hud = style::hud_scale(client_h, dpi, bh.max(1080), 16);
    let boot = (
        ((640.0 * base).round() as u32).clamp(64, bw),
        ((344.0 * base).round() as u32).clamp(64, bh),
    );
    let hud = (
        ((780.0 * max_hud).round() as u32).clamp(64, bw),
        ((368.0 * max_hud).round() as u32).clamp(64, bh),
    );
    let progress = (
        ((420.0 * base).round() as u32).clamp(64, bw),
        ((64.0 * base).round() as u32).clamp(32, bh),
    );
    // Keep horizontal scratch capacity >= hud.0 + progress.0 so side-by-side
    // nonlinear composites never trigger a Present-time scratch resize.
    let scratch = (
        boot.0.max(hud.0.saturating_add(progress.0)),
        boot.1.max(hud.1).max(progress.1).min(bh),
    );
    PreparedExtents {
        boot,
        hud,
        progress,
        scratch,
    }
}

/// Pre-built per-presenter D3D12 UI state created completely off-Present on a
/// one-shot background thread (`larp-ui-prep`) and installed via lock-free poll.
struct PreparedOutput {
    device: Arc<UiDevice>,
    srv_heap: Arc<ID3D12DescriptorHeap>,
    rtv_heap: ID3D12DescriptorHeap,
    srv_inc: u32,
    rtv_inc: u32,
    caches: [Option<Arc<SurfaceCache>>; SURFACE_COUNT],
    scratch: Option<Arc<ScratchTex>>,
    upload_rings: [Option<UploadRing>; SURFACE_COUNT],
    cached_comp_pso: Option<(i32, bool, ID3D12PipelineState)>,
}

// SAFETY: Every D3D12 handle inside `PreparedOutput` is free-threaded and transferred once.
unsafe impl Send for PreparedOutput {}

impl PreparedOutput {
    /// Drop `Surface::Boot` cache and upload ring once boot has completed.
    fn release_boot(&mut self) {
        release_boot_slots(&mut self.caches, &mut self.upload_rings);
    }
}

fn release_boot_slots(
    caches: &mut [Option<Arc<SurfaceCache>>; SURFACE_COUNT],
    upload_rings: &mut [Option<UploadRing>; SURFACE_COUNT],
) {
    let idx = Surface::Boot as usize;
    caches[idx] = None;
    upload_rings[idx] = None;
}

/// Desired off-Present preparation target & minimum surface/scratch extents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PrepSpec {
    format: i32,
    back_w: u32,
    back_h: u32,
    hdr_bits: u8,
    min_surfaces: [(u32, u32); SURFACE_COUNT],
    min_scratch: (u32, u32),
}

impl PrepSpec {
    fn for_output(format: DXGI_FORMAT, back_w: u32, back_h: u32) -> Self {
        let hdr_bits = u8::from(crate::hdr::active()) | (u8::from(crate::hdr::back_is_pq()) << 1);
        Self {
            format: format.0,
            back_w,
            back_h,
            hdr_bits,
            min_surfaces: [(0, 0); SURFACE_COUNT],
            min_scratch: (0, 0),
        }
    }

    fn satisfies(&self, needed: &Self) -> bool {
        self.format == needed.format
            && self.back_w == needed.back_w
            && self.back_h == needed.back_h
            && self.hdr_bits == needed.hdr_bits
            && self.min_scratch.0 >= needed.min_scratch.0
            && self.min_scratch.1 >= needed.min_scratch.1
            && self
                .min_surfaces
                .iter()
                .zip(needed.min_surfaces.iter())
                .all(|(a, b)| a.0 >= b.0 && a.1 >= b.1)
    }

    fn merge_mins(&mut self, other: &Self) {
        self.min_scratch.0 = self.min_scratch.0.max(other.min_scratch.0);
        self.min_scratch.1 = self.min_scratch.1.max(other.min_scratch.1);
        for (dst, src) in self.min_surfaces.iter_mut().zip(other.min_surfaces.iter()) {
            dst.0 = dst.0.max(src.0);
            dst.1 = dst.1.max(src.1);
        }
    }
}

enum PrepJob {
    FallbackNotify,
    ProgressRepublish,
    Build(u64, PrepSpec),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SubmitStatus {
    /// New coalesced request published and worker notified.
    Accepted,
    /// Existing active/completed spec already satisfies the request (or shutdown/failed).
    AlreadySatisfied,
    /// Queue mutex was momentarily held; caller retains `pending_spec` for non-blocking retry.
    Contended,
}

/// High bit of `PrepCoordinator::latest_gen` atomically latched by
/// `finish_with_readiness` when a current (uncancelled) generation fails.
const FAILED_LATCH: u64 = 1u64 << 63;
const GEN_MASK: u64 = !FAILED_LATCH;

struct PrepQueue {
    /// Spec + generation currently running or queued for `latest_gen` (prevents
    /// repeated Present frames from cancelling an identical in-flight rebuild,
    /// while lock-free `latest_gen` bumps invalidate it immediately).
    active_spec: Option<(u64, PrepSpec)>,
    /// Next coalesced request waiting for the single worker thread.
    pending: Option<(u64, PrepSpec)>,
    /// Completed output matching `latest_gen`.
    completed: Option<(u64, Option<PreparedOutput>)>,
    /// Set to wake and terminate the pre-started worker cleanly.
    shutdown: bool,
}

/// Bit flag in `ui.hlsl`'s `transfer_mode` constant instructing `over_ps` to
/// blend nonlinear Boot directly over analytic `Canvas` (`#110A22`) with zero
/// `scene_scratch` copy or read (design §2.3).
const TRANSFER_KNOWN_CANVAS: u32 = 0x100;

#[inline]
fn composite_mode_word(eff_transfer: Transfer, direct: bool, known_canvas: bool) -> u32 {
    (eff_transfer as u32) | if known_canvas && !direct { TRANSFER_KNOWN_CANVAS } else { 0 }
}

/// Dedicated off-Present resource retirement worker (`larp-ui-retire`).
///
/// Decoupled from `larp-ui-prep` (D3D12 PSO/texture prep) and `host::sweep` /
/// `SL_REAP` so slow shader compilation or Present-side fence sweeps can never
/// stall or execute COM `Release` / `heaps::POOLS.lock()` on Present:
/// - **Fast path (`0..64`):** Fixed 64-slot `try_lock` ring — zero heap
///   allocations and zero blocking locks on steady-state visible UI frames.
/// - **Unbounded fallback (`overflow_head`):** Lock-free MPSC intrusive stack
///   (`AtomicPtr<RetireNode>`) drained via single-consumer `swap(null)` — zero
///   blocking locks, zero ABA hazard, mathematically impossible to overflow or
///   drop on Present under arbitrary saturation.
/// - **Dead-worker fallback:** If thread spawn fails (`running == false`),
///   releases directly so memory remains bounded.
const RETIRE_FAST_CAP: usize = 64;

/// Monotonic owner ID assigned to each `UiOutput` attached to a shared
/// `PrepCoordinator` so deferred destruction of a retired presenter can never
/// cancel or invalidate a replacement presenter's preparation.
static NEXT_OWNER_ID: AtomicU64 = AtomicU64::new(1);

struct RetireNode<T> {
    item: T,
    next: *mut RetireNode<T>,
}

struct RetireWorker<T: Send + 'static> {
    slots: [Mutex<Option<T>>; RETIRE_FAST_CAP],
    cursor: AtomicUsize,
    overflow_head: AtomicPtr<RetireNode<T>>,
    running: AtomicBool,
    #[cfg(test)]
    shutdown: AtomicBool,
    worker_thread: OnceLock<std::thread::Thread>,
    #[cfg(test)]
    join: Mutex<Option<std::thread::JoinHandle<()>>>,
}

// SAFETY: `T: Send`; `slots` synchronizes via `Mutex`; `overflow_head` transfers
// unique `Box<RetireNode<T>>` ownership atomically from producers to the sole consumer.
unsafe impl<T: Send + 'static> Sync for RetireWorker<T> {}

impl<T: Send + 'static> Drop for RetireWorker<T> {
    fn drop(&mut self) {
        self.drain_once();
    }
}

impl<T: Send + 'static> RetireWorker<T> {
    fn new_unstarted() -> Arc<Self> {
        Arc::new(Self {
            slots: std::array::from_fn(|_| Mutex::new(None)),
            cursor: AtomicUsize::new(0),
            overflow_head: AtomicPtr::new(std::ptr::null_mut()),
            running: AtomicBool::new(false),
            #[cfg(test)]
            shutdown: AtomicBool::new(false),
            worker_thread: OnceLock::new(),
            #[cfg(test)]
            join: Mutex::new(None),
        })
    }

    fn prestart() -> Arc<Self> {
        let w = Self::new_unstarted();
        let worker = Arc::clone(&w);
        let spawned = std::thread::Builder::new()
            .name("larp-ui-retire".into())
            .spawn(move || {
                let _ = worker.worker_thread.set(std::thread::current());
                loop {
                    let drained = worker.drain_once();
                    #[cfg(test)]
                    if worker.shutdown.load(Ordering::Acquire) {
                        worker.drain_once();
                        worker.running.store(false, Ordering::Release);
                        break;
                    }
                    if !drained {
                        std::thread::park();
                    }
                }
            });
        match spawned {
            Ok(handle) => {
                let _ = w.worker_thread.set(handle.thread().clone());
                #[cfg(test)]
                {
                    *w.join.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);
                }
                #[cfg(not(test))]
                let _ = handle;
                // Release-store `running` strictly AFTER `worker_thread` is set
                // so any producer seeing `running == true` can unpark immediately.
                w.running.store(true, Ordering::Release);
                w.unpark();
            }
            Err(_) => {
                w.running.store(false, Ordering::Release);
            }
        }
        w
    }

    #[cfg(test)]
    fn shutdown_and_join(&self) {
        self.shutdown.store(true, Ordering::Release);
        self.unpark();
        if let Some(h) = self.join.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = h.join();
        }
    }

    #[inline]
    fn unpark(&self) {
        if let Some(t) = self.worker_thread.get() {
            t.unpark();
        }
    }

    fn push_overflow(&self, item: T) {
        let node = Box::into_raw(Box::new(RetireNode {
            item,
            next: std::ptr::null_mut(),
        }));
        let mut head = self.overflow_head.load(Ordering::Acquire);
        loop {
            // SAFETY: `node` is uniquely owned by this thread until CAS publishes it.
            unsafe { (*node).next = head };
            match self
                .overflow_head
                .compare_exchange_weak(head, node, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => break,
                Err(actual) => head = actual,
            }
        }
    }

    /// Hand `item` to `larp-ui-retire` without blocking or dropping on Present.
    /// Uses the 64-slot zero-allocation ring first, falling back to the
    /// lock-free unbounded stack on saturation, or dropping directly only if
    /// worker startup failed (`running == false`).
    fn push(&self, item: T) {
        if !self.running.load(Ordering::Acquire) {
            drop(item);
            return;
        }
        let start = self.cursor.fetch_add(1, Ordering::Relaxed) % RETIRE_FAST_CAP;
        for offset in 0..RETIRE_FAST_CAP {
            let idx = (start + offset) % RETIRE_FAST_CAP;
            if let Ok(mut slot) = self.slots[idx].try_lock()
                && slot.is_none()
            {
                *slot = Some(item);
                drop(slot);
                self.unpark();
                return;
            }
        }
        self.push_overflow(item);
        self.unpark();
    }

    /// Sole-consumer drain (`larp-ui-retire` worker or `Drop`): pops and drops
    /// every fast-ring and overflow-stack item outside all locks.
    fn drain_once(&self) -> bool {
        let mut drained = false;
        for slot_mu in &self.slots {
            let item = slot_mu.lock().unwrap_or_else(|e| e.into_inner()).take();
            if let Some(it) = item {
                drop(it);
                drained = true;
            }
        }
        let mut cur = self.overflow_head.swap(std::ptr::null_mut(), Ordering::AcqRel);
        while !cur.is_null() {
            // SAFETY: Each node came from `Box::into_raw` in `push_overflow` and
            // is uniquely owned by this sole consumer after `swap(null)`.
            let node = unsafe { Box::from_raw(cur) };
            cur = node.next;
            drop(node.item);
            drained = true;
        }
        drained
    }

    #[cfg(test)]
    fn pending_counts(&self) -> (usize, usize) {
        let fast = self
            .slots
            .iter()
            .filter(|m| m.lock().unwrap_or_else(|e| e.into_inner()).is_some())
            .count();
        let mut overflow = 0usize;
        let mut cur = self.overflow_head.load(Ordering::Acquire);
        while !cur.is_null() {
            overflow += 1;
            // SAFETY: Single-threaded paused test inspection only.
            cur = unsafe { (*cur).next };
        }
        (fast, overflow)
    }
}

static RETIRE_WORKER: OnceLock<Arc<RetireWorker<RetiredUi>>> = OnceLock::new();

/// Pre-start the process-wide `larp-ui-retire` off-Present drop worker during
/// `Host::new` (completely off Present).
pub(crate) fn prestart_retire_worker() {
    let _ = RETIRE_WORKER.get_or_init(RetireWorker::prestart);
}

/// Retire a completed fence-backed [`Hold`] off-Present via the process-wide
/// `larp-ui-retire` worker (used by detached/deferred teardown paths such as
/// `dlssfg::reap()` so `host::sweep()` never drops UI holds on Present).
pub(crate) fn retire_hold_global(hold: Hold) {
    if hold.is_empty() {
        return;
    }
    retire_global(RetiredUi::from_hold(hold));
}

fn retire_global(item: RetiredUi) {
    if item.is_empty() {
        return;
    }
    if let Some(w) = RETIRE_WORKER.get() {
        w.push(item);
    } else {
        drop(item);
    }
}

/// Retired D3D12 UI resources transferred off-Present so COM destructors and
/// `heaps::POOLS.lock()` never execute on the presenting thread.
struct RetiredUi {
    device: Option<Arc<UiDevice>>,
    srv_heap: Option<Arc<ID3D12DescriptorHeap>>,
    rtv_heap: Option<ID3D12DescriptorHeap>,
    caches: [Option<Arc<SurfaceCache>>; SURFACE_COUNT],
    scratch: Option<Arc<ScratchTex>>,
    upload_rings: [Option<UploadRing>; SURFACE_COUNT],
    cached_comp_pso: Option<(i32, bool, ID3D12PipelineState)>,
    legacy_boot: Option<ID3D12Resource>,
    legacy_progress: Option<ID3D12Resource>,
    hold: Option<Hold>,
    #[cfg(test)]
    test_drop_tx: Option<std::sync::mpsc::Sender<std::thread::ThreadId>>,
}

#[cfg(test)]
impl Drop for RetiredUi {
    fn drop(&mut self) {
        if let Some(tx) = self.test_drop_tx.take() {
            let _ = tx.send(std::thread::current().id());
        }
    }
}

// SAFETY: Every D3D12 handle inside `RetiredUi` is free-threaded.
unsafe impl Send for RetiredUi {}

impl RetiredUi {
    fn empty() -> Self {
        Self {
            device: None,
            srv_heap: None,
            rtv_heap: None,
            caches: [const { None }; SURFACE_COUNT],
            scratch: None,
            upload_rings: [const { None }; SURFACE_COUNT],
            cached_comp_pso: None,
            legacy_boot: None,
            legacy_progress: None,
            hold: None,
            #[cfg(test)]
            test_drop_tx: None,
        }
    }

    fn from_hold(hold: Hold) -> Self {
        let mut r = Self::empty();
        if !hold.is_empty() {
            r.hold = Some(hold);
        }
        r
    }

    fn is_empty(&self) -> bool {
        let base = self.device.is_none()
            && self.srv_heap.is_none()
            && self.rtv_heap.is_none()
            && self.scratch.is_none()
            && self.cached_comp_pso.is_none()
            && self.legacy_boot.is_none()
            && self.legacy_progress.is_none()
            && self.hold.is_none()
            && self.caches.iter().all(Option::is_none)
            && self.upload_rings.iter().all(Option::is_none);
        #[cfg(test)]
        {
            base && self.test_drop_tx.is_none()
        }
        #[cfg(not(test))]
        {
            base
        }
    }
}

/// Bounded single-worker coalescing coordinator pre-started at `Host::new`
/// (completely off Present). Accepts non-blocking owner-scoped requests and
/// lock-free owner-scoped invalidations (zero blocking locks, zero allocations,
/// zero thread spawns, zero COM drops on Present), handles off-Present fallback
/// notifications via sticky `Thread::unpark` permits, and discards obsolete
/// results before touching `RENDERER_READY`.
pub(crate) struct PrepCoordinator {
    latest_gen: AtomicU64,
    active_owner: AtomicU64,
    ready: AtomicBool,
    running: AtomicBool,
    fallback_pending: AtomicBool,
    is_fallback_coord: bool,
    queue: Mutex<PrepQueue>,
    worker_thread: OnceLock<std::thread::Thread>,
}

impl PrepCoordinator {
    fn new(is_fallback_coord: bool) -> Arc<Self> {
        Arc::new(Self {
            latest_gen: AtomicU64::new(0),
            active_owner: AtomicU64::new(0),
            ready: AtomicBool::new(false),
            running: AtomicBool::new(false),
            fallback_pending: AtomicBool::new(false),
            is_fallback_coord,
            queue: Mutex::new(PrepQueue {
                active_spec: None,
                pending: None,
                completed: None,
                shutdown: false,
            }),
            worker_thread: OnceLock::new(),
        })
    }

    /// Claim active ownership for a new `UiOutput` presenter instance, atomically
    /// superseding any previous owner so its delayed destruction cannot cancel
    /// this owner's pending or completed preparation.
    fn claim_owner(&self, owner_id: u64) {
        self.active_owner.store(owner_id, Ordering::Release);
        let _ = self.advance_gen_if_unlatched();
        self.ready.store(false, Ordering::Release);
        self.unpark_worker();
    }

    #[inline]
    fn unpark_worker(&self) {
        if let Some(t) = self.worker_thread.get() {
            t.unpark();
        }
    }

    /// Lock-free, lost-wakeup-free fallback wake: sets a sticky atomic flag and
    /// issues `Thread::unpark()`, whose permit survives even if the worker has
    /// not yet entered `std::thread::park()`.
    #[inline]
    fn notify_fallback_nonblocking(&self) {
        self.fallback_pending.store(true, Ordering::Release);
        self.unpark_worker();
    }

    /// Pre-start a persistent off-Present `larp-ui-prep` coordinator during
    /// `Host::new` (before any Present ever runs). Always starts the idle worker
    /// even when shaders are absent or failed so off-Present `Hold` retirement
    /// (`legacy_boot` / `legacy_panels`) remains active in legacy fallback mode.
    pub(crate) fn prestart(register_fallback_waker: bool) -> Arc<Self> {
        let coord = Self::new(register_fallback_waker);
        PREP_COORDS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(Arc::downgrade(&coord));
        coord.running.store(true, Ordering::Release);
        let worker_coord = Arc::clone(&coord);
        let spawned = std::thread::Builder::new()
            .name("larp-ui-prep".into())
            .spawn(move || {
                let _ = worker_coord.worker_thread.set(std::thread::current());
                while let Some(job) = worker_coord.wait_next() {
                    match job {
                        PrepJob::FallbackNotify => notify_renderer_failed_off_present(),
                        PrepJob::ProgressRepublish => super::republish_progress_off_present(),
                        PrepJob::Build(epoch, req) => {
                            if !shaders_available()
                                || worker_coord.latest_gen.load(Ordering::Acquire) != epoch
                            {
                                continue;
                            }
                            let prepared = build_prepared_output(req);
                            if let Some(ok) =
                                worker_coord.finish_with_readiness(epoch, prepared, &RENDERER_READY)
                            {
                                if ok {
                                    super::boot::ensure_worker();
                                    super::republish_progress_on_retained_ready();
                                    super::perf::wake_on_fallback();
                                } else {
                                    notify_renderer_failed_off_present();
                                }
                            }
                        }
                    }
                }
            });
        match spawned {
            Ok(handle) => {
                let _ = coord.worker_thread.set(handle.thread().clone());
                if register_fallback_waker {
                    let _ = FALLBACK_COORD.set(Arc::clone(&coord));
                }
                // Issue one initial unpark so any pre-registration notification
                // (`FALLBACK_NOTIFY_PENDING`) is observed immediately.
                coord.unpark_worker();
            }
            Err(_) => {
                if register_fallback_waker {
                    let _ = FALLBACK_COORD.set(Arc::clone(&coord));
                }
                coord.running.store(false, Ordering::Release);
                coord.shutdown();
                RENDERER_READY.store(RENDERER_FAILED, Ordering::Release);
                notify_renderer_failed_off_present();
            }
        }
        coord
    }

    fn advance_gen_if_unlatched(&self) -> Option<u64> {
        let mut cur = self.latest_gen.load(Ordering::Acquire);
        loop {
            if (cur & FAILED_LATCH) != 0 {
                return None;
            }
            let next = (cur + 1) & GEN_MASK;
            match self
                .latest_gen
                .compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return Some(next),
                Err(actual) => cur = actual,
            }
        }
    }

    fn enqueue_locked(&self, q: &mut PrepQueue, mut spec: PrepSpec) -> bool {
        if q.shutdown {
            return false;
        }
        let cur_gen = self.latest_gen.load(Ordering::Acquire);
        if (cur_gen & FAILED_LATCH) != 0 {
            return false;
        }
        if let Some((active_gen, active)) = q.active_spec
            && active_gen == cur_gen
        {
            if active.satisfies(&spec) {
                return false;
            }
            if active.format == spec.format
                && active.back_w == spec.back_w
                && active.back_h == spec.back_h
                && active.hdr_bits == spec.hdr_bits
            {
                spec.merge_mins(&active);
            }
        }
        let Some(epoch) = self.advance_gen_if_unlatched() else {
            return false;
        };
        self.ready.store(false, Ordering::Release);
        q.active_spec = Some((epoch, spec));
        q.pending = Some((epoch, spec));
        // Leave any previous-generation `q.completed` untouched here so Present
        // never drops a `PreparedOutput` (COM Release / POOLS.lock); the worker
        // reclaims obsolete `q.completed` off-Present in `wait_next()`.
        true
    }

    /// Non-blocking owner-scoped Present-thread submit: never blocks on the
    /// queue mutex, never allocates, and never spawns a thread. Ignores requests
    /// from superseded presenter owners. Returns `SubmitStatus::Contended` if
    /// the queue lock was busy so `UiOutput` retains the request for retry.
    fn try_submit_nonblocking(&self, owner_id: u64, spec: PrepSpec) -> SubmitStatus {
        if owner_id != 0 && self.active_owner.load(Ordering::Acquire) != owner_id {
            return SubmitStatus::AlreadySatisfied;
        }
        let Ok(mut q) = self.queue.try_lock() else {
            return SubmitStatus::Contended;
        };
        if owner_id != 0 && self.active_owner.load(Ordering::Acquire) != owner_id {
            return SubmitStatus::AlreadySatisfied;
        }
        let enqueued = self.enqueue_locked(&mut q, spec);
        drop(q);
        if enqueued {
            self.unpark_worker();
            SubmitStatus::Accepted
        } else {
            SubmitStatus::AlreadySatisfied
        }
    }

    /// Persistent worker wait loop: reclaims obsolete completed outputs, then
    /// parks via `std::thread::park()` until a pending request, sticky fallback
    /// notification, or `shutdown` arrives. Sticky `Thread::unpark()` permits
    /// make lock-free wakes race-free.
    fn wait_next(&self) -> Option<PrepJob> {
        loop {
            let fallback = self.fallback_pending.swap(false, Ordering::AcqRel)
                || (self.is_fallback_coord && FALLBACK_NOTIFY_PENDING.swap(false, Ordering::AcqRel));
            if fallback {
                return Some(PrepJob::FallbackNotify);
            }
            if self.is_fallback_coord && PROGRESS_REPUBLISH_PENDING.swap(false, Ordering::AcqRel) {
                return Some(PrepJob::ProgressRepublish);
            }
            let mut obsolete_completed = None;
            {
                let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
                let cur_gen = self.latest_gen.load(Ordering::Acquire);
                if q.completed.as_ref().is_some_and(|(ep, _)| *ep != cur_gen) {
                    obsolete_completed = q.completed.take();
                }
                if let Some((epoch, req)) = q.pending.take() {
                    if epoch == cur_gen {
                        drop(q);
                        drop(obsolete_completed);
                        return Some(PrepJob::Build(epoch, req));
                    }
                }
                if q.shutdown {
                    obsolete_completed = obsolete_completed.or_else(|| q.completed.take());
                    self.running.store(false, Ordering::Release);
                    drop(q);
                    drop(obsolete_completed);
                    return None;
                }
            }
            drop(obsolete_completed);
            std::thread::park();
        }
    }

    /// Non-blocking single-step job poll used by unit tests (never parks).
    #[cfg(test)]
    fn poll_next_nonblocking(&self) -> Option<PrepJob> {
        let fallback = self.fallback_pending.swap(false, Ordering::AcqRel)
            || (self.is_fallback_coord && FALLBACK_NOTIFY_PENDING.swap(false, Ordering::AcqRel));
        if fallback {
            return Some(PrepJob::FallbackNotify);
        }
        if self.is_fallback_coord && PROGRESS_REPUBLISH_PENDING.swap(false, Ordering::AcqRel) {
            return Some(PrepJob::ProgressRepublish);
        }
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        let cur_gen = self.latest_gen.load(Ordering::Acquire);
        q.pending
            .take()
            .filter(|(ep, _)| *ep == cur_gen)
            .map(|(epoch, req)| PrepJob::Build(epoch, req))
    }

    /// Non-blocking pop helper used by deterministic unit tests.
    #[cfg(test)]
    fn try_take_next(&self) -> Option<(u64, PrepSpec)> {
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        let cur_gen = self.latest_gen.load(Ordering::Acquire);
        q.pending.take().filter(|(ep, _)| *ep == cur_gen)
    }

    /// Publish finished build AND commit `readiness` with a single atomic
    /// linearization point against lock-free `cancel_nonblocking()`. On failure,
    /// `compare_exchange(epoch, epoch | FAILED_LATCH)` guarantees that a
    /// concurrent cancellation either wins before this CAS (discarding the
    /// obsolete failure cleanly with `readiness` untouched) or loses after it.
    fn finish_with_readiness(
        &self,
        epoch: u64,
        mut out: Option<PreparedOutput>,
        readiness: &AtomicU8,
    ) -> Option<bool> {
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        if q.shutdown {
            return None;
        }
        if let Some(ref mut prepared) = out {
            if self.latest_gen.load(Ordering::Acquire) != epoch {
                return None;
            }
            // If boot dismissed while `build_prepared_output` was in flight,
            // strip Boot cache + upload ring before queuing `completed` so
            // hidden or inactive presenters never retain post-boot memory.
            if super::boot::is_done() {
                prepared.release_boot();
            }
            q.completed = Some((epoch, out));
            self.ready.store(true, Ordering::Release);
            let _ = readiness.compare_exchange(
                RENDERER_UNKNOWN,
                RENDERER_READY_OK,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
            Some(true)
        } else {
            // Atomic validation + terminal failure latch in one instruction.
            if self
                .latest_gen
                .compare_exchange(epoch, epoch | FAILED_LATCH, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                return None;
            }
            q.completed = Some((epoch, None));
            self.ready.store(true, Ordering::Release);
            readiness.store(RENDERER_FAILED, Ordering::Release);
            Some(false)
        }
    }

    /// Off-Present reclamation of `Surface::Boot` resources from any unpolled
    /// `PreparedOutput` sitting inside `q.completed`.
    fn release_queued_boot(&self) {
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, Some(ref mut prepared))) = q.completed {
            prepared.release_boot();
        }
    }

    /// Lock-free owner-scoped invalidation safe on Present (e.g., swapchain
    /// resize): only invalidates when `owner_id` still owns this coordinator so
    /// delayed destruction of a retired presenter (e.g., `SL_REAP`) can never
    /// cancel a replacement presenter's preparation. Never drops `PreparedOutput`
    /// on Present.
    fn cancel_nonblocking(&self, owner_id: u64) {
        if owner_id != 0 && self.active_owner.load(Ordering::Acquire) != owner_id {
            return;
        }
        let _ = self.advance_gen_if_unlatched();
        self.ready.store(false, Ordering::Release);
        self.unpark_worker();
    }

    /// Permanently stop the persistent worker on explicit coordinator shutdown.
    fn shutdown(&self) {
        let obsolete = {
            let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            let _ = self.advance_gen_if_unlatched();
            self.ready.store(false, Ordering::Release);
            q.active_spec = None;
            q.pending = None;
            q.shutdown = true;
            q.completed.take()
        };
        drop(obsolete);
        self.unpark_worker();
    }

    /// Non-blocking owner-scoped take of a finished `PreparedOutput` matching
    /// `latest_gen`. Leaves obsolete generations in `q.completed` (never dropping
    /// them on Present) and wakes the worker to reclaim them off-Present.
    fn try_take_ready(&self, owner_id: u64) -> Option<Option<PreparedOutput>> {
        if owner_id != 0 && self.active_owner.load(Ordering::Acquire) != owner_id {
            return None;
        }
        if !self.ready.load(Ordering::Acquire) {
            return None;
        }
        let Ok(mut q) = self.queue.try_lock() else {
            return None;
        };
        if owner_id != 0 && self.active_owner.load(Ordering::Acquire) != owner_id {
            return None;
        }
        let cur_gen = self.latest_gen.load(Ordering::Acquire);
        let matches = q.completed.as_ref().is_some_and(|(ep, _)| *ep == cur_gen);
        if !matches {
            self.ready.store(false, Ordering::Release);
            drop(q);
            self.unpark_worker();
            return None;
        }
        let (_, out) = q.completed.take()?;
        self.ready.store(false, Ordering::Release);
        Some(out)
    }
}

fn build_prepared_output(spec: PrepSpec) -> Option<PreparedOutput> {
    let host = crate::host::host_if_initialized()?;
    let format = DXGI_FORMAT(spec.format);
    let mut tmp = UiOutput::new();
    let dev = tmp.prepare(host)?;
    let need_boot = !super::boot::is_done();
    if need_boot {
        tmp.upload_rings[Surface::Boot as usize] = Some(UploadRing::new_gpu(host)?);
    }
    for surf in [Surface::Hud, Surface::Progress] {
        tmp.upload_rings[surf as usize] = Some(UploadRing::new_gpu(host)?);
    }
    let (dpi, client_h) = crate::host::shown_dpi().unwrap_or((96, spec.back_h.max(1080)));
    let ext = prepared_surface_extents(spec.back_w, spec.back_h, dpi, client_h);
    if need_boot {
        let boot_w = ext.boot.0.max(spec.min_surfaces[Surface::Boot as usize].0);
        let boot_h = ext.boot.1.max(spec.min_surfaces[Surface::Boot as usize].1);
        let _ = tmp.ensure_surface_cache(host, &dev, Surface::Boot, boot_w, boot_h)?;
    }
    let hud_w = ext.hud.0.max(spec.min_surfaces[Surface::Hud as usize].0);
    let hud_h = ext.hud.1.max(spec.min_surfaces[Surface::Hud as usize].1);
    let prog_w = ext.progress.0.max(spec.min_surfaces[Surface::Progress as usize].0);
    let prog_h = ext.progress.1.max(spec.min_surfaces[Surface::Progress as usize].1);
    let _ = tmp.ensure_surface_cache(host, &dev, Surface::Hud, hud_w, hud_h)?;
    let _ = tmp.ensure_surface_cache(host, &dev, Surface::Progress, prog_w, prog_h)?;
    for surf in [Surface::Menu, Surface::Notice] {
        let (mw, mh) = spec.min_surfaces[surf as usize];
        if mw > 0 && mh > 0 {
            let _ = tmp.ensure_surface_cache(host, &dev, surf, mw, mh)?;
        }
    }

    let hdr_active = (spec.hdr_bits & 1) != 0;
    let back_is_pq = (spec.hdr_bits & 2) != 0;
    let transfer = Transfer::resolve(format, back_is_pq, hdr_active);
    let (rtv_format, eff_transfer) = match (format, transfer) {
        (DXGI_FORMAT_R8G8B8A8_UNORM, Transfer::LinearSdr) => (DXGI_FORMAT_R8G8B8A8_UNORM_SRGB, Transfer::LinearSdr),
        (DXGI_FORMAT_B8G8R8A8_UNORM, Transfer::LinearSdr) => (DXGI_FORMAT_B8G8R8A8_UNORM_SRGB, Transfer::LinearSdr),
        (DXGI_FORMAT_R16G16B16A16_FLOAT, t @ (Transfer::LinearSdr | Transfer::ScRgb)) => (format, t),
        (_, t) => (format, t),
    };
    let direct = eff_transfer.is_direct();
    if !direct {
        let sc_w = ext.scratch.0.max(spec.min_scratch.0);
        let sc_h = ext.scratch.1.max(spec.min_scratch.1);
        let _ = tmp.ensure_scratch(host, &dev, format, sc_w, sc_h)?;
    }
    let _ = tmp.composite_pso_cached(&dev, &host.device, rtv_format, direct)?;
    Some(PreparedOutput {
        device: dev,
        srv_heap: tmp.srv_heap.take()?,
        rtv_heap: tmp.rtv_heap.take()?,
        srv_inc: tmp.srv_inc,
        rtv_inc: tmp.rtv_inc,
        caches: std::mem::replace(&mut tmp.caches, [const { None }; SURFACE_COUNT]),
        scratch: tmp.scratch.take(),
        upload_rings: std::mem::replace(&mut tmp.upload_rings, [const { None }; SURFACE_COUNT]),
        cached_comp_pso: tmp.cached_comp_pso.take(),
    })
}

/// Exclusively owned by either `Host`'s `Presenter` or `dlssfg::Presenting`.
/// Zero shared locks and zero D3D12 resource/PSO/heap allocation during Present.
pub(crate) struct UiOutput {
    device: Option<Arc<UiDevice>>,
    /// Immutable-while-in-flight shader-visible SRV heap (`Arc` pinned in `Hold`):
    /// `[0]=atlas, [1]=sunset_lut, [2 + i*2]=cache_i, [2 + i*2 + 1]=scratch`.
    /// Recreated only off-Present by `larp-ui-prep` so shader-visible descriptors
    /// are never mutated while read by the GPU and never allocated on Present.
    srv_heap: Option<Arc<ID3D12DescriptorHeap>>,
    rtv_heap: Option<ID3D12DescriptorHeap>,
    srv_inc: u32,
    rtv_inc: u32,
    caches: [Option<Arc<SurfaceCache>>; SURFACE_COUNT],
    scratch: Option<Arc<ScratchTex>>,
    /// Owner-local 4-slot upload rings pre-allocated off-Present on `larp-ui-prep`.
    upload_rings: [Option<UploadRing>; SURFACE_COUNT],
    /// Last *submitted* packet version per surface (`0` = never drawn or invalidated).
    drawn_ver: [u64; SURFACE_COUNT],
    /// Last *submitted* chrome/numeric version per surface so 20 Hz chart-only
    /// ticks rasterize only the chart clip rect when chrome is already current.
    drawn_chrome_ver: [u64; SURFACE_COUNT],
    /// Cached placement metadata `(width, height, placement, inset_px)` for each
    /// surface's current `DEFAULT` cache so clean frames composite with zero locks.
    drawn_meta: [Option<(u32, u32, super::after_sunset::Placement, u32)>; SURFACE_COUNT],
    /// Pending rasterization metadata staged during command-list recording and
    /// committed only after GPU submission succeeds (`commit_submitted`), or
    /// invalidated cleanly on recording/submission failure (`rollback_unsubmitted`).
    staged_ver: [Option<(u64, u64, (u32, u32, super::after_sunset::Placement, u32))>; SURFACE_COUNT],
    /// Owner-local cached composite PSO `(format, direct, pso)` so steady-state
    /// composite recording takes zero mutex locks.
    cached_comp_pso: Option<(i32, bool, ID3D12PipelineState)>,
    /// Last output target requested for background preparation.
    target_output: Option<(DXGI_FORMAT, u32, u32)>,
    /// Coalesced preparation request retained whenever `try_submit_nonblocking`
    /// encounters momentary lock contention, retried non-blockingly on subsequent
    /// Present frames until accepted or superseded (never silently dropped).
    pending_spec: Option<PrepSpec>,
    /// Last validated legacy fallback boot snapshot cached per presenter so
    /// momentary `LEGACY_READY.try_lock()` contention never flashes black.
    legacy_boot_cache: Option<super::boot::LegacyBootCopy>,
    /// Last validated legacy fallback progress snapshot cached per presenter so
    /// momentary `LEGACY_PROGRESS_READY.try_lock()` contention never flashes.
    legacy_progress_cache: Option<super::LegacyProgressCopy>,
    /// Unique owner token matching `PrepCoordinator::active_owner` (`0` = detached).
    owner_id: u64,
    /// Bounded single-worker coalescing coordinator (max 1 thread per presenter).
    prep: Option<Arc<PrepCoordinator>>,
    /// Dedicated off-Present drop worker (`larp-ui-retire`; defaults to the
    /// process-wide worker pre-started in `Host::new`, injectable in unit tests).
    retire: Option<Arc<RetireWorker<RetiredUi>>>,
}

// SAFETY: Exclusively owned by one presenter thread; D3D12 heaps/resources are free-threaded.
unsafe impl Send for UiOutput {}

impl Drop for UiOutput {
    fn drop(&mut self) {
        self.detach_from_coordinator();
    }
}

impl UiOutput {
    pub(crate) const fn new() -> Self {
        Self {
            device: None,
            srv_heap: None,
            rtv_heap: None,
            srv_inc: 0,
            rtv_inc: 0,
            caches: [const { None }; SURFACE_COUNT],
            scratch: None,
            upload_rings: [const { None }; SURFACE_COUNT],
            drawn_ver: [0; SURFACE_COUNT],
            drawn_chrome_ver: [0; SURFACE_COUNT],
            drawn_meta: [const { None }; SURFACE_COUNT],
            staged_ver: [const { None }; SURFACE_COUNT],
            cached_comp_pso: None,
            target_output: None,
            pending_spec: None,
            legacy_boot_cache: None,
            legacy_progress_cache: None,
            owner_id: 0,
            prep: None,
            retire: None,
        }
    }

    /// Attach a `PrepCoordinator` pre-started in `Host::new` (zero allocation,
    /// zero thread spawn, zero blocking lock during presenter creation) and claim
    /// a fresh monotonic `owner_id` superseding any prior retired owner.
    pub(crate) fn with_coordinator(prep: Arc<PrepCoordinator>) -> Self {
        Self::with_coordinator_and_retire(prep, RETIRE_WORKER.get().cloned())
    }

    fn with_coordinator_and_retire(
        prep: Arc<PrepCoordinator>,
        retire: Option<Arc<RetireWorker<RetiredUi>>>,
    ) -> Self {
        let owner_id = NEXT_OWNER_ID.fetch_add(1, Ordering::Relaxed);
        prep.claim_owner(owner_id);
        let mut out = Self::new();
        out.owner_id = owner_id;
        out.prep = Some(prep);
        out.retire = retire;
        out
    }

    fn retire_ui(&self, item: RetiredUi) {
        if item.is_empty() {
            return;
        }
        if let Some(w) = &self.retire {
            w.push(item);
        } else {
            retire_global(item);
        }
    }

    /// Detach a retiring presenter from its shared coordinator (e.g., before
    /// deferring into `SL_REAP` or on `Drop`): transfers all installed UI
    /// resources to `larp-ui-retire` off-Present (never blocks, never overflows,
    /// never drops on Present) and cancels ONLY if this owner is still active.
    pub(crate) fn detach_from_coordinator(&mut self) {
        let owner_id = self.owner_id;
        self.owner_id = 0;
        let retired = self.take_all_resources();
        self.retire_ui(retired);
        if let Some(prep) = self.prep.take()
            && owner_id != 0
        {
            prep.cancel_nonblocking(owner_id);
        }
    }

    /// Non-blocking Present-thread preparation request: never blocks on a mutex,
    /// never allocates, and never spawns a thread. If the queue lock is momentarily
    /// contended, retains `pending_spec` (merging minimum extents) and retries
    /// non-blockingly on subsequent frames until accepted or superseded.
    fn request_prep_spec_nonblocking(&mut self, mut spec: PrepSpec) {
        if !shaders_available() || RENDERER_READY.load(Ordering::Acquire) == RENDERER_FAILED {
            self.pending_spec = None;
            return;
        }
        self.target_output = Some((DXGI_FORMAT(spec.format), spec.back_w, spec.back_h));
        if let Some(prev) = self.pending_spec
            && prev.format == spec.format
            && prev.back_w == spec.back_w
            && prev.back_h == spec.back_h
            && prev.hdr_bits == spec.hdr_bits
        {
            spec.merge_mins(&prev);
        }
        if let Some(coord) = &self.prep {
            match coord.try_submit_nonblocking(self.owner_id, spec) {
                SubmitStatus::Accepted | SubmitStatus::AlreadySatisfied => self.pending_spec = None,
                SubmitStatus::Contended => self.pending_spec = Some(spec),
            }
        }
    }

    /// Retry any previously contended preparation request non-blockingly BEFORE
    /// checking `retained_ready()`, guaranteeing initial preparation can never stall.
    fn flush_pending_prep(&mut self) {
        if let Some(spec) = self.pending_spec {
            self.request_prep_spec_nonblocking(spec);
        }
    }

    /// Non-blocking request to prepare or rebuild off-Present D3D12 UI state
    /// for `(format, back_w, back_h)` on the pre-started `larp-ui-prep` worker.
    pub(crate) fn spawn_prepare(&mut self, format: DXGI_FORMAT, back_w: u32, back_h: u32) {
        self.request_prep_spec_nonblocking(PrepSpec::for_output(format, back_w, back_h));
    }

    fn request_grow_surface(&mut self, surface: Surface, need_w: u32, need_h: u32) {
        let Some((format, back_w, back_h)) = self.target_output else {
            return;
        };
        let mut spec = PrepSpec::for_output(format, back_w, back_h);
        spec.min_surfaces[surface as usize] = (need_w, need_h);
        self.request_prep_spec_nonblocking(spec);
    }

    fn take_all_resources(&mut self) -> RetiredUi {
        RetiredUi {
            device: self.device.take(),
            srv_heap: self.srv_heap.take(),
            rtv_heap: self.rtv_heap.take(),
            caches: std::mem::replace(&mut self.caches, [const { None }; SURFACE_COUNT]),
            scratch: self.scratch.take(),
            upload_rings: std::mem::replace(&mut self.upload_rings, [const { None }; SURFACE_COUNT]),
            cached_comp_pso: self.cached_comp_pso.take(),
            legacy_boot: self.legacy_boot_cache.take().map(super::boot::LegacyBootCopy::into_resource),
            legacy_progress: self
                .legacy_progress_cache
                .take()
                .map(super::LegacyProgressCopy::into_resource),
            hold: None,
            #[cfg(test)]
            test_drop_tx: None,
        }
    }

    /// Retire a completed fence-backed [`Hold`] off-Present via `larp-ui-retire`.
    /// Skips empty holds immediately; never blocks, never overflows, and never
    /// drops GPU resources on Present while `larp-ui-retire` is running.
    pub(crate) fn retire_hold(&self, hold: Hold) {
        if hold.is_empty() {
            return;
        }
        self.retire_ui(RetiredUi::from_hold(hold));
    }

    /// Resolve a validated legacy fallback boot copy for `(format, width, height)`
    /// while preserving the presenter's last matching snapshot across momentary
    /// `LEGACY_READY.try_lock()` contention (eliminates 1-frame black flashes)
    /// and retiring replaced/cleared snapshots off-Present.
    pub(crate) fn resolve_legacy_boot(
        &mut self,
        format: DXGI_FORMAT,
        width: u32,
        height: u32,
        vis: super::Visible,
    ) -> Option<super::boot::LegacyBootCopy> {
        let hdr_bits = crate::hdr::panel_look();
        match super::boot::peek_legacy_ready(format, width, height, vis) {
            super::boot::LegacyPeek::Ready(fresh) => {
                if let Some(old) = self.legacy_boot_cache.replace(fresh.clone()) {
                    let mut r = RetiredUi::empty();
                    r.legacy_boot = Some(old.into_resource());
                    self.retire_ui(r);
                }
                Some(fresh)
            }
            super::boot::LegacyPeek::Contended => self
                .legacy_boot_cache
                .as_ref()
                .filter(|c| c.matches(format, width, height, hdr_bits))
                .cloned(),
            super::boot::LegacyPeek::Unavailable => {
                if let Some(old) = self.legacy_boot_cache.take() {
                    let mut r = RetiredUi::empty();
                    r.legacy_boot = Some(old.into_resource());
                    self.retire_ui(r);
                }
                None
            }
        }
    }

    /// True when the presenter's cached legacy progress snapshot already matches
    /// the latest published version and current output key (skip lock, skip
    /// cache replacement, and skip retirement on steady-state frames).
    #[inline]
    fn legacy_progress_cache_current(cached_ver: u64, cur_ver: u64, cached_matches: bool) -> bool {
        cur_ver != 0 && cached_ver == cur_ver && cached_matches
    }

    /// Resolve a validated legacy fallback progress snapshot for
    /// `(format, width, height)`. Reuses the presenter's cached snapshot with
    /// zero lock, zero replacement, and zero retirement on steady-state frames,
    /// preserves the cached snapshot across momentary contention, and retires
    /// replaced/cleared snapshots off-Present via `larp-ui-retire`.
    pub(crate) fn resolve_legacy_progress(
        &mut self,
        format: DXGI_FORMAT,
        width: u32,
        height: u32,
    ) -> Option<super::LegacyProgressCopy> {
        let hdr_bits = crate::hdr::panel_look();
        let cur_ver = super::legacy_progress_version();
        if let Some(cached) = self.legacy_progress_cache.as_ref()
            && Self::legacy_progress_cache_current(
                cached.version(),
                cur_ver,
                cached.matches(format, width, height, hdr_bits),
            )
        {
            super::note_progress_present_output(format, width, height);
            return Some(cached.clone());
        }
        match super::peek_legacy_progress(format, width, height, hdr_bits) {
            super::LegacyProgressPeek::Ready(fresh) => {
                if self
                    .legacy_progress_cache
                    .as_ref()
                    .is_some_and(|c| c.version() == fresh.version())
                {
                    return Some(fresh);
                }
                if let Some(old) = self.legacy_progress_cache.replace(fresh.clone()) {
                    let mut r = RetiredUi::empty();
                    r.legacy_progress = Some(old.into_resource());
                    self.retire_ui(r);
                }
                Some(fresh)
            }
            super::LegacyProgressPeek::Contended => self
                .legacy_progress_cache
                .as_ref()
                .filter(|c| c.matches(format, width, height, hdr_bits))
                .cloned(),
            super::LegacyProgressPeek::Unavailable => {
                self.release_legacy_progress_cache();
                None
            }
        }
    }

    /// Fast local-field check (zero atomics) for whether a cached legacy
    /// progress upload buffer is still resident on this presenter.
    #[inline]
    pub(crate) fn has_legacy_progress_cache(&self) -> bool {
        self.legacy_progress_cache.is_some()
    }

    /// Release any cached legacy progress snapshot off-Present via `larp-ui-retire`.
    pub(crate) fn release_legacy_progress_cache(&mut self) {
        if let Some(old) = self.legacy_progress_cache.take() {
            let mut r = RetiredUi::empty();
            r.legacy_progress = Some(old.into_resource());
            self.retire_ui(r);
        }
    }

    /// Fast local-field check (zero atomics) for whether post-boot retained or
    /// cached legacy boot resources are still resident.
    #[inline]
    pub(crate) fn has_boot_resources(&self) -> bool {
        let idx = Surface::Boot as usize;
        self.caches[idx].is_some() || self.upload_rings[idx].is_some() || self.legacy_boot_cache.is_some()
    }

    /// Reclaim `Surface::Boot` GPU cache, 4-slot upload ring, and cached legacy
    /// boot snapshot once boot has finished (`boot::is_done()`), handing them to
    /// `larp-ui-retire` so COM `Release` / `heaps::POOLS.lock()` never run on Present.
    pub(crate) fn release_boot_if_done(&mut self) {
        self.release_boot_if_done_when(super::boot::is_done());
    }

    fn release_boot_if_done_when(&mut self, done: bool) {
        if !done {
            return;
        }
        let idx = Surface::Boot as usize;
        if self.caches[idx].is_none() && self.upload_rings[idx].is_none() && self.legacy_boot_cache.is_none() {
            return;
        }
        let mut retired = RetiredUi::empty();
        retired.caches[idx] = self.caches[idx].take();
        retired.upload_rings[idx] = self.upload_rings[idx].take();
        retired.legacy_boot = self
            .legacy_boot_cache
            .take()
            .map(super::boot::LegacyBootCopy::into_resource);
        self.retire_ui(retired);
        self.drawn_ver[idx] = 0;
        self.drawn_chrome_ver[idx] = 0;
        self.drawn_meta[idx] = None;
        self.staged_ver[idx] = None;
    }

    /// Non-blocking install of finished off-Present preparation (zero D3D12
    /// allocations and zero COM destructors on Present). When `keep_boot` is
    /// true (active `draw_boot` frame), preserves installed Boot resources for
    /// this frame so a concurrent `dismiss()` never strips them mid-draw.
    fn poll_prepared_inner(&mut self, keep_boot: bool) -> bool {
        self.flush_pending_prep();
        if let Some(coord) = &self.prep
            && let Some(result) = coord.try_take_ready(self.owner_id)
        {
            if let Some(p) = result {
                let old = RetiredUi {
                    device: self.device.take(),
                    srv_heap: self.srv_heap.take(),
                    rtv_heap: self.rtv_heap.take(),
                    caches: std::mem::replace(&mut self.caches, [const { None }; SURFACE_COUNT]),
                    scratch: self.scratch.take(),
                    upload_rings: std::mem::replace(&mut self.upload_rings, [const { None }; SURFACE_COUNT]),
                    cached_comp_pso: self.cached_comp_pso.take(),
                    legacy_boot: None,
                    legacy_progress: self
                        .legacy_progress_cache
                        .take()
                        .map(super::LegacyProgressCopy::into_resource),
                    hold: None,
                    #[cfg(test)]
                    test_drop_tx: None,
                };
                self.retire_ui(old);
                self.device = Some(p.device);
                self.srv_heap = Some(p.srv_heap);
                self.rtv_heap = Some(p.rtv_heap);
                self.srv_inc = p.srv_inc;
                self.rtv_inc = p.rtv_inc;
                self.caches = p.caches;
                self.scratch = p.scratch;
                self.upload_rings = p.upload_rings;
                self.cached_comp_pso = p.cached_comp_pso;
                self.drawn_ver = [0; SURFACE_COUNT];
                self.drawn_chrome_ver = [0; SURFACE_COUNT];
                self.drawn_meta = [const { None }; SURFACE_COUNT];
                self.staged_ver = [const { None }; SURFACE_COUNT];
            } else {
                return false;
            }
        }
        if !keep_boot {
            self.release_boot_if_done();
        }
        self.device.is_some()
    }

    pub(crate) fn invalidate(&mut self) {
        self.pending_spec = None;
        let retired = RetiredUi {
            device: None,
            srv_heap: self.srv_heap.take(),
            rtv_heap: None,
            caches: std::mem::replace(&mut self.caches, [const { None }; SURFACE_COUNT]),
            scratch: self.scratch.take(),
            upload_rings: [const { None }; SURFACE_COUNT],
            cached_comp_pso: self.cached_comp_pso.take(),
            legacy_boot: self.legacy_boot_cache.take().map(super::boot::LegacyBootCopy::into_resource),
            legacy_progress: self
                .legacy_progress_cache
                .take()
                .map(super::LegacyProgressCopy::into_resource),
            hold: None,
            #[cfg(test)]
            test_drop_tx: None,
        };
        self.retire_ui(retired);
        if let Some(prep) = &self.prep {
            prep.cancel_nonblocking(self.owner_id);
        }
        for ring in self.upload_rings.iter().flatten() {
            ring.set_floor(0);
        }
        self.drawn_ver = [0; SURFACE_COUNT];
        self.drawn_chrome_ver = [0; SURFACE_COUNT];
        self.drawn_meta = [const { None }; SURFACE_COUNT];
        self.staged_ver = [const { None }; SURFACE_COUNT];
    }

    /// Commit rasterized surface versions AFTER the command list is submitted.
    pub(crate) fn commit_submitted(&mut self) {
        for idx in 0..SURFACE_COUNT {
            if let Some((ver, chrome_ver, meta)) = self.staged_ver[idx].take() {
                self.drawn_ver[idx] = ver;
                self.drawn_chrome_ver[idx] = chrome_ver;
                self.drawn_meta[idx] = Some(meta);
            }
        }
    }

    /// Roll back any rasterized surface caches from a command list that failed
    /// before submission (`Close` / `ExecuteCommandLists` error) so unsubmitted
    /// pixels can never be treated as valid cache hits on subsequent frames.
    pub(crate) fn rollback_unsubmitted(&mut self) {
        for idx in 0..SURFACE_COUNT {
            if self.staged_ver[idx].take().is_some() {
                self.drawn_ver[idx] = 0;
                self.drawn_chrome_ver[idx] = 0;
                self.drawn_meta[idx] = None;
                if let Some(ring) = self.upload_rings[idx].as_ref() {
                    ring.set_floor(0);
                }
            }
        }
    }

    /// Sync one retained surface's `DEFAULT` cache against the latest published
    /// [`super::after_sunset::SurfacePacket`], rasterizing ONLY when the version
    /// changed. Zero D3D12 allocations and zero blocking locks on Present.
    fn sync_surface(
        &mut self,
        host: &crate::host::Host,
        list: &ID3D12GraphicsCommandList,
        surface: Surface,
        hold: &mut Hold,
    ) -> Option<(u32, u32, super::after_sunset::Placement, u32)> {
        let idx = surface as usize;
        let pub_ver = super::after_sunset::published_version(surface);
        if pub_ver == 0 {
            return None;
        }
        if pub_ver == self.drawn_ver[idx]
            && self.caches[idx].is_some()
            && let Some(meta) = self.drawn_meta[idx]
        {
            return Some(meta);
        }
        let Some(packet) = super::after_sunset::try_snapshot_packet(surface) else {
            return self.caches[idx].as_ref().and(self.drawn_meta[idx]);
        };
        if packet.width == 0 || packet.height == 0 || packet.full_region.clip.is_empty() {
            return None;
        }
        // If the existing cache is missing or undersized (e.g. DPI increase on
        // a monitor move), queue off-Present growth and preserve the previous
        // valid composite instead of blanking the surface while rebuilding.
        if !self.caches[idx]
            .as_ref()
            .is_some_and(|c| c.width >= packet.width && c.height >= packet.height)
        {
            self.request_grow_surface(surface, packet.width, packet.height);
            return self.caches[idx].as_ref().and(self.drawn_meta[idx]);
        }
        let prev_ver = self.drawn_ver[idx];
        let can_partial = self.caches[idx]
            .as_ref()
            .is_some_and(|c| c.width >= packet.width && c.height >= packet.height)
            && self.drawn_meta[idx].is_some_and(|(mw, mh, _, _)| mw == packet.width && mh == packet.height)
            && self.drawn_chrome_ver[idx] == packet.chrome_ver
            && self.drawn_chrome_ver[idx] != 0
            && packet.chart_region.is_some();

        let (upload_slice, draw_region) = if can_partial
            && let Some(cr) = packet.chart_region
            && let Some(end) = cr.first.checked_add(cr.count)
            && (end as usize) <= packet.instances.len()
        {
            (
                &packet.instances[cr.first as usize..end as usize],
                Region {
                    clip: cr.clip,
                    first: 0,
                    count: cr.count,
                    version: packet.version,
                },
            )
        } else {
            (&packet.instances[..], packet.full_region)
        };

        let taken = {
            let ring = self.upload_rings[idx].as_ref()?;
            ring.publish(packet.version, upload_slice)
                .and_then(|_| ring.take_latest())
        };
        if let Some((ver, lease)) = taken {
            if self.record_raster(host, list, surface, packet.width, packet.height, lease, &[draw_region], hold) {
                let meta = (packet.width, packet.height, packet.placement, packet.inset_px);
                self.staged_ver[idx] = Some((ver, packet.chrome_ver, meta));
                return Some(meta);
            }
            if let Some(ring) = self.upload_rings[idx].as_ref() {
                ring.set_floor(prev_ver);
            }
            return self.caches[idx].as_ref().and(self.drawn_meta[idx]);
        }
        if self.caches[idx].is_some() {
            self.drawn_meta[idx]
        } else {
            None
        }
    }

    /// Render the "After Sunset" Splash/Boot screen onto `Canvas` (`#110A22`)
    /// using the retained GPU renderer. Returns `false` if retained rendering
    /// is unready or awaiting an off-Present rebuild so the caller falls back
    /// cleanly to legacy boot without leaving blank Canvas.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn draw_boot(
        &mut self,
        host: &crate::host::Host,
        list: &ID3D12GraphicsCommandList,
        back: &ID3D12Resource,
        back_state: &mut D3D12_RESOURCE_STATES,
        format: DXGI_FORMAT,
        back_w: u32,
        back_h: u32,
        hold: &mut Hold,
    ) -> bool {
        self.flush_pending_prep();
        if !retained_ready() || !self.poll_prepared_inner(true) {
            if self.device.is_none() && self.pending_spec.is_none() {
                self.request_prep_spec_nonblocking(PrepSpec::for_output(format, back_w, back_h));
            }
            return false;
        }
        let hdr_active = crate::hdr::active();
        let back_is_pq = crate::hdr::back_is_pq();
        let transfer = Transfer::resolve(format, back_is_pq, hdr_active);
        let ui_white = crate::hdr::ui_white_nits().max(80.0);

        let (rtv_format, eff_transfer) = match (format, transfer) {
            (DXGI_FORMAT_R8G8B8A8_UNORM, Transfer::LinearSdr) => (DXGI_FORMAT_R8G8B8A8_UNORM_SRGB, Transfer::LinearSdr),
            (DXGI_FORMAT_B8G8R8A8_UNORM, Transfer::LinearSdr) => (DXGI_FORMAT_B8G8R8A8_UNORM_SRGB, Transfer::LinearSdr),
            (DXGI_FORMAT_R16G16B16A16_FLOAT, t @ (Transfer::LinearSdr | Transfer::ScRgb)) => (format, t),
            (_, t) => (format, t),
        };
        let direct = eff_transfer.is_direct();
        // Pre-verify composite PSO and heap readiness BEFORE rasterizing or clearing `back`.
        // Nonlinear Boot composites directly over analytic `Canvas` in `over_ps`
        // (`TRANSFER_KNOWN_CANVAS`), requiring zero `scene_scratch` allocation or copy.
        let pso_ok = self
            .cached_comp_pso
            .as_ref()
            .is_some_and(|(f, d, _)| *f == rtv_format.0 && *d == direct);
        if !pso_ok || self.srv_heap.is_none() || self.rtv_heap.is_none() {
            self.request_prep_spec_nonblocking(PrepSpec::for_output(format, back_w, back_h));
            return false;
        }
        let Some((w, h, placement, inset)) = self.sync_surface(host, list, Surface::Boot, hold) else {
            return false;
        };
        let dst = super::after_sunset::place_rect(placement, w, h, inset, back_w, back_h);
        if dst.is_empty() {
            return false;
        }
        let clear_rgba = super::after_sunset::canvas_clear_color(transfer, ui_white);
        let Some(rtv_heap) = &self.rtv_heap else {
            return false;
        };
        // SAFETY: open direct command list; transient CPU RTV in fixed slot `SURFACE_COUNT`.
        unsafe {
            if *back_state != D3D12_RESOURCE_STATE_RENDER_TARGET {
                resource_barrier(list, &[transition(back, *back_state, D3D12_RESOURCE_STATE_RENDER_TARGET)]);
                *back_state = D3D12_RESOURCE_STATE_RENDER_TARGET;
            }
            let back_rtv = D3D12_CPU_DESCRIPTOR_HANDLE {
                ptr: rtv_heap.GetCPUDescriptorHandleForHeapStart().ptr + SURFACE_COUNT * self.rtv_inc as usize,
            };
            let rtv_desc = D3D12_RENDER_TARGET_VIEW_DESC {
                Format: rtv_format,
                ViewDimension: D3D12_RTV_DIMENSION_TEXTURE2D,
                Anonymous: D3D12_RENDER_TARGET_VIEW_DESC_0 {
                    Texture2D: D3D12_TEX2D_RTV::default(),
                },
            };
            host.device.CreateRenderTargetView(back, Some(&rtv_desc), back_rtv);
            list.ClearRenderTargetView(back_rtv, &clear_rgba, None);
        }

        self.record_composite(
            host,
            list,
            back,
            back_state,
            format,
            back_w,
            back_h,
            transfer,
            ui_white,
            &[(Surface::Boot, dst)],
            true,
            hold,
        )
    }

    /// Composite active retained HUD and/or Progress surfaces in a single pass
    /// with zero D3D12 allocations or blocking locks on Present.
    /// Returns `(hud_drawn, progress_drawn)`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn draw_retained_surfaces(
        &mut self,
        host: &crate::host::Host,
        list: &ID3D12GraphicsCommandList,
        back: &ID3D12Resource,
        back_state: &mut D3D12_RESOURCE_STATES,
        format: DXGI_FORMAT,
        back_w: u32,
        back_h: u32,
        vis: super::Visible,
        legacy_hud_rects: &[Option<Rect>; 2],
        hold: &mut Hold,
    ) -> (bool, bool) {
        self.flush_pending_prep();
        if !vis.has_hud() && !vis.has_progress() {
            return (false, false);
        }
        if vis.has_progress() {
            super::note_progress_present_output(format, back_w, back_h);
        }
        if !retained_ready() || !self.poll_prepared_inner(false) {
            if self.device.is_none() && self.pending_spec.is_none() {
                self.request_prep_spec_nonblocking(PrepSpec::for_output(format, back_w, back_h));
            }
            return (false, false);
        }
        let hdr_active = crate::hdr::active();
        let back_is_pq = crate::hdr::back_is_pq();
        let transfer = Transfer::resolve(format, back_is_pq, hdr_active);
        let ui_white = crate::hdr::ui_white_nits().max(80.0);

        let (rtv_format, eff_transfer) = match (format, transfer) {
            (DXGI_FORMAT_R8G8B8A8_UNORM, Transfer::LinearSdr) => (DXGI_FORMAT_R8G8B8A8_UNORM_SRGB, Transfer::LinearSdr),
            (DXGI_FORMAT_B8G8R8A8_UNORM, Transfer::LinearSdr) => (DXGI_FORMAT_B8G8R8A8_UNORM_SRGB, Transfer::LinearSdr),
            (DXGI_FORMAT_R16G16B16A16_FLOAT, t @ (Transfer::LinearSdr | Transfer::ScRgb)) => (format, t),
            (_, t) => (format, t),
        };
        let direct = eff_transfer.is_direct();
        let pso_ok = self
            .cached_comp_pso
            .as_ref()
            .is_some_and(|(f, d, _)| *f == rtv_format.0 && *d == direct);
        if !pso_ok || self.srv_heap.is_none() || self.rtv_heap.is_none() {
            self.request_prep_spec_nonblocking(PrepSpec::for_output(format, back_w, back_h));
            return (false, false);
        }

        let mut items: [(Surface, Rect); 2] = [(Surface::Hud, Rect::default()); 2];
        let mut n = 0usize;
        let mut hud_rect: Option<Rect> = None;
        let mut hud_ready = false;
        let mut prog_ready = false;

        if vis.has_hud()
            && let Some((w, h, placement, inset)) = self.sync_surface(host, list, Surface::Hud, hold)
        {
            let r = super::after_sunset::place_rect(placement, w, h, inset, back_w, back_h);
            if !r.is_empty() {
                hud_rect = Some(r);
                items[n] = (Surface::Hud, r);
                n += 1;
                hud_ready = true;
            }
        }
        if vis.has_progress()
            && let Some((w, h, _, inset)) = self.sync_surface(host, list, Surface::Progress, hold)
        {
            let gap = (inset / 2).max(12);
            let mut avoid = [Rect::default(); 2];
            let mut avoid_n = 0usize;
            if let Some(r) = hud_rect {
                avoid[0] = r;
                avoid_n = 1;
            } else {
                for rect in legacy_hud_rects.iter().flatten() {
                    avoid[avoid_n] = *rect;
                    avoid_n += 1;
                }
            }
            let r = super::after_sunset::resolve_progress_rect_avoiding(
                w,
                h,
                inset,
                gap,
                back_w,
                back_h,
                &avoid[..avoid_n],
            );
            if !r.is_empty() {
                items[n] = (Surface::Progress, r);
                n += 1;
                prog_ready = true;
            }
        }
        if n == 0 {
            return (false, false);
        }
        if self.record_composite(
            host,
            list,
            back,
            back_state,
            format,
            back_w,
            back_h,
            transfer,
            ui_white,
            &items[..n],
            false,
            hold,
        ) {
            (hud_ready, prog_ready)
        } else {
            (false, false)
        }
    }

    fn composite_pso_cached(
        &mut self,
        dev: &UiDevice,
        device: &ID3D12Device,
        format: DXGI_FORMAT,
        direct: bool,
    ) -> Option<ID3D12PipelineState> {
        if let Some((f, d, pso)) = &self.cached_comp_pso
            && *f == format.0
            && *d == direct
        {
            return Some(pso.clone());
        }
        let pso = dev.composite_pso(device, format, direct)?;
        self.cached_comp_pso = Some((format.0, direct, pso.clone()));
        Some(pso)
    }

    /// Ensure per-owner heaps and immutable atlas/sunset descriptors are ready.
    pub(crate) fn prepare(&mut self, host: &crate::host::Host) -> Option<Arc<UiDevice>> {
        let dev = match &self.device {
            Some(d) => Arc::clone(d),
            None => {
                let d = UiDevice::get_or_init(host)?;
                self.device = Some(Arc::clone(&d));
                d
            }
        };
        if self.rtv_heap.is_none() {
            // 5 surface RTVs + 1 transient back-buffer RTV slot (index 5).
            let rtv_desc = D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
                NumDescriptors: (SURFACE_COUNT + 1) as u32,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_NONE,
                NodeMask: 0,
            };
            // SAFETY: valid heap descriptor on host device.
            unsafe {
                let rtv: ID3D12DescriptorHeap = host.device.CreateDescriptorHeap(&rtv_desc).ok()?;
                self.srv_inc = host.device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
                self.rtv_inc = host.device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV);
                self.rtv_heap = Some(rtv);
            }
        }
        if self.srv_heap.is_none() {
            let heap = self.build_srv_heap(host, &dev, None, None)?;
            self.srv_heap = Some(heap);
        }
        Some(dev)
    }

    /// Allocate a fresh 12-descriptor shader-visible SRV heap populated with
    /// valid descriptors (or null SRVs for unbound surfaces/scratch) using
    /// optional pending `cache_override` / `scratch_override` so resource and
    /// heap replacement commit atomically without leaving stale descriptors.
    fn build_srv_heap(
        &self,
        host: &crate::host::Host,
        dev: &UiDevice,
        cache_override: Option<(usize, &Arc<SurfaceCache>)>,
        scratch_override: Option<&Arc<ScratchTex>>,
    ) -> Option<Arc<ID3D12DescriptorHeap>> {
        let srv_desc = D3D12_DESCRIPTOR_HEAP_DESC {
            Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
            NumDescriptors: (2 + SURFACE_COUNT * 2) as u32,
            Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
            NodeMask: 0,
        };
        let eff_scratch = scratch_override.or(self.scratch.as_ref());
        // SAFETY: all descriptor indices lie within `2 + SURFACE_COUNT * 2`.
        let srv: ID3D12DescriptorHeap = unsafe {
            let srv: ID3D12DescriptorHeap = host.device.CreateDescriptorHeap(&srv_desc).ok()?;
            let start = srv.GetCPUDescriptorHandleForHeapStart().ptr;
            let at = |slot: usize| D3D12_CPU_DESCRIPTOR_HANDLE {
                ptr: start + slot * self.srv_inc as usize,
            };
            let tex2d_srv = |fmt: DXGI_FORMAT| D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: fmt,
                ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    Texture2D: D3D12_TEX2D_SRV {
                        MipLevels: 1,
                        ..Default::default()
                    },
                },
            };
            host.device.CreateShaderResourceView(&dev.atlas_tex, Some(&tex2d_srv(DXGI_FORMAT_R8_UNORM)), at(0));
            host.device.CreateShaderResourceView(
                &dev.sunset_tex,
                Some(&tex2d_srv(DXGI_FORMAT_R8G8B8A8_UNORM_SRGB)),
                at(1),
            );
            let cache_srv = tex2d_srv(DXGI_FORMAT_R8G8B8A8_UNORM_SRGB);
            let scratch_fmt = eff_scratch.map_or(DXGI_FORMAT_R8G8B8A8_UNORM, |s| s.format);
            let scratch_srv = tex2d_srv(scratch_fmt);
            for idx in 0..SURFACE_COUNT {
                let cache = match cache_override {
                    Some((oi, c)) if oi == idx => Some(c),
                    _ => self.caches[idx].as_ref(),
                };
                if let Some(cache) = cache {
                    host.device.CreateShaderResourceView(&cache.resource, Some(&cache_srv), at(2 + idx * 2));
                } else {
                    host.device.CreateShaderResourceView(None, Some(&cache_srv), at(2 + idx * 2));
                }
                if let Some(sc) = eff_scratch {
                    host.device.CreateShaderResourceView(&sc.resource, Some(&scratch_srv), at(2 + idx * 2 + 1));
                } else {
                    host.device.CreateShaderResourceView(None, Some(&scratch_srv), at(2 + idx * 2 + 1));
                }
            }
            srv
        };
        Some(Arc::new(srv))
    }

    fn ensure_surface_cache(
        &mut self,
        host: &crate::host::Host,
        dev: &UiDevice,
        surface: Surface,
        w: u32,
        h: u32,
    ) -> Option<Arc<SurfaceCache>> {
        let idx = surface as usize;
        if let Some(c) = &self.caches[idx]
            && c.width >= w
            && c.height >= h
        {
            return Some(Arc::clone(c));
        }
        let alloc_w = self.caches[idx].as_ref().map_or(w, |c| c.width.max(w)).max(64).next_multiple_of(64);
        let alloc_h = self.caches[idx].as_ref().map_or(h, |c| c.height.max(h)).max(64).next_multiple_of(64);
        let res = create_default_tex2d(
            &host.device,
            alloc_w,
            alloc_h,
            DXGI_FORMAT_R8G8B8A8_TYPELESS,
            D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
            D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
        )
        .ok()?;
        let rtv_heap = self.rtv_heap.as_ref()?;
        let arc = Arc::new(SurfaceCache {
            resource: res,
            width: alloc_w,
            height: alloc_h,
        });
        // Build the new shader-visible SRV heap FIRST so failure cannot leave
        // `self.caches[idx]` replaced alongside a stale previous heap.
        let new_heap = self.build_srv_heap(host, dev, Some((idx, &arc)), None)?;
        // SAFETY: CPU RTV slot `idx` is copied by `OMSetRenderTargets` at record time.
        unsafe {
            let rtv_h = D3D12_CPU_DESCRIPTOR_HANDLE {
                ptr: rtv_heap.GetCPUDescriptorHandleForHeapStart().ptr + idx * self.rtv_inc as usize,
            };
            let rtv_desc = D3D12_RENDER_TARGET_VIEW_DESC {
                Format: DXGI_FORMAT_R8G8B8A8_UNORM_SRGB,
                ViewDimension: D3D12_RTV_DIMENSION_TEXTURE2D,
                Anonymous: D3D12_RENDER_TARGET_VIEW_DESC_0 {
                    Texture2D: D3D12_TEX2D_RTV::default(),
                },
            };
            host.device.CreateRenderTargetView(&arc.resource, Some(&rtv_desc), rtv_h);
        }
        self.caches[idx] = Some(Arc::clone(&arc));
        self.srv_heap = Some(new_heap);
        Some(arc)
    }

    fn ensure_scratch(
        &mut self,
        host: &crate::host::Host,
        dev: &UiDevice,
        format: DXGI_FORMAT,
        need_w: u32,
        need_h: u32,
    ) -> Option<Arc<ScratchTex>> {
        if let Some(s) = &self.scratch
            && s.format == format
            && s.width >= need_w
            && s.height >= need_h
        {
            return Some(Arc::clone(s));
        }
        let w = need_w.max(64).next_multiple_of(64);
        let h = need_h.max(64).next_multiple_of(64);
        let res = create_default_tex2d(
            &host.device,
            w,
            h,
            format,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
        )
        .ok()?;
        let arc = Arc::new(ScratchTex { resource: res, format, width: w, height: h });
        let new_heap = self.build_srv_heap(host, dev, None, Some(&arc))?;
        self.scratch = Some(Arc::clone(&arc));
        self.srv_heap = Some(new_heap);
        Some(arc)
    }

    /// Record dirty-region UI rasterization for one surface into its cached `DEFAULT` texture.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record_raster(
        &mut self,
        host: &crate::host::Host,
        list: &ID3D12GraphicsCommandList,
        surface: Surface,
        width: u32,
        height: u32,
        lease: SlotLease,
        regions: &[Region],
        hold: &mut Hold,
    ) -> bool {
        let idx = surface as usize;
        // Reject duplicate rasterization of the same surface into the same Hold
        // or rasterizing after composite has already pinned caches/scratch for this
        // command list (prevents dropping in-flight upload leases or caches).
        if hold.composited || hold.slots[idx].is_some() || hold.caches[idx].is_some() {
            return false;
        }
        if width == 0 || height == 0 || regions.is_empty() {
            return false;
        }
        // Validate every region's instance range against the lease's uploaded count
        // before emitting any GPU commands (prevents OOB root-SRV reads).
        let uploaded = lease.len();
        if !regions.iter().all(|r| r.first.checked_add(r.count).is_some_and(|end| end <= uploaded)) {
            return false;
        }
        // Zero Present-time allocation: never create textures, heaps, or PSOs
        // during recording. If capacity is missing or insufficient (e.g. a DPI
        // change without swapchain resize), queue off-Present replacement and
        // reject this recording cleanly.
        let (Some(dev), Some(srv_heap), Some(rtv_heap)) = (
            self.device.as_ref().map(Arc::clone),
            self.srv_heap.as_ref().map(Arc::clone),
            self.rtv_heap.as_ref(),
        ) else {
            self.request_grow_surface(surface, width, height);
            return false;
        };
        let Some(cache) = self.caches[idx]
            .as_ref()
            .filter(|c| c.width >= width && c.height >= height)
            .map(Arc::clone)
        else {
            self.request_grow_surface(surface, width, height);
            return false;
        };
        let _ = host;

        // Initialize the atlas and sunset textures on the first UI draw's own
        // command list before sampling them (never launches a UI queue/fence).
        if !dev.record_atlas_init_if_needed(list, hold) {
            return false;
        }

        let gpu_va = lease.gpu_va();
        // SAFETY: open direct graphics command list; resources and heap pinned in `hold`.
        unsafe {
            resource_barrier(
                list,
                &[transition(
                    &cache.resource,
                    D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
                    D3D12_RESOURCE_STATE_RENDER_TARGET,
                )],
            );
            let rtv_h = D3D12_CPU_DESCRIPTOR_HANDLE {
                ptr: rtv_heap.GetCPUDescriptorHandleForHeapStart().ptr + idx * self.rtv_inc as usize,
            };
            list.OMSetRenderTargets(1, Some(&rtv_h), false, None);
            let vp = D3D12_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: width as f32,
                Height: height as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            };
            list.RSSetViewports(&[vp]);
            list.SetDescriptorHeaps(&[Some((*srv_heap).clone())]);
            list.SetGraphicsRootSignature(&dev.raster_root);
            list.SetPipelineState(&dev.raster_pso);
            list.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            list.SetGraphicsRootShaderResourceView(0, gpu_va);
            list.SetGraphicsRootDescriptorTable(1, srv_heap.GetGPUDescriptorHandleForHeapStart());

            let inv_w = (1.0f32 / width as f32).to_bits();
            let inv_h = (1.0f32 / height as f32).to_bits();
            for region in regions {
                if region.clip.is_empty() {
                    continue;
                }
                let clip_w = region.clip.w.min(width.saturating_sub(region.clip.x));
                let clip_h = region.clip.h.min(height.saturating_sub(region.clip.y));
                if clip_w == 0 || clip_h == 0 {
                    continue;
                }
                let sc = Rect::new(region.clip.x, region.clip.y, clip_w, clip_h).to_d3d();
                list.ClearRenderTargetView(rtv_h, &[0.0, 0.0, 0.0, 0.0], Some(&[sc]));
                if region.count == 0 {
                    continue;
                }
                list.RSSetScissorRects(&[sc]);
                let params = [inv_w, inv_h, region.first, 0u32];
                list.SetGraphicsRoot32BitConstants(2, 4, params.as_ptr().cast(), 0);
                list.DrawInstanced(6, region.count, 0, 0);
            }
            resource_barrier(
                list,
                &[transition(
                    &cache.resource,
                    D3D12_RESOURCE_STATE_RENDER_TARGET,
                    D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
                )],
            );
        }

        hold.epoch = Some(dev);
        hold.pin_srv_heap(&srv_heap);
        hold.slots[idx] = Some(lease);
        hold.caches[idx] = Some(cache);
        true
    }

    /// Composite one or more cached UI surfaces onto `back` with transfer-accurate
    /// SDR, HDR10 PQ2020, Gamma 2.2, or scRGB FP16 output.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record_composite(
        &mut self,
        host: &crate::host::Host,
        list: &ID3D12GraphicsCommandList,
        back: &ID3D12Resource,
        back_state: &mut D3D12_RESOURCE_STATES,
        format: DXGI_FORMAT,
        back_w: u32,
        back_h: u32,
        transfer: Transfer,
        ui_white_nits: f32,
        items: &[(Surface, Rect)],
        known_canvas: bool,
        hold: &mut Hold,
    ) -> bool {
        if items.is_empty() || back_w == 0 || back_h == 0 {
            return false;
        }
        // Reject duplicate composite calls into the same Hold (covers both direct
        // SDR/scRGB where `scratch` is None and nonlinear scratch-backed modes).
        if hold.composited || hold.scratch.is_some() {
            return false;
        }
        // Zero Present-time allocation: require pre-built device, heaps, PSO,
        // and scratch; queue off-Present replacement on any mismatch/shortfall.
        let (Some(dev), Some(srv_heap), Some(rtv_heap)) = (
            self.device.as_ref().map(Arc::clone),
            self.srv_heap.as_ref().map(Arc::clone),
            self.rtv_heap.as_ref(),
        ) else {
            self.request_prep_spec_nonblocking(PrepSpec::for_output(format, back_w, back_h));
            return false;
        };

        // Determine whether hardware SRGB RTV view is legal for direct linear blending.
        let (rtv_format, eff_transfer) = match (format, transfer) {
            (DXGI_FORMAT_R8G8B8A8_UNORM, Transfer::LinearSdr) => (DXGI_FORMAT_R8G8B8A8_UNORM_SRGB, Transfer::LinearSdr),
            (DXGI_FORMAT_B8G8R8A8_UNORM, Transfer::LinearSdr) => (DXGI_FORMAT_B8G8R8A8_UNORM_SRGB, Transfer::LinearSdr),
            (DXGI_FORMAT_R16G16B16A16_FLOAT, t @ (Transfer::LinearSdr | Transfer::ScRgb)) => (format, t),
            (_, t) => (format, t),
        };
        let direct = eff_transfer.is_direct();
        let Some(pso) = self
            .cached_comp_pso
            .as_ref()
            .and_then(|(f, d, p)| (*f == rtv_format.0 && *d == direct).then(|| p.clone()))
        else {
            self.request_prep_spec_nonblocking(PrepSpec::for_output(format, back_w, back_h));
            return false;
        };

        // Clamp every visible rect to the back buffer and skip empty/missing caches.
        let mut clamped: [(Surface, Rect); SURFACE_COUNT] = [(Surface::Boot, Rect::default()); SURFACE_COUNT];
        let mut count = 0usize;
        for &(surface, dst) in items {
            if count >= SURFACE_COUNT || self.caches[surface as usize].is_none() {
                continue;
            }
            if dst.x >= back_w || dst.y >= back_h {
                continue;
            }
            let w = dst.w.min(back_w - dst.x);
            let h = dst.h.min(back_h - dst.y);
            if w == 0 || h == 0 {
                continue;
            }
            clamped[count] = (surface, Rect::new(dst.x, dst.y, w, h));
            count += 1;
        }
        if count == 0 {
            return false;
        }

        // Pack bounded scratch coordinates if nonlinear output requires a scene copy.
        // Boot (`known_canvas == true`) blends directly over analytic `Canvas` in
        // `over_ps` (`TRANSFER_KNOWN_CANVAS`), skipping scratch copy & barriers.
        let mut scratch_origins = [(0u32, 0u32); SURFACE_COUNT];
        let mut scratch_arc = None;
        if !direct && !known_canvas {
            let mut sx = 0u32;
            let mut max_h = 0u32;
            for (i, &(_, dst)) in clamped[..count].iter().enumerate() {
                scratch_origins[i] = (sx, 0);
                sx = sx.saturating_add(dst.w);
                max_h = max_h.max(dst.h);
            }
            let Some(sc) = self
                .scratch
                .as_ref()
                .filter(|s| s.format == format && s.width >= sx && s.height >= max_h)
                .map(Arc::clone)
            else {
                let mut spec = PrepSpec::for_output(format, back_w, back_h);
                spec.min_scratch = (sx, max_h);
                self.request_prep_spec_nonblocking(spec);
                return false;
            };
            // SAFETY: copy ONLY the bounded visible UI rectangles from `back` into `scratch`
            // using fixed stack barrier storage (zero heap allocation on Present).
            unsafe {
                let sc_to_copy = transition(
                    &sc.resource,
                    D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                );
                if *back_state != D3D12_RESOURCE_STATE_COPY_SOURCE {
                    let back_to_src = transition(back, *back_state, D3D12_RESOURCE_STATE_COPY_SOURCE);
                    *back_state = D3D12_RESOURCE_STATE_COPY_SOURCE;
                    resource_barrier(list, &[back_to_src, sc_to_copy]);
                } else {
                    resource_barrier(list, &[sc_to_copy]);
                }

                for (i, &(_, dst)) in clamped[..count].iter().enumerate() {
                    let src_loc = D3D12_TEXTURE_COPY_LOCATION {
                        pResource: std::mem::transmute_copy(back),
                        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
                    };
                    let dst_loc = D3D12_TEXTURE_COPY_LOCATION {
                        pResource: std::mem::transmute_copy(&sc.resource),
                        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
                    };
                    let box_src = D3D12_BOX {
                        left: dst.x,
                        top: dst.y,
                        front: 0,
                        right: dst.x + dst.w,
                        bottom: dst.y + dst.h,
                        back: 1,
                    };
                    let (ox, oy) = scratch_origins[i];
                    list.CopyTextureRegion(&dst_loc, ox, oy, 0, &src_loc, Some(&box_src));
                }
                resource_barrier(
                    list,
                    &[transition(
                        &sc.resource,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                        D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
                    )],
                );
            }
            scratch_arc = Some(sc);
        }

        // SAFETY: create transient CPU RTV in fixed slot `SURFACE_COUNT` (no back-buffer COM kept),
        // transition `back -> RENDER_TARGET` once, and draw one scissored triangle per visible rect.
        unsafe {
            if *back_state != D3D12_RESOURCE_STATE_RENDER_TARGET {
                resource_barrier(list, &[transition(back, *back_state, D3D12_RESOURCE_STATE_RENDER_TARGET)]);
                *back_state = D3D12_RESOURCE_STATE_RENDER_TARGET;
            }
            let back_rtv = D3D12_CPU_DESCRIPTOR_HANDLE {
                ptr: rtv_heap.GetCPUDescriptorHandleForHeapStart().ptr + SURFACE_COUNT * self.rtv_inc as usize,
            };
            let rtv_desc = D3D12_RENDER_TARGET_VIEW_DESC {
                Format: rtv_format,
                ViewDimension: D3D12_RTV_DIMENSION_TEXTURE2D,
                Anonymous: D3D12_RENDER_TARGET_VIEW_DESC_0 {
                    Texture2D: D3D12_TEX2D_RTV::default(),
                },
            };
            host.device.CreateRenderTargetView(back, Some(&rtv_desc), back_rtv);
            list.OMSetRenderTargets(1, Some(&back_rtv), false, None);
            let vp = D3D12_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: back_w as f32,
                Height: back_h as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            };
            list.RSSetViewports(&[vp]);
            list.SetDescriptorHeaps(&[Some((*srv_heap).clone())]);
            list.SetGraphicsRootSignature(&dev.comp_root);
            list.SetPipelineState(&pso);
            list.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);

            let gpu_base = srv_heap.GetGPUDescriptorHandleForHeapStart().ptr;
            for (i, &(surface, dst)) in clamped[..count].iter().enumerate() {
                let sidx = surface as usize;
                let Some(cache) = self.caches[sidx].as_ref() else {
                    continue;
                };
                let (ox, oy) = scratch_origins[i];
                let table_h = D3D12_GPU_DESCRIPTOR_HANDLE {
                    ptr: gpu_base + ((2 + sidx * 2) as u64) * u64::from(self.srv_inc),
                };
                list.SetGraphicsRootDescriptorTable(0, table_h);
                let params: [u32; 12] = [
                    dst.x,
                    dst.y,
                    ox,
                    oy,
                    dst.w,
                    dst.h,
                    composite_mode_word(eff_transfer, direct, known_canvas),
                    ui_white_nits.to_bits(),
                    2.2f32.to_bits(),
                    0,
                    0,
                    0,
                ];
                list.SetGraphicsRoot32BitConstants(1, 12, params.as_ptr().cast(), 0);
                list.RSSetScissorRects(&[dst.to_d3d()]);
                list.DrawInstanced(3, 1, 0, 0);
                hold.caches[sidx] = Some(Arc::clone(cache));
            }
        }

        hold.epoch = Some(dev);
        hold.pin_srv_heap(&srv_heap);
        hold.scratch = scratch_arc;
        hold.composited = true;
        true
    }
}

// ---------------------------------------------------------------------------
// D3D12 object creation helpers
// ---------------------------------------------------------------------------

fn create_default_tex2d(
    device: &ID3D12Device,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
    flags: D3D12_RESOURCE_FLAGS,
    initial_state: D3D12_RESOURCE_STATES,
) -> windows::core::Result<ID3D12Resource> {
    let heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        ..Default::default()
    };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Width: u64::from(width),
        Height: height,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
        Flags: flags,
        ..Default::default()
    };
    let clear = (flags & D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET != D3D12_RESOURCE_FLAG_NONE).then(|| D3D12_CLEAR_VALUE {
        Format: DXGI_FORMAT_R8G8B8A8_UNORM_SRGB,
        Anonymous: D3D12_CLEAR_VALUE_0 { Color: [0.0, 0.0, 0.0, 0.0] },
    });
    let mut res: Option<ID3D12Resource> = None;
    // SAFETY: valid descriptors and output slot.
    unsafe {
        device.CreateCommittedResource(
            &heap,
            D3D12_HEAP_FLAG_NONE,
            &desc,
            initial_state,
            clear.as_ref().map(|c| c as *const _),
            &mut res,
        )?;
    }
    res.ok_or_else(windows::core::Error::empty)
}

fn make_raster_root(device: &ID3D12Device) -> windows::core::Result<ID3D12RootSignature> {
    let srv_range = D3D12_DESCRIPTOR_RANGE {
        RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
        NumDescriptors: 2,
        BaseShaderRegister: 1, // t1 = atlas, t2 = sunset_lut
        RegisterSpace: 0,
        OffsetInDescriptorsFromTableStart: 0,
    };
    let params = [
        // 0: Root SRV t0 = instances ByteAddressBuffer
        D3D12_ROOT_PARAMETER {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_SRV,
            Anonymous: D3D12_ROOT_PARAMETER_0 {
                Descriptor: D3D12_ROOT_DESCRIPTOR { ShaderRegister: 0, RegisterSpace: 0 },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_VERTEX,
        },
        // 1: SRV table t1..t2
        D3D12_ROOT_PARAMETER {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
            Anonymous: D3D12_ROOT_PARAMETER_0 {
                DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE {
                    NumDescriptorRanges: 1,
                    pDescriptorRanges: &srv_range,
                },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
        },
        // 2: Root constants b0 (4 dwords)
        D3D12_ROOT_PARAMETER {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
            Anonymous: D3D12_ROOT_PARAMETER_0 {
                Constants: D3D12_ROOT_CONSTANTS {
                    ShaderRegister: 0,
                    RegisterSpace: 0,
                    Num32BitValues: 4,
                },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_VERTEX,
        },
    ];
    let sampler = D3D12_STATIC_SAMPLER_DESC {
        Filter: D3D12_FILTER_MIN_MAG_LINEAR_MIP_POINT,
        AddressU: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        AddressV: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        AddressW: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        MaxLOD: 0.0,
        ShaderRegister: 0,
        RegisterSpace: 0,
        ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
        ..Default::default()
    };
    let desc = D3D12_ROOT_SIGNATURE_DESC {
        NumParameters: params.len() as u32,
        pParameters: params.as_ptr(),
        NumStaticSamplers: 1,
        pStaticSamplers: &sampler,
        Flags: D3D12_ROOT_SIGNATURE_FLAG_NONE,
    };
    serialize_root_signature(device, &desc)
}

fn make_composite_root(device: &ID3D12Device) -> windows::core::Result<ID3D12RootSignature> {
    let srv_range = D3D12_DESCRIPTOR_RANGE {
        RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
        NumDescriptors: 2,
        BaseShaderRegister: 3, // t3 = ui_cache, t4 = scene_scratch
        RegisterSpace: 0,
        OffsetInDescriptorsFromTableStart: 0,
    };
    let params = [
        D3D12_ROOT_PARAMETER {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
            Anonymous: D3D12_ROOT_PARAMETER_0 {
                DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE {
                    NumDescriptorRanges: 1,
                    pDescriptorRanges: &srv_range,
                },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
        },
        D3D12_ROOT_PARAMETER {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
            Anonymous: D3D12_ROOT_PARAMETER_0 {
                Constants: D3D12_ROOT_CONSTANTS {
                    ShaderRegister: 1, // b1
                    RegisterSpace: 0,
                    Num32BitValues: 12,
                },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
        },
    ];
    let desc = D3D12_ROOT_SIGNATURE_DESC {
        NumParameters: params.len() as u32,
        pParameters: params.as_ptr(),
        ..Default::default()
    };
    serialize_root_signature(device, &desc)
}

fn serialize_root_signature(
    device: &ID3D12Device,
    desc: &D3D12_ROOT_SIGNATURE_DESC,
) -> windows::core::Result<ID3D12RootSignature> {
    // SAFETY: `desc` and all nested slices outlive `D3D12SerializeRootSignature`.
    unsafe {
        let mut blob: Option<windows::Win32::Graphics::Direct3D::ID3DBlob> = None;
        D3D12SerializeRootSignature(desc, D3D_ROOT_SIGNATURE_VERSION_1, &mut blob, None)?;
        let blob = blob.ok_or_else(windows::core::Error::empty)?;
        device.CreateRootSignature(
            0,
            std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize()),
        )
    }
}

fn make_raster_pso(device: &ID3D12Device, root: &ID3D12RootSignature) -> windows::core::Result<ID3D12PipelineState> {
    let mut blend = D3D12_BLEND_DESC::default();
    blend.RenderTarget[0] = D3D12_RENDER_TARGET_BLEND_DESC {
        BlendEnable: true.into(),
        SrcBlend: D3D12_BLEND_ONE,
        DestBlend: D3D12_BLEND_INV_SRC_ALPHA,
        BlendOp: D3D12_BLEND_OP_ADD,
        SrcBlendAlpha: D3D12_BLEND_ONE,
        DestBlendAlpha: D3D12_BLEND_INV_SRC_ALPHA,
        BlendOpAlpha: D3D12_BLEND_OP_ADD,
        RenderTargetWriteMask: D3D12_COLOR_WRITE_ENABLE_ALL.0 as u8,
        ..Default::default()
    };
    make_pso(device, root, UI_VS, UI_PS, DXGI_FORMAT_R8G8B8A8_UNORM_SRGB, blend)
}

fn make_composite_pso(
    device: &ID3D12Device,
    root: &ID3D12RootSignature,
    format: DXGI_FORMAT,
    direct: bool,
) -> windows::core::Result<ID3D12PipelineState> {
    let mut blend = D3D12_BLEND_DESC::default();
    let rgb_mask = (D3D12_COLOR_WRITE_ENABLE_RED.0
        | D3D12_COLOR_WRITE_ENABLE_GREEN.0
        | D3D12_COLOR_WRITE_ENABLE_BLUE.0) as u8;
    blend.RenderTarget[0] = if direct {
        D3D12_RENDER_TARGET_BLEND_DESC {
            BlendEnable: true.into(),
            SrcBlend: D3D12_BLEND_ONE,
            DestBlend: D3D12_BLEND_INV_SRC_ALPHA,
            BlendOp: D3D12_BLEND_OP_ADD,
            SrcBlendAlpha: D3D12_BLEND_ZERO,
            DestBlendAlpha: D3D12_BLEND_ONE,
            BlendOpAlpha: D3D12_BLEND_OP_ADD,
            RenderTargetWriteMask: rgb_mask,
            ..Default::default()
        }
    } else {
        D3D12_RENDER_TARGET_BLEND_DESC {
            BlendEnable: false.into(),
            RenderTargetWriteMask: rgb_mask,
            ..Default::default()
        }
    };
    make_pso(device, root, CORNER_VS, OVER_PS, format, blend)
}

fn make_pso(
    device: &ID3D12Device,
    root: &ID3D12RootSignature,
    vs: &[u8],
    ps: &[u8],
    format: DXGI_FORMAT,
    blend: D3D12_BLEND_DESC,
) -> windows::core::Result<ID3D12PipelineState> {
    let mut rtv_formats = [DXGI_FORMAT_UNKNOWN; 8];
    rtv_formats[0] = format;
    let desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
        pRootSignature: unsafe { std::mem::transmute_copy(root) },
        VS: D3D12_SHADER_BYTECODE { pShaderBytecode: vs.as_ptr().cast(), BytecodeLength: vs.len() },
        PS: D3D12_SHADER_BYTECODE { pShaderBytecode: ps.as_ptr().cast(), BytecodeLength: ps.len() },
        BlendState: blend,
        SampleMask: u32::MAX,
        RasterizerState: D3D12_RASTERIZER_DESC {
            FillMode: D3D12_FILL_MODE_SOLID,
            CullMode: D3D12_CULL_MODE_NONE,
            DepthClipEnable: false.into(),
            ..Default::default()
        },
        PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
        NumRenderTargets: 1,
        RTVFormats: rtv_formats,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        ..Default::default()
    };
    // SAFETY: `desc` borrows `root`, `vs`, and `ps` for the duration of the call.
    unsafe { device.CreateGraphicsPipelineState(&desc) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inter_atlas_packs_all_380_glyphs_and_baked_icons_within_512x512() {
        let atlas = atlas_data();
        assert_eq!(atlas.pixels.len(), (ATLAS_DIM * ATLAS_DIM) as usize);
        assert!(atlas.glyph_rows_used <= 324, "glyph rows used = {}", atlas.glyph_rows_used);
        // Verify non-empty coverage for visible ASCII glyphs and all 9 baked icons.
        for face in [Face::Label, Face::Value] {
            let g = atlas.glyphs[face.index(b'V')];
            assert!(g.w > 0 && g.h > 0);
            assert!(g.uv[2] > g.uv[0] && g.uv[3] > g.uv[1]);
        }
        for i in 0..ICON_COUNT {
            let uv = atlas.icons[i];
            assert!(uv[2] > uv[0] && uv[3] > uv[1], "icon {i} empty UV");
        }
        // Check that `VIcious` wordmark at Value face measures ~75.3 at cap-16 (scale ~1.2).
        let w = atlas.measure(Face::Value, "VIcious", 1.0);
        assert!(w > 50.0 && w < 90.0, "unexpected VIcious width {w}");
    }

    #[test]
    fn upload_ring_respects_four_in_flight_leases_and_coalesces_ready_slots() {
        let ring = UploadRing::new_mock();
        let sample = [Instance::rect(0.0, 0.0, 10.0, 10.0, style::INK, 0.0)];

        // Publish 4 and hold all 4 leases in flight.
        let mut leases = Vec::new();
        for v in 1..=4u64 {
            assert!(ring.publish(v, &sample).is_some());
            let (got_v, lease) = ring.take_latest().expect("lease");
            assert_eq!(got_v, v);
            leases.push(lease);
        }
        // All 4 in flight -> publish must not overwrite any in-flight slot.
        assert!(ring.publish(5, &sample).is_none());

        // Drop 1 lease (simulating GPU fence completion) -> slot becomes writable again.
        leases.remove(0);
        assert!(ring.publish(6, &sample).is_some());
        // Publishing v=7 before presenter consumes v=6 reclaims the unclaimed Ready slot.
        assert!(ring.publish(7, &sample).is_some());
        let (got_v, lease) = ring.take_latest().expect("latest");
        assert_eq!(got_v, 7);
        assert_eq!(lease.len(), 1);
        drop(lease);
        drop(leases);
    }

    #[test]
    fn upload_ring_rejects_obsolete_ready_versions_after_taking_newer() {
        let ring = UploadRing::new_mock();
        let sample = [Instance::rect(0.0, 0.0, 10.0, 10.0, style::INK, 0.0)];

        assert!(ring.publish(1, &sample).is_some());
        assert!(ring.publish(2, &sample).is_some());
        let (v, lease) = ring.take_latest().expect("v2");
        assert_eq!(v, 2);
        assert_eq!(lease.len(), 1);
        // Obsolete v=1 must be reclaimed, never delivered after v=2.
        assert!(ring.take_latest().is_none());
        drop(lease);
    }

    #[test]
    fn transfer_resolution_matches_swapchain_formats() {
        assert_eq!(Transfer::resolve(DXGI_FORMAT_R8G8B8A8_UNORM, false, false), Transfer::LinearSdr);
        assert_eq!(Transfer::resolve(DXGI_FORMAT_B8G8R8A8_UNORM, false, false), Transfer::LinearSdr);
        assert_eq!(Transfer::resolve(DXGI_FORMAT_R10G10B10A2_UNORM, true, true), Transfer::Pq2020);
        assert_eq!(Transfer::resolve(DXGI_FORMAT_R10G10B10A2_UNORM, false, false), Transfer::G22);
        assert_eq!(Transfer::resolve(DXGI_FORMAT_R16G16B16A16_FLOAT, false, true), Transfer::ScRgb);
        assert_eq!(Transfer::resolve(DXGI_FORMAT_R16G16B16A16_FLOAT, false, false), Transfer::LinearSdr);
    }

    #[test]
    fn prepared_extents_cover_all_views_up_to_200_percent_scale() {
        // Logical dimensions for views 1..=8 (Minimal, Graph, Full, Slim, Pacing, Threads, Ribbon, Combined).
        let views = [
            (144.0f32, 48.0f32),
            (352.0, 140.0),
            (432.0, 260.0),
            (352.0, 192.0),
            (432.0, 342.0),
            (432.0, 368.0),
            (780.0, 44.0),
            (700.0, 336.0),
        ];
        for (bw, bh, dpi) in [(1920u32, 1080u32, 96u32), (2560, 1440, 96), (3840, 2160, 96)] {
            let ext = prepared_surface_extents(bw, bh, dpi, bh);
            for eighths in 6..=16u32 {
                let s = style::hud_scale(bh, dpi, bh, eighths);
                for (lw, lh) in views {
                    let fit = ((bw - 24) as f32 / lw).min((bh - 24) as f32 / lh).max(0.35);
                    let eff = s.min(fit).clamp(0.35, 3.5);
                    let w = (lw * eff).round() as u32;
                    let h = (lh * eff).round() as u32;
                    assert!(
                        w <= ext.hud.0 && h <= ext.hud.1,
                        "{bw}x{bh} eighths={eighths} view={lw}x{lh} needed {w}x{h} > {:?}",
                        ext.hud
                    );
                }
            }
            assert!(ext.hud.0 + ext.progress.0 <= ext.scratch.0);
            assert!(ext.boot.0 <= ext.scratch.0 && ext.boot.1 <= ext.scratch.1);
            assert!(ext.hud.1 <= ext.scratch.1 && ext.progress.1 <= ext.scratch.1);
        }
    }

    #[test]
    fn prep_coordinator_coalesces_duplicates_and_discards_obsolete_generations() {
        let coord = PrepCoordinator::new(false);
        let readiness = AtomicU8::new(RENDERER_UNKNOWN);
        let base = PrepSpec::for_output(DXGI_FORMAT_R8G8B8A8_UNORM, 1920, 1080);

        // First non-blocking submission enqueues gen 1 without spawning a thread.
        assert_eq!(coord.try_submit_nonblocking(0, base), SubmitStatus::Accepted);
        let (g1, req1) = coord.try_take_next().expect("gen 1");
        assert_eq!(g1, 1);
        assert_eq!(req1, base);

        // Duplicate request while g1 is active must NOT bump generation or cancel g1.
        assert_eq!(coord.try_submit_nonblocking(0, base), SubmitStatus::AlreadySatisfied);
        assert_eq!(coord.latest_gen.load(Ordering::Acquire), 1);

        // Larger scratch request supersedes g1 without blocking or spawning a second worker.
        let mut bigger = base;
        bigger.min_scratch = (2048, 800);
        assert_eq!(coord.try_submit_nonblocking(0, bigger), SubmitStatus::Accepted);
        assert_eq!(coord.latest_gen.load(Ordering::Acquire), 2);

        // Contended queue mutex must never block Present: `try_submit_nonblocking`
        // reports `Contended`, `UiOutput` preserves the pending request, and retry succeeds.
        let mut ui = UiOutput::with_coordinator(Arc::clone(&coord));
        {
            let _held = coord.queue.lock().unwrap();
            let mut even_bigger = bigger;
            even_bigger.min_scratch = (3000, 900);
            assert_eq!(coord.try_submit_nonblocking(ui.owner_id, even_bigger), SubmitStatus::Contended);
            ui.pending_spec = Some(even_bigger);
        }
        if shaders_available() {
            ui.flush_pending_prep();
            assert!(ui.pending_spec.is_none());
        } else {
            let pending = ui.pending_spec.take().unwrap();
            assert_eq!(coord.try_submit_nonblocking(ui.owner_id, pending), SubmitStatus::Accepted);
        }
        let (g_retry, req_retry) = coord.try_take_next().expect("retried gen");
        assert_eq!(req_retry.min_scratch, (3000, 900));

        // Obsolete g1 failing MUST return None and leave readiness untouched.
        assert!(coord.finish_with_readiness(g1, None, &readiness).is_none());
        assert_eq!(readiness.load(Ordering::Acquire), RENDERER_UNKNOWN);
        assert!(coord.try_take_ready(ui.owner_id).is_none());

        // `cancel_nonblocking()` winning before failure CAS discards obsolete failure cleanly.
        coord.cancel_nonblocking(ui.owner_id);
        assert!(coord.finish_with_readiness(g_retry, None, &readiness).is_none());
        assert_eq!(readiness.load(Ordering::Acquire), RENDERER_UNKNOWN);
        assert!(coord.try_take_next().is_none());

        // Current generation failure atomically latches FAILED_LATCH + RENDERER_FAILED;
        // subsequent `cancel_nonblocking()` cannot clear the latch.
        assert_eq!(coord.try_submit_nonblocking(ui.owner_id, base), SubmitStatus::Accepted);
        let (g3, _) = coord.try_take_next().expect("gen 3");
        assert_eq!(coord.finish_with_readiness(g3, None, &readiness), Some(false));
        assert_eq!(readiness.load(Ordering::Acquire), RENDERER_FAILED);
        assert_ne!(coord.latest_gen.load(Ordering::Acquire) & FAILED_LATCH, 0);
        coord.cancel_nonblocking(ui.owner_id);
        assert_ne!(coord.latest_gen.load(Ordering::Acquire) & FAILED_LATCH, 0);

        // Shutdown cleanly terminates the persistent worker loop.
        coord.shutdown();
        assert!(coord.wait_next().is_none());
        assert!(!coord.running.load(Ordering::Acquire));
    }

    #[test]
    fn atlas_init_reuse_allows_same_hold_and_rejects_unrelated_hold() {
        assert_eq!(UiDevice::atlas_init_reuse(ATLAS_INIT_PENDING, false), None);
        assert_eq!(UiDevice::atlas_init_reuse(ATLAS_INIT_PENDING, true), None);
        // Second surface recorded into the same command list's Hold reuses the init.
        assert_eq!(UiDevice::atlas_init_reuse(ATLAS_INIT_RECORDING, true), Some(true));
        // Unrelated command list Hold is rejected until the first list submits.
        assert_eq!(UiDevice::atlas_init_reuse(ATLAS_INIT_RECORDING, false), Some(false));
        // After submission, every Hold may sample the initialized atlas.
        assert_eq!(UiDevice::atlas_init_reuse(ATLAS_INIT_SUBMITTED, false), Some(true));
        assert_eq!(UiDevice::atlas_init_reuse(ATLAS_INIT_SUBMITTED, true), Some(true));
        // Quarantined device always rejects further sampling.
        assert_eq!(UiDevice::atlas_init_reuse(ATLAS_INIT_QUARANTINED, false), Some(false));
        assert_eq!(UiDevice::atlas_init_reuse(ATLAS_INIT_QUARANTINED, true), Some(false));
    }

    #[test]
    fn prep_coordinator_fallback_notify_never_loses_wakeup() {
        // Test both pre-park notification (unpark permit survives until `park()`)
        // and parked notification on a real background thread.
        let coord = PrepCoordinator::new(false);
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (job_tx, job_rx) = std::sync::mpsc::channel();
        let wc = Arc::clone(&coord);
        let handle = std::thread::spawn(move || {
            let _ = wc.worker_thread.set(std::thread::current());
            ready_tx.send(()).unwrap();
            while let Some(job) = wc.wait_next() {
                let is_fb = matches!(job, PrepJob::FallbackNotify);
                job_tx.send(is_fb).unwrap();
            }
        });
        ready_rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap();
        let _ = coord.worker_thread.set(handle.thread().clone());

        // Trigger multiple rapid notifications; sticky `unpark` must deliver every wake.
        coord.notify_fallback_nonblocking();
        assert_eq!(job_rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap(), true);

        // Give worker time to enter `std::thread::park()`, then notify again.
        std::thread::sleep(std::time::Duration::from_millis(20));
        coord.notify_fallback_nonblocking();
        assert_eq!(job_rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap(), true);

        coord.shutdown();
        handle.join().unwrap();
    }

    #[test]
    fn known_canvas_transfer_encoding_sets_flag_only_for_nonlinear_modes() {
        assert_eq!(composite_mode_word(Transfer::LinearSdr, true, true), Transfer::LinearSdr as u32);
        assert_eq!(composite_mode_word(Transfer::ScRgb, true, true), Transfer::ScRgb as u32);
        assert_eq!(
            composite_mode_word(Transfer::Pq2020, false, true),
            (Transfer::Pq2020 as u32) | TRANSFER_KNOWN_CANVAS
        );
        assert_eq!(
            composite_mode_word(Transfer::G22, false, true),
            (Transfer::G22 as u32) | TRANSFER_KNOWN_CANVAS
        );
        assert_eq!(
            composite_mode_word(Transfer::SrgbSw, false, true),
            (Transfer::SrgbSw as u32) | TRANSFER_KNOWN_CANVAS
        );
        assert_eq!(composite_mode_word(Transfer::Pq2020, false, false), Transfer::Pq2020 as u32);
    }

    #[test]
    fn release_boot_if_done_reclaims_boot_upload_ring() {
        let retire = RetireWorker::<RetiredUi>::new_unstarted();
        retire.running.store(true, Ordering::Release);
        let coord = PrepCoordinator::new(false);
        coord.running.store(true, Ordering::Release);
        let mut ui = UiOutput::with_coordinator_and_retire(Arc::clone(&coord), Some(Arc::clone(&retire)));
        ui.upload_rings[Surface::Boot as usize] = Some(UploadRing::new_mock());
        assert!(ui.has_boot_resources());
        // While boot is still active, Boot resources remain resident.
        ui.release_boot_if_done_when(false);
        assert!(ui.has_boot_resources());
        assert_eq!(retire.pending_counts(), (0, 0));
        // Once boot completes, Boot resources move to `RetireWorker` off-Present
        // instead of dropping synchronously on Present.
        ui.release_boot_if_done_when(true);
        assert!(!ui.has_boot_resources());
        assert!(ui.upload_rings[Surface::Boot as usize].is_none());
        assert_eq!(retire.pending_counts(), (1, 0), "Boot upload ring must retire off-Present");
        retire.drain_once();
        assert_eq!(retire.pending_counts(), (0, 0));

        // Off-Present registry sweep prunes dropped coordinators and visits live ones cleanly.
        PREP_COORDS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(Arc::downgrade(&coord));
        reclaim_queued_boot_resources_off_present();
        drop(ui);
        drop(coord);
        reclaim_queued_boot_resources_off_present();
    }

    #[test]
    fn retire_worker_drops_fast_and_overflow_items_off_present_never_present() {
        let present_tid = std::thread::current().id();
        // Paused worker (`running = true`, no background thread yet) lets us
        // deterministically saturate all 64 fast slots AND overflow into the
        // lock-free unbounded stack before draining on a separate thread.
        let retire = RetireWorker::<RetiredUi>::new_unstarted();
        retire.running.store(true, Ordering::Release);
        let coord = PrepCoordinator::new(false);
        let mut ui = UiOutput::with_coordinator_and_retire(Arc::clone(&coord), Some(Arc::clone(&retire)));
        let (tx, rx) = std::sync::mpsc::channel();

        // Empty holds must skip the worker completely (zero slots touched).
        ui.retire_hold(Hold::empty());
        assert_eq!(retire.pending_counts(), (0, 0));

        // Push 100 holds (`64` fast ring + `36` unbounded overflow stack): ZERO
        // drops permitted on Present even far beyond fast-ring capacity!
        let ring = UploadRing::new_mock();
        let sample = [Instance::rect(0.0, 0.0, 10.0, 10.0, style::INK, 0.0)];
        assert!(ring.publish(1, &sample).is_some());
        let (_, lease) = ring.take_latest().expect("lease");
        let slot_idx = lease.slot;
        let mut lease = Some(lease);

        for i in 0..100usize {
            let mut h = Hold::empty();
            if i == RETIRE_FAST_CAP {
                h.slots[Surface::Boot as usize] = lease.take();
            }
            h.test_drop_tx = Some(tx.clone());
            ui.retire_hold(h);
        }
        assert!(lease.is_none());
        assert_eq!(
            ring.inner.states[slot_idx].load(Ordering::Acquire),
            SLOT_IN_FLIGHT,
            "overflow Hold must not drop on Present"
        );
        assert_eq!(retire.pending_counts(), (RETIRE_FAST_CAP, 100 - RETIRE_FAST_CAP));
        assert!(rx.try_recv().is_err(), "ZERO drops permitted on Present across 100 holds");

        // Teardown (`UiOutput::drop`) while fast ring AND overflow stack are
        // already saturated must ALSO retire installed resources off-Present!
        ui.upload_rings[Surface::Boot as usize] = Some(UploadRing::new_mock());
        drop(ui);
        assert_eq!(retire.pending_counts(), (RETIRE_FAST_CAP, 100 - RETIRE_FAST_CAP + 1));
        assert!(rx.try_recv().is_err(), "ZERO drops permitted on Present during saturated UiOutput::drop");

        // Drain on a separate worker thread and prove EVERY SINGLE drop ran off-Present.
        let rw = Arc::clone(&retire);
        let worker_tid = std::thread::spawn(move || {
            let tid = std::thread::current().id();
            assert!(rw.drain_once());
            tid
        })
        .join()
        .unwrap();
        assert_ne!(worker_tid, present_tid);
        assert_eq!(retire.pending_counts(), (0, 0));
        assert_eq!(ring.inner.states[slot_idx].load(Ordering::Acquire), SLOT_FREE);

        for _ in 0..100 {
            let dropped_on = rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap();
            assert_eq!(dropped_on, worker_tid);
        }

        // Verify live `RetireWorker::prestart()` drains asynchronously on its own thread.
        let live = RetireWorker::<RetiredUi>::prestart();
        assert!(live.running.load(Ordering::Acquire));
        let (ltx, lrx) = std::sync::mpsc::channel();
        for _ in 0..80 {
            let mut h = Hold::empty();
            h.test_drop_tx = Some(ltx.clone());
            live.push(RetiredUi::from_hold(h));
        }
        for _ in 0..80 {
            let dropped_on = lrx.recv_timeout(std::time::Duration::from_secs(2)).unwrap();
            assert_ne!(dropped_on, present_tid, "live larp-ui-retire must drop off-Present");
        }
        live.shutdown_and_join();
    }

    #[test]
    fn retire_hold_with_dead_worker_does_not_leak_unbounded() {
        // Simulate worker spawn failure (`running == false`): sustained legacy
        // retirements MUST release directly so memory stays bounded.
        let dead_retire = RetireWorker::<RetiredUi>::new_unstarted();
        assert!(!dead_retire.running.load(Ordering::Acquire));
        let coord = PrepCoordinator::new(false);
        let ui = UiOutput::with_coordinator_and_retire(Arc::clone(&coord), Some(Arc::clone(&dead_retire)));
        let ring = UploadRing::new_mock();
        let sample = [Instance::rect(0.0, 0.0, 10.0, 10.0, style::INK, 0.0)];

        for v in 1..=32u64 {
            assert!(ring.publish(v, &sample).is_some(), "upload ring must never exhaust on step {v}");
            let (_, lease) = ring.take_latest().expect("lease");
            let mut hold = Hold::empty();
            hold.slots[Surface::Boot as usize] = Some(lease);
            ui.retire_hold(hold);
        }
        assert_eq!(dead_retire.pending_counts(), (0, 0));
    }

    #[test]
    fn delayed_old_owner_drop_does_not_cancel_replacement_preparation() {
        let retire = RetireWorker::<RetiredUi>::new_unstarted();
        retire.running.store(true, Ordering::Release);
        let coord = PrepCoordinator::new(false);
        coord.running.store(true, Ordering::Release);
        let base = PrepSpec::for_output(DXGI_FORMAT_R8G8B8A8_UNORM, 3840, 2160);

        // Old FG presenter attaches, then a replacement FG presenter claims the
        // same shared coordinator BEFORE the old presenter is dropped (e.g. `SL_REAP`).
        let mut ui_old = UiOutput::with_coordinator_and_retire(Arc::clone(&coord), Some(Arc::clone(&retire)));
        ui_old.upload_rings[Surface::Boot as usize] = Some(UploadRing::new_mock());
        let ui_new = UiOutput::with_coordinator_and_retire(Arc::clone(&coord), Some(Arc::clone(&retire)));

        assert_eq!(coord.try_submit_nonblocking(ui_new.owner_id, base), SubmitStatus::Accepted);
        let gen_before_old_drop = coord.latest_gen.load(Ordering::Acquire);

        // Delayed destruction of the old presenter MUST NOT bump `latest_gen` or
        // cancel the replacement's pending preparation, and MUST hand its
        // resources off-Present to `larp-ui-retire`.
        drop(ui_old);
        assert_eq!(coord.latest_gen.load(Ordering::Acquire), gen_before_old_drop);
        let (g_taken, req) = coord.try_take_next().expect("replacement request must remain pending");
        assert_eq!(g_taken, gen_before_old_drop);
        assert_eq!(req, base);
        assert_eq!(retire.pending_counts(), (1, 0), "old owner resources must retire through RetireWorker");
        retire.drain_once();
        drop(ui_new);
    }

    #[test]
    fn progress_republish_wake_dispatches_and_coalesces_on_fallback_coord() {
        let _guard = crate::overlay::PROGRESS_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let coord = PrepCoordinator::new(true);
        let _ = take_progress_republish_pending();
        wake_progress_republish_nonblocking();
        wake_progress_republish_nonblocking();
        assert!(matches!(coord.poll_next_nonblocking(), Some(PrepJob::ProgressRepublish)));
        assert!(coord.poll_next_nonblocking().is_none());
        assert!(!take_progress_republish_pending());
    }

    #[test]
    fn legacy_progress_cache_current_skips_steady_state_replacement() {
        assert!(UiOutput::legacy_progress_cache_current(7, 7, true));
        assert!(!UiOutput::legacy_progress_cache_current(7, 8, true));
        assert!(!UiOutput::legacy_progress_cache_current(7, 0, true));
        assert!(!UiOutput::legacy_progress_cache_current(7, 7, false));
    }
}
