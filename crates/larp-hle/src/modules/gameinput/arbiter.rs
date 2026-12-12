//! Live input-device arbiter for dynamic button prompts and vehicle auto-centre.
//!
//! Tracks which input family (`Xbox`, `PlayStation`, or `Keyboard`) currently
//! owns the on-screen button prompts while allowing simultaneous controller +
//! mouse play (e.g. controller left stick for movement + raw mouse for aim and
//! firing):
//! - **Primary signals** switch immediately: controller movement (left stick
//!   past deadzone), controller buttons/triggers, or bound keyboard keys.
//! - **Secondary signals** (mouse freelook, mouse buttons, mouse wheel) switch
//!   to `Keyboard` *only* when no controller input has been active within
//!   [`SIMULTANEOUS_GRACE_MS`], so simultaneous joystick + mouse keeps showing
//!   the active controller's prompts.
//! - Zero filesystem I/O on input/camera/window threads (lock-free atomics).

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::time::Instant;

/// Physical controller family detected per slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PadFamily {
    Xbox,
    PlayStation,
}

/// Active input family driving automatic button prompts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum InputKind {
    Xbox = 0,
    PlayStation = 1,
    Keyboard = 2,
}

impl InputKind {
    fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Xbox),
            1 => Some(Self::PlayStation),
            2 => Some(Self::Keyboard),
            _ => None,
        }
    }
}

/// Grace window during which controller activity suppresses mouse-only prompt swaps.
pub const SIMULTANEOUS_GRACE_MS: u64 = 1_800;
/// Window during which recent raw mouse camera motion counts as active mouse look
/// (used by `VehicleAutoCentre::Auto`).
pub const MOUSE_LOOK_ACTIVE_MS: u64 = 2_500;
/// Stick magnitude threshold for deliberate movement / right-stick input.
const STICK_THRESHOLD: f32 = 0.35;
/// Trigger threshold for deliberate pull.
const TRIGGER_THRESHOLD: f32 = 0.35;
/// Minimum mouse delta counts in a single event to ignore 1-count desk jitter.
const MOUSE_JITTER_COUNTS: i32 = 3;

const UNSET: u8 = 0xFF;

static ACTIVE: AtomicU8 = AtomicU8::new(UNSET);
static LAST_PAD_PRIMARY_MS: AtomicU64 = AtomicU64::new(0);
static LAST_PAD_ANY_MS: AtomicU64 = AtomicU64::new(0);
static LAST_KBD_PRIMARY_MS: AtomicU64 = AtomicU64::new(0);
static LAST_MOUSE_LOOK_MS: AtomicU64 = AtomicU64::new(0);
static HOST_PAD_PRESENT: AtomicBool = AtomicBool::new(false);
/// Bitmask of currently connected physical pad families: bit 0 = Xbox, bit 1 = PlayStation.
static CONNECTED_FAMILIES: AtomicU8 = AtomicU8::new(0);

const FAM_XBOX: u8 = 1 << 0;
const FAM_PS: u8 = 1 << 1;

fn now_ms() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    // +1 so timestamp 0 always means "never".
    START.get_or_init(Instant::now).elapsed().as_millis() as u64 + 1
}

/// Updates the set of currently connected physical pad families, invalidating
/// stale controller ownership immediately when the active controller disconnects.
pub fn update_connected_pads(xbox: bool, playstation: bool) {
    let mask = (if xbox { FAM_XBOX } else { 0 }) | (if playstation { FAM_PS } else { 0 });
    CONNECTED_FAMILIES.store(mask, Ordering::Relaxed);
    HOST_PAD_PRESENT.store(mask != 0, Ordering::Relaxed);
    match InputKind::from_u8(ACTIVE.load(Ordering::Relaxed)) {
        Some(InputKind::Xbox) if mask & FAM_XBOX == 0 => {
            LAST_PAD_PRIMARY_MS.store(0, Ordering::Relaxed);
            LAST_PAD_ANY_MS.store(0, Ordering::Relaxed);
            let next = if mask & FAM_PS != 0 {
                InputKind::PlayStation as u8
            } else {
                UNSET
            };
            ACTIVE.store(next, Ordering::Relaxed);
        }
        Some(InputKind::PlayStation) if mask & FAM_PS == 0 => {
            LAST_PAD_PRIMARY_MS.store(0, Ordering::Relaxed);
            LAST_PAD_ANY_MS.store(0, Ordering::Relaxed);
            let next = if mask & FAM_XBOX != 0 {
                InputKind::Xbox as u8
            } else {
                UNSET
            };
            ACTIVE.store(next, Ordering::Relaxed);
        }
        _ => {}
    }
}

/// Whether any physical host pad is currently connected.
pub fn host_pad_present() -> bool {
    HOST_PAD_PRESENT.load(Ordering::Relaxed)
}

/// Records a poll of one physical controller slot (before keyboard merging).
pub(super) fn note_pad(family: PadFamily, pad: &super::PadState) {
    let primary = pad.buttons != 0
        || pad.left_trigger >= TRIGGER_THRESHOLD
        || pad.right_trigger >= TRIGGER_THRESHOLD
        || pad.left_x.hypot(pad.left_y) >= STICK_THRESHOLD;
    let secondary = !primary && pad.right_x.hypot(pad.right_y) >= STICK_THRESHOLD;
    if !primary && !secondary {
        return;
    }
    note_pad_at(family, primary, now_ms());
}

fn note_pad_at(family: PadFamily, primary: bool, now: u64) {
    let kind = match family {
        PadFamily::Xbox => InputKind::Xbox,
        PadFamily::PlayStation => InputKind::PlayStation,
    };
    LAST_PAD_ANY_MS.store(now, Ordering::Relaxed);
    if primary {
        LAST_PAD_PRIMARY_MS.store(now, Ordering::Relaxed);
        ACTIVE.store(kind as u8, Ordering::Relaxed);
    } else {
        let last_kbd = LAST_KBD_PRIMARY_MS.load(Ordering::Relaxed);
        if last_kbd == 0 || now.saturating_sub(last_kbd) >= SIMULTANEOUS_GRACE_MS {
            ACTIVE.store(kind as u8, Ordering::Relaxed);
        }
    }
}

/// Records deliberate bound keyboard gameplay input (movement / action keys).
pub fn note_keyboard_primary() {
    note_keyboard_primary_at(now_ms());
}

fn note_keyboard_primary_at(now: u64) {
    LAST_KBD_PRIMARY_MS.store(now, Ordering::Relaxed);
    ACTIVE.store(InputKind::Keyboard as u8, Ordering::Relaxed);
}

/// Forgets keyboard and mouse ownership (the title's keyboard and mouse
/// were turned off): prompts follow the connected controller again.
pub fn forget_keyboard() {
    LAST_KBD_PRIMARY_MS.store(0, Ordering::Relaxed);
    let _ = ACTIVE.compare_exchange(InputKind::Keyboard as u8, UNSET, Ordering::Relaxed, Ordering::Relaxed);
}

/// Forgets controller ownership (the title's controllers were turned off):
/// prompts show keys.
pub fn forget_pads() {
    LAST_PAD_PRIMARY_MS.store(0, Ordering::Relaxed);
    LAST_PAD_ANY_MS.store(0, Ordering::Relaxed);
    ACTIVE.store(InputKind::Keyboard as u8, Ordering::Relaxed);
}

/// Records raw mouse look motion (counts).
pub fn note_mouse_motion(dx: i32, dy: i32) {
    if dx.unsigned_abs().saturating_add(dy.unsigned_abs()) < MOUSE_JITTER_COUNTS as u32 {
        return;
    }
    note_mouse_secondary_at(true, now_ms());
}

/// Records a mouse button press or scroll wheel notch.
pub fn note_mouse_action() {
    note_mouse_secondary_at(false, now_ms());
}

fn note_mouse_secondary_at(is_look: bool, now: u64) {
    if is_look {
        LAST_MOUSE_LOOK_MS.store(now, Ordering::Relaxed);
    }
    let last_pad_primary = LAST_PAD_PRIMARY_MS.load(Ordering::Relaxed);
    let last_pad_any = LAST_PAD_ANY_MS.load(Ordering::Relaxed);
    let pad_recent = (last_pad_primary != 0
        && now.saturating_sub(last_pad_primary) < SIMULTANEOUS_GRACE_MS)
        || (last_pad_any != 0 && now.saturating_sub(last_pad_any) < SIMULTANEOUS_GRACE_MS);
    if !pad_recent {
        ACTIVE.store(InputKind::Keyboard as u8, Ordering::Relaxed);
    }
}

/// Whether raw mouse camera look has been used recently (for auto vehicle auto-centre).
pub fn mouse_look_recent() -> bool {
    let last = LAST_MOUSE_LOOK_MS.load(Ordering::Relaxed);
    last != 0 && now_ms().saturating_sub(last) < MOUSE_LOOK_ACTIVE_MS
}

/// The active input family for automatic button prompts.
pub fn active() -> InputKind {
    if let Some(kind) = InputKind::from_u8(ACTIVE.load(Ordering::Relaxed)) {
        return kind;
    }
    if larp_loader::sony_pad::connected_kind().is_some() {
        InputKind::PlayStation
    } else if host_pad_present() {
        InputKind::Xbox
    } else {
        InputKind::Keyboard
    }
}

#[cfg(test)]
pub(super) static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::PoisonError;

    fn reset() {
        ACTIVE.store(UNSET, Ordering::Relaxed);
        LAST_PAD_PRIMARY_MS.store(0, Ordering::Relaxed);
        LAST_PAD_ANY_MS.store(0, Ordering::Relaxed);
        LAST_KBD_PRIMARY_MS.store(0, Ordering::Relaxed);
        LAST_MOUSE_LOOK_MS.store(0, Ordering::Relaxed);
        HOST_PAD_PRESENT.store(false, Ordering::Relaxed);
        CONNECTED_FAMILIES.store(0, Ordering::Relaxed);
    }

    #[test]
    fn forgetting_one_input_hands_the_prompts_to_the_other() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        reset();
        note_keyboard_primary_at(1_000);
        forget_keyboard();
        assert_eq!(ACTIVE.load(Ordering::Relaxed), UNSET);
        assert_eq!(LAST_KBD_PRIMARY_MS.load(Ordering::Relaxed), 0);

        note_pad_at(PadFamily::Xbox, true, 2_000);
        forget_keyboard();
        assert_eq!(active(), InputKind::Xbox);

        forget_pads();
        assert_eq!(active(), InputKind::Keyboard);
        assert_eq!(LAST_PAD_PRIMARY_MS.load(Ordering::Relaxed), 0);
        reset();
    }

    #[test]
    fn simultaneous_joystick_and_mouse_keeps_controller_icons() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        reset();
        note_pad_at(PadFamily::PlayStation, true, 1_000);
        assert_eq!(active(), InputKind::PlayStation);

        // Mouse freelook + clicks while joystick is actively moving must NOT swap to KBM.
        note_mouse_secondary_at(true, 1_200);
        note_mouse_secondary_at(false, 1_500);
        assert_eq!(active(), InputKind::PlayStation);

        // Switching to Xbox pad immediately swaps to Xbox.
        note_pad_at(PadFamily::Xbox, true, 2_000);
        assert_eq!(active(), InputKind::Xbox);
        note_mouse_secondary_at(true, 2_500);
        assert_eq!(active(), InputKind::Xbox);

        // Once the controller has been idle past the grace window, mouse swaps to KBM.
        note_mouse_secondary_at(true, 2_000 + SIMULTANEOUS_GRACE_MS + 10);
        assert_eq!(active(), InputKind::Keyboard);
    }

    #[test]
    fn primary_keyboard_swaps_immediately_even_after_pad() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        reset();
        note_pad_at(PadFamily::PlayStation, true, 1_000);
        assert_eq!(active(), InputKind::PlayStation);

        note_keyboard_primary_at(1_100);
        assert_eq!(active(), InputKind::Keyboard);

        // Right-stick-only nudge during keyboard grace window does not steal back.
        note_pad_at(PadFamily::PlayStation, false, 1_500);
        assert_eq!(active(), InputKind::Keyboard);

        // Primary pad button or stick movement steals back immediately.
        note_pad_at(PadFamily::PlayStation, true, 1_600);
        assert_eq!(active(), InputKind::PlayStation);
    }

    #[test]
    fn disconnect_invalidates_active_pad_and_clears_grace_timer() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        reset();
        update_connected_pads(false, true);
        note_pad_at(PadFamily::PlayStation, true, 1_000);
        assert_eq!(active(), InputKind::PlayStation);

        // Unplugging the active PlayStation pad clears its ownership and grace timer,
        // so mouse input swaps immediately to Keyboard without waiting SIMULTANEOUS_GRACE_MS.
        update_connected_pads(false, false);
        note_mouse_secondary_at(true, 1_100);
        assert_eq!(active(), InputKind::Keyboard);

        // Unplugging Xbox while PlayStation remains connected falls back to PlayStation
        // and clears the stale Xbox grace window.
        update_connected_pads(true, true);
        note_pad_at(PadFamily::Xbox, true, 2_000);
        assert_eq!(active(), InputKind::Xbox);
        update_connected_pads(false, true);
        assert_eq!(active(), InputKind::PlayStation);
        note_mouse_secondary_at(false, 2_100);
        assert_eq!(active(), InputKind::Keyboard);
    }
}
