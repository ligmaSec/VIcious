//! "After Sunset" VIcious retained GPU overlay builders & surface packet hub.
//!
//! Renders the Splash/Boot card (`640x344`), Top background progress strip
//! (`420x64`), and all F9 HUD views (`Minimal 144x48`, `Graph 352x140`, and
//! `Full` Split/Slim/Pacing/Threads/Ribbon/Combined) directly into 48-byte GPU
//! `Instance` lists consumed by [`super::batch::UiOutput`].
//!
//! All layout and instance generation runs off the Present thread (or at most
//! 20 Hz on Boot change), keeping steady-state active HUD compositing to one
//! cached texture draw and hidden frames to zero GPU work.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use super::batch::{
    Face, Icon, Instance, Rect, Region, SURFACE_COUNT, Surface, Transfer, UPLOAD_CAPACITY_INSTANCES, atlas_data,
};
use super::style::{self, Rgba8};
use super::{BarAlign, BarEdge, Corner};

// ---------------------------------------------------------------------------
// Surface placement & collision-free rect resolution
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // `Corner`/`Bar` consumed by Child 2B F9 HUD.
pub(crate) enum Placement {
    Center,
    TopCenter,
    Corner(Corner),
    Bar(BarEdge, BarAlign),
}

/// Immutable retained-GPU UI packet built off-Present and uploaded on change.
#[derive(Debug, Clone)]
pub(crate) struct SurfacePacket {
    pub(crate) version: u64,
    /// Monotonic version of the non-chart chrome/numeric content; when unchanged
    /// across ticks, presenters rasterize ONLY `chart_region` (20 Hz partial damage).
    pub(crate) chrome_ver: u64,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) placement: Placement,
    pub(crate) inset_px: u32,
    pub(crate) instances: Vec<Instance>,
    pub(crate) full_region: Region,
    pub(crate) chart_region: Option<Region>,
}

static PACKET_SEQ: AtomicU64 = AtomicU64::new(1);
static PUBLISHED_VER: [AtomicU64; SURFACE_COUNT] = [const { AtomicU64::new(0) }; SURFACE_COUNT];
static PACKETS: [Mutex<Option<Arc<SurfacePacket>>>; SURFACE_COUNT] = [const { Mutex::new(None) }; SURFACE_COUNT];

pub(crate) fn next_packet_version() -> u64 {
    PACKET_SEQ.fetch_add(1, Ordering::Relaxed)
}

/// Publish an updated retained packet for `surface` (bumps `PUBLISHED_VER` with Release).
/// Allocates `Arc` outside the lock so the critical section is a single pointer swap.
pub(crate) fn publish_packet(surface: Surface, packet: SurfacePacket) {
    let idx = surface as usize;
    let ver = packet.version;
    let arc = Arc::new(packet);
    let mut guard = PACKETS[idx].lock().unwrap_or_else(|e| e.into_inner());
    *guard = Some(arc);
    PUBLISHED_VER[idx].store(ver, Ordering::Release);
}

/// Clear the retained packet for `surface` (sets `PUBLISHED_VER = 0`).
pub(crate) fn clear_packet(surface: Surface) {
    let idx = surface as usize;
    let mut guard = PACKETS[idx].lock().unwrap_or_else(|e| e.into_inner());
    *guard = None;
    PUBLISHED_VER[idx].store(0, Ordering::Release);
}

/// Single Acquire load of the latest published version for `surface` (0 if none).
#[inline]
pub(crate) fn published_version(surface: Surface) -> u64 {
    PUBLISHED_VER[surface as usize].load(Ordering::Acquire)
}

/// Non-blocking snapshot of the latest `Arc<SurfacePacket>` for `surface`.
/// Never blocks the Present thread: returns `None` on momentary writer contention
/// so Present reuses the previous cached `DEFAULT` texture for one frame.
pub(crate) fn try_snapshot_packet(surface: Surface) -> Option<Arc<SurfacePacket>> {
    PACKETS[surface as usize].try_lock().ok()?.clone()
}

/// Compute screen-space destination `Rect` for `placement` inside `(back_w, back_h)`.
pub(crate) fn place_rect(
    placement: Placement,
    w: u32,
    h: u32,
    inset: u32,
    back_w: u32,
    back_h: u32,
) -> Rect {
    let cw = w.min(back_w);
    let ch = h.min(back_h);
    let max_x = back_w.saturating_sub(cw);
    let max_y = back_h.saturating_sub(ch);
    let (x, y) = match placement {
        Placement::Center => (max_x / 2, max_y / 2),
        Placement::TopCenter => (max_x / 2, inset.min(max_y)),
        Placement::Corner(Corner::TopLeft) => (inset.min(max_x), inset.min(max_y)),
        Placement::Corner(Corner::TopRight) => (back_w.saturating_sub(cw + inset), inset.min(max_y)),
        Placement::Corner(Corner::BottomLeft) => (inset.min(max_x), back_h.saturating_sub(ch + inset)),
        Placement::Corner(Corner::BottomRight) => (
            back_w.saturating_sub(cw + inset),
            back_h.saturating_sub(ch + inset),
        ),
        Placement::Bar(edge, align) => {
            let bx = match align {
                BarAlign::Left => inset.min(max_x),
                BarAlign::Center => max_x / 2,
                BarAlign::Right => back_w.saturating_sub(cw + inset),
            };
            let by = match edge {
                BarEdge::Top => inset.min(max_y),
                BarEdge::Bottom => back_h.saturating_sub(ch + inset),
            };
            (bx, by)
        }
    };
    Rect::new(x, y, cw, ch)
}

/// True when two non-empty screen rects overlap.
#[inline]
pub(crate) fn rects_overlap(a: Rect, b: Rect) -> bool {
    !a.is_empty()
        && !b.is_empty()
        && a.x < b.x.saturating_add(b.w)
        && b.x < a.x.saturating_add(a.w)
        && a.y < b.y.saturating_add(b.h)
        && b.y < a.y.saturating_add(a.h)
}

/// Resolve a disjoint screen-space destination rect for `Surface::Progress`
/// avoiding a single optional HUD rect.
#[cfg(test)]
pub(crate) fn resolve_progress_rect(
    prog_w: u32,
    prog_h: u32,
    inset: u32,
    gap_px: u32,
    back_w: u32,
    back_h: u32,
    hud_rect: Option<Rect>,
) -> Rect {
    match hud_rect {
        Some(h) => resolve_progress_rect_avoiding(prog_w, prog_h, inset, gap_px, back_w, back_h, &[h]),
        None => resolve_progress_rect_avoiding(prog_w, prog_h, inset, gap_px, back_w, back_h, &[]),
    }
}

/// Resolve a disjoint destination rect for `Progress` avoiding every rect in
/// `avoid` (supports both retained HUD and dual-panel legacy Bar + Corner HUD
/// layouts). Returns an empty rect if no non-overlapping placement fits.
pub(crate) fn resolve_progress_rect_avoiding(
    prog_w: u32,
    prog_h: u32,
    inset: u32,
    gap_px: u32,
    back_w: u32,
    back_h: u32,
    avoid: &[Rect],
) -> Rect {
    let mut r = place_rect(Placement::TopCenter, prog_w, prog_h, inset, back_w, back_h);
    let fits_and_clear = |c: Rect| -> bool {
        !c.is_empty()
            && c.x.saturating_add(c.w) <= back_w
            && c.y.saturating_add(c.h) <= back_h
            && avoid.iter().all(|&h| h.is_empty() || !rects_overlap(c, h))
    };
    if fits_and_clear(r) {
        return r;
    }
    // 1. Directly below each colliding top-half HUD rect (or below the lowest avoided top rect).
    let mut max_top_bottom = 0u32;
    for &h in avoid {
        if !h.is_empty() && rects_overlap(r, h) {
            let below = Rect::new(r.x, h.y.saturating_add(h.h).saturating_add(gap_px), r.w, r.h);
            if fits_and_clear(below) {
                return below;
            }
        }
        if !h.is_empty() && h.y < back_h / 2 {
            max_top_bottom = max_top_bottom.max(h.y.saturating_add(h.h));
        }
    }
    if max_top_bottom > 0 {
        let below_all_top = Rect::new(r.x, max_top_bottom.saturating_add(gap_px), r.w, r.h);
        if fits_and_clear(below_all_top) {
            return below_all_top;
        }
    }
    // 2. Bottom-center, above avoided bottom HUD rects, and opposite corners.
    let bottom_center = Rect::new(r.x, back_h.saturating_sub(r.h.saturating_add(inset)), r.w, r.h);
    if fits_and_clear(bottom_center) {
        return bottom_center;
    }
    for &h in avoid {
        if !h.is_empty() {
            let above = Rect::new(r.x, h.y.saturating_sub(gap_px.saturating_add(r.h)), r.w, r.h);
            if fits_and_clear(above) {
                return above;
            }
        }
    }
    let corners = [
        place_rect(Placement::Corner(Corner::TopRight), prog_w, prog_h, inset, back_w, back_h),
        place_rect(Placement::Corner(Corner::TopLeft), prog_w, prog_h, inset, back_w, back_h),
        place_rect(Placement::Corner(Corner::BottomRight), prog_w, prog_h, inset, back_w, back_h),
        place_rect(Placement::Corner(Corner::BottomLeft), prog_w, prog_h, inset, back_w, back_h),
    ];
    for c in corners {
        if fits_and_clear(c) {
            return c;
        }
    }
    // Extreme viewport where no disjoint placement fits: omit progress rather than overlapping.
    r.w = 0;
    r.h = 0;
    r
}

/// Compute clear color `[f32; 4]` for the `Canvas` (`#110A22`) boot backdrop in
/// the swapchain's exact output transfer space.
pub(crate) fn canvas_clear_color(transfer: Transfer, ui_white_nits: f32) -> [f32; 4] {
    let lin = style::CANVAS.linear();
    match transfer {
        Transfer::LinearSdr => [lin[0], lin[1], lin[2], 1.0],
        Transfer::ScRgb => {
            let s = ui_white_nits.max(80.0) / 80.0;
            [lin[0] * s, lin[1] * s, lin[2] * s, 1.0]
        }
        Transfer::Pq2020 => {
            let nits = style::bt709_to_bt2020_nits(
                [f64::from(lin[0]), f64::from(lin[1]), f64::from(lin[2])],
                f64::from(ui_white_nits.max(80.0)),
            );
            [
                style::nits_to_pq(nits[0]) as f32,
                style::nits_to_pq(nits[1]) as f32,
                style::nits_to_pq(nits[2]) as f32,
                1.0,
            ]
        }
        Transfer::G22 => [
            lin[0].max(0.0).powf(1.0 / 2.2),
            lin[1].max(0.0).powf(1.0 / 2.2),
            lin[2].max(0.0).powf(1.0 / 2.2),
            1.0,
        ],
        Transfer::SrgbSw => [
            f32::from(style::CANVAS.0) / 255.0,
            f32::from(style::CANVAS.1) / 255.0,
            f32::from(style::CANVAS.2) / 255.0,
            1.0,
        ],
    }
}

// ---------------------------------------------------------------------------
// Shared Drawing Helper (`DrawList`)
// ---------------------------------------------------------------------------

struct DrawList {
    scale: f32,
    width_px: u32,
    height_px: u32,
    instances: Vec<Instance>,
}

impl DrawList {
    fn new(log_w: f32, log_h: f32, scale: f32) -> Self {
        let width_px = (log_w * scale).round().max(1.0) as u32;
        let height_px = (log_h * scale).round().max(1.0) as u32;
        Self {
            scale,
            width_px,
            height_px,
            instances: Vec::with_capacity(256),
        }
    }

    #[inline]
    fn px(&self, v: f32) -> f32 {
        v * self.scale
    }

    fn push(&mut self, inst: Instance) {
        if self.instances.len() < UPLOAD_CAPACITY_INSTANCES {
            self.instances.push(inst);
        }
    }

    fn rect(&mut self, x: f32, y: f32, w: f32, h: f32, color: Rgba8, radius: f32) {
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        self.push(Instance::rect(
            self.px(x),
            self.px(y),
            self.px(w),
            self.px(h),
            color,
            self.px(radius),
        ));
    }

    fn border(&mut self, x: f32, y: f32, w: f32, h: f32, color: Rgba8, radius: f32, stroke: f32) {
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        self.push(Instance::border(
            self.px(x),
            self.px(y),
            self.px(w),
            self.px(h),
            color,
            self.px(radius),
            (stroke * self.scale).max(1.0),
        ));
    }

    fn sunset(&mut self, x: f32, y: f32, w: f32, h: f32, t0: f32, t1: f32, radius: f32) {
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        self.push(Instance::sunset_bar(
            self.px(x),
            self.px(y),
            self.px(w),
            self.px(h),
            t0,
            t1,
            self.px(radius),
        ));
    }

    #[allow(dead_code)] // Consumed by Child 2B F9 HUD charts.
    fn segment(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, color: Rgba8, stroke: f32) {
        self.push(Instance::segment(
            self.px(x0),
            self.px(y0),
            self.px(x1),
            self.px(y1),
            color,
            (stroke * self.scale).max(1.0),
        ));
    }

    /// Font scale factor for desired cap height in logical units.
    /// Native Inter cap heights: Label/Value = 20*2/3 = 13.333, Figure = 25*2/3 = 16.667, Display = 63*0.5 = 31.5.
    fn face_scale(&self, face: Face, cap_log: f32) -> f32 {
        let native_cap = match face {
            Face::Label | Face::Value => 20.0 * face.factor(),
            Face::Figure => 25.0 * face.factor(),
            Face::Display => 63.0 * face.factor(),
        };
        (cap_log / native_cap) * self.scale
    }

    fn measure_log(&self, face: Face, text: &str, cap_log: f32) -> f32 {
        let s = self.face_scale(face, cap_log) / self.scale;
        atlas_data().measure(face, text, s)
    }

    /// Emit left-aligned text whose visual vertical center sits at logical `cy`.
    fn text_left(&mut self, face: Face, text: &str, x_log: f32, cy_log: f32, cap_log: f32, color: Rgba8) -> f32 {
        let sc = self.face_scale(face, cap_log);
        let x_px = self.px(x_log);
        let baseline_px = self.px(cy_log + cap_log * 0.44);
        let end_px = atlas_data().emit_text(&mut self.instances, face, text, x_px, baseline_px, sc, color);
        if self.instances.len() > UPLOAD_CAPACITY_INSTANCES {
            self.instances.truncate(UPLOAD_CAPACITY_INSTANCES);
        }
        end_px / self.scale
    }

    /// Emit right-aligned text ending at logical `right_x_log`.
    fn text_right(&mut self, face: Face, text: &str, right_x_log: f32, cy_log: f32, cap_log: f32, color: Rgba8) -> f32 {
        let w = self.measure_log(face, text, cap_log);
        let start = (right_x_log - w).max(0.0);
        self.text_left(face, text, start, cy_log, cap_log, color)
    }

    /// Emit centered text around `cx_log`.
    fn text_center(&mut self, face: Face, text: &str, cx_log: f32, cy_log: f32, cap_log: f32, color: Rgba8) {
        let w = self.measure_log(face, text, cap_log);
        let _ = self.text_left(face, text, (cx_log - w * 0.5).max(0.0), cy_log, cap_log, color);
    }

    fn brand_mark(&mut self, x_log: f32, y_log: f32, size_log: f32) {
        let (x_px, y_px, sz_px) = (self.px(x_log), self.px(y_log), self.px(size_log));
        atlas_data().emit_brand_mark(&mut self.instances, x_px, y_px, sz_px);
        if self.instances.len() > UPLOAD_CAPACITY_INSTANCES {
            self.instances.truncate(UPLOAD_CAPACITY_INSTANCES);
        }
    }

    #[allow(dead_code)] // Consumed by Phase 3 F10 category rail & notices.
    fn icon(&mut self, icon: Icon, x_log: f32, y_log: f32, size_log: f32, color: Rgba8) {
        let (x_px, y_px, sz_px) = (self.px(x_log), self.px(y_log), self.px(size_log));
        atlas_data().emit_icon(&mut self.instances, icon, x_px, y_px, sz_px, color);
        if self.instances.len() > UPLOAD_CAPACITY_INSTANCES {
            self.instances.truncate(UPLOAD_CAPACITY_INSTANCES);
        }
    }

    fn pill(&mut self, x: f32, y: f32, h: f32, text: &str, fg: Rgba8, bg: Rgba8, border: Rgba8) -> f32 {
        let cap = 10.5;
        let tw = self.measure_log(Face::Value, text, cap);
        let w = (tw + 16.0).ceil();
        let rad = (h * 0.5).min(6.0);
        self.rect(x, y, w, h, bg, rad);
        self.border(x, y, w, h, border, rad, 1.0);
        let _ = self.text_left(Face::Value, text, x + 8.0, y + h * 0.5, cap, fg);
        w
    }

    fn elide(&self, face: Face, text: &str, cap_log: f32, max_w: f32) -> String {
        if self.measure_log(face, text, cap_log) <= max_w {
            return text.to_owned();
        }
        let dots = "...";
        let dots_w = self.measure_log(face, dots, cap_log);
        if max_w <= dots_w {
            return String::new();
        }
        let mut out = String::new();
        for ch in text.chars() {
            let mut next = out.clone();
            next.push(ch);
            if self.measure_log(face, &next, cap_log) + dots_w > max_w {
                break;
            }
            out = next;
        }
        out.push_str(dots);
        out
    }

    fn finish(self, version: u64, placement: Placement, inset_px: u32) -> SurfacePacket {
        self.finish_with_chart(version, version, placement, inset_px, None)
    }

    fn finish_with_chart(
        self,
        version: u64,
        chrome_ver: u64,
        placement: Placement,
        inset_px: u32,
        chart_region: Option<Region>,
    ) -> SurfacePacket {
        let count = self.instances.len() as u32;
        let full_region = Region {
            clip: Rect::new(0, 0, self.width_px, self.height_px),
            first: 0,
            count,
            version,
        };
        SurfacePacket {
            version,
            chrome_ver,
            width: self.width_px,
            height: self.height_px,
            placement,
            inset_px,
            instances: self.instances,
            full_region,
            chart_region,
        }
    }

    #[allow(dead_code)] // Consumed by Child 2B F9 HUD partial chart clip.
    fn log_rect_to_clip(&self, x: f32, y: f32, w: f32, h: f32) -> Rect {
        let x0 = (self.px(x).floor().max(0.0) as u32).min(self.width_px);
        let y0 = (self.px(y).floor().max(0.0) as u32).min(self.height_px);
        let x1 = (self.px(x + w).ceil().max(0.0) as u32).min(self.width_px);
        let y1 = (self.px(y + h).ceil().max(0.0) as u32).min(self.height_px);
        Rect::new(x0, y0, x1.saturating_sub(x0), y1.saturating_sub(y0))
    }

    /// Emit an exact integer-pixel opaque square rect matching a scissor clip
    /// box (prevents sub-pixel transparent seams at non-integer UI scales).
    #[allow(dead_code)] // Consumed by Child 2B F9 HUD partial chart backing.
    fn rect_px(&mut self, r: Rect, color: Rgba8) {
        self.instances.push(Instance::rect(
            r.x as f32,
            r.y as f32,
            r.w as f32,
            r.h as f32,
            color,
            0.0,
        ));
    }
}

// ---------------------------------------------------------------------------
// 5.1 — Boot / Splash Card (`640x344`) & Background Progress Strip (`420x64`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub(crate) struct BootSnapshot {
    pub(crate) stage: &'static str,
    pub(crate) ready: bool,
    pub(crate) made: u64,
    pub(crate) total: u64,
    pub(crate) display_frac: f32,
    pub(crate) pipe_rate: Option<f32>,
    pub(crate) eta_secs: Option<u64>,
    pub(crate) shaders_seen: u64,
    pub(crate) shader_rate: Option<f32>,
    pub(crate) backend: &'static str,
    pub(crate) gpu_name: String,
    pub(crate) resolution: String,
    pub(crate) upscaler: Option<String>,
    pub(crate) frame_gen: Option<String>,
    pub(crate) color_mode: String,
    /// When `fade < 1.0` during dismissal, Brand §3 removes readable copy first
    /// and dims only the remaining decorative trim.
    pub(crate) fade: f32,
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

/// Build the centered `640x344` "After Sunset" Boot card packet.
pub(crate) fn build_boot_packet(snap: &BootSnapshot, back_w: u32, back_h: u32, dpi: u32, client_h: u32) -> SurfacePacket {
    const W: f32 = 640.0;
    const H: f32 = 344.0;
    let base = style::base_scale(client_h, dpi, back_h);
    let fit = ((back_w.saturating_sub(48)) as f32 / W)
        .min((back_h.saturating_sub(48)) as f32 / H)
        .max(0.5);
    let scale = base.min(fit).clamp(0.5, 3.0);

    let mut d = DrawList::new(W, H, scale);
    let fade = snap.fade.clamp(0.0, 1.0);
    let trim_a = (fade * 255.0).round() as u8;
    let show_copy = fade >= 0.98;

    // Outer Glass shell + Hairline border.
    let shell_bg = style::GLASS.with_alpha(((f32::from(style::GLASS.3)) * fade).round() as u8);
    let border_col = style::HAIRLINE.with_alpha(((f32::from(style::HAIRLINE.3)) * fade).round() as u8);
    d.rect(0.0, 0.0, W, H, shell_bg, 16.0);
    d.border(0.0, 0.0, W, H, border_col, 16.0, 1.0);

    // Header band (y=0..68): opaque Ink reading field when copy is shown.
    if show_copy {
        d.rect(12.0, 12.0, W - 24.0, 56.0, style::INK, 10.0);
        // 36-unit Split-V mark + 12-unit gap + `VIcious` cap-24 wordmark.
        d.brand_mark(24.0, 22.0, 36.0);
        let _ = d.text_left(Face::Value, "VIcious", 72.0, 40.0, 24.0, style::TEXT);
        // Right-aligned small host backend badge.
        let bw = d.measure_log(Face::Value, snap.backend, 11.0) + 16.0;
        let _ = d.pill(W - 24.0 - bw, 29.0, 22.0, snap.backend, style::DUSK, style::RAISED, style::HAIRLINE);
    }

    // 3-unit full-width sunset rule below header ending at card edge.
    if trim_a > 4 {
        d.sunset(1.0, 74.0, W - 2.0, 3.0, 0.0, 1.0, 0.0);
    }

    // Stage + 28-cap Aqua percentage + 592x8 sunset progress track at y=124.
    if show_copy {
        d.rect(20.0, 86.0, W - 40.0, 114.0, style::INK, 10.0);
        let stage_col = if snap.ready { style::LIVE } else { style::TEXT };
        let _ = d.text_left(Face::Value, snap.stage, 32.0, 104.0, 16.0, stage_col);

        // Percentage: never assert 100% before ready.
        let pct_val = if snap.ready {
            100u32
        } else {
            ((snap.display_frac.clamp(0.0, 0.99) * 100.0).floor() as u32).min(99)
        };
        let pct_str = format!("{pct_val}");
        let pct_sign_w = d.measure_log(Face::Value, "%", 13.0);
        let _ = d.text_right(Face::Value, "%", W - 32.0, 110.5, 13.0, style::DUSK);
        let _ = d.text_right(
            Face::Display,
            &pct_str,
            W - 32.0 - pct_sign_w - 3.0,
            104.0,
            28.0,
            style::AQUA,
        );
    }

    // Progress track at y=124 (592 x 8) with fixed sunset ramp + Aqua cap + Trace reflection.
    let track_x = 24.0;
    let track_y = 124.0;
    let track_w = 592.0;
    let track_h = 8.0;
    if trim_a > 4 {
        let track_col = style::RAISED.with_alpha(trim_a);
        d.rect(track_x, track_y, track_w, track_h, track_col, 4.0);
        d.border(
            track_x,
            track_y,
            track_w,
            track_h,
            style::BOUNDARY.with_alpha(trim_a / 2),
            4.0,
            1.0,
        );
        let frac = if snap.ready { 1.0 } else { snap.display_frac.clamp(0.0, 1.0) };
        let fill_w = (track_w * frac).max(if frac > 0.001 { 6.0 } else { 0.0 });
        if fill_w > 0.0 {
            d.sunset(track_x, track_y, fill_w, track_h, 0.0, frac.max(0.01), 4.0);
            // 2-unit Aqua terminal cap + short aligned Trace reflection 2 units below.
            let cap_x = (track_x + fill_w - 2.0).max(track_x);
            d.rect(cap_x, track_y, 2.0, track_h, style::AQUA.with_alpha(trim_a), 1.0);
            let refl_w = (fill_w * 0.14).clamp(12.0, 48.0).min(fill_w);
            let refl_x = (track_x + fill_w - refl_w).max(track_x);
            d.rect(refl_x, track_y + track_h + 2.0, refl_w, 2.0, style::TRACE.with_alpha(trim_a), 1.0);
        }
    }

    if show_copy {
        // Line 1 (y=156): finished / known pipelines + throughput + ETA.
        let pipe_left = if snap.total > 0 {
            format!("{} / {} pipelines", format_commas(snap.made), format_commas(snap.total))
        } else if snap.ready {
            format!("{} pipelines ready", format_commas(snap.made))
        } else {
            "Scanning pipeline cache...".to_owned()
        };
        let _ = d.text_left(Face::Value, &pipe_left, 32.0, 156.0, 12.0, style::TEXT);

        let pipe_right = if snap.ready {
            "Ready".to_owned()
        } else {
            let rate_s = snap.pipe_rate.map_or_else(|| "--/s".to_owned(), |r| format!("{r:.0}/s"));
            let eta_s = snap.eta_secs.map_or_else(|| "--".to_owned(), |s| format!("~{s} s left"));
            format!("{rate_s}   {eta_s}")
        };
        let _ = d.text_right(
            Face::Label,
            &pipe_right,
            W - 32.0,
            156.0,
            11.5,
            if snap.ready { style::LIVE } else { style::DUSK },
        );

        // Line 2 (y=180): Shaders seen + delta/s (distinct from pipelines completed/s).
        let sh_left = format!("Shaders seen: {}", format_commas(snap.shaders_seen));
        let _ = d.text_left(Face::Label, &sh_left, 32.0, 180.0, 11.5, style::DUSK);
        if !snap.ready {
            let sh_right = snap
                .shader_rate
                .map_or_else(|| "--/s".to_owned(), |r| format!("+{r:.0}/s"));
            let _ = d.text_right(Face::Label, &sh_right, W - 32.0, 180.0, 11.0, style::DUSK);
        }

        // Hardware & Pipeline pills (y=212..276) on opaque Ink container.
        d.rect(20.0, 210.0, W - 40.0, 70.0, style::INK, 10.0);
        let mut px = 32.0;
        let row1_y = 220.0;
        let pill_h = 22.0;
        let max_pill_right = W - 32.0;
        // Row 1: Output resolution + optional upscaler + optional FG + SDR/HDR.
        let mut row1: Vec<(String, Rgba8)> = vec![(snap.resolution.clone(), style::TEXT)];
        if let Some(up) = &snap.upscaler {
            row1.push((up.clone(), style::AQUA));
        }
        if let Some(fg) = &snap.frame_gen {
            row1.push((fg.clone(), style::LIVE));
        }
        row1.push((
            snap.color_mode.clone(),
            if snap.color_mode.starts_with("HDR") { style::RESET } else { style::DUSK },
        ));
        for (label, fg) in row1 {
            let est = d.measure_log(Face::Value, &label, 10.5) + 16.0;
            if px + est <= max_pill_right {
                let used = d.pill(px, row1_y, pill_h, &label, fg, style::RAISED, style::HAIRLINE);
                px += used + 8.0;
            }
        }
        // Row 2: GPU adapter pill (elided last if very long).
        if !snap.gpu_name.is_empty() {
            let gpu_fit = d.elide(Face::Value, &snap.gpu_name, 10.5, W - 80.0);
            let _ = d.pill(32.0, 248.0, pill_h, &gpu_fit, style::DUSK, style::RAISED, style::HAIRLINE);
        }

        // Bottom strip (y=292..332): Ready prompt or F10 / F9 quiet hints.
        d.rect(20.0, 290.0, W - 40.0, 38.0, style::INK, 10.0);
        if snap.ready {
            d.text_center(Face::Value, "Press any button to continue", W * 0.5, 309.0, 14.0, style::AQUA);
        } else {
            let mut hx = 32.0;
            let k1 = d.pill(hx, 298.0, 22.0, "F10", style::TEXT, style::RAISED, style::BOUNDARY);
            hx += k1 + 8.0;
            hx = d.text_left(Face::Label, "Settings", hx, 309.0, 12.0, style::DUSK) + 20.0;
            let k2 = d.pill(hx, 298.0, 22.0, "F9", style::TEXT, style::RAISED, style::BOUNDARY);
            hx += k2 + 8.0;
            let _ = d.text_left(Face::Label, "HUD", hx, 309.0, 12.0, style::DUSK);
        }
    }

    d.finish(next_packet_version(), Placement::Center, 0)
}

/// Shared pipeline-compilation stage label used by both the Splash/Boot card
/// and the Top Progress Strip (design §5.1).
pub(crate) fn compiling_stage_label(made: u64, total: u64) -> &'static str {
    if total == 0 {
        "Preparing graphics"
    } else if made >= total {
        "Finishing"
    } else {
        "Building pipelines"
    }
}

/// Resolve Top Progress Strip stage label and clamped fill fraction (`< 1.0`
/// while still finishing inside the 3-second quiet gate; `0.0` when total is unknown).
pub(crate) fn progress_stage_and_frac(made: u64, total: u64) -> (&'static str, f32) {
    let stage = compiling_stage_label(made, total);
    let frac = if total == 0 {
        0.0
    } else if made >= total {
        0.99
    } else {
        (made as f64 / total as f64).clamp(0.0, 0.99) as f32
    };
    (stage, frac)
}

/// Build the top-center `420x64` "After Sunset" background pipeline progress strip.
pub(crate) fn build_progress_packet(
    made: u64,
    total: u64,
    back_w: u32,
    back_h: u32,
    dpi: u32,
    client_h: u32,
) -> SurfacePacket {
    const W: f32 = 420.0;
    const H: f32 = 64.0;
    let base = style::base_scale(client_h, dpi, back_h);
    let fit = ((back_w.saturating_sub(48)) as f32 / W).min(2.5).max(0.5);
    let scale = base.min(fit).clamp(0.5, 2.5);
    let inset_px = (style::SAFE_MARGIN * scale).round() as u32;

    let mut d = DrawList::new(W, H, scale);
    d.rect(0.0, 0.0, W, H, style::GLASS, 12.0);
    d.border(0.0, 0.0, W, H, style::HAIRLINE, 12.0, 1.0);
    // Opaque Ink reading field.
    d.rect(8.0, 8.0, W - 16.0, H - 16.0, style::INK, 8.0);
    // Short 48-unit top accent rule.
    d.sunset(16.0, 8.0, 48.0, 2.0, 0.0, 1.0, 1.0);

    let (stage, frac) = progress_stage_and_frac(made, total);
    let _ = d.text_left(Face::Value, stage, 16.0, 25.0, 12.0, style::TEXT);
    let count = if total == 0 {
        "--".to_owned()
    } else {
        format!("{} / {}", format_commas(made), format_commas(total.max(made)))
    };
    let _ = d.text_right(Face::Value, &count, W - 16.0, 25.0, 12.0, style::AQUA);

    let tx = 16.0;
    let ty = 42.0;
    let tw = W - 32.0;
    d.rect(tx, ty, tw, 6.0, style::RAISED, 3.0);
    let fw = (tw * frac).max(if frac > 0.001 { 4.0 } else { 0.0 });
    if fw > 0.0 {
        d.sunset(tx, ty, fw, 6.0, 0.0, frac.max(0.01), 3.0);
        d.rect((tx + fw - 2.0).max(tx), ty, 2.0, 6.0, style::AQUA, 1.0);
    }

    d.finish(next_packet_version(), Placement::TopCenter, inset_px)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boot_and_progress_produce_valid_bounded_packets() {
        let boot = BootSnapshot {
            stage: "Building pipelines",
            ready: false,
            made: 840,
            total: 1200,
            display_frac: 0.70,
            pipe_rate: Some(42.0),
            eta_secs: Some(9),
            shaders_seen: 4120,
            shader_rate: Some(180.0),
            backend: "Proton",
            gpu_name: "NVIDIA GeForce RTX 5090".into(),
            resolution: "3840x2160".into(),
            upscaler: Some("DLSS".into()),
            frame_gen: None,
            color_mode: "HDR10 PQ".into(),
            fade: 1.0,
        };
        let bp = build_boot_packet(&boot, 3840, 2160, 96, 2160);
        assert_eq!((bp.width, bp.height), (1280, 688));
        assert!(!bp.instances.is_empty() && bp.instances.len() <= UPLOAD_CAPACITY_INSTANCES);

        let pp = build_progress_packet(35, 120, 3840, 2160, 96, 2160);
        assert_eq!((pp.width, pp.height), (840, 128));
        assert_eq!(pp.placement, Placement::TopCenter);
        assert!(!pp.instances.is_empty() && pp.instances.len() <= UPLOAD_CAPACITY_INSTANCES);

        // Zero-of-zero initial state must not produce a full bar or panic.
        let pp0 = build_progress_packet(0, 0, 1920, 1080, 96, 1080);
        assert_eq!((pp0.width, pp0.height), (420, 64));
        assert!(!pp0.instances.is_empty());

        // Stage semantics match design §5.1 / boot.rs and never assert 100% before ready.
        assert_eq!(progress_stage_and_frac(0, 0), ("Preparing graphics", 0.0));
        let (mid_stage, mid_frac) = progress_stage_and_frac(35, 120);
        assert_eq!(mid_stage, "Building pipelines");
        assert!(mid_frac > 0.25 && mid_frac < 0.35);
        assert_eq!(progress_stage_and_frac(120, 120), ("Finishing", 0.99));
    }

    #[test]
    fn progress_rect_avoids_single_and_dual_hud_overlap() {
        let hud = place_rect(Placement::Bar(BarEdge::Top, BarAlign::Center), 288, 96, 48, 3840, 2160);
        let prog = resolve_progress_rect(840, 128, 48, 24, 3840, 2160, Some(hud));
        assert!(!rects_overlap(hud, prog), "hud={hud:?} prog={prog:?}");
        assert_eq!(prog.y, hud.y + hud.h + 24);

        let tall_hud = Rect::new(200, 100, 400, 380);
        let prog2 = resolve_progress_rect(420, 64, 24, 12, 800, 500, Some(tall_hud));
        assert!(!rects_overlap(tall_hud, prog2), "tall_hud={tall_hud:?} prog2={prog2:?}");

        // Dual legacy Bar + Corner layout.
        let bar = Rect::new(0, 0, 1920, 48);
        let corner = Rect::new(12, 56, 360, 260);
        let prog3 = resolve_progress_rect_avoiding(420, 64, 24, 12, 1920, 1080, &[bar, corner]);
        assert!(!prog3.is_empty());
        assert!(!rects_overlap(bar, prog3));
        assert!(!rects_overlap(corner, prog3));

        // Extreme tiny viewport where HUD covers everything -> omit cleanly.
        let full = Rect::new(0, 0, 420, 64);
        let omitted = resolve_progress_rect_avoiding(420, 64, 8, 8, 420, 64, &[full]);
        assert!(omitted.is_empty());
    }

    #[test]
    fn canvas_clear_matches_pq10_vector_at_203_nits() {
        let pq = canvas_clear_color(Transfer::Pq2020, 203.0);
        assert_eq!((pq[0] * 1023.0).round() as u32, 156);
        assert_eq!((pq[1] * 1023.0).round() as u32, 134);
        assert_eq!((pq[2] * 1023.0).round() as u32, 218);
    }
}
