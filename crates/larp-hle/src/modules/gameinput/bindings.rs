//! Keyboard and mouse bindings for the stand-in gamepad layer.
//!
//! Uses Darner's `bindings.ini` format, hot-reloads on mtime changes (every 1s),
//! reads letters by physical US position (AZERTY-friendly), maps `W`/`S` to
//! `RT`/`LT` in vehicle driver seats, drives title menus with an unbound scroll
//! wheel, and coexists simultaneously with physical Xbox/PlayStation pads.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use super::mouse::{self, WHEEL_DOWN, WHEEL_UP};
use super::radial::{self, VehicleSeat};
use super::{
    A, B, DOWN, KeyState, LEFT, LEFT_SHOULDER, LEFT_STICK, MENU, PadState, RIGHT, RIGHT_SHOULDER,
    RIGHT_STICK, UP, VIEW, X, Y,
};
use crate::modules::prompts::pad::{LETTER_POSITIONS, PadControl, fallback_key, letter_in_layout};

const DEFAULT_FILE: &str = include_str!("bindings.ini");
const RECHECK: Duration = Duration::from_secs(1);

const BUTTONS: &[(&str, u32)] = &[
    ("A", A),
    ("B", B),
    ("X", X),
    ("Y", Y),
    ("LB", LEFT_SHOULDER),
    ("RB", RIGHT_SHOULDER),
    ("LS", LEFT_STICK),
    ("RS", RIGHT_STICK),
    ("Menu", MENU),
    ("View", VIEW),
    ("DpadUp", UP),
    ("DpadDown", DOWN),
    ("DpadLeft", LEFT),
    ("DpadRight", RIGHT),
];

const AXES: [&str; 10] = [
    "LT",
    "RT",
    "MoveLeft",
    "MoveRight",
    "MoveDown",
    "MoveUp",
    "LookLeft",
    "LookRight",
    "LookDown",
    "LookUp",
];

/// The key a binding names: a letter by its physical US place, else virtual key.
pub(super) fn pad_key(key: &KeyState) -> u8 {
    LETTER_POSITIONS
        .iter()
        .find(|(scan, _)| *scan == key.scan_code)
        .map_or(key.virtual_key, |&(_, letter)| letter)
}

const PROMPT_BUTTONS: [(u32, PadControl); 14] = [
    (A, PadControl::A),
    (B, PadControl::B),
    (X, PadControl::X),
    (Y, PadControl::Y),
    (LEFT_SHOULDER, PadControl::LeftShoulder),
    (RIGHT_SHOULDER, PadControl::RightShoulder),
    (LEFT_STICK, PadControl::LeftStick),
    (RIGHT_STICK, PadControl::RightStick),
    (MENU, PadControl::Menu),
    (VIEW, PadControl::View),
    (UP, PadControl::Up),
    (DOWN, PadControl::Down),
    (LEFT, PadControl::Left),
    (RIGHT, PadControl::Right),
];

const PROMPT_AXES: [PadControl; 10] = [
    PadControl::LeftTrigger,
    PadControl::RightTrigger,
    PadControl::LeftStickLeft,
    PadControl::LeftStickRight,
    PadControl::LeftStickDown,
    PadControl::LeftStickUp,
    PadControl::RightStickLeft,
    PadControl::RightStickRight,
    PadControl::RightStickDown,
    PadControl::RightStickUp,
];

/// Keys to show for each control on key-cap prompt icons.
///
/// Unbound `Look*` axes stay omitted so right-stick prompts keep their stick
/// graphic instead of displaying legacy `I/J/K/L` when aiming with the mouse.
pub fn prompt_keys() -> Vec<(PadControl, Vec<u8>)> {
    let guard = state();
    let b = &guard.bindings;
    let only = *BINDINGS_ONLY;
    let mut out = Vec::with_capacity(PROMPT_BUTTONS.len() + PROMPT_AXES.len());
    for &(bit, control) in &PROMPT_BUTTONS {
        let mut keys: Vec<u8> = b
            .buttons
            .iter()
            .filter(|&&(_, out)| out == bit)
            .map(|&(key, _)| key)
            .collect();
        if keys.is_empty() && !only {
            keys.push(fallback_key(control));
        }
        out.push((control, keys));
    }
    for (i, &control) in PROMPT_AXES.iter().enumerate() {
        let mut keys = b.axes[i].clone();
        // Right stick (indices 6..10) is driven by the mouse unless look keys are explicitly bound.
        if keys.is_empty() && i < 6 && !only {
            keys.push(fallback_key(control));
        }
        if !keys.is_empty() || i < 6 {
            out.push((control, keys));
        }
    }
    out
}

#[cfg(windows)]
pub fn printed_letters() -> [u8; 26] {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        GetKeyboardLayout, MAPVK_VSC_TO_VK, MapVirtualKeyExW,
    };
    // SAFETY: plain queries of the calling thread's keyboard layout.
    let layout = unsafe { GetKeyboardLayout(0) };
    std::array::from_fn(|i| {
        letter_in_layout(b'A' + i as u8, |scan| unsafe {
            MapVirtualKeyExW(scan, MAPVK_VSC_TO_VK, layout)
        })
    })
}

#[cfg(not(windows))]
pub fn printed_letters() -> [u8; 26] {
    std::array::from_fn(|i| b'A' + i as u8)
}

fn key(name: &str) -> Option<u8> {
    let name = name.trim().to_ascii_uppercase();
    if name.len() == 1 && name.as_bytes()[0].is_ascii_alphanumeric() {
        return Some(name.as_bytes()[0]);
    }
    if let Some(hex) = name.strip_prefix("0X") {
        return u8::from_str_radix(hex, 16)
            .ok()
            .filter(|v| *v > 0 && *v < 255);
    }
    Some(match name.as_str() {
        "MOUSE1" => 1,
        "MOUSE2" => 2,
        "MOUSE3" => 4,
        "MOUSE4" => 5,
        "MOUSE5" => 6,
        "WHEELUP" => WHEEL_UP,
        "WHEELDOWN" => WHEEL_DOWN,
        "BACKSPACE" => 8,
        "TAB" => 9,
        "ENTER" => 13,
        "SHIFT" => 16,
        "CTRL" => 17,
        "ALT" => 18,
        "ESC" => 27,
        "SPACE" => 32,
        "LEFT" => 37,
        "UP" => 38,
        "RIGHT" => 39,
        "DOWN" => 40,
        _ => return None,
    })
}

/// How the dedicated `Sprint` key drives the pad while moving (`SprintMode` in `bindings.ini`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum SprintMode {
    /// Clicks `LS` once after movement starts (GTA VI default).
    #[default]
    Click,
    /// Holds `LS` while moving.
    HoldLs,
    /// Taps `A` repeatedly while moving (GTA V Standard controls).
    TapA,
    /// Holds `A` while moving.
    HoldA,
}

impl SprintMode {
    fn parse(s: &str) -> Option<Self> {
        Some(match s.trim().to_ascii_lowercase().as_str() {
            "tap" | "tapa" => Self::TapA,
            "holda" => Self::HoldA,
            "click" => Self::Click,
            "hold" | "holdls" => Self::HoldLs,
            _ => return None,
        })
    }
}

const SPRINT_DELAY: Duration = Duration::from_millis(60);
const SPRINT_CLICK: Duration = Duration::from_millis(120);
const SPRINT_TAP_ON: Duration = Duration::from_millis(70);
const SPRINT_TAP_OFF: Duration = Duration::from_millis(90);

#[derive(Default)]
struct SprintState {
    since: Option<Instant>,
}

impl SprintState {
    fn step(&mut self, wanted: bool, now: Instant, mode: SprintMode) -> u32 {
        if !wanted {
            self.since = None;
            return 0;
        }
        let since = *self.since.get_or_insert(now);
        let t = now.duration_since(since);
        match mode {
            SprintMode::Click => {
                if t >= SPRINT_DELAY && t < SPRINT_DELAY + SPRINT_CLICK {
                    LEFT_STICK
                } else {
                    0
                }
            }
            SprintMode::HoldLs => LEFT_STICK,
            SprintMode::HoldA => A,
            SprintMode::TapA => {
                let period = (SPRINT_TAP_ON + SPRINT_TAP_OFF).as_micros();
                if t.as_micros() % period < SPRINT_TAP_ON.as_micros() {
                    A
                } else {
                    0
                }
            }
        }
    }
}

static SPRINT: LazyLock<Mutex<SprintState>> = LazyLock::new(|| Mutex::new(SprintState::default()));

#[derive(Clone, Debug)]
struct Bindings {
    buttons: Vec<(u8, u32)>,
    axes: [Vec<u8>; 10],
    sprint: Vec<u8>,
    sprint_mode: SprintMode,
    #[allow(dead_code)]
    sensitivity: f32,
}

impl Bindings {
    fn binds_wheel(&self) -> bool {
        let is_wheel = |k: &u8| matches!(*k, WHEEL_UP | WHEEL_DOWN);
        self.buttons.iter().any(|(k, _)| is_wheel(k))
            || self.axes.iter().flatten().any(is_wheel)
            || self.sprint.iter().any(is_wheel)
    }

    fn binds_keyboard_vk(&self, vk: u8) -> bool {
        let matches_key = |bound: u8| match bound {
            1..=6 | WHEEL_UP | WHEEL_DOWN => false,
            0x10 => matches!(vk, 0x10 | 0xA0 | 0xA1),
            0x11 => matches!(vk, 0x11 | 0xA2 | 0xA3),
            0x12 => matches!(vk, 0x12 | 0xA4 | 0xA5),
            other => other == vk,
        };
        self.buttons.iter().any(|&(k, _)| matches_key(k))
            || self.axes.iter().flatten().any(|&k| matches_key(k))
            || self.sprint.iter().any(|&k| matches_key(k))
    }
}

impl Default for Bindings {
    fn default() -> Self {
        Self {
            buttons: Vec::new(),
            axes: Default::default(),
            sprint: Vec::new(),
            sprint_mode: SprintMode::default(),
            sensitivity: 0.135,
        }
    }
}

fn parse(file: &str) -> Result<Bindings, String> {
    let mut b = Bindings::default();
    for (i, line) in file.lines().enumerate() {
        let line = line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let err = || format!("invalid binding on line {}: {line}", i + 1);
        let (out, input) = line.split_once('=').ok_or_else(err)?;
        let out = out.trim();
        if out.eq_ignore_ascii_case("Sensitivity") {
            b.sensitivity = input
                .trim()
                .parse::<f32>()
                .ok()
                .filter(|s| s.is_finite() && *s > 0.0)
                .ok_or_else(err)?;
            continue;
        }
        if out.eq_ignore_ascii_case("SprintMode") {
            b.sprint_mode = SprintMode::parse(input).ok_or_else(err)?;
            continue;
        }
        // Accept parent-larp / Darner aim keys gracefully if present in user files.
        if out.eq_ignore_ascii_case("NativeAim")
            || out.eq_ignore_ascii_case("AimSensitivity")
            || out.eq_ignore_ascii_case("InvertY")
            || out.eq_ignore_ascii_case("MenuMouse")
        {
            continue;
        }
        let keys = input
            .split(',')
            .map(|k| key(k).ok_or_else(err))
            .collect::<Result<Vec<_>, _>>()?;
        if out.eq_ignore_ascii_case("Sprint") {
            b.sprint.extend(keys);
        } else if let Some((_, bit)) = BUTTONS.iter().find(|(name, _)| name.eq_ignore_ascii_case(out)) {
            b.buttons.extend(keys.into_iter().map(|k| (k, *bit)));
        } else {
            let index = AXES
                .iter()
                .position(|s| s.eq_ignore_ascii_case(out))
                .ok_or_else(err)?;
            b.axes[index].extend(keys);
        }
    }
    Ok(b)
}

/// Consistent resolved path for reading, creating, editing, and resetting `bindings.ini`.
fn bindings_path() -> PathBuf {
    if let Ok(path) =
        std::env::var("LARP_BINDINGS").or_else(|_| std::env::var("DARNER_MNK_BINDINGS"))
    {
        let path = path.trim();
        if !path.is_empty() {
            return PathBuf::from(path);
        }
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(beside) = exe.parent().map(|p| p.join("bindings.ini"))
        && beside.is_file()
    {
        return beside;
    }
    if let Some(dir) = std::env::var_os("LARP_DATA_DIR").filter(|d| !d.is_empty()) {
        return PathBuf::from(dir).join("bindings.ini");
    }
    PathBuf::from("bindings.ini")
}

fn write_default(path: &Path) {
    if path.is_file() {
        return;
    }
    match std::fs::write(path, DEFAULT_FILE) {
        Ok(()) => tracing::info!(path = %path.display(), "input: bindings.ini written with defaults"),
        Err(e) => tracing::warn!(
            path = %path.display(),
            "input: bindings.ini not written ({e}); using built-in bindings"
        ),
    }
}

struct Loaded {
    path: PathBuf,
    modified: Option<SystemTime>,
    checked: Instant,
    bindings: Bindings,
}

fn mtime(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

fn load_initial() -> Loaded {
    let path = bindings_path();
    write_default(&path);
    let bindings = match std::fs::read_to_string(&path)
        .map_err(|e| e.to_string())
        .and_then(|text| parse(&text))
    {
        Ok(b) => {
            tracing::info!(path = %path.display(), "input: keyboard and mouse bindings loaded");
            b
        }
        Err(e) => {
            tracing::warn!(
                path = %path.display(),
                "input: bindings.ini not read ({e}); using built-in bindings"
            );
            parse(DEFAULT_FILE).expect("the built-in bindings file is valid")
        }
    };
    Loaded {
        modified: mtime(&path),
        checked: Instant::now(),
        path,
        bindings,
    }
}

static STATE: LazyLock<Mutex<Loaded>> = LazyLock::new(|| Mutex::new(load_initial()));
static GENERATION: AtomicU64 = AtomicU64::new(0);

pub(crate) fn generation() -> u64 {
    GENERATION.load(Ordering::Relaxed)
}

fn state() -> MutexGuard<'static, Loaded> {
    let mut guard = STATE.lock().unwrap_or_else(PoisonError::into_inner);
    let now = Instant::now();
    if now.duration_since(guard.checked) >= RECHECK {
        guard.checked = now;
        let m = mtime(&guard.path);
        if m != guard.modified {
            guard.modified = m;
            match std::fs::read_to_string(&guard.path)
                .map_err(|e| e.to_string())
                .and_then(|text| parse(&text))
            {
                Ok(b) => {
                    tracing::info!(
                        path = %guard.path.display(),
                        "input: bindings.ini reloaded"
                    );
                    guard.bindings = b;
                    GENERATION.fetch_add(1, Ordering::Relaxed);
                }
                Err(e) => tracing::warn!(
                    path = %guard.path.display(),
                    "input: bindings.ini reload failed ({e}); keeping previous bindings"
                ),
            }
        }
    }
    guard
}

pub struct MenuControl {
    pub name: &'static str,
    pub label: &'static str,
    pub keys: String,
}

const MENU_BUTTONS: [(u32, &str, &str); 14] = [
    (A, "A", "A"),
    (B, "B", "B"),
    (X, "X", "X"),
    (Y, "Y", "Y"),
    (LEFT_SHOULDER, "LB", "LB"),
    (RIGHT_SHOULDER, "RB", "RB"),
    (LEFT_STICK, "LS", "LS"),
    (RIGHT_STICK, "RS", "RS"),
    (MENU, "Menu", "Menu"),
    (VIEW, "View", "View"),
    (UP, "DpadUp", "D-pad up"),
    (DOWN, "DpadDown", "D-pad down"),
    (LEFT, "DpadLeft", "D-pad left"),
    (RIGHT, "DpadRight", "D-pad right"),
];

const MENU_AXES: [(&str, &str); 10] = [
    ("LT", "LT"),
    ("RT", "RT"),
    ("MoveLeft", "Move left"),
    ("MoveRight", "Move right"),
    ("MoveDown", "Move down"),
    ("MoveUp", "Move up"),
    ("LookLeft", "Look left"),
    ("LookRight", "Look right"),
    ("LookDown", "Look down"),
    ("LookUp", "Look up"),
];

fn normalize_key(vk: u8) -> u8 {
    match vk {
        0xA0 | 0xA1 => 0x10,
        0xA2 | 0xA3 => 0x11,
        0xA4 | 0xA5 => 0x12,
        other => other,
    }
}

fn key_name(vk: u8) -> Option<String> {
    let vk = normalize_key(vk);
    Some(match vk {
        1 => "Mouse1".to_owned(),
        2 => "Mouse2".to_owned(),
        4 => "Mouse3".to_owned(),
        5 => "Mouse4".to_owned(),
        6 => "Mouse5".to_owned(),
        WHEEL_UP => "WheelUp".to_owned(),
        WHEEL_DOWN => "WheelDown".to_owned(),
        8 => "Backspace".to_owned(),
        9 => "Tab".to_owned(),
        13 => "Enter".to_owned(),
        16 => "Shift".to_owned(),
        17 => "Ctrl".to_owned(),
        18 => "Alt".to_owned(),
        27 => "Esc".to_owned(),
        32 => "Space".to_owned(),
        37 => "Left".to_owned(),
        38 => "Up".to_owned(),
        39 => "Right".to_owned(),
        40 => "Down".to_owned(),
        b'A'..=b'Z' | b'0'..=b'9' => char::from(vk).to_string(),
        _ => format!("0x{vk:02X}"),
    })
}

fn keys_text(keys: &[u8]) -> String {
    if keys.is_empty() {
        return "-".to_owned();
    }
    keys.iter()
        .filter_map(|&vk| key_name(vk))
        .collect::<Vec<_>>()
        .join(", ")
}

pub fn menu_controls() -> Vec<MenuControl> {
    let guard = state();
    let b = &guard.bindings;
    let mut out = Vec::with_capacity(MENU_BUTTONS.len() + MENU_AXES.len());
    for &(bit, name, label) in &MENU_BUTTONS {
        let keys: Vec<u8> = b
            .buttons
            .iter()
            .filter(|&&(_, out)| out == bit)
            .map(|&(key, _)| key)
            .collect();
        out.push(MenuControl {
            name,
            label,
            keys: keys_text(&keys),
        });
    }
    for (i, &(name, label)) in MENU_AXES.iter().enumerate() {
        out.push(MenuControl {
            name,
            label,
            keys: keys_text(&b.axes[i]),
        });
    }
    out.push(MenuControl {
        name: "Sprint",
        label: "Sprint",
        keys: keys_text(&b.sprint),
    });
    out
}

/// The bindings file's text as it stands; `None` if it cannot be read.
pub fn file_text() -> Option<String> {
    let guard = state();
    std::fs::read_to_string(&guard.path).ok()
}

/// Puts `text` back as the bindings file and takes it into use.
pub fn restore(text: &str) -> Result<(), String> {
    let mut guard = STATE.lock().unwrap_or_else(PoisonError::into_inner);
    let path = guard.path.clone();
    let parsed = parse(text)?;
    std::fs::write(&path, text).map_err(|e| format!("{}: {e}", path.display()))?;
    guard.bindings = parsed;
    guard.modified = mtime(&path);
    guard.checked = Instant::now();
    GENERATION.fetch_add(1, Ordering::Relaxed);
    Ok(())
}

pub fn reset_to_defaults() -> Result<(), String> {
    let mut guard = STATE.lock().unwrap_or_else(PoisonError::into_inner);
    let path = guard.path.clone();
    let parsed = parse(DEFAULT_FILE).expect("the built-in bindings file is valid");
    std::fs::write(&path, DEFAULT_FILE).map_err(|e| format!("{}: {e}", path.display()))?;
    guard.bindings = parsed;
    guard.modified = mtime(&path);
    guard.checked = Instant::now();
    GENERATION.fetch_add(1, Ordering::Relaxed);
    Ok(())
}

pub fn set_key(control: &str, vk: u8) -> Result<(), String> {
    let Some(key) = key_name(vk) else {
        return Err("that key has no name".to_owned());
    };
    let mut guard = STATE.lock().unwrap_or_else(PoisonError::into_inner);
    let path = guard.path.clone();
    let text = std::fs::read_to_string(&path).unwrap_or_else(|_| DEFAULT_FILE.to_owned());
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    let mut found = false;
    let mut i = 0;
    while i < lines.len() {
        let plain = lines[i].split('#').next().unwrap_or("").trim();
        if let Some((out, _)) = plain.split_once('=')
            && out.trim().eq_ignore_ascii_case(control)
        {
            if !found {
                lines[i] = format!("{} = {}", out.trim(), key);
                found = true;
                i += 1;
            } else {
                lines.remove(i);
            }
        } else {
            i += 1;
        }
    }
    if !found {
        lines.push(format!("{control} = {key}"));
    }
    let mut out = lines.join("\n");
    out.push('\n');
    let parsed = parse(&out)?;
    std::fs::write(&path, out).map_err(|e| format!("{}: {e}", path.display()))?;
    guard.bindings = parsed;
    guard.modified = mtime(&path);
    guard.checked = Instant::now();
    GENERATION.fetch_add(1, Ordering::Relaxed);
    Ok(())
}

static BINDINGS_ONLY: LazyLock<bool> = LazyLock::new(|| {
    std::env::var("LARP_BINDINGS_ONLY")
        .or_else(|_| std::env::var("DARNER_BINDINGS_ONLY"))
        .is_ok_and(|v| {
            let v = v.trim();
            v == "1" || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("on")
        })
});

fn is_mouse_vk(vk: u8) -> bool {
    matches!(vk, 1..=6 | WHEEL_UP | WHEEL_DOWN)
}

fn held(vk: u8, keys: &[KeyState], wheel: Option<u8>, ui_owns_mouse: bool) -> bool {
    if ui_owns_mouse && is_mouse_vk(vk) {
        return false;
    }
    match vk {
        WHEEL_UP | WHEEL_DOWN => wheel == Some(vk),
        1..=6 => mouse::button(vk),
        0x10 => keys.iter().any(|k| matches!(pad_key(k), 0xA0 | 0xA1)),
        0x11 => keys.iter().any(|k| matches!(pad_key(k), 0xA2 | 0xA3)),
        0x12 => keys.iter().any(|k| matches!(pad_key(k), 0xA4 | 0xA5)),
        _ => keys.iter().any(|k| pad_key(k) == vk),
    }
}

/// Builds the keyboard and mouse stand-in pad state for this poll.
///
/// Also notifies [`super::arbiter`] when any bound keyboard key is held (primary
/// KBM input) — ignoring unbound system keys like `Alt` or `PrintScreen`.
pub(super) fn pad(keys: &[KeyState], base: impl FnOnce(&[u8]) -> PadState) -> PadState {
    use super::menumouse::UiMode;

    let guard = state();
    let b = &guard.bindings;

    if keys.iter().any(|k| b.binds_keyboard_vk(pad_key(k))) {
        super::arbiter::note_keyboard_primary();
    }

    let rebound: Vec<u8> = b
        .buttons
        .iter()
        .map(|&(key, _)| key)
        .chain(b.axes.iter().flatten().copied())
        .chain(b.sprint.iter().copied())
        .collect();
    let mut pad = if *BINDINGS_ONLY {
        PadState::default()
    } else {
        base(&rebound)
    };
    let (ui, ui_pad) = mouse::poll_ui();
    let ui_owns_mouse = ui != UiMode::None;
    let wheel = if ui_owns_mouse { None } else { mouse::wheel_key() };
    let title_menu = radial::menu_or_paused() || ui_owns_mouse;
    let driving = !title_menu && radial::vehicle_seat() == VehicleSeat::Driver;

    pad.buttons |= ui_pad.buttons;
    pad.left_trigger = pad.left_trigger.max(ui_pad.left_trigger);
    pad.right_trigger = pad.right_trigger.max(ui_pad.right_trigger);

    for &(_, bit) in BUTTONS {
        if b.buttons
            .iter()
            .filter(|&&(_, out)| out == bit)
            .any(|&(key, _)| {
                // In the driver seat E honks Horn (LS) instead of DpadRight.
                // Space keeps its own binding: the handbrake is A in this game,
                // and RB in a vehicle is a gesture.
                if driving && bit == RIGHT && key == b'E' {
                    return false;
                }
                held(key, keys, wheel, ui_owns_mouse)
            })
        {
            pad.buttons |= bit;
        }
    }
    if driving && held(b'E', keys, wheel, ui_owns_mouse) {
        pad.buttons |= LEFT_STICK;
    }
    if title_menu && !ui_owns_mouse && !b.binds_wheel() {
        match wheel {
            Some(WHEEL_UP) => pad.buttons |= UP,
            Some(WHEEL_DOWN) => pad.buttons |= DOWN,
            _ => {}
        }
    }

    let axis = |i: usize| -> bool {
        !b.axes[i].is_empty()
            && b.axes[i]
                .iter()
                .any(|&key| held(key, keys, wheel, ui_owns_mouse))
    };
    let lt = u8::from(axis(0)) as f32;
    if lt > 0.0 {
        // LT's own binding (Mouse2 by default), not the driver's brake nor
        // a menu's LT: `aim` tells which.
        super::aim::note_mouse_lt();
    }
    let rt = u8::from(axis(1)) as f32;
    let move_left = u8::from(axis(2)) as f32;
    let move_right = u8::from(axis(3)) as f32;
    let move_down = u8::from(axis(4)) as f32;
    let move_up = u8::from(axis(5)) as f32;

    let moving = move_left != 0.0 || move_right != 0.0 || move_down != 0.0 || move_up != 0.0;
    let sprint_wanted = !title_menu
        && !driving
        && moving
        && b.sprint
            .iter()
            .any(|&key| held(key, keys, wheel, ui_owns_mouse));
    let sprint_buttons = SPRINT
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .step(sprint_wanted, Instant::now(), b.sprint_mode);
    pad.buttons |= sprint_buttons;

    if driving {
        pad.left_trigger = pad.left_trigger.max(lt.max(move_down));
        pad.right_trigger = pad.right_trigger.max(rt.max(move_up));
    } else {
        if lt > 0.0 {
            pad.left_trigger = pad.left_trigger.max(lt);
        }
        if rt > 0.0 {
            pad.right_trigger = pad.right_trigger.max(rt);
        }
        let file_y = move_up - move_down;
        if file_y != 0.0 {
            pad.left_y = file_y;
        }
    }
    let file_x = move_right - move_left;
    if file_x != 0.0 {
        pad.left_x = file_x;
    }
    let file_rx = u8::from(axis(7)) as f32 - u8::from(axis(6)) as f32;
    if file_rx != 0.0 {
        pad.right_x = file_rx;
    }
    let file_ry = u8::from(axis(9)) as f32 - u8::from(axis(8)) as f32;
    if file_ry != 0.0 {
        pad.right_y = file_ry;
    }

    let wheel_active = !ui_owns_mouse && radial::active() && mouse::captured();
    let (dx, dy) = if wheel_active {
        mouse::take_raw_delta()
    } else {
        (0, 0)
    };
    let (rx, ry) = radial::step(wheel_active, dx, dy);
    if wheel_active {
        pad.right_x = rx;
        pad.right_y = ry;
    }
    pad
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_defaults() {
        let b = parse(DEFAULT_FILE).unwrap();
        assert_eq!(b.sprint, vec![16], "Sprint is Shift");
        assert_eq!(b.sprint_mode, SprintMode::Click);
        assert!(b.buttons.contains(&(b' ', A)) && b.buttons.contains(&(13, A)));
        assert!(b.buttons.contains(&(17, B)) && b.buttons.contains(&(8, B)));
        assert!(b.buttons.contains(&(b'R', X)));
        assert!(b.buttons.contains(&(b'F', Y)));
        assert!(b.buttons.contains(&(b'E', RIGHT)) && b.buttons.contains(&(39, RIGHT)));
        assert!(b.buttons.contains(&(b'C', RIGHT_STICK)));
        assert_eq!(b.axes[1], vec![1], "RT is Mouse1");
        assert_eq!(b.axes[0], vec![2], "LT is Mouse2");
        assert!(!b.binds_wheel());
    }

    #[test]
    fn letters_are_read_by_place() {
        let key = |scan, vk| KeyState {
            scan_code: scan,
            virtual_key: vk,
            ..Default::default()
        };
        assert_eq!(pad_key(&key(0x11, b'Z')), b'W');
        assert_eq!(pad_key(&key(0x10, b'A')), b'Q');
        assert_eq!(pad_key(&key(0x1E, b'Q')), b'A');
        assert_eq!(pad_key(&key(0x00, b'M')), b'M');
    }

    #[test]
    fn bound_keyboard_check_ignores_mouse_and_system_keys() {
        let b = parse(DEFAULT_FILE).unwrap();
        assert!(b.binds_keyboard_vk(b'W'));
        assert!(b.binds_keyboard_vk(0xA0)); // LShift matches Shift
        assert!(!b.binds_keyboard_vk(1)); // Mouse1 is not keyboard
        assert!(!b.binds_keyboard_vk(0xA4)); // LAlt is not bound in defaults
    }
}
