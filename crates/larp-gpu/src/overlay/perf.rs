//! The performance HUD over the game:
//! - Tap F9 to visit the configured views, then hide the HUD.
//! - Hold F9 + Arrow keys:
//!   - In `Bar` (default): `Up` / `Down` moves the single-row HUD bar between
//!     Top and Bottom edge, and `Left` / `Right` between left, centre and
//!     right, without looping; it keeps that place in every mode.
//!   - In `Standard` / `Full`: `Left` / `Right` / `Up` / `Down` moves the
//!     telemetry card across all 4 corners without looping, automatically
//!     clearing the top/bottom specs bar.
//! - Shown from startup with `LARP_PERF_OVERLAY=1` (or `bar`, `standard`, `full`).
//!
//! While `Off`, [`frame`] reads one atomic byte and returns immediately.

use std::sync::{Mutex, OnceLock};
use std::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::time::Instant;

use super::{BarAlign, BarEdge, Corner, Direction};

/// Active display mode of the performance overlay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Mode {
    Off = 0,
    /// Default F9 mode: single-row Steam-style Event Horizon HUD bar along Top/Bottom.
    Bar = 1,
    /// Single-row Build/Pipeline/OS/Hardware bar + Standard live telemetry corner card.
    Standard = 2,
    /// Single-row Build/Pipeline/OS/Hardware bar + Full detailed card with 2-col VRAM pools.
    Full = 3,
}

impl Mode {
    fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Bar,
            2 => Self::Standard,
            3 => Self::Full,
            _ => Self::Off,
        }
    }

    fn from_env(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" | "bar" | "compact" => Self::Bar,
            "standard" => Self::Standard,
            "full" => Self::Full,
            _ => Self::Off,
        }
    }
}

mod hardware;
#[allow(dead_code)] // Phase 1 SPSC ring; expanded across Phases 2-3.
pub(crate) mod ring;
pub(crate) mod samples;

static LAYOUT: AtomicU8 = AtomicU8::new(0);
static TRANSPARENCY: AtomicU8 = AtomicU8::new(10);

pub fn startup_mode(text: &str) -> Mode {
    Mode::from_env(text)
}

// IDs 1 and 2 are the bar and Standard. Full views start at 3 and
// match hud_layout's zero-based order. Zero is reserved for Off.
const FIRST_FULL: u8 = Mode::Full as u8;
const VIEWS: u8 = 8;

struct Cycle {
    slots: [u8; VIEWS as usize],
    count: u8,
    cursor: Option<usize>,
    startup_layout: u8,
}

impl Cycle {
    const fn new() -> Self {
        Self { slots: [1, 2, 3, 4, 5, 6, 7, 8], count: VIEWS, cursor: None, startup_layout: 0 }
    }

    fn advance(&mut self, current: u8) -> u8 {
        let slots = &self.slots[..self.count as usize];
        // Join a startup or F10 selection at its position. Remember the
        // actual slot after that, since a view may be used more than once.
        let index = self.cursor.or_else(|| slots.iter().position(|&id| id == current));
        let next = index.map_or(0, |i| i + 1);
        self.cursor = (next < slots.len()).then_some(next);
        slots.get(next).copied().unwrap_or(0)
    }
}

static CYCLE: Mutex<Cycle> = Mutex::new(Cycle::new());

pub fn cycle_count(n: u8) {
    let mut cycle = CYCLE.lock().unwrap_or_else(|e| e.into_inner());
    cycle.count = n.clamp(1, VIEWS);
    cycle.cursor = None;
}

pub fn cycle_slot(slot: u8, view: u8) {
    let mut cycle = CYCLE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(place) = cycle.slots.get_mut(slot as usize) {
        *place = view.clamp(1, VIEWS);
        cycle.cursor = None;
    }
}

pub fn layout(n: u8) {
    let mut cycle = CYCLE.lock().unwrap_or_else(|e| e.into_inner());
    cycle.startup_layout = n.min(VIEWS - FIRST_FULL);
    cycle.cursor = None;
    LAYOUT.store(cycle.startup_layout, Ordering::Release);
}

/// Current F9 view, including the particular layout when in Full.
pub fn view() -> u8 {
    match mode() {
        Mode::Full => FIRST_FULL + LAYOUT.load(Ordering::Acquire),
        other => other as u8,
    }
}

pub fn scale(eighths: u32) {
    super::set_user_scale_eighths(eighths);
}

pub fn transparency(percent: u8) {
    TRANSPARENCY.store(percent.min(50), Ordering::Release);
}

pub(super) fn fade() -> u8 {
    TRANSPARENCY.load(Ordering::Acquire)
}

/// Clear intervals which straddle a render-size or provider change.
/// Callers on a presentation path pass their already-captured `vis` snapshot
/// so hidden frames never issue a redundant visibility load.
pub(crate) fn reset_timing(vis: Option<super::Visible>) {
    GENERATION.fetch_add(1, Ordering::Relaxed);
    let has_hud = vis.map_or_else(|| super::visible().has_hud(), super::Visible::has_hud);
    if has_hud {
        sampler::wake_if_running(false);
    }
}

/// Sentinel before `LARP_PERF_OVERLAY` has been inspected.
const UNREAD: u8 = u8::MAX;
static MODE: AtomicU8 = AtomicU8::new(UNREAD);
/// Incremented each time the overlay returns from `Off` to visible so
/// frame-time history starts fresh. Switching visible views keeps it.
static GENERATION: AtomicU32 = AtomicU32::new(0);

/// Process-lifetime session start timestamp (initialized at startup via [`start_session`]).
static SESSION_START: OnceLock<Instant> = OnceLock::new();

/// Whether the panel shows the 1-minute lows (1% low, 0.1% low, longest):
/// yes unless `LARP_PERF_LOWS` is `0`, `false`, `off` or `no`. Read once.
fn lows_shown() -> bool {
    static SHOWN: OnceLock<bool> = OnceLock::new();
    *SHOWN.get_or_init(|| {
        !std::env::var("LARP_PERF_LOWS")
            .is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "off" | "no"))
    })
}

/// Marks the beginning of the game session so the HUD session timer counts from
/// process launch even if the overlay is opened later.
pub fn start_session() {
    let _ = SESSION_START.get_or_init(Instant::now);
}

fn session_elapsed_secs() -> u64 {
    SESSION_START.get_or_init(Instant::now).elapsed().as_secs()
}

fn sync_visible(m: Mode) {
    let (set, clear) = match m {
        Mode::Off => (0, super::VIS_HUD_ACTIVE | super::VIS_HUD_DETAILED),
        Mode::Bar => (super::VIS_HUD_ACTIVE, super::VIS_HUD_DETAILED),
        Mode::Standard | Mode::Full => (super::VIS_HUD_ACTIVE | super::VIS_HUD_DETAILED, 0),
    };
    super::update_visible(set, clear);
}

/// Current mode, reading `LARP_PERF_OVERLAY` on first call.
pub fn mode() -> Mode {
    let cur = MODE.load(Ordering::Acquire);
    if cur != UNREAD {
        return Mode::from_u8(cur);
    }
    start_session();
    if let Ok(raw) = std::env::var("LARP_PERF_OVERLAY_SCALE")
        && let Some(eighths) = parse_scale_env(&raw)
    {
        super::set_user_scale_eighths(eighths);
    }
    let initial = std::env::var("LARP_PERF_OVERLAY")
        .ok()
        .map_or(Mode::Off, |v| Mode::from_env(&v));
    let active = {
        // Serialize first-time MODE initialization and visibility sync with
        // `switch()` so an initial Bar/Full read can never overwrite a newer Off.
        let _pub_guard = PUBLISH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let cur = MODE.load(Ordering::Acquire);
        if cur == UNREAD {
            MODE.store(initial as u8, Ordering::Release);
            sync_visible(initial);
            initial
        } else {
            Mode::from_u8(cur)
        }
    };
    if active != Mode::Off && crate::host::host_if_initialized().is_some() {
        sampler::wake_worker(true);
    }
    active
}

/// Ensures the off-thread HUD worker is running after D3D12 host initialization
/// if a startup overlay mode was configured before `Host` existed.
pub(crate) fn ensure_worker_if_active() {
    if mode() != Mode::Off {
        sampler::wake_worker(true);
    }
}

pub fn parse_scale_env(raw: &str) -> Option<u32> {
    let s = raw.trim();
    if let Some(pct) = s.strip_suffix('%') {
        let v: f32 = pct.trim().parse().ok()?;
        return (v > 0.0).then_some(((v / 100.0) * 8.0).round() as u32);
    }
    let v: f32 = s.parse().ok()?;
    if v <= 0.0 {
        return None;
    }
    let mult = if v >= 20.0 { v / 100.0 } else { v };
    Some((mult * 8.0).round() as u32)
}

/// Whether the performance overlay is currently visible (any non-`Off` mode).
pub fn is_shown() -> bool {
    mode() != Mode::Off
}

/// Cycle through the visible slots and Off, preserving the startup choice.
pub fn cycle() {
    start_session();
    let _ = mode();
    let next = {
        let mut cycle = CYCLE.lock().unwrap_or_else(|e| e.into_inner());
        let next = cycle.advance(view());
        if next >= FIRST_FULL {
            LAYOUT.store(next - FIRST_FULL, Ordering::Release);
        }
        Mode::from_u8(next.min(FIRST_FULL))
    };
    switch(next, true);
}

/// Apply a persisted preference without walking F9 through intermediate modes.
pub fn select(value: u8) {
    // Startup and the F10 menu can own the settings lock. Leave host queries
    // and the next rasterization to the off-thread telemetry worker.
    let _ = mode();
    let next = Mode::from_u8(value);
    {
        let mut cycle = CYCLE.lock().unwrap_or_else(|e| e.into_inner());
        cycle.cursor = None;
        LAYOUT.store(cycle.startup_layout, Ordering::Release);
    }
    switch(next, true);
}

static PUBLISH_LOCK: Mutex<()> = Mutex::new(());

fn switch(next: Mode, redraw: bool) {
    {
        let _pub_guard = PUBLISH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let cur = Mode::from_u8(MODE.load(Ordering::Acquire));
        if cur == Mode::Off && next != Mode::Off {
            GENERATION.fetch_add(1, Ordering::Relaxed);
        } else if cur == Mode::Bar && matches!(next, Mode::Standard | Mode::Full) {
            // Compact samples render frames but not Present returns. Keep the
            // render history without joining two disjoint Present intervals.
            samples::break_interval();
        }
        MODE.store(next as u8, Ordering::Release);
        sync_visible(next);
        if next == Mode::Off {
            super::hide_bar();
        }
        if matches!(next, Mode::Off | Mode::Bar) {
            super::hide_corner();
        }
    }
    if next != Mode::Off && crate::host::host_if_initialized().is_some() {
        sampler::wake_worker(redraw);
    } else if next == Mode::Off {
        sampler::wake_if_running(false);
    }
}

/// Compatibility alias for [`cycle`].
pub fn toggle() {
    cycle();
}

/// Current corner the telemetry card is anchored to.
pub fn corner() -> Corner {
    super::corner()
}

/// Current edge the single-row bar is anchored to.
pub fn bar_edge() -> BarEdge {
    super::bar_edge()
}

/// Current horizontal alignment of the single-row bar in Bar-only mode.
pub fn bar_align() -> BarAlign {
    super::bar_align()
}

/// Steps the performance overlay scale up (`+1`) or down (`-1`) in `12.5%` steps
/// (`0.5x..=2.0x`), returning the new percentage (e.g. `100`, `112`, `125`).
pub fn step_scale(delta: i32) -> u32 {
    let e = super::step_user_scale(delta);
    (e * 100 + 4) / 8
}

/// Resets the performance overlay scale back to `100%` (`1.0x`).
pub fn reset_scale() {
    super::reset_user_scale();
}

/// Current performance overlay scale as a percentage (`50..=200`).
pub fn scale_percent() -> u32 {
    (super::user_scale_eighths() * 100 + 4) / 8
}

/// Moves the overlay in `dir` without looping:
/// - In `Bar` mode: `Up`/`Down` moves Top <-> Bottom, `Left`/`Right` moves Left <-> Center <-> Right.
/// - In `Standard` / `Full` mode: moves the telemetry card across the 4 corners.
/// Returns `true` if the position changed.
pub fn move_in(dir: Direction) -> bool {
    match mode() {
        Mode::Off => false,
        Mode::Bar => match dir {
            Direction::Up | Direction::Down => {
                let cur = super::bar_edge();
                let next = cur.step(dir);
                if next != cur {
                    super::set_bar_edge(next);
                    true
                } else {
                    false
                }
            }
            Direction::Left | Direction::Right => {
                let cur = super::bar_align();
                let next = cur.step(dir);
                if next != cur {
                    super::set_bar_align(next);
                    true
                } else {
                    false
                }
            }
        },
        Mode::Standard | Mode::Full => {
            let cur = super::corner();
            let next = cur.step(dir);
            if next != cur {
                super::set_corner(next);
                true
            } else {
                false
            }
        }
    }
}

/// Compatibility alias for [`move_in`].
pub fn move_corner(dir: Direction) -> bool {
    move_in(dir)
}

/// Current output back-buffer dimensions packed as `(width << 32) | height`.
static OUTPUT_SIZE: AtomicU64 = AtomicU64::new(0);

/// Records the current output swap-chain size for the pipeline/resolution slot
/// without blocking Present.
pub(crate) fn set_output_size(width: u32, height: u32) {
    let packed = (u64::from(width) << 32) | u64::from(height);
    if OUTPUT_SIZE.swap(packed, Ordering::Relaxed) != packed {
        super::boot::notify_output_changed();
        sampler::wake_if_running_nonblocking(true);
    }
}

fn output_size() -> Option<(u32, u32)> {
    let packed = OUTPUT_SIZE.load(Ordering::Relaxed);
    let (w, h) = ((packed >> 32) as u32, packed as u32);
    (w > 0 && h > 0).then_some((w, h))
}

pub(super) fn output_size_public() -> Option<(u32, u32)> {
    output_size()
}

/// Concise GPU name for the Splash/Boot hardware pill without triggering lazy `Host` init.
pub(super) fn boot_gpu_name() -> String {
    crate::host::host_if_initialized()
        .and_then(|h| h.adapter_info())
        .map(|a| specs::clean_gpu_name(&a.name))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "GPU".to_owned())
}

/// Wake the HUD worker when retained GPU UI readiness transitions.
pub(crate) fn wake_on_fallback() {
    sampler::wake_if_running(true);
}

/// Lock-free timing generation bump when the boot screen exits so post-boot
/// telemetry never includes boot-wait gaps (safe to call from Present).
#[inline]
pub(crate) fn mark_boot_reset() {
    GENERATION.fetch_add(1, Ordering::AcqRel);
}

/// Swap chain presents so far, on either path (the title's frames, and
/// frame generation's own with them).
static PRESENTS: AtomicU64 = AtomicU64::new(0);

pub(crate) fn presented() {
    PRESENTS.fetch_add(1, Ordering::Relaxed);
}

pub(crate) fn presented_more(n: u64) {
    PRESENTS.fetch_add(n, Ordering::Relaxed);
}

/// Live 1-second metrics stored as `f32::to_bits` (`u32::MAX` = NaN = unset).
static DRAW_CALLS: AtomicU32 = AtomicU32::new(u32::MAX);
static GPU_BUSY: AtomicU32 = AtomicU32::new(u32::MAX);
static CPU_BUSY: AtomicU32 = AtomicU32::new(u32::MAX);
static COPY_MB: AtomicU32 = AtomicU32::new(u32::MAX);
static BUS_GB_S: AtomicU32 = AtomicU32::new(u32::MAX);
static BURST_GB_S: AtomicU32 = AtomicU32::new(u32::MAX);
static BACK_MB: AtomicU32 = AtomicU32::new(u32::MAX);

/// Receives the 1-second figures already computed by `host`'s meter (0% extra cost).
pub(crate) fn second(
    gpu_busy_percent: f64,
    cpu_busy_percent: Option<f32>,
    fps: f64,
    copy_mb: f64,
    copy_ms: f64,
    back_mb: f64,
    _back_ms: f64,
    draws_per_frame: f64,
) {
    DRAW_CALLS.store((draws_per_frame as f32).to_bits(), Ordering::Relaxed);
    GPU_BUSY.store((gpu_busy_percent as f32).to_bits(), Ordering::Relaxed);
    if let Some(cpu) = cpu_busy_percent {
        CPU_BUSY.store(cpu.to_bits(), Ordering::Relaxed);
    }
    COPY_MB.store((copy_mb as f32).to_bits(), Ordering::Relaxed);
    let sustained = ((copy_mb * fps) / 1000.0).max(0.0) as f32;
    BUS_GB_S.store(sustained.to_bits(), Ordering::Relaxed);
    let burst = if copy_ms > 0.05 && copy_mb > 0.05 {
        (copy_mb / copy_ms) as f32
    } else {
        f32::NAN
    };
    BURST_GB_S.store(burst.to_bits(), Ordering::Relaxed);
    BACK_MB.store((back_mb as f32).to_bits(), Ordering::Relaxed);
}

pub(crate) use sampler::frame;

/// Cached host hardware / OS / driver / PCIe / RAM metadata, plus a lazy
/// off-thread 1 Hz Linux sysfs poller for live PCIe link state and GPU MCLK.
mod specs {
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// Parsed PCIe link state (gen × 10 e.g. 50 = PCIe 5.0, width e.g. 16).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) struct PcieLink {
        pub(super) gen_x10: u16,
        pub(super) width: u8,
    }

    impl PcieLink {
        pub(super) fn format(self) -> String {
            if self.gen_x10 % 10 == 0 {
                format!("{}.0x{}", self.gen_x10 / 10, self.width)
            } else {
                format!("{}.{}x{}", self.gen_x10 / 10, self.gen_x10 % 10, self.width)
            }
        }

        fn pack(self) -> u32 {
            (u32::from(self.gen_x10) << 8) | u32::from(self.width)
        }

        fn unpack(v: u32) -> Option<Self> {
            let gen_x10 = (v >> 8) as u16;
            let width = (v & 0xFF) as u8;
            (gen_x10 > 0 && width > 0).then_some(Self { gen_x10, width })
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum RebarState {
        Sam,
        Rebar,
        Off,
        Unknown,
    }

    pub(super) struct Specs {
        /// Concise CPU model for paired stats (e.g. `9800X3D`, `i9-13900K`).
        pub(super) cpu_short: String,
        /// Full cleaned CPU model + threads (e.g. `Ryzen 7 9800X3D (16T)`).
        pub(super) cpu_threads: u32,
        /// Concise GPU model (e.g. `RX 9070 XT`, `RTX 4090`).
        pub(super) gpu_short: String,
        /// Even shorter GPU tag for card row `9800X3D / 9070 XT`.
        pub(super) gpu_tiny: String,
        /// Dedicated GPU VRAM in GiB (rounded).
        pub(super) gpu_vram_gb: u64,
        /// Total system RAM in bytes.
        pub(super) ram_total: u64,
        /// System RAM type + speed if detected (e.g. `DDR5-6400`), else `RAM`.
        pub(super) ram_spec: Option<String>,
        /// OS distro + version (e.g. `CachyOS 7.3` or `Win11 26100`).
        pub(super) os_distro: String,
        /// Proton / Wine version (e.g. `Proton 10`), if on Linux/Wine.
        pub(super) proton: Option<String>,
        /// GPU driver version (e.g. `Mesa 26.3`, `NV 572.83`).
        pub(super) gpu_driver: Option<String>,
        /// Initial PCIe link & max link from launcher / sysfs.
        pub(super) pcie_init: Option<PcieLink>,
        pub(super) pcie_max: Option<PcieLink>,
        /// SAM / ReBAR status.
        pub(super) rebar: RebarState,
    }

    static LIVE_PCIE: AtomicU32 = AtomicU32::new(0);
    static LIVE_MCLK_MHZ: AtomicU32 = AtomicU32::new(0);
    static POLLER_STARTED: OnceLock<()> = OnceLock::new();

    pub(super) fn get() -> &'static Specs {
        static SPECS: OnceLock<Specs> = OnceLock::new();
        SPECS.get_or_init(|| {
            let raw_cpu = cpuid_brand();
            let cpu_amd = raw_cpu.to_ascii_uppercase().contains("AMD");
            let cpu_threads = std::thread::available_parallelism().map_or(0, |n| n.get() as u32);
            let cpu_short = short_cpu_name(&raw_cpu);

            let adapter = crate::host::host().and_then(|h| h.adapter_info()).cloned();
            let gpu_amd = adapter.as_ref().is_some_and(|a| a.vendor_id == 0x1002);
            let gpu_short = adapter
                .as_ref()
                .map(|a| clean_gpu_name(&a.name))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "GPU".to_owned());
            let gpu_tiny = tiny_gpu_name(&gpu_short);
            let gpu_vram_gb = adapter
                .as_ref()
                .map_or(0, |a| (a.dedicated_vram as f64 / f64::from(1u32 << 30)).round() as u64);

            let ram_total = crate::host::total_memory();
            let ram_spec = env_nonempty("LARP_HOST_RAM_SPEED").or_else(crate::host::smbios_ram_speed);

            let (os_distro, proton, gpu_driver) = detect_os_and_drivers(adapter.as_ref());

            let (pcie_init, pcie_max, rebar_flag) = env_nonempty("LARP_HOST_PCIE")
                .and_then(|v| parse_host_pcie(&v))
                .or_else(|| read_wine_pcie(adapter.as_ref()))
                .unwrap_or((None, None, None));

            if let Some(link) = pcie_init {
                LIVE_PCIE.store(link.pack(), Ordering::Relaxed);
            }
            let rebar = match rebar_flag {
                Some(true) if cpu_amd && gpu_amd => RebarState::Sam,
                Some(true) => RebarState::Rebar,
                Some(false) => RebarState::Off,
                None => RebarState::Unknown,
            };

            if crate::host::on_wine() {
                start_sysfs_poller();
            }

            Specs {
                cpu_short,
                cpu_threads,
                gpu_short,
                gpu_tiny,
                gpu_vram_gb,
                ram_total,
                ram_spec,
                os_distro,
                proton,
                gpu_driver,
                pcie_init,
                pcie_max,
                rebar,
            }
        })
    }

    /// Live negotiated PCIe link (from 1 Hz off-thread poll if available, else startup value).
    pub(super) fn live_pcie(s: &Specs) -> Option<PcieLink> {
        PcieLink::unpack(LIVE_PCIE.load(Ordering::Relaxed)).or(s.pcie_init)
    }

    /// Live GPU VRAM clock in MHz (Linux/AMD `pp_dpm_mclk`), or `None`.
    pub(super) fn live_mclk_mhz() -> Option<u32> {
        let v = LIVE_MCLK_MHZ.load(Ordering::Relaxed);
        (v > 0).then_some(v)
    }

    /// Spawns a single low-overhead 1 Hz background thread under Wine/Linux to
    /// read live PCIe link state (`pp_dpm_pcie` active DPM state first, else the
    /// minimum bottleneck along the PCIe parent bridge chain) and `pp_dpm_mclk`
    /// from `Z:\sys\class\drm\<card>\device\`, sleeping completely while hidden.
    fn start_sysfs_poller() {
        let Some(card) = env_nonempty("LARP_HOST_DRM_CARD") else {
            return;
        };
        if !card.starts_with("card") || !card[4..].bytes().all(|b| b.is_ascii_digit()) {
            return;
        }
        POLLER_STARTED.get_or_init(|| {
            let base = format!(r"Z:\sys\class\drm\{card}\device");
            let dpm_pcie_path = format!(r"{base}\pp_dpm_pcie");
            let mclk_path = format!(r"{base}\pp_dpm_mclk");
            let mut sensors = super::hardware::Poll::default();
            let _ = std::thread::Builder::new()
                .name("perf-sysfs".into())
                .spawn(move || loop {
                    if super::is_shown() {
                        sensors.update(&base);
                        let live = std::fs::read_to_string(&dpm_pcie_path)
                            .ok()
                            .and_then(|txt| parse_active_dpm_pcie(&txt))
                            .or_else(|| read_pcie_chain_min(&base));
                        if let Some(link) = live {
                            LIVE_PCIE.store(link.pack(), Ordering::Relaxed);
                        }
                        if let Ok(mclk) = std::fs::read_to_string(&mclk_path)
                            && let Some(mhz) = parse_active_mclk(&mclk)
                        {
                            LIVE_MCLK_MHZ.store(mhz, Ordering::Relaxed);
                        }
                    }
                    std::thread::sleep(std::time::Duration::from_secs(1));
                });
        });
    }

    pub(super) fn gts_to_gen_x10(gts: f32) -> Option<u16> {
        if gts >= 60.0 {
            Some(60)
        } else if gts >= 30.0 {
            Some(50)
        } else if gts >= 15.0 {
            Some(40)
        } else if gts >= 7.5 {
            Some(30)
        } else if gts >= 4.5 {
            Some(20)
        } else if gts >= 2.0 {
            Some(10)
        } else {
            None
        }
    }

    pub(super) fn parse_gts_width(speed_str: &str, width_str: &str) -> Option<PcieLink> {
        let gts = speed_str.split_whitespace().next()?.parse::<f32>().ok()?;
        let gen_x10 = gts_to_gen_x10(gts)?;
        let width = width_str.trim().parse::<u8>().ok()?;
        (width > 0).then_some(PcieLink { gen_x10, width })
    }

    pub(super) fn parse_host_pcie(raw: &str) -> Option<(Option<PcieLink>, Option<PcieLink>, Option<bool>)> {
        let mut parts = raw.split('|');
        let parse_pair = |s: &str| -> Option<PcieLink> {
            let (sp, wd) = s.trim().split_once('x')?;
            parse_gts_width(sp, wd)
        };
        let cur = parts.next().and_then(parse_pair);
        let max = parts.next().and_then(parse_pair);
        let rebar = match parts.next().map(str::trim) {
            Some("1") => Some(true),
            Some("0") => Some(false),
            _ => None,
        };
        Some((cur, max, rebar))
    }

    /// Parses the active `*`-marked line of amdgpu `pp_dpm_pcie`, e.g.:
    /// `2: 32.0GT/s, x8 1143Mhz *` -> `PcieLink { gen_x10: 50, width: 8 }`.
    pub(super) fn parse_active_dpm_pcie(text: &str) -> Option<PcieLink> {
        for line in text.lines() {
            if !line.contains('*') {
                continue;
            }
            let (mut gen_x10, mut width) = (None, None);
            for raw in line.split_whitespace() {
                let tok = raw.trim_matches(|c: char| matches!(c, ',' | ';'));
                let lower = tok.to_ascii_lowercase();
                if let Some(num) = lower.strip_suffix("gt/s")
                    && let Ok(gts) = num.parse::<f32>()
                {
                    gen_x10 = gts_to_gen_x10(gts);
                } else if let Some(num) = lower.strip_prefix('x')
                    && let Ok(w) = num.parse::<u8>()
                    && w > 0
                {
                    width = Some(w);
                }
            }
            if let (Some(g), Some(w)) = (gen_x10, width) {
                return Some(PcieLink { gen_x10: g, width: w });
            }
        }
        None
    }

    /// Walks up the PCIe device hierarchy from `base` (up to 5 hops) taking the
    /// minimum active `(gen_x10, width)` so internal GPU switches do not mask an
    /// upstream x8/Gen4 bottleneck.
    fn read_pcie_chain_min(base: &str) -> Option<PcieLink> {
        let mut dir = std::fs::canonicalize(base).unwrap_or_else(|_| std::path::PathBuf::from(base));
        let mut best: Option<PcieLink> = None;
        for _ in 0..5 {
            let sp = std::fs::read_to_string(dir.join("current_link_speed")).ok();
            let wd = std::fs::read_to_string(dir.join("current_link_width")).ok();
            if let (Some(s), Some(w)) = (sp, wd)
                && let Some(link) = parse_gts_width(&s, &w)
            {
                best = Some(match best {
                    None => link,
                    Some(prev) => PcieLink {
                        gen_x10: prev.gen_x10.min(link.gen_x10),
                        width: prev.width.min(link.width),
                    },
                });
            } else {
                break;
            }
            if !dir.pop() {
                break;
            }
        }
        best
    }

    pub(super) fn parse_active_mclk(text: &str) -> Option<u32> {
        for line in text.lines() {
            if line.contains('*') {
                for tok in line.split_whitespace() {
                    let lower = tok.to_ascii_lowercase();
                    if let Some(num) = lower.strip_suffix("mhz")
                        && let Ok(mhz) = num.parse::<u32>()
                    {
                        return Some(mhz);
                    }
                }
            }
        }
        None
    }

    fn read_wine_pcie(
        adapter: Option<&crate::host::AdapterInfo>,
    ) -> Option<(Option<PcieLink>, Option<PcieLink>, Option<bool>)> {
        let card = env_nonempty("LARP_HOST_DRM_CARD").or_else(|| {
            let want_vid = adapter.map(|a| format!("0x{:04x}", a.vendor_id));
            let want_did = adapter.map(|a| format!("0x{:04x}", a.device_id));
            for n in 0..8 {
                let c = format!("card{n}");
                let base = format!(r"Z:\sys\class\drm\{c}\device");
                let Ok(v) = std::fs::read_to_string(format!(r"{base}\vendor")) else { continue };
                let Ok(d) = std::fs::read_to_string(format!(r"{base}\device")) else { continue };
                if want_vid.as_deref() == Some(v.trim())
                    && (want_did.is_none() || want_did.as_deref() == Some(d.trim()))
                {
                    return Some(c);
                }
            }
            None
        })?;
        let base = format!(r"Z:\sys\class\drm\{card}\device");
        let cur = std::fs::read_to_string(format!(r"{base}\pp_dpm_pcie"))
            .ok()
            .and_then(|t| parse_active_dpm_pcie(&t))
            .or_else(|| read_pcie_chain_min(&base));
        let max = std::fs::read_to_string(format!(r"{base}\max_link_speed"))
            .ok()
            .zip(std::fs::read_to_string(format!(r"{base}\max_link_width")).ok())
            .and_then(|(s, w)| parse_gts_width(&s, &w));
        let rebar = std::fs::read_to_string(format!(r"{base}\mem_info_vram_total"))
            .ok()
            .zip(std::fs::read_to_string(format!(r"{base}\mem_info_vis_vram_total")).ok())
            .and_then(|(vt, vv)| {
                let total = vt.trim().parse::<u64>().ok()?;
                let vis = vv.trim().parse::<u64>().ok()?;
                (total > 0).then_some(vis > (512 << 20) && vis * 100 / total >= 90)
            });
        Some((cur, max, rebar))
    }

    fn cpuid_brand() -> String {
        #[cfg(target_arch = "x86_64")]
        {
            use std::arch::x86_64::__cpuid;
            let max_ext = __cpuid(0x8000_0000).eax;
            if max_ext < 0x8000_0004 {
                return "x86_64 CPU".to_owned();
            }
            let mut bytes = [0u8; 48];
            for (i, leaf) in [0x8000_0002u32, 0x8000_0003, 0x8000_0004].into_iter().enumerate() {
                let r = __cpuid(leaf);
                bytes[i * 16..i * 16 + 4].copy_from_slice(&r.eax.to_le_bytes());
                bytes[i * 16 + 4..i * 16 + 8].copy_from_slice(&r.ebx.to_le_bytes());
                bytes[i * 16 + 8..i * 16 + 12].copy_from_slice(&r.ecx.to_le_bytes());
                bytes[i * 16 + 12..i * 16 + 16].copy_from_slice(&r.edx.to_le_bytes());
            }
            let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
            String::from_utf8_lossy(&bytes[..end]).trim().to_owned()
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            "CPU".to_owned()
        }
    }

    /// Concise CPU model token for paired stats (e.g. `9800X3D`, `i9-13900K`, `Ultra 9 285K`).
    pub(super) fn short_cpu_name(raw: &str) -> String {
        let mut s = raw
            .replace("(R)", "")
            .replace("(TM)", "")
            .replace("(tm)", "")
            .replace("w/ Radeon Graphics", "")
            .replace("with Radeon Graphics", "");
        if let Some(idx) = s.find(" @ ") {
            s.truncate(idx);
        }
        let mut tokens: Vec<&str> = s
            .split_whitespace()
            .filter(|tok| !matches!(*tok, "CPU" | "Processor") && !tok.ends_with("-Core"))
            .collect();
        if tokens.len() >= 3 && tokens[1] == "Gen" {
            tokens.drain(0..2);
        }
        if matches!(tokens.first().copied(), Some("AMD" | "Intel")) && tokens.len() > 1 {
            tokens.remove(0);
        }
        // "Ryzen 7 9800X3D" -> "9800X3D"; "Core i9-13900K" -> "i9-13900K".
        if tokens.len() == 3 && tokens[0] == "Ryzen" && tokens[1].len() <= 2 {
            return tokens[2].to_owned();
        }
        if tokens.len() == 2 && tokens[0] == "Core" {
            return tokens[1].to_owned();
        }
        if tokens.is_empty() {
            "CPU".to_owned()
        } else {
            tokens.join(" ")
        }
    }

    pub(super) fn clean_gpu_name(raw: &str) -> String {
        let mut s = raw.replace("(R)", "").replace("(TM)", "").replace("(tm)", "");
        if let Some(open) = s.find(" (RADV ")
            && let Some(close) = s[open..].find(')')
        {
            s.replace_range(open..open + close + 1, "");
        }
        let s = s.trim();
        let s = s
            .strip_prefix("AMD Radeon ")
            .or_else(|| s.strip_prefix("AMD "))
            .or_else(|| s.strip_prefix("NVIDIA GeForce "))
            .or_else(|| s.strip_prefix("NVIDIA "))
            .or_else(|| s.strip_prefix("Intel Arc "))
            .or_else(|| s.strip_prefix("Intel "))
            .unwrap_or(s);
        s.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    fn tiny_gpu_name(short: &str) -> String {
        short
            .strip_prefix("RX ")
            .or_else(|| short.strip_prefix("RTX "))
            .or_else(|| short.strip_prefix("GTX "))
            .unwrap_or(short)
            .to_owned()
    }

    fn env_nonempty(key: &str) -> Option<String> {
        std::env::var(key).ok().map(|v| v.trim().to_owned()).filter(|v| !v.is_empty())
    }

    fn detect_os_and_drivers(
        adapter: Option<&crate::host::AdapterInfo>,
    ) -> (String, Option<String>, Option<String>) {
        if crate::host::on_wine() || env_nonempty("LARP_HOST_OS").is_some() {
            let distro = env_nonempty("LARP_HOST_OS")
                .map(|d| compact_distro(&d))
                .or_else(|| read_wine_linux_distro().map(|d| compact_distro(&d)))
                .unwrap_or_else(|| "Linux".to_owned());

            let proton = env_nonempty("LARP_HOST_PROTON")
                .map(|p| clean_proton_name(&p))
                .or_else(detect_proton_from_env)
                .or_else(|| crate::host::wine_version().map(|v| format!("Wine {v}")));

            let gpu_drv = env_nonempty("LARP_HOST_GPU_DRIVER")
                .map(|d| clean_gpu_driver(&d))
                .or_else(|| read_wine_nvidia_driver(adapter))
                .or_else(|| adapter.and_then(|a| format_umd_driver(a.vendor_id, a.umd_version)));

            (distro, proton, gpu_drv)
        } else {
            let os = match crate::host::windows_version() {
                Some((major, _minor, build)) if major >= 10 && build >= 22000 => format!("Win11 {build}"),
                Some((major, _minor, build)) if major >= 10 => format!("Win10 {build}"),
                Some((major, minor, build)) => format!("Win {major}.{minor}.{build}"),
                None => "Windows".to_owned(),
            };
            let drv = adapter.and_then(|a| format_umd_driver(a.vendor_id, a.umd_version));
            (os, None, drv)
        }
    }

    fn compact_distro(raw: &str) -> String {
        // Turn "CachyOS (7.3)" -> "CachyOS 7.3" for cleaner single-row rhythm.
        raw.replace(" (", " ").replace(')', "")
    }

    fn read_wine_linux_distro() -> Option<String> {
        let text = std::fs::read_to_string(r"Z:\etc\os-release").ok()?;
        let (mut pretty, mut name, mut ver) = (None, None, None);
        for line in text.lines() {
            let line = line.trim();
            if let Some(val) = line.strip_prefix("PRETTY_NAME=") {
                pretty = Some(val.trim_matches('"').trim_matches('\'').to_owned());
            } else if let Some(val) = line.strip_prefix("NAME=") {
                name = Some(val.trim_matches('"').trim_matches('\'').to_owned());
            } else if let Some(val) = line.strip_prefix("VERSION_ID=") {
                ver = Some(val.trim_matches('"').trim_matches('\'').to_owned());
            }
        }
        let mut out = pretty.or(name)?;
        if let Some(v) = ver.filter(|v| !v.is_empty()) {
            if !out.contains(&v) {
                out.push(' ');
                out.push_str(&v);
            }
        } else if !out.bytes().any(|b| b.is_ascii_digit())
            && let Some(kver) = read_wine_kernel_version()
        {
            out.push(' ');
            out.push_str(&kver);
        }
        Some(out)
    }

    fn read_wine_kernel_version() -> Option<String> {
        let text = std::fs::read_to_string(r"Z:\proc\version").ok()?;
        let ver = text.split_whitespace().nth(2)?;
        let mut parts = ver.split('.');
        let major = parts.next()?;
        let minor = parts.next()?.split('-').next()?;
        Some(format!("{major}.{minor}"))
    }

    fn read_wine_nvidia_driver(adapter: Option<&crate::host::AdapterInfo>) -> Option<String> {
        if adapter.is_some_and(|a| a.vendor_id != 0x10DE) {
            return None;
        }
        let text = std::fs::read_to_string(r"Z:\proc\driver\nvidia\version").ok()?;
        let mut iter = text.split_whitespace();
        while let Some(tok) = iter.next() {
            if tok == "Module" {
                let ver = iter.next()?;
                return Some(format!("NV {ver}"));
            }
        }
        None
    }

    fn detect_proton_from_env() -> Option<String> {
        let paths = env_nonempty("STEAM_COMPAT_TOOL_PATHS")?;
        for entry in paths.split(':').chain(paths.split(';')) {
            let trimmed = entry.trim_end_matches(['/', '\\']);
            let base = trimmed.rsplit(['/', '\\']).next().unwrap_or("");
            if base.to_ascii_lowercase().contains("proton") {
                return Some(clean_proton_name(base));
            }
        }
        None
    }

    pub(super) fn clean_proton_name(raw: &str) -> String {
        let s = raw.trim();
        let s = match s.split_once(' ') {
            Some((head, tail)) if !head.is_empty() && head.bytes().all(|b| b.is_ascii_digit()) => tail.trim(),
            _ => s,
        };
        let lower = s.to_ascii_lowercase();
        if lower == "proton - experimental" || lower == "experimental" {
            return "Proton Exp".to_owned();
        }
        let mut out = s.to_owned();
        for suffix in ["-slr-x86_64", "-x86_64", "-slr", "-native"] {
            if let Some(stripped) = out.strip_suffix(suffix) {
                out = stripped.to_owned();
            }
        }
        if let Some((head, tail)) = out.rsplit_once('-')
            && tail.len() == 8
            && tail.bytes().all(|b| b.is_ascii_digit())
            && !head.is_empty()
        {
            out = head.to_owned();
        }
        // Shorten verbose "proton-cachyos-10.0" or "cachyos-11.0" -> "Proton 10" / "Proton 11".
        if let Some(rest) = out
            .strip_prefix("proton-cachyos-")
            .or_else(|| out.strip_prefix("Proton-cachyos-"))
            .or_else(|| out.strip_prefix("cachyos-"))
            .or_else(|| out.strip_prefix("Cachyos-"))
        {
            let major = rest.split('.').next().unwrap_or(rest);
            if major.bytes().all(|b| b.is_ascii_digit()) && !major.is_empty() {
                return format!("Proton {major}");
            }
        }
        if out.eq_ignore_ascii_case("proton-cachyos") {
            return "Proton CachyOS".to_owned();
        }
        if let Some(rest) = out.strip_prefix("GE-Proton") {
            return format!("GE-Proton{rest}");
        }
        out
    }

    pub(super) fn clean_gpu_driver(raw: &str) -> String {
        let s = raw.trim();
        if let Some(rest) = s.strip_prefix("Mesa ") {
            let ver = rest.split(['-', ' ', '(']).next().unwrap_or(rest);
            return format!("Mesa {ver}");
        }
        s.to_owned()
    }

    fn format_umd_driver(vendor_id: u32, umd: Option<i64>) -> Option<String> {
        let v = umd? as u64;
        if v == 0 {
            return None;
        }
        let a = (v >> 48) & 0xFFFF;
        let b = (v >> 32) & 0xFFFF;
        let c = (v >> 16) & 0xFFFF;
        let d = v & 0xFFFF;
        if vendor_id == 0x10DE {
            let combined = (c % 10) * 10_000 + (d % 10_000);
            if combined >= 10_000 {
                return Some(format!("NV {}.{:02}", combined / 100, combined % 100));
            }
        }
        Some(format!("drv {a}.{b}.{c}.{d}"))
    }
}

mod sampler {
    use std::collections::VecDeque;
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::{Duration, Instant};

    use super::super::{Band, CONSOLE_BG, HudGroup, HudToken, Panel, Row, SAM_BG, Span, Tone, WARN_BG};
    use super::ring::{EventKind, FrameEvent, SpscRing};
    use super::specs::{self, RebarState};
    use super::{
        BACK_MB, BURST_GB_S, BUS_GB_S, COPY_MB, CPU_BUSY, DRAW_CALLS, GENERATION, GPU_BUSY, Mode, Ordering, PRESENTS, lows_shown,
        mode, output_size, session_elapsed_secs,
    };
    use crate::dlss::UpscalerKind;
    use crate::dlssfg::Generator;
    use crate::hostmem::{Place, Pool};

    const GRAPH: usize = 4096;
    const REFRESH: Duration = Duration::from_millis(250);
    const REFRESH_BAR: Duration = REFRESH;
    /// Keep 4 Hz publication while the legacy CPU panel rasterizer is active in Phase 1
    /// (raised to 20 Hz retained GPU graph damage updates in Phase 2).
    const REFRESH_DETAILED: Duration = REFRESH;
    const CPU_POLL_INTERVAL: Duration = Duration::from_secs(1);
    const RATE_OVER_MS: f32 = 500.0;
    const LOWS_OVER_MS: f32 = 60_000.0;
    const LOWS_LEAST: usize = 100;
    const PRESENT_SAMPLES: usize = 5;

    // Event Horizon semantic RGB colours.
    const ROSE: [u8; 3] = [255, 171, 177];
    const RUBY_SPIKE: [u8; 3] = [255, 48, 62];
    const WARM_SPIKE: [u8; 3] = [245, 158, 11];
    const BAR_NORM: [u8; 3] = [255, 111, 121];
    const HDR_IVORY: [u8; 3] = [232, 226, 206];
    const CONSOLE_BORDER: [u8; 3] = [60, 32, 44];
    const SAM_FG: [u8; 3] = [74, 222, 128];
    const SAM_BORDER: [u8; 3] = [38, 102, 62];
    const WARN_FG: [u8; 3] = [251, 191, 36];
    const WARN_BORDER: [u8; 3] = [110, 78, 20];

    pub(super) struct Sampler {
        generation: u32,
        last: Option<Instant>,
        times: VecDeque<f32>,
        minute: VecDeque<f32>,
        lanes: VecDeque<(Instant, [u8; 4])>,
        minute_ms: f32,
        presents: VecDeque<(Instant, u64)>,
        /// For Stages 2 & 3: cache `(mode, session_sec, pipeline_sig)` so the
        /// static top bar only re-rasterizes at 1 Hz instead of 4 Hz.
        last_static_bar: Option<(Mode, u64, String)>,
    }

    impl Sampler {
        fn new(generation: u32) -> Self {
            Self {
                generation,
                last: None,
                times: VecDeque::with_capacity(GRAPH + 1),
                minute: VecDeque::new(),
                lanes: VecDeque::new(),
                minute_ms: 0.0,
                presents: VecDeque::with_capacity(PRESENT_SAMPLES + 1),
                last_static_bar: None,
            }
        }

        fn ingest(&mut self, ev: FrameEvent, discontinuous: bool) {
            // Discard obsolete events from prior generations rather than rolling back.
            if ev.generation != self.generation {
                return;
            }
            if discontinuous {
                // Exact post-loss boundary: break interval without fabricating a hitch.
                self.last = Some(ev.at);
                return;
            }
            if let Some(prev) = self.last {
                let ms = ev.at.saturating_duration_since(prev).as_secs_f32() * 1000.0;
                if ms > 1000.0 {
                    self.times.clear();
                    self.presents.clear();
                } else {
                    self.times.push_back(ms);
                    if self.times.len() > GRAPH {
                        self.times.pop_front();
                    }
                }
                // Always retain real stalls (> 1 s) in minute lows.
                self.minute.push_back(ms);
                self.minute_ms += ms;
                while self.minute.len() > 1 && self.minute_ms - self.minute[0] >= LOWS_OVER_MS {
                    self.minute_ms -= self.minute.pop_front().unwrap_or(0.0);
                }
            }
            self.last = Some(ev.at);
        }
    }

    /// Lock-free frame timestamp ring fed by the Present thread when HUD is visible
    /// and drained exclusively by the off-thread `perf-hud` worker.
    static FRAME_RING: SpscRing<FrameEvent, 4096> = SpscRing::new();

    struct WakeState {
        seq: u64,
        force_bar: bool,
    }

    static WORKER: Mutex<Option<Arc<(Mutex<WakeState>, Condvar)>>> = Mutex::new(None);
    static WORKER_READY: AtomicBool = AtomicBool::new(false);
    static WORKER_SPAWN_ATTEMPTS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    const MAX_WORKER_SPAWN_ATTEMPTS: u32 = 3;

    fn worker_signal() -> Option<Arc<(Mutex<WakeState>, Condvar)>> {
        let mut guard = WORKER.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pair) = guard.as_ref() {
            return Some(Arc::clone(pair));
        }
        let attempt = WORKER_SPAWN_ATTEMPTS.fetch_add(1, Ordering::Relaxed);
        if attempt >= MAX_WORKER_SPAWN_ATTEMPTS {
            return None;
        }
        let pair = Arc::new((Mutex::new(WakeState { seq: 0, force_bar: false }), Condvar::new()));
        let worker_pair = Arc::clone(&pair);
        match std::thread::Builder::new()
            .name("perf-hud".into())
            .spawn(move || worker_loop(worker_pair))
        {
            Ok(_) => {
                *guard = Some(Arc::clone(&pair));
                WORKER_READY.store(true, Ordering::Release);
                Some(pair)
            }
            Err(e) => {
                if attempt == 0 {
                    tracing::warn!(error = %e, "overlay: failed to spawn perf-hud worker");
                }
                None
            }
        }
    }

    pub(super) fn wake_worker(force_bar: bool) {
        if let Some(pair) = worker_signal() {
            let mut st = pair.0.lock().unwrap_or_else(|e| e.into_inner());
            st.seq = st.seq.wrapping_add(1);
            st.force_bar |= force_bar;
            pair.1.notify_one();
        }
    }

    pub(super) fn wake_if_running_nonblocking(force_bar: bool) {
        if !WORKER_READY.load(Ordering::Acquire) {
            return;
        }
        let Ok(guard) = WORKER.try_lock() else {
            return;
        };
        let Some(pair) = guard.clone() else {
            return;
        };
        drop(guard);
        if let Ok(mut st) = pair.0.try_lock() {
            st.seq = st.seq.wrapping_add(1);
            st.force_bar |= force_bar;
            drop(st);
            pair.1.notify_one();
        }
    }

    pub(super) fn wake_if_running(force_bar: bool) {
        if !WORKER_READY.load(Ordering::Acquire) {
            return;
        }
        let pair = WORKER.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(pair) = pair {
            let mut st = pair.0.lock().unwrap_or_else(|e| e.into_inner());
            st.seq = st.seq.wrapping_add(1);
            st.force_bar |= force_bar;
            pair.1.notify_one();
        }
    }

    fn worker_loop(pair: Arc<(Mutex<WakeState>, Condvar)>) {
        let mut sampler: Option<Sampler> = None;
        let mut last_cpu_poll: Option<Instant> = None;
        loop {
            let m = mode();
            if m == Mode::Off {
                FRAME_RING.clear();
                sampler = None;
                last_cpu_poll = None;
                let mut st = pair.0.lock().unwrap_or_else(|e| e.into_inner());
                while mode() == Mode::Off {
                    st = pair.1.wait(st).unwrap_or_else(|e| e.into_inner());
                }
                continue;
            }

            let generation = GENERATION.load(Ordering::Acquire);
            let s = sampler.get_or_insert_with(|| Sampler::new(generation));
            if s.generation != generation {
                *s = Sampler::new(generation);
            }
            let _ = FRAME_RING.drain(|ev, gap| s.ingest(ev, gap));
            let now = Instant::now();
            if last_cpu_poll.is_none_or(|t| now.saturating_duration_since(t) >= CPU_POLL_INTERVAL) {
                last_cpu_poll = Some(now);
                let cpu = crate::host::cpu_usage_percent().unwrap_or(f32::NAN);
                CPU_BUSY.store(cpu.to_bits(), Ordering::Relaxed);
            }
            s.presents.push_back((now, PRESENTS.load(Ordering::Relaxed)));
            if s.presents.len() > PRESENT_SAMPLES {
                s.presents.pop_front();
            }

            let (seen_seq, force_bar) = {
                let mut st = pair.0.lock().unwrap_or_else(|e| e.into_inner());
                let f = st.force_bar;
                st.force_bar = false;
                (st.seq, f)
            };

            // Build panels OUTSIDE `PUBLISH_LOCK` so DXGI/memory/process queries
            // never block F9/F10 toggles, then publish under a short lock only if
            // both mode and generation still match the sampler's generation.
            let sampler_gen = s.generation;
            let built = s.build_panels(m, force_bar);
            let m_now = {
                let _pub_guard = super::PUBLISH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
                let m_now = mode();
                if m_now == m && sampler_gen == generation && GENERATION.load(Ordering::Acquire) == generation {
                    match built {
                        BuiltPanels::None => {}
                        BuiltPanels::Bar(bar) => {
                            super::super::hide_corner();
                            super::super::show_bar(bar);
                        }
                        BuiltPanels::Detailed { bar, corner } => {
                            if let Some(bar) = bar {
                                super::super::show_bar(bar);
                            }
                            super::super::show_in_corner(corner);
                        }
                    }
                }
                m_now
            };

            let cadence = match m_now {
                Mode::Bar => REFRESH_BAR,
                Mode::Standard | Mode::Full => REFRESH_DETAILED,
                Mode::Off => continue,
            };
            let st = pair.0.lock().unwrap_or_else(|e| e.into_inner());
            if st.seq == seen_seq && mode() != Mode::Off {
                let _ = pair.1.wait_timeout(st, cadence).unwrap_or_else(|e| e.into_inner());
            }
        }
    }

    /// Lock-free Present-thread hook: only called when `vis.has_hud()` is true.
    /// Pushes one timestamp into `FRAME_RING` with zero locks, allocations, or
    /// thread creation on the Present thread (worker startup lives in `switch` /
    /// `ensure_worker_if_active`).
    pub(crate) fn frame() {
        super::samples::FRAMES.fetch_add(1, Ordering::Relaxed);
        let _ = FRAME_RING.try_push(FrameEvent {
            at: Instant::now(),
            generation: GENERATION.load(Ordering::Relaxed),
            kind: EventKind::Real,
            us: 0,
            extra: 0,
        });
    }

    fn span(column: u16, text: impl Into<String>, tone: Tone) -> Span {
        Span { column, text: text.into(), tone }
    }

    pub(super) fn ascii_clean(text: &str) -> String {
        text.chars()
            .map(|c| if (0x20..=0x7E).contains(&(c as u32)) { c } else { ' ' })
            .collect()
    }

    pub(super) fn fit(text: &str, max: usize) -> String {
        let ascii = ascii_clean(text);
        let count = ascii.chars().count();
        if count <= max {
            return ascii;
        }
        if max <= 2 {
            return ascii.chars().take(max).collect();
        }
        let mut out: String = ascii.chars().take(max - 2).collect();
        out.push_str("..");
        out
    }

    fn right(columns: u16, text: impl Into<String>, tone: Tone) -> Span {
        let text = text.into();
        let len = text.chars().count() as u16;
        span(columns.saturating_sub(len), text, tone)
    }

    fn line(columns: u16, label: &str, value: impl AsRef<str>, tone: Tone) -> Row {
        let label_len = label.chars().count();
        let avail = usize::from(columns).saturating_sub(label_len + usize::from(label_len > 0));
        let fitted = fit(value.as_ref(), avail);
        let mut spans = Vec::with_capacity(2);
        if !label.is_empty() {
            spans.push(span(0, label, Tone::Dim));
        }
        spans.push(right(columns, fitted, tone));
        Row { band: Band::Plain, spans }
    }

    fn rule() -> Row {
        Row { band: Band::Rule, spans: Vec::new() }
    }

    pub(super) fn format_session(secs: u64) -> String {
        let h = secs / 3600;
        let m = (secs % 3600) / 60;
        let s = secs % 60;
        format!("{h:02}:{m:02}:{s:02}")
    }

    fn short_res(w: u32, h: u32) -> String {
        match (w, h) {
            (3840, 2160) => "4K".to_owned(),
            (2560, 1440) => "1440p".to_owned(),
            (1920, 1080) => "1080p".to_owned(),
            (1280, 720) => "720p".to_owned(),
            _ => format!("{w}x{h}"),
        }
    }

    fn short_scale_res(out_w: u32, out_h: u32, ren_w: u32, ren_h: u32, detailed: bool) -> Option<String> {
        if ren_w == 0 || ren_h == 0 || (ren_w == out_w && ren_h == out_h) {
            return None;
        }
        if detailed {
            Some(format!("({ren_w}x{ren_h})"))
        } else {
            // Concise "(960p)" on standard 16:9 ratios, else "(WxH)".
            let is_16_9 = (ren_w * 9).abs_diff(ren_h * 16) <= 144;
            if is_16_9 {
                Some(format!("({ren_h}p)"))
            } else {
                Some(format!("({ren_w}x{ren_h})"))
            }
        }
    }

    pub(super) fn upscaler_label(kind: UpscalerKind, version: Option<String>) -> String {
        match kind {
            UpscalerKind::BuiltIn => "Built-in".to_owned(),
            UpscalerKind::Dlss => "DLSS".to_owned(),
            UpscalerKind::Xess => version.map_or_else(|| "XeSS".to_owned(), |v| format!("XeSS {v}")),
            UpscalerKind::Fsr => match version {
                Some(v) => format!("FSR {}", v.trim_end_matches(" *").trim()),
                None => "FSR".to_owned(),
            },
        }
    }

    pub(super) fn generator_label(xess: u32, host: Option<(Generator, u32, Option<String>)>) -> Option<String> {
        if xess > 0 {
            return Some(format!("FG{}x XeSS", xess + 1));
        }
        let (kind, mult, ver) = host?;
        Some(match (kind, ver) {
            (Generator::Fsr, Some(v)) => format!("FG{mult}x {v}"),
            (Generator::Fsr, None) => format!("FG{mult}x FSR"),
            (Generator::Dlss, _) => format!("FG{mult}x DLSS"),
            (Generator::Anr, _) => format!("FG{mult}x ANR"),
        })
    }

    /// Builds the Render Pipeline tokens prefixed by the compact console pill:
    /// `[XSX]  [Resolution] [(scale)] · [Upscaler+ver] · [FGx#+ver] · [SDR/HDR+tonemap]`.
    fn pipeline_tokens(detailed_scale: bool) -> (Vec<HudToken>, String) {
        let mut toks = vec![console_pill()];
        let mut sig = String::new();
        let mut has_stat = false;

        let (kind, version, _scale) = crate::dlss::active_upscaler();
        if let Some((ow, oh)) = output_size() {
            let out_s = short_res(ow, oh);
            sig.push_str(&out_s);
            toks.push(HudToken::Text { text: out_s, tone: Tone::Heading, gap_before: 12 });
            let (rw, rh) = match kind {
                UpscalerKind::BuiltIn => {
                    let rw = ((ow * 2 / 3) / 16).max(1) * 16;
                    let rh = ((oh * 2 / 3) / 16).max(1) * 16;
                    (rw, rh)
                }
                UpscalerKind::Dlss | UpscalerKind::Fsr | UpscalerKind::Xess => {
                    let (w, h) = crate::dlss::render_size(ow as i32, oh as i32);
                    (w.max(0) as u32, h.max(0) as u32)
                }
            };
            if let Some(sc) = short_scale_res(ow, oh, rw, rh, detailed_scale) {
                sig.push_str(&sc);
                toks.push(HudToken::Text { text: sc, tone: Tone::Dim, gap_before: 6 });
            }
            has_stat = true;
        }

        let up_text = upscaler_label(kind, version);
        sig.push('|');
        sig.push_str(&up_text);
        if has_stat {
            toks.push(HudToken::Dot { gap_before: 12 });
        }
        toks.push(HudToken::Text {
            text: ascii_clean(&up_text),
            tone: Tone::Later,
            gap_before: 12,
        });
        has_stat = true;

        if let Some(fg_text) = generator_label(crate::xefg::generated_each(), crate::dlssfg::fg_summary()) {
            sig.push('|');
            sig.push_str(&fg_text);
            if has_stat {
                toks.push(HudToken::Dot { gap_before: 12 });
            }
            toks.push(HudToken::Text { text: ascii_clean(&fg_text), tone: Tone::Now, gap_before: 12 });
        }

        let hdr_text = crate::hdr::overlay_label();
        sig.push('|');
        sig.push_str(hdr_text);
        // Reserve amber strictly for warnings; HDR uses clean warm-ivory.
        let hdr_tone = if hdr_text.starts_with("HDR") { Tone::Rgb(HDR_IVORY) } else { Tone::Dim };
        if has_stat {
            toks.push(HudToken::Dot { gap_before: 12 });
        }
        toks.push(HudToken::Text { text: hdr_text.to_owned(), tone: hdr_tone, gap_before: 12 });

        (toks, sig)
    }

    fn os_group(s: &specs::Specs) -> HudGroup {
        let mut tokens = vec![HudToken::Text {
            text: ascii_clean(&s.os_distro),
            tone: Tone::Text,
            gap_before: 0,
        }];
        if let Some(p) = &s.proton {
            tokens.push(HudToken::Dot { gap_before: 14 });
            tokens.push(HudToken::Text { text: ascii_clean(p), tone: Tone::Dim, gap_before: 14 });
        }
        if let Some(d) = &s.gpu_driver {
            tokens.push(HudToken::Dot { gap_before: 14 });
            tokens.push(HudToken::Text { text: ascii_clean(d), tone: Tone::Dim, gap_before: 14 });
        }
        HudGroup { tokens }
    }

    fn console_pill() -> HudToken {
        let label = match crate::console::current() {
            crate::console::Console::SeriesX => "XSX",
            crate::console::Console::SeriesS => "XSS",
        };
        HudToken::Pill {
            text: label.to_owned(),
            fg: [250, 250, 250],
            bg: CONSOLE_BG,
            border: CONSOLE_BORDER,
            gap_before: 0,
        }
    }

    fn brand_group(build: &str) -> HudGroup {
        let clean = ascii_clean(build);
        let (base, dirty) = match clean.strip_suffix("-dirty") {
            Some(b) => (b.to_owned(), true),
            None => (clean, false),
        };
        let mut tokens = vec![
            HudToken::Emblem,
            HudToken::Text { text: base, tone: Tone::Dim, gap_before: 8 },
        ];
        if dirty {
            tokens.push(HudToken::Text { text: "*".to_owned(), tone: Tone::Fixed, gap_before: 0 });
        }
        HudGroup { tokens }
    }

    fn pcie_is_degraded(s: &specs::Specs, cur: specs::PcieLink) -> bool {
        s.pcie_max
            .is_some_and(|m| cur.gen_x10 < m.gen_x10 || cur.width < m.width)
    }

    fn rebar_pill(rebar: RebarState, gap_before: u16) -> Option<HudToken> {
        match rebar {
            RebarState::Sam => Some(HudToken::Pill {
                text: "SAM".to_owned(),
                fg: SAM_FG,
                bg: SAM_BG,
                border: SAM_BORDER,
                gap_before,
            }),
            RebarState::Rebar => Some(HudToken::Pill {
                text: "ReBAR".to_owned(),
                fg: SAM_FG,
                bg: SAM_BG,
                border: SAM_BORDER,
                gap_before,
            }),
            RebarState::Off => Some(HudToken::Pill {
                text: "No ReBAR".to_owned(),
                fg: WARN_FG,
                bg: WARN_BG,
                border: WARN_BORDER,
                gap_before,
            }),
            RebarState::Unknown => None,
        }
    }

    fn rate_and_time(ms: f32) -> String {
        let time = if ms < 99.95 { format!("{ms:.1}") } else { format!("{ms:.0}") };
        format!("{:>3.0} fps {time:>6} ms", 1000.0 / ms.max(0.001))
    }

    fn gb(bytes: u64) -> f64 {
        bytes as f64 / f64::from(1u32 << 30)
    }

    /// Snaps OS-reported total RAM (which omits BIOS/iGPU carveouts, e.g. 60.4 GiB
    /// on a 64 GiB system) to the installed physical DIMM tier when within 12%.
    pub(super) fn physical_ram_gb(bytes: u64) -> u64 {
        let raw = gb(bytes);
        const TIERS: [u64; 12] = [4, 8, 12, 16, 24, 32, 48, 64, 96, 128, 192, 256];
        for tier in TIERS {
            let t = tier as f64;
            if raw >= t * 0.88 && raw <= t * 1.02 {
                return tier;
            }
        }
        raw.round() as u64
    }

    /// Formats PCIe bus throughput cleanly without dead `0.0G/s` values.
    pub(super) fn format_bus_rate(gb_s: f32, compact: bool) -> String {
        if gb_s >= 0.95 {
            if compact { format!("{gb_s:.1}G/s") } else { format!("{gb_s:.1} GB/s") }
        } else {
            let mb_s = (gb_s * 1000.0).max(0.0);
            if compact { format!("{mb_s:.0}M/s") } else { format!("{mb_s:.0} MB/s") }
        }
    }

    /// Fixed-width `(value_4ch, unit_3ch)` PCIe bus rate for zero-jitter single-row bar slots
    /// so the numeric value and dimmed unit align cleanly (`" 1.9"` + `"G/s"`, `" 320"` + `"M/s"`).
    pub(super) fn format_bus_rate_parts(gb_s: f32) -> (String, &'static str) {
        if gb_s >= 0.95 {
            (format!("{gb_s:>4.1}"), "G/s")
        } else {
            let mb_s = (gb_s * 1000.0).clamp(0.0, 999.0);
            (format!("{mb_s:>4.0}"), "M/s")
        }
    }

    /// Formats a degraded PCIe link concisely, e.g. `5.0 x8/16` (same gen) or `4.0x8/5.0x16` (gen drop).
    pub(super) fn format_pcie_degraded(cur: specs::PcieLink, max: specs::PcieLink) -> String {
        if cur.gen_x10 == max.gen_x10 {
            let gen_s = if cur.gen_x10 % 10 == 0 {
                format!("{}.0", cur.gen_x10 / 10)
            } else {
                format!("{}.{}", cur.gen_x10 / 10, cur.gen_x10 % 10)
            };
            format!("{gen_s} x{}/{}", cur.width, max.width)
        } else {
            format!("{}/{}", cur.format(), max.format())
        }
    }

    fn format_mb_per_frame(mb: f32) -> String {
        if mb >= 9.95 {
            format!("{mb:.0}M/f")
        } else {
            format!("{mb:.1}M/f")
        }
    }

    fn short_size(bytes: u64) -> String {
        if bytes >= 1 << 30 {
            format!("{:.1}G", gb(bytes))
        } else {
            format!("{}M", bytes >> 20)
        }
    }

    fn pool_colour(pool: Pool) -> [u8; 3] {
        match pool {
            Pool::Streamed => [239, 68, 68],
            Pool::Textures => [249, 115, 22],
            Pool::Geometry => [168, 85, 247],
            Pool::FedHeap => [234, 179, 8],
            Pool::Copies => [74, 222, 128],
            Pool::RayTracing => [236, 72, 153],
            Pool::Bind => [80, 214, 214],
            Pool::FrameGen => [244, 114, 182],
            Pool::Sharpen => [140, 232, 176],
            Pool::RayReconstruction => [129, 140, 248],
            Pool::Upload => [168, 196, 92],
            Pool::ReadBack => [204, 164, 126],
            Pool::Diagnostics => [164, 164, 196],
            Pool::AliasPool => [226, 232, 120],
        }
    }

    fn short_pool_name(pool: Pool) -> &'static str {
        match pool {
            Pool::Streamed => "streamed",
            Pool::Textures => "textures",
            Pool::Geometry => "geometry",
            Pool::FedHeap => "fed heap",
            Pool::Copies => "copies",
            Pool::RayTracing => "ray trace",
            Pool::Bind => "bind",
            Pool::FrameGen => "frame gen",
            Pool::Sharpen => "sharpen",
            Pool::RayReconstruction => "ray recon",
            Pool::Upload => "upload",
            Pool::ReadBack => "readback",
            Pool::Diagnostics => "diag",
            Pool::AliasPool => "alias",
        }
    }

    const FREE_COL: [u8; 3] = [100, 116, 139];
    const OTHER_COL: [u8; 3] = [113, 113, 122];
    const UNNAMED_COL: [u8; 3] = [63, 63, 70];
    const ROW_LEAST: u64 = 64 << 20;

    enum BuiltPanels {
        None,
        Bar(Panel),
        Detailed { bar: Option<Panel>, corner: Panel },
    }

    impl Sampler {
        fn build_panels(&mut self, m: Mode, force_bar: bool) -> BuiltPanels {
            match m {
                Mode::Off => BuiltPanels::None,
                Mode::Bar => BuiltPanels::Bar(self.stage1_bar()),
                Mode::Standard | Mode::Full => {
                    let sec = session_elapsed_secs();
                    let (pipe_toks, pipe_sig) = pipeline_tokens(true);
                    let bar_stale = force_bar
                        || self
                            .last_static_bar
                            .as_ref()
                            .is_none_or(|(pm, ps, psig)| *pm != m || *ps != sec || *psig != pipe_sig);
                    let bar = if bar_stale {
                        self.last_static_bar = Some((m, sec, pipe_sig));
                        Some(self.specs_bar(pipe_toks, sec))
                    } else {
                        None
                    };
                    self.sample_lanes();
                    super::samples::drain_delivery();
                    let corner = self.telemetry_card(m == Mode::Full);
                    BuiltPanels::Detailed { bar, corner }
                }
            }
        }

        /// Computes current `(avg_fps, avg_ms, fg_shown_fps)`.
        fn current_pacing(&self) -> (Option<f32>, Option<f32>, Option<f64>) {
            // XeSS contributes the SDK's actual extra frames at each
            // successful present, including zero on a skipped frame.
            let xess = crate::xefg::generated_each();
            let each = crate::dlssfg::generated_each().max(xess);
            let shown = match (self.presents.front(), self.presents.back()) {
                (Some(&(t0, c0)), Some(&(t1, c1))) if t1 > t0 && (each > 0 || (crate::dlssfg::xess_active() && crate::dlss::on())) => {
                    let rate = (c1 - c0) as f64 / t1.duration_since(t0).as_secs_f64();
                    // Only the AMD proxy still needs a multiplier estimate.
                    let amd = crate::fsrfg::proxy() && crate::dlssfg::running() == Some(Generator::Fsr);
                    Some(if amd { rate * f64::from(each + 1) } else { rate })
                }
                _ => None,
            };
            let (mut n, mut sum) = (0u32, 0.0f32);
            for &ms in self.times.iter().rev() {
                if sum >= RATE_OVER_MS {
                    break;
                }
                (n, sum) = (n + 1, sum + ms);
            }
            if n > 0 {
                (Some(n as f32 * 1000.0 / sum), Some(sum / n as f32), shown)
            } else {
                (None, None, shown)
            }
        }

        /// Recent bars scaled to `0..=255` with Event Horizon ruby/amber spike colouring.
        fn scaled_bars(&self, count: usize) -> (Vec<(u8, Tone)>, f32) {
            let slice_start = self.times.len().saturating_sub(count);
            let mut sorted: Vec<f32> = self.times.iter().skip(slice_start).copied().collect();
            let longest = sorted.iter().copied().fold(0.0f32, f32::max);
            sorted.sort_by(f32::total_cmp);
            let median = sorted.get(sorted.len() / 2).copied().unwrap_or(16.6);
            let top = longest.max(1000.0 / 30.0);
            let bars = self
                .times
                .iter()
                .skip(slice_start)
                .map(|&ms| {
                    let tone = if ms > 1.5 * median {
                        Tone::Rgb(RUBY_SPIKE)
                    } else if ms > 1.25 * median {
                        Tone::Rgb(WARM_SPIKE)
                    } else {
                        Tone::Rgb(BAR_NORM)
                    };
                    ((ms / top * 255.0).clamp(0.0, 255.0) as u8, tone)
                })
                .collect();
            (bars, top)
        }

        /// Pure builder for Stage 1 Bar (used by both production and unit tests).
        #[allow(clippy::too_many_arguments)]
        pub(super) fn build_stage1_bar(
            build: &str,
            avg_fps: Option<f32>,
            avg_ms: Option<f32>,
            fg_fps: Option<f64>,
            spark_bars: Vec<(u8, Tone)>,
            top_ms: f32,
            pipe_toks: Vec<HudToken>,
            s: &specs::Specs,
            cpu_busy: f32,
            gpu_busy: f32,
            vram: Option<(u64, u64)>,
            link: Option<specs::PcieLink>,
            bus_gb: f32,
            ram_used: u64,
            session_secs: u64,
        ) -> Panel {
            let g_brand = brand_group(build);

            // Group 2: [FPS] [(FG)] [ms] [36-bar framed frametime sparkline]
            let mut pace_toks = Vec::new();
            if let (Some(fps), Some(ms)) = (avg_fps, avg_ms) {
                pace_toks.push(HudToken::Text { text: format!("{fps:>3.0}"), tone: Tone::Heading, gap_before: 0 });
                if let Some(fg) = fg_fps {
                    let estimate = crate::fsrfg::proxy() && crate::dlssfg::running() == Some(Generator::Fsr);
                    let prefix = if estimate { "~" } else { "" };
                    pace_toks.push(HudToken::Text {
                        text: format!("{:>6}", format!("({prefix}{fg:.0})")),
                        tone: Tone::Now,
                        gap_before: 6,
                    });
                }
                let ms_tone = if ms >= 50.0 {
                    Tone::Rgb(RUBY_SPIKE)
                } else if ms >= 33.4 {
                    Tone::Fixed
                } else {
                    Tone::Text
                };
                pace_toks.push(HudToken::Text { text: format!("{ms:>5.1}"), tone: ms_tone, gap_before: 10 });
                pace_toks.push(HudToken::Text { text: "ms".to_owned(), tone: Tone::Dim, gap_before: 0 });
            } else {
                pace_toks.push(HudToken::Text { text: "  -".to_owned(), tone: Tone::Dim, gap_before: 0 });
                if fg_fps.is_some() {
                    pace_toks.push(HudToken::Text { text: "  (-)".to_owned(), tone: Tone::Dim, gap_before: 6 });
                }
                pace_toks.push(HudToken::Text { text: "  -.-".to_owned(), tone: Tone::Dim, gap_before: 10 });
                pace_toks.push(HudToken::Text { text: "ms".to_owned(), tone: Tone::Dim, gap_before: 0 });
            }
            const BAR_SPARK_SLOTS: usize = 36;
            let ref_16 = ((16.667 / top_ms) * 255.0).clamp(0.0, 255.0) as u8;
            pace_toks.push(HudToken::Spark {
                bars: spark_bars,
                slots: BAR_SPARK_SLOTS as u16,
                ref_line: (top_ms >= 20.0).then_some(ref_16),
                gap_before: 12,
            });
            let draws = f32::from_bits(DRAW_CALLS.load(Ordering::Relaxed));
            if draws.is_finite() {
                pace_toks.push(HudToken::Text { text: format!("{draws:>5.0} draws"), tone: Tone::Value, gap_before: 12 });
            }
            let g_pace = HudGroup { tokens: pace_toks };

            // Group 3: [XSX] [Resolution (scale) Upscaler FG HDR]
            let g_pipe = HudGroup { tokens: pipe_toks };

            // Group 4: [OS · Proton · Driver] (OS > CPU > GPU > RAM)
            let g_os = os_group(s);

            // Group 5: [Hardware + Paired Live Stats in exact CPU > GPU > RAM order]
            // Dot gap = 15 + 3 + 15 = 33px > max 1-digit internal label->value gap (6 + 24 = 30px)
            // so every percentage stays visually bound to its own hardware label!
            let mut hw_toks = Vec::new();
            let sensors = super::hardware::read();
            let power = |tokens: &mut Vec<HudToken>, d: super::hardware::Device| {
                // Right-align each reading independently with proportional type.
                let mut add = |text, gap_before| {
                    tokens.push(HudToken::Text { text, tone: Tone::Rgb(ROSE), gap_before });
                };
                if let Some(mhz) = d.mhz { add(format!("{mhz:4}MHz"), 8); }
                if let Some(w) = d.watts { add(format!("{w:3}W"), 8); }
                if let Some(p) = d.percent { add(format!("({p:3}%)"), 0); }
            };
            // CPU: `9800X3D  49%` (`%` dimmed)
            hw_toks.push(HudToken::Text { text: ascii_clean(&s.cpu_short), tone: Tone::Dim, gap_before: 0 });
            if !cpu_busy.is_nan() {
                hw_toks.push(HudToken::Text { text: format!("{cpu_busy:>3.0}"), tone: Tone::Heading, gap_before: 6 });
                hw_toks.push(HudToken::Text { text: "%".to_owned(), tone: Tone::Dim, gap_before: 0 });
            }
            power(&mut hw_toks, sensors.cpu);
            // GPU: `· RX 9070 XT 100%  VRAM 11.8/13.6G  PCIe 5.0x8 [SAM]  BUS  1.9G/s`
            hw_toks.push(HudToken::Dot { gap_before: 15 });
            hw_toks.push(HudToken::Text { text: ascii_clean(&s.gpu_short), tone: Tone::Dim, gap_before: 15 });
            if !gpu_busy.is_nan() {
                hw_toks.push(HudToken::Text { text: format!("{gpu_busy:>3.0}"), tone: Tone::Heading, gap_before: 6 });
                hw_toks.push(HudToken::Text { text: "%".to_owned(), tone: Tone::Dim, gap_before: 0 });
            }
            power(&mut hw_toks, sensors.gpu);
            if let Some((used, budget)) = vram {
                let over = used > budget;
                hw_toks.push(HudToken::Text { text: "VRAM".to_owned(), tone: Tone::Dim, gap_before: 12 });
                hw_toks.push(HudToken::Text {
                    text: format!("{:>4.1}", gb(used)),
                    tone: if over { Tone::Fixed } else { Tone::Heading },
                    gap_before: 6,
                });
                hw_toks.push(HudToken::Text {
                    text: format!("/{:>4.1}G", gb(budget)),
                    tone: Tone::Dim,
                    gap_before: 0,
                });
            }
            if let Some(l) = link {
                let deg = pcie_is_degraded(s, l);
                hw_toks.push(HudToken::Text { text: "PCIe".to_owned(), tone: Tone::Dim, gap_before: 12 });
                hw_toks.push(HudToken::Text {
                    text: l.format(),
                    tone: if deg { Tone::Fixed } else { Tone::Rgb(ROSE) },
                    gap_before: 6,
                });
            }
            if let Some(pill) = rebar_pill(s.rebar, 6) {
                hw_toks.push(pill);
            }
            if !bus_gb.is_nan() {
                let (val, unit) = format_bus_rate_parts(bus_gb);
                hw_toks.push(HudToken::Text { text: "BUS".to_owned(), tone: Tone::Dim, gap_before: 12 });
                hw_toks.push(HudToken::Text { text: val, tone: Tone::Rgb(ROSE), gap_before: 6 });
                hw_toks.push(HudToken::Text { text: unit.to_owned(), tone: Tone::Dim, gap_before: 0 });
            }
            // RAM: `· DDR5-6400  7.6/64G`
            hw_toks.push(HudToken::Dot { gap_before: 15 });
            let ram_label = s.ram_spec.as_deref().unwrap_or("RAM");
            hw_toks.push(HudToken::Text { text: ascii_clean(ram_label), tone: Tone::Dim, gap_before: 15 });
            hw_toks.push(HudToken::Text { text: format!("{:>4.1}", gb(ram_used)), tone: Tone::Heading, gap_before: 6 });
            if s.ram_total > 0 {
                hw_toks.push(HudToken::Text {
                    text: format!("/{}G", physical_ram_gb(s.ram_total)),
                    tone: Tone::Dim,
                    gap_before: 0,
                });
            } else {
                hw_toks.push(HudToken::Text { text: "G".to_owned(), tone: Tone::Dim, gap_before: 0 });
            }
            let g_hw = HudGroup { tokens: hw_toks };

            let g_sess = HudGroup {
                tokens: vec![HudToken::Text {
                    text: format_session(session_secs),
                    tone: Tone::Dim,
                    gap_before: 0,
                }],
            };

            Panel {
                columns: 120,
                rows: vec![Row {
                    band: Band::HudBar {
                        groups: vec![g_brand, g_pace, g_pipe, g_os, g_hw, g_sess],
                        right: Vec::new(),
                    },
                    spans: Vec::new(),
                }],
            }
        }

        /// Pure builder for Stages 2 & 3 Static Specs Top Bar (used by both production and unit tests).
        pub(super) fn build_specs_bar(
            build: &str,
            pipe_toks: Vec<HudToken>,
            s: &specs::Specs,
            link: Option<specs::PcieLink>,
            session_secs: u64,
        ) -> Panel {
            let g_brand = brand_group(build);
            let g_pipe = HudGroup { tokens: pipe_toks };
            let g_os = os_group(s);

            // Hardware in exact CPU > GPU > RAM order (label-first, consistent with Stage 1!)
            let mut hw_toks = Vec::new();
            hw_toks.push(HudToken::Text { text: ascii_clean(&s.cpu_short), tone: Tone::Heading, gap_before: 0 });
            if s.cpu_threads > 0 {
                hw_toks.push(HudToken::Text {
                    text: format!("({}T)", s.cpu_threads),
                    tone: Tone::Dim,
                    gap_before: 6,
                });
            }
            hw_toks.push(HudToken::Dot { gap_before: 14 });
            hw_toks.push(HudToken::Text { text: ascii_clean(&s.gpu_short), tone: Tone::Heading, gap_before: 14 });
            if s.gpu_vram_gb > 0 {
                hw_toks.push(HudToken::Text { text: "VRAM".to_owned(), tone: Tone::Dim, gap_before: 12 });
                hw_toks.push(HudToken::Text {
                    text: format!("{}G", s.gpu_vram_gb),
                    tone: Tone::Text,
                    gap_before: 6,
                });
            }
            if let Some(l) = link {
                let deg = pcie_is_degraded(s, l);
                let text = if deg && let Some(m) = s.pcie_max {
                    format_pcie_degraded(l, m)
                } else {
                    l.format()
                };
                hw_toks.push(HudToken::Text { text: "PCIe".to_owned(), tone: Tone::Dim, gap_before: 12 });
                hw_toks.push(HudToken::Text {
                    text,
                    tone: if deg { Tone::Fixed } else { Tone::Rgb(ROSE) },
                    gap_before: 6,
                });
            }
            if let Some(pill) = rebar_pill(s.rebar, 6) {
                hw_toks.push(pill);
            }
            if s.ram_total > 0 || s.ram_spec.is_some() {
                hw_toks.push(HudToken::Dot { gap_before: 14 });
                let ram_label = s.ram_spec.as_deref().unwrap_or("RAM");
                hw_toks.push(HudToken::Text { text: ascii_clean(ram_label), tone: Tone::Heading, gap_before: 14 });
                if s.ram_total > 0 {
                    hw_toks.push(HudToken::Text {
                        text: format!("{}G", physical_ram_gb(s.ram_total)),
                        tone: Tone::Dim,
                        gap_before: 8,
                    });
                }
            }
            let g_hw = HudGroup { tokens: hw_toks };

            let g_sess = HudGroup {
                tokens: vec![HudToken::Text {
                    text: format_session(session_secs),
                    tone: Tone::Dim,
                    gap_before: 0,
                }],
            };

            Panel {
                columns: 120,
                rows: vec![Row {
                    band: Band::HudBar {
                        groups: vec![g_brand, g_pipe, g_os, g_hw, g_sess],
                        right: Vec::new(),
                    },
                    spans: Vec::new(),
                }],
            }
        }

        /// Stage 1 (`F9 x 1`, Default): Single-row grouped bar in exact user order.
        fn stage1_bar(&self) -> Panel {
            let s = specs::get();
            let build = crate::host::build_name().unwrap_or("unknown");
            let (avg_fps, avg_ms, fg_fps) = self.current_pacing();
            let (spark_bars, top_ms) = self.scaled_bars(36);
            let (pipe_toks, _) = pipeline_tokens(false);
            let cpu_busy = f32::from_bits(CPU_BUSY.load(Ordering::Relaxed));
            let gpu_busy = f32::from_bits(GPU_BUSY.load(Ordering::Relaxed));
            let vram = crate::host::host()
                .and_then(|h| h.video_memory_groups())
                .map(|g| (g[0][1], g[0][0]));
            let link = specs::live_pcie(s);
            let bus_gb = f32::from_bits(BUS_GB_S.load(Ordering::Relaxed));
            let ram_used = crate::host::private_resident();
            Self::build_stage1_bar(
                build,
                avg_fps,
                avg_ms,
                fg_fps,
                spark_bars,
                top_ms,
                pipe_toks,
                s,
                cpu_busy,
                gpu_busy,
                vram,
                link,
                bus_gb,
                ram_used,
                session_elapsed_secs(),
            )
        }

        /// Stages 2 & 3 Top Bar: compact static identity (1 Hz refresh for session clock).
        fn specs_bar(&self, pipe_toks: Vec<HudToken>, session_secs: u64) -> Panel {
            let s = specs::get();
            let build = crate::host::build_name().unwrap_or("unknown");
            Self::build_specs_bar(build, pipe_toks, s, specs::live_pcie(s), session_secs)
        }

        fn lows(&self, cols: u16) -> Vec<Row> {
            let mut rows = Vec::new();
            // 3. 1-minute lows: all 3 rows in both Standard and Full, unless
            // LARP_PERF_LOWS=0 hides them.
            if lows_shown() {
                let mut slowest: Vec<f32> = self.minute.iter().copied().collect();
                slowest.sort_by(|a, b| b.total_cmp(a));
                let low = |share: f32| {
                    let k = ((slowest.len() as f32 * share).ceil() as usize).max(1);
                    slowest[..k].iter().sum::<f32>() / k as f32
                };
                if slowest.len() >= LOWS_LEAST {
                    rows.push(line(cols, "1% low", rate_and_time(low(0.01)), Tone::Heading));
                    rows.push(line(cols, "0.1% low", rate_and_time(low(0.001)), Tone::Text));
                    rows.push(line(cols, "longest", rate_and_time(slowest[0]), Tone::Value));
                } else {
                    for label in ["1% low", "0.1% low", "longest"] {
                        rows.push(line(cols, label, "-", Tone::Dim));
                    }
                }
            }
            rows
        }

        fn memory(&self, cols: u16, full: bool) -> Vec<Row> {
            let s = specs::get();
            let mut rows = Vec::new();
            // 5. PCIe bus throughput + link/SAM/readback.
            let bus_gb = f32::from_bits(BUS_GB_S.load(Ordering::Relaxed));
            let burst_gb = f32::from_bits(BURST_GB_S.load(Ordering::Relaxed));
            let copy_mb = f32::from_bits(COPY_MB.load(Ordering::Relaxed));
            let back_mb = f32::from_bits(BACK_MB.load(Ordering::Relaxed));
            let link_opt = specs::live_pcie(s);
            let link_deg = link_opt.is_some_and(|l| pcie_is_degraded(s, l));

            if full {
                if !bus_gb.is_nan() {
                    let rate_s = format_bus_rate(bus_gb, true);
                    let mpf_s = format_mb_per_frame(copy_mb);
                    let up_val = if !burst_gb.is_nan() {
                        format!("{rate_s} {burst_gb:.1}b {mpf_s}")
                    } else {
                        format!("{rate_s} {mpf_s}")
                    };
                    rows.push(line(cols, "PCIe up", up_val, Tone::Rgb(ROSE)));
                }
                let link_s = link_opt.map_or_else(|| "-".to_owned(), specs::PcieLink::format);
                let rb_s = match s.rebar {
                    RebarState::Sam => " SAM",
                    RebarState::Rebar => " ReBAR",
                    RebarState::Off => " No ReBAR",
                    RebarState::Unknown => "",
                };
                let dn_s = if !back_mb.is_nan() && back_mb >= 0.05 {
                    format!(" {back_mb:.1}M/f dn")
                } else {
                    String::new()
                };
                let link_tone = if link_deg || s.rebar == RebarState::Off {
                    Tone::Fixed
                } else {
                    Tone::Now
                };
                rows.push(line(cols, "PCIe link", format!("{link_s}{rb_s}{dn_s}"), link_tone));
            } else if !bus_gb.is_nan() {
                let pcie_lbl = match (link_opt, s.rebar) {
                    (Some(l), RebarState::Sam) => format!("PCIe {} SAM", l.format()),
                    (Some(l), RebarState::Rebar) => format!("PCIe {} ReBAR", l.format()),
                    (Some(l), RebarState::Off) => format!("PCIe {} NoRB", l.format()),
                    (Some(l), RebarState::Unknown) => format!("PCIe {}", l.format()),
                    (None, _) => "PCIe bus".to_owned(),
                };
                let rate_s = format_bus_rate(bus_gb, false);
                let bus_val = if !burst_gb.is_nan() {
                    format!("{rate_s}  {burst_gb:.1}b")
                } else {
                    rate_s
                };
                rows.push(line(
                    cols,
                    &fit(&pcie_lbl, 18),
                    bus_val,
                    if link_deg { Tone::Fixed } else { Tone::Rgb(ROSE) },
                ));
            }

            // 6. VRAM + stacked DualMeter (+ compact 2-column pool grid in Full mode) [CPU > GPU > RAM order].
            let vmem = crate::host::host().and_then(|h| h.video_memory_groups());
            if let Some(g) = vmem {
                let budget = g[0][0];
                let used = g[0][1];
                let target = crate::cardmem::figures().map_or(budget, |f| f.target());
                let over = used > budget;
                let vram_tone = if over { Tone::Fixed } else { Tone::Value };
                if full {
                    rows.push(line(
                        cols,
                        "VRAM",
                        format!("{:.1} / {:.1}t / {:.1}G", gb(used), gb(target), gb(budget)),
                        vram_tone,
                    ));
                } else {
                    rows.push(line(cols, "VRAM", format!("{:.1} / {:.1} GB", gb(used), gb(budget)), vram_tone));
                }
                push_vram_meter(&mut rows, budget, target, used, full);
            }

            // 7. RAM (and shared memory in Full mode) [CPU > GPU > RAM order].
            let ram_used = crate::host::private_resident();
            let ram_lbl = s.ram_spec.as_deref().unwrap_or("RAM");
            let capacity = physical_ram_gb(s.ram_total);
            if full && let Some(g) = vmem && g[1][1] >= 64 << 20 {
                let ram_val = if capacity > 0 {
                    format!("{:.1}/{capacity}G  {:.1}G sh", gb(ram_used), gb(g[1][1]))
                } else {
                    format!("{:.1}G  {:.1}G sh", gb(ram_used), gb(g[1][1]))
                };
                rows.push(line(cols, &format!("{ram_lbl} / Sh"), ram_val, Tone::Text));
            } else {
                let ram_val = if capacity > 0 {
                    format!("{:.1} / {capacity} GB", gb(ram_used))
                } else {
                    format!("{:.1} GB", gb(ram_used))
                };
                rows.push(line(cols, ram_lbl, ram_val, Tone::Text));
            }

            if capacity > 0 {
                let fraction = (u128::from(ram_used) * u128::from(u16::MAX) / (u128::from(capacity) << 30))
                    .min(u128::from(u16::MAX)) as u16;
                rows.push(Row {
                    band: Band::DualMeter {
                        parts: vec![(fraction, [246, 78, 91])],
                        target: None,
                        budget: None,
                        thick: 6,
                    },
                    spans: Vec::new(),
                });
            }
            rows.push(rule());

            // 8. Pipelines + live compile queue.
            let [made, loaded, making, waiting] = crate::pipeline::host_counts();
            if waiting > 0 {
                rows.push(line(
                    cols,
                    "Pipelines",
                    format!("{}  {making}/{} comp", made + loaded, waiting),
                    Tone::Fixed,
                ));
            } else {
                rows.push(line(cols, "Pipelines", format!("{}", made + loaded), Tone::Dim));
            }

            rows
        }
    }

    mod dashboard;

    fn push_vram_meter(rows: &mut Vec<Row>, budget: u64, target: u64, used: u64, pool_grid: bool) {
        let a = crate::hostmem::now();
        let mut parts: Vec<(&'static str, u64, [u8; 3])> = a
            .largest(Place::Card)
            .into_iter()
            .map(|(p, bytes)| (short_pool_name(p), bytes, pool_colour(p)))
            .collect();
        if a.free[Place::Card as usize] > 0 {
            parts.push(("free", a.free[Place::Card as usize], FREE_COL));
        }
        parts.sort_by_key(|&(_, bytes, _)| std::cmp::Reverse(bytes));
        let named = a.total(Place::Card);
        let unnamed = used.saturating_sub(named);
        let scale = budget.max(used).max(named).max(target).max(1);
        let share = |bytes: u64| (u128::from(bytes) * u128::from(u16::MAX) / u128::from(scale)) as u16;
        let stacked = parts
            .iter()
            .map(|&(_, bytes, c)| (share(bytes), c))
            .chain((unnamed > 0).then_some((share(unnamed), UNNAMED_COL)))
            .collect();
        rows.push(Row {
            band: Band::DualMeter {
                parts: stacked,
                target: (target > 0 && target != budget).then(|| share(target)),
                budget: Some(share(budget)),
                thick: 5,
            },
            spans: Vec::new(),
        });
        if !pool_grid {
            return;
        }
        if unnamed > 0 {
            let at = parts.iter().position(|p| p.1 < unnamed).unwrap_or(parts.len());
            parts.insert(at, ("unnamed", unnamed, UNNAMED_COL));
        }
        let small: u64 = parts.iter().filter(|p| p.1 < ROW_LEAST).map(|p| p.1).sum();
        parts.retain(|p| p.1 >= ROW_LEAST);
        if small > 0 {
            parts.push(("other", small, OTHER_COL));
        }
        for pair in parts.chunks(2) {
            let left = (pair[0].0, short_size(pair[0].1), pair[0].2);
            let right = pair.get(1).map(|p| (p.0, short_size(p.1), p.2));
            rows.push(Row { band: Band::PoolRow { left, right }, spans: Vec::new() });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pipeline_labels_identify_xess_independently() {
        use crate::dlss::UpscalerKind;
        use crate::dlssfg::Generator;
        assert_eq!(sampler::upscaler_label(UpscalerKind::Xess, Some("2.0.2".into())), "XeSS 2.0.2");
        assert_eq!(sampler::upscaler_label(UpscalerKind::Xess, None), "XeSS");
        assert_eq!(sampler::generator_label(1, None).as_deref(), Some("FG2x XeSS"));
        assert_eq!(sampler::generator_label(3, None).as_deref(), Some("FG4x XeSS"));
        assert_eq!(sampler::generator_label(0, None), None);
        assert_eq!(sampler::generator_label(0, Some((Generator::Fsr, 2, None))).as_deref(), Some("FG2x FSR"));
    }

    #[test]
    fn every_cycle_length_returns_to_off_even_with_repeated_views() {
        for count in 1..=VIEWS {
            let mut cycle = Cycle::new();
            cycle.count = count;
            let mut current = 0;
            for expected in 1..=count {
                current = cycle.advance(current);
                assert_eq!(current, expected);
            }
            assert_eq!(cycle.advance(current), 0);
            current = 0;
            cycle.slots.fill(VIEWS);
            for _ in 0..count {
                current = cycle.advance(current);
                assert_eq!(current, VIEWS);
            }
            assert_eq!(cycle.advance(current), 0);
        }
    }

    #[test]
    fn env_parsing_maps_bar_as_default_enabled() {
        assert_eq!(Mode::from_env(""), Mode::Off);
        assert_eq!(Mode::from_env("0"), Mode::Off);
        assert_eq!(Mode::from_env("off"), Mode::Off);
        assert_eq!(Mode::from_env("1"), Mode::Bar);
        assert_eq!(Mode::from_env("bar"), Mode::Bar);
        assert_eq!(Mode::from_env("compact"), Mode::Bar);
        assert_eq!(Mode::from_env("standard"), Mode::Standard);
        assert_eq!(Mode::from_env("FULL"), Mode::Full);
    }

    #[test]
    fn bar_edge_and_corner_movement_do_not_loop() {
        assert_eq!(BarEdge::Top.step(Direction::Up), BarEdge::Top);
        assert_eq!(BarEdge::Top.step(Direction::Down), BarEdge::Bottom);
        assert_eq!(BarEdge::Bottom.step(Direction::Down), BarEdge::Bottom);
        assert_eq!(BarEdge::Bottom.step(Direction::Up), BarEdge::Top);

        assert_eq!(BarAlign::Left.step(Direction::Left), BarAlign::Left);
        assert_eq!(BarAlign::Left.step(Direction::Right), BarAlign::Center);
        assert_eq!(BarAlign::Center.step(Direction::Right), BarAlign::Right);
        assert_eq!(BarAlign::Right.step(Direction::Right), BarAlign::Right);
        assert_eq!(BarAlign::Right.step(Direction::Left), BarAlign::Center);
        assert_eq!(BarAlign::Center.step(Direction::Left), BarAlign::Left);

        assert_eq!(Corner::TopLeft.step(Direction::Left), Corner::TopLeft);
        assert_eq!(Corner::TopLeft.step(Direction::Up), Corner::TopLeft);
        assert_eq!(Corner::TopLeft.step(Direction::Right), Corner::TopRight);
        assert_eq!(Corner::TopLeft.step(Direction::Down), Corner::BottomLeft);
        assert_eq!(Corner::BottomRight.step(Direction::Right), Corner::BottomRight);
        assert_eq!(Corner::BottomRight.step(Direction::Down), Corner::BottomRight);
        assert_eq!(Corner::BottomRight.step(Direction::Left), Corner::BottomLeft);
        assert_eq!(Corner::BottomRight.step(Direction::Up), Corner::TopRight);
    }

    #[test]
    fn hardware_and_pcie_parsers_format_concisely() {
        assert_eq!(specs::short_cpu_name("AMD Ryzen 7 9800X3D 8-Core Processor"), "9800X3D");
        assert_eq!(specs::short_cpu_name("13th Gen Intel(R) Core(TM) i9-13900K CPU @ 3.00GHz"), "i9-13900K");
        assert_eq!(specs::clean_gpu_name("AMD Radeon RX 9070 XT (RADV GFX1201)"), "RX 9070 XT");
        assert_eq!(specs::clean_gpu_driver("Mesa 26.3.1-arch3.5"), "Mesa 26.3.1");
        assert_eq!(specs::clean_proton_name("1740123456 proton-cachyos-10.0-20260401-slr-x86_64"), "Proton 10");
        assert_eq!(specs::clean_proton_name("cachyos-11.0-20260501-slr-x86_64"), "Proton 11");
        assert_eq!(specs::clean_proton_name("Proton - Experimental"), "Proton Exp");
        let parsed = specs::parse_host_pcie("32.0x8|32.0x16|1").unwrap();
        assert_eq!(parsed.0.unwrap().format(), "5.0x8");
        assert_eq!(parsed.1.unwrap().format(), "5.0x16");
        assert_eq!(parsed.2, Some(true));
        assert_eq!(
            specs::parse_active_dpm_pcie("0: 2.5GT/s, x8 250Mhz\n2: 32.0GT/s, x8 1143Mhz *\n")
                .unwrap()
                .format(),
            "5.0x8"
        );
        assert_eq!(specs::parse_active_mclk("0: 96Mhz\n5: 1258Mhz *\n"), Some(1258));
        assert_eq!(sampler::physical_ram_gb((60.4 * (1u64 << 30) as f64) as u64), 64);
        assert_eq!(sampler::format_bus_rate(1.24, true), "1.2G/s");
        assert_eq!(sampler::format_bus_rate(0.32, true), "320M/s");
        assert_eq!(sampler::format_bus_rate(0.32, false), "320 MB/s");
        assert_eq!(sampler::format_bus_rate_parts(1.92), (" 1.9".to_owned(), "G/s"));
        assert_eq!(sampler::format_bus_rate_parts(12.4), ("12.4".to_owned(), "G/s"));
        assert_eq!(sampler::format_bus_rate_parts(0.32), (" 320".to_owned(), "M/s"));
        assert_eq!(sampler::format_bus_rate_parts(0.018), ("  18".to_owned(), "M/s"));
        assert_eq!(
            sampler::format_pcie_degraded(
                specs::PcieLink { gen_x10: 50, width: 8 },
                specs::PcieLink { gen_x10: 50, width: 16 },
            ),
            "5.0 x8/16"
        );
        assert_eq!(sampler::format_session(2538), "00:42:18");
    }

    #[test]
    fn bar_tabular_slots_have_zero_horizontal_jitter() {
        use super::super::{Band, HudToken, Panel, Tone, hud_bar_natural_width, raster_bar_for_test};

        let test_specs = specs::Specs {
            cpu_short: "9800X3D".to_owned(),
            cpu_threads: 16,
            gpu_short: "RX 9070 XT".to_owned(),
            gpu_tiny: "9070 XT".to_owned(),
            gpu_vram_gb: 16,
            ram_total: (60.4 * (1u64 << 30) as f64) as u64,
            ram_spec: Some("DDR5-6400".to_owned()),
            os_distro: "CachyOS 7.3".to_owned(),
            proton: Some("Proton 11".to_owned()),
            gpu_driver: Some("Mesa 26.3.1".to_owned()),
            pcie_init: Some(specs::PcieLink { gen_x10: 50, width: 8 }),
            pcie_max: Some(specs::PcieLink { gen_x10: 50, width: 16 }),
            rebar: specs::RebarState::Sam,
        };
        let bars: Vec<(u8, Tone)> = (0..36)
            .map(|i| {
                let h = if i == 11 {
                    235
                } else if i == 24 {
                    175
                } else {
                    105 + ((i * 17) % 35) as u8
                };
                let tone = if i == 11 {
                    Tone::Rgb([239, 68, 68])
                } else if i == 24 {
                    Tone::Rgb([245, 158, 11])
                } else {
                    Tone::Rgb([102, 102, 118])
                };
                (h, tone)
            })
            .collect();
        let make_pipe = |scale: &str| -> Vec<HudToken> {
            vec![
                HudToken::Pill {
                    text: "XSX".to_owned(),
                    fg: [250, 250, 250],
                    bg: [20, 12, 17],
                    border: [60, 32, 44],
                    gap_before: 0,
                },
                HudToken::Text { text: "4K".to_owned(), tone: Tone::Heading, gap_before: 12 },
                HudToken::Text { text: scale.to_owned(), tone: Tone::Dim, gap_before: 6 },
                HudToken::Dot { gap_before: 12 },
                HudToken::Text { text: "FSR 4.1.2".to_owned(), tone: Tone::Later, gap_before: 12 },
                HudToken::Dot { gap_before: 12 },
                HudToken::Text { text: "FG2x 4.0.2".to_owned(), tone: Tone::Now, gap_before: 12 },
                HudToken::Dot { gap_before: 12 },
                HudToken::Text { text: "HDR10 PsychoV".to_owned(), tone: Tone::Rgb([232, 226, 206]), gap_before: 12 },
            ]
        };

        let gib = |v: f64| (v * (1u64 << 30) as f64) as u64;
        let low = sampler::Sampler::build_stage1_bar(
            "5033284-dirty",
            Some(9.0),
            Some(9.4),
            Some(18.0),
            bars.clone(),
            36.0,
            make_pipe("(1440p)"),
            &test_specs,
            8.0,
            9.0,
            Some((gib(4.2), gib(13.6))),
            test_specs.pcie_init,
            0.32,
            gib(7.6),
            312,
        );
        let mid = sampler::Sampler::build_stage1_bar(
            "5033284-dirty",
            Some(34.0),
            Some(29.4),
            Some(68.0),
            bars.clone(),
            36.0,
            make_pipe("(1440p)"),
            &test_specs,
            49.0,
            98.0,
            Some((gib(11.8), gib(13.6))),
            test_specs.pcie_init,
            1.9,
            gib(8.4),
            312,
        );
        let high = sampler::Sampler::build_stage1_bar(
            "5033284-dirty",
            Some(120.0),
            Some(102.4),
            Some(240.0),
            bars,
            36.0,
            make_pipe("(1440p)"),
            &test_specs,
            100.0,
            100.0,
            Some((gib(13.5), gib(13.6))),
            test_specs.pcie_init,
            12.4,
            gib(16.4),
            312,
        );

        let width_of = |p: &Panel| match &p.rows[0].band {
            Band::HudBar { groups, right } => hud_bar_natural_width(groups, right),
            _ => unreachable!(),
        };
        assert_eq!(width_of(&low), width_of(&mid));
        assert_eq!(width_of(&mid), width_of(&high));

        if let Ok(dir) = std::env::var("LARP_DUMP_BAR_DIR") {
            let dump = |name: &str, p: &Panel| {
                let pic = raster_bar_for_test(p, 1.0);
                let mut buf = format!("P6\n{} {}\n255\n", pic.width, pic.height).into_bytes();
                buf.reserve(pic.pixels.len() * 3);
                for [r, g, b] in pic.pixels {
                    buf.extend_from_slice(&[r, g, b]);
                }
                let _ = std::fs::write(format!("{dir}/{name}.ppm"), buf);
            };
            dump("stage1_low", &low);
            dump("stage1_mid", &mid);
            dump("stage1_high", &high);

            let specs = sampler::Sampler::build_specs_bar(
                "5033284-dirty",
                make_pipe("(2560x1440)"),
                &test_specs,
                test_specs.pcie_init,
                312,
            );
            dump("stage2_specs", &specs);
        }
    }

    #[test]
    fn scale_steps_clamp_and_reset() {
        reset_scale();
        assert_eq!(scale_percent(), 100);
        assert_eq!(step_scale(1), 113);
        assert_eq!(step_scale(1), 125);
        for _ in 0..20 {
            step_scale(1);
        }
        assert_eq!(scale_percent(), 200);
        for _ in 0..30 {
            step_scale(-1);
        }
        assert_eq!(scale_percent(), 50);
        reset_scale();
        assert_eq!(scale_percent(), 100);
    }

    #[test]
    fn second_accepts_nan_gpu_busy_when_card_clock_gated() {
        second(f64::NAN, None, 60.0, 0.0, 0.0, 0.0, 0.0, 120.0);
        assert!(f32::from_bits(GPU_BUSY.load(Ordering::Relaxed)).is_nan());
        second(87.5, None, 60.0, 0.0, 0.0, 0.0, 0.0, 120.0);
        assert_eq!(f32::from_bits(GPU_BUSY.load(Ordering::Relaxed)), 87.5);
    }
}
