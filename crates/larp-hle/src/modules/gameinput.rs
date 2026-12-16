//! `gameinput.dll`: input devices from the host. Gamepads (host slots 0-3)
//! come from SDL3 when its DLL is there and starts (`sdl`: XInput's pads
//! and the DualShock 4 and DualSense too), else from XInput (`host`);
//! while none is connected, the keyboard drives one
//! stand-in gamepad (`FALLBACK_BUTTONS`). The keyboard is a device of its own
//! too. A poll thread turns host state into readings (a new one per change)
//! and runs device callbacks on connect and disconnect. `LARP_INPUT_SCRIPT`
//! plays a script of presses on host slot 0 (`script`). The `input_method`
//! option can leave the title only controllers or only the keyboard and
//! mouse ([`set_input_method`]).
#![allow(non_snake_case)]
// Title code calls these through the objects, passing pointers the real API
// would trust.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::collections::VecDeque;
use std::ffi::c_void;
use std::ops::Deref;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Condvar, LazyLock, Mutex, MutexGuard, PoisonError};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

use super::xasync::{E_INVALIDARG, E_NOTIMPL};
use super::xgameruntime::{HRESULT, S_OK};
use crate::{HleExport, HleModule};

pub mod aim;
pub mod arbiter;
pub(crate) mod bindings;
pub mod menuhook;
pub(crate) mod menumouse;
pub mod mouse;
pub mod radial;
mod script;
mod sdl;
mod sony_hid;
mod stats;
mod taps;

/// The documented errors.
pub const DEVICE_DISCONNECTED: HRESULT = 0x838A_0001_u32 as i32;
pub const DEVICE_NOT_FOUND: HRESULT = 0x838A_0002_u32 as i32;
pub const READING_NOT_FOUND: HRESULT = 0x838A_0003_u32 as i32;
pub const REFERENCE_TOO_OLD: HRESULT = 0x838A_0004_u32 as i32;
const E_NOINTERFACE: HRESULT = 0x8000_4002_u32 as i32;

/// Input kinds (bits) our devices have.
const KEYBOARD_KIND: u32 = 0x10;
const GAMEPAD_KIND: u32 = 0x4_0000;
/// Device status of a connected device: connected, input enabled.
const STATUS_CONNECTED: u32 = 0x3;
const ASYNC_ENUMERATION: u32 = 1;

/// Gamepad buttons; the title maps each bit to one of its pad buttons.
const MENU: u32 = 0x1;
const VIEW: u32 = 0x2;
const A: u32 = 0x4;
const B: u32 = 0x8;
const X: u32 = 0x10;
const Y: u32 = 0x20;
const UP: u32 = 0x40;
const DOWN: u32 = 0x80;
const LEFT: u32 = 0x100;
const RIGHT: u32 = 0x200;
const LEFT_SHOULDER: u32 = 0x400;
const RIGHT_SHOULDER: u32 = 0x800;
const LEFT_STICK: u32 = 0x1000;
const RIGHT_STICK: u32 = 0x2000;

/// Devices: host pad slots, the keyboard's stand-in pad, the keyboard.
const PADS: usize = 4;
const FALLBACK: usize = PADS;
const KEYBOARD: usize = PADS + 1;
const DEVICES: usize = PADS + 2;

/// Readings kept per device for next/previous lookups.
const HISTORY: usize = 32;
const POLL: Duration = Duration::from_millis(8);

/// The keyboard's stand-in gamepad (virtual key, button); README lists it.
/// Sticks: W/A/S/D left, I/J/K/L right; triggers Z and C.
const FALLBACK_BUTTONS: [(u8, u32); 14] = [
    (0x1B, MENU), // Esc
    (0x09, VIEW), // Tab
    (0x0D, A),    // Enter
    (0x08, B),    // Backspace
    (b'X', X),
    (b'Y', Y),
    (0x26, UP), // arrows
    (0x28, DOWN),
    (0x25, LEFT),
    (0x27, RIGHT),
    (b'Q', LEFT_SHOULDER),
    (b'E', RIGHT_SHOULDER),
    (b'F', LEFT_STICK),
    (b'H', RIGHT_STICK),
];

/// What the title takes input from (the `input_method` option).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum InputMethod {
    /// Controllers, keyboard and mouse together.
    Auto = 0,
    /// Controllers only: the keyboard device reads no keys, keys and mouse
    /// drive no pad, and the mouse neither looks, presses, scrolls nor
    /// moves a menu or map cursor, nor is the cursor held in the window
    /// (`mouse`).
    Controller = 1,
    /// Keyboard and mouse only: controllers stay connected but read at
    /// rest, and give no feedback (rumble, a DualSense's trigger effects
    /// and haptics).
    KeyboardMouse = 2,
}

static INPUT_METHOD: AtomicU8 = AtomicU8::new(InputMethod::Auto as u8);

pub fn input_method() -> InputMethod {
    match INPUT_METHOD.load(Ordering::Relaxed) {
        1 => InputMethod::Controller,
        2 => InputMethod::KeyboardMouse,
        _ => InputMethod::Auto,
    }
}

/// Whether the title gets the keyboard and mouse.
pub fn keyboard_mouse() -> bool {
    input_method() != InputMethod::Controller
}

/// Whether the title gets the controllers.
pub fn controllers() -> bool {
    input_method() != InputMethod::KeyboardMouse
}

/// Sets what the title takes input from. The layer's own input (F7 to
/// F10, its menu by keyboard, mouse or controller) is served before this
/// and works whatever the method.
pub fn set_input_method(method: InputMethod) {
    if INPUT_METHOD.swap(method as u8, Ordering::Relaxed) != method as u8 {
        tracing::info!(?method, "input: method for the title");
        // Nothing held or queued from before carries across the change.
        mouse::clear_all();
        menumouse::reset();
        // A controller the title does not read gives no feedback either.
        larp_loader::sony_pad::set_feedback(method != InputMethod::KeyboardMouse);
        // Nor does what aimed (`aim`).
        aim::forget();
        // Prompts follow what the title now reads.
        match method {
            InputMethod::Auto => {}
            InputMethod::Controller => arbiter::forget_keyboard(),
            InputMethod::KeyboardMouse => arbiter::forget_pads(),
        }
    }
}

/// What of the host's input the title gets, by `method`, after the layer's
/// own menu has had it: controllers only, no keys; keyboard and mouse
/// only, pads at rest (still connected, so nothing comes or goes).
fn title_input(
    method: InputMethod,
    pads: [Option<PadState>; PADS],
    keys: Vec<KeyState>,
) -> ([Option<PadState>; PADS], Vec<KeyState>) {
    match method {
        InputMethod::Auto => (pads, keys),
        InputMethod::Controller => (pads, Vec::new()),
        InputMethod::KeyboardMouse => (pads.map(|p| p.map(|_| PadState::default())), keys),
    }
}

/// A gamepad reading: triggers 0 to 1, sticks -1 to 1 (up positive).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct PadState {
    buttons: u32,
    left_trigger: f32,
    right_trigger: f32,
    left_x: f32,
    left_y: f32,
    right_x: f32,
    right_y: f32,
}

impl PadState {
    /// Whether anything on the pad is pressed or held off its rest.
    fn pressed(&self) -> bool {
        self.buttons != 0
            || [self.left_trigger, self.right_trigger, self.left_x, self.left_y, self.right_x, self.right_y]
                .iter()
                .any(|v| v.abs() > 0.25)
    }
}

/// A pad of the host's (not the script, not the keyboard) has pressed
/// something since the start.
static HOST_PAD_USED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Per host slot: the times the host's state for it changed (its packet
/// number), since the last report.
static HOST_PACKETS: [AtomicU64; PADS] = [const { AtomicU64::new(0) }; PADS];
/// Per host slot: by how much its packet number rose, since the last
/// report (above [`HOST_PACKETS`]: the host's state changed more than once
/// between two polls).
static HOST_PACKET_STEPS: [AtomicU64; PADS] = [const { AtomicU64::new(0) }; PADS];

/// What a read of a host slot with a pad feeds besides its state, for
/// either host source: the counts of its packet number ([`HOST_PACKETS`],
/// [`HOST_PACKET_STEPS`]), a debug line per press and release, and
/// [`HOST_PAD_USED`].
#[derive(Default)]
struct Packets {
    /// The packet number last seen per slot.
    packet: [Option<u32>; PADS],
    /// Per slot, what was down when last read: XInput's button bits, and
    /// above them the two triggers past half way.
    down: [u32; PADS],
}

impl Packets {
    /// A read of `slot`: its packet number (a count of the host state's
    /// changes), what is down (in [`Packets::down`]'s layout), its state.
    fn read(&mut self, slot: usize, packet: u32, down: u32, pad: &PadState) {
        let steps = self.packet[slot].map_or(0, |before| packet.wrapping_sub(before));
        if self.packet[slot] != Some(packet) {
            self.packet[slot] = Some(packet);
            HOST_PACKETS[slot].fetch_add(1, Ordering::Relaxed);
            HOST_PACKET_STEPS[slot].fetch_add(u64::from(steps), Ordering::Relaxed);
        }
        // A line per press and release, with the log's own time: beside
        // the kernel's time for the same event (`evtest` on the pad) it
        // gives the delay below this read.
        if down != self.down[slot] {
            tracing::debug!(
                "input edge: host slot {slot} buttons {:#06x} -> {:#06x}, triggers down (left, right) {:?} -> {:?}, \
                 packet number up {steps}",
                self.down[slot] & 0xffff,
                down & 0xffff,
                (self.down[slot] >> 16 & 1, self.down[slot] >> 17 & 1),
                (down >> 16 & 1, down >> 17 & 1),
            );
            self.down[slot] = down;
        }
        if !HOST_PAD_USED.load(Ordering::Relaxed) && pad.pressed() {
            HOST_PAD_USED.store(true, Ordering::Relaxed);
            tracing::debug!(slot, "input: a host pad is in use (keyboard/mouse remains active)");
        }
    }

    /// `slot` was found empty: the next pad there starts a count of its own.
    fn gone(&mut self, slot: usize) {
        self.packet[slot] = None;
    }
}

/// One key held down: scan code (0xE0xx when extended), character, key.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct KeyState {
    scan_code: u32,
    code_point: u32,
    virtual_key: u8,
    dead_key: bool,
}

const _: () = assert!(size_of::<KeyState>() == 12 && size_of::<PadState>() == 28);

/// The host's input.
trait Source: Send {
    /// The pad and its physical controller family in host slot `slot`, read
    /// atomically from the same snapshot; `None` when the slot is empty.
    fn pad(&mut self, slot: usize) -> Option<(PadState, arbiter::PadFamily)>;
    /// Keys held down; none while the title's window lacks focus.
    fn keys(&mut self) -> Vec<KeyState>;
    /// What sets a pad's motor speeds on the host (slot; low frequency,
    /// left; high frequency, right). Apart from the source: the host's call
    /// can block, and must not hold up the readings.
    fn rumbler(&self) -> Rumbler;
}

type Rumbler = Box<dyn FnMut(usize, u16, u16) + Send>;

fn fallback(keys: &[KeyState]) -> PadState {
    bindings::pad(keys, |rebound| {
        let on = |vk: u8| {
            if !rebound.contains(&vk) && keys.iter().any(|k| bindings::pad_key(k) == vk) {
                1.0
            } else {
                0.0
            }
        };
        PadState {
            buttons: FALLBACK_BUTTONS
                .iter()
                .filter(|(vk, _)| on(*vk) != 0.0)
                .fold(0, |all, (_, bit)| all | bit),
            left_trigger: on(b'Z'),
            right_trigger: on(b'C'),
            left_x: on(b'D') - on(b'A'),
            left_y: on(b'W') - on(b'S'),
            right_x: on(b'L') - on(b'J'),
            right_y: on(b'I') - on(b'K'),
        }
    })
}

/// A pad with the keyboard's stand-in state on top: its buttons added, and
/// a trigger or stick the keys drive taking the keys' value while held.
fn with_keys(pad: PadState, keys: &PadState) -> PadState {
    let or = |pad: f32, key: f32| if key != 0.0 { key } else { pad };
    PadState {
        buttons: pad.buttons | keys.buttons,
        left_trigger: or(pad.left_trigger, keys.left_trigger),
        right_trigger: or(pad.right_trigger, keys.right_trigger),
        left_x: or(pad.left_x, keys.left_x),
        left_y: or(pad.left_y, keys.left_y),
        right_x: or(pad.right_x, keys.right_x),
        right_y: or(pad.right_y, keys.right_y),
    }
}

/// The performance panel's key, F9 (`larp_gpu::overlay::perf`):
/// - Tap F9: cycle through the configured views, then Off.
/// - Hold F9 + Arrow keys (while visible):
///   - Bar mode: Up/Down moves Top <-> Bottom; Left/Right moves Left <-> Center <-> Right.
///   - Standard/Full mode: Arrow keys move the telemetry card across all 4 corners.
/// - Hold F9 + `+`/`-`/`0` (main or numpad, while visible): step scale up/down or reset to 100%.
/// Never wraps around edges and never cycles mode when F9 is released after a chord.
///
/// The title is not given F9, nor chord keys consumed by an F9 chord.
fn perf_key(mut keys: Vec<KeyState>) -> Vec<KeyState> {
    use std::sync::atomic::{AtomicBool, AtomicU16};
    use larp_gpu::overlay::Direction;

    const F9: u8 = 0x78;
    #[derive(Clone, Copy)]
    enum Action {
        Move(Direction),
        ScaleUp,
        ScaleDown,
        ScaleReset,
    }
    const CHORDS: [(u8, u16, Action); 10] = [
        (0x25, 1 << 0, Action::Move(Direction::Left)),
        (0x26, 1 << 1, Action::Move(Direction::Up)),
        (0x27, 1 << 2, Action::Move(Direction::Right)),
        (0x28, 1 << 3, Action::Move(Direction::Down)),
        (0xBB, 1 << 4, Action::ScaleUp),    // VK_OEM_PLUS (`=`/`+`)
        (0x6B, 1 << 5, Action::ScaleUp),    // VK_ADD (numpad `+`)
        (0xBD, 1 << 6, Action::ScaleDown),  // VK_OEM_MINUS (`-`)
        (0x6D, 1 << 7, Action::ScaleDown),  // VK_SUBTRACT (numpad `-`)
        (0x30, 1 << 8, Action::ScaleReset), // `0`
        (0x60, 1 << 9, Action::ScaleReset), // VK_NUMPAD0
    ];

    static F9_HELD: AtomicBool = AtomicBool::new(false);
    static CHORD_USED: AtomicBool = AtomicBool::new(false);
    static CHORDS_HELD: AtomicU16 = AtomicU16::new(0);
    static SWALLOW_CHORDS: AtomicU16 = AtomicU16::new(0);

    let f9 = keys.iter().any(|k| k.virtual_key == F9);
    let was_f9 = F9_HELD.swap(f9, Ordering::Relaxed);

    let mut chords_now = 0u16;
    for &(vk, bit, _) in &CHORDS {
        if keys.iter().any(|k| k.virtual_key == vk) {
            chords_now |= bit;
        }
    }

    let mut strip_chords = 0u16;
    if f9 {
        if !was_f9 {
            CHORD_USED.store(false, Ordering::Relaxed);
        }
        if larp_gpu::overlay::perf::is_shown() {
            let prev = CHORDS_HELD.swap(chords_now, Ordering::Relaxed);
            let pressed = chords_now & !prev;
            if pressed != 0 {
                for &(_, bit, action) in &CHORDS {
                    if pressed & bit != 0 {
                        match action {
                            Action::Move(dir) => {
                                larp_gpu::overlay::perf::move_in(dir);
                            }
                            Action::ScaleUp => {
                                larp_gpu::overlay::perf::step_scale(1);
                            }
                            Action::ScaleDown => {
                                larp_gpu::overlay::perf::step_scale(-1);
                            }
                            Action::ScaleReset => {
                                larp_gpu::overlay::perf::reset_scale();
                            }
                        }
                    }
                }
                CHORD_USED.store(true, Ordering::Relaxed);
            }
            strip_chords = chords_now;
        } else {
            CHORDS_HELD.store(0, Ordering::Relaxed);
        }
    } else {
        if was_f9 {
            let prev_chords = CHORDS_HELD.swap(0, Ordering::Relaxed);
            let used = CHORD_USED.swap(false, Ordering::Relaxed);
            if used {
                SWALLOW_CHORDS.store(prev_chords & chords_now, Ordering::Relaxed);
            } else {
                larp_gpu::overlay::perf::cycle();
            }
        }
        let swallow = SWALLOW_CHORDS.load(Ordering::Relaxed);
        if swallow != 0 {
            let remaining = swallow & chords_now;
            SWALLOW_CHORDS.store(remaining, Ordering::Relaxed);
            strip_chords = remaining;
        }
    }

    keys.retain(|k| {
        if k.virtual_key == F9 {
            return false;
        }
        if strip_chords != 0 {
            for &(vk, bit, _) in &CHORDS {
                if k.virtual_key == vk && strip_chords & bit != 0 {
                    return false;
                }
            }
        }
        true
    });
    keys
}

/// Diagnostics: F7 captures the next frame with its targets
/// (`larp_gpu::capture::key`); F8, while the pass recorder is on
/// (`larp_gpu::passrec`), starts or stops its continuous recording. The
/// title is not given a key taken here.
#[cfg(feature = "diagnostics")]
fn record_keys(mut keys: Vec<KeyState>) -> Vec<KeyState> {
    const KEYS: [u8; 2] = [0x76, 0x77];
    static HELD: [std::sync::atomic::AtomicBool; 2] = [const { std::sync::atomic::AtomicBool::new(false) }; 2];
    let taken = [true, larp_gpu::passrec::on()];
    for (i, key) in KEYS.into_iter().enumerate() {
        if !taken[i] {
            continue;
        }
        let held = keys.iter().any(|k| k.virtual_key == key);
        if HELD[i].swap(held, Ordering::Relaxed) != held && held {
            if i == 0 {
                larp_gpu::capture::key();
            } else {
                larp_gpu::passrec::key();
            }
        }
    }
    keys.retain(|k| !KEYS.iter().zip(taken).any(|(&key, taken)| taken && k.virtual_key == key));
    keys
}

/// The settings menu's share of a poll (`crate::settings`): the actions
/// held on the host's pads and keyboard. While the menu takes the input
/// (or swallows held buttons right after closing) `suppressed` is true and
/// the title gets pads at rest and no keys or mouse actions.
fn menu_input(
    pads: [Option<PadState>; PADS],
    keys: Vec<KeyState>,
) -> ([Option<PadState>; PADS], Vec<KeyState>, bool) {
    use crate::settings as menu;
    // Virtual keys: F10, the arrows and W, A, S, D, Enter and Space, Escape,
    // Tab, Page Up, Page Down.
    const KEYS: [(u8, u32); 15] = [
        (0x79, menu::TOGGLE),
        (0x26, menu::UP),
        (0x28, menu::DOWN),
        (0x25, menu::LEFT),
        (0x27, menu::RIGHT),
        (0x57, menu::UP),
        (0x53, menu::DOWN),
        (0x41, menu::LEFT),
        (0x44, menu::RIGHT),
        (0x0D, menu::CONFIRM),
        (0x20, menu::CONFIRM),
        (0x1B, menu::BACK),
        (0x09, menu::NEXT_PAGE),
        (0x21, menu::PREV_PAGE),
        (0x22, menu::NEXT_PAGE),
    ];
    const BUTTONS: [(u32, u32); 8] = [
        (UP, menu::UP),
        (DOWN, menu::DOWN),
        (LEFT, menu::LEFT),
        (RIGHT, menu::RIGHT),
        (A, menu::CONFIRM),
        (B, menu::BACK),
        (LEFT_SHOULDER, menu::PREV_PAGE),
        (RIGHT_SHOULDER, menu::NEXT_PAGE),
    ];
    let mut held = KEYS
        .iter()
        .filter(|(vk, _)| keys.iter().any(|k| k.virtual_key == *vk))
        .fold(0, |all, (_, action)| all | action);
    // The pad's chord for F10: View and Menu together (neither has a menu
    // action of its own, so closing the menu cannot flip pages).
    const TOGGLE_CHORD: u32 = VIEW | MENU;
    for pad in pads.iter().flatten() {
        if pad.buttons & TOGGLE_CHORD == TOGGLE_CHORD {
            held |= menu::TOGGLE;
        }
        held |= BUTTONS.iter().filter(|(bit, _)| pad.buttons & bit != 0).fold(0, |all, (_, action)| all | action);
        // The left stick as a d-pad.
        for (on, action) in [(pad.left_y > 0.5, menu::UP), (pad.left_y < -0.5, menu::DOWN), (pad.left_x < -0.5, menu::LEFT), (pad.left_x > 0.5, menu::RIGHT)] {
            if on {
                held |= action;
            }
        }
    }
    let mut raw: Vec<u8> = keys.iter().map(bindings::pad_key).collect();
    let mouse_vks = if crate::settings::menu_open() {
        mouse::pressed_vks_for_menu()
    } else {
        Vec::new()
    };
    raw.extend_from_slice(&mouse_vks);
    let anything = !keys.is_empty()
        || !mouse_vks.is_empty()
        || mouse::any_button_down()
        || pads.iter().flatten().any(PadState::pressed);
    if menu::input(held, anything, &raw) {
        (pads.map(|p| p.map(|_| PadState::default())), Vec::new(), true)
    } else {
        (pads, keys, false)
    }
}

/// Keys ignored when waiting for "Press any button to continue" on the boot
/// screen: modifiers, system keys, and overlay toggles.
fn is_boot_ignored_key(vk: u8) -> bool {
    matches!(
        vk,
        0x10..=0x12 // Shift, Ctrl, Alt
            | 0x14 // Caps Lock
            | 0x2C // Print Screen
            | 0x5B..=0x5D // Win / Apps
            | 0x78..=0x79 // F9, F10
            | 0x90..=0x91 // Num Lock, Scroll Lock
            | 0xA0..=0xA5 // L/R Shift, Ctrl, Alt
    )
}

/// Consume F9 (and its recognized arrow/scale chord partners), F10, and
/// View+Menu shortcuts during boot and keep swallowing any shortcut or chord
/// partner held during boot until a poll observes it released, so held
/// shortcuts never dismiss Ready or leak to the title/overlay on boot exit.
fn consume_boot_shortcuts(
    mut pads: [Option<PadState>; PADS],
    mut keys: Vec<KeyState>,
    boot_active: bool,
) -> ([Option<PadState>; PADS], Vec<KeyState>) {
    static HELD_F9: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    static HELD_F10: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    static HELD_COMBO: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    static HELD_F9_CHORDS: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(0);

    const VK_F9: u8 = 0x78;
    const VK_F10: u8 = 0x79;
    const MENU_COMBO: u32 = VIEW | MENU;
    // Matches `perf_key::CHORDS` (arrows, +/-, 0, numpad +/-/0).
    const F9_CHORD_KEYS: [(u8, u16); 10] = [
        (0x25, 1 << 0), // Left
        (0x26, 1 << 1), // Up
        (0x27, 1 << 2), // Right
        (0x28, 1 << 3), // Down
        (0xBB, 1 << 4), // VK_OEM_PLUS
        (0x6B, 1 << 5), // VK_ADD
        (0xBD, 1 << 6), // VK_OEM_MINUS
        (0x6D, 1 << 7), // VK_SUBTRACT
        (0x30, 1 << 8), // '0'
        (0x60, 1 << 9), // VK_NUMPAD0
    ];
    let chord_bit = |vk: u8| -> u16 {
        for &(c_vk, bit) in &F9_CHORD_KEYS {
            if c_vk == vk {
                return bit;
            }
        }
        0
    };

    let f9_down = keys.iter().any(|k| k.virtual_key == VK_F9);
    let f10_down = keys.iter().any(|k| k.virtual_key == VK_F10);
    let any_combo_btn = pads.iter().flatten().any(|p| p.buttons & MENU_COMBO != 0);
    let mut chords_now = 0u16;
    for k in &keys {
        chords_now |= chord_bit(k.virtual_key);
    }

    if boot_active {
        // Update latches on every observed state so shortcuts pressed AND released
        // during boot clear before exit, while shortcuts still held at exit remain
        // swallowed until released. Always strip VIEW and MENU during boot so a
        // staggered VIEW -> MENU chord press can never dismiss Ready on poll 1.
        // Any F9 chord partner pressed while F9 is held stays suppressed through
        // its own release (even if F9 is released first) so F9+Right / F9+Plus
        // cannot dismiss Ready.
        let mut held_chords = HELD_F9_CHORDS.load(Ordering::Relaxed);
        if f9_down {
            held_chords |= chords_now;
        }
        held_chords &= chords_now;
        HELD_F9_CHORDS.store(held_chords, Ordering::Relaxed);
        HELD_F9.store(f9_down, Ordering::Relaxed);
        HELD_F10.store(f10_down, Ordering::Relaxed);
        HELD_COMBO.store(any_combo_btn, Ordering::Relaxed);
        keys.retain(|k| {
            k.virtual_key != VK_F9
                && k.virtual_key != VK_F10
                && (held_chords & chord_bit(k.virtual_key)) == 0
        });
        if any_combo_btn {
            for p in pads.iter_mut().flatten() {
                p.buttons &= !MENU_COMBO;
            }
        }
        return (pads, keys);
    }

    let swallow_f9 = if HELD_F9.load(Ordering::Relaxed) {
        if !f9_down {
            HELD_F9.store(false, Ordering::Relaxed);
            false
        } else {
            true
        }
    } else {
        false
    };
    let swallow_f10 = if HELD_F10.load(Ordering::Relaxed) {
        if !f10_down {
            HELD_F10.store(false, Ordering::Relaxed);
            false
        } else {
            true
        }
    } else {
        false
    };
    let mut held_chords = HELD_F9_CHORDS.load(Ordering::Relaxed);
    if swallow_f9 {
        held_chords |= chords_now;
    }
    held_chords &= chords_now;
    HELD_F9_CHORDS.store(held_chords, Ordering::Relaxed);
    if swallow_f9 || swallow_f10 || held_chords != 0 {
        keys.retain(|k| {
            (!swallow_f9 || k.virtual_key != VK_F9)
                && (!swallow_f10 || k.virtual_key != VK_F10)
                && (held_chords & chord_bit(k.virtual_key)) == 0
        });
    }
    if HELD_COMBO.load(Ordering::Relaxed) {
        if !any_combo_btn {
            HELD_COMBO.store(false, Ordering::Relaxed);
        } else {
            for p in pads.iter_mut().flatten() {
                p.buttons &= !MENU_COMBO;
            }
        }
    }
    (pads, keys)
}

/// While the layer makes the title's pipelines the title gets pads at
/// rest and no keys (`larp_gpu::pipeline::holding_input`): it stands at
/// its menu, and its world starts with a press made after the last
/// pipeline. The layer's own menu and keys are served before this.
///
/// When the OLED boot screen is active and ready, waits for a fresh button,
/// key, or mouse click, dismisses the boot screen, and passes a brief `A`
/// confirmation through so the title advances past its initial sign-in screen.
fn held_at_menu(
    (mut pads, mut keys, suppressed): ([Option<PadState>; PADS], Vec<KeyState>, bool),
) -> ([Option<PadState>; PADS], Vec<KeyState>, bool) {
    static WAS_PRESSED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    static INJECT_A_UNTIL: Mutex<Option<Instant>> = Mutex::new(None);

    let pad_pressed = pads.iter().flatten().any(|p| p.buttons != 0);
    let alt_held = keys.iter().any(|k| matches!(k.virtual_key, 0x12 | 0xA4 | 0xA5));
    let key_pressed = !alt_held && keys.iter().any(|k| !is_boot_ignored_key(k.virtual_key));
    let mouse_pressed = keyboard_mouse() && mouse::any_button_down();
    let any_continue = pad_pressed || key_pressed || mouse_pressed;

    if suppressed || larp_gpu::pipeline::holding_input() {
        WAS_PRESSED.store(any_continue, Ordering::Relaxed);
        return (pads.map(|p| p.map(|_| PadState::default())), Vec::new(), true);
    }

    if larp_gpu::overlay::boot::is_ready() {
        let prev = WAS_PRESSED.swap(any_continue, Ordering::Relaxed);
        if any_continue && !prev {
            larp_gpu::overlay::boot::dismiss();
            *INJECT_A_UNTIL.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(Instant::now() + Duration::from_millis(120));
        } else {
            return (pads.map(|p| p.map(|_| PadState::default())), Vec::new(), true);
        }
    }

    let injecting = {
        let mut until = INJECT_A_UNTIL.lock().unwrap_or_else(|e| e.into_inner());
        match *until {
            Some(deadline) if Instant::now() < deadline => true,
            Some(_) => {
                *until = None;
                false
            }
            None => false,
        }
    };
    if injecting {
        if let Some(pad) = pads.iter_mut().flatten().next() {
            pad.buttons |= A;
        } else if !keys.iter().any(|k| k.virtual_key == 0x0D) {
            keys.push(KeyState {
                scan_code: 0x1C,
                code_point: 0,
                virtual_key: 0x0D,
                dead_key: false,
            });
        }
    }

    (pads, keys, false)
}

#[repr(C)]
struct Table<const N: usize>([*const (); N]);
// SAFETY: function addresses only.
unsafe impl<const N: usize> Sync for Table<N> {}

/// The input object; one per hub.
#[repr(C)]
pub struct Object {
    vtable: &'static Table<22>,
    hub: *const Hub,
}

#[repr(C)]
pub struct Device {
    vtable: &'static Table<21>,
    hub: *const Hub,
    index: usize,
    info: DeviceInfo,
}

/// What a device says about itself. The title reads `id` (+0x20); the rest
/// follows the public layout and is zero where we have nothing to say.
#[repr(C)]
#[derive(Default)]
#[allow(dead_code)] // read by title code
struct DeviceInfo {
    size: u32,
    vendor: u16,
    product: u16,
    revision: u16,
    interface: u8,
    collection: u8,
    usage: [u16; 2],
    versions: [u16; 8],
    id: [u8; 32],
    root_id: [u8; 32],
    family: i32,
    capabilities: u32,
    supported_input: u32,
    rumble_motors: u32,
    /// Counts and optional detail pointers.
    rest: [u64; 26],
}

const _: () = assert!(std::mem::offset_of!(DeviceInfo, id) == 0x20);

fn kind(index: usize) -> u32 {
    if index == KEYBOARD {
        KEYBOARD_KIND
    } else {
        GAMEPAD_KIND
    }
}

impl Device {
    fn new(index: usize) -> Device {
        let mut id = [0; 32];
        id[..4].copy_from_slice(b"larp");
        id[31] = index as u8 + 1;
        let info = DeviceInfo {
            size: size_of::<DeviceInfo>() as u32,
            id,
            root_id: id,
            supported_input: kind(index),
            // Low and high frequency.
            rumble_motors: if index < PADS { 0x3 } else { 0 },
            ..Default::default()
        };
        Device {
            vtable: &DEVICE,
            hub: std::ptr::null(),
            index,
            info,
        }
    }

    fn hub(&self) -> &'static Hub {
        // SAFETY: set by `Hub::new`; hubs are never freed.
        unsafe { &*self.hub }
    }
}

#[derive(PartialEq)]
enum Value {
    Pad(PadState),
    Keys(Vec<KeyState>),
}

#[repr(C)]
pub struct Reading {
    vtable: &'static Table<25>,
    refs: AtomicU32,
    device: *const Device,
    sequence: u64,
    timestamp: u64,
    value: Value,
}

impl Reading {
    fn kind(&self) -> u32 {
        match self.value {
            Value::Pad(_) => GAMEPAD_KIND,
            Value::Keys(_) => KEYBOARD_KIND,
        }
    }
}

/// A counted reference to a reading.
struct Ref(NonNull<Reading>);

impl Ref {
    fn new(reading: Reading) -> Ref {
        Ref(NonNull::from(Box::leak(Box::new(reading))))
    }

    /// Another reference, for the title.
    fn share(&self) -> *const Reading {
        reading_add_ref(self.0.as_ptr());
        self.0.as_ptr()
    }
}

impl Deref for Ref {
    type Target = Reading;
    fn deref(&self) -> &Reading {
        // SAFETY: we hold a reference, so it is alive.
        unsafe { self.0.as_ref() }
    }
}

impl Drop for Ref {
    fn drop(&mut self) {
        reading_release(self.0.as_ptr());
    }
}

type DeviceCallback = extern "system" fn(u64, *mut c_void, *const Device, u64, u32, u32);

#[derive(Clone, Copy)]
struct Registration {
    token: u64,
    /// One device's address, or 0 for any.
    device: usize,
    kind: u32,
    status: u32,
    context: usize,
    callback: DeviceCallback,
}

impl Registration {
    fn matches(&self, devices: &[Device; DEVICES], index: usize) -> bool {
        kind(index) & self.kind != 0
            && (self.device == 0 || self.device == &devices[index] as *const Device as usize)
    }

    fn event(&self, device: usize, timestamp: u64, current: u32, previous: u32) -> Event {
        Event {
            registration: *self,
            device,
            timestamp,
            current,
            previous,
        }
    }
}

struct Event {
    registration: Registration,
    device: usize,
    timestamp: u64,
    current: u32,
    previous: u32,
}

#[derive(Default)]
struct Slot {
    connected: bool,
    sequence: u64,
    history: VecDeque<Ref>,
}

struct State {
    slots: [Slot; DEVICES],
    callbacks: Vec<Registration>,
    /// Asynchronous enumerations, delivered by the next poll.
    pending: Vec<Event>,
    /// Device callbacks running now: token and thread.
    running: Vec<(u64, ThreadId)>,
    /// Per pad slot and the stand-in pad: the keyboard's and mouse's
    /// presses the title has not read yet.
    taps: [taps::Taps; FALLBACK + 1],
}

pub struct Hub {
    object: Object,
    devices: [Device; DEVICES],
    /// Apart from the state: XInput can be slow, and the title reads
    /// readings every frame.
    source: Mutex<Box<dyn Source>>,
    /// Sets motor speeds on the host; taken by the rumble thread alone.
    rumbler: Mutex<Rumbler>,
    /// The motor levels the title asked for last on each pad and the rumble
    /// thread has not set yet: [`RUMBLE_SET`], the low motor's level << 16,
    /// the high's.
    rumble: [AtomicU64; PADS],
    state: Mutex<State>,
    /// A device callback returned.
    returned: Condvar,
}

fn lock<T: ?Sized>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

// SAFETY: the back pointers are set before the hub is shared and never
// change; what changes sits behind the mutex or is atomic.
unsafe impl Send for Hub {}
// SAFETY: as above.
unsafe impl Sync for Hub {}

static START: LazyLock<Instant> = LazyLock::new(Instant::now);

/// Microseconds, the clock of every timestamp we hand out.
fn now() -> u64 {
    START.elapsed().as_micros() as u64
}

impl Hub {
    fn new(source: Box<dyn Source>) -> &'static Hub {
        let hub = Box::into_raw(Box::new(Hub {
            object: Object {
                vtable: &INPUT,
                hub: std::ptr::null(),
            },
            devices: std::array::from_fn(Device::new),
            rumbler: Mutex::new(source.rumbler()),
            rumble: [const { AtomicU64::new(0) }; PADS],
            source: Mutex::new(source),
            state: Mutex::new(State {
                slots: Default::default(),
                callbacks: Vec::new(),
                pending: Vec::new(),
                running: Vec::new(),
                taps: Default::default(),
            }),
            returned: Condvar::new(),
        }));
        // SAFETY: just allocated and never freed; nothing else sees it yet.
        unsafe {
            (*hub).object.hub = hub;
            for device in &mut (*hub).devices {
                device.hub = hub;
            }
            &*hub
        }
    }

    /// A hub over the host's input, polled from now on.
    fn start(source: Box<dyn Source>) -> &'static Hub {
        let hub = Hub::new(source);
        larp_gpu::on_every_report(stats::report);
        larp_gpu::queue::on_present(stats::presented);
        hub.poll();
        std::thread::spawn(move || {
            larp_tracy::thread_name("gameinput: poll");
            super::placement::title_thread();
            loop {
                std::thread::sleep(POLL);
                hub.poll();
            }
        });
        std::thread::spawn(move || {
            larp_tracy::thread_name("gameinput: rumble");
            loop {
                std::thread::sleep(POLL);
                hub.rumble();
            }
        });
        hub
    }

    /// Sets on the host the motor levels the title asked for since the last
    /// time, the newest per pad.
    fn rumble(&self) {
        for (slot, wanted) in self.rumble.iter().enumerate() {
            let wanted = wanted.swap(0, Ordering::Relaxed);
            if wanted & RUMBLE_SET != 0 {
                (lock(&self.rumbler))(slot, (wanted >> 16) as u16, wanted as u16);
            }
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    /// Reads the host once; device callbacks run on the calling thread.
    fn poll(&self) {
        stats::poll_begins();
        mouse::begin_poll();
        let (pads, families, keys) = {
            let asked = Instant::now();
            let mut source = lock(&self.source);
            let wait = asked.elapsed();
            let mut pads = [None; PADS];
            let mut families = [arbiter::PadFamily::Xbox; PADS];
            for slot in 0..PADS {
                if let Some((pad, family)) = source.pad(slot) {
                    pads[slot] = Some(pad);
                    families[slot] = family;
                }
            }
            let typed = Instant::now();
            let keys = source.keys();
            stats::poll_host(wait, typed.elapsed());
            (pads, families, keys)
        };
        let mut has_xbox = false;
        let mut has_ps = false;
        for (slot, pad) in pads.iter().enumerate() {
            if pad.is_some() {
                match families[slot] {
                    arbiter::PadFamily::Xbox => has_xbox = true,
                    arbiter::PadFamily::PlayStation => has_ps = true,
                }
            }
        }
        arbiter::update_connected_pads(has_xbox, has_ps);
        #[cfg(feature = "diagnostics")]
        let keys = record_keys(keys);
        // Boot screen is exclusive: suppress F9 HUD & F10/View+Menu shortcuts
        // during boot and through release after boot exits, while still letting
        // normal continue presses dismiss Ready boot.
        let boot_active = larp_gpu::overlay::boot::active();
        let (pads, keys) = consume_boot_shortcuts(pads, keys, boot_active);
        let (pads, keys, suppressed) = if boot_active {
            (pads, keys, false)
        } else {
            menu_input(pads, perf_key(keys))
        };
        // The layer's menu has had the input; what the title does not take
        // reaches nothing after it (the boot screen's continue press
        // included).
        let (pads, keys) = title_input(input_method(), pads, keys);
        let (pads, keys, suppressed) = held_at_menu((pads, keys, suppressed));
        mouse::sync_capture(crate::settings::menu_open(), radial::menu_or_paused());
        let events = self
            .state()
            .poll(&self.devices, pads, families, keys, suppressed);
        stats::polled();
        self.deliver(events);
    }

    /// Runs callbacks, never under our lock: they call back into us. One
    /// unregistered since the event was taken does not run, and
    /// `UnregisterCallback` waits for one that runs.
    fn deliver(&self, events: Vec<Event>) {
        let me = std::thread::current().id();
        for e in events {
            let r = e.registration;
            {
                let mut state = self.state();
                if !state.callbacks.iter().any(|c| c.token == r.token) {
                    continue;
                }
                state.running.push((r.token, me));
            }
            (r.callback)(
                r.token,
                r.context as *mut c_void,
                &self.devices[e.device],
                e.timestamp,
                e.current,
                e.previous,
            );
            let mut state = self.state();
            if let Some(i) = state.running.iter().position(|&x| x == (r.token, me)) {
                state.running.swap_remove(i);
            }
            self.returned.notify_all();
        }
    }

    fn index(&self, device: *const Device) -> Option<usize> {
        self.devices.iter().position(|d| std::ptr::eq(d, device))
    }
}

impl State {
    fn poll(
        &mut self,
        devices: &[Device; DEVICES],
        pads: [Option<PadState>; PADS],
        families: [arbiter::PadFamily; PADS],
        keys: Vec<KeyState>,
        suppressed: bool,
    ) -> Vec<Event> {
        let now = now();
        let mut events = std::mem::take(&mut self.pending);
        let any_pad = pads.iter().any(Option::is_some);
        let method = input_method();
        // Skip arbiter updates and mouse/keyboard gameplay bindings while the
        // F10 overlay or pipeline gate is suppressing title input.
        let typed = if suppressed {
            PadState::default()
        } else {
            if method != InputMethod::KeyboardMouse {
                for (slot, pad) in pads.iter().enumerate() {
                    if let Some(pad) = pad {
                        arbiter::note_pad(families[slot], pad);
                        aim::note_pad(pad);
                    }
                }
            }
            // The mouse too: `fallback` reads its buttons and wheel.
            if method != InputMethod::Controller {
                fallback(&keys)
            } else {
                PadState::default()
            }
        };
        // Taps keep a press the title has not read yet (`taps`); they
        // start over while the keys and mouse reach no pad.
        let tapped = !suppressed && method != InputMethod::Controller;
        let fallback = (!any_pad).then(PadState::default);
        for (slot, pad) in pads.into_iter().chain([fallback]).enumerate() {
            let keys = self.taps[slot].poll(typed, tapped && pad.is_some(), now);
            let pad = pad.map(|p| with_keys(p, &keys));
            self.update(devices, slot, pad.map(Value::Pad), now, &mut events);
        }
        self.update(devices, KEYBOARD, Some(Value::Keys(keys)), now, &mut events);
        events
    }

    /// Records a device's state: a reading when it changed, callbacks when
    /// the device came or went.
    fn update(
        &mut self,
        devices: &[Device; DEVICES],
        index: usize,
        value: Option<Value>,
        now: u64,
        events: &mut Vec<Event>,
    ) {
        let slot = &mut self.slots[index];
        let was = slot.connected;
        slot.connected = value.is_some();
        if let Some(value) = value
            && (!was || slot.history.back().is_none_or(|r| r.value != value))
        {
            slot.sequence += 1;
            if let Value::Pad(pad) = &value {
                stats::changed(index, slot.sequence, now, pad);
            }
            if slot.history.len() == HISTORY {
                slot.history.pop_front();
            }
            slot.history.push_back(Ref::new(Reading {
                vtable: &READING,
                refs: AtomicU32::new(1),
                device: &devices[index],
                sequence: slot.sequence,
                timestamp: now,
                value,
            }));
        }
        if was != slot.connected {
            tracing::debug!(device = index, connected = !was, "input device: connection changed");
            let (current, previous) = if was {
                (0, STATUS_CONNECTED)
            } else {
                (STATUS_CONNECTED, 0)
            };
            events.extend(
                self.callbacks
                    .iter()
                    .filter(|r| r.matches(devices, index) && r.status & STATUS_CONNECTED != 0)
                    .map(|r| r.event(index, now, current, previous)),
            );
        }
    }
}

/// The host's input: pads from SDL when it starts, else from XInput; the
/// keyboard either way.
fn host() -> Box<dyn Source> {
    match sdl::start() {
        Ok(sdl) => sdl,
        Err(why) => {
            tracing::warn!("host pads: from XInput, which sees no DualShock 4 or DualSense: {why}");
            Box::new(host::Host::default())
        }
    }
}

static HUB: LazyLock<&'static Hub> = LazyLock::new(|| Hub::start(script::wrap(sony_hid::wrap(host()))));

type This = *const Object;
type Out = *mut *const c_void;

/// The DLL's only export (ordinal 1): the input object, static and shared.
pub extern "system" fn GameInputCreate(out: *mut This) -> HRESULT {
    tracing::debug!("GameInputCreate: called");
    if out.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: checked non-null; the title passes room for a pointer.
    unsafe { out.write(&HUB.object) };
    S_OK
}

fn hub(this: This) -> &'static Hub {
    // SAFETY: `this` is a hub's object; hubs are never freed.
    unsafe { &*(*this).hub }
}

/// Clears a COM out pointer and returns `hr`.
fn fail(out: Out, hr: HRESULT) -> HRESULT {
    if !out.is_null() {
        // SAFETY: checked non-null; the title passes room for a pointer.
        unsafe { out.write(std::ptr::null()) };
    }
    hr
}

/// Gives the title a reference to `reading`, or fails as with none.
fn hand(out: Out, reading: Option<&Ref>) -> HRESULT {
    match reading {
        _ if out.is_null() => E_INVALIDARG,
        Some(reading) => {
            // SAFETY: checked non-null; the title passes room for a pointer.
            unsafe { out.write(reading.share().cast()) };
            S_OK
        }
        None => fail(out, READING_NOT_FOUND),
    }
}

extern "system" fn no_interface(_: *const c_void, _iid: *const c_void, out: Out) -> HRESULT {
    tracing::warn!("input: QueryInterface not implemented");
    fail(out, E_NOINTERFACE)
}
/// The input object and devices live as long as the process.
extern "system" fn add_ref(_: *const c_void) -> u32 {
    1
}

extern "system" fn timestamp(_: This) -> u64 {
    stats::timestamp();
    now()
}

extern "system" fn current_reading(
    this: This,
    kind: u32,
    device: *const Device,
    out: Out,
) -> HRESULT {
    let hub = hub(this);
    stats::call(stats::Call::Current, hub.index(device));
    let mut state = hub.state();
    let newest = |i: usize| {
        state.slots[i]
            .history
            .back()
            .filter(|r| r.kind() & kind != 0)
    };
    let found = if device.is_null() {
        (0..DEVICES)
            .filter(|&i| state.slots[i].connected)
            .filter_map(newest)
            .max_by_key(|r| r.timestamp)
    } else {
        match hub.index(device) {
            None => return fail(out, E_INVALIDARG),
            Some(i) if !state.slots[i].connected => return fail(out, DEVICE_DISCONNECTED),
            Some(i) => newest(i),
        }
    };
    tracing::trace!(
        kind = format_args!("{kind:#x}"),
        device = ?hub.index(device),
        sequence = found.map(|r| r.sequence),
        "input: current reading"
    );
    counted(&state, hub.index(device), found, true);
    // A pad's reading the title got: the presses it shows are read (`taps`).
    let seen = found.and_then(|r| match r.value {
        Value::Pad(p) => Some((hub.index(r.device)?, p)),
        _ => None,
    });
    let result = hand(out, found);
    if result == S_OK
        && let Some((slot, pad)) = seen
    {
        state.taps[slot].read(pad);
    }
    result
}

/// Counts what a reading call on `device` answers (`stats`).
fn counted(state: &State, device: Option<usize>, found: Option<&Ref>, current: bool) {
    match found {
        Some(r) if matches!(r.value, Value::Pad(_)) => {
            // SAFETY: our readings name one of the hub's devices.
            let index = unsafe { (*r.device).index };
            let newest = state.slots[index].sequence;
            stats::pad_reading(index, r.sequence, r.timestamp, newest, current);
        }
        Some(_) => {}
        None => stats::failed(device, false),
    }
}

/// The reading after (`forward`) or before `reference` on its device.
fn relative(
    this: This,
    reference: *const Reading,
    kind: u32,
    device: *const Device,
    out: Out,
    forward: bool,
) -> HRESULT {
    if reference.is_null() {
        return fail(out, E_INVALIDARG);
    }
    let hub = hub(this);
    // SAFETY: a reading we handed out and the title still holds.
    let reference = unsafe { &*reference };
    let call = if forward {
        stats::Call::Next
    } else {
        stats::Call::Previous
    };
    stats::call(call, hub.index(reference.device));
    // shortcut: with no device given only the reference's device is walked,
    // not every device's readings in time order; the title walks
    // only keyboard readings (one device) and the current pad's previous one.
    let Some(index) = hub.index(reference.device) else {
        return fail(out, E_INVALIDARG);
    };
    if !device.is_null() && !std::ptr::eq(device, reference.device) {
        return fail(out, E_INVALIDARG);
    }
    let state = hub.state();
    let history = &state.slots[index].history;
    if history
        .front()
        .is_none_or(|oldest| reference.sequence < oldest.sequence)
    {
        stats::failed(Some(index), true);
        return fail(out, REFERENCE_TOO_OLD);
    }
    let wanted = |r: &&Ref| r.kind() & kind != 0;
    let found = if forward {
        history
            .iter()
            .filter(|r| r.sequence > reference.sequence)
            .find(wanted)
    } else {
        history
            .iter()
            .rev()
            .filter(|r| r.sequence < reference.sequence)
            .find(wanted)
    };
    counted(&state, Some(index), found, false);
    hand(out, found)
}
extern "system" fn next_reading(
    this: This,
    reference: *const Reading,
    kind: u32,
    device: *const Device,
    out: Out,
) -> HRESULT {
    relative(this, reference, kind, device, out, true)
}
extern "system" fn previous_reading(
    this: This,
    reference: *const Reading,
    kind: u32,
    device: *const Device,
    out: Out,
) -> HRESULT {
    relative(this, reference, kind, device, out, false)
}
/// The device's reading at `time`, among those still kept.
extern "system" fn temporal_reading(
    this: This,
    time: u64,
    device: *const Device,
    out: Out,
) -> HRESULT {
    let hub = hub(this);
    stats::call(stats::Call::Temporal, hub.index(device));
    let Some(index) = hub.index(device) else {
        return fail(out, E_INVALIDARG);
    };
    let state = hub.state();
    let history = &state.slots[index].history;
    let found = history.iter().rev().find(|r| r.timestamp <= time);
    counted(&state, Some(index), found, false);
    hand(out, found)
}

static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);

fn token(out: *mut u64) -> HRESULT {
    if !out.is_null() {
        // SAFETY: checked non-null.
        unsafe { out.write(NEXT_TOKEN.fetch_add(1, Ordering::Relaxed)) };
    }
    S_OK
}

// shortcut: reading callbacks never run; the title registers none
// (it polls).
extern "system" fn register_reading(
    _: This,
    _device: *const c_void,
    _kind: u32,
    _threshold: f32,
    _context: *mut c_void,
    _callback: *const c_void,
    out: *mut u64,
) -> HRESULT {
    tracing::warn!("input: reading callbacks are never called");
    token(out)
}

/// Device callbacks run on our poll thread when a device comes or goes.
/// Enumeration reports the devices already there: blocking on the caller's
/// thread before we return (the title registers holding a lock its callback
/// takes again), asynchronous on the next poll.
extern "system" fn register_device(
    this: This,
    device: *const Device,
    kind: u32,
    status: u32,
    enumeration: u32,
    context: *mut c_void,
    callback: Option<DeviceCallback>,
    out: *mut u64,
) -> HRESULT {
    let Some(callback) = callback else {
        return E_INVALIDARG;
    };
    let hub = hub(this);
    let registration = Registration {
        token: NEXT_TOKEN.fetch_add(1, Ordering::Relaxed),
        device: device as usize,
        kind,
        status,
        context: context as usize,
        callback,
    };
    let mut found = Vec::new();
    {
        let mut state = hub.state();
        if enumeration != 0 && status & STATUS_CONNECTED != 0 {
            let now = now();
            found = (0..DEVICES)
                .filter(|&i| state.slots[i].connected && registration.matches(&hub.devices, i))
                .map(|i| registration.event(i, now, STATUS_CONNECTED, 0))
                .collect();
        }
        tracing::debug!(
            kind = format_args!("{kind:#x}"),
            enumeration,
            devices = found.len(),
            "input: device callback registered"
        );
        state.callbacks.push(registration);
        if enumeration == ASYNC_ENUMERATION {
            state.pending.append(&mut found);
        }
    }
    if !out.is_null() {
        // SAFETY: checked non-null.
        unsafe { out.write(registration.token) };
    }
    hub.deliver(found);
    S_OK
}
/// Guide button and keyboard layout callbacks: neither ever changes here.
extern "system" fn register_other(
    _: This,
    _device: *const c_void,
    _context: *mut c_void,
    _callback: *const c_void,
    out: *mut u64,
) -> HRESULT {
    token(out)
}

fn forget(this: This, token: u64) {
    let mut state = hub(this).state();
    state.callbacks.retain(|r| r.token != token);
    state.pending.retain(|e| e.registration.token != token);
}
extern "system" fn stop_callback(this: This, token: u64) {
    forget(this, token);
}
/// Stops the callback, then waits up to `timeout` µs for a call of it that
/// is running; false on time-out, or from inside that callback (it cannot
/// wait for itself), as documented. Either way it is never called again.
extern "system" fn unregister_callback(this: This, token: u64, timeout: u64) -> bool {
    forget(this, token);
    let hub = hub(this);
    let me = std::thread::current().id();
    let deadline = Instant::now().checked_add(Duration::from_micros(timeout));
    let mut state = hub.state();
    loop {
        let running = state.running.iter().filter(|r| r.0 == token);
        if running.clone().any(|r| r.1 == me) {
            return false;
        }
        if running.count() == 0 {
            return true;
        }
        state = match deadline {
            None => hub.returned.wait(state).unwrap_or_else(PoisonError::into_inner),
            Some(deadline) => {
                let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                    return false;
                };
                let waited = hub.returned.wait_timeout(state, left);
                waited.unwrap_or_else(PoisonError::into_inner).0
            }
        };
    }
}

/// Dispatcher and aggregate device: no title of ours asks for them.
extern "system" fn create_dispatcher(_: This, out: Out) -> HRESULT {
    tracing::warn!("input: dispatcher not implemented");
    fail(out, E_NOTIMPL)
}
extern "system" fn create_aggregate(_: This, _kind: u32, out: Out) -> HRESULT {
    tracing::warn!("input: aggregate device not implemented");
    fail(out, E_NOTIMPL)
}
extern "system" fn find_by_id(this: This, id: *const [u8; 32], out: Out) -> HRESULT {
    if id.is_null() || out.is_null() {
        return fail(out, E_INVALIDARG);
    }
    // SAFETY: checked non-null; the title passes a device id.
    let id = unsafe { &*id };
    match hub(this).devices.iter().find(|d| d.info.id == *id) {
        Some(device) => {
            // SAFETY: checked non-null.
            unsafe { out.write((device as *const Device).cast()) };
            S_OK
        }
        None => fail(out, DEVICE_NOT_FOUND),
    }
}
/// Lookup by object, platform handle or platform string: our devices have
/// none of these.
extern "system" fn find_device(_: This, _value: *const c_void, out: Out) -> HRESULT {
    fail(out, DEVICE_NOT_FOUND)
}
extern "system" fn enable_oem_device(
    _: This,
    _vendor: u16,
    _product: u16,
    _interface: u8,
    _collection: u8,
) -> HRESULT {
    S_OK
}
extern "system" fn set_focus_policy(_: This, _policy: u32) {}

static INPUT: Table<22> = Table([
    no_interface as *const (),        // 0x00
    add_ref as *const (),             // 0x08 AddRef
    add_ref as *const (),             // 0x10 Release
    timestamp as *const (),           // 0x18
    current_reading as *const (),     // 0x20
    next_reading as *const (),        // 0x28
    previous_reading as *const (),    // 0x30
    temporal_reading as *const (),    // 0x38
    register_reading as *const (),    // 0x40
    register_device as *const (),     // 0x48
    register_other as *const (),      // 0x50 guide button
    register_other as *const (),      // 0x58 keyboard layout
    stop_callback as *const (),       // 0x60
    unregister_callback as *const (), // 0x68
    create_dispatcher as *const (),   // 0x70
    create_aggregate as *const (),    // 0x78
    find_by_id as *const (),          // 0x80
    find_device as *const (),         // 0x88 by object
    find_device as *const (),         // 0x90 by platform handle
    find_device as *const (),         // 0x98 by platform string
    enable_oem_device as *const (),   // 0xa0
    set_focus_policy as *const (),    // 0xa8
]);

extern "system" fn device_info(this: *const Device) -> *const DeviceInfo {
    // SAFETY: one of our devices.
    unsafe { &(*this).info }
}
extern "system" fn device_status(this: *const Device) -> u32 {
    // SAFETY: one of our devices.
    let device = unsafe { &*this };
    if device.hub().state().slots[device.index].connected {
        STATUS_CONNECTED
    } else {
        0
    }
}
// shortcut: trigger motors are dropped. XInput has none; SDL drives them
// (`SDL_RumbleGamepadTriggers`) on pads that have them, and is not asked to.
// The title sends trigger levels in slot 0x50.
extern "system" fn set_rumble(this: *const Device, params: *const [f32; 4]) {
    // SAFETY: one of our devices.
    let device = unsafe { &*this };
    if device.index >= PADS {
        return;
    }
    let [low, high, ..] = if params.is_null() {
        [0.0; 4]
    } else {
        // SAFETY: checked non-null; four motor levels.
        unsafe { *params }
    };
    // A controller the title does not read does not rumble either.
    let on = if controllers() { 1.0 } else { 0.0 };
    let speed = |level: f32| (level.clamp(0.0, 1.0) * on * f32::from(u16::MAX)) as u16;
    // The call returns at once, as the API's does: the levels are left for
    // the rumble thread, which sets the newest on the host. The title calls
    // this from its input update; the host's call can block, and under the
    // source's lock it held up the readings as well.
    let asked = Instant::now();
    let wanted = RUMBLE_SET | u64::from(speed(low)) << 16 | u64::from(speed(high));
    device.hub().rumble[device.index].store(wanted, Ordering::Relaxed);
    stats::rumble(asked.elapsed());
}

const RUMBLE_SET: u64 = 1 << 32;
extern "system" fn unsupported<const SLOT: usize>(_: *const c_void) -> HRESULT {
    tracing::warn!(
        slot = format_args!("{SLOT:#x}"),
        "input device: method not implemented"
    );
    E_NOTIMPL
}

static DEVICE: Table<21> = Table([
    no_interface as *const (),        // 0x00
    add_ref as *const (),             // 0x08 AddRef
    add_ref as *const (),             // 0x10 Release
    device_info as *const (),         // 0x18
    device_status as *const (),       // 0x20
    unsupported::<0x28> as *const (), // battery
    unsupported::<0x30> as *const (), // force feedback
    unsupported::<0x38> as *const (), //
    unsupported::<0x40> as *const (), //
    unsupported::<0x48> as *const (), // haptics
    set_rumble as *const (),          // 0x50
    unsupported::<0x58> as *const (), // input synchronization
    unsupported::<0x60> as *const (), //
    unsupported::<0x68> as *const (), // power off
    unsupported::<0x70> as *const (), // raw device access
    unsupported::<0x78> as *const (), //
    unsupported::<0x80> as *const (), //
    unsupported::<0x88> as *const (), //
    unsupported::<0x90> as *const (), //
    unsupported::<0x98> as *const (), //
    unsupported::<0xa0> as *const (), //
]);

fn reading<'a>(this: *const Reading) -> &'a Reading {
    // SAFETY: a reading we handed out and the title still holds.
    unsafe { &*this }
}
extern "system" fn reading_add_ref(this: *const Reading) -> u32 {
    reading(this).refs.fetch_add(1, Ordering::Relaxed) + 1
}
extern "system" fn reading_release(this: *const Reading) -> u32 {
    let left = reading(this).refs.fetch_sub(1, Ordering::AcqRel) - 1;
    if left == 0 {
        // SAFETY: the last reference is gone; `Ref::new` boxed it.
        drop(unsafe { Box::from_raw(this.cast_mut()) });
    }
    left
}
extern "system" fn input_kind(this: *const Reading) -> u32 {
    reading(this).kind()
}
extern "system" fn sequence_number(this: *const Reading, kind: u32) -> u64 {
    let reading = reading(this);
    if reading.kind() & kind != 0 {
        reading.sequence
    } else {
        0
    }
}
extern "system" fn reading_timestamp(this: *const Reading) -> u64 {
    reading(this).timestamp
}
extern "system" fn reading_device(this: *const Reading, out: *mut *const Device) {
    if !out.is_null() {
        // SAFETY: checked non-null; devices need no reference.
        unsafe { out.write(reading(this).device) };
    }
}
extern "system" fn key_count(this: *const Reading) -> u32 {
    match &reading(this).value {
        Value::Keys(keys) => keys.len() as u32,
        Value::Pad(_) => 0,
    }
}
extern "system" fn key_state(this: *const Reading, count: u32, out: *mut KeyState) -> u32 {
    let Value::Keys(keys) = &reading(this).value else {
        return 0;
    };
    if out.is_null() {
        return 0;
    }
    let n = keys.len().min(count as usize);
    // SAFETY: the title passes room for `count` keys.
    unsafe { std::ptr::copy_nonoverlapping(keys.as_ptr(), out, n) };
    n as u32
}
extern "system" fn gamepad_state(this: *const Reading, out: *mut PadState) -> bool {
    match &reading(this).value {
        Value::Pad(state) if !out.is_null() => {
            // SAFETY: checked non-null.
            unsafe { out.write(*state) };
            true
        }
        _ => false,
    }
}
/// Kinds our devices do not have: no count, no state.
extern "system" fn nothing(_: *const c_void) -> usize {
    0
}

static READING: Table<25> = Table([
    no_interface as *const (),      // 0x00
    reading_add_ref as *const (),   // 0x08
    reading_release as *const (),   // 0x10
    input_kind as *const (),        // 0x18
    sequence_number as *const (),   // 0x20
    reading_timestamp as *const (), // 0x28
    reading_device as *const (),    // 0x30
    nothing as *const (),           // 0x38 raw report
    nothing as *const (),           // 0x40 controller axes, buttons, switches
    nothing as *const (),           // 0x48
    nothing as *const (),           // 0x50
    nothing as *const (),           // 0x58
    nothing as *const (),           // 0x60
    nothing as *const (),           // 0x68
    key_count as *const (),         // 0x70
    key_state as *const (),         // 0x78
    nothing as *const (),           // 0x80 mouse
    nothing as *const (),           // 0x88 touch
    nothing as *const (),           // 0x90
    nothing as *const (),           // 0x98 motion
    nothing as *const (),           // 0xa0 arcade stick
    nothing as *const (),           // 0xa8 flight stick
    gamepad_state as *const (),     // 0xb0
    nothing as *const (),           // 0xb8 racing wheel
    nothing as *const (),           // 0xc0 UI navigation
]);

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "gameinput",
        dlls: &["gameinput.dll"],
        // Titles import it by ordinal only.
        exports: vec![HleExport {
            name: "#1",
            address: GameInputCreate as *const () as usize,
        }],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn newest(state: &State, index: usize) -> Option<&Value> {
        state.slots[index].history.back().map(|r| &r.value)
    }

    const W: KeyState = KeyState {
        scan_code: 0x11,
        code_point: 0,
        virtual_key: b'W',
        dead_key: false,
    };
    const PAD: PadState = PadState {
        buttons: A,
        left_trigger: 0.0,
        right_trigger: 0.0,
        left_x: 0.5,
        left_y: 0.0,
        right_x: 0.0,
        right_y: 0.0,
    };

    #[test]
    fn each_method_leaves_the_title_its_own_input() {
        let pads = [Some(PAD), None, None, None];
        let (p, k) = title_input(InputMethod::Auto, pads, vec![W]);
        assert_eq!((p, k), (pads, vec![W]));
        let (p, k) = title_input(InputMethod::Controller, pads, vec![W]);
        assert_eq!((p, k), (pads, Vec::new()));
        // The pad stays connected, at rest: the title sees nothing come or go.
        let (p, k) = title_input(InputMethod::KeyboardMouse, pads, vec![W]);
        assert_eq!((p, k), ([Some(PadState::default()), None, None, None], vec![W]));
    }

    #[test]
    fn controller_method_leaves_the_title_pads_alone() {
        let _arbiter = arbiter::TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let _aim = aim::TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let _mouse = mouse::tests::TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        /// Puts the method back however the test ends.
        struct Auto;
        impl Drop for Auto {
            fn drop(&mut self) {
                set_input_method(InputMethod::Auto);
            }
        }
        let devices: [Device; DEVICES] = std::array::from_fn(Device::new);
        let mut state = State {
            slots: Default::default(),
            callbacks: Vec::new(),
            pending: Vec::new(),
            running: Vec::new(),
            taps: Default::default(),
        };
        let families = [arbiter::PadFamily::Xbox; PADS];

        set_input_method(InputMethod::Controller);
        let _auto = Auto;
        let poll = |state: &mut State, pads| {
            let (pads, keys) = title_input(input_method(), pads, vec![W]);
            state.poll(&devices, pads, families, keys, false);
        };
        // A pad: it reads as it is, W held on the keyboard reaches nothing.
        poll(&mut state, [Some(PAD), None, None, None]);
        assert!(newest(&state, 0) == Some(&Value::Pad(PAD)));
        assert!(newest(&state, KEYBOARD) == Some(&Value::Keys(Vec::new())));
        assert!(!state.slots[FALLBACK].connected);
        // No pad: the stand-in pad is there, at rest.
        poll(&mut state, [None; PADS]);
        assert!(newest(&state, FALLBACK) == Some(&Value::Pad(PadState::default())));
        assert!(newest(&state, KEYBOARD) == Some(&Value::Keys(Vec::new())));
    }

    #[test]
    fn perf_key_cycles_bar_standard_full_and_moves_non_looping() {
        use larp_gpu::overlay::{BarAlign, BarEdge, Corner};
        use larp_gpu::overlay::perf;
        let _guard = crate::settings::HUD_TEST_LOCK.lock().unwrap();

        const F9: u8 = 0x78;
        const LEFT: u8 = 0x25;
        const UP: u8 = 0x26;
        const RIGHT: u8 = 0x27;
        const DOWN: u8 = 0x28;
        const PLUS: u8 = 0xBB;
        const MINUS: u8 = 0xBD;
        const ZERO: u8 = 0x30;
        const A: u8 = b'A';

        let key = |vk: u8| KeyState { virtual_key: vk, ..Default::default() };

        while perf::is_shown() {
            perf::cycle();
        }
        perf::reset_scale();
        assert_eq!(perf::mode(), perf::Mode::Off);
        assert_eq!(perf::bar_edge(), BarEdge::Top);
        assert_eq!(perf::bar_align(), BarAlign::Center);
        assert_eq!(perf::corner(), Corner::TopLeft);

        // Tap F9 -> Bar (default); F9 stripped, unrelated keys pass through.
        let out = perf_key(vec![key(F9), key(A)]);
        assert_eq!(out.iter().map(|k| k.virtual_key).collect::<Vec<_>>(), vec![A]);
        assert_eq!(perf::mode(), perf::Mode::Off); // cycles on release
        let _ = perf_key(vec![key(A)]);
        assert_eq!(perf::mode(), perf::Mode::Bar);

        // In Bar mode: Left/Right move Left <-> Center <-> Right, Up/Down move Top <-> Bottom, no wrap/cycle.
        let _ = perf_key(vec![key(F9), key(RIGHT)]);
        assert_eq!(perf::bar_align(), BarAlign::Right);
        let _ = perf_key(vec![key(F9)]);
        let _ = perf_key(vec![key(F9), key(RIGHT)]);
        assert_eq!(perf::bar_align(), BarAlign::Right); // no wrap
        let _ = perf_key(vec![key(F9)]);
        let _ = perf_key(vec![key(F9), key(LEFT)]);
        assert_eq!(perf::bar_align(), BarAlign::Center);
        let _ = perf_key(vec![key(F9)]);
        let _ = perf_key(vec![key(F9), key(LEFT)]);
        assert_eq!(perf::bar_align(), BarAlign::Left);
        let _ = perf_key(vec![key(F9)]);
        let _ = perf_key(vec![key(F9), key(LEFT)]);
        assert_eq!(perf::bar_align(), BarAlign::Left); // no wrap
        let _ = perf_key(vec![key(F9), key(DOWN)]);
        assert_eq!(perf::bar_edge(), BarEdge::Bottom);
        let _ = perf_key(vec![key(F9), key(DOWN)]);
        assert_eq!(perf::bar_edge(), BarEdge::Bottom); // no wrap
        let _ = perf_key(vec![key(F9), key(UP)]);
        assert_eq!(perf::bar_edge(), BarEdge::Top);
        // F9 + +/-/0 adjusts scale without cycling mode and swallows chord keys.
        let out = perf_key(vec![key(F9), key(PLUS), key(A)]);
        assert_eq!(out.iter().map(|k| k.virtual_key).collect::<Vec<_>>(), vec![A]);
        assert_eq!(perf::scale_percent(), 113);
        let _ = perf_key(vec![key(F9), key(MINUS)]);
        assert_eq!(perf::scale_percent(), 100);
        let _ = perf_key(vec![key(F9), key(MINUS)]);
        let _ = perf_key(vec![key(F9)]);
        let _ = perf_key(vec![key(F9), key(MINUS)]);
        assert_eq!(perf::scale_percent(), 88);
        let _ = perf_key(vec![key(F9), key(ZERO)]);
        assert_eq!(perf::scale_percent(), 100);
        // Release F9 after chord: mode remains Bar!
        let _ = perf_key(vec![]);
        assert_eq!(perf::mode(), perf::Mode::Bar);

        // Tap F9 -> Standard: F9 + Arrows move corner across all 4 corners without looping.
        let _ = perf_key(vec![key(F9)]);
        let _ = perf_key(vec![]);
        assert_eq!(perf::mode(), perf::Mode::Standard);

        let out = perf_key(vec![key(F9), key(RIGHT), key(A)]);
        assert_eq!(out.iter().map(|k| k.virtual_key).collect::<Vec<_>>(), vec![A]);
        assert_eq!(perf::corner(), Corner::TopRight);
        // Release F9 while Right is still held: Right is swallowed until released.
        let out = perf_key(vec![key(RIGHT), key(A)]);
        assert_eq!(out.iter().map(|k| k.virtual_key).collect::<Vec<_>>(), vec![A]);
        let _ = perf_key(vec![]);
        let out = perf_key(vec![key(RIGHT)]);
        assert_eq!(out.iter().map(|k| k.virtual_key).collect::<Vec<_>>(), vec![RIGHT]);

        // Configure 8-slot cycle explicitly so this test is independent of the
        // fresh-install 3-slot default, and verify all 8 views + Off.
        perf::cycle_count(8);
        perf::select(0);
        // Move Down -> BottomRight, Left -> BottomLeft; mode remains Standard.
        let _ = perf_key(vec![key(F9)]);
        let _ = perf_key(vec![]);
        let _ = perf_key(vec![key(F9)]);
        let _ = perf_key(vec![]);
        assert_eq!(perf::mode(), perf::Mode::Standard);
        let _ = perf_key(vec![key(F9), key(DOWN)]);
        assert_eq!(perf::corner(), Corner::BottomRight);
        let _ = perf_key(vec![key(F9), key(LEFT)]);
        assert_eq!(perf::corner(), Corner::BottomLeft);
        let _ = perf_key(vec![]);
        assert_eq!(perf::mode(), perf::Mode::Standard);

        // A release visits each Full layout, then hides the HUD.
        for view in [3, 4, 5, 6, 7, 8, 0] {
            let _ = perf_key(vec![key(F9)]);
            let _ = perf_key(vec![]);
            assert_eq!(perf::view(), view);
        }
        assert_eq!(perf::mode(), perf::Mode::Off);
        // Fresh 3-slot default cycles Minimal (1) -> Graph (2) -> Full (3) -> Off (0).
        perf::cycle_count(3);
        for view in [1, 2, 3, 0] {
            let _ = perf_key(vec![key(F9)]);
            let _ = perf_key(vec![]);
            assert_eq!(perf::view(), view);
        }
    }

    #[test]
    fn boot_shortcuts_swallowed_during_boot_and_through_release() {
        let key = |vk: u8| KeyState { virtual_key: vk, ..Default::default() };
        let view_only = PadState { buttons: VIEW, ..Default::default() };
        let combo_pad = PadState { buttons: VIEW | MENU | A, ..Default::default() };

        // Staggered press during boot: pressing VIEW before MENU must NOT leak
        // VIEW as a continue press before the chord completes.
        let (pads, _) = consume_boot_shortcuts([Some(view_only), None, None, None], vec![], true);
        assert_eq!(pads[0].unwrap().buttons, 0);

        // Keyboard F9 tapped and released during boot clears its latch during boot.
        let (_, keys) = consume_boot_shortcuts([None; PADS], vec![key(0x78)], true);
        assert!(keys.is_empty());
        let (_, _) = consume_boot_shortcuts([None; PADS], vec![], true);
        let (_, keys) = consume_boot_shortcuts([None; PADS], vec![key(0x78)], false);
        assert_eq!(keys.iter().map(|k| k.virtual_key).collect::<Vec<_>>(), vec![0x78]);

        // While boot is active, F9/F10 and View+Menu are stripped; normal keys/buttons remain.
        let (pads, keys) = consume_boot_shortcuts(
            [Some(combo_pad), None, None, None],
            vec![key(0x78), key(0x79), key(b'E')],
            true,
        );
        assert_eq!(pads[0].unwrap().buttons, A);
        assert_eq!(keys.iter().map(|k| k.virtual_key).collect::<Vec<_>>(), vec![b'E']);

        // Staggered release while keeping F9/F10 held across boot exit:
        // releasing MENU while still holding VIEW keeps VIEW swallowed until both release.
        let (pads, _) = consume_boot_shortcuts(
            [Some(view_only), None, None, None],
            vec![key(0x78), key(0x79)],
            true,
        );
        assert_eq!(pads[0].unwrap().buttons, 0);

        // Immediately after boot exits, shortcuts still held across exit remain swallowed.
        let (pads, keys) = consume_boot_shortcuts(
            [Some(view_only), None, None, None],
            vec![key(0x78), key(0x79), key(b'E')],
            false,
        );
        assert_eq!(pads[0].unwrap().buttons, 0);
        assert_eq!(keys.iter().map(|k| k.virtual_key).collect::<Vec<_>>(), vec![b'E']);

        // Once both buttons and F9/F10 are released, latches clear and subsequent presses pass through.
        let _ = consume_boot_shortcuts([Some(PadState::default()), None, None, None], vec![], false);
        let (pads, keys) = consume_boot_shortcuts(
            [Some(combo_pad), None, None, None],
            vec![key(0x78), key(0x79)],
            false,
        );
        assert_eq!(pads[0].unwrap().buttons, VIEW | MENU | A);
        assert_eq!(keys.iter().map(|k| k.virtual_key).collect::<Vec<_>>(), vec![0x78, 0x79]);

        // Staggered F9 + Right / F9 + Plus chord during boot: neither chord key
        // reaches `held_at_menu` even when F9 is released before its chord partner.
        const VK_RIGHT: u8 = 0x27;
        const VK_PLUS: u8 = 0xBB;
        let (_, keys) = consume_boot_shortcuts([None; PADS], vec![key(0x78)], true);
        assert!(keys.is_empty());
        let (_, keys) = consume_boot_shortcuts([None; PADS], vec![key(0x78), key(VK_RIGHT)], true);
        assert!(keys.is_empty(), "F9+Right during boot must not leak Right");
        let (_, keys) = consume_boot_shortcuts([None; PADS], vec![key(VK_RIGHT)], true);
        assert!(keys.is_empty(), "Right still held after F9 release must stay suppressed");
        let (_, _) = consume_boot_shortcuts([None; PADS], vec![], true);
        // Standalone Right without F9 during boot passes through as a normal continue key.
        let (_, keys) = consume_boot_shortcuts([None; PADS], vec![key(VK_RIGHT)], true);
        assert_eq!(keys.iter().map(|k| k.virtual_key).collect::<Vec<_>>(), vec![VK_RIGHT]);
        // F9 + Plus held across boot exit stays suppressed until released.
        let (_, keys) = consume_boot_shortcuts([None; PADS], vec![key(0x78), key(VK_PLUS)], true);
        assert!(keys.is_empty());
        let (_, keys) = consume_boot_shortcuts([None; PADS], vec![key(VK_PLUS)], false);
        assert!(keys.is_empty(), "Plus held from F9+Plus across boot exit stays suppressed");
        let (_, _) = consume_boot_shortcuts([None; PADS], vec![], false);
        let (_, keys) = consume_boot_shortcuts([None; PADS], vec![key(VK_PLUS)], false);
        assert_eq!(keys.iter().map(|k| k.virtual_key).collect::<Vec<_>>(), vec![VK_PLUS]);
    }
}

/// Host input: XInput pads, the keyboard while our process has focus.
mod host {
    use std::time::{Duration, Instant};

    use windows_sys::Win32::System::Threading::GetCurrentProcessId;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, MAPVK_VK_TO_VSC_EX, MapVirtualKeyW,
    };
    use windows_sys::Win32::UI::Input::XboxController::{
        XINPUT_GAMEPAD, XINPUT_GAMEPAD_A, XINPUT_GAMEPAD_B, XINPUT_GAMEPAD_BACK,
        XINPUT_GAMEPAD_DPAD_DOWN, XINPUT_GAMEPAD_DPAD_LEFT, XINPUT_GAMEPAD_DPAD_RIGHT,
        XINPUT_GAMEPAD_DPAD_UP, XINPUT_GAMEPAD_LEFT_SHOULDER, XINPUT_GAMEPAD_LEFT_THUMB,
        XINPUT_GAMEPAD_RIGHT_SHOULDER, XINPUT_GAMEPAD_RIGHT_THUMB, XINPUT_GAMEPAD_START,
        XINPUT_GAMEPAD_X, XINPUT_GAMEPAD_Y, XINPUT_STATE, XINPUT_VIBRATION, XInputGetState,
        XInputSetState,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowThreadProcessId,
    };

    use super::*;

    /// Asking XInput about an empty slot is slow (up to 67 ms),
    /// so a thread of its own does it, this often
    /// ([`empty_slots`]); the poll thread asks only about slots with a pad.
    const EMPTY_SLOT_RECHECK: Duration = Duration::from_secs(1);
    /// Per host slot: a pad was there when it was last asked about.
    static CONNECTED: [std::sync::atomic::AtomicBool; PADS] = [const { std::sync::atomic::AtomicBool::new(false) }; PADS];
    /// A trigger pressed past this counts as down in the edge lines.
    const TRIGGER_DOWN: u8 = 128;

    /// Asks XInput about every slot that had no pad when last asked.
    fn empty_slots() {
        for (slot, connected) in CONNECTED.iter().enumerate() {
            if connected.load(Ordering::Relaxed) {
                continue;
            }
            let mut state = XINPUT_STATE::default();
            let asked = Instant::now();
            // SAFETY: room for the state.
            let found = unsafe { XInputGetState(slot as u32, &mut state) } == 0;
            stats::get_state(asked.elapsed(), false);
            connected.store(found, Ordering::Relaxed);
        }
    }

    const BUTTONS: [(u16, u32); 14] = [
        (XINPUT_GAMEPAD_START, MENU),
        (XINPUT_GAMEPAD_BACK, VIEW),
        (XINPUT_GAMEPAD_A, A),
        (XINPUT_GAMEPAD_B, B),
        (XINPUT_GAMEPAD_X, X),
        (XINPUT_GAMEPAD_Y, Y),
        (XINPUT_GAMEPAD_DPAD_UP, UP),
        (XINPUT_GAMEPAD_DPAD_DOWN, DOWN),
        (XINPUT_GAMEPAD_DPAD_LEFT, LEFT),
        (XINPUT_GAMEPAD_DPAD_RIGHT, RIGHT),
        (XINPUT_GAMEPAD_LEFT_SHOULDER, LEFT_SHOULDER),
        (XINPUT_GAMEPAD_RIGHT_SHOULDER, RIGHT_SHOULDER),
        (XINPUT_GAMEPAD_LEFT_THUMB, LEFT_STICK),
        (XINPUT_GAMEPAD_RIGHT_THUMB, RIGHT_STICK),
    ];

    /// Raw values, no dead zone: titles apply their own.
    pub(super) fn convert(pad: &XINPUT_GAMEPAD) -> PadState {
        let stick = |v: i16| (f32::from(v) / 32767.0).max(-1.0);
        PadState {
            buttons: BUTTONS
                .iter()
                .filter(|(host, _)| pad.wButtons & host != 0)
                .fold(0, |all, (_, bit)| all | bit),
            left_trigger: f32::from(pad.bLeftTrigger) / 255.0,
            right_trigger: f32::from(pad.bRightTrigger) / 255.0,
            left_x: stick(pad.sThumbLX),
            left_y: stick(pad.sThumbLY),
            right_x: stick(pad.sThumbRX),
            right_y: stick(pad.sThumbRY),
        }
    }

    /// Our button bits as XInput's.
    pub(super) fn xinput_buttons(buttons: u32) -> u16 {
        BUTTONS.iter().filter(|(_, bit)| buttons & bit != 0).fold(0, |all, (host, _)| all | host)
    }

    #[derive(Default)]
    pub(super) struct Host {
        packets: Packets,
    }

    impl Source for Host {
        fn pad(&mut self, slot: usize) -> Option<(PadState, arbiter::PadFamily)> {
            // The slots are asked about once here, so that the first poll
            // sees the pads there are, then by a thread of their own.
            static EMPTY: std::sync::Once = std::sync::Once::new();
            EMPTY.call_once(|| {
                empty_slots();
                std::thread::spawn(|| {
                    larp_tracy::thread_name("gameinput: empty slots");
                    loop {
                        std::thread::sleep(EMPTY_SLOT_RECHECK);
                        empty_slots();
                    }
                });
            });
            if !CONNECTED[slot].load(Ordering::Relaxed) {
                return None;
            }
            let mut state = XINPUT_STATE::default();
            let asked = Instant::now();
            // SAFETY: room for the state.
            let failed = unsafe { XInputGetState(slot as u32, &mut state) } != 0;
            stats::get_state(asked.elapsed(), !failed);
            if failed {
                CONNECTED[slot].store(false, Ordering::Relaxed);
                self.packets.gone(slot);
                return None;
            }
            let down = u32::from(state.Gamepad.wButtons)
                | (u32::from(state.Gamepad.bLeftTrigger >= TRIGGER_DOWN) << 16)
                | (u32::from(state.Gamepad.bRightTrigger >= TRIGGER_DOWN) << 17);
            let pad = convert(&state.Gamepad);
            self.packets.read(slot, state.dwPacketNumber, down, &pad);
            Some((pad, arbiter::PadFamily::Xbox))
        }

        fn keys(&mut self) -> Vec<KeyState> {
            keys()
        }

        fn rumbler(&self) -> Rumbler {
            Box::new(|slot, low, high| {
                let speeds = XINPUT_VIBRATION {
                    wLeftMotorSpeed: low,
                    wRightMotorSpeed: high,
                };
                let asked = Instant::now();
                // SAFETY: a valid vibration; an empty slot just fails.
                unsafe { XInputSetState(slot as u32, &speeds) };
                stats::set_state(asked.elapsed());
            })
        }
    }

    /// Keys held down while our process has focus, none without it.
    pub(super) fn keys() -> Vec<KeyState> {
        let mut down = Vec::new();
        if focused() {
            // Left/right modifier keys only, as devices report them; no
            // mouse buttons (below 0x08).
            let held: Vec<u8> = (0x08..=0xFE_u8)
                .filter(|vk| !(0x10..=0x12).contains(vk) && !down.contains(vk))
                // SAFETY: plain queries.
                .filter(|&vk| unsafe { GetAsyncKeyState(i32::from(vk)) } < 0)
                .collect();
            down.extend(held);
        }
        down.into_iter()
            .map(|vk| KeyState {
                // SAFETY: plain query.
                scan_code: unsafe { MapVirtualKeyW(u32::from(vk), MAPVK_VK_TO_VSC_EX) },
                virtual_key: vk,
                // shortcut: no characters (code point 0);
                // the title reads scan codes and virtual keys only.
                ..Default::default()
            })
            .collect()
    }

    /// The foreground window is one of ours (the title's or our fallback).
    fn focused() -> bool {
        let mut process = 0;
        // SAFETY: plain queries; a null window gives process 0.
        unsafe {
            GetWindowThreadProcessId(GetForegroundWindow(), &mut process);
            process == GetCurrentProcessId()
        }
    }

}
