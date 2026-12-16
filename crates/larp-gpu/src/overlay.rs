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

pub(crate) mod after_sunset;
#[allow(dead_code)] // Retained GPU UI foundation; remaining menu/notice helpers consumed in Phases 2B-3.
pub(crate) mod batch;
mod blend;
pub mod boot;
mod font;
mod hud;
pub mod perf;
#[allow(dead_code)] // Full 22-token After Sunset brand & PQ verification contract (remaining tokens consumed in Phases 2B-3).
pub(crate) mod style;

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU32, AtomicU64, Ordering};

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
    /// Tabular text token with `gap_before` logical pixels before it.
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
    /// One peak per time bin, or consecutive min/max pairs when paired.
    Graph {
        bars: Vec<(u8, Tone)>,
        paired: bool,
        ref_line: Option<u8>,
    },
    /// Discrete per-core utilization. Span columns are core slots (0..16).
    Cores(Vec<(u8, Tone)>),
    Section,
    /// A device label followed by readings aligned to shared column ends.
    Hardware,
    Percentiles,
    /// Large frame rate with output rate and frame time.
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
/// the middle of the top (pipelines' progress, [`show_progress`]), and the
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

/// Authoritative swapchain output parameters observed on presenter creation,
/// resize, or active Progress Present frames (`0` = not yet supplied by a
/// presenter). Used off-Present to size retained `Surface::Progress` packets
/// and encode legacy fallback buffers with exact format & HDR parameters.
static PROGRESS_OUTPUT_WH: AtomicU64 = AtomicU64::new(0);
static PROGRESS_OUTPUT_FMT: AtomicI32 = AtomicI32::new(0);
static PROGRESS_OUTPUT_HDR: AtomicU32 = AtomicU32::new(0);
/// Monotonic non-zero sequence bumped on every Progress content, output
/// `(wh, fmt, hdr)`, or renderer-mode transition so out-of-order builds never
/// commit stale geometry and failed legacy builds suppress redundant retries
/// until state actually changes.
static PROGRESS_CHANGE_SEQ: AtomicU64 = AtomicU64::new(1);
/// `PROGRESS_CHANGE_SEQ` value whose legacy build failed (`LegacyBuild::Clear`);
/// `0` = none. Suppresses per-frame Present re-wakes while unchanged.
static LEGACY_PROGRESS_FAILED_SEQ: AtomicU64 = AtomicU64::new(0);

#[inline]
fn bump_progress_change_seq() -> u64 {
    let next = PROGRESS_CHANGE_SEQ.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
    if next == 0 {
        PROGRESS_CHANGE_SEQ.fetch_add(1, Ordering::AcqRel).wrapping_add(1)
    } else {
        next
    }
}

#[inline]
fn should_wake_legacy_progress(cur_seq: u64, failed_seq: u64) -> bool {
    failed_seq == 0 || cur_seq != failed_seq
}

#[cfg(test)]
pub(super) static PROGRESS_TEST_LOCK: Mutex<()> = Mutex::new(());

#[inline]
fn pack_u32_pair(a: u32, b: u32) -> u64 {
    (u64::from(a) << 32) | u64::from(b)
}

#[inline]
fn unpack_u32_pair(v: u64) -> (u32, u32) {
    ((v >> 32) as u32, (v & 0xFFFF_FFFF) as u32)
}

/// Record authoritative swapchain `(format, width, height)` on cold presenter
/// creation or resize and wake off-Present Progress rebuild if Progress is shown.
pub(crate) fn set_output_state(
    format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT,
    width: u32,
    height: u32,
) {
    let wh = pack_u32_pair(width, height);
    let hdr_bits = crate::hdr::panel_look();
    let prev_wh = PROGRESS_OUTPUT_WH.swap(wh, Ordering::AcqRel);
    let prev_fmt = PROGRESS_OUTPUT_FMT.swap(format.0, Ordering::AcqRel);
    let prev_hdr = PROGRESS_OUTPUT_HDR.swap(hdr_bits, Ordering::AcqRel);
    if prev_wh != wh || prev_fmt != format.0 || prev_hdr != hdr_bits {
        bump_progress_change_seq();
        if visible().has_progress() {
            batch::wake_progress_republish_nonblocking();
        }
    }
}

/// Lock-free Present-path observation of `(format, width, height, hdr_bits)`
/// invoked ONLY while `vis.has_progress()` is true (never on hidden frames).
pub(crate) fn note_progress_present_output(
    format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT,
    width: u32,
    height: u32,
) {
    let wh = pack_u32_pair(width, height);
    let hdr_bits = crate::hdr::panel_look();
    let changed = PROGRESS_OUTPUT_WH.load(Ordering::Acquire) != wh
        || PROGRESS_OUTPUT_FMT.load(Ordering::Acquire) != format.0
        || PROGRESS_OUTPUT_HDR.load(Ordering::Acquire) != hdr_bits;
    if changed {
        PROGRESS_OUTPUT_WH.store(wh, Ordering::Release);
        PROGRESS_OUTPUT_FMT.store(format.0, Ordering::Release);
        PROGRESS_OUTPUT_HDR.store(hdr_bits, Ordering::Release);
        bump_progress_change_seq();
        batch::wake_progress_republish_nonblocking();
    }
}
/// Visibility bitmask packed into a single `AtomicU32` so Present reads ONE
/// acquire atomic and skips all overlay/HUD/telemetry work when zero.
pub(crate) const VIS_BOOT: u32 = 1 << 0;
pub(crate) const VIS_MENU: u32 = 1 << 1;
pub(crate) const VIS_HUD_BAR: u32 = 1 << 2;
pub(crate) const VIS_HUD_CORNER: u32 = 1 << 3;
pub(crate) const VIS_PROGRESS: u32 = 1 << 4;
pub(crate) const VIS_NOTICE: u32 = 1 << 5;
/// Set whenever `perf::mode() != Mode::Off` (even before the first panel publishes).
pub(crate) const VIS_HUD_ACTIVE: u32 = 1 << 6;
/// Set whenever `perf::mode()` is `Standard` or `Full` (enables delivery/thread timing).
pub(crate) const VIS_HUD_DETAILED: u32 = 1 << 7;

const VIS_PANELS_MASK: u32 = VIS_MENU | VIS_HUD_BAR | VIS_HUD_CORNER | VIS_PROGRESS | VIS_NOTICE;

/// Snapshot of [`VISIBLE`] taken once at Present entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Visible(u32);

impl Visible {
    #[inline]
    pub(crate) const fn empty(self) -> bool {
        self.0 == 0
    }

    #[inline]
    pub(crate) const fn boot(self) -> bool {
        self.0 & VIS_BOOT != 0
    }

    #[inline]
    pub(crate) const fn has_panels(self) -> bool {
        self.0 & VIS_PANELS_MASK != 0
    }

    #[inline]
    pub(crate) const fn has_hud(self) -> bool {
        self.0 & VIS_HUD_ACTIVE != 0
    }

    #[inline]
    pub(crate) const fn has_hud_panel(self) -> bool {
        self.0 & (VIS_HUD_BAR | VIS_HUD_CORNER) != 0
    }

    #[inline]
    pub(crate) const fn has_hud_detailed(self) -> bool {
        self.0 & VIS_HUD_DETAILED != 0
    }

    #[inline]
    pub(crate) const fn has_progress(self) -> bool {
        self.0 & VIS_PROGRESS != 0
    }

    #[inline]
    pub(crate) const fn has_menu(self) -> bool {
        self.0 & VIS_MENU != 0
    }
}

struct VisibleMask(AtomicU32);

impl VisibleMask {
    const fn new() -> Self {
        Self(AtomicU32::new(0))
    }

    fn update(&self, set: u32, clear: u32) {
        let mut cur = self.0.load(Ordering::Acquire);
        loop {
            let next = (cur & !clear) | set;
            if next == cur {
                return;
            }
            match self.0.compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return,
                Err(actual) => cur = actual,
            }
        }
    }

    #[inline]
    fn load(&self) -> Visible {
        Visible(self.0.load(Ordering::Acquire))
    }
}

/// Single acquire-read visibility mask for the Present hot path.
static VISIBLE: VisibleMask = VisibleMask::new();
static NUMBER: AtomicU64 = AtomicU64::new(0);

/// Atomically sets bits in `set` and clears bits in `clear` on [`VISIBLE`].
pub(crate) fn update_visible(set: u32, clear: u32) {
    VISIBLE.update(set, clear);
}

/// Single Acquire load of all active overlay/boot/HUD visibility bits.
#[inline]
pub(crate) fn visible() -> Visible {
    VISIBLE.load()
}

const fn place_bit(place: Place) -> u32 {
    match place {
        Place::Middle => VIS_MENU,
        Place::Corner => VIS_HUD_CORNER,
        Place::Top => VIS_PROGRESS,
        Place::Bar => VIS_HUD_BAR,
    }
}

fn put(place: Place, panel: Panel) {
    let slot = &SLOTS[place as usize];
    let number = NUMBER.fetch_add(1, Ordering::Relaxed) + 1;
    let mut guard = slot.panel.lock().unwrap_or_else(|e| e.into_inner());
    *guard = Some((number, panel));
    slot.shown.store(true, Ordering::Release);
    update_visible(place_bit(place), 0);
}

fn take_away(place: Place) {
    let slot = &SLOTS[place as usize];
    let _guard = slot.panel.lock().unwrap_or_else(|e| e.into_inner());
    slot.shown.store(false, Ordering::Release);
    if place == Place::Bar {
        BAR_PIXEL_H.store(0, Ordering::Release);
    }
    update_visible(0, place_bit(place));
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

struct ProgressState {
    generation: u64,
    active: bool,
    made: u64,
    total: u64,
    fallback_panel: Option<std::sync::Arc<Panel>>,
    /// `(generation, (back_w, back_h, dpi, client_h))` of the last published
    /// retained `Surface::Progress` packet.
    retained_published: Option<(u64, (u32, u32, u32, u32))>,
}

static PROGRESS_STATE: Mutex<ProgressState> = Mutex::new(ProgressState {
    generation: 0,
    active: false,
    made: 0,
    total: 0,
    fallback_panel: None,
    retained_published: None,
});

fn resolve_retained_progress_output() -> (u32, u32, u32, u32) {
    let packed = PROGRESS_OUTPUT_WH.load(Ordering::Acquire);
    let (aw, ah) = unpack_u32_pair(packed);
    let (back_w, back_h) = if aw > 0 && ah > 0 {
        (aw, ah)
    } else {
        perf::output_size_public().unwrap_or((1920, 1080))
    };
    let (dpi, client_h) = crate::host::shown_dpi().unwrap_or((96, back_h.max(1080)));
    (back_w, back_h, dpi, client_h)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProgressCommitCheck {
    Commit,
    Hidden,
    Superseded,
}

fn check_progress_commit(
    active: bool,
    current_gen: u64,
    built_gen: u64,
    current_seq: u64,
    built_seq: u64,
    mode_matches: bool,
) -> ProgressCommitCheck {
    if !active {
        ProgressCommitCheck::Hidden
    } else if current_gen != built_gen || current_seq != built_seq || !mode_matches {
        ProgressCommitCheck::Superseded
    } else {
        ProgressCommitCheck::Commit
    }
}

/// Publish lightweight background pipeline compilation progress state from the
/// compile-gate thread (`pipeline::make::progress`) and wake `larp-ui-prep` to
/// build the retained packet or legacy upload off-thread.
///
/// Never rasterizes, allocates GPU uploads, queries Win32 DPI, or blocks behind
/// `larp-ui-prep`, so input-gate release (`HOLD`) can never be delayed by UI work.
pub(crate) fn show_progress(made: u64, total: u64, fallback_panel: impl FnOnce() -> Panel) {
    let panel = std::sync::Arc::new(fallback_panel());
    {
        let mut st = PROGRESS_STATE.lock().unwrap_or_else(|e| e.into_inner());
        st.generation = st.generation.wrapping_add(1);
        st.active = true;
        st.made = made;
        st.total = total;
        st.fallback_panel = Some(panel);
        bump_progress_change_seq();
        LEGACY_PROGRESS_FAILED_SEQ.store(0, Ordering::Release);
        update_visible(VIS_PROGRESS, 0);
    }
    batch::wake_progress_republish_nonblocking();
}

/// Hides the background pipeline compilation progress strip from the next present on.
/// Brief pointer-swap critical section only (never waits on `larp-ui-prep` builds).
pub(crate) fn hide_progress() {
    let (old_panel, displaced_legacy) = {
        let mut st = PROGRESS_STATE.lock().unwrap_or_else(|e| e.into_inner());
        st.generation = st.generation.wrapping_add(1);
        st.active = false;
        let old_panel = st.fallback_panel.take();
        st.retained_published = None;
        bump_progress_change_seq();
        LEGACY_PROGRESS_FAILED_SEQ.store(0, Ordering::Release);
        after_sunset::clear_packet(batch::Surface::Progress);
        let displaced_legacy = copy::clear_legacy_progress_deferred();
        take_away(Place::Top);
        (old_panel, displaced_legacy)
    };
    drop(old_panel);
    drop(displaced_legacy);
    let _ = batch::take_progress_republish_pending();
}

/// Off-Present rebuild of the active Progress surface executed exclusively on
/// the single fallback `larp-ui-prep` worker (`PrepJob::ProgressRepublish`).
/// Performs all DPI lookup, packet building, rasterization, GPU upload
/// allocation, and encoding outside `PROGRESS_STATE`, then validates both
/// compilation generation and `PROGRESS_CHANGE_SEQ` at commit so out-of-order
/// resizes, hides, or mode changes can never commit stale geometry.
pub(crate) fn republish_progress_off_present() {
    for _attempt in 0..3 {
        let seq = PROGRESS_CHANGE_SEQ.load(Ordering::Acquire);
        let snap = {
            let st = PROGRESS_STATE.lock().unwrap_or_else(|e| e.into_inner());
            if !st.active {
                return;
            }
            (
                st.generation,
                st.made,
                st.total,
                st.fallback_panel.clone(),
                st.retained_published,
            )
        };
        let (epoch, made, total, fallback_panel, prev_retained) = snap;
        if !batch::use_legacy_fallback() {
            let output = resolve_retained_progress_output();
            if prev_retained == Some((epoch, output))
                && PROGRESS_CHANGE_SEQ.load(Ordering::Acquire) == seq
                && after_sunset::published_version(batch::Surface::Progress) != 0
                && copy::legacy_progress_version() == 0
            {
                return;
            }
            let pkt = after_sunset::build_progress_packet(made, total, output.0, output.1, output.2, output.3);
            let displaced = {
                let mut st = PROGRESS_STATE.lock().unwrap_or_else(|e| e.into_inner());
                let cur_seq = PROGRESS_CHANGE_SEQ.load(Ordering::Acquire);
                match check_progress_commit(st.active, st.generation, epoch, cur_seq, seq, !batch::use_legacy_fallback()) {
                    ProgressCommitCheck::Hidden => return,
                    ProgressCommitCheck::Superseded => continue,
                    ProgressCommitCheck::Commit => {
                        after_sunset::publish_packet(batch::Surface::Progress, pkt);
                        st.retained_published = Some((epoch, output));
                        LEGACY_PROGRESS_FAILED_SEQ.store(0, Ordering::Release);
                        update_visible(VIS_PROGRESS, 0);
                        copy::clear_legacy_progress_deferred()
                    }
                }
            };
            drop(displaced);
            return;
        }

        let Some(panel) = fallback_panel else {
            return;
        };
        match copy::build_legacy_progress_off_present(&panel) {
            copy::LegacyBuild::RetryChanged => continue,
            copy::LegacyBuild::Defer => {
                let mut st = PROGRESS_STATE.lock().unwrap_or_else(|e| e.into_inner());
                let cur_seq = PROGRESS_CHANGE_SEQ.load(Ordering::Acquire);
                match check_progress_commit(st.active, st.generation, epoch, cur_seq, seq, batch::use_legacy_fallback()) {
                    ProgressCommitCheck::Hidden => return,
                    ProgressCommitCheck::Superseded => continue,
                    ProgressCommitCheck::Commit => {
                        after_sunset::clear_packet(batch::Surface::Progress);
                        st.retained_published = None;
                        return;
                    }
                }
            }
            copy::LegacyBuild::Clear => {
                let (retry, displaced) = {
                    let mut st = PROGRESS_STATE.lock().unwrap_or_else(|e| e.into_inner());
                    let cur_seq = PROGRESS_CHANGE_SEQ.load(Ordering::Acquire);
                    match check_progress_commit(
                        st.active,
                        st.generation,
                        epoch,
                        cur_seq,
                        seq,
                        batch::use_legacy_fallback(),
                    ) {
                        ProgressCommitCheck::Hidden => (false, None),
                        ProgressCommitCheck::Superseded => (true, None),
                        ProgressCommitCheck::Commit => {
                            LEGACY_PROGRESS_FAILED_SEQ.store(seq, Ordering::Release);
                            after_sunset::clear_packet(batch::Surface::Progress);
                            st.retained_published = None;
                            (false, copy::clear_legacy_progress_deferred())
                        }
                    }
                };
                drop(displaced);
                if !retry {
                    return;
                }
            }
            copy::LegacyBuild::Ready(ready) => {
                let (retry, displaced) = {
                    let mut st = PROGRESS_STATE.lock().unwrap_or_else(|e| e.into_inner());
                    let cur_seq = PROGRESS_CHANGE_SEQ.load(Ordering::Acquire);
                    match check_progress_commit(
                        st.active,
                        st.generation,
                        epoch,
                        cur_seq,
                        seq,
                        batch::use_legacy_fallback(),
                    ) {
                        ProgressCommitCheck::Hidden => (false, Some(ready)),
                        ProgressCommitCheck::Superseded => (true, Some(ready)),
                        ProgressCommitCheck::Commit => {
                            LEGACY_PROGRESS_FAILED_SEQ.store(0, Ordering::Release);
                            after_sunset::clear_packet(batch::Surface::Progress);
                            st.retained_published = None;
                            update_visible(VIS_PROGRESS, 0);
                            (false, copy::install_legacy_progress_deferred(ready))
                        }
                    }
                };
                drop(displaced);
                if !retry {
                    return;
                }
            }
        }
    }
    batch::wake_progress_republish_nonblocking();
}

/// Route fallback transition through the single `FALLBACK_COORD` progress worker
/// so host and FG coordinators never run concurrent progress rebuilds.
pub(crate) fn republish_progress_on_fallback() {
    bump_progress_change_seq();
    LEGACY_PROGRESS_FAILED_SEQ.store(0, Ordering::Release);
    if visible().has_progress() {
        batch::wake_progress_republish_nonblocking();
    }
}

/// Route retained-ready transition through the single `FALLBACK_COORD` progress
/// worker so host and FG coordinators never run concurrent progress rebuilds.
pub(crate) fn republish_progress_on_retained_ready() {
    bump_progress_change_seq();
    LEGACY_PROGRESS_FAILED_SEQ.store(0, Ordering::Release);
    if visible().has_progress() {
        batch::wake_progress_republish_nonblocking();
    }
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
const CONSOLE_BG: [u8; 3] = [20, 12, 17];
const SAM_BG: [u8; 3] = [14, 34, 22];
const WARN_BG: [u8; 3] = [38, 28, 10];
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
        HudToken::Text { text, gap_before, .. } => u32::from(*gap_before) + hud::slot(text),
        HudToken::Pill { text, gap_before, .. } => u32::from(*gap_before) + hud::slot(text) + 14,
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
        Band::Load { .. } => look.row + 2,
        Band::Section | Band::Percentiles => look.row + 6,
        Band::Cores(_) => 3 * look.row,
        Band::Title => TITLE_H,
        Band::Rule => RULE_H,
        Band::Graph { .. } => 4 * look.row,
        Band::Bars(_) | Band::Head => 2 * look.row,
        Band::Meter { thick, .. } | Band::DualMeter { thick, .. } => u32::from(*thick) + 5,
        Band::HudBar { .. } => HUD_BAR_H,
        Band::Footer => look.row + 4,
        Band::PoolRow { .. } => look.row.saturating_sub(2).max(18),
        Band::Hardware | Band::Plain | Band::Selected | Band::MenuRow { .. } | Band::Inspector { .. } => look.row,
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
    if matches!(panel.rows.first().map(|r| &r.band), Some(Band::Head | Band::Columns(_) | Band::HudBar { .. })) {
        return hud::raster(panel, look);
    }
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
            Band::Plain => {}
            // Performance bands are rendered together by hud::raster above.
            Band::DualMeter { .. } | Band::PoolRow { .. } | Band::HudBar { .. }
            | Band::Columns(_) | Band::Load { .. } | Band::Graph { .. } | Band::Head
            | Band::Cores(_) | Band::Section | Band::Hardware | Band::Percentiles => {}
        }

        let at = y + rh.saturating_sub(GLYPH_H) / 2;
        for span in &row.spans {
            texts.push((
                look.margin + u32::from(span.column) * CELL_W,
                at,
                max_grid_x,
                1,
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
    // Antialiasing reuses many colours on nonadjacent pixels. Keep exact
    // RGB matches for this upload only, so a change of UI white takes
    // effect on the next picture. The sentinel is outside 24-bit RGB.
    let mut coloured = if texel == Texel::Pq10 { vec![(u32::MAX, 0u32); 1024] } else { Vec::new() };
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
                            let slot = &mut coloured[(key.wrapping_mul(0x9E37_79B9) >> 22) as usize];
                            if slot.0 != key {
                                *slot = (key, crate::hdr::panel_colour(r, g, b));
                            }
                            slot.1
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

pub(crate) use copy::{
    Held, LegacyProgressCopy, LegacyProgressPeek, copy_legacy_progress, legacy_progress_version, peek_legacy_progress,
    record_filtered,
};

/// The copy of the drawn panel into the back buffer (D3D12).
mod copy {
    use std::sync::{Arc, Mutex};
    use std::sync::atomic::{AtomicU64, Ordering};

    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::*;

    use super::{
        BAR_PIXEL_H, Band, BarAlign, BarEdge, Corner, Look, PLACES, Panel, Place, SLOTS, Texel, bar_align, bar_edge,
        corner, encode, hud_bar_natural_width, picture, scale, size, user_scale_eighths,
    };

    /// Result of `record_filtered`: fence-held upload tokens plus the exact
    /// frame-local screen rects `[bar, corner]` recorded into this command list.
    pub(crate) struct RecordedLegacy {
        pub(crate) panels: Option<Vec<Held>>,
        pub(crate) hud_rects: [Option<super::batch::Rect>; 2],
    }

    /// Validated off-Present legacy fallback progress upload buffer + placement
    /// metadata. Present reuses its cached handle across steady-state frames
    /// without lock, replacement, or retirement whenever `version` matches
    /// [`legacy_progress_version`], and retires replaced handles off-Present
    /// via `larp-ui-retire`.
    #[derive(Clone)]
    pub(crate) struct LegacyProgressCopy {
        version: u64,
        resource: ID3D12Resource,
        footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
        inset: u32,
        output_w: u32,
        output_h: u32,
        format: i32,
        hdr_bits: u32,
    }

    // SAFETY: `ID3D12Resource` is free-threaded.
    unsafe impl Send for LegacyProgressCopy {}
    unsafe impl Sync for LegacyProgressCopy {}

    impl LegacyProgressCopy {
        #[inline]
        pub(crate) fn version(&self) -> u64 {
            self.version
        }

        #[inline]
        pub(crate) fn matches(&self, format: DXGI_FORMAT, width: u32, height: u32, hdr_bits: u32) -> bool {
            let f = self.footprint.Footprint;
            self.format == format.0
                && self.output_w == width
                && self.output_h == height
                && self.hdr_bits == hdr_bits
                && f.Width <= width
                && f.Height <= height
        }

        #[inline]
        pub(crate) fn into_resource(self) -> ID3D12Resource {
            self.resource
        }
    }

    pub(crate) enum LegacyProgressPeek {
        Ready(LegacyProgressCopy),
        Contended,
        Unavailable,
    }

    static LEGACY_PROGRESS_SEQ: AtomicU64 = AtomicU64::new(1);
    /// Current published legacy progress version (`0` = hidden / unavailable).
    static LEGACY_PROGRESS_CUR_VER: AtomicU64 = AtomicU64::new(0);
    static LEGACY_PROGRESS_READY: Mutex<Option<Arc<LegacyProgressCopy>>> = Mutex::new(None);

    /// Single Acquire load of the current published legacy progress version (`0` if none).
    #[inline]
    pub(crate) fn legacy_progress_version() -> u64 {
        LEGACY_PROGRESS_CUR_VER.load(Ordering::Acquire)
    }

    pub(super) enum LegacyBuild {
        Ready(Arc<LegacyProgressCopy>),
        RetryChanged,
        Defer,
        Clear,
    }

    pub(super) fn clear_legacy_progress_deferred() -> Option<Arc<LegacyProgressCopy>> {
        LEGACY_PROGRESS_CUR_VER.store(0, Ordering::Release);
        LEGACY_PROGRESS_READY.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    pub(super) fn install_legacy_progress_deferred(ready: Arc<LegacyProgressCopy>) -> Option<Arc<LegacyProgressCopy>> {
        let version = ready.version;
        let hdr_bits = ready.hdr_bits;
        let old = LEGACY_PROGRESS_READY
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .replace(ready);
        super::PROGRESS_OUTPUT_HDR.store(hdr_bits, Ordering::Release);
        LEGACY_PROGRESS_CUR_VER.store(version, Ordering::Release);
        old
    }

    /// Resolve the consistent texel encoding for `(format, hdr_bits)` and
    /// confirm `post_hdr_bits == pre_hdr_bits` so a mid-encode SDR<->PQ or
    /// UI-white transition can never publish mismatched pixels under the wrong key.
    pub(super) fn validate_legacy_encoding_key(
        format: DXGI_FORMAT,
        pre_hdr_bits: u32,
        post_hdr_bits: u32,
    ) -> Option<Texel> {
        if pre_hdr_bits != post_hdr_bits {
            return None;
        }
        texel_for_pq(format, pre_hdr_bits != 0)
    }

    /// Rasterize and encode the legacy progress panel completely off-Present
    /// (and outside `PROGRESS_STATE`) using a single consistent pre/post HDR
    /// transfer key and authoritative swapchain `(format, width, height)`.
    pub(super) fn build_legacy_progress_off_present(panel: &Panel) -> LegacyBuild {
        let fmt_raw = super::PROGRESS_OUTPUT_FMT.load(Ordering::Acquire);
        let wh_packed = super::PROGRESS_OUTPUT_WH.load(Ordering::Acquire);
        let (width, height) = super::unpack_u32_pair(wh_packed);
        if fmt_raw == 0 || width == 0 || height == 0 {
            return LegacyBuild::Defer;
        }
        let format = DXGI_FORMAT(fmt_raw);
        // Capture the complete HDR/PQ key BEFORE selecting `texel` so `Pq10` vs
        // `Rgb10a2` and `hdr_bits` are strictly derived from the same snapshot.
        let hdr_bits = crate::hdr::panel_look();
        let Some(texel) = texel_for_pq(format, hdr_bits != 0) else {
            return LegacyBuild::Clear;
        };
        let Some(host) = crate::host::host_if_initialized() else {
            return LegacyBuild::Defer;
        };
        const AT_96_DPI: f32 = 0.75;
        let (dpi, client_height) = crate::host::shown_dpi().unwrap_or((96, height));
        let stretch = if client_height > 0 { height as f32 / client_height as f32 } else { 1.0 };
        let base = ((dpi as f32 / 96.0 * AT_96_DPI * stretch * 8.0).round() / 8.0).clamp(0.5, 4.0);
        let (w, h) = size(panel, &Look::corner(base));
        let Some(look) = fit_card(base, w, h, width, height) else {
            return LegacyBuild::Clear;
        };
        let picture = super::raster(panel, look);
        let pitch = (picture.width as u64 * texel.bytes() as u64)
            .next_multiple_of(u64::from(D3D12_TEXTURE_DATA_PITCH_ALIGNMENT));
        let Some((resource, data)) = host.upload_buffer(crate::hostmem::Pool::Upload, pitch * u64::from(picture.height))
        else {
            return LegacyBuild::Clear;
        };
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
        // SAFETY: `data` points to the mapped upload buffer of `pitch * picture.height` bytes.
        unsafe { encode(&picture, texel, data, pitch as usize) };
        // Discard and retry if HDR state, paper white, format, or swapchain size
        // changed while we were rasterizing/encoding.
        let post_hdr_bits = crate::hdr::panel_look();
        if validate_legacy_encoding_key(format, hdr_bits, post_hdr_bits).is_none()
            || super::PROGRESS_OUTPUT_FMT.load(Ordering::Acquire) != fmt_raw
            || super::PROGRESS_OUTPUT_WH.load(Ordering::Acquire) != wh_packed
        {
            return LegacyBuild::RetryChanged;
        }
        let version = LEGACY_PROGRESS_SEQ.fetch_add(1, Ordering::Relaxed);
        LegacyBuild::Ready(Arc::new(LegacyProgressCopy {
            version,
            resource,
            footprint,
            inset: look.px(CORNER_INSET),
            output_w: width,
            output_h: height,
            format: format.0,
            hdr_bits,
        }))
    }

    /// Non-blocking Present-thread peek of the latest off-Present legacy
    /// progress snapshot. Updates authoritative output atomics and wakes
    /// off-Present rebuild whenever format, size, or HDR state changed.
    pub(crate) fn peek_legacy_progress(
        format: DXGI_FORMAT,
        width: u32,
        height: u32,
        hdr_bits: u32,
    ) -> LegacyProgressPeek {
        super::note_progress_present_output(format, width, height);
        let cur_seq = super::PROGRESS_CHANGE_SEQ.load(Ordering::Acquire);
        let failed_seq = super::LEGACY_PROGRESS_FAILED_SEQ.load(Ordering::Acquire);
        if LEGACY_PROGRESS_CUR_VER.load(Ordering::Acquire) == 0 {
            if super::should_wake_legacy_progress(cur_seq, failed_seq) {
                super::batch::wake_progress_republish_nonblocking();
            }
            return LegacyProgressPeek::Unavailable;
        }
        match LEGACY_PROGRESS_READY.try_lock() {
            Err(_) => LegacyProgressPeek::Contended,
            Ok(guard) => {
                if let Some(ready) = guard.as_ref()
                    && ready.matches(format, width, height, hdr_bits)
                {
                    let copy = (**ready).clone();
                    drop(guard);
                    LegacyProgressPeek::Ready(copy)
                } else {
                    drop(guard);
                    if super::should_wake_legacy_progress(cur_seq, failed_seq) {
                        super::batch::wake_progress_republish_nonblocking();
                    }
                    LegacyProgressPeek::Unavailable
                }
            }
        }
    }

    /// Record a zero-allocation `CopyTextureRegion` for a validated off-Present
    /// legacy progress snapshot, avoiding the exact frame-local HUD rects
    /// recorded into this command list. Always returns the owned `ID3D12Resource`
    /// so the caller pins and retires it off-Present.
    pub(crate) fn copy_legacy_progress(
        list: &ID3D12GraphicsCommandList,
        back: &ID3D12Resource,
        width: u32,
        height: u32,
        hud_rects: &[Option<super::batch::Rect>; 2],
        copy_src: LegacyProgressCopy,
    ) -> ID3D12Resource {
        let f = copy_src.footprint.Footprint;
        let gap = (copy_src.inset / 2).max(8);
        let mut avoid = [super::batch::Rect::default(); 2];
        let mut avoid_n = 0usize;
        for rect in hud_rects.iter().flatten() {
            avoid[avoid_n] = *rect;
            avoid_n += 1;
        }
        let dst = super::after_sunset::resolve_progress_rect_avoiding(
            f.Width,
            f.Height,
            copy_src.inset,
            gap,
            width,
            height,
            &avoid[..avoid_n],
        );
        if !dst.is_empty()
            && dst.x.saturating_add(f.Width) <= width
            && dst.y.saturating_add(f.Height) <= height
        {
            let from = D3D12_TEXTURE_COPY_LOCATION {
                // SAFETY: borrowed pointer; returned `ID3D12Resource` is pinned in `Hold.legacy_progress`.
                pResource: unsafe { std::mem::transmute_copy(&copy_src.resource) },
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: copy_src.footprint,
                },
            };
            let to = D3D12_TEXTURE_COPY_LOCATION {
                // SAFETY: borrowed pointer to active swapchain back buffer.
                pResource: unsafe { std::mem::transmute_copy(back) },
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
            };
            // SAFETY: open direct command list; `back` is in `COPY_DEST` and fits `(dst.x, dst.y, f.Width, f.Height)`.
            unsafe { list.CopyTextureRegion(&to, dst.x, dst.y, 0, &from, None) };
        }
        copy_src.into_resource()
    }

    /// A reusable upload buffer with its persistent CPU mapping.
    /// Safe to overwrite only when `Arc::get_mut` succeeds (no in-flight
    /// command list on either the main queue or the frame-gen queue holds it).
    struct UploadSlot {
        resource: ID3D12Resource,
        data: *mut u8,
        capacity: u64,
    }
    // SAFETY: D3D12 resources and persistent upload mappings are free-threaded;
    // writes happen exclusively under `DRAWN` lock after `Arc::get_mut` proves
    // sole ownership with Acquire synchronization against prior retirements.
    unsafe impl Send for UploadSlot {}
    unsafe impl Sync for UploadSlot {}

    /// Token returned to callers (`host.rs`, `dlssfg.rs`) so their retire
    /// queues keep the upload buffer alive until the GPU finishes reading it.
    #[allow(dead_code)]
    pub(crate) struct Held(Arc<UploadSlot>);

    /// Maximum idle/in-flight upload buffers retained per overlay place.
    const POOL_CAP: usize = 4;

    /// Pops an idle pooled slot (`Arc::get_mut().is_some()`) whose capacity fits
    /// `[need, max(2 * need, 64 KiB)]`, returning `None` when a fresh upload
    /// buffer must be allocated.
    pub(super) fn pop_reusable_slot<T>(
        pool: &mut Vec<Arc<T>>,
        need: u64,
        capacity_of: impl Fn(&T) -> u64,
    ) -> Option<Arc<T>> {
        let max_fit = need.saturating_mul(2).max(64 * 1024);
        let idx = pool.iter_mut().position(|s| {
            let cap = capacity_of(s);
            cap >= need && cap <= max_fit && Arc::get_mut(s).is_some()
        })?;
        Some(pool.swap_remove(idx))
    }

    /// Returns `old` into `pool` (bounded to `POOL_CAP`), evicting a mismatched
    /// idle slot if `pool` is full so size changes still converge to steady reuse.
    pub(super) fn return_slot<T>(pool: &mut Vec<Arc<T>>, old: Arc<T>, need: u64, capacity_of: impl Fn(&T) -> u64) {
        if pool.len() < POOL_CAP {
            pool.push(old);
            return;
        }
        let max_fit = need.saturating_mul(2).max(64 * 1024);
        if let Some(evict) = pool.iter_mut().position(|s| {
            let cap = capacity_of(s);
            (cap < need || cap > max_fit) && Arc::get_mut(s).is_some()
        }) {
            pool[evict] = old;
        }
    }

    struct Drawn {
        output: (u32, u32, i32, Texel, u32, u32),
        buffer: Option<(Arc<UploadSlot>, D3D12_PLACED_SUBRESOURCE_FOOTPRINT)>,
        pool: Vec<Arc<UploadSlot>>,
        backgrounds: super::blend::Backgrounds,
        number: u64,
        inset: u32,
        /// For `Place::Bar`, which edge its accent rail was drawn for.
        bar_top: bool,
    }

    impl Drawn {
        /// Acquires an upload slot of at least `need` bytes, reusing an idle
        /// pooled slot when available instead of calling `CreateCommittedResource`.
        fn take_slot(&mut self, host: &crate::host::Host, need: u64) -> Option<Arc<UploadSlot>> {
            if let Some((old, _)) = self.buffer.take() {
                return_slot(&mut self.pool, old, need, |s| s.capacity);
            }
            if let Some(slot) = pop_reusable_slot(&mut self.pool, need, |s| s.capacity) {
                return Some(slot);
            }
            let (resource, data) = host.upload_buffer(crate::hostmem::Pool::Upload, need)?;
            Some(Arc::new(UploadSlot { resource, data, capacity: need }))
        }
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

    fn fit_card(base: f32, w: u32, h: u32, width: u32, available: u32) -> Option<Look> {
        // Keep the usual eighth steps. For a tall Combined card on a
        // small output, allow one final exact fit below the normal floor.
        let fit = (width as f32 / (w + 2 * CORNER_INSET) as f32)
            .min(available as f32 / (h + 2 * CORNER_INSET) as f32);
        let cap = if fit < 0.375 { fit } else { (fit * 8.).floor() / 8. };
        (cap >= 0.125).then(|| Look::corner(base.min(cap)))
    }

    #[test]
    fn tall_card_fits_above_the_bar_at_minimum_resolution() {
        let look = fit_card(0.75, 960, 909, 640, 360 - 24);
        let look = look.expect("combined card");
        assert!(look.px(909 + 2 * CORNER_INSET) <= 336);
        assert!(look.px(960 + 2 * CORNER_INSET) <= 640);
    }

    static DRAWN: [Mutex<Option<Drawn>>; 4] = [const { Mutex::new(None) }; 4];

    fn texel_for_pq(format: DXGI_FORMAT, back_is_pq: bool) -> Option<Texel> {
        Some(match format {
            DXGI_FORMAT_R8G8B8A8_UNORM => Texel::Rgba8,
            DXGI_FORMAT_B8G8R8A8_UNORM => Texel::Bgra8,
            DXGI_FORMAT_R10G10B10A2_UNORM if back_is_pq => Texel::Pq10,
            DXGI_FORMAT_R10G10B10A2_UNORM => Texel::Rgb10a2,
            DXGI_FORMAT_R16G16B16A16_FLOAT => Texel::Rgba16f,
            _ => return None,
        })
    }

    fn texel(format: DXGI_FORMAT) -> Option<Texel> {
        texel_for_pq(format, crate::hdr::back_is_pq())
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record_filtered(
        host: &crate::host::Host,
        list: &ID3D12GraphicsCommandList,
        back: &ID3D12Resource,
        format: DXGI_FORMAT,
        width: u32,
        height: u32,
        skip_hud: bool,
        skip_progress: bool,
        skip_menu: bool,
    ) -> RecordedLegacy {
        let mut hud_rects = [None; 2];
        if !skip_hud {
            BAR_PIXEL_H.store(0, Ordering::Release);
        }
        let Some(texel) = texel(format) else {
            return RecordedLegacy { panels: None, hud_rects };
        };
        // Draw Bar before Corner so `BAR_PIXEL_H` is fresh for corner clearance.
        let order = [Place::Top, Place::Bar, Place::Corner, Place::Middle];
        // One preference per present, even while the menu is being edited.
        let fade = super::perf::fade();
        let mut buffers = Vec::new();
        for place in order {
            let allowed = match place {
                Place::Bar | Place::Corner if skip_hud => false,
                Place::Top if skip_progress => false,
                Place::Middle if skip_menu => false,
                _ => SLOTS[place as usize].shown.load(Ordering::Acquire),
            };
            if !allowed {
                continue;
            }
            if let Some((held, rect)) = record_one(host, list, back, format, texel, width, height, place, fade) {
                if place == Place::Bar {
                    hud_rects[0] = Some(rect);
                } else if place == Place::Corner {
                    hud_rects[1] = Some(rect);
                }
                buffers.push(held);
            }
        }
        let _ = PLACES;
        RecordedLegacy {
            panels: (!buffers.is_empty()).then_some(buffers),
            hud_rects,
        }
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
        fade: u8,
    ) -> Option<(Held, super::batch::Rect)> {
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
            pool: Vec::new(),
            backgrounds: Default::default(),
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
                let clearance = if place == Place::Corner {
                    BAR_PIXEL_H.load(Ordering::Acquire) + 8
                } else {
                    0
                };
                let (w, h) = size(panel, &Look::corner(base));
                fit_card(base, w, h, width, height.saturating_sub(clearance))
            }
        };
        if let Some((number, picture, look)) = picture(place, d.number, look_of) {
            let pitch = (picture.width as u64 * texel.bytes() as u64)
                .next_multiple_of(u64::from(D3D12_TEXTURE_DATA_PITCH_ALIGNMENT));
            let need = pitch * u64::from(picture.height);
            let slot = d.take_slot(host, need)?;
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
            // SAFETY: `slot` is exclusively owned (`Arc::get_mut` succeeded or
            // freshly allocated) with mapped `capacity >= need`.
            unsafe { encode(&picture, texel, slot.data, pitch as usize) };
            d.backgrounds = super::blend::backgrounds(texel);
            d.buffer = Some((slot, footprint));
            d.number = number;
            d.bar_top = edge_top;
            d.inset = match place {
                Place::Middle => 0,
                Place::Bar => look.px(BAR_INSET),
                Place::Corner | Place::Top => look.px(CORNER_INSET),
            };
        }
        let (slot, footprint) = d.buffer.as_ref()?;
        let buffer = &slot.resource;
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
            Place::Top => {
                let y = if bar_h > 0 && edge_top { bar_h.saturating_add(gap) } else { inset };
                ((width - f.Width) / 2, y.min(height - f.Height))
            }
        };
        let drawn_rect = super::batch::Rect::new(x, y, f.Width, f.Height);
        if matches!(place, Place::Bar | Place::Corner) && fade > 0
            && super::blend::record(host, list, back, buffer, &f, x, y, texel, d.backgrounds, fade,
                if place == Place::Corner { inset } else { 0 })
        {
            return Some((Held(Arc::clone(slot)), drawn_rect));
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
        Some((Held(Arc::clone(slot)), drawn_rect))
    }
}

#[cfg(test)]
mod upload_pool_tests {
    use std::collections::VecDeque;
    use std::sync::Arc;

    use super::copy::{pop_reusable_slot, return_slot};

    struct MockSlot {
        capacity: u64,
    }

    #[test]
    fn upload_pool_distinguishes_cold_allocations_from_steady_state_reuse() {
        let need = 512 * 1024u64;
        let mut current: Option<Arc<MockSlot>> = None;
        let mut pool: Vec<Arc<MockSlot>> = Vec::new();
        // Simulate a 2-frame in-flight GPU queue holding `Held(Arc<_>)` tokens:
        // 3 cold slots cover 2 in-flight frames + 1 newly prepared frame.
        let mut in_flight: VecDeque<Arc<MockSlot>> = VecDeque::new();
        let mut cold_allocs = 0usize;
        let mut steady_allocs = 0usize;

        for refresh in 0..100usize {
            if let Some(old) = current.take() {
                return_slot(&mut pool, old, need, |s| s.capacity);
            }
            let slot = match pop_reusable_slot(&mut pool, need, |s| s.capacity) {
                Some(reused) => reused,
                None => {
                    if refresh < 3 {
                        cold_allocs += 1;
                    } else {
                        steady_allocs += 1;
                    }
                    Arc::new(MockSlot { capacity: need })
                }
            };
            in_flight.push_back(Arc::clone(&slot));
            current = Some(slot);
            if in_flight.len() > 2 {
                in_flight.pop_front();
            }
        }
        assert_eq!(cold_allocs, 3, "cold pool needs 3 slots while 2 previous frames remain in flight");
        assert_eq!(steady_allocs, 0, "steady-state refreshes must incur zero new allocations");
    }

    #[test]
    fn upload_pool_waits_for_both_present_paths() {
        let slot = Arc::new(MockSlot { capacity: 1024 });
        let normal = Arc::clone(&slot);
        let generated = Arc::clone(&slot);
        let mut pool = vec![slot];
        assert!(pop_reusable_slot(&mut pool, 1024, |s| s.capacity).is_none());
        drop(normal);
        assert!(pop_reusable_slot(&mut pool, 1024, |s| s.capacity).is_none());
        drop(generated);
        assert!(pop_reusable_slot(&mut pool, 1024, |s| s.capacity).is_some());
    }

    #[test]
    fn upload_pool_evicts_mismatched_idle_slots_on_size_change() {
        let small = 64 * 1024u64;
        let large = 512 * 1024u64;
        let mut pool: Vec<Arc<MockSlot>> = (0..4).map(|_| Arc::new(MockSlot { capacity: small })).collect();

        // When panel grows, returning a `large` slot evicts one mismatched idle `small` slot.
        let active_large = Arc::new(MockSlot { capacity: large });
        return_slot(&mut pool, active_large, large, |s| s.capacity);
        assert_eq!(pool.len(), 4);
        let reused = pop_reusable_slot(&mut pool, large, |s| s.capacity);
        assert!(reused.is_some());
        assert_eq!(reused.unwrap().capacity, large);
    }

    #[test]
    fn visible_bitmask_tracks_surfaces_independently() {
        use super::{VIS_BOOT, VIS_HUD_ACTIVE, VIS_HUD_DETAILED, VIS_MENU, VisibleMask};
        let mask = VisibleMask::new();
        assert!(mask.load().empty());
        assert!(!mask.load().boot());
        assert!(!mask.load().has_panels());
        assert!(!mask.load().has_hud());

        mask.update(VIS_BOOT, 0);
        assert!(!mask.load().empty());
        assert!(mask.load().boot());
        assert!(!mask.load().has_panels());

        mask.update(VIS_MENU | VIS_HUD_ACTIVE | VIS_HUD_DETAILED, VIS_BOOT);
        assert!(!mask.load().boot());
        assert!(mask.load().has_panels());
        assert!(mask.load().has_hud());
        assert!(mask.load().has_hud_detailed());

        mask.update(0, VIS_MENU | VIS_HUD_ACTIVE | VIS_HUD_DETAILED);
        assert!(mask.load().empty());
    }

    #[test]
    fn progress_show_hide_and_post_hide_republish_stay_serialized() {
        use std::sync::atomic::Ordering;

        use windows::Win32::Graphics::Dxgi::Common::{
            DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R10G10B10A2_UNORM,
        };

        use super::{
            LEGACY_PROGRESS_FAILED_SEQ, PROGRESS_CHANGE_SEQ, PROGRESS_OUTPUT_FMT, PROGRESS_OUTPUT_WH,
            PROGRESS_TEST_LOCK, Panel, ProgressCommitCheck, Texel, check_progress_commit,
            copy::{peek_legacy_progress, validate_legacy_encoding_key},
            hide_progress, note_progress_present_output, republish_progress_off_present,
            republish_progress_on_retained_ready, should_wake_legacy_progress, show_progress, visible,
        };

        let _guard = PROGRESS_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        // Always start clean.
        hide_progress();
        assert!(!visible().has_progress());

        let dummy_panel = || Panel { columns: 40, rows: Vec::new() };
        show_progress(10, 50, dummy_panel);
        assert!(visible().has_progress());
        assert!(super::batch::take_progress_republish_pending());

        // Present observing an output change records authoritative atomics,
        // advances `PROGRESS_CHANGE_SEQ`, and marks the off-Present republish flag.
        let seq_before = PROGRESS_CHANGE_SEQ.load(Ordering::Acquire);
        note_progress_present_output(DXGI_FORMAT_R8G8B8A8_UNORM, 2560, 1440);
        let seq_after = PROGRESS_CHANGE_SEQ.load(Ordering::Acquire);
        assert_eq!(PROGRESS_OUTPUT_FMT.load(Ordering::Acquire), DXGI_FORMAT_R8G8B8A8_UNORM.0);
        assert_eq!(PROGRESS_OUTPUT_WH.load(Ordering::Acquire), super::pack_u32_pair(2560, 1440));
        assert!(seq_after > seq_before);
        assert!(super::batch::take_progress_republish_pending());

        // Out-of-order resize / superseded generation / hidden commits are rejected.
        assert_eq!(check_progress_commit(true, 5, 5, 10, 10, true), ProgressCommitCheck::Commit);
        assert_eq!(check_progress_commit(false, 5, 5, 10, 10, true), ProgressCommitCheck::Hidden);
        assert_eq!(check_progress_commit(true, 6, 5, 10, 10, true), ProgressCommitCheck::Superseded);
        assert_eq!(
            check_progress_commit(true, 5, 5, 11, 10, true),
            ProgressCommitCheck::Superseded,
            "out-of-order output resize must supersede stale packet"
        );
        assert_eq!(check_progress_commit(true, 5, 5, 10, 10, false), ProgressCommitCheck::Superseded);

        // Failed legacy build (`LegacyBuild::Clear`) suppresses repeated Present
        // re-wakes while output and progress remain unchanged, then retries on change.
        assert!(should_wake_legacy_progress(seq_after, 0));
        assert!(!should_wake_legacy_progress(seq_after, seq_after));
        assert!(should_wake_legacy_progress(seq_after + 1, seq_after));
        LEGACY_PROGRESS_FAILED_SEQ.store(seq_after, Ordering::Release);
        let _ = super::batch::take_progress_republish_pending();
        assert!(matches!(
            peek_legacy_progress(DXGI_FORMAT_R8G8B8A8_UNORM, 2560, 1440, crate::hdr::panel_look()),
            super::LegacyProgressPeek::Unavailable
        ));
        assert!(
            !super::batch::take_progress_republish_pending(),
            "unchanged failed legacy key must not re-wake rebuild loop"
        );
        // Output change or retained-ready transition clears suppression and wakes once.
        republish_progress_on_retained_ready();
        assert!(super::batch::take_progress_republish_pending());

        // Legacy HDR key validation rejects mid-encode SDR<->PQ and white-nits drift.
        let pq_203 = 203.0f32.to_bits();
        let pq_300 = 300.0f32.to_bits();
        assert_eq!(
            validate_legacy_encoding_key(DXGI_FORMAT_R10G10B10A2_UNORM, 0, 0),
            Some(Texel::Rgb10a2)
        );
        assert_eq!(
            validate_legacy_encoding_key(DXGI_FORMAT_R10G10B10A2_UNORM, pq_203, pq_203),
            Some(Texel::Pq10)
        );
        assert_eq!(
            validate_legacy_encoding_key(DXGI_FORMAT_R10G10B10A2_UNORM, 0, pq_203),
            None
        );
        assert_eq!(
            validate_legacy_encoding_key(DXGI_FORMAT_R10G10B10A2_UNORM, pq_203, 0),
            None
        );
        assert_eq!(
            validate_legacy_encoding_key(DXGI_FORMAT_R10G10B10A2_UNORM, pq_203, pq_300),
            None
        );

        // Hide clears visibility, published packet, and suppresses any subsequent
        // off-Present republish callback (can never resurrect hidden progress).
        hide_progress();
        assert!(!visible().has_progress());
        assert_eq!(super::after_sunset::published_version(super::batch::Surface::Progress), 0);
        republish_progress_off_present();
        assert!(!visible().has_progress());
        assert_eq!(super::after_sunset::published_version(super::batch::Surface::Progress), 0);
    }
}
