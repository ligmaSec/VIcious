//! Panels of text the layer draws over the frame it presents: the settings
//! menu (`larp_hle::settings`) in the middle, the performance HUD bar
//! ([`perf`]) along the top or bottom edge, the performance telemetry card in
//! any corner, and the pipelines' progress (`crate::pipeline`) at the top.
//! Drawn on the host side, at the output size, after the title's frame is
//! copied into the swap chain's buffer.
//!
//! A panel is drawn into pixels on the processor once per
//! change of its content, into an upload buffer of its own, and each
//! present while it shows copies that buffer into the back buffer
//! (`CopyTextureRegion`) or blends a translucent HUD background, on either path a picture reaches the swap chain
//! by (`Host::present`, and frame generation's own presents). With none
//! shown, the present reads one flag and nothing else is done; nothing runs
//! on the recording threads.

mod blend;
pub mod boot;
mod font;
pub mod perf;

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};

/// Which corner of the output the performance telemetry card sits in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Corner {
    TopLeft = 0,
    TopRight = 1,
    BottomLeft = 2,
    BottomRight = 3,
}

/// Which horizontal edge of the output the single-row performance bar sits on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum BarEdge {
    Top = 0,
    Bottom = 1,
}

/// Horizontal alignment of the content-hugging single-row performance bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum BarAlign {
    Left = 0,
    Center = 1,
    Right = 2,
}

/// Direction to move the corner card or bar (F9 + arrow keys).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Left,
    Up,
    Right,
    Down,
}

impl Corner {
    fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::TopRight,
            2 => Self::BottomLeft,
            3 => Self::BottomRight,
            _ => Self::TopLeft,
        }
    }

    /// Moves toward a neighbouring corner without looping; pressing a direction
    /// toward an edge the panel is already on leaves it unchanged.
    pub fn step(self, dir: Direction) -> Self {
        match (self, dir) {
            (Self::TopRight, Direction::Left) | (Self::BottomLeft, Direction::Up) => Self::TopLeft,
            (Self::TopLeft, Direction::Right) | (Self::BottomRight, Direction::Up) => Self::TopRight,
            (Self::TopLeft, Direction::Down) | (Self::BottomRight, Direction::Left) => Self::BottomLeft,
            (Self::TopRight, Direction::Down) | (Self::BottomLeft, Direction::Right) => Self::BottomRight,
            _ => self,
        }
    }
}

impl BarEdge {
    fn from_u8(v: u8) -> Self {
        if v == 1 { Self::Bottom } else { Self::Top }
    }

    /// Moves the horizontal bar between Top and Bottom without looping;
    /// Left/Right are no-ops.
    pub fn step(self, dir: Direction) -> Self {
        match (self, dir) {
            (Self::Bottom, Direction::Up) => Self::Top,
            (Self::Top, Direction::Down) => Self::Bottom,
            _ => self,
        }
    }
}

impl BarAlign {
    fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Center,
            2 => Self::Right,
            _ => Self::Left,
        }
    }

    /// Moves horizontal bar alignment across Left <-> Center <-> Right without looping.
    pub fn step(self, dir: Direction) -> Self {
        match (self, dir) {
            (Self::Center, Direction::Left) => Self::Left,
            (Self::Right, Direction::Left) => Self::Center,
            (Self::Left, Direction::Right) => Self::Center,
            (Self::Center, Direction::Right) => Self::Right,
            _ => self,
        }
    }
}

/// The colour of a span of text (Event Horizon OLED palette).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Heading,
    Text,
    Dim,
    /// A value as it stands (soft Event Horizon ruby).
    Value,
    /// A value fixed elsewhere or warning (amber).
    Fixed,
    /// "Takes effect at once" / healthy / frame-gen (emerald).
    Now,
    /// "Takes effect at reset" / pipeline accent (cosmic violet).
    Later,
    /// A colour of its own (memory pools, cyan bus throughput, ruby spikes).
    Rgb([u8; 3]),
}

/// One visual token inside a proportional single-row [`Band::HudBar`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HudToken {
    /// Mini Event Horizon eclipse emblem.
    Emblem,
    /// Vertically centered subtle dot separator between subsystems within a group.
    Dot { gap_before: u16 },
    /// Monospace text token with `gap_before` logical pixels before it.
    Text { text: String, tone: Tone, gap_before: u16 },
    /// Compact framed pill badge (e.g. `XSX`, `SAM`, `No ReBAR`).
    Pill { text: String, fg: [u8; 3], bg: [u8; 3], border: [u8; 3], gap_before: u16 },
    /// Inline fixed-width frametime micro-graph with optional dashed reference hairline.
    Spark {
        bars: Vec<(u8, Tone)>,
        slots: u16,
        ref_line: Option<u8>,
        gap_before: u16,
    },
}

/// A logical group of tightly spaced tokens separated from neighbouring
/// groups by a symmetric hairline vertical divider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HudGroup {
    pub tokens: Vec<HudToken>,
}

/// Compact pill badge drawn at the right side of an F10 [`Band::MenuRow`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Badge {
    pub text: &'static str,
    pub fg: [u8; 3],
    pub bg: [u8; 3],
    pub border: [u8; 3],
}

/// What a row is, which sets its height and its background.
#[derive(Debug, Clone, PartialEq)]
pub enum Band {
    Plain,
    /// The panel's title row (draws mini Event Horizon emblem and active tab pill).
    Title,
    /// The row the cursor is on (ruby tint + ruby left accent rail).
    Selected,
    /// F10 settings list row with optional modified dot, pill badge, and scroll rail.
    MenuRow {
        selected: bool,
        modified: bool,
        /// `None`: no scroll bar; `Some(false)`: dim track; `Some(true)`: ruby thumb.
        scroll_thumb: Option<bool>,
        badge: Option<Badge>,
    },
    /// Framed dark-obsidian inspector box row in the F10 menu.
    Inspector { top: bool, bottom: bool },
    /// Bottom keycap/build-stamp footer band in the F10 menu.
    Footer,
    /// A thin row with a line across.
    Rule,
    /// A bar graph across the row, oldest bar first, the newest against
    /// the right margin: each bar's height (255 the row's) and colour.
    /// Its spans are not drawn.
    Bars(Vec<(u8, Tone)>),
    /// Frametime bar graph with a subtle dashed reference hairline (e.g. 16.6ms).
    Graph {
        bars: Vec<(u8, Tone)>,
        /// Reference line height in `0..=255` from the baseline (None = hidden).
        ref_line: Option<u8>,
        ref_label: Option<&'static str>,
    },
    /// A row of two lines' height whose first span is drawn at twice the
    /// size (each of its characters takes two columns); the other spans
    /// stand on its baseline. Optional top-right sub-span sits at the last span
    /// when `sub_right` is true.
    Head,
    /// A thin bar across the row, `thick` pixels high before scaling.
    Meter { parts: Vec<(u16, [u8; 3])>, mark: Option<u16>, thick: u8 },
    /// Stacked meter bar with both an amber target tick and a white budget mark.
    DualMeter {
        parts: Vec<(u16, [u8; 3])>,
        target: Option<u16>,
        budget: Option<u16>,
        thick: u8,
    },
    /// Compact 2-column colour-swatched VRAM pool breakdown row.
    PoolRow {
        left: (&'static str, String, [u8; 3]),
        right: Option<(&'static str, String, [u8; 3])>,
    },
    /// Equal-height groups of rows, separated by two grid cells.
    Columns(Vec<Panel>),
    /// CPU/GPU busy fraction between the label and the right-aligned time.
    Load { fraction: u8, tone: Tone, history: Vec<u8> },
    /// Proportional single-row Event Horizon horizontal HUD bar.
    HudBar {
        groups: Vec<HudGroup>,
        right: Vec<HudToken>,
    },
}

/// Text at a column of the panel's grid.
#[derive(Debug, Clone, PartialEq)]
pub struct Span {
    pub column: u16,
    pub text: String,
    pub tone: Tone,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub band: Band,
    pub spans: Vec<Span>,
}

/// A panel: rows of spans on a grid `columns` characters wide (what is
/// past the edge is cut).
#[derive(Debug, Clone, PartialEq)]
pub struct Panel {
    pub columns: u16,
    pub rows: Vec<Row>,
}

/// A place a panel is drawn at, each with a panel of its own: the middle
/// of the output (the menu's, [`show`]), any corner ([`show_in_corner`]),
/// the middle of the top (pipelines' progress, [`show_at_top`]), and the
/// single-row horizontal HUD/specs bar along the top or bottom edge ([`show_bar`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    Middle = 0,
    Corner = 1,
    Top = 2,
    Bar = 3,
}

const PLACES: [Place; 4] = [Place::Middle, Place::Corner, Place::Top, Place::Bar];

/// A place's panel: whether it shows, and the panel with its number (one
/// more at each show, over all places).
struct Slot {
    shown: AtomicBool,
    panel: Mutex<Option<(u64, Panel)>>,
}

static SLOTS: [Slot; 4] = [const { Slot { shown: AtomicBool::new(false), panel: Mutex::new(None) } }; 4];
/// Which corner `Place::Corner` is drawn in (default: top left).
static CORNER: AtomicU8 = AtomicU8::new(Corner::TopLeft as u8);
/// Which edge `Place::Bar` is drawn on (default: top).
static BAR_EDGE: AtomicU8 = AtomicU8::new(BarEdge::Top as u8);
/// Horizontal alignment of `Place::Bar` in every mode (default: centre).
static BAR_ALIGN: AtomicU8 = AtomicU8::new(BarAlign::Center as u8);
/// User scale multiplier for performance overlays in eighths (8 = 1.0x, range 4..=16 = 0.5x..=2.0x).
static USER_SCALE_EIGHTHS: AtomicU32 = AtomicU32::new(8);
/// Last rendered pixel height of `Place::Bar` (0 while hidden), so corner
/// cards never overlap the bar.
static BAR_PIXEL_H: AtomicU32 = AtomicU32::new(0);
/// Whether any panel shows: the one thing the present reads while none does.
static SHOWN: AtomicBool = AtomicBool::new(false);
/// Held while a place's flag and [`SHOWN`] change together, so that one
/// place hiding does not clear [`SHOWN`] while the other is being shown.
static CHANGING: Mutex<()> = Mutex::new(());
static NUMBER: AtomicU64 = AtomicU64::new(0);

fn put(place: Place, panel: Panel) {
    let slot = &SLOTS[place as usize];
    let number = NUMBER.fetch_add(1, Ordering::Relaxed) + 1;
    *slot.panel.lock().unwrap_or_else(|e| e.into_inner()) = Some((number, panel));
    let _changing = CHANGING.lock().unwrap_or_else(|e| e.into_inner());
    slot.shown.store(true, Ordering::Release);
    SHOWN.store(true, Ordering::Release);
}

fn take_away(place: Place) {
    let _changing = CHANGING.lock().unwrap_or_else(|e| e.into_inner());
    SLOTS[place as usize].shown.store(false, Ordering::Release);
    if place == Place::Bar {
        BAR_PIXEL_H.store(0, Ordering::Release);
    }
    SHOWN.store(SLOTS.iter().any(|s| s.shown.load(Ordering::Acquire)), Ordering::Release);
}

/// Shows `panel` in the middle from the next present on, in place of the
/// one shown there.
pub fn show(panel: Panel) {
    put(Place::Middle, panel);
}

/// Shows no panel in the middle from the next present on.
pub fn hide() {
    take_away(Place::Middle);
}

/// Shows `panel` in the active corner from the next present on.
pub(crate) fn show_in_corner(panel: Panel) {
    put(Place::Corner, panel);
}

/// Shows no panel in the corner from the next present on.
pub(crate) fn hide_corner() {
    take_away(Place::Corner);
}

/// Shows `panel` as the single-row top/bottom HUD bar from the next present on.
pub(crate) fn show_bar(panel: Panel) {
    put(Place::Bar, panel);
}

/// Hides the single-row HUD bar from the next present on.
pub(crate) fn hide_bar() {
    take_away(Place::Bar);
}

/// The corner `Place::Corner` currently sits in.
pub(crate) fn corner() -> Corner {
    Corner::from_u8(CORNER.load(Ordering::Relaxed))
}

/// Moves `Place::Corner` to `corner` from the next present on (no redraw needed).
pub(crate) fn set_corner(corner: Corner) {
    CORNER.store(corner as u8, Ordering::Relaxed);
}

/// The horizontal edge `Place::Bar` currently sits on.
pub(crate) fn bar_edge() -> BarEdge {
    BarEdge::from_u8(BAR_EDGE.load(Ordering::Relaxed))
}

/// Moves `Place::Bar` to `edge` from the next present on.
pub(crate) fn set_bar_edge(edge: BarEdge) {
    BAR_EDGE.store(edge as u8, Ordering::Relaxed);
}

/// The horizontal alignment `Place::Bar` uses in Bar-only mode.
pub(crate) fn bar_align() -> BarAlign {
    BarAlign::from_u8(BAR_ALIGN.load(Ordering::Relaxed))
}

/// Sets `Place::Bar` horizontal alignment from the next present on.
pub(crate) fn set_bar_align(align: BarAlign) {
    BAR_ALIGN.store(align as u8, Ordering::Relaxed);
}

const SCALE_MIN_EIGHTHS: u32 = 4;
const SCALE_DEFAULT_EIGHTHS: u32 = 8;
const SCALE_MAX_EIGHTHS: u32 = 16;

/// Current user scale multiplier in eighths (`8` = `1.0x`, `4` = `0.5x`, `16` = `2.0x`).
pub(crate) fn user_scale_eighths() -> u32 {
    USER_SCALE_EIGHTHS.load(Ordering::Relaxed).clamp(SCALE_MIN_EIGHTHS, SCALE_MAX_EIGHTHS)
}

/// Sets the user scale multiplier in eighths (clamped to `4..=16`).
pub(crate) fn set_user_scale_eighths(eighths: u32) {
    USER_SCALE_EIGHTHS.store(eighths.clamp(SCALE_MIN_EIGHTHS, SCALE_MAX_EIGHTHS), Ordering::Relaxed);
}

/// Steps the user scale up (`+1`) or down (`-1`) by `12.5%` (`1/8`), returning the new value.
pub(crate) fn step_user_scale(delta: i32) -> u32 {
    let cur = user_scale_eighths() as i32;
    let next = (cur + delta).clamp(SCALE_MIN_EIGHTHS as i32, SCALE_MAX_EIGHTHS as i32) as u32;
    USER_SCALE_EIGHTHS.store(next, Ordering::Relaxed);
    next
}

/// Resets the user scale multiplier back to `1.0x`.
pub(crate) fn reset_user_scale() {
    USER_SCALE_EIGHTHS.store(SCALE_DEFAULT_EIGHTHS, Ordering::Relaxed);
}

/// Shows `panel` in the middle of the top from the next present on, in
/// place of the one shown there.
pub(crate) fn show_at_top(panel: Panel) {
    put(Place::Top, panel);
}

/// Shows no panel at the top from the next present on.
pub(crate) fn hide_top() {
    take_away(Place::Top);
}

/// Whether a panel is to be drawn.
pub(crate) fn shown() -> bool {
    SHOWN.load(Ordering::Acquire)
}

/// A cell of the grid before scaling: the smoothed glyph (10 x 18) and a
/// pixel of space on either side and below it.
const CELL_W: u32 = 12;
const GLYPH_H: u32 = 18;
/// Rows' heights before scaling, and the panel's margin.
const ROW_H: u32 = 26;
const TITLE_H: u32 = 38;
const RULE_H: u32 = 10;
const HUD_BAR_H: u32 = 36;
const MARGIN: u32 = 20;

/// How a panel is drawn: the scale of its pixels, and its spacing before
/// scaling.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Look {
    /// Pixels of the picture for one before scaling; need not be whole.
    scale: f32,
    /// Around the rows, and between the panel's sides and its text.
    margin: u32,
    /// A plain row's height.
    row: u32,
    /// A hairline border around the panel.
    border: bool,
    /// Draw the 2px ruby->violet Event Horizon gradient rail along the top
    /// (`Some(true)`) or bottom (`Some(false)`).
    accent_rail_top: Option<bool>,
    /// Draw the mini Event Horizon eclipse emblem in `Band::Title`.
    title_emblem: bool,
    /// Override logical panel width (used for full-width single-row `HudBar`).
    fixed_width: Option<u32>,
}

impl Look {
    /// The settings menu's, at a whole scale.
    fn menu(scale: u32) -> Look {
        Look {
            scale: scale as f32,
            margin: MARGIN,
            row: ROW_H,
            border: true,
            accent_rail_top: Some(true),
            title_emblem: true,
            fixed_width: None,
        }
    }

    /// The corner telemetry card's: tighter margins, subtle obsidian border
    /// and signature ruby->violet top rail.
    fn corner(scale: f32) -> Look {
        Look {
            scale,
            margin: 12,
            row: 22,
            border: true,
            accent_rail_top: Some(true),
            title_emblem: false,
            fixed_width: None,
        }
    }

    /// The single-row horizontal HUD/specs bar's look (content-hugging width).
    fn bar(scale: f32, top_rail: bool) -> Look {
        Look {
            scale,
            margin: 12,
            row: HUD_BAR_H,
            border: true,
            accent_rail_top: Some(top_rail),
            title_emblem: false,
            fixed_width: None,
        }
    }

    /// A length before scaling, in the picture's pixels.
    fn px(&self, v: u32) -> u32 {
        (v as f32 * self.scale).round() as u32
    }
}

// Event Horizon OLED palette (matches `docs/assets/banner.svg` & `overlay/boot.rs`).
const BACKGROUND: [u8; 3] = [5, 5, 8];
const BORDER: [u8; 3] = [38, 20, 27];
const TITLE_BAND: [u8; 3] = [12, 9, 13];
const SELECTED_BAND: [u8; 3] = [28, 12, 18];
const SELECTED_RAIL: [u8; 3] = [239, 68, 68];
const INSPECTOR_BG: [u8; 3] = [12, 10, 14];
const INSPECTOR_BORDER: [u8; 3] = [34, 22, 28];
const FOOTER_BG: [u8; 3] = [9, 7, 10];
const RULE: [u8; 3] = [33, 23, 30];
const GRAPH_BG: [u8; 3] = [10, 10, 15];
const GRAPH_REF: [u8; 3] = [165, 62, 74];
const DIVIDER: [u8; 3] = [52, 36, 46];
const DOT_SEP: [u8; 3] = [96, 86, 98];
const SCROLL_TRACK: [u8; 3] = [22, 20, 26];
const SCROLL_THUMB: [u8; 3] = [220, 56, 62];
const TAB_ACTIVE_BG: [u8; 3] = [26, 12, 18];
const TAB_ACTIVE_BORDER: [u8; 3] = [89, 28, 37];
const MARK: [u8; 3] = [250, 250, 250];
const TARGET_MARK: [u8; 3] = [251, 191, 36];

fn tone(tone: Tone) -> [u8; 3] {
    match tone {
        Tone::Heading => [250, 250, 250],
        Tone::Text => [216, 216, 224],
        Tone::Dim => [124, 124, 136],
        Tone::Value => [252, 165, 165],
        Tone::Fixed => [251, 191, 36],
        Tone::Now => [74, 222, 128],
        Tone::Later => [216, 180, 254],
        Tone::Rgb(colour) => colour,
    }
}

/// Evaluates the signature `mythical - larp` ruby->violet top hairline gradient
/// at normalized horizontal coordinate `u` in `0.0..=1.0`.
fn rail_gradient(u: f32) -> [u8; 3] {
    let stops: [(f32, [f32; 3]); 4] = [
        (0.00, [153.0, 27.0, 27.0]),
        (0.26, [239.0, 68.0, 68.0]),
        (0.68, [220.0, 38.0, 38.0]),
        (1.00, [168.0, 85.0, 247.0]),
    ];
    let u = u.clamp(0.0, 1.0);
    for pair in stops.windows(2) {
        let ((t0, c0), (t1, c1)) = (pair[0], pair[1]);
        if u <= t1 {
            let f = if t1 > t0 { (u - t0) / (t1 - t0) } else { 0.0 };
            return [
                (c0[0] + (c1[0] - c0[0]) * f).round() as u8,
                (c0[1] + (c1[1] - c0[1]) * f).round() as u8,
                (c0[2] + (c1[2] - c0[2]) * f).round() as u8,
            ];
        }
    }
    [168, 85, 247]
}

/// Draws the mini Event Horizon eclipse emblem (ruby crescent + silver rim on
/// pure black disc) centered at `(cx, cy)` with pixel diameter `diam`.
fn draw_emblem(pixels: &mut [[u8; 3]], width: u32, height: u32, cx: f32, cy: f32, diam: f32) {
    if diam < 4.0 {
        return;
    }
    const RUBY_OUT: (f32, f32, f32) = (80.406_18, 79.775_055, 51.0);
    const RUBY_IN1: (f32, f32, f32) = (69.179_924, 80.554_84, 55.0);
    const RUBY_IN2: (f32, f32, f32) = (74.025_67, 86.602_07, 50.0);
    const SILV_OUT: (f32, f32, f32) = (79.461_54, 80.307_69, 50.0);
    const SILV_IN: (f32, f32, f32) = (75.179_16, 84.037_5, 47.0);

    let svg_per_px = 114.0 / diam;
    let aa = svg_per_px * 0.9;
    let half = (diam * 0.54).ceil() as i32;
    let x0 = ((cx as i32) - half).max(0) as u32;
    let x1 = ((cx as i32) + half).min(width as i32) as u32;
    let y0 = ((cy as i32) - half).max(0) as u32;
    let y1 = ((cy as i32) + half).min(height as i32) as u32;

    let sd = |px: f32, py: f32, c: (f32, f32, f32)| (px - c.0).hypot(py - c.1) - c.2;
    let smooth = |a: f32, b: f32, x: f32| {
        let t = ((x - a) / (b - a)).clamp(0.0, 1.0);
        t * t * (3.0 - 2.0 * t)
    };
    let blend = |dst: [u8; 3], src: [u8; 3], a: f32| -> [u8; 3] {
        [
            (f32::from(dst[0]) + (f32::from(src[0]) - f32::from(dst[0])) * a).round() as u8,
            (f32::from(dst[1]) + (f32::from(src[1]) - f32::from(dst[1])) * a).round() as u8,
            (f32::from(dst[2]) + (f32::from(src[2]) - f32::from(dst[2])) * a).round() as u8,
        ]
    };

    for y in y0..y1 {
        let sy = 80.0 + ((y as f32 + 0.5) - cy) * svg_per_px;
        let row = (y * width) as usize;
        for x in x0..x1 {
            let sx = 80.0 + ((x as f32 + 0.5) - cx) * svg_per_px;
            let mut col = pixels[row + x as usize];
            let d_disc = (sx - 80.0).hypot(sy - 80.0) - 52.0;
            let cov_disc = 1.0 - smooth(-aa, aa, d_disc);
            if cov_disc > 0.0 {
                col = blend(col, [0, 0, 0], cov_disc);
            }
            let d_ruby = sd(sx, sy, RUBY_OUT).max(-(sd(sx, sy, RUBY_IN1).max(sd(sx, sy, RUBY_IN2))));
            let cov_ruby = 1.0 - smooth(-aa, aa, d_ruby);
            if cov_ruby > 0.0 {
                col = blend(col, [239, 68, 68], cov_ruby);
            }
            let d_silv = sd(sx, sy, SILV_IN).max(-sd(sx, sy, SILV_OUT));
            let cov_silv = 1.0 - smooth(-aa, aa, d_silv);
            if cov_silv > 0.0 {
                col = blend(col, [250, 250, 250], cov_silv);
            }
            pixels[row + x as usize] = col;
        }
    }
}

fn hud_token_width(tok: &HudToken) -> u32 {
    match tok {
        HudToken::Emblem => 22,
        HudToken::Dot { gap_before } => u32::from(*gap_before) + 3,
        HudToken::Text { text, gap_before, .. } => u32::from(*gap_before) + text.chars().count() as u32 * CELL_W,
        HudToken::Pill { text, gap_before, .. } => u32::from(*gap_before) + text.chars().count() as u32 * CELL_W + 14,
        HudToken::Spark { slots, gap_before, .. } => {
            u32::from(*gap_before) + (u32::from((*slots).clamp(16, 48)) * 3 + 5)
        }
    }
}

const HUD_GROUP_DIV_PAD: u32 = 13;

/// Natural logical width of a `Band::HudBar` row (including left/right margins).
pub(crate) fn hud_bar_natural_width(groups: &[HudGroup], right: &[HudToken]) -> u32 {
    let mut w = 2 * 12; // left + right margin
    for (gi, g) in groups.iter().enumerate() {
        if gi > 0 {
            w += 2 * HUD_GROUP_DIV_PAD + 1;
        }
        for tok in &g.tokens {
            w += hud_token_width(tok);
        }
    }
    if !right.is_empty() {
        w += 2 * HUD_GROUP_DIV_PAD + 1;
        for tok in right {
            w += hud_token_width(tok);
        }
    }
    w
}

fn row_height(band: &Band, look: &Look) -> u32 {
    match band {
        Band::Columns(parts) => parts.iter().map(|p| p.rows.iter().map(|r| row_height(&r.band,look)).sum()).max().unwrap_or(0),
        Band::Load { .. } => look.row,
        Band::Title => TITLE_H,
        Band::Rule => RULE_H,
        Band::Graph { .. } => 3 * look.row,
        Band::Bars(_) | Band::Head => 2 * look.row,
        Band::Meter { thick, .. } | Band::DualMeter { thick, .. } => u32::from(*thick) + 5,
        Band::HudBar { .. } => HUD_BAR_H,
        Band::Footer => look.row + 4,
        Band::PoolRow { .. } => look.row.saturating_sub(2).max(18),
        Band::Plain | Band::Selected | Band::MenuRow { .. } | Band::Inspector { .. } => look.row,
    }
}

/// Where the first row starts before scaling.
fn top(panel: &Panel, look: &Look) -> u32 {
    let rail = u32::from(look.accent_rail_top == Some(true)) * 2;
    match panel.rows.first().map(|r| &r.band) {
        Some(Band::Title | Band::HudBar { .. }) => u32::from(look.border).max(rail),
        _ => look.margin + rail,
    }
}

/// Bottom padding after the last row before scaling.
fn bottom(panel: &Panel, look: &Look) -> u32 {
    let rail = u32::from(look.accent_rail_top == Some(false)) * 2;
    match panel.rows.last().map(|r| &r.band) {
        Some(Band::Footer | Band::HudBar { .. }) => u32::from(look.border).max(rail),
        _ => look.margin + rail,
    }
}

/// The panel's size in pixels before scaling.
fn size(panel: &Panel, look: &Look) -> (u32, u32) {
    let width = if let Some(fixed) = look.fixed_width {
        fixed
    } else if let Some(Band::HudBar { groups, right }) = panel.rows.first().map(|r| &r.band) {
        hud_bar_natural_width(groups, right)
    } else {
        2 * look.margin + u32::from(panel.columns) * CELL_W
    };
    let height = top(panel, look)
        + bottom(panel, look)
        + panel.rows.iter().map(|r| row_height(&r.band, look)).sum::<u32>();
    (width, height)
}

/// The largest whole scale at which the menu's panel fits the output, from
/// one for each 1080 rows of it; 0 if it does not fit at 1.
fn scale(panel: &Panel, width: u32, height: u32) -> u32 {
    let (w, h) = size(panel, &Look::menu(1));
    let mut s = (height / 1080).max(1);
    while s > 0 && (w * s > width || h * s > height) {
        s -= 1;
    }
    s
}

/// A panel drawn: `width` x `height` pixels, RGB, rows top to bottom.
pub(crate) struct Picture {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) pixels: Vec<[u8; 3]>,
}

/// Draws one anti-aliased glyph string at logical pixel position `(x_log, y_log)`
/// clamped to `max_x_log`.
#[allow(clippy::too_many_arguments)]
fn draw_text_at(
    pixels: &mut [[u8; 3]],
    width: u32,
    height: u32,
    look: &Look,
    x_log: u32,
    y_log: u32,
    max_x_log: u32,
    big: u32,
    text: &str,
    colour: [u8; 3],
) {
    let px = |v: u32| look.px(v);
    let k = look.scale * big as f32;
    for (i, c) in text.chars().enumerate() {
        let cell_x = x_log + i as u32 * CELL_W * big;
        if cell_x + CELL_W * big > max_x_log + 2 {
            break;
        }
        if c == ' ' {
            continue;
        }
        let glyph = font::glyph(c);
        let left = cell_x + big;
        let (x0, y0) = (px(left), px(y_log));
        let x1 = px(left + glyph[0].len() as u32 * big).min(width);
        let y1 = px(y_log + GLYPH_H * big).min(height);
        for y in y0..y1 {
            let (v0, v1) = ((y - y0) as f32 / k, (y + 1 - y0) as f32 / k);
            for x in x0..x1 {
                let (u0, u1) = ((x - x0) as f32 / k, (x + 1 - x0) as f32 / k);
                let mut cover = 0.0f32;
                for gy in (v0 as usize)..glyph.len().min(v1.ceil() as usize) {
                    let tall = v1.min(gy as f32 + 1.0) - v0.max(gy as f32);
                    for gx in (u0 as usize)..glyph[gy].len().min(u1.ceil() as usize) {
                        if glyph[gy][gx] {
                            cover += tall * (u1.min(gx as f32 + 1.0) - u0.max(gx as f32));
                        }
                    }
                }
                let cover = (cover / ((u1 - u0) * (v1 - v0))).clamp(0.0, 1.0);
                if cover > 0.0 {
                    let at = (y * width + x) as usize;
                    let under = pixels[at];
                    pixels[at] = std::array::from_fn(|n| {
                        (f32::from(under[n]) + (f32::from(colour[n]) - f32::from(under[n])) * cover).round() as u8
                    });
                }
            }
        }
    }
}

/// Draws `panel` as `look` has it.
fn raster(panel: &Panel, look: Look) -> Picture {
    let (w, h) = size(panel, &look);
    let px = |v: u32| look.px(v);
    let (width, height) = (px(w).max(1), px(h).max(1));
    let one = px(1).max(1);
    let mut pixels = vec![BACKGROUND; (width * height) as usize];

    let fill = |pixels: &mut [[u8; 3]], x0: u32, y0: u32, x1: u32, y1: u32, colour: [u8; 3]| {
        let (x0, x1) = (x0.min(width), x1.min(width));
        for y in y0..y1.min(height) {
            let row = (y * width) as usize;
            if x0 < x1 {
                pixels[row + x0 as usize..row + x1 as usize].fill(colour);
            }
        }
    };

    if look.border {
        fill(&mut pixels, 0, 0, width, one, BORDER);
        fill(&mut pixels, 0, height - one, width, height, BORDER);
        fill(&mut pixels, 0, 0, one, height, BORDER);
        fill(&mut pixels, width - one, 0, width, height, BORDER);
    }

    // Event Horizon 2px ruby->violet signature gradient rail.
    if let Some(is_top) = look.accent_rail_top {
        let rail_h = px(2).max(2).min(height);
        let (ry0, ry1) = if is_top { (0, rail_h) } else { (height.saturating_sub(rail_h), height) };
        let denom = (width.saturating_sub(1)).max(1) as f32;
        for x in 0..width {
            let c = rail_gradient(x as f32 / denom);
            for y in ry0..ry1 {
                pixels[(y * width + x) as usize] = c;
            }
        }
    }

    let mut y = top(panel, &look);
    // Deferred grid texts: (x_log, y_log, max_x_log, big, text, colour).
    let mut texts: Vec<(u32, u32, u32, u32, String, [u8; 3])> = Vec::new();
    let max_grid_x = look.margin + u32::from(panel.columns) * CELL_W;

    for row in &panel.rows {
        let rh = row_height(&row.band, &look);
        let (y0, y1) = (px(y), px(y + rh));
        match &row.band {
            Band::Title => {
                let x_l = if look.border { one } else { 0 };
                let x_r = if look.border { width - one } else { width };
                fill(&mut pixels, x_l, y0, x_r, y1, TITLE_BAND);
                fill(&mut pixels, x_l, y1.saturating_sub(one), x_r, y1, BORDER);
                if look.title_emblem {
                    let cy = (y0 + y1) as f32 * 0.5;
                    let diam = (look.scale * 20.0).max(12.0);
                    let cx = px(look.margin) as f32 + diam * 0.5;
                    draw_emblem(&mut pixels, width, height, cx, cy, diam);
                }
                // Draw active tab pill/underline for any `[Tab]` span cleanly.
                let first = y + rh.saturating_sub(GLYPH_H) / 2;
                for span in &row.spans {
                    let mut text = span.text.clone();
                    let mut col = u32::from(span.column);
                    let mut colour = tone(span.tone);
                    if text.starts_with('[') && text.ends_with(']') && text.len() > 2 {
                        let inner = &text[1..text.len() - 1];
                        let px_l = px(look.margin + col * CELL_W + 2);
                        let px_r = px(look.margin + (col + text.chars().count() as u32) * CELL_W - 2);
                        let py_t = px(y + 5);
                        let py_b = px(y + rh - 5);
                        fill(&mut pixels, px_l, py_t, px_r, py_b, TAB_ACTIVE_BG);
                        fill(&mut pixels, px_l, py_t, px_r, py_t + one, TAB_ACTIVE_BORDER);
                        fill(&mut pixels, px_l, py_t, px_l + one, py_b, TAB_ACTIVE_BORDER);
                        fill(&mut pixels, px_r.saturating_sub(one), py_t, px_r, py_b, TAB_ACTIVE_BORDER);
                        let u_h = px(2).max(2);
                        fill(&mut pixels, px_l + one, py_b.saturating_sub(u_h), px_r.saturating_sub(one), py_b, SELECTED_RAIL);
                        text = inner.to_owned();
                        col += 1;
                        colour = [255, 255, 255];
                    }
                    texts.push((look.margin + col * CELL_W, first, max_grid_x, 1, text, colour));
                }
                y += rh;
                continue;
            }
            Band::Selected => {
                let x_l = px(look.margin / 2);
                let x_r = width - px(look.margin / 2);
                fill(&mut pixels, x_l, y0, x_r, y1, SELECTED_BAND);
                fill(&mut pixels, x_l, y0, x_l + px(3).max(2), y1, SELECTED_RAIL);
            }
            Band::MenuRow { selected, modified, scroll_thumb, badge } => {
                let x_l = px(look.margin / 2);
                let x_r = width - px(look.margin / 2 + if scroll_thumb.is_some() { 6 } else { 0 });
                if *selected {
                    fill(&mut pixels, x_l, y0, x_r, y1, SELECTED_BAND);
                    fill(&mut pixels, x_l, y0, x_l + px(3).max(2), y1, SELECTED_RAIL);
                }
                if *modified {
                    let dot = px(5).max(3);
                    let dx = px(look.margin + 3);
                    let dy = (y0 + y1).saturating_sub(dot) / 2;
                    fill(&mut pixels, dx, dy, dx + dot, dy + dot, SELECTED_RAIL);
                }
                if let Some(is_thumb) = scroll_thumb {
                    let sx = width.saturating_sub(px(look.margin / 2 + 2));
                    let sw = px(3).max(2);
                    fill(&mut pixels, sx, y0, sx + sw, y1, if *is_thumb { SCROLL_THUMB } else { SCROLL_TRACK });
                }
                if let Some(b) = badge {
                    let chars = b.text.chars().count() as u32;
                    let bw = chars * CELL_W + 10;
                    let bx_log = w - look.margin - if scroll_thumb.is_some() { 8 } else { 0 } - bw;
                    let bx0 = px(bx_log);
                    let bx1 = px(bx_log + bw);
                    let by0 = px(y + 3);
                    let by1 = px(y + rh - 3);
                    fill(&mut pixels, bx0, by0, bx1, by1, b.bg);
                    fill(&mut pixels, bx0, by0, bx1, by0 + one, b.border);
                    fill(&mut pixels, bx0, by1.saturating_sub(one), bx1, by1, b.border);
                    fill(&mut pixels, bx0, by0, bx0 + one, by1, b.border);
                    fill(&mut pixels, bx1.saturating_sub(one), by0, bx1, by1, b.border);
                    let ty = y + rh.saturating_sub(GLYPH_H) / 2;
                    texts.push((bx_log + 5, ty, bx_log + bw, 1, b.text.to_owned(), b.fg));
                }
            }
            Band::Inspector { top: is_top, bottom: is_bot } => {
                let x_l = px(look.margin / 2);
                let x_r = width - px(look.margin / 2);
                fill(&mut pixels, x_l, y0, x_r, y1, INSPECTOR_BG);
                fill(&mut pixels, x_l, y0, x_l + one, y1, INSPECTOR_BORDER);
                fill(&mut pixels, x_r.saturating_sub(one), y0, x_r, y1, INSPECTOR_BORDER);
                if *is_top {
                    fill(&mut pixels, x_l, y0, x_r, y0 + one, INSPECTOR_BORDER);
                }
                if *is_bot {
                    fill(&mut pixels, x_l, y1.saturating_sub(one), x_r, y1, INSPECTOR_BORDER);
                }
            }
            Band::Footer => {
                let x_l = if look.border { one } else { 0 };
                let x_r = if look.border { width - one } else { width };
                fill(&mut pixels, x_l, y0, x_r, y1, FOOTER_BG);
                fill(&mut pixels, x_l, y0, x_r, y0 + one, BORDER);
            }
            Band::Rule => {
                let line = px(y + rh / 2);
                fill(&mut pixels, px(look.margin), line, width - px(look.margin), line + one, RULE);
            }
            Band::Bars(bars) => {
                let (left, right) = (look.margin, w - look.margin);
                let base = y + rh - 1;
                fill(&mut pixels, px(left), y0, px(right), y1, GRAPH_BG);
                fill(&mut pixels, px(left), px(base), px(right), y1, RULE);
                let shown = bars.len().min(((right - left) / 3) as usize);
                let mut x = right - shown as u32 * 3;
                for &(tall, tone_of) in &bars[bars.len() - shown..] {
                    let bar = (u32::from(tall) * (rh - 2) / 255).max(u32::from(tall > 0));
                    fill(&mut pixels, px(x), px(base - bar), px(x + 2), px(base), tone(tone_of));
                    x += 3;
                }
                y += rh;
                continue;
            }
            Band::Graph { bars, ref_line, ref_label } => {
                let (left, right) = (look.margin, w - look.margin);
                let base = y + rh - 1;
                fill(&mut pixels, px(left), y0, px(right), y1, GRAPH_BG);
                fill(&mut pixels, px(left), px(base), px(right), y1, RULE);
                let shown = bars.len().min(((right - left) / 3) as usize);
                for (i, &(tall, tone_of)) in bars[bars.len() - shown..].iter().enumerate() {
                    let bar = (u32::from(tall) * (rh - 3) / 255).max(u32::from(tall > 0));
                    let edge = |j: usize| left + (right - left) * j as u32 / shown as u32;
                    let gap = if edge(i + 1) - edge(i) >= 12 { 4 } else { 1 };
                    fill(&mut pixels, px(edge(i)), px(base - bar), px(edge(i + 1) - gap), px(base), tone(tone_of));
                }
                if let Some(rl) = *ref_line {
                    let ry = px(base.saturating_sub(u32::from(rl) * (rh - 3) / 255));
                    // Draw dashed reference hairline after bars so it stays clearly legible.
                    let dash = px(4).max(3);
                    let step = dash * 2;
                    let mut rx = px(left);
                    while rx < px(right) {
                        fill(&mut pixels, rx, ry, (rx + dash).min(px(right)), ry + one, GRAPH_REF);
                        rx += step;
                    }
                }
                if let Some(label) = ref_label {
                    let lw = label.chars().count() as u32 * CELL_W;
                    let lx = right.saturating_sub(lw + 2);
                    let ly = y + 2;
                    fill(&mut pixels, px(lx.saturating_sub(2)), px(ly), px(right), px(ly + GLYPH_H), BACKGROUND);
                    texts.push((lx, ly, right, 1, (*label).to_owned(), tone(Tone::Dim)));
                }
                y += rh;
                continue;
            }
            Band::Meter { parts, mark, thick } => {
                let (left, right) = (px(look.margin), px(w - look.margin));
                let (top_m, bottom_m) = (px(y + 2), px(y + 2 + u32::from(*thick)));
                let bottom_m = bottom_m.max(top_m + 1);
                fill(&mut pixels, left, top_m, right, bottom_m, RULE);
                let along = |at: u64| left + (at * u64::from(right - left) / u64::from(u16::MAX)) as u32;
                let mut at = 0u64;
                for &(len, colour) in parts {
                    let next = (at + u64::from(len)).min(u64::from(u16::MAX));
                    fill(&mut pixels, along(at), top_m, along(next), bottom_m, colour);
                    at = next;
                }
                if let Some(mark) = mark {
                    let x = along(u64::from(*mark)).min(right.saturating_sub(one));
                    fill(&mut pixels, x, y0, x + one, y1, MARK);
                }
                y += rh;
                continue;
            }
            Band::DualMeter { parts, target, budget, thick } => {
                let (left, right) = (px(look.margin), px(w - look.margin));
                let (top_m, bottom_m) = (px(y + 2), px(y + 2 + u32::from(*thick)));
                let bottom_m = bottom_m.max(top_m + 1);
                fill(&mut pixels, left, top_m, right, bottom_m, RULE);
                let along = |at: u64| left + (at * u64::from(right - left) / u64::from(u16::MAX)) as u32;
                let mut at = 0u64;
                for &(len, colour) in parts {
                    let next = (at + u64::from(len)).min(u64::from(u16::MAX));
                    fill(&mut pixels, along(at), top_m, along(next), bottom_m, colour);
                    at = next;
                }
                if let Some(tgt) = target {
                    let x = along(u64::from(*tgt)).min(right.saturating_sub(one));
                    fill(&mut pixels, x, y0, x + one, y1, TARGET_MARK);
                }
                if let Some(bgt) = budget {
                    let x = along(u64::from(*bgt)).min(right.saturating_sub(one));
                    fill(&mut pixels, x, y0, x + one, y1, MARK);
                }
                y += rh;
                continue;
            }
            Band::PoolRow { left: (lname, lval, lcol), right } => {
                let half_w = (w - 2 * look.margin).saturating_sub(14) / 2;
                let ty = y + rh.saturating_sub(GLYPH_H) / 2;
                let sw = px(6).max(4);
                let sy = (y0 + y1).saturating_sub(sw) / 2;
                // Left cell
                let lx = look.margin;
                fill(&mut pixels, px(lx), sy, px(lx) + sw, sy + sw, *lcol);
                let lval_w = lval.chars().count() as u32 * CELL_W;
                let lval_x = lx + half_w.saturating_sub(lval_w);
                texts.push((lx + 12, ty, lval_x.saturating_sub(4), 1, (*lname).to_owned(), tone(Tone::Text)));
                texts.push((lval_x, ty, lx + half_w, 1, lval.clone(), tone(Tone::Dim)));
                // Right cell
                if let Some((rname, rval, rcol)) = right {
                    let rx = look.margin + half_w + 14;
                    fill(&mut pixels, px(rx), sy, px(rx) + sw, sy + sw, *rcol);
                    let rval_w = rval.chars().count() as u32 * CELL_W;
                    let rval_x = rx + half_w.saturating_sub(rval_w);
                    texts.push((rx + 12, ty, rval_x.saturating_sub(4), 1, (*rname).to_owned(), tone(Tone::Text)));
                    texts.push((rval_x, ty, rx + half_w, 1, rval.clone(), tone(Tone::Dim)));
                }
                y += rh;
                continue;
            }
            Band::HudBar { groups, right } => {
                // +1 optical vertical shift compensates for glyph descender space so capitals/digits align cleanly with pills & emblem.
                let ty = y + rh.saturating_sub(GLYPH_H) / 2 + 1;
                let div_y0 = px(y + 8);
                let div_y1 = px(y + rh - 8);
                let right_w: u32 = right.iter().map(hud_token_width).sum();
                let right_limit = if right.is_empty() {
                    w - look.margin
                } else {
                    w.saturating_sub(look.margin + right_w + 2 * HUD_GROUP_DIV_PAD + 1)
                };

                let mut draw_tok = |pixels: &mut [[u8; 3]], x_cur: &mut u32, max_x: u32, tok: &HudToken| {
                    match tok {
                        HudToken::Emblem => {
                            let diam = (look.scale * 20.0).max(11.0);
                            let cx = px(*x_cur + 11) as f32;
                            let cy = (y0 + y1) as f32 * 0.5;
                            draw_emblem(pixels, width, height, cx, cy, diam);
                            *x_cur += 22;
                        }
                        HudToken::Dot { gap_before } => {
                            *x_cur += u32::from(*gap_before);
                            if *x_cur + 3 <= max_x {
                                let d = px(3).max(2);
                                let dx = px(*x_cur);
                                let dy = (y0 + y1).saturating_sub(d) / 2;
                                fill(pixels, dx, dy, dx + d, dy + d, DOT_SEP);
                            }
                            *x_cur += 3;
                        }
                        HudToken::Text { text, tone: t, gap_before } => {
                            *x_cur += u32::from(*gap_before);
                            if *x_cur < max_x {
                                texts.push((*x_cur, ty, max_x, 1, text.clone(), tone(*t)));
                            }
                            *x_cur += text.chars().count() as u32 * CELL_W;
                        }
                        HudToken::Pill { text, fg, bg, border, gap_before } => {
                            *x_cur += u32::from(*gap_before);
                            let pw = text.chars().count() as u32 * CELL_W + 14;
                            if *x_cur + pw <= max_x + 2 {
                                let bx0 = px(*x_cur);
                                let bx1 = px(*x_cur + pw);
                                let by0 = px(y + 6);
                                let by1 = px(y + rh - 6);
                                fill(pixels, bx0, by0, bx1, by1, *bg);
                                fill(pixels, bx0, by0, bx1, by0 + one, *border);
                                fill(pixels, bx0, by1.saturating_sub(one), bx1, by1, *border);
                                fill(pixels, bx0, by0, bx0 + one, by1, *border);
                                fill(pixels, bx1.saturating_sub(one), by0, bx1, by1, *border);
                                texts.push((*x_cur + 7, ty, *x_cur + pw, 1, text.clone(), *fg));
                            }
                            *x_cur += pw;
                        }
                        HudToken::Spark { bars, slots, ref_line, gap_before } => {
                            *x_cur += u32::from(*gap_before);
                            let slots = (*slots).clamp(16, 48) as usize;
                            // Symmetric 2px inner padding on left & right: 2 + (slots*3 - 1) + 2 = slots*3 + 3 (+2 borders = slots*3 + 5).
                            let sw = slots as u32 * 3 + 5;
                            if *x_cur + sw <= max_x + 2 {
                                let gx0 = px(*x_cur);
                                let gx1 = px(*x_cur + sw);
                                // Unified framed height matching Pill badges (y + 6 .. y + rh - 6).
                                let gy0 = px(y + 6);
                                let gy1 = px(y + rh - 6);
                                fill(pixels, gx0, gy0, gx1, gy1, GRAPH_BG);
                                fill(pixels, gx0, gy0, gx1, gy0 + one, RULE);
                                fill(pixels, gx0, gy1.saturating_sub(one), gx1, gy1, RULE);
                                fill(pixels, gx0, gy0, gx0 + one, gy1, RULE);
                                fill(pixels, gx1.saturating_sub(one), gy0, gx1, gy1, RULE);
                                let base = y + rh - 7;
                                let top_s = y + 7;
                                let sh = base.saturating_sub(top_s).max(6);
                                let shown = bars.len().min(slots);
                                let mut bx = *x_cur + sw - 2 - shown as u32 * 3;
                                for &(tall, t) in &bars[bars.len() - shown..] {
                                    let bh = (u32::from(tall) * sh / 255).max(u32::from(tall > 0));
                                    fill(pixels, px(bx), px(base - bh), px(bx + 2), px(base), tone(t));
                                    bx += 3;
                                }
                                // Draw dashed 16.6ms reference hairline AFTER bars so it stays visible across them.
                                if let Some(rl) = *ref_line {
                                    let ry = px(base.saturating_sub(u32::from(rl) * sh / 255));
                                    let dash = px(3).max(2);
                                    let step = dash * 2;
                                    let mut rx = gx0 + one;
                                    while rx < gx1.saturating_sub(one) {
                                        fill(pixels, rx, ry, (rx + dash).min(gx1.saturating_sub(one)), ry + one, GRAPH_REF);
                                        rx += step;
                                    }
                                }
                            }
                            *x_cur += sw;
                        }
                    }
                };

                let mut x = look.margin;
                for (gi, g) in groups.iter().enumerate() {
                    if gi > 0 {
                        x += HUD_GROUP_DIV_PAD;
                        if x < right_limit {
                            fill(&mut pixels, px(x), div_y0, px(x) + one, div_y1, DIVIDER);
                        }
                        x += 1 + HUD_GROUP_DIV_PAD;
                    }
                    for tok in &g.tokens {
                        draw_tok(&mut pixels, &mut x, right_limit, tok);
                    }
                }
                if !right.is_empty() {
                    let div_x = w.saturating_sub(look.margin + right_w + HUD_GROUP_DIV_PAD + 1);
                    fill(&mut pixels, px(div_x), div_y0, px(div_x) + one, div_y1, DIVIDER);
                    let mut rx = w.saturating_sub(look.margin + right_w);
                    for tok in right {
                        draw_tok(&mut pixels, &mut rx, w - look.margin, tok);
                    }
                }
                y += rh;
                continue;
            }
            Band::Columns(parts) => {
                let child = Look { margin: 0, border: false, accent_rail_top: None, fixed_width: None, ..look };
                let mut left = look.margin;
                for (i, part) in parts.iter().enumerate() {
                    let tile = raster(part, child);
                    let x = px(left).min(width);
                    if i != 0 {
                        let divider = px(left - CELL_W);
                        fill(&mut pixels, divider, y0, divider + one, y1, DIVIDER);
                    }
                    let n = tile.width.min(width - x) as usize;
                    for row in 0..tile.height.min(height.saturating_sub(y0)) {
                        let dst = ((y0 + row) * width + x) as usize;
                        let src = (row * tile.width) as usize;
                        pixels[dst..dst+n].copy_from_slice(&tile.pixels[src..src+n]);
                    }
                    left += (u32::from(part.columns) + 2) * CELL_W;
                }
            }
            Band::Load { fraction, tone: colour, history } => {
                let mut x = look.margin + 7 * CELL_W;
                let end = w.saturating_sub(look.margin + 10 * CELL_W);
                for &sample in history {
                    let h = u32::from(sample) * (rh - 4) / 255;
                    fill(&mut pixels, px(x), px(y + rh - 2 - h), px(x + 3), px(y + rh - 2), tone(*colour));
                    x += 4;
                }
                if !history.is_empty() {
                    x += CELL_W;
                }
                let top = px(y + rh / 2 - 4);
                let bottom = px(y + rh / 2 + 4);
                fill(&mut pixels, px(x), top, px(end), bottom, DIVIDER);
                let mark = x + end.saturating_sub(x) * u32::from(*fraction) / 255;
                fill(&mut pixels, px(x), top, px(mark), bottom, tone(*colour));
            }
            Band::Plain | Band::Head => {}
        }

        // Standard grid text placement for Plain, Selected, MenuRow, Inspector, Footer, Head.
        let head = row.band == Band::Head;
        let first = y + rh.saturating_sub(GLYPH_H * if head { 2 } else { 1 }) / 2;
        for (n, span) in row.spans.iter().enumerate() {
            let (big, at) = match (head, n) {
                (true, 0) => (2, first),
                (true, _) => (1, first + 14),
                (false, _) => (1, first),
            };
            texts.push((
                look.margin + u32::from(span.column) * CELL_W,
                at,
                max_grid_x,
                big,
                span.text.clone(),
                tone(span.tone),
            ));
        }
        y += rh;
    }

    for (x_log, top_log, max_x, big, text, colour) in texts {
        draw_text_at(&mut pixels, width, height, &look, x_log, top_log, max_x, big, &text, colour);
    }

    Picture {
        width,
        height,
        pixels,
    }
}

#[cfg(test)]
pub(crate) fn raster_bar_for_test(panel: &Panel, scale: f32) -> Picture {
    raster(panel, Look::bar(scale, true))
}

/// How a back buffer's texel is laid out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Texel {
    Rgba8,
    Bgra8,
    Rgb10a2,
    /// Four half floats; the colours are made linear.
    Rgba16f,
    /// Ten bits a colour holding PQ (the HDR10 back buffer, `crate::hdr`).
    Pq10,
}

impl Texel {
    pub(crate) fn bytes(self) -> usize {
        if self == Texel::Rgba16f { 8 } else { 4 }
    }
}

/// An f32 in [0, 1] as an IEEE half (normal values and zero only).
fn half(v: f32) -> u16 {
    if v <= 0.0 {
        return 0;
    }
    let bits = v.to_bits();
    let exp = ((bits >> 23) & 0xFF) as i32 - 127 + 15;
    if exp <= 0 {
        return 0;
    }
    ((exp as u16) << 10) | ((bits >> 13) & 0x3FF) as u16
}

/// Writes `picture` into `to`, rows `pitch` bytes apart, as `texel`s.
///
/// # Safety
/// `to` must be writable for `pitch * picture.height` bytes, and `pitch`
/// at least `picture.width * texel.bytes()`.
pub(crate) unsafe fn encode(picture: &Picture, texel: Texel, to: *mut u8, pitch: usize) {
    let linear = |v: u8| {
        let c = f32::from(v) / 255.0;
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    let codes = if texel == Texel::Pq10 { crate::hdr::panel_codes() } else { [0; 256] };
    let mut coloured = (u32::MAX, 0u32);
    for y in 0..picture.height as usize {
        let row = &picture.pixels[y * picture.width as usize..(y + 1) * picture.width as usize];
        // SAFETY: inside the caller's rows.
        let out = unsafe { to.add(y * pitch) };
        for (x, &[r, g, b]) in row.iter().enumerate() {
            // SAFETY: as above; `x` is below the width.
            unsafe {
                match texel {
                    Texel::Rgba8 => out
                        .add(4 * x)
                        .cast::<[u8; 4]>()
                        .write_unaligned([r, g, b, 255]),
                    Texel::Bgra8 => out
                        .add(4 * x)
                        .cast::<[u8; 4]>()
                        .write_unaligned([b, g, r, 255]),
                    Texel::Rgb10a2 => {
                        let ten = |v: u8| u32::from(v) * 1023 / 255;
                        let v = ten(r) | ten(g) << 10 | ten(b) << 20 | 3 << 30;
                        out.add(4 * x).cast::<u32>().write_unaligned(v);
                    }
                    Texel::Pq10 => {
                        let v = if r == g && g == b {
                            let code = u32::from(codes[usize::from(r)]);
                            code | code << 10 | code << 20 | 3 << 30
                        } else {
                            let key = u32::from(r) | u32::from(g) << 8 | u32::from(b) << 16;
                            if coloured.0 != key {
                                coloured = (key, crate::hdr::panel_colour(r, g, b));
                            }
                            coloured.1
                        };
                        out.add(4 * x).cast::<u32>().write_unaligned(v);
                    }
                    Texel::Rgba16f => {
                        let v = [half(linear(r)), half(linear(g)), half(linear(b)), half(1.0)];
                        out.add(8 * x).cast::<[u16; 4]>().write_unaligned(v);
                    }
                }
            }
        }
    }
}

/// The panel to draw at `place`: its number, its picture and the look it
/// was drawn with, unless it is the one numbered `drawn`.
fn picture(place: Place, drawn: u64, look_of: impl FnOnce(&Panel) -> Option<Look>) -> Option<(u64, Picture, Look)> {
    let (number, panel) = {
        let panel = SLOTS[place as usize].panel.lock().unwrap_or_else(|e| e.into_inner());
        let (number, panel) = panel.as_ref()?;
        if *number == drawn {
            return None;
        }
        (*number, panel.clone())
    };
    let look = look_of(&panel)?;
    Some((number, raster(&panel, look), look))
}

pub(crate) use copy::record;

/// The copy of the drawn panel into the back buffer (D3D12).
mod copy {
    use std::sync::Mutex;
    use std::sync::atomic::Ordering;

    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::*;

    use super::{
        BAR_PIXEL_H, Band, BarAlign, BarEdge, Corner, Look, PLACES, Panel, Place, SLOTS, Texel, bar_align, bar_edge,
        corner, encode, hud_bar_natural_width, picture, scale, size, user_scale_eighths,
    };

    struct Drawn {
        output: (u32, u32, i32, Texel, u32, u32),
        buffer: Option<(ID3D12Resource, D3D12_PLACED_SUBRESOURCE_FOOTPRINT)>,
        backgrounds: [u32; 4],
        number: u64,
        inset: u32,
        /// For `Place::Bar`, which edge its accent rail was drawn for.
        bar_top: bool,
    }

    /// Between the corner panel and the output's edges, before scaling.
    const CORNER_INSET: u32 = 12;
    /// The single-row bar sits flush against the screen edge (no awkward gap).
    const BAR_INSET: u32 = 0;

    fn corner_scale(back_height: u32) -> f32 {
        const AT_96_DPI: f32 = 0.75;
        let (dpi, client_height) = crate::host::shown_dpi().unwrap_or((96, back_height));
        let stretch = if client_height > 0 { back_height as f32 / client_height as f32 } else { 1.0 };
        let user_mult = user_scale_eighths() as f32 / 8.0;
        ((dpi as f32 / 96.0 * AT_96_DPI * stretch * user_mult * 8.0).round() / 8.0).clamp(0.375, 4.0)
    }

    static DRAWN: [Mutex<Option<Drawn>>; 4] = [const { Mutex::new(None) }; 4];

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

    pub(crate) fn record(
        host: &crate::host::Host,
        list: &ID3D12GraphicsCommandList,
        back: &ID3D12Resource,
        format: DXGI_FORMAT,
        width: u32,
        height: u32,
    ) -> Option<Vec<ID3D12Resource>> {
        super::perf::set_output_size(width, height);
        let texel = texel(format)?;
        // Draw Bar before Corner so `BAR_PIXEL_H` is fresh for corner clearance.
        let order = [Place::Top, Place::Bar, Place::Corner, Place::Middle];
        let buffers: Vec<ID3D12Resource> = order
            .into_iter()
            .filter(|&place| SLOTS[place as usize].shown.load(Ordering::Acquire))
            .filter_map(|place| record_one(host, list, back, format, texel, width, height, place))
            .collect();
        let _ = PLACES;
        (!buffers.is_empty()).then_some(buffers)
    }

    #[allow(clippy::too_many_arguments)]
    fn record_one(
        host: &crate::host::Host,
        list: &ID3D12GraphicsCommandList,
        back: &ID3D12Resource,
        format: DXGI_FORMAT,
        texel: Texel,
        width: u32,
        height: u32,
        place: Place,
    ) -> Option<ID3D12Resource> {
        let mut drawn = DRAWN[place as usize].lock().unwrap_or_else(|e| e.into_inner());
        let edge_top = bar_edge() == BarEdge::Top;
        let scale_key = if matches!(place, Place::Bar | Place::Corner) { user_scale_eighths() } else { 8 };
        let output = (width, height, format.0, texel, crate::hdr::panel_look(), scale_key);
        if drawn.as_ref().is_some_and(|d| d.output != output || (place == Place::Bar && d.bar_top != edge_top)) {
            *drawn = None;
        }
        let d = drawn.get_or_insert_with(|| Drawn {
            output,
            buffer: None,
            backgrounds: [0; 4],
            number: 0,
            inset: 0,
            bar_top: edge_top,
        });
        let look_of = |panel: &Panel| match place {
            Place::Middle => {
                let s = scale(panel, width, height);
                (s > 0).then(|| Look::menu(s))
            }
            Place::Bar => {
                // Content-hugging bar flush against the top or bottom edge; respects
                // user scale (`F9 + +/-`) and only shrinks if natural width exceeds screen width.
                let base_s = corner_scale(height).clamp(0.375, 4.0);
                let nat_w = match panel.rows.first().map(|r| &r.band) {
                    Some(Band::HudBar { groups, right }) => hud_bar_natural_width(groups, right),
                    _ => 1200,
                };
                let avail_px = width;
                let fit_s = ((avail_px as f32) / (nat_w.max(1) as f32)).min(base_s);
                let s = fit_s.clamp(0.125, 4.0);
                let look = Look::bar(s, edge_top);
                let (_, h) = size(panel, &look);
                (look.px(h) <= height).then_some(look)
            }
            Place::Corner | Place::Top => {
                let base = if place == Place::Corner {
                    corner_scale(height)
                } else {
                    const AT_96_DPI: f32 = 0.75;
                    let (dpi, client_height) = crate::host::shown_dpi().unwrap_or((96, height));
                    let stretch = if client_height > 0 { height as f32 / client_height as f32 } else { 1.0 };
                    ((dpi as f32 / 96.0 * AT_96_DPI * stretch * 8.0).round() / 8.0).clamp(0.5, 4.0)
                };
                let mut s = base;
                loop {
                    let look = Look::corner(s);
                    let (w, h) = size(panel, &look);
                    let clearance = if place == Place::Corner {
                        BAR_PIXEL_H.load(Ordering::Acquire) + 8
                    } else {
                        0
                    };
                    if look.px(w + 2 * CORNER_INSET) <= width
                        && look.px(h + 2 * CORNER_INSET) + clearance <= height
                    {
                        return Some(look);
                    }
                    if s <= 0.375 {
                        return None;
                    }
                    s = (s - 0.125).max(0.375);
                }
            }
        };
        if let Some((number, picture, look)) = picture(place, d.number, look_of) {
            let pitch = (picture.width as u64 * texel.bytes() as u64)
                .next_multiple_of(u64::from(D3D12_TEXTURE_DATA_PITCH_ALIGNMENT));
            let (resource, data) = host.upload_buffer(crate::hostmem::Pool::Upload, pitch * u64::from(picture.height))?;
            let footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                Offset: 0,
                Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                    Format: format,
                    Width: picture.width,
                    Height: picture.height,
                    Depth: 1,
                    RowPitch: pitch as u32,
                },
            };
            // SAFETY: the new buffer, mapped, is `pitch` bytes a row for the
            // picture's rows, and nothing reads it yet.
            unsafe { encode(&picture, texel, data, pitch as usize) };
            d.backgrounds = super::blend::backgrounds(texel);
            d.buffer = Some((resource, footprint));
            d.number = number;
            d.bar_top = edge_top;
            d.inset = match place {
                Place::Middle => 0,
                Place::Bar => look.px(BAR_INSET),
                Place::Corner | Place::Top => look.px(CORNER_INSET),
            };
        }
        let (buffer, footprint) = d.buffer.as_ref()?;
        let f = footprint.Footprint;
        let inset = d.inset;
        if f.Width + inset > width || f.Height + inset > height {
            return None;
        }
        if place == Place::Bar {
            BAR_PIXEL_H.store(f.Height + inset, Ordering::Release);
        }
        let bar_h = BAR_PIXEL_H.load(Ordering::Acquire);
        let gap = (inset / 2).max(8);
        let (x, y) = match place {
            Place::Middle => ((width - f.Width) / 2, (height - f.Height) / 2),
            Place::Bar => {
                // Where the user put it (F9 + arrows in Bar mode), in every
                // mode: the Standard and Full cards do not move it.
                let bx = match bar_align() {
                    BarAlign::Left => inset,
                    BarAlign::Center => width.saturating_sub(f.Width) / 2,
                    BarAlign::Right => width.saturating_sub(inset + f.Width),
                };
                let by = if edge_top {
                    inset
                } else {
                    height.saturating_sub(inset + f.Height)
                };
                (bx, by)
            }
            Place::Corner => match corner() {
                Corner::TopLeft => {
                    let cy = if bar_h > 0 && edge_top { bar_h + gap } else { inset };
                    (inset, cy.min(height.saturating_sub(f.Height)))
                }
                Corner::TopRight => {
                    let cy = if bar_h > 0 && edge_top { bar_h + gap } else { inset };
                    (width.saturating_sub(inset + f.Width), cy.min(height.saturating_sub(f.Height)))
                }
                Corner::BottomLeft => {
                    let cy = if bar_h > 0 && !edge_top {
                        height.saturating_sub(bar_h + gap + f.Height)
                    } else {
                        height.saturating_sub(inset + f.Height)
                    };
                    (inset, cy)
                }
                Corner::BottomRight => {
                    let cy = if bar_h > 0 && !edge_top {
                        height.saturating_sub(bar_h + gap + f.Height)
                    } else {
                        height.saturating_sub(inset + f.Height)
                    };
                    (width.saturating_sub(inset + f.Width), cy)
                }
            },
            Place::Top => ((width - f.Width) / 2, if bar_h > 0 && edge_top { bar_h + gap } else { inset }),
        };
        let fade = super::perf::fade();
        if matches!(place, Place::Bar | Place::Corner) && fade > 0
            && super::blend::record(host, list, back, buffer, &f, x, y, texel, d.backgrounds, fade)
        {
            return Some(buffer.clone());
        }
        let from = D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: a borrowed pointer the location never releases.
            pResource: unsafe { std::mem::transmute_copy(buffer) },
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: *footprint },
        };
        let to = D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: as above.
            pResource: unsafe { std::mem::transmute_copy(back) },
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
        };
        // SAFETY: an open list; the back buffer is a copy destination and
        // holds the footprint at (x, y); the caller keeps the buffer until
        // the list has run.
        unsafe { list.CopyTextureRegion(&to, x, y, 0, &from, None) };
        Some(buffer.clone())
    }
}
