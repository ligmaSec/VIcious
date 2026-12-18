//! The layer's settings for the title (`larp_game::settings`): the
//! settings file beside the saves, the values it gives put into the
//! title's settings blocks at the title's own points, and the menu over
//! the game that changes them (F10, [`input`]).
//!
//! How a value reaches the title: at the entry of every
//! `frame_settings_mgr_apply` ([`applying`]), the block the title is about
//! to make current gets every value of ours, so the boot apply has them
//! before anything reads them. What this run puts in is fixed at the start
//! for an option that takes effect at the next start. An option that takes
//! effect while the title runs is changed the way the title's menu pages
//! change a setting: at the entry of the condition of the settings
//! manager's update ([`asking`]), which the title asks every frame, a copy
//! of the current block with the new value goes to the manager's set. The set keeps it as
//! pending, which the update then commits through the apply, or, for a
//! field of the title's restart list, as restart-pending with a frame
//! reset asked for, which the render thread commits at its next frame
//! boundary before it makes the renderer's resources again
//! (`larp_game::settings::When::Reset`).

mod file;
mod menu;

// F9 input and F10 menu tests both change the process-wide HUD.
#[cfg(test)]
pub(crate) static HUD_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use crate::modules::gameinput::menuhook;
use larp_game::hooks::SettingsManager;
use larp_game::settings::{
    AUTO_OUTPUT_SIZE, BLOCK_SIZE, DEFAULT_MAP_UNZOOM, Kind, SETTINGS, Setting, Target, When, is_stock_output_size,
    parse_map_unzoom, parse_output_size, size, size_of, ui_overlay_size, validate_output_size,
};

pub use menu::{BACK, CONFIRM, DOWN, LEFT, NEXT_PAGE, PREV_PAGE, RIGHT, TOGGLE, UP, input};

/// An option's value: one of its choices, or `None`, the title's own (the
/// layer's, for one of the layer's options).
type Pick = Option<usize>;

struct Opt {
    def: &'static Setting,
    /// The file's value (an index into `def.choices`).
    wanted: Pick,
    /// A valid value from `settings.ini` not listed in `def.choices` (such as
    /// a custom `WxH` resolution or arbitrary `fov_scale`), kept verbatim.
    custom_wanted: Option<(String, f64)>,
    /// What this run puts into the title: the file's value at the start for
    /// an option that takes effect at the next start, the last one given to
    /// the title for one that takes effect at once.
    running: Pick,
    /// The custom value active for this run (mirrors `custom_wanted` at start,
    /// or updated live for `When::Now` options).
    custom_running: Option<(String, f64)>,
    /// A change of an option that takes effect at once, waiting for the
    /// manager's next update.
    queued: Option<Pick>,
    /// The title's own value as its blocks carry it where ours is not in
    /// them (read at its first apply for every option).
    title: Option<f64>,
    /// The environment's value, when a variable fixes the option: its text
    /// and the number.
    env: Option<(String, f64)>,
}

impl Opt {
    /// The number this run writes, if any.
    fn written(&self) -> Option<f64> {
        self.env
            .as_ref()
            .map(|e| e.1)
            .or_else(|| self.custom_running.as_ref().map(|c| c.1))
            .or_else(|| self.running.map(|i| self.def.choices[i].value))
            .or_else(|| (self.def.key == TAA && taa_default_off()).then_some(0.0))
    }

    /// When a change takes effect in this run. One of the layer's own
    /// options does not go through the title's settings manager.
    fn when(&self, live: bool) -> When {
        match self.def.when {
            When::Now | When::Reset if !live && self.def.target.in_block() => {
                When::Start("no hook of the condition of the settings manager's update")
            }
            When::Reset if matches!(self.def.target, Target::Upscaler | Target::UpscalerScale) && !larp_gpu::dlss::live() => {
                When::Start("upscaling or frame reset hooks unavailable")
            }
            When::Reset if self.def.target == Target::RtReflectionResolution && !rt_reflection_live() => {
                When::Start("RT reflection resolution or frame reset hooks unavailable")
            }
            w => w,
        }
    }

    /// When choosing `pick` takes effect in this run: as [`Opt::when`] says,
    /// unless it is for the next start only ([`restart_bound`]).
    fn when_for(&self, live: bool, pick: Pick) -> When {
        match restart_bound(self.def.target, pick.map(|i| self.def.choices[i].value)) {
            Some(why) => When::Start(why),
            None => self.when(live),
        }
    }

    fn text(&self, pick: Pick) -> String {
        match pick {
            Some(i) => match capped(self.def, self.def.choices[i].value) {
                Some(here) => format!("{} ({here})", self.def.choices[i].text),
                None => self.def.choices[i].text.to_owned(),
            },
            None if self.def.key == TAA && taa_default_off() => "default (0)".to_owned(),
            None if self.def.target == Target::UpscalerScale => upscaler_scale_default_text(),
            None if let Some(ours) = self.def.target.layer_default_on(every_choice_shown(self.def)) => {
                if self.def.target.default_is_a_mode() {
                    ours.to_owned()
                } else {
                    format!("default ({ours})")
                }
            }
            None => match self.title {
                Some(v) => format!("title ({})", self.number(v)),
                None => "title".to_owned(),
            },
        }
    }

    /// The file's configured value as text (including a custom un-listed value).
    fn wanted_text(&self) -> String {
        if let Some((text, _)) = &self.custom_wanted {
            return text.clone();
        }
        self.text(self.wanted)
    }

    /// This run's active value as text (including a custom un-listed value).
    fn running_text(&self) -> String {
        if let Some((text, _)) = &self.custom_running {
            return text.clone();
        }
        self.text(self.running)
    }

    /// Whether the desired value differs from what this run is using.
    fn differs_from_running(&self) -> bool {
        self.wanted != self.running
            || self.custom_wanted.as_ref().map(|c| c.0.as_str())
                != self.custom_running.as_ref().map(|c| c.0.as_str())
    }

    /// A number as its choice's text if one has it.
    fn number(&self, v: f64) -> String {
        if let Some(c) = self.def.choices.iter().find(|c| (c.value - v).abs() < 1e-4) {
            return c.text.to_owned();
        }
        if let Target::OutputSize { .. } = self.def.target {
            let (w, h) = size_of(v);
            return format!("{w}x{h}");
        }
        let t = format!("{v:.3}");
        t.trim_end_matches('0').trim_end_matches('.').to_owned()
    }
}

struct State {
    path: PathBuf,
    file: file::File,
    opts: Vec<Opt>,
    menu: menu::Menu,
    /// The title's settings manager as the hooks found it, whether its
    /// update is hooked (changes at once), and whether its restart comparator
    /// is hooked (live resets for extra reset-callback-only fields).
    manager: Option<&'static SettingsManager>,
    live: bool,
    compare_restart: bool,
    /// The title's first apply was seen.
    applied: bool,
    /// How this run started, for the menu's restart page.
    launch: Launch,
    /// The values of other makers' features were set aside ([`gate`]), once
    /// the card was known.
    gated: bool,
}

/// The card the game plays on (its PCI vendor ID; `None` before the host
/// device is made) and whether every maker's features are offered on it
/// all the same (`larp_gpu::vendor`).
fn card() -> (Option<u32>, bool) {
    #[cfg(test)]
    if let Some(card) = TEST_CARD.get() {
        return card;
    }
    (larp_gpu::vendor::host(), larp_gpu::vendor::show_all())
}

#[cfg(test)]
thread_local! {
    /// A test's card, in place of the host device's.
    static TEST_CARD: std::cell::Cell<Option<(Option<u32>, bool)>> = const { std::cell::Cell::new(None) };
    /// A test's most generated frames ([`most_generated`]), and how its
    /// swap chain was made ([`xess_run`]), in place of the layer's.
    static TEST_MOST: std::cell::Cell<Option<Option<u32>>> = const { std::cell::Cell::new(None) };
    static TEST_XESS_RUN: std::cell::Cell<Option<Option<bool>>> = const { std::cell::Cell::new(None) };
}

/// Whether the menu shows option `def` on this card: not where it is
/// another maker's feature alone (`larp_game::settings::offered_on`).
fn shown(def: &Setting) -> bool {
    let (host, all) = card();
    def.offered(host, all).is_ok()
}

/// Whether the menu offers choice `i` of option `def` on this card: not
/// another maker's feature alone, nor more generated frames than the
/// generator of this run makes ([`capped`]).
fn choice_shown(def: &Setting, i: usize) -> bool {
    let (host, all) = card();
    def.choice_offered(i, host, all).is_ok() && capped(def, def.choices[i].value).is_none()
}

/// The most frames the generator of this run generates to each of the
/// title's (`larp_gpu::dlssfg::most_generated`), once it is known.
fn most_generated() -> Option<u32> {
    #[cfg(test)]
    if let Some(most) = TEST_MOST.get() {
        return most;
    }
    larp_gpu::dlssfg::most_generated()
}

/// Where `value` of option `def` asks for more generated frames than the
/// generator of this run makes, what it gives here instead (`2x here`):
/// the menu offers no more, and a value of the file or the environment
/// above it is shown with it. The file keeps its value, for a run whose
/// generator makes more.
fn capped(def: &Setting, value: f64) -> Option<String> {
    let most = most_generated().filter(|_| def.target == Target::FrameGeneration)?;
    (value > f64::from(most)).then(|| format!("{}x here", most + 1))
}

/// Whether every choice of `def` is offered on this card.
fn every_choice_shown(def: &Setting) -> bool {
    (0..def.choices.len()).all(|i| choice_shown(def, i))
}

/// Why value `value` of option `def` is not used on this card (`host`), if
/// it is another maker's feature alone: the whole option's, or the choice
/// with that number's. Its default is always used.
fn why_not_offered(def: &Setting, value: Option<f64>, host: Option<u32>, all: bool) -> Option<String> {
    let value = value?;
    if let Err(why) = def.offered(host, all) {
        return Some(why);
    }
    let i = def.choices.iter().position(|c| (c.value - value).abs() < 1e-4)?;
    def.choice_offered(i, host, all).err()
}

/// Once the card the game plays on is known, a value of the settings file
/// or of the environment for another maker's feature (DLSS on an AMD card,
/// Reflex on any but NVIDIA's) is set aside for this run: the option goes
/// to its default, with one line in the log. The file keeps the value,
/// for a run on a card that has it. Nothing is set aside while
/// `LARP_SHOW_ALL_VENDOR_FEATURES=1`.
fn gate(s: &mut State) {
    if s.gated {
        return;
    }
    let (Some(host), all) = card() else { return };
    s.gated = true;
    GATE_WAITS.store(false, Ordering::Release);
    for i in 0..s.opts.len() {
        let o = &mut s.opts[i];
        let def = o.def;
        let mut changed = false;
        if let Some((text, v)) = o.env.clone()
            && let Some(why) = why_not_offered(def, Some(v), Some(host), all)
        {
            let var = def.env.unwrap_or_default();
            println!(
                "settings       {var}={text}: {why} (this card's vendor ID is {host:#06x}), not used for {}, \
                 which goes to its default; LARP_SHOW_ALL_VENDOR_FEATURES=1 offers it",
                def.key
            );
            // The variable stood over the file's value, which this run did
            // not take: the option goes to its default, not to the file's.
            o.env = None;
            o.running = None;
            o.custom_running = None;
            o.wanted = None;
            o.custom_wanted = None;
            if let Some(launch) = s.launch.wanted.get_mut(i) {
                *launch = (None, None);
            }
            changed = true;
        }
        let o = &mut s.opts[i];
        if let Some(why) = why_not_offered(def, o.wanted.map(|p| def.choices[p].value), Some(host), all) {
            let text = o.wanted_text();
            println!(
                "settings       {} = {text} in {}: {why} (this card's vendor ID is {host:#06x}), so the default is used; \
                 the file keeps it, and LARP_SHOW_ALL_VENDOR_FEATURES=1 offers it",
                def.key,
                s.path.display()
            );
            let o = &mut s.opts[i];
            if o.running == o.wanted {
                o.running = None;
                changed = true;
            }
            o.wanted = None;
            // Not a change of the menu's: the restart page does not list it.
            if let Some(launch) = s.launch.wanted.get_mut(i) {
                *launch = (None, None);
            }
        }
        if changed && !s.launch.safe {
            let o = &s.opts[i];
            ours(def.target, o.written());
        }
    }
}

/// Not gated yet ([`gate`]): the title's per-frame hook looks once the card
/// is known.
static GATE_WAITS: AtomicBool = AtomicBool::new(true);

/// The host device is made, and with it the card known: other makers'
/// features are set aside now ([`gate`]), before the layer readies its
/// frame generators and before the menu can show them, not at the title's
/// first settings apply.
pub fn card_known() {
    if GATE_WAITS.load(Ordering::Acquire)
        && let Some(s) = state().as_mut()
    {
        gate(s);
    }
}

/// Why a change of `target` to `value` (`None`: its default) is for the
/// next start only, where the layer cannot take it while the title runs:
/// a frame generator of the other kind than the swap chain this run made
/// (XeSS's own, or the host's; `larp_gpu::dlssfg::next_start_only`). The
/// file takes it; this run keeps the generator it started with.
fn restart_bound(target: Target, value: Option<f64>) -> Option<&'static str> {
    match target {
        Target::FrameGenerator => larp_gpu::dlssfg::next_start_only_in(value.map(|v| v as u32), xess_run()),
        _ => None,
    }
}

/// How this run's swap chain was made (`larp_gpu::dlssfg::xess_run`).
fn xess_run() -> Option<bool> {
    #[cfg(test)]
    if let Some(run) = TEST_XESS_RUN.get() {
        return run;
    }
    larp_gpu::dlssfg::xess_run()
}

/// The menu's line under an option whose value is for the next start only
/// ([`restart_bound`]): what this run keeps meanwhile, and how it stands.
fn next_start_status(target: Target, value: Option<f64>) -> String {
    match target {
        Target::FrameGenerator => larp_gpu::dlssfg::next_start_status(value.map(|v| v as u32)),
        _ => String::new(),
    }
}

/// How this run started: what a restart from the menu goes back to, or
/// leaves out.
#[derive(Default)]
struct Launch {
    /// The settings file's text as this run read it.
    text: String,
    /// Each option's value in it then: the file's pick and its custom text.
    wanted: Vec<(Pick, Option<String>)>,
    /// The bindings file's text and each control's keys, from when the menu
    /// first opened (nothing changes them before that but a hand's edit).
    bindings: Option<(String, Vec<(&'static str, String)>)>,
    /// The options the launcher was given beyond its defaults, as it names
    /// them (`LARP_LAUNCH_CUSTOM`): what its safe mode leaves out.
    launcher: Vec<(String, String)>,
    /// This run is the launcher's safe mode (`LARP_SAFE_MODE=1`): the
    /// file's values are shown and can be changed, and none is put into
    /// the title.
    safe: bool,
}

/// The launcher's list of its options beyond the defaults: `name=value`
/// entries with a tab between them.
fn launcher_options(list: &str) -> Vec<(String, String)> {
    list.split('\t')
        .filter_map(|entry| entry.split_once('='))
        .map(|(name, value)| (name.trim().to_owned(), value.trim().to_owned()))
        .filter(|(name, _)| !name.is_empty())
        .collect()
}

static STATE: Mutex<Option<State>> = Mutex::new(None);
/// A change waits for the manager's update: the one thing the update's
/// hook reads while none does.
static QUEUED: AtomicBool = AtomicBool::new(false);
/// Whether the F10 settings overlay is currently open (lock-free read for
/// window proc and mouse look/capture threads).
static MENU_OPEN: AtomicBool = AtomicBool::new(false);
/// True while the F10 overlay is open OR swallowing held inputs right after closing.
static MENU_SUPPRESSED: AtomicBool = AtomicBool::new(false);
/// The concrete output resolution requested by the user (after resolving
/// `auto`), packed as `(width << 32) | height`, or `0` if left to the title.
static REQUESTED_OUTPUT: AtomicU64 = AtomicU64::new(0);
/// The live camera FOV multiplier (`f32::to_bits`), defaulting to `1.0`.
static FOV_SCALE: AtomicU32 = AtomicU32::new(1.0f32.to_bits());
static FIRST_PERSON: AtomicBool = AtomicBool::new(false);

/// Stochastic RT reflection resolution override (`0` title, `1` full, `2` half).
pub const RT_REFL_TITLE: u8 = 0;
pub const RT_REFL_FULL: u8 = 1;
pub const RT_REFL_HALF: u8 = 2;
const RT_REFL_NOT_TAKEN: u8 = u8::MAX;
static RT_REFL_ASKED: AtomicU8 = AtomicU8::new(RT_REFL_TITLE);
static RT_REFL_TAKEN: AtomicU8 = AtomicU8::new(RT_REFL_NOT_TAKEN);
static RT_REFL_HOOKED: AtomicBool = AtomicBool::new(false);
static RT_REFL_RENDER_THREAD: AtomicBool = AtomicBool::new(false);
static RT_REFL_RESET_REQUEST: AtomicUsize = AtomicUsize::new(0);

/// Records that the `rt_reflection_resolution` call-site hook is active and
/// stores the mapped address of `g_frame_reset_request`.
pub fn rt_reflection_hooked(reset_request: usize) {
    RT_REFL_RESET_REQUEST.store(reset_request, Ordering::Relaxed);
    RT_REFL_HOOKED.store(true, Ordering::Release);
}

/// Records that the render thread's `frame_post_frame_token` hook is active,
/// enabling live `When::Reset` requests for `rt_reflection_resolution`.
pub fn rt_reflection_render_thread_hooked() {
    RT_REFL_RENDER_THREAD.store(true, Ordering::Release);
}

/// Returns the asked `rt_reflection_resolution` mode and latches it as the
/// active mode consumed by `larp_reflection_resources_setup`.
pub fn rt_reflection_take_mode() -> u8 {
    let mode = RT_REFL_ASKED.load(Ordering::Acquire);
    RT_REFL_TAKEN.store(mode, Ordering::Release);
    mode
}

/// Maps an `rt_reflection_resolution` mode (`RT_REFL_*`) to the GI-table shift
/// dword (`0` = full 1x render size, `1` = half 1/2x), or `None` for `title`.
pub const fn rt_reflection_shift(mode: u8) -> Option<u32> {
    match mode {
        RT_REFL_FULL => Some(0),
        RT_REFL_HALF => Some(1),
        _ => None,
    }
}

const fn rt_reflection_effective_mode(taken: u8, asked: u8) -> u8 {
    if taken == RT_REFL_NOT_TAKEN { asked } else { taken }
}

/// Returns the requested `rt_reflection_resolution` shift (`Some(0)` full,
/// `Some(1)` half, `None` title) when the call-site hook is active.
pub fn rt_reflection_asked_shift() -> Option<u32> {
    if !RT_REFL_HOOKED.load(Ordering::Acquire) {
        return None;
    }
    rt_reflection_shift(RT_REFL_ASKED.load(Ordering::Acquire))
}

/// Returns the active `rt_reflection_resolution` shift latched by the last
/// `larp_reflection_resources_setup` reset (falling back to the asked mode
/// before the first reset) when the call-site hook is active.
pub fn rt_reflection_active_shift() -> Option<u32> {
    if !RT_REFL_HOOKED.load(Ordering::Acquire) {
        return None;
    }
    let mode = rt_reflection_effective_mode(
        RT_REFL_TAKEN.load(Ordering::Acquire),
        RT_REFL_ASKED.load(Ordering::Acquire),
    );
    rt_reflection_shift(mode)
}

/// Called on the title's render thread at frame begin (`frame_post_frame_token`):
/// raises `g_frame_reset_request` when `rt_reflection_resolution` was changed
/// live in F10 so the title re-runs `larp_reflection_resources_setup`.
pub fn rt_reflection_render_frame_begins() {
    if !RT_REFL_HOOKED.load(Ordering::Acquire) {
        return;
    }
    let request = RT_REFL_RESET_REQUEST.load(Ordering::Relaxed);
    let taken = RT_REFL_TAKEN.load(Ordering::Acquire);
    let asked = RT_REFL_ASKED.load(Ordering::Acquire);
    if request != 0 && taken != RT_REFL_NOT_TAKEN && taken != asked {
        // SAFETY: `g_frame_reset_request` in the title's mapped image, a byte
        // written by the title and read on its render/update threads.
        unsafe { (request as *mut u8).write_volatile(1) };
    }
}

fn rt_reflection_live() -> bool {
    RT_REFL_HOOKED.load(Ordering::Acquire)
        && RT_REFL_RESET_REQUEST.load(Ordering::Relaxed) != 0
        && RT_REFL_RENDER_THREAD.load(Ordering::Acquire)
}

fn ask_rt_reflection(value: Option<f64>) {
    let mode = match value.map(|v| v.round() as u32) {
        Some(1) => RT_REFL_FULL,
        Some(2) => RT_REFL_HALF,
        _ => RT_REFL_TITLE,
    };
    RT_REFL_ASKED.store(mode, Ordering::Release);
}

fn rt_reflection_status() -> String {
    if !RT_REFL_HOOKED.load(Ordering::Acquire) {
        return "RT reflection resolution hook unavailable for this build; title setting kept.".to_owned();
    }
    let asked = RT_REFL_ASKED.load(Ordering::Acquire);
    let taken = RT_REFL_TAKEN.load(Ordering::Acquire);
    if taken != RT_REFL_NOT_TAKEN && taken != asked {
        return if rt_reflection_live() {
            "Waits for the title's frame reset.".to_owned()
        } else {
            "Taken at the next start.".to_owned()
        };
    }
    let active = if taken == RT_REFL_NOT_TAKEN { asked } else { taken };
    match active {
        RT_REFL_FULL => "Stochastic RT reflections (opaque, alpha, water) at full render resolution (1x).".to_owned(),
        RT_REFL_HALF => "Stochastic RT reflections (opaque, alpha, water) at half render resolution (1/2x).".to_owned(),
        _ => "Using the title's GI tier reflection resolution.".to_owned(),
    }
}

fn upscaler_scale_default_text() -> String {
    upscaler_scale_default_text_for(run_output().or_else(requested_output))
}

fn upscaler_scale_default_text_for(output: Option<(u32, u32)>) -> String {
    match output {
        Some((_, h)) if h > 0 && h < 2160 => "default (quality)".to_owned(),
        Some((_, h)) if h >= 2160 => "default (performance)".to_owned(),
        _ => "default (auto)".to_owned(),
    }
}

/// The view manager consumes this preference on its own update thread.
pub fn first_person() -> bool {
    FIRST_PERSON.load(Ordering::Relaxed)
}

/// Whether the F10 settings overlay is currently open.
pub fn menu_open() -> bool {
    MENU_OPEN.load(Ordering::Relaxed)
}

/// Whether the F10 overlay is currently open or swallowing post-close inputs.
pub fn menu_suppressed() -> bool {
    MENU_SUPPRESSED.load(Ordering::Relaxed)
}

/// The concrete output resolution requested by the user (after resolving
/// `auto`), or `None` if left to the title's own setting.
pub fn requested_output() -> Option<(u32, u32)> {
    let packed = REQUESTED_OUTPUT.load(Ordering::Relaxed);
    (packed != 0).then_some(((packed >> 32) as u32, packed as u32))
}

/// The output resolution made current by the title's first settings apply,
/// or `None` before the first apply has run.
pub fn run_output() -> Option<(u32, u32)> {
    let (w, h) = *RUN_OUTPUT.lock().unwrap_or_else(|e| e.into_inner());
    (w > 0 && h > 0).then_some((w, h))
}

/// The live camera FOV multiplier (`1.0` = title default).
pub fn fov_scale() -> f32 {
    f32::from_bits(FOV_SCALE.load(Ordering::Relaxed))
}

fn set_fov_scale(scale: f32) {
    let clamped = if scale.is_finite() { scale.clamp(0.5, 2.0) } else { 1.0 };
    FOV_SCALE.store(clamped.to_bits(), Ordering::Relaxed);
}

/// Width and height of the primary desktop monitor in physical pixels.
/// Switches the thread temporarily to per-monitor DPI awareness v2 so
/// desktop scaling (125%, 150%, ...) does not report logical coordinates.
fn primary_monitor_size() -> Option<(u32, u32)> {
    use windows_sys::Win32::Foundation::POINT;
    use windows_sys::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromPoint,
    };
    #[link(name = "user32")]
    unsafe extern "system" {
        fn SetThreadDpiAwarenessContext(context: isize) -> isize;
    }
    const PER_MONITOR_V2: isize = -4;
    // SAFETY: Win32 read-only queries; the thread's DPI context is restored
    // immediately after reading the monitor rect.
    unsafe {
        let prev_dpi = SetThreadDpiAwarenessContext(PER_MONITOR_V2);
        let result = (|| {
            let monitor = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
            if monitor.is_null() {
                return None;
            }
            let mut info: MONITORINFO = std::mem::zeroed();
            info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
            if GetMonitorInfoW(monitor, &mut info) == 0 {
                return None;
            }
            let w = u32::try_from(info.rcMonitor.right - info.rcMonitor.left).ok()?;
            let h = u32::try_from(info.rcMonitor.bottom - info.rcMonitor.top).ok()?;
            (w > 0 && h > 0).then_some((w, h))
        })();
        if prev_dpi != 0 {
            SetThreadDpiAwarenessContext(prev_dpi);
        }
        result
    }
}

fn state() -> std::sync::MutexGuard<'static, Option<State>> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// The choice of `s` whose text is `value` (any case) or whose number it
/// is; `Some(None)` for `default`, `None` if it is neither.
fn parse(s: &Setting, value: &str) -> Option<Pick> {
    if value.eq_ignore_ascii_case("default")
        || (s.target.default_is_a_mode() && s.target.layer_default().is_some_and(|d| d.eq_ignore_ascii_case(value)))
    {
        return Some(None);
    }
    if let Some(i) = s
        .choices
        .iter()
        .position(|c| c.text.eq_ignore_ascii_case(value))
    {
        return Some(Some(i));
    }
    let mut n = value.parse::<f64>().ok()?;
    if matches!(
        s.key,
        "directional_screen_space_shadow_quality" | "world_height_shadow_quality"
    ) && ((n - 2.0).abs() < 1e-4 || (n - 3.0).abs() < 1e-4)
    {
        // Legacy settings.ini files may hold 2 or 3 from the older 0..=3 list;
        // the title clamps both floats to [0.0, 1.0], so map them to 1.0.
        n = 1.0;
    }
    if s.target == Target::MapUnzoom && !(1.0..=6.0).contains(&n) {
        return None;
    }
    s.choices
        .iter()
        .position(|c| (c.value - n).abs() < 1e-4)
        .map(|i| match s.target {
            Target::HudSlot(slot) if slot as usize == i => None,
            _ => Some(i),
        })
}

/// The environment's value for `s`, if a variable fixes it.
fn env(s: &Setting) -> Option<(String, f64)> {
    let var = s.env?;
    let text = std::env::var(var).ok()?;
    let value = match s.target {
        // One of the mode's names, as the menu and settings.ini have them
        // (`performance`), or a scale.
        Target::UpscalerScale => {
            let text = text.trim();
            s.choices
                .iter()
                .find(|c| c.text.eq_ignore_ascii_case(text))
                .map(|c| c.value)
                .or_else(|| text.parse::<f64>().ok().filter(|v| (0.33..=1.0).contains(v)))
        }
        Target::Field { .. } => text
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|r| (1..=1000).contains(r))
            .map(f64::from),
        // One of the option's own values, by its text, or its number; off
        // also leaves the title's upscaler unhooked
        // (`larp_gpu::dlss::wanted`). 3 is XeSS as the upscaler and ANR as
        // the generator; 4 XeSS, a generator only.
        Target::Upscaler | Target::FrameGenerator => match text.trim() {
            "0" if s.target == Target::Upscaler => Some(0.0),
            "1" => Some(1.0),
            "2" => Some(2.0),
            "3" => Some(3.0),
            "4" if s.target == Target::FrameGenerator => Some(4.0),
            t => s.choices.iter().find(|c| c.text.eq_ignore_ascii_case(t)).map(|c| c.value),
        },
        // A strength from 0 to 1, or off.
        Target::Sharpening => match text.trim() {
            t if t.eq_ignore_ascii_case("off") => Some(0.0),
            t => t.parse::<f64>().ok().filter(|v| (0.0..=1.0).contains(v)),
        },
        // One of the option's own values, by its text or its number.
        Target::Fsr3Tuning => match text.trim() {
            "0" => Some(0.0),
            "1" => Some(1.0),
            "2" => Some(2.0),
            t => s.choices.iter().find(|c| c.text.eq_ignore_ascii_case(t)).map(|c| c.value),
        },
        Target::RayReconstruction => match text.trim().to_ascii_lowercase().as_str() {
            "0" | "off" | "false" | "no" => Some(0.0),
            "1" | "on" | "true" | "yes" | "nohit" => Some(1.0),
            _ => None,
        },
        Target::RrDenoiserBypass => match text.trim().to_ascii_lowercase().as_str() {
            "0" | "off" | "false" | "no" => Some(0.0),
            "1" | "on" | "true" | "yes" => Some(1.0),
            _ => None,
        },
        // One of the option's own values, by its text.
        Target::Reflex => s.choices.iter().find(|c| c.text.eq_ignore_ascii_case(text.trim())).map(|c| c.value),
        // The same, or the variable's numbers: 0 none, 1 or 2 one picture
        // to each frame, 3 two, 4 three.
        Target::FrameGeneration => match text.trim() {
            "0" => Some(0.0),
            "1" | "2" => Some(1.0),
            "3" => Some(2.0),
            "4" => Some(3.0),
            t => s.choices.iter().find(|c| c.text.eq_ignore_ascii_case(t)).map(|c| c.value),
        },
        // `auto` (primary monitor) or any validated `WxH` size (`3440x1440`, `2560x1440`).
        Target::OutputSize { .. } => {
            let trimmed = text.trim();
            if trimmed.eq_ignore_ascii_case("auto") {
                Some(AUTO_OUTPUT_SIZE)
            } else {
                parse_output_size(trimmed).map(|(w, h)| size(w, h))
            }
        }
        Target::HudMode => Some(larp_gpu::overlay::perf::startup_mode(&text) as u8 as f64),
        Target::HudScale => larp_gpu::overlay::perf::parse_scale_env(&text).map(f64::from),
        Target::HudLayout | Target::HudTransparency | Target::HudCycleCount | Target::HudSlot(_) => None,
        Target::MapUnzoom => parse_map_unzoom(&text),
        // Camera FOV multiplier (`0.5` to `2.0`).
        Target::FovScale => text
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite() && (0.5..=2.0).contains(v)),
        // A gain in dB.
        Target::SpeakerGain => text.trim().parse::<f64>().ok().filter(|v| v.is_finite()),
        // auto, on or off, or the launcher's words for them.
        Target::HdrMode => match text.trim().to_ascii_lowercase().as_str() {
            "0" | "off" | "false" => Some(0.0),
            "1" | "on" | "true" => Some(1.0),
            "2" | "auto" | "" => Some(2.0),
            _ => None,
        },
        // on, off, or one of the two alone off; the mask's numbers too.
        Target::Vignette => match text.trim().to_ascii_lowercase().as_str() {
            "on" | "true" | "0" => Some(0.0),
            "off" | "false" | "none" | "3" => Some(3.0),
            "1" | "scene off" | "scene_off" => Some(1.0),
            "2" | "final off" | "final_off" => Some(2.0),
            _ => None,
        },
        Target::HeatHaze => match text.trim().to_ascii_lowercase().as_str() {
            "on" | "true" | "default" | "0" => Some(0.0),
            "off" | "false" | "none" | "1" => Some(1.0),
            "enhanced" | "2" => Some(2.0),
            _ => None,
        },
        Target::HdrTonemapper => match text.trim().to_ascii_lowercase().as_str() {
            "0" | "title" | "native" | "off" | "none" => Some(0.0),
            "1" | "psychov" | "psycho" => Some(1.0),
            _ => None,
        },
        // Any number of nits in the option's range, not only its choices.
        Target::HdrPeak => text.trim().parse::<f64>().ok().filter(|v| (100.0..=10000.0).contains(v)),
        Target::HdrPaperWhite => text.trim().parse::<f64>().ok().filter(|v| (80.0..=1000.0).contains(v)),
        // The levels down, 0 to 2, or one of the option's own values.
        Target::TextureDetail => match text.trim() {
            "0" => Some(0.0),
            "1" => Some(1.0),
            "2" => Some(2.0),
            t => s.choices.iter().find(|c| c.text.eq_ignore_ascii_case(t)).map(|c| c.value),
        },
        Target::MouseSensitivity => text
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite() && (0.0001..=0.05).contains(v)),
        // auto, controller, or mouse and keyboard, in any case and order,
        // with spaces, `-` or `_` between words.
        Target::InputMethod => match text.trim().to_ascii_lowercase().replace(['-', '_'], " ").as_str() {
            "auto" | "" => Some(0.0),
            "controller" | "controllers" | "pad" | "gamepad" => Some(1.0),
            "mouse and keyboard" | "keyboard and mouse" | "keyboard" | "kbm" | "mkb" => Some(2.0),
            _ => None,
        },
        Target::FirstPerson | Target::MouseInvertY | Target::MouseAimAssist => match text.trim().to_ascii_lowercase().as_str() {
            "0" | "off" | "false" => Some(0.0),
            "1" | "on" | "true" => Some(1.0),
            _ => None,
        },
        Target::WheelSensitivity => text
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite() && (0.0005..=0.1).contains(v)),
        Target::VehicleAutoCentre => match text.trim().to_ascii_lowercase().as_str() {
            "auto" | "" => Some(0.0),
            "0" | "off" | "false" => Some(1.0),
            "1" | "on" | "true" => Some(2.0),
            _ => None,
        },
        Target::Prompts => match text.trim().to_ascii_lowercase().as_str() {
            "auto" | "" => Some(0.0),
            "xbox" | "xb" | "off" | "0" => Some(1.0),
            "playstation" | "ps" | "ps4" | "ps5" | "dualsense" => Some(2.0),
            "keys" | "kbm" | "keyboard" | "pc" => Some(3.0),
            _ => None,
        },
        Target::ReflectionStability => None,
        Target::RtReflectionResolution => match text.trim().to_ascii_lowercase().as_str() {
            "0" | "title" | "default" => Some(0.0),
            "1" | "full" => Some(1.0),
            "2" | "half" => Some(2.0),
            _ => None,
        },
        // These have no environment variable of their own; `load` seeds
        // them from the launcher's owned-durables list (`licenses` in
        // `options.ini`).
        Target::DlcUltimateEdition | Target::DlcViceCityPack => None,
    };
    match value {
        Some(v) => Some((text.trim().to_owned(), v)),
        None => {
            tracing::warn!("settings: {var}={text} is not a value this option takes, not used");
            None
        }
    }
}

/// Gives the layer the value of one of its own options that takes effect
/// while the title runs (`None`: its default); nothing for the others.
fn ours(target: Target, value: Option<f64>) {
    use larp_gpu::reflex::{self, Mode};
    match target {
        Target::Reflex => reflex::set(match value {
            Some(0.0) => Mode::Off,
            Some(2.0) => Mode::Boost,
            _ => Mode::On,
        }),
        Target::FrameGeneration => {
            larp_gpu::dlssfg::ask(value.unwrap_or(0.0) as u32);
        }
        Target::Upscaler => larp_gpu::dlss::ask_upscaler(value.map(|v| v as u32)),
        Target::UpscalerScale => larp_gpu::dlss::ask_scale(value),
        Target::Sharpening => larp_gpu::sharpen::ask(value.unwrap_or(0.0)),
        Target::Fsr3Tuning => larp_gpu::fsr::ask_tuning(value.unwrap_or(0.0) as u32),
        Target::RayReconstruction => larp_gpu::rr::ask(value.map(|v| v != 0.0)),
        Target::RrDenoiserBypass => larp_gpu::rr::ask_bypass(value.map(|v| v != 0.0)),
        Target::FrameGenerator => larp_gpu::dlssfg::ask_generator(value.map(|v| v as u32)),
        Target::TextureDetail => larp_gpu::cardmem::ask_texture_drop(value.unwrap_or(0.0) as u32),
        Target::ReflectionStability => larp_gpu::set_reflection_stability(value != Some(0.0)),
        Target::RtReflectionResolution => ask_rt_reflection(value),
        Target::SpeakerGain => larp_loader::haptics::ask_speaker_gain(value.map(|v| v as f32)),
        Target::HdrMode => larp_gpu::hdr::ask_mode(value.map(|v| v as u32)),
        Target::HdrTonemapper | Target::HdrPeak | Target::HdrPaperWhite => {
            match target {
                Target::HdrTonemapper => larp_gpu::hdr::ask_tonemapper(value.map(|v| v as u32)),
                Target::HdrPeak => larp_gpu::hdr::ask_peak(value),
                _ => larp_gpu::hdr::ask_paper_white(value),
            }
            // The peak the title tonemaps for follows, through its settings
            // manager ([`asking`]).
            QUEUED.store(true, Ordering::Release);
        }
        Target::InputMethod => {
            use crate::modules::gameinput::{InputMethod, set_input_method};
            set_input_method(match value.map(|v| v.round() as u32) {
                Some(1) => InputMethod::Controller,
                Some(2) => InputMethod::KeyboardMouse,
                _ => InputMethod::Auto,
            });
        }
        Target::MouseSensitivity => {
            crate::modules::gameinput::mouse::set_sensitivity(value.unwrap_or(0.0015) as f32);
        }
        Target::MouseInvertY => {
            crate::modules::gameinput::mouse::set_invert_y(value.unwrap_or(0.0) != 0.0);
        }
        Target::MouseAimAssist => {
            crate::modules::gameinput::aim::set_mouse_assist(value.unwrap_or(0.0) != 0.0);
        }
        Target::WheelSensitivity => {
            crate::modules::gameinput::radial::set_sensitivity(value.unwrap_or(0.008) as f32);
        }
        Target::VehicleAutoCentre => {
            use crate::modules::gameinput::mouse::{AutoCentre, set_auto_centre};
            set_auto_centre(match value.map(|v| v.round() as u32) {
                Some(1) => AutoCentre::Off,
                Some(2) => AutoCentre::On,
                _ => AutoCentre::Auto,
            });
        }
        Target::Prompts => {
            use crate::modules::prompts::{Choice, set_choice};
            set_choice(match value.map(|v| v.round() as u32) {
                Some(1) => Choice::Xbox,
                Some(2) => Choice::PlayStation,
                Some(3) => Choice::Keys,
                _ => Choice::Auto,
            });
        }
        Target::DlcUltimateEdition => crate::modules::xstore::set_dlc(
            crate::modules::xstore::Dlc::UltimateEdition,
            value.map(|v| v != 0.0),
        ),
        Target::DlcViceCityPack => crate::modules::xstore::set_dlc(
            crate::modules::xstore::Dlc::ViceCityPack,
            value.map(|v| v != 0.0),
        ),
        Target::HudMode => larp_gpu::overlay::perf::select(value.unwrap_or_default() as u8),
        Target::HudLayout => larp_gpu::overlay::perf::layout(value.unwrap_or_default() as u8),
        Target::HudScale => larp_gpu::overlay::perf::scale(value.unwrap_or(8.0) as u32),
        Target::HudTransparency => larp_gpu::overlay::perf::transparency(value.unwrap_or(10.0) as u8),
        Target::HudCycleCount => larp_gpu::overlay::perf::cycle_count(value.unwrap_or(8.) as u8),
        Target::HudSlot(i) => larp_gpu::overlay::perf::cycle_slot(i, value.map_or(i + 1, |v| v as u8)),
        Target::MapUnzoom => menuhook::ask_map_unzoom(value.map_or(DEFAULT_MAP_UNZOOM, |v| v as f32)),
        Target::FirstPerson => FIRST_PERSON.store(value == Some(1.0), Ordering::Relaxed),
        Target::FovScale => set_fov_scale(value.unwrap_or(1.0) as f32),
        Target::Vignette => larp_gpu::vignette::ask(value.map_or(0, |v| v as u32)),
        Target::HeatHaze => larp_gpu::heat_haze::ask(value.map_or(larp_gpu::heat_haze::ON, |v| v.round() as u32)),
        Target::Field { .. } | Target::OutputSize { .. } => {}
    }
}

/// The title's TAA option (`larp_game::settings`).
const TAA: &str = "taa";

/// What the TAA option's default is this run: not decided yet, 0 (DLSS
/// or FSR upscales), or the title's own value.
const TAA_DEFAULT_UNDECIDED: u8 = 0;
const TAA_DEFAULT_OFF: u8 = 1;
const TAA_DEFAULT_TITLE: u8 = 2;
static TAA_DEFAULT: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(TAA_DEFAULT_UNDECIDED);

/// Whether the TAA option's default is 0 this run: DLSS, FSR or XeSS upscaled
/// at the title's first settings apply ([`applying`] decides it once; a
/// change of the upscaler takes it at the next start). Turning TAA off
/// while the title runs costs some 100 ms a frame on the GPU, so the
/// default never goes to 0 in a run, only back to the title's
/// ([`taa_back_on`]).
fn taa_default_off() -> bool {
    TAA_DEFAULT.load(Ordering::Relaxed) == TAA_DEFAULT_OFF
}

/// Decides the TAA default for the run, once, as the title first applies
/// its settings.
fn decide_taa_default() {
    let decided = if larp_gpu::dlss::external_active() { TAA_DEFAULT_OFF } else { TAA_DEFAULT_TITLE };
    let _ = TAA_DEFAULT.compare_exchange(TAA_DEFAULT_UNDECIDED, decided, Ordering::Relaxed, Ordering::Relaxed);
}

/// The upscaler went to the title's own while the title runs, which needs
/// its TAA: a TAA left at its default that was 0 for DLSS, FSR or XeSS is given
/// the title's value back at once (turning it on while the title runs is
/// not the slow way). Whether it was.
fn taa_back_on(opts: &mut [Opt]) -> bool {
    if larp_gpu::dlss::external_active() || !taa_default_off() {
        return false;
    }
    let Some(taa) = opts.iter_mut().find(|o| o.def.key == TAA) else { return false };
    if taa.running.is_some() || taa.env.is_some() || taa.custom_running.is_some() {
        return false;
    }
    TAA_DEFAULT.store(TAA_DEFAULT_TITLE, Ordering::Relaxed);
    taa.queued = Some(None);
    QUEUED.store(true, Ordering::Release);
    true
}

/// The menu's line under an option: a warning where the upscaler is the
/// title's own while TAA is off, the TAA default's reason, else what
/// [`ours_status`] says.
fn opt_status(opts: &[Opt], o: &Opt) -> String {
    let taa_off = opts.iter().find(|t| t.def.key == TAA).is_some_and(|t| t.written() == Some(0.0));
    let own = !larp_gpu::dlss::external_active();
    match o.def.key {
        "upscaler" if own && taa_off => {
            "Warning: off needs TAA on; set TAA to 1 or 2 (next start).".to_owned()
        }
        TAA if own && taa_off => "Warning: no DLSS, FSR or XeSS, so TAA off leaves jagged edges.".to_owned(),
        TAA if taa_default_off() => "Default 0 here: DLSS, FSR or XeSS smooths the edges instead.".to_owned(),
        _ => ours_status(o.def.target),
    }
}

/// How one of the layer's own options stands, where it can say: a line
/// for the menu, empty with nothing to say.
fn ours_status(target: Target) -> String {
    match target {
        Target::Reflex => larp_gpu::reflex::status(),
        Target::FrameGeneration => larp_gpu::dlssfg::status(),
        Target::Upscaler | Target::UpscalerScale => larp_gpu::dlss::status(),
        Target::Sharpening => larp_gpu::sharpen::status(),
        Target::Fsr3Tuning => larp_gpu::fsr::tuning_status(),
        Target::RayReconstruction => larp_gpu::rr::status(),
        Target::RrDenoiserBypass => larp_gpu::rr::bypass_status(),
        Target::FrameGenerator => larp_gpu::dlssfg::status(),
        Target::TextureDetail => larp_gpu::cardmem::texture_drop_status(),
        Target::SpeakerGain => larp_loader::haptics::speaker_status(),
        Target::HdrMode | Target::HdrTonemapper | Target::HdrPeak | Target::HdrPaperWhite => larp_gpu::hdr::status(),
        Target::Prompts => crate::modules::prompts::status(),
        Target::MapUnzoom => {
            if !menuhook::map_min_zoom_hooked() {
                "Map zoom-out hook unavailable for this build; stock limit kept.".to_owned()
            } else if !menuhook::map_lifecycle_hooked() {
                match menuhook::current_unzoom() {
                    1.0 => "Stock pause-map zoom-out limit (live refresh unavailable).".to_owned(),
                    u => format!("Exterior pause map: {u}x further than stock (reopen map on change)."),
                }
            } else {
                match menuhook::current_unzoom() {
                    1.0 => "Stock pause-map zoom-out limit.".to_owned(),
                    u => format!("The exterior pause map can zoom out {u}x further than stock."),
                }
            }
        }
        Target::Vignette => larp_gpu::vignette::status(),
        Target::HeatHaze => larp_gpu::heat_haze::status(),
        Target::RtReflectionResolution => rt_reflection_status(),
        Target::DlcUltimateEdition => crate::modules::xstore::dlc_status(crate::modules::xstore::Dlc::UltimateEdition),
        Target::DlcViceCityPack => crate::modules::xstore::dlc_status(crate::modules::xstore::Dlc::ViceCityPack),
        Target::ReflectionStability
        | Target::InputMethod
        | Target::MouseSensitivity
        | Target::MouseInvertY
        | Target::MouseAimAssist
        | Target::WheelSensitivity
        | Target::VehicleAutoCentre
        | Target::HudMode | Target::HudLayout | Target::HudScale | Target::HudTransparency
        | Target::HudCycleCount | Target::HudSlot(_)
        | Target::FovScale
        | Target::FirstPerson
        | Target::Field { .. }
        | Target::OutputSize { .. } => String::new(),
    }
}

/// Writes the file's text, through a new file put in its place.
fn save(path: &Path, text: &str) -> std::io::Result<()> {
    let new = path.with_extension("ini.new");
    std::fs::write(&new, text)?;
    std::fs::rename(&new, path)
}

fn safe_mode() -> bool {
    std::env::var("LARP_SAFE_MODE").is_ok_and(|v| v.trim() == "1")
}

// Restore the stock reflection filter and map zoom even with no settings file.
// The restart menu uses this same choice when previewing safe mode.
fn safe_pick(def: &Setting) -> Pick {
    match def.target {
        Target::MapUnzoom => parse(def, "1x").expect("map zoom-out has a stock choice"),
        Target::ReflectionStability => parse(def, "off").expect("reflection stability has an off choice"),
        _ => None,
    }
}

// As in `load`, the last valid entry wins, including an explicit default.
fn warm_reflection_stability(text: &str, safe: bool) -> bool {
    let def = SETTINGS.iter().find(|s| s.target == Target::ReflectionStability).unwrap();
    let pick = if safe {
        safe_pick(def)
    } else {
        let file = file::File::parse(text);
        file.entries().filter(|e| e.key == def.key).filter_map(|e| parse(def, e.value)).last().flatten()
    };
    pick.is_none_or(|i| def.choices[i].value != 0.0)
}

/// Prepare the same shader variant as gameplay without creating settings or
/// applying unrelated options.
pub fn warm_shader_settings(path: Option<&Path>) {
    let text = path.and_then(|p| std::fs::read_to_string(p).ok()).unwrap_or_default();
    let enabled = warm_reflection_stability(&text, safe_mode());
    larp_gpu::set_reflection_stability(enabled);
    println!("warm           reflection_stability={}", if enabled { "on" } else { "off" });
}

fn apply_file_entry(o: &mut Opt, value: &str) -> bool {
    match parse(o.def, value) {
        Some(pick) => {
            o.wanted = pick;
            o.custom_wanted = None;
            true
        }
        None => match o.def.target {
            Target::OutputSize { .. } if let Some((w, h)) = parse_output_size(value) => {
                o.wanted = None;
                o.custom_wanted = Some((format!("{w}x{h}"), size(w, h)));
                true
            }
            Target::FovScale
                if let Some(v) = value
                    .parse::<f64>()
                    .ok()
                    .filter(|v| v.is_finite() && (0.5..=2.0).contains(v)) =>
            {
                o.wanted = None;
                o.custom_wanted = Some((value.to_owned(), v));
                true
            }
            Target::MapUnzoom if let Some(v) = parse_map_unzoom(value) => {
                o.wanted = None;
                o.custom_wanted = Some((value.trim().to_owned(), v));
                true
            }
            _ => false,
        },
    }
}

/// Reads the settings file at `path`, writing it with its defaults first
/// if there is none, and says in the log what it changes. Call before the
/// title runs.
pub fn load(path: PathBuf) {
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let text = file::default_text();
            match save(&path, &text) {
                Ok(()) => println!(
                    "settings       {} written with its defaults",
                    path.display()
                ),
                Err(e) => tracing::warn!(
                    "settings: {} not written ({e}), the defaults are used",
                    path.display()
                ),
            }
            text
        }
        Err(e) => {
            tracing::warn!(
                "settings: {} not read ({e}), the defaults are used",
                path.display()
            );
            String::new()
        }
    };
    let file = file::File::parse(&text);
    // The launcher's safe mode: nothing of the file or the environment is
    // put into the title, so a value that stops the game can be changed.
    let safe = safe_mode();
    let mut opts: Vec<Opt> = SETTINGS
        .iter()
        .map(|def| Opt {
            def,
            wanted: None,
            custom_wanted: None,
            running: None,
            custom_running: None,
            queued: None,
            title: None,
            env: if safe { None } else { env(def) },
        })
        .collect();
    for line in file.strays() {
        tracing::warn!(
            "settings: {} line {line}: not a `key = value` line, ignored",
            path.display()
        );
    }
    for e in file.entries() {
        let Some(o) = opts.iter_mut().find(|o| o.def.key == e.key) else {
            tracing::warn!(
                "settings: {} line {}: unknown key `{}`, ignored",
                path.display(),
                e.line,
                e.key
            );
            continue;
        };
        if !apply_file_entry(o, e.value) {
            tracing::warn!(
                "settings: {} line {}: `{}` is not a value of {} ({}), ignored",
                path.display(),
                e.line,
                e.value,
                e.key,
                file::values(o.def)
            );
        }
    }
    for o in &mut opts {
        // A DLC entry at `default` stays `None` here, so xstore follows the
        // launcher's allowlist (`options.ini` `licenses`/`owned_durables`)
        // and an `on` chosen from the menu is still written to the file.
        if safe {
            o.running = safe_pick(o.def);
        } else {
            o.running = o.wanted;
            o.custom_running = o.custom_wanted.clone();
        }
        if matches!(o.def.target, Target::OutputSize { .. }) {
            // Resolve `auto` once at startup so `0x0` is never written into the
            // title's settings block.
            if o.env.as_ref().is_some_and(|e| e.1 == AUTO_OUTPUT_SIZE) {
                match primary_monitor_size() {
                    Some((mw, mh)) if validate_output_size(mw, mh).is_some() => {
                        o.env = Some((format!("auto ({mw}x{mh})"), size(mw, mh)));
                    }
                    Some((mw, mh)) => {
                        tracing::warn!(
                            "resolution: {}=auto detected primary monitor {mw}x{mh}, outside supported range (640..=4096 x 360..=2160, 4:3..=32:9, even, <= 3840x2160 pixels); not used",
                            o.def.env.unwrap_or("LARP_RESOLUTION")
                        );
                        o.env = None;
                    }
                    None => {
                        tracing::warn!(
                            "resolution: {}=auto could not query primary monitor size; not used",
                            o.def.env.unwrap_or("LARP_RESOLUTION")
                        );
                        o.env = None;
                    }
                }
            }
            if o.env.is_none()
                && o.custom_running.is_none()
                && o.running.is_some_and(|i| o.def.choices[i].value == AUTO_OUTPUT_SIZE)
            {
                match primary_monitor_size() {
                    Some((mw, mh)) if validate_output_size(mw, mh).is_some() => {
                        o.custom_running = Some((format!("auto ({mw}x{mh})"), size(mw, mh)));
                    }
                    Some((mw, mh)) => {
                        tracing::warn!(
                            "resolution: resolution = auto detected primary monitor {mw}x{mh}, outside supported range (640..=4096 x 360..=2160, 4:3..=32:9, even, <= 3840x2160 pixels); leaving the title's own setting"
                        );
                        o.running = None;
                    }
                    None => {
                        tracing::warn!(
                            "resolution: resolution = auto could not query primary monitor size; leaving the title's own setting"
                        );
                        o.running = None;
                    }
                }
            }
            if let Some(v) = o.written() {
                let (w, h) = size_of(v);
                if w > 0 && h > 0 {
                    REQUESTED_OUTPUT.store((u64::from(w) << 32) | u64::from(h), Ordering::Relaxed);
                    if !is_stock_output_size(w, h) {
                        larp_gpu::dxgi::set_custom_output(w, h);
                    }
                }
            }
        }
        ours(o.def.target, o.written());
    }
    let set: Vec<String> = opts
        .iter()
        .filter(|o| o.wanted.is_some() || o.custom_wanted.is_some())
        .map(|o| format!("{}={}", o.def.key, o.wanted_text()))
        .collect();
    let fixed: Vec<String> = opts
        .iter()
        .filter_map(|o| {
            o.env
                .as_ref()
                .map(|(t, _)| format!("{}={t} ({})", o.def.key, o.def.env.unwrap_or_default()))
        })
        .collect();
    if safe {
        println!("settings       safe mode: {} is read but not applied in this run", path.display());
    }
    println!(
        "settings       {}: {}{}",
        path.display(),
        if set.is_empty() {
            "every option at default".to_owned()
        } else {
            format!(
                "{} of {} options set: {}",
                set.len(),
                opts.len(),
                set.join(", ")
            )
        },
        if fixed.is_empty() {
            String::new()
        } else {
            format!("; fixed by the environment: {}", fixed.join(", "))
        }
    );
    for o in opts.iter().filter(|o| matches!(o.def.target, Target::OutputSize { .. })) {
        let given = match (&o.env, &o.custom_running, o.running) {
            (Some((text, v)), _, _) => {
                let size_text = o.number(*v);
                if text == &size_text {
                    format!("{size_text} from {}", o.def.env.unwrap_or_default())
                } else {
                    format!("{text} from {}", o.def.env.unwrap_or_default())
                }
            }
            (None, Some((text, _)), _) => format!("{text} from {}", path.display()),
            (None, None, Some(i)) => format!("{} from {}", o.def.choices[i].text, path.display()),
            (None, None, None) => "the title's own, its saved setting".to_owned(),
        };
        println!("resolution     the title's output size this run: {given}");
    }
    let launch = Launch {
        wanted: opts
            .iter()
            .map(|o| (o.wanted, o.custom_wanted.as_ref().map(|c| c.0.clone())))
            .collect(),
        text,
        bindings: None,
        launcher: launcher_options(&std::env::var("LARP_LAUNCH_CUSTOM").unwrap_or_default()),
        safe,
    };
    *state() = Some(State {
        path,
        file,
        opts,
        menu: menu::Menu::default(),
        manager: None,
        live: false,
        compare_restart: false,
        applied: false,
        launch,
        gated: false,
    });
}

/// The title's settings manager is hooked: its apply always, its update's
/// condition if `live` (else every change waits for the next start), and its
/// restart comparator if `compare_restart` (else extra reset-callback-only
/// fields wait for the next start).
pub fn hooked(manager: &'static SettingsManager, live: bool, compare_restart: bool) {
    if let Some(s) = state().as_mut() {
        s.manager = Some(manager);
        s.live = live;
        s.compare_restart = live && compare_restart;
    }
    #[cfg(feature = "diagnostics")]
    if live {
        let _ = count::TABLE.set(manager);
        larp_gpu::on_report(count::report);
    }
}

/// Diagnostics: what the hooks of the manager's update and of its condition
/// saw since the last report, so a run's log says whether a change made in
/// the menu was given, held by a flag of the manager ([`asking`] gives
/// nothing while either is set), and committed by an update.
#[cfg(feature = "diagnostics")]
mod count {
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

    use larp_game::hooks::SettingsManager;

    /// The manager's offsets, read at every entry without the state's lock.
    pub(super) static TABLE: OnceLock<&'static SettingsManager> = OnceLock::new();
    /// Updates entered, and times the update's condition was asked.
    static CALLS: AtomicU64 = AtomicU64::new(0);
    static ASKED: AtomicU64 = AtomicU64::new(0);
    /// Of them, with the pending flag set and with the restart flag set at
    /// entry, whether or not a change of ours waited.
    static PENDING: AtomicU64 = AtomicU64::new(0);
    static RESTART: AtomicU64 = AtomicU64::new(0);
    /// Of them, with a change of ours waiting, and of those held by a flag.
    static WAITING: AtomicU64 = AtomicU64::new(0);
    static HELD: AtomicU64 = AtomicU64::new(0);
    /// Sets of ours given, and of those the title took as no change.
    static GIVEN: AtomicU64 = AtomicU64::new(0);
    static UNCHANGED: AtomicU64 = AtomicU64::new(0);

    /// At the update's entry.
    ///
    /// # Safety
    /// As [`super::updating`].
    pub(super) unsafe fn entered(manager: usize) {
        CALLS.fetch_add(1, Relaxed);
        let Some(m) = TABLE.get() else { return };
        // SAFETY: the manager's flag bytes (the caller; offsets of the table).
        let (pending, restart) = unsafe {
            (
                ((manager + m.pending_flag_at) as *const u8).read() != 0,
                ((manager + m.restart_flag_at) as *const u8).read() != 0,
            )
        };
        PENDING.fetch_add(u64::from(pending), Relaxed);
        RESTART.fetch_add(u64::from(restart), Relaxed);
    }

    pub(super) fn asked() {
        ASKED.fetch_add(1, Relaxed);
    }

    pub(super) fn waiting() {
        WAITING.fetch_add(1, Relaxed);
    }

    pub(super) fn held() {
        HELD.fetch_add(1, Relaxed);
    }

    pub(super) fn given(changed: bool) {
        GIVEN.fetch_add(1, Relaxed);
        UNCHANGED.fetch_add(u64::from(!changed), Relaxed);
    }

    /// The report's line: when the update ran or a change of ours waits.
    pub(super) fn report() {
        let take = |c: &AtomicU64| c.swap(0, Relaxed);
        let (calls, asked) = (take(&CALLS), take(&ASKED));
        let (pending, restart) = (take(&PENDING), take(&RESTART));
        let (waiting, held) = (take(&WAITING), take(&HELD));
        let (given, unchanged) = (take(&GIVEN), take(&UNCHANGED));
        let queued = super::QUEUED.load(Relaxed);
        if calls == 0 && given == 0 && !queued {
            return;
        }
        tracing::debug!(
            "settings manager's update since the last report: {calls} calls, at entry the pending flag set in \
             {pending} and the restart flag in {restart}; its condition asked {asked} times, {waiting} with a \
             change of ours waiting, {held} of them held by a flag; {given} sets given ({unchanged} taken as no \
             change); a change of ours waiting now: {}",
            if queued { "yes" } else { "no" }
        );
    }
}

/// Reads a field of a settings block.
///
/// # Safety
/// `block` must be a settings block of [`BLOCK_SIZE`] bytes.
unsafe fn read(block: *const u8, at: usize, kind: Kind) -> f64 {
    // SAFETY: inside the block, by the caller and the table.
    unsafe {
        let p = block.add(at);
        match kind {
            Kind::Bool => f64::from(p.read()),
            Kind::U32 => f64::from(p.cast::<u32>().read_unaligned()),
            Kind::I32 => f64::from(p.cast::<i32>().read_unaligned()),
            Kind::F32 => f64::from(p.cast::<f32>().read_unaligned()),
        }
    }
}

/// Writes a field of a settings block.
///
/// # Safety
/// As [`read`], and the block writable.
unsafe fn write(block: *mut u8, at: usize, kind: Kind, v: f64) {
    // SAFETY: inside the block, by the caller and the table.
    unsafe {
        let p = block.add(at);
        match kind {
            Kind::Bool => p.write(u8::from(v != 0.0)),
            Kind::U32 => p.cast::<u32>().write_unaligned(v as u32),
            Kind::I32 => p.cast::<i32>().write_unaligned(v as i32),
            Kind::F32 => p.cast::<f32>().write_unaligned(v as f32),
        }
    }
}

/// The value an option has in a settings block; `None` for one of the
/// layer's own options.
///
/// # Safety
/// As [`read`].
unsafe fn get(block: *const u8, target: Target) -> Option<f64> {
    // SAFETY: the caller's block; the offsets lie inside it (the table).
    unsafe {
        match target {
            Target::Field { at, kind } => Some(read(block, at, kind)),
            Target::OutputSize { width_at, height_at } => Some(size(
                read(block, width_at, Kind::U32) as u32,
                read(block, height_at, Kind::U32) as u32,
            )),
            Target::UpscalerScale
            | Target::Reflex
            | Target::Upscaler
            | Target::Sharpening
            | Target::Fsr3Tuning
            | Target::RayReconstruction
            | Target::RrDenoiserBypass
            | Target::FrameGeneration
            | Target::FrameGenerator
            | Target::TextureDetail
            | Target::ReflectionStability
            | Target::RtReflectionResolution
            | Target::SpeakerGain
            | Target::HdrMode
            | Target::HdrTonemapper
            | Target::HdrPeak
            | Target::HdrPaperWhite
            | Target::InputMethod
            | Target::MouseSensitivity
            | Target::MouseInvertY
            | Target::MouseAimAssist
            | Target::WheelSensitivity
            | Target::VehicleAutoCentre
            | Target::Prompts
            | Target::DlcUltimateEdition
            | Target::DlcViceCityPack
            | Target::HudMode | Target::HudLayout | Target::HudScale | Target::HudTransparency
            | Target::HudCycleCount | Target::HudSlot(_)
            | Target::FovScale
            | Target::FirstPerson
            | Target::MapUnzoom
            | Target::Vignette
            | Target::HeatHaze => None,
        }
    }
}

/// Puts an option's value into a settings block; nothing for one of the
/// layer's own options.
///
/// # Safety
/// As [`write`].
unsafe fn put(block: *mut u8, target: Target, v: f64) {
    // SAFETY: the caller's block; the offsets lie inside it (the table).
    unsafe {
        match target {
            Target::Field { at, kind } => write(block, at, kind, v),
            Target::OutputSize { width_at, height_at } => {
                let (w, h) = size_of(v);
                write(block, width_at, Kind::U32, f64::from(w));
                write(block, height_at, Kind::U32, f64::from(h));
            }
            Target::UpscalerScale
            | Target::Reflex
            | Target::Upscaler
            | Target::Sharpening
            | Target::Fsr3Tuning
            | Target::RayReconstruction
            | Target::RrDenoiserBypass
            | Target::FrameGeneration
            | Target::FrameGenerator
            | Target::TextureDetail
            | Target::ReflectionStability
            | Target::RtReflectionResolution
            | Target::SpeakerGain
            | Target::HdrMode
            | Target::HdrTonemapper
            | Target::HdrPeak
            | Target::HdrPaperWhite
            | Target::InputMethod
            | Target::MouseSensitivity
            | Target::MouseInvertY
            | Target::MouseAimAssist
            | Target::WheelSensitivity
            | Target::VehicleAutoCentre
            | Target::Prompts
            | Target::DlcUltimateEdition
            | Target::DlcViceCityPack
            | Target::HudMode | Target::HudLayout | Target::HudScale | Target::HudTransparency
            | Target::HudCycleCount | Target::HudSlot(_)
            | Target::FovScale
            | Target::FirstPerson
            | Target::MapUnzoom
            | Target::Vignette
            | Target::HeatHaze => {}
        }
    }
}

/// The title's own HDR settings in the graphics part of a block, in the
/// order of its settings descriptors (title+0x6C356B3 on, 44 bytes each:
/// hdr, hdrIntensity, hdrPeakBrightnessUIDefaultNits,
/// hdrPeakBrightnessGameDefaultNits, hdrPeakBrightnessManuallyChanged,
/// hdrPeakBrightness, hdrBlackLevels, hdrFilmicMode, then gamma, whose place
/// is known, 0x490): placed by that order and the fields' sizes, and checked
/// against the values a block holds ([`hdr_fields_check`]: at the title's
/// applies until one holds them) before any is written.
const HDR_FIELDS_AT: usize = 0x470;
const HDR_MANUAL_AT: usize = 0x480;
const HDR_PEAK_AT: usize = 0x484;

/// A block's HDR fields were seen to lie where [`HDR_FIELDS_AT`] says.
static HDR_FIELDS: AtomicBool = AtomicBool::new(false);
/// The title peak in the block the title last applied, in nits, where the
/// layer put it (0: none yet). Noted at the apply, not when a change is
/// handed to the manager: the manager may not take that one.
static TITLE_PEAK: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
/// Frames in a row the manager took no change for a peak it does not hold:
/// it is given again at the next frame, this many times at most.
static PEAK_REFUSED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
const PEAK_TRIES: u32 = 120;

/// Reads the title's HDR settings in `block` and says whether they look
/// like them: two flags (0 or 1), an intensity and black level from 0 to
/// 100, three luminances from 100 to 10,000 nits. Logs them where they do,
/// and with `say` where they do not.
///
/// # Safety
/// As [`read`].
unsafe fn hdr_fields_check(block: *const u8, say: bool) -> bool {
    // SAFETY: the caller's block; the offsets lie inside it.
    let v: Vec<u32> = (0..8).map(|i| unsafe { read(block, HDR_FIELDS_AT + 4 * i, Kind::U32) } as u32).collect();
    let flag = |x: u32| x & 0xFF <= 1;
    let percent = |x: u32| x <= 100;
    let nits = |x: u32| (100..=10000).contains(&x);
    let ok = flag(v[0]) && percent(v[1]) && nits(v[2]) && nits(v[3]) && flag(v[4]) && nits(v[5]) && percent(v[6]) && flag(v[7]);
    if !ok && !say {
        return false;
    }
    println!(
        "settings       the title's HDR settings: hdr {}, intensity {}, peak defaults {} (interface) {} (game), \
         set by hand {}, peak {}, black levels {}, filmic {}{}",
        v[0] & 0xFF,
        v[1],
        v[2],
        v[3],
        v[4] & 0xFF,
        v[5],
        v[6],
        v[7] & 0xFF,
        if ok { "" } else { " (not as expected: the layer does not write them)" }
    );
    ok
}

/// Puts the peak the layer wants the title to tonemap for into `block`, as
/// a peak set by hand, under HDR output; the peak, if it was put.
///
/// # Safety
/// As [`write`].
unsafe fn put_title_peak(block: *mut u8) -> Option<u32> {
    if !HDR_FIELDS.load(Ordering::Relaxed) || !larp_gpu::hdr::active() {
        return None;
    }
    let peak = larp_gpu::hdr::title_peak().round() as u32;
    // SAFETY: the caller's.
    unsafe {
        write(block, HDR_MANUAL_AT, Kind::Bool, 1.0);
        write(block, HDR_PEAK_AT, Kind::U32, f64::from(peak));
    }
    Some(peak)
}

/// At the entry of `frame_settings_mgr_apply(manager, block, flag)`: our
/// values into `block`, which the title is about to make current; the
/// title's own values read from it first where ours are not in it.
///
/// # Safety
/// `block` must be the title's settings block, [`BLOCK_SIZE`] bytes,
/// writable, and not read by another thread meanwhile.
pub unsafe fn applying(block: *mut u8) {
    let mut guard = state();
    let Some(s) = guard.as_mut() else { return };
    gate(s);
    let first = !s.applied;
    s.applied = true;
    if first {
        decide_taa_default();
    }
    // Until a block holds them: one applied before the title has read its
    // own settings may not (said for the first only).
    // SAFETY: the caller's block.
    if !HDR_FIELDS.load(Ordering::Relaxed) && unsafe { hdr_fields_check(block, first) } {
        HDR_FIELDS.store(true, Ordering::Relaxed);
    }
    // SAFETY: the caller's block, writable.
    let title_peak = unsafe { put_title_peak(block) };
    if let Some(peak) = title_peak {
        // This block is the one the title makes current.
        TITLE_PEAK.store(peak, Ordering::Relaxed);
        PEAK_REFUSED.store(0, Ordering::Relaxed);
    }
    let mut ours = Vec::new();
    for o in &mut s.opts {
        // SAFETY: the caller's block.
        let Some(was) = (unsafe { get(block, o.def.target) }) else {
            continue;
        };
        match o.written() {
            None => o.title = Some(was),
            Some(v) => {
                if first {
                    o.title = Some(was);
                }
                // SAFETY: as above, and writable (the caller).
                unsafe { put(block, o.def.target, v) };
                if first {
                    ours.push(format!(
                        "{} {} (the title's {})",
                        o.def.key,
                        o.number(v),
                        o.number(was)
                    ));
                }
                if o.def.env == Some("LARP_FRAME_RATE") && o.env.is_some() && was != v {
                    println!(
                        "frame rate     the title's settings held a cap of {was} frames a second: made {v} (LARP_FRAME_RATE)"
                    );
                }
            }
        }
    }
    // The cap the title is about to apply, ours or its own: its frame is
    // the frame clock's shortest interval.
    if let Some(cap) = SETTINGS.iter().find(|d| d.key == "frame_rate")
        // SAFETY: the caller's block.
        && let Some(fps) = unsafe { get(block, cap.target) }
    {
        larp_gpu::frame::set_cap(fps as u32);
    }
    // SAFETY: the caller's block, writable.
    unsafe { ui_layout(block, first) };
    if first && let Some(peak) = title_peak {
        ours.push(format!("HDR peak brightness {peak} nits, set by hand (the layer's tonemapping)"));
    }
    if first {
        println!(
            "settings       the title's first settings apply: {}",
            if ours.is_empty() {
                "nothing of ours in it".to_owned()
            } else {
                format!("ours put in: {}", ours.join(", "))
            }
        );
    }
}

/// The output size this run's first settings apply made current: the size
/// the title makes its targets at, once (`(0, 0)` before it).
static RUN_OUTPUT: Mutex<(u32, u32)> = Mutex::new((0, 0));

/// Retail b99f876b: the UI plane (the video settings' `uiOverlay` +0x638 and
/// `uiResolution` +0x63C, +0x640). With it on, the title makes a second set
/// of back buffers at that size, draws its interface into it and hands both
/// planes over (`larp_gpu` planes / `hdr` composites each over the window).
/// It is on at an aspect-matched 2160p-proportional size (`ui_overlay_size`)
/// so the UI stays crisp and unstretched across 16:9 and ultrawide outputs,
/// and at 4K too (3840x2160, the output's own size): with the HUD in a plane
/// of its own, frame generation (FSR, DLSS-G, whichever F10 turns on during
/// the run) leaves it out of what it interpolates. It is on whether or not
/// frame generation is, because the title makes its back buffers once, at
/// the run's size, from its first apply, while frame generation can be
/// turned on later.
///
/// # Safety
/// `block` must be the title's settings block, writable.
unsafe fn ui_layout(block: *mut u8, first: bool) {
    let Some((width_at, height_at)) = SETTINGS.iter().find_map(|d| match d.target {
        Target::OutputSize { width_at, height_at } => Some((width_at, height_at)),
        _ => None,
    }) else {
        return;
    };
    let mut run = RUN_OUTPUT.lock().unwrap_or_else(|e| e.into_inner());
    // SAFETY: inside the block (the table), by the caller.
    unsafe {
        if first {
            *run = (read(block, width_at, Kind::U32) as u32, read(block, height_at, Kind::U32) as u32);
            let target_desc = match ui_overlay_size(run.0, run.1) {
                Some((uw, uh)) => format!("on, {uw}x{uh}"),
                None => "off".to_owned(),
            };
            println!(
                "ui layout      output {}x{}; the title's UI plane as it came: on {}, {}x{} -> {target_desc}",
                run.0,
                run.1,
                read(block, 0x638, Kind::Bool),
                read(block, 0x63C, Kind::U32),
                read(block, 0x640, Kind::U32)
            );
        }
        if run.0 == 0 || run.1 == 0 {
            return;
        }
        match ui_overlay_size(run.0, run.1) {
            None => write(block, 0x638, Kind::Bool, 0.0),
            Some((uw, uh)) => {
                write(block, 0x638, Kind::Bool, 1.0);
                write(block, 0x63C, Kind::U32, f64::from(uw));
                write(block, 0x640, Kind::U32, f64::from(uh));
            }
        }
    }
}

/// At the entry of `frame_settings_mgr_update(manager)`, in a diagnostics
/// build: counted.
///
/// # Safety
/// `manager` must be the title's settings manager.
#[cfg(feature = "diagnostics")]
pub unsafe fn updating(manager: usize) {
    // SAFETY: the caller's.
    unsafe { count::entered(manager) };
}

/// At the entry of `frame_settings_mgr_needs_update(manager)`: a change
/// waiting to take effect in this run goes to the manager's set in a copy
/// of its current block, unless the manager holds a pending or a
/// restart-pending block of its own (then at a later frame).
///
/// The place is the title's: the manager's update is a node of a job
/// graph the title begins every frame, and this function is the node's
/// condition. With the settings file idle and nothing pending it answers
/// no and the update is not entered, which is every frame of the world;
/// the update itself is no place to hand a change over. The condition is
/// asked every frame, after the frame before's run of the graph was waited
/// for and before this one's update can be queued, so the set races with
/// no update, and its answer then has the pending flag the set raised:
/// the update commits the change in the same frame. A change of the
/// restart list needs no update (`larp_game::settings::When::Reset`).
///
/// # Safety
/// `manager` must be the title's settings manager, at the entry of its
/// update's condition.
pub unsafe fn asking(manager: usize) {
    #[cfg(feature = "diagnostics")]
    count::asked();
    if GATE_WAITS.load(Ordering::Acquire) && larp_gpu::vendor::host().is_some() {
        if let Some(s) = state().as_mut() {
            gate(s);
        }
    }
    // A runtime refusal can switch to the title's own upscaler without
    // an F10 edit. Restore the title's TAA through the usual update path.
    if taa_default_off() && !larp_gpu::dlss::external_active()
        && let Some(s) = state().as_mut()
    {
        taa_back_on(&mut s.opts);
    }
    if !QUEUED.load(Ordering::Acquire) {
        return;
    }
    #[cfg(feature = "diagnostics")]
    count::waiting();
    let mut guard = state();
    let Some(s) = guard.as_mut() else { return };
    let Some(m) = s.manager else { return };
    // SAFETY: the manager's flag bytes (the caller; offsets of the table).
    let busy = unsafe {
        ((manager + m.pending_flag_at) as *const u8).read() != 0
            || ((manager + m.restart_flag_at) as *const u8).read() != 0
    };
    if busy {
        #[cfg(feature = "diagnostics")]
        count::held();
        return;
    }
    // Aligned as the title's own blocks; a copy the title only reads.
    let mut copy = vec![0u128; BLOCK_SIZE.div_ceil(16)];
    let block = copy.as_mut_ptr().cast::<u8>();
    // SAFETY: the manager's current block, BLOCK_SIZE bytes; written only
    // on this thread (by the apply).
    unsafe {
        std::ptr::copy_nonoverlapping((manager + m.current_at) as *const u8, block, BLOCK_SIZE)
    };
    let mut given = Vec::new();
    for o in &mut s.opts {
        let Some(pick) = o.queued.take() else {
            continue;
        };
        o.running = pick;
        if o.def.target.in_block()
            && let Some(v) = pick.map(|i| o.def.choices[i].value).or(o.title)
        {
            // SAFETY: our copy, BLOCK_SIZE bytes.
            unsafe { put(block, o.def.target, v) };
            given.push(format!("{}={}", o.def.key, o.number(v)));
        }
    }
    // The peak the title tonemaps for, where the layer's HDR look changed it.
    let mut peak_given = None;
    if larp_gpu::hdr::active() && TITLE_PEAK.load(Ordering::Relaxed) != larp_gpu::hdr::title_peak().round() as u32 {
        // Before the first change of ours, what the title holds is logged;
        // and the current block may hold its HDR settings where the one
        // first applied did not.
        // SAFETY: our copy, BLOCK_SIZE bytes.
        if TITLE_PEAK.load(Ordering::Relaxed) == 0 && unsafe { hdr_fields_check(block, true) } {
            HDR_FIELDS.store(true, Ordering::Relaxed);
        }
        // SAFETY: as above.
        if let Some(peak) = unsafe { put_title_peak(block) } {
            peak_given = Some(peak);
            given.push(format!("HDR peak brightness={peak}"));
        }
    }
    QUEUED.store(false, Ordering::Release);
    drop(guard);
    if given.is_empty() {
        return;
    }
    // A peak given again after the manager took no change ([`PEAK_REFUSED`]):
    // not logged each time.
    let again = given.len() == 1 && peak_given.is_some() && PEAK_REFUSED.load(Ordering::Relaxed) != 0;
    // SAFETY: the manager's vtable and its set slot (the table); the set
    // reads the copy (frame_settings_copy into its pending block) and does
    // not keep it.
    let changed = unsafe {
        let vtable = *(manager as *const usize);
        let set: extern "system" fn(usize, usize) -> u8 =
            std::mem::transmute(*((vtable + m.set_slot) as *const usize));
        set(manager, block as usize)
    };
    #[cfg(feature = "diagnostics")]
    count::given(changed & 1 != 0);
    if let Some(peak) = peak_given
        && changed & 1 == 0
    {
        // No apply follows. Its current block holds the peak already, or it
        // refused the change: then the title still tonemaps for the old
        // peak while the layer shows for the new one, and it is asked again.
        // SAFETY: the manager's current block, BLOCK_SIZE bytes; read on
        // the thread that writes it (the apply).
        let held = unsafe {
            let current = (manager + m.current_at) as *const u8;
            read(current, HDR_MANUAL_AT, Kind::Bool) != 0.0 && read(current, HDR_PEAK_AT, Kind::U32) as u32 == peak
        };
        if held {
            TITLE_PEAK.store(peak, Ordering::Relaxed);
            PEAK_REFUSED.store(0, Ordering::Relaxed);
        } else if PEAK_REFUSED.fetch_add(1, Ordering::Relaxed) < PEAK_TRIES {
            QUEUED.store(true, Ordering::Release);
        } else if PEAK_REFUSED.load(Ordering::Relaxed) == PEAK_TRIES + 1 {
            tracing::warn!(
                peak,
                "settings: the title's settings manager does not take the HDR peak brightness; the title tonemaps for the peak it had (asked again at the next change of a setting)"
            );
        }
    }
    if again {
        drop(copy);
        return;
    }
    println!(
        "settings       given at once to the title's settings manager ({}): {}{}",
        thread(),
        given.join(", "),
        if changed & 1 != 0 {
            ""
        } else {
            "; it took no change"
        }
    );
    drop(copy);
}

/// The calling thread, for the log.
fn thread() -> String {
    // SAFETY: a plain query.
    let id = unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() };
    format!("thread {id}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warming_uses_the_last_valid_reflection_setting_unless_safe() {
        let on = "[picture]\nreflection_stability = off\nreflection_stability = ON ; saved\n";
        assert!(warm_reflection_stability(on, false));
        assert!(!warm_reflection_stability(on, true));
        assert!(warm_reflection_stability("", false));
        assert!(!warm_reflection_stability("", true));
        assert!(warm_reflection_stability("reflection_stability = invalid", false));
        let off = "reflection_stability = 0\n";
        assert!(!warm_reflection_stability(&format!("{off}reflection_stability = invalid"), false));
        assert!(warm_reflection_stability(&format!("{off}reflection_stability = default"), false));
        for (value, enabled) in [("off", false), ("default", true), ("invalid", true)] {
            let text = format!("{on}reflection_stability = {value}\n");
            assert_eq!(warm_reflection_stability(&text, false), enabled);
        }
    }

    #[test]
    fn map_unzoom_file_choices_and_safe_mode() {
        let def = SETTINGS.iter().find(|s| s.target == Target::MapUnzoom).unwrap();
        assert_eq!(parse(def, "default"), Some(None));
        for (i, choice) in def.choices.iter().enumerate() {
            assert_eq!(parse(def, choice.text), Some(Some(i)));
        }
        assert_eq!(parse(def, "1"), parse(def, "1x"));
        assert_eq!(parse(def, "2.5X"), parse(def, "2.5"));
        assert_eq!(parse(def, "0.99995"), None);
        assert_eq!(parse(def, "0.99995x"), None);
        assert_eq!(parse(def, "6"), None);
        assert_eq!(parse(def, "3.25x"), None);
        assert_eq!(parse_map_unzoom("0.99995"), None);
        assert_eq!(parse_map_unzoom("0.99995x"), None);
        assert_eq!(parse_map_unzoom("1"), Some(1.0));
        assert_eq!(parse_map_unzoom("3.25x"), Some(3.25));
        assert_eq!(parse_map_unzoom("6"), Some(6.0));
        assert_eq!(parse_map_unzoom("6x"), Some(6.0));
        assert_eq!(parse_map_unzoom("6.5x"), None);
        assert_eq!(parse_map_unzoom("0.5x"), None);
        assert_eq!(def.choices[safe_pick(def).unwrap()].value, 1.0);

        let mut opt = Opt {
            def,
            wanted: None,
            custom_wanted: None,
            running: None,
            custom_running: None,
            queued: None,
            title: None,
            env: None,
        };
        assert!(apply_file_entry(&mut opt, "4x"));
        let four = opt.wanted;
        assert!(four.is_some());
        assert!(!apply_file_entry(&mut opt, "0.99995"));
        assert!(!apply_file_entry(&mut opt, "0.99995x"));
        assert_eq!(opt.wanted, four);
        assert_eq!(opt.custom_wanted, None);
        assert!(apply_file_entry(&mut opt, "6"));
        assert_eq!(opt.wanted, None);
        assert_eq!(opt.custom_wanted, Some(("6".to_owned(), 6.0)));
        assert!(apply_file_entry(&mut opt, "1"));
        assert_eq!(opt.wanted, parse(def, "1x").unwrap());
        assert_eq!(opt.custom_wanted, None);
    }

    /// `target`'s option read from a variable of the test's own, so no
    /// other test or the user's environment races it.
    fn from_env(target: Target, value: &str) -> Option<(String, f64)> {
        const VAR: &str = "LARP_TEST_ANR_FRAME_GENERATOR";
        let def = SETTINGS.iter().find(|s| s.target == target).unwrap();
        let s = Setting { env: Some(VAR), ..*def };
        // SAFETY: only this test reads or writes the variable.
        unsafe { std::env::set_var(VAR, value) };
        let got = env(&s);
        // SAFETY: as above.
        unsafe { std::env::remove_var(VAR) };
        got
    }

    #[test]
    fn environment_overrides_use_each_options_values() {
        for (text, value) in [("off", Some(1.)), ("default", Some(2.)), (" 5.25X ", Some(5.25)), ("7", None)] {
            assert_eq!(from_env(Target::MapUnzoom, text).map(|(_, v)| v), value, "{text:?}");
        }
        for (text, value) in [("anr", Some(3.0)), (" ANR ", Some(3.0)), ("3", Some(3.0)), ("fsr", Some(2.0)), ("1", Some(1.0)), ("5", None), ("junk", None)] {
            assert_eq!(from_env(Target::FrameGenerator, text).map(|(_, v)| v), value, "{text:?}");
        }
        assert_eq!(from_env(Target::Upscaler, "3").map(|(_, v)| v), Some(3.0), "3 is XeSS as the upscaler");
        for (text, value) in [("xess", Some(3.0)), (" XeSS ", Some(3.0)), ("fsr", Some(2.0)), ("0", Some(0.0)), ("xefg", None)] {
            assert_eq!(from_env(Target::Upscaler, text).map(|(_, v)| v), value, "upscaler {text:?}");
        }
        // XeSS, in the same test: the variable is the test's own.
        for (text, value) in [("xess", Some(4.0)), (" XeSS ", Some(4.0)), ("4", Some(4.0)), ("xefg", None)] {
            assert_eq!(from_env(Target::FrameGenerator, text).map(|(_, v)| v), value, "{text:?}");
        }
        assert_eq!(from_env(Target::Upscaler, "4"), None, "4 names no upscaler");
        for (text, value) in [("off", Some(0.0)), (" ON ", Some(1.0)), ("0", Some(0.0)), ("1", Some(1.0)), ("2", None)] {
            assert_eq!(from_env(Target::RayReconstruction, text).map(|(_, v)| v), value, "RR {text:?}");
            assert_eq!(from_env(Target::RrDenoiserBypass, text).map(|(_, v)| v), value, "RR bypass {text:?}");
        }
        assert_eq!(from_env(Target::RayReconstruction, "nohit").map(|(_, v)| v), Some(1.0));
        assert_eq!(from_env(Target::RayReconstruction, " NoHit ").map(|(_, v)| v), Some(1.0));
        assert_eq!(from_env(Target::RrDenoiserBypass, "nohit"), None);
        // FSR 3.1's tuning, in the same test for the same reason.
        for (text, value) in [("off", Some(0.0)), ("stability", Some(1.0)), (" Motion ", Some(2.0)), ("0", Some(0.0)), ("2", Some(2.0)), ("3", None), ("custom", None)] {
            assert_eq!(from_env(Target::Fsr3Tuning, text).map(|(_, v)| v), value, "tuning {text:?}");
        }
        for (text, value) in [
            ("title", Some(0.0)),
            ("default", Some(0.0)),
            ("0", Some(0.0)),
            ("full", Some(1.0)),
            (" FULL ", Some(1.0)),
            ("1", Some(1.0)),
            ("half", Some(2.0)),
            ("2", Some(2.0)),
            ("quarter", None),
            ("3", None),
        ] {
            assert_eq!(
                from_env(Target::RtReflectionResolution, text).map(|(_, v)| v),
                value,
                "rt_reflection_resolution {text:?}"
            );
        }
    }

    #[test]
    fn upscaler_scale_default_text_tracks_output_height_and_rt_refl_shifts_match() {
        assert_eq!(upscaler_scale_default_text_for(Some((2560, 1440))), "default (quality)");
        assert_eq!(upscaler_scale_default_text_for(Some((1920, 1080))), "default (quality)");
        assert_eq!(upscaler_scale_default_text_for(Some((3440, 1440))), "default (quality)");
        assert_eq!(upscaler_scale_default_text_for(Some((3840, 2160))), "default (performance)");
        assert_eq!(upscaler_scale_default_text_for(None), "default (auto)");
        assert_eq!(rt_reflection_shift(RT_REFL_TITLE), None);
        assert_eq!(rt_reflection_shift(RT_REFL_FULL), Some(0));
        assert_eq!(rt_reflection_shift(RT_REFL_HALF), Some(1));
        assert_eq!(rt_reflection_effective_mode(RT_REFL_NOT_TAKEN, RT_REFL_FULL), RT_REFL_FULL);
        assert_eq!(rt_reflection_effective_mode(RT_REFL_HALF, RT_REFL_FULL), RT_REFL_HALF);
        assert_eq!(rt_reflection_effective_mode(RT_REFL_TITLE, RT_REFL_HALF), RT_REFL_TITLE);
    }
}
