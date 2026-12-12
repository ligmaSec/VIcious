//! Native Sony PlayStation controller (PS5 DualSense & PS4 DualShock 4) direct-HID
//! input and output stack over Wine's `Z:\dev\hidrawN`.
//!
//! Supported Sony VID `0x054C` controllers:
//! - DualSense (`0x0CE6`) & DualSense Edge (`0x0DF2`): USB (`0x01` in / `0x02` out)
//!   and Bluetooth (`0x01` & `0x31` in / `0x31` out + IEEE CRC-32). Full input, rumble,
//!   RGB light bar, L2/R2 adaptive triggers, and coordination with 4-ch USB audio haptics.
//! - DualShock 4 v1 (`0x05C4`), v2 (`0x09CC`), and Sony USB Wireless Adapter (`0x0BA0`):
//!   USB (`0x01` in / `0x05` out) and Bluetooth (`0x01` & `0x11` in / `0x11` out + IEEE CRC-32).
//!   Full input, rumble, and RGB light bar (adaptive triggers and 4-ch USB haptics are
//!   DualSense-only). Unpaired `0x0BA0` adapter idle reports are filtered out so other
//!   controllers keep working through SDL/XInput fallback.
//!
//! Environment switches (`LARP_*`, falling back to `VICTORY_*`):
//! - `LARP_SONY_PAD=0`: disable native direct-HID Sony controller handling (use SDL/XInput).
//! - `LARP_DUALSENSE_RUMBLE=0`: disable HID motor rumble (keeps pure 4-ch USB audio haptics
//!   on DualSense; disables motor rumble on DualShock 4 as well).
//! - `LARP_RUMBLE_GAIN`: motor level multiplier, 0.5 to 8 (default 1; VIctory-xmem's
//!   `VICTORY_RUMBLE_GAIN` defaults to 2).
//! - `LARP_SUBWOOFER=0` (off switch), `LARP_SUBWOOFER_GAIN`,
//!   `LARP_SUBWOOFER_CUTOFF`: the bass route of [`crate::bt_audio`], Bluetooth
//!   only and on unless switched off.
//!
//! Once [`crate::haptics`] has the controller-speaker path in place
//! (`LARP_SPEAKER`), every output report to a DualSense also carries the audio
//! routing that unmutes its internal speaker, so no later light bar or trigger
//! report can leave the speaker muted. Over USB that speaker and the actuator
//! coils are played from a 4-channel audio endpoint; over Bluetooth, which has
//! no such endpoint, [`crate::bt_audio`] writes them into HID reports.

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Condvar, LazyLock, Mutex, Once};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING, ReadFile, WriteFile,
};

const SONY_VID: u16 = 0x054C;

/// GameInput button bits (matches `larp-hle::modules::gameinput`).
pub const BTN_MENU: u32 = 0x1;
pub const BTN_VIEW: u32 = 0x2;
pub const BTN_A: u32 = 0x4;
pub const BTN_B: u32 = 0x8;
pub const BTN_X: u32 = 0x10;
pub const BTN_Y: u32 = 0x20;
pub const BTN_UP: u32 = 0x40;
pub const BTN_DOWN: u32 = 0x80;
pub const BTN_LEFT: u32 = 0x100;
pub const BTN_RIGHT: u32 = 0x200;
pub const BTN_LEFT_SHOULDER: u32 = 0x400;
pub const BTN_RIGHT_SHOULDER: u32 = 0x800;
pub const BTN_LEFT_STICK: u32 = 0x1000;
pub const BTN_RIGHT_STICK: u32 = 0x2000;

pub const LIGHT_BAR_DEFAULT: [u8; 3] = [0, 0, 64];

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u32)]
pub enum PadKind {
    DualSense = 1,
    DualShock4 = 2,
}

impl PadKind {
    pub fn from_vid_pid(vid: u16, pid: u16) -> Option<Self> {
        if vid != SONY_VID {
            return None;
        }
        match pid {
            0x0CE6 | 0x0DF2 => Some(Self::DualSense),
            0x05C4 | 0x09CC | 0x0BA0 => Some(Self::DualShock4),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::DualSense => "DualSense",
            Self::DualShock4 => "DualShock 4",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct HidPadState {
    pub buttons: u32,
    pub left_trigger: f32,
    pub right_trigger: f32,
    pub left_x: f32,
    pub left_y: f32,
    pub right_x: f32,
    pub right_y: f32,
    pub packet: u32,
}

/// Adaptive trigger effect (DualSense only).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trigger {
    Off,
    Feedback { position: u8, strength: u8 },
    Weapon { start: u8, end: u8, strength: u8 },
    Vibration { position: u8, amplitude: u8, frequency: u8 },
    MultiFeedback([u8; 10]),
    Slope { start: u8, end: u8, start_strength: u8, end_strength: u8 },
    MultiVibration { frequency: u8, amplitudes: [u8; 10] },
}

impl Trigger {
    /// Whether `scePadSetTriggerEffect` takes these parameters: positions
    /// 0–9 (weapon start 2–7, end after start up to 8; slope start 0–8, end
    /// after start up to 9), strengths and amplitudes 0–8 (slope strengths
    /// 1–8), as the pad API checks them. The PS5 build hands the title's
    /// bytes to it unchecked, so a value out of range there fails the call
    /// instead of being clamped.
    pub fn in_range(&self) -> bool {
        match *self {
            Trigger::Off => true,
            Trigger::Feedback { position, strength } => position <= 9 && strength <= 8,
            Trigger::Weapon { start, end, strength } => {
                (2..=7).contains(&start) && end > start && end <= 8 && strength <= 8
            }
            Trigger::Vibration { position, amplitude, .. } => position <= 9 && amplitude <= 8,
            Trigger::MultiFeedback(zones) => zones.iter().all(|&s| s <= 8),
            Trigger::Slope { start, end, start_strength, end_strength } => {
                start <= 8
                    && end > start
                    && end <= 9
                    && (1..=8).contains(&start_strength)
                    && (1..=8).contains(&end_strength)
            }
            Trigger::MultiVibration { amplitudes, .. } => amplitudes.iter().all(|&a| a <= 8),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Output {
    pub triggers: [Option<Trigger>; 2],
    pub light_bar: Option<[u8; 3]>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DeviceIdentity {
    path: String,
    kind: PadKind,
    pid: u16,
    bluetooth: bool,
}

struct InputSnapshot {
    state: HidPadState,
    last_seen: Option<Instant>,
    connected: bool,
}

impl Default for InputSnapshot {
    fn default() -> Self {
        Self {
            state: HidPadState::default(),
            last_seen: None,
            connected: false,
        }
    }
}

struct SharedOut {
    wanted: Output,
    asked: u64,
    active: Option<DeviceIdentity>,
    last: Option<DeviceIdentity>,
    generation: u64,
    stopping: bool,
    writer_exited: bool,
    writer_acked: bool,
}

impl Default for SharedOut {
    fn default() -> Self {
        Self {
            wanted: Output {
                triggers: [None, None],
                light_bar: Some(LIGHT_BAR_DEFAULT),
            },
            asked: 1,
            active: None,
            last: None,
            generation: 0,
            stopping: false,
            writer_exited: false,
            writer_acked: false,
        }
    }
}

static INPUT: LazyLock<Mutex<InputSnapshot>> = LazyLock::new(Mutex::default);
static OUT: LazyLock<(Mutex<SharedOut>, Condvar)> = LazyLock::new(|| (Mutex::default(), Condvar::new()));
static RUMBLE: AtomicU32 = AtomicU32::new(0);
static ACTIVE_KIND: AtomicU32 = AtomicU32::new(0);
static HAPTICS_ACTIVE: AtomicBool = AtomicBool::new(false);
static FEEDBACK: AtomicBool = AtomicBool::new(true);
static SPEAKER_ROUTING: AtomicBool = AtomicBool::new(false);
static STOPPING: AtomicBool = AtomicBool::new(false);
static SHUTDOWN_RAN: AtomicBool = AtomicBool::new(false);
static STARTED: Once = Once::new();
static PAD_GEN: AtomicU64 = AtomicU64::new(0);
/// What the writer thread last put in a report, for the pad generation it
/// wrote to: the output after the feedback switch, and the motor levels after
/// the hold. The writer holds this lock while it writes, and so does
/// [`with_dualsense_state_block`], so the two writers' reports go out in the
/// order their state was taken.
static SENT: Mutex<Option<(u64, Output, u8, u8)>> = Mutex::new(None);

fn running_under_wine() -> bool {
    static WINE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *WINE.get_or_init(|| {
        use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
        // SAFETY: plain lookups in ntdll and kernel32, both always loaded.
        unsafe {
            let ntdll = GetModuleHandleA(c"ntdll.dll".as_ptr().cast());
            let kernel32 = GetModuleHandleA(c"kernel32.dll".as_ptr().cast());
            let version_export =
                !ntdll.is_null() && GetProcAddress(ntdll, c"wine_get_version".as_ptr().cast()).is_some();
            let path_export = !kernel32.is_null()
                && (GetProcAddress(kernel32, c"wine_get_unix_file_name".as_ptr().cast()).is_some()
                    || GetProcAddress(kernel32, c"wine_get_dos_file_name".as_ptr().cast()).is_some());
            larp_core::wine::is_wine(version_export, path_export)
        }
    })
}

pub(crate) fn env_var(suffix: &str) -> Option<String> {
    std::env::var(format!("LARP_{suffix}"))
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| {
            std::env::var(format!("VICTORY_{suffix}"))
                .ok()
                .filter(|v| !v.trim().is_empty())
        })
}

pub fn enabled() -> bool {
    static ON: LazyLock<bool> = LazyLock::new(|| match env_var("SONY_PAD") {
        Some(v) => v.trim() != "0",
        None => running_under_wine(),
    });
    *ON
}

fn rumble_enabled() -> bool {
    static ON: LazyLock<bool> = LazyLock::new(|| {
        env_var("DUALSENSE_RUMBLE").is_none_or(|v| v.trim() != "0")
    });
    *ON
}

/// `LARP_RUMBLE_GAIN`: motor level multiplier (default 1, 0.5 to 8).
fn rumble_gain() -> f32 {
    static GAIN: LazyLock<f32> = LazyLock::new(|| parse_rumble_gain(env_var("RUMBLE_GAIN").as_deref()));
    *GAIN
}

/// A number out of range takes the nearest end of it (so `0` is 0.5, not the
/// default); anything that is not a number is the default.
fn parse_rumble_gain(text: Option<&str>) -> f32 {
    text.and_then(|v| v.trim().parse::<f32>().ok())
        .filter(|v| !v.is_nan())
        .unwrap_or(1.0)
        .clamp(0.5, 8.0)
}

/// `LARP_DS_RUMBLE_HOLD_MS` (0..500, default 100): a motor level that rises is
/// held at least this long before it may fall. The title's short shakes (a
/// popped tyre's is 35 ms) otherwise reach the pad as one report, too short
/// for its motors to spin up. Steady rumble is not changed.
fn rumble_hold() -> Duration {
    static HOLD: LazyLock<Duration> = LazyLock::new(|| {
        let ms = env_var("DS_RUMBLE_HOLD_MS")
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(100)
            .min(500);
        Duration::from_millis(ms)
    });
    *HOLD
}

/// `LARP_DS_RUMBLE_POWER` (0..7, unset = not sent): the motor power the PS5
/// sets from Vibration Intensity. Each step takes 12.5% off (0 = full).
fn rumble_power() -> Option<u8> {
    static POWER: LazyLock<Option<u8>> =
        LazyLock::new(|| env_var("DS_RUMBLE_POWER").and_then(|v| v.trim().parse::<u8>().ok()).map(|v| v.min(7)));
    *POWER
}

/// One motor's level after the hold. `held` is the level being held and until
/// when. A rise is held for `hold`; a fall waits until that has passed. A
/// level that stays the same does not restart the hold.
fn hold_level(held: &mut (u8, Option<Instant>), level: u8, now: Instant, hold: Duration) -> u8 {
    if hold.is_zero() {
        return level;
    }
    if level > held.0 {
        *held = (level, Some(now + hold));
        return level;
    }
    if level == held.0 {
        return level;
    }
    match held.1 {
        Some(until) if now < until => held.0,
        _ => {
            *held = (level, None);
            level
        }
    }
}

/// Sets the report's motor-power field when `reduction` is given: flag 1 bit 6
/// and the high half of byte 36, as the PS5 does (triggers keep full power).
fn apply_power(c: &mut [u8; 47], reduction: Option<u8>) {
    if let Some(reduction) = reduction {
        c[1] |= 0x40;
        c[36] = reduction << 4;
    }
}

/// A motor level scaled by [`rumble_gain`].
fn scaled(level: u8, gain: f32) -> u8 {
    (f32::from(level) * gain).round().clamp(0.0, 255.0) as u8
}

pub fn active_kind() -> Option<PadKind> {
    match ACTIVE_KIND.load(Ordering::Relaxed) {
        1 => Some(PadKind::DualSense),
        2 => Some(PadKind::DualShock4),
        _ => None,
    }
}

/// Whether a DualSense is attached over USB. Only a USB DualSense exposes the
/// 4-channel audio endpoint the controller-speaker path plays on; Bluetooth
/// carries no such endpoint, and its audio goes out over HID reports instead
/// (see [`crate::bt_audio`]).
pub fn dualsense_usb_present() -> bool {
    enabled()
        && find_sony_pads()
            .iter()
            .any(|dev| dev.kind == PadKind::DualSense && !dev.bluetooth)
}

/// Whether the title's feedback reaches the pad: rumble, trigger effects
/// and haptics audio ([`crate::haptics`]). Off while the title takes no
/// controllers (`larp_hle`'s input method `mouse and keyboard`): rumble
/// stops and the triggers are let go. The light bar and the speaker stay.
pub fn set_feedback(on: bool) {
    if FEEDBACK.swap(on, Ordering::Relaxed) != on {
        refresh_output();
    }
}

pub fn feedback() -> bool {
    FEEDBACK.load(Ordering::Relaxed)
}

/// `out` as it reaches the pad: with feedback off both triggers are let go.
fn with_feedback(out: Output, feedback: bool) -> Output {
    if feedback {
        out
    } else {
        Output {
            triggers: [Some(Trigger::Off), Some(Trigger::Off)],
            ..out
        }
    }
}

/// Whether any attached DualSense can be given the controller-speaker and
/// actuator audio at all: over USB through its audio endpoint, over Bluetooth
/// through its HID audio reports. Either one keeps route 6 off the TV.
pub fn dualsense_audio_present() -> bool {
    enabled()
        && find_sony_pads()
            .iter()
            .any(|dev| dev.kind == PadKind::DualSense)
}

/// The hidraw node of the DualSense attached over Bluetooth, whose audio has to
/// be written into reports rather than into an audio endpoint. The pad the
/// writer thread drives when it has one: audio and effects belong to one pad.
pub(crate) fn bt_audio_path() -> Option<String> {
    if !enabled() {
        return None;
    }
    let active = OUT
        .0
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .active
        .clone();
    if let Some(dev) = active {
        return (dev.kind == PadKind::DualSense && dev.bluetooth).then_some(dev.path);
    }
    find_sony_pads()
        .into_iter()
        .find(|dev| dev.kind == PadKind::DualSense && dev.bluetooth)
        .map(|dev| dev.path)
}

/// The pad generation, which changes whenever the active pad's node is reopened.
/// A pump that writes reports of its own uses it to notice a reconnect.
pub(crate) fn pad_generation() -> u64 {
    PAD_GEN.load(Ordering::Relaxed)
}

pub fn set_haptics_active(active: bool) {
    HAPTICS_ACTIVE.store(active, Ordering::Relaxed);
}

/// Adds (or drops) the speaker audio routing on the DualSense's USB reports,
/// and sends it now.
pub(crate) fn set_speaker_routing(on: bool) {
    SPEAKER_ROUTING.store(on, Ordering::Relaxed);
    refresh_output();
}

/// Writes the current output report again, routing included.
pub(crate) fn refresh_output() {
    if !enabled() || STOPPING.load(Ordering::Relaxed) {
        return;
    }
    let (lock, cv) = &*OUT;
    let mut s = lock.lock().unwrap_or_else(|e| e.into_inner());
    s.asked = s.asked.wrapping_add(1);
    cv.notify_one();
}

pub fn is_stopping() -> bool {
    STOPPING.load(Ordering::Relaxed)
}

pub fn start() {
    if !enabled() {
        return;
    }
    STARTED.call_once(|| {
        let _ = std::thread::Builder::new()
            .name("sony-pad: reader".into())
            .spawn(reader_thread);
        let _ = std::thread::Builder::new()
            .name("sony-pad: writer".into())
            .spawn(writer_thread);
    });
}

/// Returns the current direct-HID state for slot 0 if a DualSense or DualShock 4
/// has delivered a fresh input report within the last 3 seconds.
pub fn read_state() -> Option<HidPadState> {
    if !enabled() {
        return None;
    }
    start();
    let snap = INPUT.lock().unwrap_or_else(|e| e.into_inner());
    if !snap.connected {
        return None;
    }
    let last = snap.last_seen?;
    if last.elapsed() < Duration::from_secs(3) {
        Some(snap.state)
    } else {
        None
    }
}

/// The kind of Sony controller connected now, if any: the one the reader has
/// open, else the first one listed under Wine's `Z:\sys\class\hidraw`. It
/// reads only `uevent` files, so it needs no hidraw permissions and works with
/// `LARP_SONY_PAD=0`. Always `None` on native Windows.
pub fn connected_kind() -> Option<PadKind> {
    active_kind().or_else(|| find_sony_pads().first().map(|dev| dev.kind))
}

/// The state of the DualSense slot 0 is read from, or `None` when slot 0 is
/// served by anything else. This is [`read_state`]'s test (a report within
/// the last 3 seconds), the one `gameinput`'s Sony source routes slot 0 by:
/// a DualSense that is open but has gone quiet does not count, as
/// [`active_kind`] alone would have it.
pub fn live_dualsense() -> Option<HidPadState> {
    if active_kind() != Some(PadKind::DualSense) {
        return None;
    }
    read_state()
}

pub fn set_rumble(low: u8, high: u8) {
    if !enabled() {
        return;
    }
    let gain = rumble_gain();
    let (low, high) = if rumble_enabled() { (scaled(low, gain), scaled(high, gain)) } else { (0, 0) };
    let packed = (u32::from(low) << 8) | u32::from(high);
    if RUMBLE.swap(packed, Ordering::Relaxed) != packed {
        let (lock, cv) = &*OUT;
        let mut s = lock.lock().unwrap_or_else(|e| e.into_inner());
        s.asked = s.asked.wrapping_add(1);
        cv.notify_one();
    }
}

pub fn show(out: Output) {
    if !enabled() || STOPPING.load(Ordering::Relaxed) {
        return;
    }
    start();
    let (lock, cv) = &*OUT;
    let mut s = lock.lock().unwrap_or_else(|e| e.into_inner());
    if s.wanted != out {
        s.wanted = out;
        s.asked = s.asked.wrapping_add(1);
        cv.notify_one();
    }
}

/// Resets light bar, triggers, and rumble cleanly when the title exits.
pub fn shutdown() {
    if !enabled() || SHUTDOWN_RAN.swap(true, Ordering::AcqRel) {
        return;
    }
    STOPPING.store(true, Ordering::Relaxed);
    RUMBLE.store(0, Ordering::Relaxed);
    let (allow_fallback, last) = {
        let (lock, cv) = &*OUT;
        let mut s = lock.lock().unwrap_or_else(|e| e.into_inner());
        s.wanted = Output {
            triggers: [Some(Trigger::Off), Some(Trigger::Off)],
            light_bar: Some(LIGHT_BAR_DEFAULT),
        };
        s.asked = s.asked.wrapping_add(1);
        s.stopping = true;
        cv.notify_all();
        if STARTED.is_completed() && !s.writer_exited {
            let deadline = Instant::now() + Duration::from_millis(250);
            while !s.writer_exited {
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    break;
                };
                let (guard, timeout) = cv
                    .wait_timeout(s, rem)
                    .unwrap_or_else(|e| e.into_inner());
                s = guard;
                if timeout.timed_out() {
                    break;
                }
            }
        }
        // Only open a fallback write handle if the writer thread never ran or
        // has already exited without having held a handle (never concurrently).
        let allow_fallback = !STARTED.is_completed() || (s.writer_exited && !s.writer_acked);
        (allow_fallback, s.last.clone())
    };
    if allow_fallback
        && let Some(dev) = last
        && verify_hidraw_identity(&dev)
        && let Some(h) = open_hidraw(&dev.path, true)
    {
        let reset = Output {
            triggers: [Some(Trigger::Off), Some(Trigger::Off)],
            light_bar: Some(LIGHT_BAR_DEFAULT),
        };
        let mut seq = 0u8;
        let _ = write_hid_report(h, dev.kind, dev.bluetooth, &reset, 0, 0, true, false, false, &mut seq);
        // SAFETY: valid handle returned by `open_hidraw`.
        unsafe { CloseHandle(h) };
    }
}

// ---- Protocol encoders & decoders ----

fn encode_zones(mode: u8, strengths: &[u8; 10]) -> [u8; 11] {
    let mut out = [0u8; 11];
    let mut active = 0u16;
    let mut force = 0u32;
    for (i, &raw) in strengths.iter().enumerate() {
        if raw > 0 {
            let s = raw.min(8);
            active |= 1u16 << i;
            force |= u32::from((s - 1) & 7) << (3 * i);
        }
    }
    if active == 0 {
        out[0] = 0x05;
        return out;
    }
    out[0] = mode;
    out[1..3].copy_from_slice(&active.to_le_bytes());
    out[3..7].copy_from_slice(&force.to_le_bytes());
    out
}

fn encode_trigger(t: Trigger) -> [u8; 11] {
    let mut out = [0u8; 11];
    match t {
        Trigger::Off => out[0] = 0x05,
        Trigger::Feedback { position, strength } => {
            let mut s = [0u8; 10];
            let pos = usize::from(position.min(9));
            for slot in &mut s[pos..] {
                *slot = strength;
            }
            return encode_zones(0x21, &s);
        }
        Trigger::Weapon { start, end, strength } => {
            let start = start.clamp(2, 7);
            let end = end.clamp(start + 1, 8);
            if strength == 0 {
                out[0] = 0x05;
            } else {
                let s = strength.min(8);
                let mask = (1u16 << start) | (1u16 << end);
                out[0] = 0x25;
                out[1..3].copy_from_slice(&mask.to_le_bytes());
                out[3] = (s - 1) & 7;
            }
        }
        Trigger::Vibration { position, amplitude, frequency } => {
            if frequency == 0 {
                out[0] = 0x05;
            } else {
                let mut s = [0u8; 10];
                let pos = usize::from(position.min(9));
                for slot in &mut s[pos..] {
                    *slot = amplitude;
                }
                out = encode_zones(0x26, &s);
                if out[0] == 0x26 {
                    out[9] = frequency;
                }
            }
        }
        Trigger::MultiFeedback(zones) => return encode_zones(0x21, &zones),
        Trigger::Slope { start, end, start_strength, end_strength } => {
            let start = start.min(8);
            let end = end.clamp(start + 1, 9);
            let slope = (f32::from(end_strength) - f32::from(start_strength)) / f32::from(end - start);
            let mut s = [0u8; 10];
            for (i, slot) in s.iter_mut().enumerate() {
                if i >= usize::from(start) {
                    if i <= usize::from(end) {
                        let v = f32::from(start_strength) + slope * (i - usize::from(start)) as f32;
                        *slot = v.round().clamp(0.0, 8.0) as u8;
                    } else {
                        *slot = end_strength;
                    }
                }
            }
            return encode_zones(0x21, &s);
        }
        Trigger::MultiVibration { frequency, amplitudes } => {
            if frequency == 0 {
                out[0] = 0x05;
            } else {
                out = encode_zones(0x26, &amplitudes);
                if out[0] == 0x26 {
                    out[9] = frequency;
                }
            }
        }
    }
    out
}

fn crc32_bt_seeded(seed: u8, buf: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in std::iter::once(&seed).chain(buf.iter()) {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xEDB8_8320 & (crc & 1).wrapping_neg());
        }
    }
    !crc
}

pub fn crc32_bt(buf: &[u8]) -> u32 {
    crc32_bt_seeded(0xA2, buf)
}

fn verify_bt_input_crc(r: &[u8]) -> bool {
    if r.len() < 78 {
        return false;
    }
    let expected = crc32_bt_seeded(0xA1, &r[..74]);
    let actual = u32::from_le_bytes([r[74], r[75], r[76], r[77]]);
    expected == actual
}

fn build_dualsense_common(
    out: &Output,
    low: u8,
    high: u8,
    send_rumble: bool,
    audio_haptics: bool,
    speaker: bool,
) -> [u8; 47] {
    let mut c = [0u8; 47];
    if speaker {
        crate::pad_audio::apply_speaker_routing(&mut c);
    }
    if low != 0 || high != 0 {
        c[0] |= 0x03;
        c[2] = high;
        c[3] = low;
    } else if send_rumble && !audio_haptics {
        c[0] |= 0x03;
    }
    if let Some(r2) = out.triggers[1] {
        c[0] |= 0x04;
        c[10..21].copy_from_slice(&encode_trigger(r2));
    }
    if let Some(l2) = out.triggers[0] {
        c[0] |= 0x08;
        c[21..32].copy_from_slice(&encode_trigger(l2));
    }
    apply_power(&mut c, rumble_power());
    if let Some([r, g, b]) = out.light_bar {
        c[1] |= 0x04;
        c[44] = r;
        c[45] = g;
        c[46] = b;
    }
    c
}

/// The state block of the DualSense report the writer thread sent last: the
/// trigger effects and motor levels as it sent them (after the feedback switch
/// and the rumble hold), and the live light bar and speaker routing.
///
/// A second writer of pad reports - [`crate::bt_audio`]'s audio pump - has to
/// carry this block rather than a fixed one. Its reports arrive ~94 times a
/// second while the writer is event-driven, so a block that declares the L2/R2
/// effect slots valid with nothing in them wipes an effect the title set a
/// moment earlier and never re-sends it: the resistive triggers and the
/// adaptive throttle die.
///
/// `f` gets the block and runs with the writer thread held off, so a report it
/// writes cannot land after a newer one from the writer.
pub(crate) fn with_dualsense_state_block<R>(f: impl FnOnce(&[u8; 47]) -> R) -> R {
    let (wanted, stopping) = {
        let s = OUT.0.lock().unwrap_or_else(|e| e.into_inner());
        (s.wanted, s.stopping)
    };
    let sent = SENT.lock().unwrap_or_else(|e| e.into_inner());
    let feedback = feedback();
    let (out, low, high) = match *sent {
        // Shutting down: the reset the writer sends last (`shutdown`).
        _ if stopping => (wanted, 0, 0),
        Some((generation, out, low, high)) if generation == PAD_GEN.load(Ordering::Relaxed) => {
            (Output { light_bar: wanted.light_bar, ..out }, low, high)
        }
        // The writer has not sent to this pad yet: what it would send, without
        // the hold.
        _ => {
            let r = RUMBLE.load(Ordering::Relaxed);
            (wanted, ((r >> 8) & 0xFF) as u8, (r & 0xFF) as u8)
        }
    };
    // Feedback off reaches the pad even before the writer has sent it.
    let out = with_feedback(out, feedback);
    let (low, high) = if feedback { (low, high) } else { (0, 0) };
    let block = build_dualsense_common(
        &out,
        low,
        high,
        true,
        HAPTICS_ACTIVE.load(Ordering::Relaxed),
        SPEAKER_ROUTING.load(Ordering::Relaxed),
    );
    f(&block)
}

pub fn build_ds4_usb_report(out: &Output, low: u8, high: u8, send_rumble: bool) -> Option<[u8; 32]> {
    let mut flags = 0u8;
    if send_rumble {
        flags |= 0x01;
    }
    if out.light_bar.is_some() {
        flags |= 0x02;
    }
    if flags == 0 {
        return None;
    }
    let mut r = [0u8; 32];
    r[0] = 0x05;
    r[1] = flags;
    if send_rumble {
        r[4] = high;
        r[5] = low;
    }
    if let Some([red, green, blue]) = out.light_bar {
        r[6] = red;
        r[7] = green;
        r[8] = blue;
    }
    Some(r)
}

pub fn build_ds4_bt_report(out: &Output, low: u8, high: u8, send_rumble: bool) -> Option<[u8; 78]> {
    let mut flags = 0u8;
    if send_rumble {
        flags |= 0x01;
    }
    if out.light_bar.is_some() {
        flags |= 0x02;
    }
    if flags == 0 {
        return None;
    }
    let mut r = [0u8; 78];
    r[0] = 0x11;
    r[1] = 0xC0;
    r[3] = flags;
    if send_rumble {
        r[6] = high;
        r[7] = low;
    }
    if let Some([red, green, blue]) = out.light_bar {
        r[8] = red;
        r[9] = green;
        r[10] = blue;
    }
    let crc = crc32_bt(&r[..74]);
    r[74..78].copy_from_slice(&crc.to_le_bytes());
    Some(r)
}

pub(crate) fn write_all(h: HANDLE, data: &[u8]) -> bool {
    let mut written = 0u32;
    // SAFETY: valid handle and slice buffer.
    let ok = unsafe {
        WriteFile(
            h,
            data.as_ptr(),
            data.len() as u32,
            &mut written,
            std::ptr::null_mut(),
        ) != 0
    };
    ok && written as usize == data.len()
}

#[allow(clippy::too_many_arguments)]
fn write_hid_report(
    h: HANDLE,
    kind: PadKind,
    bluetooth: bool,
    out: &Output,
    low: u8,
    high: u8,
    send_rumble: bool,
    audio_haptics: bool,
    speaker: bool,
    seq: &mut u8,
) -> bool {
    if crate::pad_trace::on() {
        crate::pad_trace::wire(out, low, high, send_rumble);
    }
    match kind {
        PadKind::DualShock4 => {
            if bluetooth {
                match build_ds4_bt_report(out, low, high, send_rumble) {
                    Some(r) => write_all(h, &r),
                    None => true,
                }
            } else {
                match build_ds4_usb_report(out, low, high, send_rumble) {
                    Some(r) => write_all(h, &r),
                    None => true,
                }
            }
        }
        PadKind::DualSense => {
            let common = build_dualsense_common(out, low, high, send_rumble, audio_haptics, speaker);
            if bluetooth {
                let mut r = [0u8; 78];
                *seq = (*seq + 1) & 0x0F;
                r[0] = 0x31;
                r[1] = *seq << 4;
                r[2] = 0x10;
                r[3..50].copy_from_slice(&common);
                let crc = crc32_bt(&r[..74]);
                r[74..78].copy_from_slice(&crc.to_le_bytes());
                write_all(h, &r)
            } else {
                let mut r = [0u8; 63];
                r[0] = 0x02;
                r[1..48].copy_from_slice(&common);
                write_all(h, &r)
            }
        }
    }
}

fn axis(v: u8) -> f32 {
    ((f32::from(v) - 128.0) / 127.0).clamp(-1.0, 1.0)
}

fn decode_sony_buttons(b0: u8, b1: u8, b2: u8) -> u32 {
    let mut w = match b0 & 0x0F {
        0 => BTN_UP,
        1 => BTN_UP | BTN_RIGHT,
        2 => BTN_RIGHT,
        3 => BTN_RIGHT | BTN_DOWN,
        4 => BTN_DOWN,
        5 => BTN_DOWN | BTN_LEFT,
        6 => BTN_LEFT,
        7 => BTN_LEFT | BTN_UP,
        _ => 0,
    };
    if b0 & 0x10 != 0 { w |= BTN_X; }
    if b0 & 0x20 != 0 { w |= BTN_A; }
    if b0 & 0x40 != 0 { w |= BTN_B; }
    if b0 & 0x80 != 0 { w |= BTN_Y; }

    if b1 & 0x01 != 0 { w |= BTN_LEFT_SHOULDER; }
    if b1 & 0x02 != 0 { w |= BTN_RIGHT_SHOULDER; }
    if b1 & 0x10 != 0 { w |= BTN_VIEW; }
    if b1 & 0x20 != 0 { w |= BTN_MENU; }
    if b1 & 0x40 != 0 { w |= BTN_LEFT_STICK; }
    if b1 & 0x80 != 0 { w |= BTN_RIGHT_STICK; }

    if b2 & 0x02 != 0 { w |= BTN_VIEW; } // Touchpad click -> View
    w
}

pub fn parse_sony_input(kind: PadKind, pid: u16, bluetooth: bool, r: &[u8]) -> Option<HidPadState> {
    let id = *r.first()?;
    match kind {
        PadKind::DualSense => {
            if !bluetooth && id == 0x01 && r.len() >= 11 {
                Some(HidPadState {
                    left_x: axis(r[1]),
                    left_y: -axis(r[2]),
                    right_x: axis(r[3]),
                    right_y: -axis(r[4]),
                    left_trigger: f32::from(r[5]) / 255.0,
                    right_trigger: f32::from(r[6]) / 255.0,
                    buttons: decode_sony_buttons(r[8], r[9], r[10]),
                    packet: 0,
                })
            } else if bluetooth && id == 0x31 && verify_bt_input_crc(r) {
                Some(HidPadState {
                    left_x: axis(r[2]),
                    left_y: -axis(r[3]),
                    right_x: axis(r[4]),
                    right_y: -axis(r[5]),
                    left_trigger: f32::from(r[6]) / 255.0,
                    right_trigger: f32::from(r[7]) / 255.0,
                    buttons: decode_sony_buttons(r[9], r[10], r[11]),
                    packet: 0,
                })
            } else if bluetooth && id == 0x01 && r.len() >= 10 {
                Some(HidPadState {
                    left_x: axis(r[1]),
                    left_y: -axis(r[2]),
                    right_x: axis(r[3]),
                    right_y: -axis(r[4]),
                    buttons: decode_sony_buttons(r[5], r[6], r[7]),
                    left_trigger: f32::from(r[8]) / 255.0,
                    right_trigger: f32::from(r[9]) / 255.0,
                    packet: 0,
                })
            } else {
                None
            }
        }
        PadKind::DualShock4 => {
            // Sony DS4 USB wireless adapter (054c:0ba0) sets bit 2 of byte 31 while unpaired.
            if pid == 0x0BA0 && id == 0x01 && r.len() >= 32 && (r[31] & 0x04) != 0 {
                return None;
            }
            if id == 0x01 && r.len() >= 10 {
                Some(HidPadState {
                    left_x: axis(r[1]),
                    left_y: -axis(r[2]),
                    right_x: axis(r[3]),
                    right_y: -axis(r[4]),
                    buttons: decode_sony_buttons(r[5], r[6], r[7]),
                    left_trigger: f32::from(r[8]) / 255.0,
                    right_trigger: f32::from(r[9]) / 255.0,
                    packet: 0,
                })
            } else if bluetooth && id == 0x11 && verify_bt_input_crc(r) {
                Some(HidPadState {
                    left_x: axis(r[3]),
                    left_y: -axis(r[4]),
                    right_x: axis(r[5]),
                    right_y: -axis(r[6]),
                    buttons: decode_sony_buttons(r[7], r[8], r[9]),
                    left_trigger: f32::from(r[10]) / 255.0,
                    right_trigger: f32::from(r[11]) / 255.0,
                    packet: 0,
                })
            } else {
                None
            }
        }
    }
}

// ---- Wine/Linux Z:\sys\class\hidraw discovery ----

fn parse_hid_id(uevent: &str) -> Option<(u16, u16, u16)> {
    for line in uevent.lines() {
        if let Some(rest) = line.strip_prefix("HID_ID=") {
            let mut parts = rest.trim().split(':');
            let bus = u32::from_str_radix(parts.next()?, 16).ok()? as u16;
            let vid = u32::from_str_radix(parts.next()?, 16).ok()? as u16;
            let pid = u32::from_str_radix(parts.next()?, 16).ok()? as u16;
            return Some((bus, vid, pid));
        }
    }
    None
}

fn hidraw_index(name: &str) -> u32 {
    name.strip_prefix("hidraw")
        .and_then(|n| n.parse::<u32>().ok())
        .unwrap_or(u32::MAX)
}

fn find_sony_pads() -> Vec<DeviceIdentity> {
    let Ok(entries) = std::fs::read_dir(r"Z:\sys\class\hidraw") else {
        return Vec::new();
    };
    let mut found: Vec<(PadKind, u32, String, DeviceIdentity)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with("hidraw") {
            continue;
        }
        let uevent_path = format!(r"Z:\sys\class\hidraw\{name}\device\uevent");
        let Ok(text) = std::fs::read_to_string(&uevent_path) else {
            continue;
        };
        let Some((bus, vid, pid)) = parse_hid_id(&text) else {
            continue;
        };
        let Some(kind) = PadKind::from_vid_pid(vid, pid) else {
            continue;
        };
        let idx = hidraw_index(&name);
        found.push((
            kind,
            idx,
            name.clone(),
            DeviceIdentity {
                path: format!(r"Z:\dev\{name}"),
                kind,
                pid,
                bluetooth: bus == 0x0005,
            },
        ));
    }
    found.sort_by(|a, b| (a.0, a.1, &a.2).cmp(&(b.0, b.1, &b.2)));
    found.into_iter().map(|(_, _, _, dev)| dev).collect()
}

fn verify_hidraw_identity(dev: &DeviceIdentity) -> bool {
    let Some(node) = dev.path.strip_prefix(r"Z:\dev\") else {
        return false;
    };
    if !node.starts_with("hidraw") {
        return false;
    }
    let uevent_path = format!(r"Z:\sys\class\hidraw\{node}\device\uevent");
    let Ok(text) = std::fs::read_to_string(&uevent_path) else {
        return false;
    };
    parse_hid_id(&text)
        .is_some_and(|(bus, vid, pid)| vid == SONY_VID && pid == dev.pid && (bus == 0x0005) == dev.bluetooth)
}

pub(crate) fn open_hidraw(path: &str, write: bool) -> Option<HANDLE> {
    let wide: Vec<u16> = OsStr::new(path).encode_wide().chain([0]).collect();
    let access = if write { GENERIC_READ | GENERIC_WRITE } else { GENERIC_READ };
    // SAFETY: NUL-terminated wide path.
    let h = unsafe {
        CreateFileW(
            wide.as_ptr(),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        )
    };
    if h == INVALID_HANDLE_VALUE || h.is_null() { None } else { Some(h) }
}

fn publish_active_device(dev: Option<DeviceIdentity>) {
    let (lock, cv) = &*OUT;
    let mut s = lock.lock().unwrap_or_else(|e| e.into_inner());
    match &dev {
        Some(d) => {
            ACTIVE_KIND.store(d.kind as u32, Ordering::Relaxed);
            s.last = Some(d.clone());
        }
        None => {
            ACTIVE_KIND.store(0, Ordering::Relaxed);
        }
    }
    s.active = dev;
    s.generation = s.generation.wrapping_add(1);
    PAD_GEN.store(s.generation, Ordering::Relaxed);
    s.asked = s.asked.wrapping_add(1);
    cv.notify_one();
}

fn clear_input_disconnected() {
    let mut snap = INPUT.lock().unwrap_or_else(|e| e.into_inner());
    snap.connected = false;
    snap.last_seen = None;
    snap.state = HidPadState {
        packet: snap.state.packet.wrapping_add(1),
        ..HidPadState::default()
    };
}

fn reader_thread() {
    let mut handle: Option<HANDLE> = None;
    let mut current: Option<DeviceIdentity> = None;
    let mut published = false;
    let mut opened_at = Instant::now();
    let mut last_valid: Option<Instant> = None;
    let mut invalid_streak = 0u32;
    let mut skip_paths: Vec<String> = Vec::new();
    let mut open_warned: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut buf = [0u8; 128];

    while !STOPPING.load(Ordering::Relaxed) {
        if handle.is_none() {
            let candidates = find_sony_pads();
            for dev in candidates {
                if skip_paths.contains(&dev.path) {
                    continue;
                }
                if let Some(h) = open_hidraw(&dev.path, false) {
                    open_warned.remove(&dev.path);
                    current = Some(dev);
                    handle = Some(h);
                    published = false;
                    opened_at = Instant::now();
                    last_valid = None;
                    invalid_streak = 0;
                    break;
                } else if open_warned.insert(dev.path.clone()) {
                    tracing::warn!(
                        path = %dev.path,
                        kind = dev.kind.name(),
                        error = %std::io::Error::last_os_error(),
                        "sony-pad: failed to open hidraw node for reading (check udev/hidraw permissions)"
                    );
                }
            }
            if handle.is_none() {
                skip_paths.clear();
                clear_input_disconnected();
                if ACTIVE_KIND.load(Ordering::Relaxed) != 0 {
                    publish_active_device(None);
                }
                std::thread::sleep(Duration::from_secs(1));
                continue;
            }
        }

        let h = handle.unwrap();
        let dev = current.as_ref().unwrap();
        let mut nread = 0u32;
        // SAFETY: valid handle and buffer.
        let ok = unsafe {
            ReadFile(h, buf.as_mut_ptr(), buf.len() as u32, &mut nread, std::ptr::null_mut()) != 0
        };
        if !ok || nread == 0 {
            // SAFETY: valid handle.
            unsafe { CloseHandle(h) };
            handle = None;
            current = None;
            if published {
                clear_input_disconnected();
                publish_active_device(None);
                published = false;
            }
            skip_paths.clear();
            std::thread::sleep(Duration::from_millis(500));
            continue;
        }

        if let Some(mut gp) = parse_sony_input(dev.kind, dev.pid, dev.bluetooth, &buf[..nread as usize]) {
            invalid_streak = 0;
            last_valid = Some(Instant::now());
            if !published {
                tracing::info!(
                    path = %dev.path,
                    kind = dev.kind.name(),
                    pid = format_args!("{:#06x}", dev.pid),
                    bluetooth = dev.bluetooth,
                    "sony-pad: direct-HID controller active"
                );
                publish_active_device(Some(dev.clone()));
                published = true;
                skip_paths.clear();
            }
            let mut snap = INPUT.lock().unwrap_or_else(|e| e.into_inner());
            gp.packet = snap.state.packet;
            if snap.state != gp {
                gp.packet = snap.state.packet.wrapping_add(1);
                snap.state = gp;
            }
            snap.last_seen = last_valid;
            snap.connected = true;
        } else {
            invalid_streak = invalid_streak.saturating_add(1);
            // If an unpaired dongle (e.g. 054c:0ba0) sends only idle/unpaired
            // reports, release it promptly so another attached Sony controller
            // or SDL/XInput fallback can take over cleanly.
            let stale_unpaired = if !published {
                invalid_streak >= 16 || opened_at.elapsed() >= Duration::from_millis(500)
            } else {
                last_valid.is_some_and(|t| t.elapsed() >= Duration::from_millis(1500))
            };
            if stale_unpaired {
                let failed_path = dev.path.clone();
                // SAFETY: valid handle.
                unsafe { CloseHandle(h) };
                handle = None;
                current = None;
                if published {
                    clear_input_disconnected();
                    publish_active_device(None);
                    published = false;
                }
                skip_paths.push(failed_path);
            }
        }
    }

    if let Some(h) = handle {
        // SAFETY: valid handle.
        unsafe { CloseHandle(h) };
    }
}

fn writer_thread() {
    let mut handle: Option<HANDLE> = None;
    let mut current: Option<DeviceIdentity> = None;
    let mut bound_gen = 0u64;
    let mut taken = 0u64;
    let mut seq = 0u8;
    let mut announced_missing = false;
    let mut open_warned: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut last_low = 0u8;
    let mut last_high = 0u8;
    let mut need_initial_stop = false;
    let mut held: [(u8, Option<Instant>); 2] = [(0, None); 2];
    let mut hold_deadline: Option<Instant> = None;

    loop {
        let (out, stopping, target_dev, cur_gen) = {
            let (lock, cv) = &*OUT;
            let mut s = lock.lock().unwrap_or_else(|e| e.into_inner());
            while taken == s.asked && !s.stopping {
                // A held fall must be sent when its hold runs out, even if the
                // title sends nothing more.
                if let Some(due) = hold_deadline.filter(|_| handle.is_some()) {
                    let left = due.saturating_duration_since(Instant::now());
                    if !left.is_zero() {
                        let (guard, _) = cv.wait_timeout(s, left).unwrap_or_else(|e| e.into_inner());
                        s = guard;
                    }
                    break;
                }
                if handle.is_none() && s.active.is_some() && s.asked > 0 {
                    let (guard, _) = cv
                        .wait_timeout(s, Duration::from_secs(2))
                        .unwrap_or_else(|e| e.into_inner());
                    s = guard;
                    break;
                }
                s = cv.wait(s).unwrap_or_else(|e| e.into_inner());
            }
            taken = s.asked;
            (s.wanted, s.stopping, s.active.clone(), s.generation)
        };

        if handle.is_some() && !stopping && (cur_gen != bound_gen || target_dev.is_none()) {
            if let Some(h) = handle.take() {
                // SAFETY: valid handle.
                unsafe { CloseHandle(h) };
            }
            current = None;
        }

        if handle.is_none() && !stopping {
            if let Some(dev) = target_dev {
                if let Some(h) = open_hidraw(&dev.path, true) {
                    open_warned.remove(&dev.path);
                    tracing::info!(
                        path = %dev.path,
                        kind = dev.kind.name(),
                        pid = format_args!("{:#06x}", dev.pid),
                        bluetooth = dev.bluetooth,
                        "sony-pad: direct-HID output opened"
                    );
                    bound_gen = cur_gen;
                    current = Some(dev.clone());
                    handle = Some(h);
                    last_low = 0;
                    last_high = 0;
                    held = [(0, None); 2];
                    need_initial_stop = true;
                    announced_missing = false;
                    let (lock, _) = &*OUT;
                    lock.lock().unwrap_or_else(|e| e.into_inner()).last = Some(dev);
                } else if open_warned.insert(dev.path.clone()) {
                    tracing::warn!(
                        path = %dev.path,
                        kind = dev.kind.name(),
                        error = %std::io::Error::last_os_error(),
                        "sony-pad: failed to open hidraw node for writing (rumble/lightbar/triggers disabled)"
                    );
                }
            } else if !announced_missing {
                tracing::debug!("sony-pad: no active DualSense or DualShock 4 under hidraw yet");
                announced_missing = true;
            }
        }

        if let (Some(h), Some(dev)) = (handle, current.as_ref()) {
            let feedback = feedback();
            let r = if feedback { RUMBLE.load(Ordering::Relaxed) } else { 0 };
            let out = with_feedback(out, feedback);
            let audio_haptics =
                dev.kind == PadKind::DualSense && HAPTICS_ACTIVE.load(Ordering::Relaxed);
            let speaker = dev.kind == PadKind::DualSense && SPEAKER_ROUTING.load(Ordering::Relaxed);
            let now = Instant::now();
            let wanted = [((r >> 8) & 0xFF) as u8, (r & 0xFF) as u8];
            // The hold is for the DualSense's motors (`LARP_DS_RUMBLE_HOLD_MS`).
            let hold = if dev.kind == PadKind::DualSense { rumble_hold() } else { Duration::ZERO };
            // Stopping or feedback off: the motors stop now, not after the hold.
            let (low, high) = if stopping || !feedback {
                held = [(0, None); 2];
                (0, 0)
            } else {
                (
                    hold_level(&mut held[0], wanted[0], now, hold),
                    hold_level(&mut held[1], wanted[1], now, hold),
                )
            };
            hold_deadline = (0..2)
                .filter(|&i| held[i].0 > wanted[i])
                .filter_map(|i| held[i].1)
                .min();
            let was_rumbling = last_low != 0 || last_high != 0;
            let rumble_changed = low != last_low || high != last_high || need_initial_stop;
            let force_stop = need_initial_stop || stopping || (was_rumbling && low == 0 && high == 0);
            let mut sent = SENT.lock().unwrap_or_else(|e| e.into_inner());
            if !write_hid_report(
                h,
                dev.kind,
                dev.bluetooth,
                &out,
                low,
                high,
                rumble_changed || force_stop,
                if force_stop { false } else { audio_haptics },
                speaker,
                &mut seq,
            ) {
                // SAFETY: valid handle.
                unsafe { CloseHandle(h) };
                handle = None;
                current = None;
            } else {
                last_low = low;
                last_high = high;
                need_initial_stop = false;
                *sent = Some((bound_gen, out, low, high));
            }
            drop(sent);
        }

        if stopping {
            let acked = handle.is_some();
            if let Some(h) = handle.take() {
                // SAFETY: valid handle.
                unsafe { CloseHandle(h) };
            }
            let (lock, cv) = &*OUT;
            let mut s = lock.lock().unwrap_or_else(|e| e.into_inner());
            s.writer_acked = acked;
            s.writer_exited = true;
            cv.notify_all();
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_dualsense_and_ds4_pids() {
        assert_eq!(PadKind::from_vid_pid(SONY_VID, 0x0CE6), Some(PadKind::DualSense));
        assert_eq!(PadKind::from_vid_pid(SONY_VID, 0x0DF2), Some(PadKind::DualSense));
        assert_eq!(PadKind::from_vid_pid(SONY_VID, 0x05C4), Some(PadKind::DualShock4));
        assert_eq!(PadKind::from_vid_pid(SONY_VID, 0x09CC), Some(PadKind::DualShock4));
        assert_eq!(PadKind::from_vid_pid(SONY_VID, 0x0BA0), Some(PadKind::DualShock4));
        assert_eq!(PadKind::from_vid_pid(0x045E, 0x028E), None);
    }

    #[test]
    fn ds4_usb_and_bt_input_parsing() {
        let mut usb = [0u8; 64];
        usb[0] = 0x01;
        usb[1] = 128; usb[2] = 0; // left stick up
        usb[3] = 255; usb[4] = 128; // right stick right
        usb[5] = 0x20 | 0x02; // Cross + D-pad right
        usb[6] = 0x21; // L1 + Options
        usb[7] = 0x02; // touchpad click -> View
        usb[8] = 255; // L2
        usb[9] = 128; // R2
        let st = parse_sony_input(PadKind::DualShock4, 0x09CC, false, &usb).unwrap();
        assert!(st.left_y > 0.99);
        assert!(st.right_x > 0.99);
        assert_eq!(st.buttons, BTN_A | BTN_RIGHT | BTN_LEFT_SHOULDER | BTN_MENU | BTN_VIEW);
        assert_eq!(st.left_trigger, 1.0);

        // Full BT 0x11 has same payload starting at offset 3 + 0xA1 IEEE CRC-32 at 74..78
        let mut bt = [0u8; 78];
        bt[0] = 0x11;
        bt[3..12].copy_from_slice(&usb[1..10]);
        let crc = crc32_bt_seeded(0xA1, &bt[..74]);
        bt[74..78].copy_from_slice(&crc.to_le_bytes());
        let st_bt = parse_sony_input(PadKind::DualShock4, 0x09CC, true, &bt).unwrap();
        assert_eq!(st, st_bt);

        // Corrupted CRC or truncated BT 0x11 / 0x31 must be rejected
        let mut bad_crc = bt;
        bad_crc[74] ^= 0xFF;
        assert!(parse_sony_input(PadKind::DualShock4, 0x09CC, true, &bad_crc).is_none());
        assert!(parse_sony_input(PadKind::DualShock4, 0x09CC, true, &bt[..12]).is_none());

        let mut ds_bt = [0u8; 78];
        ds_bt[0] = 0x31;
        ds_bt[2] = 128; ds_bt[3] = 0; // left stick up
        ds_bt[4] = 128; ds_bt[5] = 128;
        ds_bt[6] = 255; ds_bt[7] = 0;
        ds_bt[9] = 0x28; // Cross, neutral d-pad
        let ds_crc = crc32_bt_seeded(0xA1, &ds_bt[..74]);
        ds_bt[74..78].copy_from_slice(&ds_crc.to_le_bytes());
        let st_ds = parse_sony_input(PadKind::DualSense, 0x0CE6, true, &ds_bt).unwrap();
        assert!(st_ds.left_y > 0.99);
        assert_eq!(st_ds.buttons, BTN_A);
        assert!(parse_sony_input(PadKind::DualSense, 0x0CE6, true, &ds_bt[..12]).is_none());
    }

    #[test]
    fn ds4_wireless_adapter_unpaired_filtered() {
        let mut idle = [0u8; 64];
        idle[0] = 0x01;
        idle[31] = 0x04;
        assert!(parse_sony_input(PadKind::DualShock4, 0x0BA0, false, &idle).is_none());
        idle[31] = 0x00;
        assert!(parse_sony_input(PadKind::DualShock4, 0x0BA0, false, &idle).is_some());
    }

    #[test]
    fn ds4_output_reports_layout_and_crc() {
        let out = Output { triggers: [None, None], light_bar: Some([0x11, 0x22, 0x33]) };
        let usb = build_ds4_usb_report(&out, 0xAA, 0x55, true).unwrap();
        assert_eq!(usb[0], 0x05);
        assert_eq!(usb[1], 0x03);
        assert_eq!((usb[4], usb[5]), (0x55, 0xAA));
        assert_eq!(&usb[6..9], &[0x11, 0x22, 0x33]);

        let bt = build_ds4_bt_report(&out, 0xAA, 0x55, true).unwrap();
        assert_eq!((bt[0], bt[1], bt[3]), (0x11, 0xC0, 0x03));
        assert_eq!((bt[6], bt[7]), (0x55, 0xAA));
        assert_eq!(&bt[8..11], &[0x11, 0x22, 0x33]);
        assert_eq!(u32::from_le_bytes(bt[74..78].try_into().unwrap()), crc32_bt(&bt[..74]));
    }

    #[test]
    fn hold_keeps_a_rise_until_the_hold_has_passed() {
        let hold = Duration::from_millis(100);
        let t0 = Instant::now();
        let mut held = (0u8, None);
        assert_eq!(hold_level(&mut held, 200, t0, hold), 200);
        assert_eq!(hold_level(&mut held, 0, t0 + Duration::from_millis(30), hold), 200);
        assert_eq!(hold_level(&mut held, 0, t0 + Duration::from_millis(99), hold), 200);
        assert_eq!(hold_level(&mut held, 0, t0 + Duration::from_millis(101), hold), 0);
        assert_eq!(hold_level(&mut held, 50, t0 + Duration::from_millis(200), hold), 50);
    }

    #[test]
    fn steady_level_does_not_restart_the_hold() {
        let hold = Duration::from_millis(100);
        let t0 = Instant::now();
        let mut held = (0u8, None);
        assert_eq!(hold_level(&mut held, 200, t0, hold), 200);
        assert_eq!(hold_level(&mut held, 200, t0 + Duration::from_millis(500), hold), 200);
        assert_eq!(hold_level(&mut held, 0, t0 + Duration::from_millis(501), hold), 0);
    }

    #[test]
    fn zero_hold_passes_levels_through() {
        let t0 = Instant::now();
        let mut held = (0u8, None);
        assert_eq!(hold_level(&mut held, 200, t0, Duration::ZERO), 200);
        assert_eq!(hold_level(&mut held, 0, t0, Duration::ZERO), 0);
    }

    #[test]
    fn motor_power_sets_flag_and_high_nibble_only_when_asked() {
        let mut c = [0u8; 47];
        apply_power(&mut c, None);
        assert_eq!(c, [0u8; 47]);
        apply_power(&mut c, Some(3));
        assert_eq!(c[1] & 0x40, 0x40);
        assert_eq!(c[36], 0x30);
    }

    #[test]
    fn feedback_off_lets_both_triggers_go() {
        let out = Output {
            triggers: [Some(Trigger::Feedback { position: 3, strength: 5 }), None],
            light_bar: Some([1, 2, 3]),
        };
        assert_eq!(with_feedback(out, true), out);
        let off = with_feedback(out, false);
        assert_eq!(off.triggers, [Some(Trigger::Off), Some(Trigger::Off)]);
        assert_eq!(off.light_bar, Some([1, 2, 3]));
    }

    #[test]
    fn rumble_gain_scales_and_clamps() {
        assert_eq!(parse_rumble_gain(None), 1.0);
        assert_eq!(parse_rumble_gain(Some(" 2 ")), 2.0);
        assert_eq!(parse_rumble_gain(Some("0.1")), 0.5);
        assert_eq!(parse_rumble_gain(Some("100")), 8.0);
        assert_eq!(parse_rumble_gain(Some("0")), 0.5);
        assert_eq!(parse_rumble_gain(Some("-1")), 0.5);
        assert_eq!(parse_rumble_gain(Some("inf")), 8.0);
        assert_eq!(parse_rumble_gain(Some("NaN")), 1.0);
        assert_eq!(parse_rumble_gain(Some("loud")), 1.0);
        assert_eq!(scaled(100, 1.0), 100);
        assert_eq!(scaled(100, 2.0), 200);
        assert_eq!(scaled(200, 2.0), 255);
        assert_eq!(scaled(0, 8.0), 0);
    }

    #[test]
    fn dualsense_common_carries_speaker_routing_only_when_asked() {
        let out = Output { triggers: [None, None], light_bar: Some([255, 0, 255]) };
        let plain = build_dualsense_common(&out, 0, 0, false, false, false);
        assert_eq!((plain[0], plain[1]), (0x00, 0x04));
        assert_eq!((plain[5], plain[7], plain[37]), (0, 0, 0));
        let routed = build_dualsense_common(&out, 0, 0, false, false, true);
        assert_eq!((routed[0], routed[1]), (0xa0, 0x84));
        assert_eq!((routed[5], routed[7], routed[37]), (0x64, 0x30, 0x02));
        assert_eq!(routed[44..47], [255, 0, 255]);
    }
}
