//! Who aims, the mouse or a controller, and Free Aim with no assist while
//! the mouse does (unless the `mouse_aim_assist` option is on).
//!
//! The title only ever sees a pad, so a right click is the stand-in pad's
//! LT and gets the title's controller aim assist. Its own targeting option
//! decides that assist: `lockOnModeOnFoot` (0 `AssistedFull`, 1
//! `AssistedFreeAim`, 2 `FreeAim`), `aimAssistModeOnFoot` (0 to 4),
//! `enableDriveByAssist` and one more assist flag, in the settings block's
//! targeting part. At every settings apply a callback copies them into
//! globals that are the only place the game reads them from and that
//! nothing else writes (`larp_game::hooks::Targeting`). While the mouse
//! aims those globals get Free Aim with no assist; the settings block, the
//! player's profile and what the title's menu shows are left alone. When a
//! controller aims, the values of the last apply go back; after every apply
//! ([`title_applied`]) Free Aim goes in again over the callback's copy.
//!
//! What aims is told by the source, not by the prompts' choice of icons
//! (`arbiter`, which keeps a controller through mixed play):
//! - the mouse: it turned the gameplay camera (the look hook takes its
//!   counts only while the pointer is captured, outside pause, menus, the
//!   map and the quick-select wheel), or the binding of LT (Mouse2 by
//!   default) is held in the world on foot or in a passenger seat;
//! - a controller: its right stick (the camera) in the world, or its LT on
//!   foot or in a passenger seat.
//! LT in the driver's or pilot's seat is the brake or a flight control, and
//! LT in a menu or on the map is not aiming: neither counts. A controller's
//! left stick alone (moving while the mouse aims) changes nothing. The
//! camera counts so the mode is in place before the aim button: the title
//! locks on at the press.

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Mutex, PoisonError};

use larp_game::hooks::Targeting;

use super::radial::{self, VehicleSeat};

/// Nothing has aimed yet: the title's own targeting holds.
const NONE: u8 = 0;
const MOUSE: u8 = 1;
const PAD: u8 = 2;

static AIMER: AtomicU8 = AtomicU8::new(NONE);
/// The `mouse_aim_assist` option: the title's aim assist for the mouse too.
static MOUSE_ASSIST: AtomicBool = AtomicBool::new(false);

/// A pull past this counts as aiming (the arbiter's thresholds).
const TRIGGER: f32 = 0.35;
const STICK: f32 = 0.35;
/// Mouse camera counts in one pull below this are a desk's jitter.
const MOUSE_JITTER: i32 = 3;

/// The title's world has the input: no pause, frontend, modal or shop
/// screen, and no map. The map is asked for itself, not through the menu
/// mouse's mode, which says none whenever the menu mouse is off
/// (`LARP_MENU_MOUSE=0`) or the keyboard and mouse are.
fn in_world() -> bool {
    !radial::menu_or_paused() && !super::menuhook::map_active()
}

/// LT aims here: in the world, on foot or in a passenger seat.
fn lt_aims() -> bool {
    in_world() && !matches!(radial::vehicle_seat(), VehicleSeat::Driver | VehicleSeat::AircraftPilot)
}

fn note(aimer: u8) {
    if AIMER.swap(aimer, Ordering::Relaxed) != aimer {
        tracing::debug!(mouse = aimer == MOUSE, "input: the aiming device changed");
        sync();
    }
}

/// The mouse turned the gameplay camera by `(dx, dy)` counts.
pub(super) fn note_mouse_look(dx: i32, dy: i32) {
    if dx.unsigned_abs().saturating_add(dy.unsigned_abs()) >= MOUSE_JITTER as u32 {
        note(MOUSE);
    }
}

/// The keyboard and mouse binding of LT is held (`bindings`).
pub(super) fn note_mouse_lt() {
    if lt_aims() {
        note(MOUSE);
    }
}

/// A poll of a host controller.
pub(super) fn note_pad(pad: &super::PadState) {
    let camera = pad.right_x.hypot(pad.right_y) >= STICK;
    let lt = pad.left_trigger >= TRIGGER;
    if (camera || lt) && (if lt && !camera { lt_aims() } else { in_world() }) {
        note(PAD);
    }
}

/// The input method changed: what aimed before may no longer reach the title.
pub(super) fn forget() {
    note(NONE);
}

/// Whether the mouse aims with Free Aim now: it aims and the
/// `mouse_aim_assist` option is off.
pub fn mouse_free_aim() -> bool {
    AIMER.load(Ordering::Relaxed) == MOUSE && !MOUSE_ASSIST.load(Ordering::Relaxed)
}

/// The `mouse_aim_assist` option, from the F10 menu or `settings.ini`.
pub fn set_mouse_assist(on: bool) {
    if MOUSE_ASSIST.swap(on, Ordering::Relaxed) != on {
        sync();
    }
}

/// The four targeting values, in the globals' order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Values {
    mode: u32,
    aim_assist: u32,
    extra_assist: u8,
    drive_by_assist: u8,
}

/// `FreeAim`, assist strength 0, no assist flags, no drive-by assist.
const FREE_AIM: Values = Values {
    mode: 2,
    aim_assist: 0,
    extra_assist: 0,
    drive_by_assist: 0,
};

/// Where the values are, for the title as found (or a test's buffers).
trait Globals: Send {
    fn read(&self) -> Values;
    fn write(&mut self, v: Values);
}

/// The override's state, under [`OVERRIDE`]'s lock: every write of ours to
/// the globals, and every reading of what the title put there, takes it, so
/// what the globals end up holding follows the last [`AIMER`] change.
struct Override {
    globals: Box<dyn Globals>,
    /// What the title's last apply put in (from the block it made current);
    /// `None` before the first apply seen.
    title: Option<Values>,
    /// The globals hold our Free Aim.
    forced: bool,
}

impl Override {
    /// Puts into the globals what is wanted now.
    fn sync(&mut self, free_aim: bool) {
        if free_aim {
            if !self.forced {
                // Not forced: the globals hold the title's own values.
                if self.title.is_none() {
                    self.title = Some(self.globals.read());
                }
                self.forced = true;
            }
            self.globals.write(FREE_AIM);
        } else if self.forced {
            if let Some(title) = self.title {
                self.globals.write(title);
            }
            self.forced = false;
        }
    }

    /// The title applied a block holding `title`; its callback has just
    /// copied them into the globals.
    fn applied(&mut self, title: Values, free_aim: bool) {
        self.title = Some(title);
        self.forced = false;
        if free_aim {
            self.sync(true);
        } else {
            // Written even though the callback has just written them: a sync
            // on another thread between the callback and here may have put
            // the previous apply's values back.
            self.globals.write(title);
        }
    }
}

static OVERRIDE: Mutex<Option<Override>> = Mutex::new(None);
/// The targeting table and the block's place in the manager, once installed.
static TABLE: std::sync::OnceLock<(Targeting, usize)> = std::sync::OnceLock::new();

fn sync() {
    let mut o = OVERRIDE.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(o) = o.as_mut() {
        o.sync(mouse_free_aim());
    }
}

/// The title's globals at `base`.
struct Title {
    base: usize,
    t: Targeting,
}

impl Globals for Title {
    fn read(&self) -> Values {
        // SAFETY: statics of the mapped image (the table, its callback
        // compared at install); plain aligned loads.
        unsafe {
            Values {
                mode: std::ptr::read_volatile((self.base + self.t.mode) as *const u32),
                aim_assist: std::ptr::read_volatile((self.base + self.t.aim_assist) as *const u32),
                extra_assist: std::ptr::read_volatile((self.base + self.t.extra_assist) as *const u8),
                drive_by_assist: std::ptr::read_volatile((self.base + self.t.drive_by_assist) as *const u8),
            }
        }
    }

    fn write(&mut self, v: Values) {
        // SAFETY: as above; the game reads them with plain loads, and an
        // aligned store of a u32 or a byte is never seen torn.
        unsafe {
            std::ptr::write_volatile((self.base + self.t.mode) as *mut u32, v.mode);
            std::ptr::write_volatile((self.base + self.t.aim_assist) as *mut u32, v.aim_assist);
            std::ptr::write_volatile((self.base + self.t.extra_assist) as *mut u8, v.extra_assist);
            std::ptr::write_volatile((self.base + self.t.drive_by_assist) as *mut u8, v.drive_by_assist);
        }
    }
}

// SAFETY: addresses in the image, valid on any thread.
unsafe impl Send for Title {}

/// Takes the title's targeting globals, for the image at `base` whose
/// settings manager keeps its current block at `current_at`. Call before
/// the title runs, once the settings apply is hooked ([`title_applied`]
/// after each).
///
/// # Safety
/// `base` must be the mapped title image the table `t` is for.
pub unsafe fn install(base: usize, t: Targeting, current_at: usize) {
    // SAFETY: the callback's code, inside the mapped image (the caller's).
    let code = unsafe { std::slice::from_raw_parts((base + t.callback) as *const u8, t.callback_code.len()) };
    if code != t.callback_code {
        tracing::warn!(
            "input: the targeting settings' callback at title+{:#x} is not as expected; mouse aiming keeps the title's aim assist",
            t.callback
        );
        return;
    }
    if TABLE.set((t, current_at)).is_err() {
        return;
    }
    *OVERRIDE.lock().unwrap_or_else(PoisonError::into_inner) = Some(Override {
        globals: Box::new(Title { base, t }),
        title: None,
        forced: false,
    });
    tracing::debug!("input: Free Aim for mouse aiming placed (targeting globals of title+{:#x})", t.callback);
}

/// After `frame_settings_mgr_apply(manager, ..)` returned: its callback
/// copied the block's targeting into the globals; that is the title's own
/// now, and Free Aim goes in again if the mouse aims.
///
/// # Safety
/// `manager` must be the title's settings manager, on the thread of the
/// apply that just returned.
pub unsafe fn title_applied(manager: usize) {
    let Some((t, current_at)) = TABLE.get() else {
        return;
    };
    let block = manager + current_at;
    // SAFETY: the manager's current block (BLOCK_SIZE bytes), written only by
    // the apply, which ran on this thread and returned.
    let title = unsafe {
        Values {
            mode: ((block + t.mode_at) as *const u32).read_unaligned(),
            aim_assist: ((block + t.aim_assist_at) as *const u32).read_unaligned(),
            extra_assist: ((block + t.extra_assist_at) as *const u8).read(),
            drive_by_assist: ((block + t.drive_by_assist_at) as *const u8).read(),
        }
    };
    let mut o = OVERRIDE.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(o) = o.as_mut() {
        o.applied(title, mouse_free_aim());
    }
}

#[cfg(test)]
pub(super) static TEST_LOCK: Mutex<()> = Mutex::new(());

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::modules::gameinput::PadState;

    #[test]
    fn the_device_that_aims_last_decides() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        forget();
        set_mouse_assist(false);
        assert!(!mouse_free_aim(), "nothing aimed yet");
        // A desk's jitter is not aiming.
        note_mouse_look(1, 1);
        assert!(!mouse_free_aim());
        note_mouse_look(6, -2);
        assert!(mouse_free_aim());
        // A controller moving its left stick while the mouse aims: still the mouse.
        note_pad(&PadState { left_x: 1.0, ..PadState::default() });
        assert!(mouse_free_aim());
        // The controller's LT or right stick: the controller aims.
        note_pad(&PadState { left_trigger: 1.0, ..PadState::default() });
        assert!(!mouse_free_aim());
        note_mouse_lt();
        assert!(mouse_free_aim());
        note_pad(&PadState { right_y: -0.8, ..PadState::default() });
        assert!(!mouse_free_aim());
        // The option keeps the title's assist for the mouse.
        note_mouse_look(10, 0);
        set_mouse_assist(true);
        assert!(!mouse_free_aim());
        set_mouse_assist(false);
        assert!(mouse_free_aim());
        forget();
        assert!(!mouse_free_aim());
    }

    #[derive(Clone)]
    struct Fake(Arc<Mutex<Values>>);

    impl Globals for Fake {
        fn read(&self) -> Values {
            *self.0.lock().unwrap()
        }
        fn write(&mut self, v: Values) {
            *self.0.lock().unwrap() = v;
        }
    }

    const PLAYER: Values = Values {
        mode: 1,
        aim_assist: 4,
        extra_assist: 1,
        drive_by_assist: 1,
    };
    const OTHER: Values = Values {
        mode: 0,
        aim_assist: 2,
        extra_assist: 0,
        drive_by_assist: 1,
    };

    #[test]
    fn free_aim_holds_over_applies_and_the_last_apply_comes_back() {
        let globals = Arc::new(Mutex::new(PLAYER));
        let get = || *globals.lock().unwrap();
        let mut o = Override {
            globals: Box::new(Fake(globals.clone())),
            title: None,
            forced: false,
        };
        // A controller aims: nothing is touched.
        o.sync(false);
        assert_eq!(get(), PLAYER);
        // The mouse aims before any apply was seen: the globals' own values
        // are the title's.
        o.sync(true);
        assert_eq!(get(), FREE_AIM);
        o.sync(false);
        assert_eq!(get(), PLAYER);
        // An apply while the mouse aims (the player changed the option in
        // the title's menu): the callback copied theirs, Free Aim goes back
        // over it, and theirs is what returns.
        o.sync(true);
        *globals.lock().unwrap() = OTHER;
        o.applied(OTHER, true);
        assert_eq!(get(), FREE_AIM);
        o.sync(true);
        assert_eq!(get(), FREE_AIM);
        o.sync(false);
        assert_eq!(get(), OTHER);
        // An apply while a controller aims is left as it is.
        *globals.lock().unwrap() = PLAYER;
        o.applied(PLAYER, false);
        assert_eq!(get(), PLAYER);
        o.sync(false);
        assert_eq!(get(), PLAYER);
    }
}
