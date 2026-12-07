//! Title pad effects hook: captures RGB light bar colors (DualSense & DualShock 4)
//! and L2/R2 adaptive trigger effects (DualSense) from the title's effect list
//! handler (slot 7 of the pad class vtable, `base + 0x65f1cf0 -> base + 0xc16250`).
//!
//! Enabled automatically alongside `sony_pad` (set `LARP_SONY_PAD=0` to disable,
//! `LARP_PAD_EFFECTS_LOG=1` to log observed effect kinds and each change of a
//! trigger's effect). With it come two ports of the PS5 build's pad code that
//! act while a DualSense is the active pad: the R2 notch in vehicles
//! ([`crate::vehicle_notch`]) and the PS5 rumble curve ([`crate::ps5_rumble`]).
//!
//! Triggers are handled as the PS5 build's handler (`sub_1685C30`) and pad
//! update (`0x84123b0`) do: each trigger effect is written to that trigger's
//! record, and when any was written both records go out in one
//! `scePadSetTriggerEffect` call (trigger mask 3); a trigger never written
//! goes out as Off. The pad API checks both commands first and refuses the
//! whole call if either is out of range. So a record out of range (see
//! [`Trigger::in_range`]; the title's data has strength 9 in one profile)
//! leaves both triggers as they were, until a later update has both records
//! in range. Clamping it to strength 8 instead would give full resistance
//! where the PS5 leaves both triggers unchanged.

use std::collections::HashSet;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use crate::sony_pad::{self, LIGHT_BAR_DEFAULT, Output, Trigger};

const SLOT: usize = 0x65f_1cf0;
const HANDLER: usize = 0xc1_6250;

#[repr(C)]
struct EffectList {
    items: *const *const u8,
    count: u32,
}

type Handler = extern "system" fn(usize, *const EffectList);
type EffectKind = extern "system" fn(*const u8) -> i32;

static ORIGINAL: AtomicUsize = AtomicUsize::new(0);
static SEEN: Mutex<Option<HashSet<(i32, [u8; 24])>>> = Mutex::new(None);
static PADS: Mutex<Option<HashSet<usize>>> = Mutex::new(None);
static LOG: AtomicBool = AtomicBool::new(false);
static STATE: Mutex<State> = Mutex::new(State {
    records: [None, None],
    dirty: false,
    out: Output { triggers: [None, None], light_bar: None },
});

/// The PS5 pad's trigger records (L2, R2) and what was last sent.
struct State {
    records: [Option<Trigger>; 2],
    /// A trigger effect was written since the last send (PS5 pad +1460).
    dirty: bool,
    out: Output,
}

impl State {
    /// Sends both records if a trigger effect came in, as the PS5 pad update
    /// does. Returns false if the PS5 would have had the call refused.
    fn send(&mut self) -> bool {
        if !std::mem::take(&mut self.dirty) {
            return true;
        }
        if !self.records.iter().flatten().all(Trigger::in_range) {
            return false;
        }
        self.out.triggers = self.records.map(|r| Some(r.unwrap_or(Trigger::Off)));
        true
    }
}

fn apply(state: &mut State, kind: i32, fields: &[u8; 24]) {
    let target = u32::from_le_bytes(fields[..4].try_into().unwrap());
    let v = &fields[8..];
    let trigger = match target {
        2 => Some(0),
        3 => Some(1),
        _ => None,
    };
    let effect = match kind {
        1 if target == 4 => {
            state.out.light_bar = Some([v[0], v[1], v[2]]);
            return;
        }
        2 if target == 4 => {
            state.out.light_bar = Some(LIGHT_BAR_DEFAULT);
            return;
        }
        2 => Trigger::Off,
        3 => Trigger::Feedback { position: v[0], strength: v[1] },
        4 => Trigger::Weapon { start: v[0], end: v[1], strength: v[2] },
        5 => Trigger::Vibration { position: v[0], amplitude: v[1], frequency: v[2] },
        7 => Trigger::MultiFeedback(v[..10].try_into().unwrap()),
        8 => Trigger::Slope {
            start: v[0],
            end: v[1],
            start_strength: v[2],
            end_strength: v[3],
        },
        9 => Trigger::MultiVibration {
            frequency: v[0],
            amplitudes: v[1..11].try_into().unwrap(),
        },
        _ => return,
    };
    if let Some(i) = trigger {
        state.records[i] = Some(effect);
        state.dirty = true;
    }
}

extern "system" fn hook(pad: usize, list: *const EffectList) {
    // SAFETY: the title passes its effect list; each item is an object whose
    // vtable[1] returns its kind, followed by at least 24 bytes of fields.
    unsafe {
        if !list.is_null() {
            let list = &*list;
            if !list.items.is_null() && list.count > 0 && list.count < 256 {
                if LOG.load(Ordering::Relaxed) {
                    let mut pads = PADS.lock().unwrap_or_else(|e| e.into_inner());
                    if pads.get_or_insert_with(HashSet::new).insert(pad) {
                        tracing::info!(
                            pad = format_args!("{pad:#x}"),
                            "pad effects: first effect list for this pad object"
                        );
                    }
                }
                let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
                let before = state.records;
                let sent = state.out.triggers;
                for i in 0..list.count as usize {
                    let effect = *list.items.add(i);
                    if effect.is_null() {
                        continue;
                    }
                    let table = *(effect as *const *const usize);
                    if table.is_null() {
                        continue;
                    }
                    let get_kind: EffectKind = std::mem::transmute(*table.add(1));
                    let kind = get_kind(effect);
                    let mut fields = [0u8; 24];
                    std::ptr::copy_nonoverlapping(effect.add(8), fields.as_mut_ptr(), 24);
                    apply(&mut state, kind, &fields);
                    if LOG.load(Ordering::Relaxed) {
                        let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
                        if seen.get_or_insert_with(HashSet::new).insert((kind, fields)) {
                            tracing::info!(
                                kind,
                                table = format_args!("{:#x}", table as usize),
                                fields = format_args!("{fields:02x?}"),
                                "pad effect"
                            );
                        }
                    }
                }
                let accepted = state.send();
                if LOG.load(Ordering::Relaxed) {
                    let pad = format_args!("{pad:#x}");
                    for (i, name) in ["L2", "R2"].iter().enumerate() {
                        if state.records[i] != before[i] {
                            tracing::info!(
                                pad,
                                trigger = name,
                                effect = ?state.records[i],
                                "pad effect: trigger changed"
                            );
                        }
                    }
                    if !accepted && state.records != before {
                        tracing::info!(
                            pad,
                            l2 = ?state.records[0],
                            r2 = ?state.records[1],
                            kept_l2 = ?sent[0],
                            kept_r2 = ?sent[1],
                            "pad effect: out of the PS5's range, both triggers kept as on the PS5"
                        );
                    }
                }
                let snap = state.out;
                drop(state);
                sony_pad::show(snap);
            }
        }
        let orig = ORIGINAL.load(Ordering::Acquire);
        if orig != 0 {
            let original: Handler = std::mem::transmute(orig);
            original(pad, list);
        }
    }
}

/// Hooks the title's pad effect handler if the image matches the expected slot/handler.
///
/// # Safety
/// The title image of `size` bytes at `base` stays mapped and has not started running yet.
pub unsafe fn install(hash_known: bool, base: usize, size: usize) {
    use windows_sys::Win32::System::Memory::{PAGE_READWRITE, VirtualProtect};
    if !hash_known || !sony_pad::enabled() {
        return;
    }
    let log = std::env::var_os("LARP_PAD_EFFECTS_LOG")
        .or_else(|| std::env::var_os("VICTORY_PAD_EFFECTS_LOG"))
        .is_some_and(|v| v == "1");
    LOG.store(log, Ordering::Relaxed);
    if SLOT + 8 > size {
        return;
    }
    let at = (base + SLOT) as *mut usize;
    // SAFETY: inside mapped image (checked above); title has not started yet.
    unsafe {
        if *at != base + HANDLER {
            tracing::debug!("pad effects: vtable slot did not match expected handler; skipping");
            return;
        }
        ORIGINAL.store(*at, Ordering::Release);
        let mut old = 0;
        if VirtualProtect(at.cast(), 8, PAGE_READWRITE, &mut old) == 0 {
            tracing::warn!("pad effects: VirtualProtect failed; skipping");
            return;
        }
        *at = hook as *const () as usize;
        VirtualProtect(at.cast(), 8, old, &mut old);
    }
    sony_pad::start();
    tracing::info!(log, "pad effects: hooked title pad_effects vtable for Sony light bar & triggers");
    // SAFETY: as for this function.
    unsafe {
        crate::vehicle_notch::install(base, size, log);
        crate::ps5_rumble::install(base, size);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields(bytes: &[u8]) -> [u8; 24] {
        let mut f = [0u8; 24];
        f[..bytes.len()].copy_from_slice(bytes);
        f
    }

    fn state() -> State {
        State { records: [None, None], dirty: false, out: Output::default() }
    }

    /// A multi-position feedback effect (kind 7) for `target` (2 L2, 3 R2).
    fn multi(s: &mut State, target: u8, zones: [u8; 10]) {
        let mut f = vec![target, 0, 0, 0, 0, 0, 0, 0];
        f.extend_from_slice(&zones);
        apply(s, 7, &fields(&f));
    }

    #[test]
    fn decodes_lightbar_and_triggers() {
        let mut s = state();
        apply(&mut s, 1, &fields(&[4, 0, 0, 0, 0, 0, 0, 0, 0xFF, 0x10, 0x20]));
        assert_eq!(s.out.light_bar, Some([0xFF, 0x10, 0x20]));
        apply(&mut s, 4, &fields(&[3, 0, 0, 0, 0, 0, 0, 0, 2, 6, 3]));
        assert!(s.send());
        assert_eq!(s.out.triggers[1], Some(Trigger::Weapon { start: 2, end: 6, strength: 3 }));
        apply(&mut s, 2, &fields(&[4]));
        assert_eq!(s.out.light_bar, Some(LIGHT_BAR_DEFAULT));
    }

    #[test]
    fn out_of_range_keeps_both_triggers_until_in_range() {
        let ramp = [0, 1, 2, 3, 4, 4, 4, 4, 4, 4];
        let mut s = state();
        multi(&mut s, 2, ramp);
        multi(&mut s, 3, ramp);
        assert!(s.send());
        let both = [Some(Trigger::MultiFeedback(ramp)); 2];
        assert_eq!(s.out.triggers, both);

        // The title's one strength-9 profile on R2: the PS5's call fails, so
        // neither trigger changes, not even L2 written in the same frame.
        multi(&mut s, 3, [0, 0, 5, 5, 9, 9, 9, 9, 9, 9]);
        multi(&mut s, 2, [0, 0, 6, 6, 6, 6, 6, 6, 6, 6]);
        assert!(!s.send());
        assert_eq!(s.out.triggers, both);
        // Later L2-only updates fail too while R2's record is out of range.
        multi(&mut s, 2, [1; 10]);
        assert!(!s.send());
        assert_eq!(s.out.triggers, both);
        // Nothing written: nothing sent, nothing refused.
        assert!(s.send());

        // R2 back in range: both records go out.
        apply(&mut s, 2, &fields(&[3]));
        assert!(s.send());
        assert_eq!(s.out.triggers, [Some(Trigger::MultiFeedback([1; 10])), Some(Trigger::Off)]);
    }

    #[test]
    fn ranges_match_the_sce_api() {
        assert!(Trigger::Feedback { position: 9, strength: 8 }.in_range());
        assert!(!Trigger::Feedback { position: 10, strength: 8 }.in_range());
        assert!(!Trigger::Feedback { position: 0, strength: 9 }.in_range());
        assert!(Trigger::Weapon { start: 2, end: 8, strength: 0 }.in_range());
        assert!(!Trigger::Weapon { start: 1, end: 8, strength: 4 }.in_range());
        assert!(!Trigger::Weapon { start: 5, end: 5, strength: 4 }.in_range());
        assert!(!Trigger::Weapon { start: 5, end: 9, strength: 4 }.in_range());
        assert!(Trigger::Vibration { position: 9, amplitude: 8, frequency: 255 }.in_range());
        assert!(!Trigger::Vibration { position: 0, amplitude: 9, frequency: 40 }.in_range());
        assert!(Trigger::Slope { start: 0, end: 9, start_strength: 1, end_strength: 8 }.in_range());
        let slope = |start, end, start_strength| Trigger::Slope {
            start,
            end,
            start_strength,
            end_strength: 8,
        };
        assert!(!slope(0, 9, 0).in_range());
        assert!(!slope(4, 4, 1).in_range());
        assert!(!Trigger::MultiFeedback([0, 0, 5, 5, 9, 9, 9, 9, 9, 9]).in_range());
        assert!(!Trigger::MultiVibration { frequency: 30, amplitudes: [9; 10] }.in_range());
    }
}
