//! Native 1:1 mouse camera input, cursor capture, and mouse button/wheel state.
//!
//! Raw Input (`WM_INPUT`) deltas are accumulated here and consumed by the
//! look-input hook in `apps/larp` (`mousehook.rs`), adding them directly to the
//! title's `LookInputBlock` in radians.
//!
//! Capture management follows Darner's poll-driven design:
//! - Cursor hiding uses `WM_SETCURSOR` (no `ShowCursor` counter loops).
//! - Capture automatically releases on focus loss, title pause/frontend/modal
//!   screens, or while the F10 overlay is open, and refreshes `ClipCursor`
//!   every captured poll (staying accurate across `Alt+Enter` resizes).
//! - Motion flushing ([`clear_motion`]) is strictly separated from focus-loss
//!   button/wheel reset ([`clear_all`]) so paused frames and open F10 menus
//!   never wipe held buttons or wheel pulses.
//! - `LARP_NATIVE_MOUSE=0` disables only the 1:1 camera look hook; mouse
//!   buttons and wheel bindings continue working normally.
//! - With the title's keyboard and mouse off (input method `controller`,
//!   `super::keyboard_mouse`) the pointer is never captured, only hidden
//!   over the window, and presses and the wheel reach only the F10 menu.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

const MB_LEFT: u32 = 1 << 0;
const MB_RIGHT: u32 = 1 << 1;
const MB_MIDDLE: u32 = 1 << 2;
const MB_X1: u32 = 1 << 3;
const MB_X2: u32 = 1 << 4;

/// Mouse wheel pseudo virtual keys (unassigned VK 0x0E / 0x0F).
pub(super) const WHEEL_UP: u8 = 0x0E;
pub(super) const WHEEL_DOWN: u8 = 0x0F;
const WHEEL_DELTA: i32 = 120;
const WHEEL_PULSE_MS: u64 = 70;
const WHEEL_GAP_MS: u64 = 40;
const WHEEL_QUEUE_MAX: usize = 16;

#[derive(Default)]
struct Wheel {
    rest: i32,
    queue: VecDeque<u8>,
    now: Option<(u8, u64)>,
    free_at: u64,
}

impl Wheel {
    fn scroll(&mut self, delta: i32) {
        if delta != 0 && self.rest != 0 && (delta < 0) != (self.rest < 0) {
            self.rest = 0;
        }
        self.rest = self.rest.saturating_add(delta);
        let key = if self.rest > 0 { WHEEL_UP } else { WHEEL_DOWN };
        let n = (self.rest / WHEEL_DELTA).unsigned_abs() as usize;
        self.rest %= WHEEL_DELTA;
        for _ in 0..n {
            if self.queue.len() < WHEEL_QUEUE_MAX {
                self.queue.push_back(key);
            }
        }
    }

    fn poll(&mut self, ms: u64) -> Option<u8> {
        if let Some((key, until)) = self.now {
            if ms < until {
                return Some(key);
            }
            self.now = None;
            self.free_at = until + WHEEL_GAP_MS;
        }
        if ms >= self.free_at
            && let Some(key) = self.queue.pop_front()
        {
            self.now = Some((key, ms + WHEEL_PULSE_MS));
            return Some(key);
        }
        None
    }
}

static WHEEL: LazyLock<Mutex<Wheel>> = LazyLock::new(|| Mutex::new(Wheel::default()));
static WHEEL_START: LazyLock<Instant> = LazyLock::new(Instant::now);

fn wheel() -> MutexGuard<'static, Wheel> {
    WHEEL.lock().unwrap_or_else(PoisonError::into_inner)
}

fn wheel_scroll(delta: i32) {
    let menu_open = crate::settings::menu_open();
    if !menu_open && crate::settings::menu_suppressed() {
        // Ignore wheel events during post-close swallow so they don't queue
        // a stray pulse for gameplay.
        return;
    }
    if !enabled() || captured() || menu_open || super::radial::menu_or_paused() {
        wheel().scroll(delta);
    }
}

/// The wheel pseudo-key active for this poll, if any.
pub(super) fn wheel_key() -> Option<u8> {
    let ms = WHEEL_START.elapsed().as_millis() as u64;
    wheel().poll(ms)
}

/// Indivisible `(dx, dy)` raw-mouse delta accumulator with a monotonic capture
/// epoch so concurrent `WM_INPUT` writes and per-frame reads never tear X and
/// Y, and packets read before a capture release/recapture reset cannot commit
/// after [`RawDelta::clear`] bumps the epoch.
struct RawDeltaState {
    epoch: u64,
    dx: i32,
    dy: i32,
}

struct RawDelta {
    epoch: AtomicU64,
    inner: Mutex<RawDeltaState>,
}

impl RawDelta {
    const fn new() -> Self {
        Self {
            epoch: AtomicU64::new(0),
            inner: Mutex::new(RawDeltaState { epoch: 0, dx: 0, dy: 0 }),
        }
    }

    fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    /// Adds `(dx, dy)` only if `expected_epoch` still matches the current
    /// capture epoch and capture remains active (when `require_captured` is
    /// true). Returns `true` if the delta was committed.
    fn add_in_epoch(&self, expected_epoch: u64, dx: i32, dy: i32, require_captured: bool) -> bool {
        if dx == 0 && dy == 0 {
            return true;
        }
        let mut g = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if g.epoch != expected_epoch || (require_captured && !CAPTURED.load(Ordering::Acquire)) {
            return false;
        }
        g.dx = g.dx.saturating_add(dx);
        g.dy = g.dy.saturating_add(dy);
        true
    }

    fn take(&self) -> (i32, i32) {
        let mut g = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let pair = (g.dx, g.dy);
        g.dx = 0;
        g.dy = 0;
        pair
    }

    fn clear(&self) {
        let mut g = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        g.epoch = g.epoch.wrapping_add(1);
        g.dx = 0;
        g.dy = 0;
        self.epoch.store(g.epoch, Ordering::Release);
    }

    #[cfg(test)]
    fn add(&self, dx: i32, dy: i32) {
        let epoch = self.epoch();
        let _ = self.add_in_epoch(epoch, dx, dy, false);
    }

    #[cfg(test)]
    fn load(&self) -> (i32, i32) {
        let g = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        (g.dx, g.dy)
    }
}

static RAW_DELTA: RawDelta = RawDelta::new();
/// Monotonic capture-start timestamp (`0` = no cutoff; `1 + GetTickCount()` =
/// active cutoff) used to drop queued `WM_INPUT` messages whose
/// `GetMessageTime()` predates the current capture session.
static CAPTURE_CUTOFF_MS: AtomicU64 = AtomicU64::new(0);
/// Authoritative lifecycle state of the optional dedicated raw-input thread:
/// `0 = idle/exited`, `1 = starting`, `2 = active`, `3 = cancelled on timeout`.
#[cfg(windows)]
const RAW_THREAD_IDLE: u8 = 0;
#[cfg(windows)]
const RAW_THREAD_STARTING: u8 = 1;
#[cfg(windows)]
const RAW_THREAD_ACTIVE: u8 = 2;
#[cfg(windows)]
const RAW_THREAD_CANCELLED: u8 = 3;
#[cfg(windows)]
static RAW_THREAD_STATE: AtomicU8 = AtomicU8::new(RAW_THREAD_IDLE);
/// Serializes `RAW_WINDOW` ownership publication against dedicated raw-input
/// worker exit/cleanup so a dying worker can never leave fallback title
/// registration permanently suppressed.
#[cfg(windows)]
static RAW_REG_LOCK: Mutex<()> = Mutex::new(());
static BUTTONS: AtomicU32 = AtomicU32::new(0);

#[cfg(windows)]
fn raw_thread_active() -> bool {
    RAW_THREAD_STATE.load(Ordering::Acquire) == RAW_THREAD_ACTIVE
}

/// Encodes a 32-bit Win32 tick count into `CAPTURE_CUTOFF_MS` (`0` = disarmed).
fn encode_capture_cutoff(tick_ms: u32) -> u64 {
    u64::from(tick_ms) + 1
}

/// Returns `true` if a `WM_INPUT` message timestamped `msg_time_ms` is at or
/// after the current capture start cutoff (accounting for 32-bit tick
/// wraparound). Disarms the cutoff once messages are more than 60 seconds past
/// capture start so multi-week uninterrupted capture can never wrap negative.
fn accept_capture_message_time(cutoff: &AtomicU64, msg_time_ms: u32) -> bool {
    let raw = cutoff.load(Ordering::Acquire);
    if raw == 0 {
        return true;
    }
    let start_ms = (raw - 1) as u32;
    let delta = msg_time_ms.wrapping_sub(start_ms) as i32;
    if delta < 0 {
        return false;
    }
    if delta >= 60_000 {
        let _ = cutoff.compare_exchange(raw, 0, Ordering::AcqRel, Ordering::Relaxed);
    }
    true
}
/// Buttons that went down since the last poll began: a click whose up
/// message came before the poll (the window's messages handled in a burst
/// after a stall) still shows down to it once ([`begin_poll`]).
static PRESSED: AtomicU32 = AtomicU32::new(0);
/// The buttons [`PRESSED`] held when this poll began.
static POLLED: AtomicU32 = AtomicU32::new(0);
static CAPTURED: AtomicBool = AtomicBool::new(false);
static RAW_WINDOW: AtomicUsize = AtomicUsize::new(0);
static UI_WAS_ON: AtomicBool = AtomicBool::new(false);
/// Mouse buttons held across a menu/map -> world transition, swallowed until released.
static UI_SWALLOWED: AtomicU32 = AtomicU32::new(0);

static ENABLED: LazyLock<bool> =
    LazyLock::new(|| env_flag("LARP_NATIVE_MOUSE", "DARNER_NATIVE_MOUSE", true));
static SENS_BITS: LazyLock<AtomicU32> = LazyLock::new(|| {
    let value = env_f32("LARP_MOUSE_SENS", "DARNER_MOUSE_SENS", 0.0015)
        .filter(|v| v.is_finite() && *v > 0.0001)
        .unwrap_or(0.0015)
        .clamp(0.0001, 0.05);
    AtomicU32::new(value.to_bits())
});
static INVERT_Y: LazyLock<AtomicBool> = LazyLock::new(|| {
    AtomicBool::new(env_flag("LARP_MOUSE_INVERT_Y", "DARNER_MOUSE_INVERT_Y", false))
});

/// Vehicle camera auto-centre policy: `0 = auto` (bypass while mouse looking),
/// `1 = off` (always bypass), `2 = on` (never bypass).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum AutoCentre {
    Auto = 0,
    Off = 1,
    On = 2,
}

static AUTO_CENTRE: AtomicU8 = AtomicU8::new(AutoCentre::Auto as u8);

pub fn auto_centre() -> AutoCentre {
    match AUTO_CENTRE.load(Ordering::Relaxed) {
        1 => AutoCentre::Off,
        2 => AutoCentre::On,
        _ => AutoCentre::Auto,
    }
}

pub fn set_auto_centre(mode: AutoCentre) {
    AUTO_CENTRE.store(mode as u8, Ordering::Relaxed);
}

/// Whether `camFollowAutoCenter::Update` should be bypassed right now.
pub fn auto_centre_bypassed() -> bool {
    match auto_centre() {
        AutoCentre::Off => true,
        AutoCentre::On => false,
        AutoCentre::Auto => captured() && super::arbiter::mouse_look_recent(),
    }
}

/// Counts older than this when the look hook runs again are dropped so
/// returning from a pause screen, map, or cutscene never jumps the camera.
const STALE_US: u64 = 100_000;
/// Window within which a second blended camera block receives the same frame's counts.
const BLEND_WINDOW_US: u64 = 1_500;

fn now_us() -> u64 {
    static START: LazyLock<Instant> = LazyLock::new(Instant::now);
    START.elapsed().as_micros() as u64 + 1
}

static LAST_LOOK_US: AtomicU64 = AtomicU64::new(0);
/// `(last_block, last_us, last_dx, last_dy)` for blended cameras.
static LATCH: Mutex<(usize, u64, i32, i32)> = Mutex::new((0, 0, 0, 0));

/// Serializes cursor capture/release transitions and caches the active clip rect
/// so Wayland `ClipCursor` is only updated on transitions or window resizes.
#[cfg(windows)]
static CAPTURE_LOCK: Mutex<Option<(usize, (i32, i32, i32, i32))>> = Mutex::new(None);

/// Opt-in `LARP_MOUSE_RAW_THREAD=1` (default off): spawn a dedicated
/// `HWND_MESSAGE` thread receiving mouse `WM_INPUT` via `RIDEV_INPUTSINK` so
/// raw counts drain at full USB polling rate instead of behind the title's
/// once-per-frame window pump.
///
/// Adapted from `Androtim/MiniXS` (`bd01c3c`) / `skuza-oss/vodka` (GPL-3.0-or-later).
fn raw_thread_enabled_from(value: Option<&str>) -> bool {
    let Some(v) = value.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    v == "1"
        || v.eq_ignore_ascii_case("on")
        || v.eq_ignore_ascii_case("true")
        || v.eq_ignore_ascii_case("yes")
}

#[cfg(windows)]
fn raw_thread_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let raw = std::env::var("LARP_MOUSE_RAW_THREAD").ok();
        raw_thread_enabled_from(raw.as_deref())
    })
}

fn env_flag(primary: &str, fallback: &str, default: bool) -> bool {
    std::env::var(primary)
        .or_else(|_| std::env::var(fallback))
        .ok()
        .map_or(default, |v| {
            let v = v.trim();
            !(v == "0" || v.eq_ignore_ascii_case("false") || v.eq_ignore_ascii_case("off"))
        })
}

fn env_f32(primary: &str, fallback: &str, default: f32) -> Option<f32> {
    std::env::var(primary)
        .or_else(|_| std::env::var(fallback))
        .ok()
        .and_then(|s| s.trim().parse::<f32>().ok())
        .or(Some(default))
}

/// Whether the native 1:1 mouse camera look detour is enabled.
pub fn enabled() -> bool {
    *ENABLED
}

/// Whether the title window currently owns the pointer for gameplay look.
pub fn captured() -> bool {
    CAPTURED.load(Ordering::Relaxed)
}

pub fn sensitivity() -> f32 {
    f32::from_bits(SENS_BITS.load(Ordering::Relaxed))
}

pub fn set_sensitivity(value: f32) {
    if value.is_finite() {
        SENS_BITS.store(value.clamp(0.0001, 0.05).to_bits(), Ordering::Relaxed);
    }
}

pub fn invert_y() -> bool {
    INVERT_Y.load(Ordering::Relaxed)
}

pub fn set_invert_y(value: bool) {
    INVERT_Y.store(value, Ordering::Relaxed);
}

fn zoom_scale(value: f32) -> f32 {
    if value.is_finite() && (0.02..=2.0).contains(&value) {
        value
    } else {
        1.0
    }
}

/// Camera radians for a raw mouse delta.
pub fn camera_delta(
    dx: i32,
    dy: i32,
    sens: f32,
    zoom_x: f32,
    zoom_y: f32,
    invert_y: bool,
) -> (f32, f32) {
    let dh = -(dx as f32) * sens * zoom_scale(zoom_x);
    let dp = if invert_y { dy as f32 } else { -(dy as f32) } * sens * zoom_scale(zoom_y);
    (dh, dp)
}

/// Raw movement accumulated since the last read, for the quick-select wheel.
pub(super) fn take_raw_delta() -> (i32, i32) {
    let (dx, dy) = RAW_DELTA.take();
    if dx != 0 || dy != 0 {
        super::arbiter::note_mouse_motion(dx, dy);
    }
    (dx, dy)
}

/// Raw delta for one camera look pull, using monotonic microsecond timing
/// (matching parent `larp` / Darner):
/// - Drops stale deltas after [`STALE_US`] (cutscenes, maps, pauses).
/// - Shares the delta with a *different* blended camera block within [`BLEND_WINDOW_US`].
/// - Always drains fresh raw counts when the same camera block runs again.
pub fn take_frame_delta(block: usize) -> (i32, i32) {
    take_frame_delta_at(now_us(), block)
}

fn take_frame_delta_at(now: u64, block: usize) -> (i32, i32) {
    let last = LAST_LOOK_US.swap(now, Ordering::Relaxed);
    if !captured() || (last != 0 && now.saturating_sub(last) > STALE_US) {
        RAW_DELTA.clear();
        *LATCH.lock().unwrap_or_else(PoisonError::into_inner) = (0, 0, 0, 0);
        return (0, 0);
    }
    let mut latch = LATCH.lock().unwrap_or_else(PoisonError::into_inner);
    let (last_block, last_us, last_dx, last_dy) = *latch;
    if last_block != 0 && block != last_block && now.saturating_sub(last_us) < BLEND_WINDOW_US {
        return (last_dx, last_dy);
    }
    let (dx, dy) = RAW_DELTA.take();
    if dx != 0 || dy != 0 {
        super::arbiter::note_mouse_motion(dx, dy);
        super::aim::note_mouse_look(dx, dy);
    }
    *latch = (block, now, dx, dy);
    (dx, dy)
}

/// Clears only accumulated mouse motion and the frame latch (never wipes buttons/wheel).
pub fn clear_motion() {
    RAW_DELTA.clear();
    *LATCH.lock().unwrap_or_else(PoisonError::into_inner) = (0, 0, 0, 0);
}

/// Clears queued scroll wheel pulses (used when closing the F10 overlay).
pub(crate) fn clear_wheel() {
    *wheel() = Wheel::default();
}

/// Whether any mouse button is currently held down (for F10 close-swallow gate).
/// Cross-checks `GetAsyncKeyState` on Windows so a button released outside the
/// window can never stay stuck in `BUTTONS` and wedge input suppression.
pub(super) fn any_button_down() -> bool {
    let bits = BUTTONS.load(Ordering::Relaxed);
    if bits == 0 {
        return false;
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
        let mut live = 0u32;
        for (bit, vk) in [
            (MB_LEFT, 1i32),
            (MB_RIGHT, 2),
            (MB_MIDDLE, 4),
            (MB_X1, 5),
            (MB_X2, 6),
        ] {
            if bits & bit != 0 {
                // SAFETY: plain key-state query for VK 1..=6.
                if unsafe { GetAsyncKeyState(vk) } < 0 {
                    live |= bit;
                } else {
                    BUTTONS.fetch_and(!bit, Ordering::Relaxed);
                }
            }
        }
        return live != 0;
    }
    #[cfg(not(windows))]
    {
        bits != 0
    }
}

/// Clears motion, buttons, and wheel queue (only on focus loss).
pub fn clear_all() {
    clear_motion();
    clear_buttons();
    *wheel() = Wheel::default();
}

/// Lets go of every button, also of a press no poll has seen yet.
fn clear_buttons() {
    BUTTONS.store(0, Ordering::Relaxed);
    PRESSED.store(0, Ordering::Relaxed);
    POLLED.store(0, Ordering::Relaxed);
}

/// A mouse button went down (its window message).
#[cfg(any(windows, test))]
fn button_down(bit: u32) {
    BUTTONS.fetch_or(bit, Ordering::Relaxed);
    PRESSED.fetch_or(bit, Ordering::Relaxed);
}

/// Called once at the start of every input poll: the buttons pressed since
/// the last one show down to this poll ([`button`]), released or not.
pub(super) fn begin_poll() {
    POLLED.store(PRESSED.swap(0, Ordering::Relaxed), Ordering::Relaxed);
}

/// Bitmask of physically held mouse buttons (`1 << vk` for VK 1, 2, 4, 5, 6).
#[cfg(windows)]
fn physical_buttons() -> u32 {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
    [1u8, 2, 4, 5, 6]
        .into_iter()
        .filter(|vk| {
            // SAFETY: plain key-state query for VK 1..=6.
            unsafe { GetAsyncKeyState(i32::from(*vk)) < 0 }
        })
        .fold(0u32, |v, vk| v | (1 << vk))
}

#[cfg(not(windows))]
fn physical_buttons() -> u32 {
    0
}

/// Synchronizes menu/map UI mode transitions and returns the synthetic pad
/// generated by menu/map mouse actions, plus whether gameplay mouse bindings
/// should be suppressed because a title menu or map currently owns the mouse.
pub(super) fn poll_ui() -> (super::menumouse::UiMode, super::PadState) {
    use super::menumouse::UiMode;
    let ui = super::menuhook::ui_mode();
    let physical = physical_buttons();
    let was_ui = UI_WAS_ON.swap(ui != UiMode::None, Ordering::Relaxed);
    if ui != UiMode::None && !was_ui {
        clear_buttons();
        *wheel() = Wheel::default();
    } else if ui == UiMode::None && was_ui {
        UI_SWALLOWED.store(physical, Ordering::Relaxed);
        clear_buttons();
    }
    UI_SWALLOWED.fetch_and(physical, Ordering::Relaxed);
    let pad = super::menumouse::pad(ui, physical);
    (ui, pad)
}

/// Whether a mouse button (`Mouse1`–`Mouse5`) is currently pressed for gameplay bindings.
pub(super) fn button(vk: u8) -> bool {
    if UI_SWALLOWED.load(Ordering::Relaxed) & (1 << vk) != 0 {
        return false;
    }
    let bit = match vk {
        1 => MB_LEFT,
        2 => MB_RIGHT,
        4 => MB_MIDDLE,
        5 => MB_X1,
        6 => MB_X2,
        _ => return false,
    };
    if enabled() && !captured() && !super::radial::menu_or_paused() && !super::menuhook::map_active() {
        return false;
    }
    if (BUTTONS.load(Ordering::Relaxed) | POLLED.load(Ordering::Relaxed)) & bit != 0 {
        return true;
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
        if captured() {
            // SAFETY: plain key-state query for VK 1..=6.
            return unsafe { GetAsyncKeyState(i32::from(vk)) } < 0;
        }
    }
    false
}

/// The mouse buttons and wheel pseudo-keys down now, queried ONLY while the F10
/// menu is actively open (so gameplay polls never race with `wheel_key()`).
pub(super) fn pressed_vks_for_menu() -> Vec<u8> {
    let b = BUTTONS.load(Ordering::Relaxed) | POLLED.load(Ordering::Relaxed);
    let mut out = Vec::with_capacity(6);
    for (bit, vk) in [
        (MB_LEFT, 1),
        (MB_RIGHT, 2),
        (MB_MIDDLE, 4),
        (MB_X1, 5),
        (MB_X2, 6),
    ] {
        if b & bit != 0 {
            out.push(vk);
        }
    }
    if let Some(key) = wheel_key() {
        out.push(key);
    }
    out
}

/// Called from the input poll loop to keep mouse capture synchronized with
/// window focus, F10 overlay state, and title pause/menu/map/modal screens.
#[cfg(windows)]
pub(super) fn sync_capture(menu_open: bool, title_paused: bool) {
    use windows_sys::Win32::UI::WindowsAndMessaging as wm;

    // SAFETY: plain foreground window & process ID queries.
    let hwnd = unsafe { wm::GetForegroundWindow() };
    let mut pid = 0u32;
    if !hwnd.is_null() {
        unsafe { wm::GetWindowThreadProcessId(hwnd, &mut pid) };
    }
    let ours = !hwnd.is_null() && pid == std::process::id();
    // The cursor's look changes with the switch (hidden while off); show
    // it now, not at the mouse's next move.
    static SHOWN_FOR: AtomicU8 = AtomicU8::new(2);
    let kbm = u8::from(super::keyboard_mouse());
    if ours && SHOWN_FOR.swap(kbm, Ordering::Relaxed) != kbm {
        // SAFETY: asks the window's thread to set its cursor via WM_SETCURSOR.
        unsafe {
            wm::PostMessageW(
                hwnd,
                wm::WM_SETCURSOR,
                hwnd as usize,
                (wm::HTCLIENT as isize) | ((wm::WM_MOUSEMOVE as isize) << 16),
            );
        }
    }
    if !ours
        || menu_open
        || larp_gpu::pipeline::holding_input()
        || larp_gpu::overlay::boot::active()
        || !enabled()
        || !super::keyboard_mouse()
        || title_paused
        || super::menuhook::map_active()
    {
        release_capture(if ours { hwnd } else { std::ptr::null_mut() });
        return;
    }
    hold_capture(hwnd);
}

#[cfg(not(windows))]
pub(super) fn sync_capture(_menu_open: bool, _title_paused: bool) {}

#[cfg(windows)]
fn client_rect(hwnd: windows_sys::Win32::Foundation::HWND) -> Option<windows_sys::Win32::Foundation::RECT> {
    use windows_sys::Win32::Foundation::{POINT, RECT};
    use windows_sys::Win32::Graphics::Gdi::ClientToScreen;
    use windows_sys::Win32::UI::WindowsAndMessaging as wm;

    let mut rect = RECT::default();
    // SAFETY: plain window coordinate queries.
    unsafe {
        if wm::GetClientRect(hwnd, &mut rect) == 0 || rect.right <= 4 || rect.bottom <= 4 {
            return None;
        }
        let mut tl = POINT { x: 0, y: 0 };
        let mut br = POINT { x: rect.right, y: rect.bottom };
        if ClientToScreen(hwnd, &mut tl) == 0 || ClientToScreen(hwnd, &mut br) == 0 {
            return None;
        }
        if br.x - tl.x <= 4 || br.y - tl.y <= 4 {
            return None;
        }
        Some(RECT {
            left: tl.x + 1,
            top: tl.y + 1,
            right: br.x - 1,
            bottom: br.y - 1,
        })
    }
}

#[cfg(windows)]
fn hold_capture(hwnd: windows_sys::Win32::Foundation::HWND) {
    use windows_sys::Win32::UI::WindowsAndMessaging as wm;

    let mut last_clip = CAPTURE_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    // Re-verify foreground and eligibility under CAPTURE_LOCK so focus loss on
    // the window thread can never interleave with ClipCursor.
    if hwnd.is_null()
        || !enabled()
        || !super::keyboard_mouse()
        || crate::settings::menu_open()
        || super::radial::menu_or_paused()
        || super::menuhook::map_active()
        || larp_gpu::pipeline::holding_input()
        || larp_gpu::overlay::boot::active()
        // SAFETY: plain foreground window query.
        || unsafe { wm::GetForegroundWindow() } != hwnd
    {
        return;
    }
    let Some(rect) = client_rect(hwnd) else {
        return;
    };
    let key = (hwnd as usize, (rect.left, rect.top, rect.right, rect.bottom));
    let was_captured = CAPTURED.load(Ordering::Acquire);
    // Only call ClipCursor when entering capture or when the window rect changed,
    // and NEVER call SetCursorPos during raw WM_INPUT look (avoids Wayland stutter).
    if !was_captured || *last_clip != Some(key) {
        // SAFETY: clip cursor within the active title window's client area.
        if unsafe { wm::ClipCursor(&rect) } == 0 {
            return;
        }
        *last_clip = Some(key);
    }
    if !was_captured {
        // Arm the Win32 tick cutoff and bump the capture epoch BEFORE
        // publishing `CAPTURED = true` (all serialized under `CAPTURE_LOCK`)
        // so any thread observing `CAPTURED == true` sees both immediately.
        // SAFETY: plain 32-bit monotonic tick query matching `GetMessageTime()`.
        let now_ms = unsafe { windows_sys::Win32::System::SystemInformation::GetTickCount() };
        CAPTURE_CUTOFF_MS.store(encode_capture_cutoff(now_ms), Ordering::Release);
        clear_motion();
        CAPTURED.store(true, Ordering::Release);
        // SAFETY: asks the window's thread to hide the cursor via WM_SETCURSOR.
        unsafe {
            wm::PostMessageW(
                hwnd,
                wm::WM_SETCURSOR,
                hwnd as usize,
                (wm::HTCLIENT as isize) | ((wm::WM_MOUSEMOVE as isize) << 16),
            );
        }
        tracing::debug!("mouse: captured for native camera look");
    }
}

#[cfg(windows)]
fn release_capture(hwnd: windows_sys::Win32::Foundation::HWND) {
    use windows_sys::Win32::UI::WindowsAndMessaging as wm;

    let mut last_clip = CAPTURE_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    *last_clip = None;
    if CAPTURED.swap(false, Ordering::AcqRel) {
        CAPTURE_CUTOFF_MS.store(0, Ordering::Release);
        clear_motion();
        // SAFETY: unclips cursor and asks window thread to restore cursor via WM_SETCURSOR.
        unsafe {
            wm::ClipCursor(std::ptr::null());
            if !hwnd.is_null() {
                wm::PostMessageW(
                    hwnd,
                    wm::WM_SETCURSOR,
                    hwnd as usize,
                    (wm::HTCLIENT as isize) | ((wm::WM_MOUSEMOVE as isize) << 16),
                );
            }
        }
        tracing::debug!("mouse: released");
    }
}

/// `GET_RAWINPUT_CODE_WPARAM(wparam) == RIM_INPUT` (`0`): accepts only
/// foreground raw input packets and rejects background `RIM_INPUTSINK` (`1`)
/// packets queued while another window held focus.
fn is_foreground_raw_input(wparam: usize) -> bool {
    const RIM_INPUT_CODE: usize = 0;
    (wparam & 0xFF) == RIM_INPUT_CODE
}

#[cfg(windows)]
fn read_raw_mouse_delta(lparam: isize) -> Option<(i32, i32)> {
    use windows_sys::Win32::UI::Input::{
        GetRawInputData, HRAWINPUT, MOUSE_MOVE_ABSOLUTE, RAWINPUT, RAWINPUTHEADER, RAWMOUSE,
        RID_INPUT, RIM_TYPEMOUSE,
    };

    const _: () = assert!(
        size_of::<[u64; 8]>() >= size_of::<RAWINPUT>()
            && align_of::<[u64; 8]>() >= align_of::<RAWINPUT>()
    );
    let mut raw = [0u64; 8];
    let mut size = size_of_val(&raw) as u32;
    // SAFETY: 8-byte aligned stack buffer larger than x64 RAWINPUT (48 bytes).
    let got = unsafe {
        GetRawInputData(
            lparam as HRAWINPUT,
            RID_INPUT,
            raw.as_mut_ptr().cast(),
            &mut size,
            size_of::<RAWINPUTHEADER>() as u32,
        )
    };
    let min_mouse = std::mem::offset_of!(RAWINPUT, data) + size_of::<RAWMOUSE>();
    if got == u32::MAX || (got as usize) < min_mouse {
        return None;
    }
    // SAFETY: `raw` is aligned for `RAWINPUT` and `got >= min_mouse`.
    let input = unsafe { &*(raw.as_ptr() as *const RAWINPUT) };
    if input.header.dwType != RIM_TYPEMOUSE {
        return None;
    }
    // SAFETY: `dwType == RIM_TYPEMOUSE` and `got >= offset_of!(RAWINPUT, data) + size_of::<RAWMOUSE>()`.
    let mouse = unsafe { input.data.mouse };
    if (mouse.usFlags & MOUSE_MOVE_ABSOLUTE as u16) != 0 {
        return None;
    }
    Some((mouse.lLastX, mouse.lLastY))
}

#[cfg(windows)]
unsafe extern "system" fn raw_mouse_wndproc(
    hwnd: windows_sys::Win32::Foundation::HWND,
    msg: u32,
    wparam: usize,
    lparam: isize,
) -> isize {
    use windows_sys::Win32::UI::WindowsAndMessaging::{DefWindowProcW, GetMessageTime, WM_INPUT};

    if msg == WM_INPUT && is_foreground_raw_input(wparam) && CAPTURED.load(Ordering::Acquire) {
        let epoch = RAW_DELTA.epoch();
        // SAFETY: queries the tick timestamp of the current dispatched message.
        let msg_time = unsafe { GetMessageTime() } as u32;
        if super::keyboard_mouse()
            && accept_capture_message_time(&CAPTURE_CUTOFF_MS, msg_time)
            && let Some((dx, dy)) = read_raw_mouse_delta(lparam)
        {
            RAW_DELTA.add_in_epoch(epoch, dx, dy, true);
        }
    }
    // SAFETY: Win32 requires DefWindowProcW on WM_INPUT so the system frees the input buffer.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// Spawns a dedicated `HWND_MESSAGE` thread receiving mouse `WM_INPUT` via
/// `RIDEV_INPUTSINK` when `LARP_MOUSE_RAW_THREAD=1`, falling back cleanly to
/// the title window pump on any error or strict 500 ms startup timeout.
#[cfg(windows)]
fn start_raw_input_thread() -> bool {
    if !raw_thread_enabled() {
        return false;
    }
    static STARTED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    STARTED.get_or_init(|| {
        RAW_THREAD_STATE.store(RAW_THREAD_STARTING, Ordering::Release);
        let (tx, rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);
        let spawned = std::thread::Builder::new()
            .name("larp-raw-mouse".into())
            .spawn(move || {
                use windows_sys::Win32::Foundation::{ERROR_CLASS_ALREADY_EXISTS, GetLastError};
                use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
                use windows_sys::Win32::System::Threading::{
                    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
                };
                use windows_sys::Win32::UI::Input::{
                    RAWINPUTDEVICE, RIDEV_INPUTSINK, RegisterRawInputDevices,
                };
                use windows_sys::Win32::UI::WindowsAndMessaging::{
                    CreateWindowExW, DestroyWindow, DispatchMessageW, GetMessageW, HWND_MESSAGE,
                    MSG, RegisterClassExW, WNDCLASSEXW,
                };

                // SAFETY: raises only this dedicated I/O thread to reduce input jitter under CPU load.
                unsafe {
                    SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
                }
                let class_name: Vec<u16> = "LarpRawMouseInput\0".encode_utf16().collect();
                // SAFETY: null requests the current executable's HMODULE.
                let hinstance = unsafe { GetModuleHandleW(std::ptr::null()) };
                let wc = WNDCLASSEXW {
                    cbSize: size_of::<WNDCLASSEXW>() as u32,
                    style: 0,
                    lpfnWndProc: Some(raw_mouse_wndproc),
                    cbClsExtra: 0,
                    cbWndExtra: 0,
                    hInstance: hinstance,
                    hIcon: std::ptr::null_mut(),
                    hCursor: std::ptr::null_mut(),
                    hbrBackground: std::ptr::null_mut(),
                    lpszMenuName: std::ptr::null(),
                    lpszClassName: class_name.as_ptr(),
                    hIconSm: std::ptr::null_mut(),
                };
                // SAFETY: registers a minimal window class for the hidden message-only window.
                if unsafe { RegisterClassExW(&wc) } == 0 {
                    // SAFETY: plain last-error query after failed Win32 call.
                    let code = unsafe { GetLastError() };
                    if code != ERROR_CLASS_ALREADY_EXISTS {
                        let _ = RAW_THREAD_STATE.compare_exchange(
                            RAW_THREAD_STARTING,
                            RAW_THREAD_IDLE,
                            Ordering::AcqRel,
                            Ordering::Relaxed,
                        );
                        let _ = tx.send(Err(format!("RegisterClassExW failed: error {code}")));
                        return;
                    }
                }
                // SAFETY: creates a hidden message-only window owned by this thread.
                let hwnd = unsafe {
                    CreateWindowExW(
                        0,
                        class_name.as_ptr(),
                        std::ptr::null(),
                        0,
                        0,
                        0,
                        0,
                        0,
                        HWND_MESSAGE,
                        std::ptr::null_mut(),
                        hinstance,
                        std::ptr::null(),
                    )
                };
                if hwnd.is_null() {
                    let err = std::io::Error::last_os_error();
                    let _ = RAW_THREAD_STATE.compare_exchange(
                        RAW_THREAD_STARTING,
                        RAW_THREAD_IDLE,
                        Ordering::AcqRel,
                        Ordering::Relaxed,
                    );
                    let _ = tx.send(Err(format!("CreateWindowExW(HWND_MESSAGE) failed: {err}")));
                    return;
                }
                if RAW_THREAD_STATE.load(Ordering::Acquire) == RAW_THREAD_CANCELLED {
                    // SAFETY: destroys the message-only window owned by this thread.
                    unsafe { DestroyWindow(hwnd) };
                    return;
                }
                let rid = RAWINPUTDEVICE {
                    usUsagePage: 0x01,
                    usUsage: 0x02,
                    dwFlags: RIDEV_INPUTSINK,
                    hwndTarget: hwnd,
                };
                // SAFETY: registers mouse raw input for this thread's message-only window.
                if unsafe { RegisterRawInputDevices(&rid, 1, size_of::<RAWINPUTDEVICE>() as u32) }
                    == 0
                {
                    let err = std::io::Error::last_os_error();
                    // SAFETY: destroys the message-only window owned by this thread.
                    unsafe { DestroyWindow(hwnd) };
                    let _ = RAW_THREAD_STATE.compare_exchange(
                        RAW_THREAD_STARTING,
                        RAW_THREAD_IDLE,
                        Ordering::AcqRel,
                        Ordering::Relaxed,
                    );
                    let _ = tx.send(Err(format!("RegisterRawInputDevices failed: {err}")));
                    return;
                }
                if RAW_THREAD_STATE
                    .compare_exchange(
                        RAW_THREAD_STARTING,
                        RAW_THREAD_ACTIVE,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    )
                    .is_err()
                {
                    // Caller already timed out and fell back; destroy our
                    // target window and force the title window to re-register
                    // on its next foreground message.
                    // SAFETY: destroys the message-only window owned by this thread.
                    unsafe { DestroyWindow(hwnd) };
                    let _reg = RAW_REG_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
                    RAW_WINDOW.store(0, Ordering::Release);
                    return;
                }
                let _ = tx.send(Ok(()));
                let mut msg: MSG = unsafe { std::mem::zeroed() };
                // SAFETY: blocking message loop for this thread's hidden raw-input window.
                while unsafe { GetMessageW(&mut msg, hwnd, 0, 0) } > 0 {
                    unsafe { DispatchMessageW(&msg) };
                }
                // SAFETY: destroys the message-only window owned by this thread on exit.
                unsafe { DestroyWindow(hwnd) };
                let _reg = RAW_REG_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
                RAW_THREAD_STATE.store(RAW_THREAD_IDLE, Ordering::Release);
                RAW_WINDOW.store(0, Ordering::Release);
            });
        match spawned {
            Ok(_) => match rx.recv_timeout(std::time::Duration::from_millis(500)) {
                Ok(Ok(())) => tracing::info!(
                    native_look = enabled(),
                    sensitivity = sensitivity(),
                    invert_y = invert_y(),
                    "mouse: dedicated raw-input thread active (LARP_MOUSE_RAW_THREAD=1)"
                ),
                Ok(Err(why)) => tracing::warn!(
                    why,
                    "mouse: dedicated raw-input thread unavailable; falling back to title window pump"
                ),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    match RAW_THREAD_STATE.compare_exchange(
                        RAW_THREAD_STARTING,
                        RAW_THREAD_CANCELLED,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => tracing::warn!(
                            "mouse: dedicated raw-input thread timed out starting; falling back to title window pump"
                        ),
                        Err(RAW_THREAD_ACTIVE) => tracing::info!(
                            native_look = enabled(),
                            sensitivity = sensitivity(),
                            invert_y = invert_y(),
                            "mouse: dedicated raw-input thread active (LARP_MOUSE_RAW_THREAD=1)"
                        ),
                        Err(_) => {}
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    let _ = RAW_THREAD_STATE.compare_exchange(
                        RAW_THREAD_STARTING,
                        RAW_THREAD_IDLE,
                        Ordering::AcqRel,
                        Ordering::Relaxed,
                    );
                    tracing::warn!(
                        "mouse: dedicated raw-input thread exited before startup; falling back to title window pump"
                    );
                }
            },
            Err(e) => {
                RAW_THREAD_STATE.store(RAW_THREAD_IDLE, Ordering::Release);
                tracing::warn!(
                    error = %e,
                    "mouse: could not spawn raw-input thread; falling back to title window pump"
                );
            }
        }
    });
    raw_thread_active()
}

#[cfg(windows)]
pub fn register_raw_mouse(hwnd: windows_sys::Win32::Foundation::HWND) {
    use windows_sys::Win32::UI::Input::{RAWINPUTDEVICE, RegisterRawInputDevices};

    if hwnd.is_null() {
        return;
    }
    let this = hwnd as usize;
    if RAW_WINDOW.load(Ordering::Acquire) == this {
        return;
    }
    let _ = start_raw_input_thread();
    let _reg = RAW_REG_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    if RAW_WINDOW.load(Ordering::Acquire) == this {
        return;
    }
    if raw_thread_active() {
        RAW_WINDOW.store(this, Ordering::Release);
        return;
    }
    let rid = RAWINPUTDEVICE {
        usUsagePage: 0x01,
        usUsage: 0x02,
        dwFlags: 0,
        hwndTarget: hwnd,
    };
    // SAFETY: one valid RAWINPUTDEVICE naming a window of this process, on its thread.
    let ok = unsafe { RegisterRawInputDevices(&rid, 1, size_of::<RAWINPUTDEVICE>() as u32) };
    if ok == 0 {
        tracing::warn!(
            error = %std::io::Error::last_os_error(),
            "mouse: RegisterRawInputDevices failed"
        );
    } else {
        RAW_WINDOW.store(this, Ordering::Release);
        tracing::info!(
            native_look = enabled(),
            sensitivity = sensitivity(),
            invert_y = invert_y(),
            "mouse: Raw Input registered"
        );
    }
}

/// A mouse press or wheel notch for the prompts' choice of icons; none
/// while the F10 menu takes input or the title's keyboard and mouse are off.
#[cfg(windows)]
fn note_action() {
    if super::keyboard_mouse() && !crate::settings::menu_suppressed() {
        super::arbiter::note_mouse_action();
    }
}

#[cfg(windows)]
pub fn handle_window_message(
    hwnd: windows_sys::Win32::Foundation::HWND,
    message: u32,
    wparam: usize,
    lparam: isize,
) -> Option<isize> {
    use super::menumouse::UiMode;
    use windows_sys::Win32::UI::WindowsAndMessaging as wm;

    if hwnd.is_null() {
        return None;
    }
    let this = hwnd as usize;
    if message == wm::WM_NCDESTROY {
        if RAW_WINDOW
            .compare_exchange(this, 0, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            clear_all();
            super::menumouse::reset();
            release_capture(hwnd);
        }
        return None;
    }

    // Lazily register raw mouse input on whichever process window currently holds focus.
    // SAFETY: plain foreground window query on the window thread.
    if unsafe { wm::GetForegroundWindow() } == hwnd && RAW_WINDOW.load(Ordering::Acquire) != this {
        register_raw_mouse(hwnd);
    }

    // Always consume WM_INPUT when captured before routing UI messages.
    // When the dedicated raw-input thread owns mouse WM_INPUT, ignore any
    // stray WM_INPUT on the title window so counts are never double-added.
    if message == wm::WM_INPUT {
        if raw_thread_active()
            || !is_foreground_raw_input(wparam)
            || !CAPTURED.load(Ordering::Acquire)
            || !super::keyboard_mouse()
        {
            return None;
        }
        let epoch = RAW_DELTA.epoch();
        // SAFETY: queries the tick timestamp of the current dispatched message.
        let msg_time = unsafe { wm::GetMessageTime() } as u32;
        if !accept_capture_message_time(&CAPTURE_CUTOFF_MS, msg_time) {
            return None;
        }
        if let Some((dx, dy)) = read_raw_mouse_delta(lparam) {
            RAW_DELTA.add_in_epoch(epoch, dx, dy, true);
        }
        return None;
    }

    // On the title's menus and map: show the system cursor and let `menumouse` drive it.
    let ui = super::menuhook::ui_mode();
    if ui != UiMode::None {
        match message {
            wm::WM_SETCURSOR if (lparam & 0xFFFF) as u32 == wm::HTCLIENT => {
                // SAFETY: system arrow cursor on the window thread.
                unsafe { wm::SetCursor(wm::LoadCursorW(std::ptr::null_mut(), wm::IDC_ARROW)) };
                return Some(1);
            }
            wm::WM_KILLFOCUS => {
                clear_all();
                super::menumouse::reset();
                release_capture(hwnd);
            }
            wm::WM_ACTIVATEAPP if wparam == 0 => {
                clear_all();
                super::menumouse::reset();
                release_capture(hwnd);
            }
            wm::WM_KEYDOWN | wm::WM_SYSKEYDOWN if wparam == 0x79 => {
                release_capture(hwnd);
            }
            _ => {
                super::menumouse::window_message(ui, hwnd, message, wparam, lparam);
            }
        }
        return None;
    }

    // With the title's keyboard and mouse off, a press or the wheel goes
    // only to the F10 menu while it is open; releases still clear.
    let take = super::keyboard_mouse() || crate::settings::menu_open();
    match message {
        wm::WM_KILLFOCUS => {
            clear_all();
            super::menumouse::reset();
            release_capture(hwnd);
            None
        }
        wm::WM_ACTIVATEAPP if wparam == 0 => {
            clear_all();
            super::menumouse::reset();
            release_capture(hwnd);
            None
        }
        wm::WM_ACTIVATE if (wparam & 0xFFFF) == 0 => {
            clear_all();
            super::menumouse::reset();
            release_capture(hwnd);
            None
        }
        wm::WM_SETCURSOR
            if (CAPTURED.load(Ordering::Acquire)
                // SAFETY: plain foreground window query on the window thread.
                || (!super::keyboard_mouse() && unsafe { wm::GetForegroundWindow() } == hwnd))
                && (lparam & 0xFFFF) as u32 == wm::HTCLIENT =>
        {
            // SAFETY: called on the window's own thread.
            unsafe { wm::SetCursor(std::ptr::null_mut()) };
            Some(1)
        }
        wm::WM_LBUTTONDOWN | wm::WM_LBUTTONDBLCLK if take => {
            note_action();
            button_down(MB_LEFT);
            None
        }
        wm::WM_LBUTTONUP => {
            BUTTONS.fetch_and(!MB_LEFT, Ordering::Relaxed);
            None
        }
        wm::WM_RBUTTONDOWN | wm::WM_RBUTTONDBLCLK if take => {
            note_action();
            button_down(MB_RIGHT);
            None
        }
        wm::WM_RBUTTONUP => {
            BUTTONS.fetch_and(!MB_RIGHT, Ordering::Relaxed);
            None
        }
        wm::WM_MBUTTONDOWN | wm::WM_MBUTTONDBLCLK if take => {
            note_action();
            button_down(MB_MIDDLE);
            None
        }
        wm::WM_MBUTTONUP => {
            BUTTONS.fetch_and(!MB_MIDDLE, Ordering::Relaxed);
            None
        }
        wm::WM_XBUTTONDOWN | wm::WM_XBUTTONUP => {
            let up = message == wm::WM_XBUTTONUP;
            let button = match (wparam >> 16) as u16 {
                1 => MB_X1,
                2 => MB_X2,
                _ => return None,
            };
            if up {
                BUTTONS.fetch_and(!button, Ordering::Relaxed);
            } else if take {
                note_action();
                button_down(button);
            }
            None
        }
        wm::WM_MOUSEWHEEL if take => {
            let delta = ((wparam >> 16) as u16) as i16;
            if delta != 0 {
                note_action();
            }
            wheel_scroll(i32::from(delta));
            None
        }
        wm::WM_KEYDOWN | wm::WM_SYSKEYDOWN if wparam == 0x79 => {
            release_capture(hwnd);
            None
        }
        _ => None,
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// Held by tests that touch the mouse state (`set_input_method` clears it).
    pub(in crate::modules::gameinput) static TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn camera_delta_is_linear_in_mouse_counts() {
        let (h1, p1) = camera_delta(10, -4, 0.0015, 1.0, 1.0, false);
        let (h2, p2) = camera_delta(20, -8, 0.0015, 1.0, 1.0, false);
        assert!((h2 - 2.0 * h1).abs() < 1e-6);
        assert!((p2 - 2.0 * p1).abs() < 1e-6);
        assert!(h1 < 0.0);
        assert!(p1 > 0.0);
    }

    #[test]
    fn raw_delta_packs_negative_and_saturates_indivisibly() {
        let _arbiter_guard = super::super::arbiter::TEST_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let _aim_guard = super::super::aim::TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let d = RawDelta::new();
        assert_eq!(d.load(), (0, 0));
        d.add(-12, 34);
        d.add(5, -40);
        assert_eq!(d.load(), (-7, -6));
        assert_eq!(d.take(), (-7, -6));
        assert_eq!(d.load(), (0, 0));
        d.add(i32::MAX, i32::MIN);
        d.add(10, -10);
        let (dx, dy) = d.take();
        assert_eq!((dx, dy), (i32::MAX, i32::MIN));
        // Downstream magnitude checks must never overflow on `i32::MIN`.
        super::super::arbiter::note_mouse_motion(i32::MIN, i32::MIN);
        super::super::aim::note_mouse_look(i32::MIN, i32::MIN);
    }

    #[test]
    fn raw_delta_drops_delayed_delivery_across_capture_transition() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        CAPTURED.store(true, Ordering::Release);
        clear_motion();

        // Worker snapshots epoch while captured before reading a packet.
        let pre_release_epoch = RAW_DELTA.epoch();
        // Simulate focus loss (release) followed by recapture.
        CAPTURED.store(false, Ordering::Release);
        clear_motion();
        CAPTURED.store(true, Ordering::Release);
        clear_motion();

        // Delayed pre-release packet must be rejected even though capture is active again.
        assert!(!RAW_DELTA.add_in_epoch(pre_release_epoch, 50, -30, true));
        assert_eq!(RAW_DELTA.load(), (0, 0));

        // Fresh packet captured in the new epoch commits cleanly.
        let post_recapture_epoch = RAW_DELTA.epoch();
        assert!(RAW_DELTA.add_in_epoch(post_recapture_epoch, 7, -4, true));
        assert_eq!(RAW_DELTA.take(), (7, -4));

        // Background `RIM_INPUTSINK` packets are rejected.
        assert!(is_foreground_raw_input(0));
        assert!(is_foreground_raw_input(0x1234_0000));
        assert!(!is_foreground_raw_input(1));
        assert!(!is_foreground_raw_input(0x1234_0001));

        // Queued foreground packets whose Win32 message timestamp predates
        // recapture (e.g. from while the F10 menu held focus) are rejected
        // even when dispatched after recapture under the new epoch.
        let cutoff = AtomicU64::new(encode_capture_cutoff(10_000));
        assert!(!accept_capture_message_time(&cutoff, 9_999));
        assert!(!accept_capture_message_time(&cutoff, 9_500));
        assert!(accept_capture_message_time(&cutoff, 10_000));
        assert!(accept_capture_message_time(&cutoff, 10_025));

        // 32-bit tick wraparound around u32::MAX.
        let wrap_cutoff = AtomicU64::new(encode_capture_cutoff(4));
        assert!(!accept_capture_message_time(&wrap_cutoff, u32::MAX - 3));
        assert!(accept_capture_message_time(&wrap_cutoff, 4));
        assert!(accept_capture_message_time(&wrap_cutoff, 20));

        // After 60 seconds, the cutoff disarms so multi-week capture never wraps negative.
        assert!(accept_capture_message_time(&cutoff, 70_000));
        assert_eq!(cutoff.load(Ordering::Acquire), 0);
        assert!(accept_capture_message_time(&cutoff, 10_000u32.wrapping_add(0x9000_0000)));

        CAPTURED.store(false, Ordering::Release);
        clear_motion();
    }

    #[test]
    fn raw_thread_flag_defaults_off_and_parses_opt_in() {
        assert!(!raw_thread_enabled_from(None));
        assert!(!raw_thread_enabled_from(Some("")));
        assert!(!raw_thread_enabled_from(Some("0")));
        assert!(!raw_thread_enabled_from(Some("off")));
        assert!(!raw_thread_enabled_from(Some("false")));
        assert!(raw_thread_enabled_from(Some("1")));
        assert!(raw_thread_enabled_from(Some(" ON ")));
        assert!(raw_thread_enabled_from(Some("true")));
        assert!(raw_thread_enabled_from(Some("Yes")));
    }

    #[test]
    fn clear_motion_preserves_buttons_and_wheel() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        clear_all();
        BUTTONS.store(MB_LEFT, Ordering::Relaxed);
        wheel().scroll(120);
        RAW_DELTA.add(25, -13);
        clear_motion();
        assert_eq!(RAW_DELTA.load(), (0, 0));
        assert_eq!(BUTTONS.load(Ordering::Relaxed), MB_LEFT);
        assert!(wheel_key().is_some());
        clear_all();
        assert_eq!(BUTTONS.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn a_click_down_and_up_before_a_poll_shows_down_to_it_once() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        clear_all();
        CAPTURED.store(true, Ordering::Relaxed);
        // Down and up both before a poll (a burst after a stall).
        button_down(MB_LEFT);
        BUTTONS.fetch_and(!MB_LEFT, Ordering::Relaxed);
        begin_poll();
        assert!(button(1));
        assert!(button(1), "every binding of the poll sees it");
        begin_poll();
        assert!(!button(1));
        // One the menu took away (focus loss) shows to no poll.
        button_down(MB_RIGHT);
        clear_all();
        begin_poll();
        assert!(!button(2));
        CAPTURED.store(false, Ordering::Relaxed);
        clear_all();
    }

    #[test]
    fn frame_delta_shares_across_blended_blocks_and_drops_stale_counts() {
        let _arbiter_guard = super::super::arbiter::TEST_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let _aim_guard = super::super::aim::TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let _guard = TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        CAPTURED.store(true, Ordering::Relaxed);
        LAST_LOOK_US.store(0, Ordering::Relaxed);
        clear_all();
        RAW_DELTA.add(12, -7);
        // First camera block consumes the delta.
        assert_eq!(take_frame_delta_at(10_000, 0x1000), (12, -7));
        // A second distinct blended block within 1.5 ms shares the same delta.
        assert_eq!(take_frame_delta_at(10_500, 0x2000), (12, -7));
        // The same block called again drains only newly arrived counts (never double-applies old ones).
        RAW_DELTA.add(3, 0);
        assert_eq!(take_frame_delta_at(11_000, 0x1000), (3, 0));
        // Counts older than STALE_US (returning from map/cutscene) are dropped.
        RAW_DELTA.add(99, 0);
        assert_eq!(take_frame_delta_at(11_000 + STALE_US + 50, 0x1000), (0, 0));
        CAPTURED.store(false, Ordering::Relaxed);
        LAST_LOOK_US.store(0, Ordering::Relaxed);
        clear_all();
    }
}
