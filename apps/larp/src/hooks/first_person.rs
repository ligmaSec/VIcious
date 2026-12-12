//! Native first-person camera. Based on camera landmarks from Larpcity/larp
//! #4181 (ReVIctory 36463ab and 32ee289), verified against the retail image.
//! Use the view manager's own cycle boundary in both directions.
//! No input hook, retained title objects, or changes to pause-menu widgets.

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use larp_game::hooks::FirstPerson;
use larp_loader::DetourError;

static CYCLE: AtomicUsize = AtomicUsize::new(0);
static NEXT_DISTANCE: AtomicUsize = AtomicUsize::new(0);
thread_local! {
    static CROSSED_END: Cell<bool> = const { Cell::new(false) };
    static WRAPPED_AT: Cell<Option<u32>> = const { Cell::new(None) };
}

static ENFORCE: AtomicUsize = AtomicUsize::new(0);
static HOOD: AtomicUsize = AtomicUsize::new(0);
static ATTACH: AtomicUsize = AtomicUsize::new(0);
static SET_MODE: AtomicUsize = AtomicUsize::new(0);
const HEAD_TAG: u32 = 0x796e;
static SKELETON: AtomicUsize = AtomicUsize::new(0);
static BONE_INDEX: AtomicUsize = AtomicUsize::new(0);
static HEAD: AtomicUsize = AtomicUsize::new(0);
static PITCH: AtomicUsize = AtomicUsize::new(0);
static STARTED: AtomicBool = AtomicBool::new(false);
static ACTIVE: AtomicBool = AtomicBool::new(false);
static RESUMING: AtomicBool = AtomicBool::new(false);

pub(crate) fn install(hash: &str, base: usize) {
    let Some(fp) = larp_game::hooks::hooks(hash).and_then(|h| h.first_person) else {
        tracing::warn!("hook: first-person camera unavailable for this build");
        return;
    };
    // SAFETY: mapped image of the exact build, before any title thread runs.
    if let Err(e) = unsafe { install_at(base, fp) } {
        tracing::warn!("hook: first-person camera unavailable: {e}");
    }
}

unsafe fn install_at(base: usize, fp: FirstPerson) -> Result<(), DetourError> {
    for f in [
        fp.enforce,
        fp.hood,
        fp.attach,
        fp.set_mode,
        fp.head,
        fp.cycle,
        fp.next_distance,
        fp.skeleton,
        fp.bone_index,
        fp.pitch,
    ] {
        let target = base + f.rva;
        // SAFETY: all helper addresses belong to this mapped build.
        if unsafe { std::slice::from_raw_parts(target as *const u8, f.entry.len()) } != f.entry {
            return Err(DetourError::OtherCode(target));
        }
    }

    for (rva, bytes) in [fp.cycle_call, fp.wrap_call] {
        let target = base + rva;
        // SAFETY: both call sites are in the same mapped image.
        if unsafe { (target as *const [u8; 5]).read() } != bytes {
            return Err(DetourError::OtherCode(target));
        }
    }
    CYCLE.store(base + fp.cycle.rva, Ordering::Release);
    NEXT_DISTANCE.store(base + fp.next_distance.rva, Ordering::Release);
    SET_MODE.store(base + fp.set_mode.rva, Ordering::Release);
    SKELETON.store(base + fp.skeleton.rva, Ordering::Release);
    BONE_INDEX.store(base + fp.bone_index.rva, Ordering::Release);
    HEAD.store(base + fp.head.rva, Ordering::Release);
    PITCH.store(base + fp.pitch.rva, Ordering::Release);

    // Only enforce can publish ACTIVE. Install it last so that even a late
    // allocation/protection failure leaves the other hooks passing through.
    for ((rva, bytes), hook) in [
        (fp.wrap_call, next_after_end as *const () as usize),
        (fp.cycle_call, cycle as *const () as usize),
    ] {
        // SAFETY: exact checked E8 instructions and matching callee ABIs.
        unsafe { larp_loader::call_site(base + rva, &bytes, hook)? };
    }
    for (f, hook, orig) in [
        (fp.hood, hood as *const () as usize, &HOOD),
        (fp.attach, attach as *const () as usize, &ATTACH),
        (fp.enforce, enforce as *const () as usize, &ENFORCE),
    ] {
        // SAFETY: matching ABI, whole checked instructions, before entry.
        unsafe { larp_loader::detour(base + f.rva, f.entry, f.rip_relative, hook, orig)? };
    }
    tracing::debug!("hook: native first-person camera cycle");
    Ok(())
}

// Both directions use distance 3 at the end of the available distances.
// If no hood view is available the game calls next_distance a second
// time at +0x422460b. Otherwise the next press leaves the hood view.
unsafe extern "system" fn next_after_end(mgr: *mut u8, distance: i32) -> i32 {
    CROSSED_END.set(true);
    // SAFETY: pass the native call through unchanged.
    unsafe {
        let next: unsafe extern "system" fn(*mut u8, i32) -> i32 =
            std::mem::transmute(NEXT_DISTANCE.load(Ordering::Acquire));
        next(mgr, distance)
    }
}

unsafe extern "system" fn cycle(mgr: *mut u8) {
    // SAFETY: only the accepted action call at +0x42243d9, never the
    // automatic distance repair at +0x422442c.
    unsafe {
        let original: Enforce = std::mem::transmute(CYCLE.load(Ordering::Acquire));
        observe_cycle(mgr, original);
    }
}

unsafe fn observe_cycle(mgr: *mut u8, original: Enforce) {
    // SAFETY: manager is live throughout the native cycle. +0xf4 identifies
    // this input if enforcement is skipped for an update.
    unsafe {
        let hood = mgr.add(0xd9).read() == 1;
        CROSSED_END.set(false);
        original(mgr);
        let wrapped = (hood || CROSSED_END.get()) && mgr.add(0xd9).read() == 0;
        WRAPPED_AT.set(wrapped.then(|| mgr.add(0xf4).cast::<u32>().read()));
    }
}

type Enforce = unsafe extern "system" fn(*mut u8);
type SetMode = unsafe extern "system" fn(*mut u8, i32);

unsafe extern "system" fn enforce(mgr: *mut u8) {
    let enabled = larp_hle::settings::first_person();
    let started = STARTED.load(Ordering::Relaxed);
    // SAFETY: the sole caller at +0x4224467 passes the live view manager.
    unsafe {
        let original: Enforce = std::mem::transmute(ENFORCE.load(Ordering::Acquire));
        if !enabled && !started {
            original(mgr);
            return;
        }
        let set: SetMode = std::mem::transmute(SET_MODE.load(Ordering::Acquire));
        let active = ACTIVE.load(Ordering::Acquire);
        let pending = RESUMING.load(Ordering::Relaxed);
        let (active, pending) = update(mgr, enabled, started, active, pending, original, set);
        // A saved preference may first arrive in a restricted camera.
        // Consume its initial request only after entering the view. Once
        // started, leave future choices to Change View until switched off.
        STARTED.store(enabled && (started || active || pending), Ordering::Relaxed);
        RESUMING.store(pending, Ordering::Relaxed);
        ACTIVE.store(active, Ordering::Release);
    }
}

/// Returns whether we own the active view or its pending native resume.
unsafe fn update(
    mgr: *mut u8,
    enabled: bool,
    started: bool,
    active: bool,
    pending: bool,
    original: Enforce,
    set: SetMode,
) -> (bool, bool) {
    // SAFETY: fields of this build's view manager, read and written on the
    // manager's own thread. The setter also records the previous mode.
    unsafe {
        let mode = mgr.add(0x98).cast::<i32>();
        let resume = mgr.add(0xd4);
        let pressed = mgr.add(0xdf).read() == 1;
        // +0xaa0291 saves the displaced mode in +9c while +d7 is
        // set. +0x4224860 restores it before enforcement on release.
        let saved_mode = mgr.add(0x9c).cast::<i32>();
        let in_override = mgr.add(0xd7).read() == 1;
        let displaced = (active || pending) && in_override && saved_mode.read() == 2;
        let owned = (active || pending) && !displaced && mode.read() == 2;
        let returning = pending && resume.read() == 1 && mode.read() == 0;
        if !enabled || (pressed && (owned || returning || displaced)) {
            if owned {
                set(mgr, 0);
                mgr.add(0xd8).write(1);
            }
            // The setter itself can save mode 2 on the first frame of an
            // override. Cancel that restore only after changing mode.
            if displaced || (owned && in_override && saved_mode.read() == 2) {
                saved_mode.write(0);
            }
            if owned || returning || displaced {
                resume.write(0);
            }
            original(mgr);
            return (false, false);
        }

        if displaced {
            original(mgr);
            return (false, true);
        }
        let wrapped = WRAPPED_AT.take() == Some(mgr.add(0xf4).cast::<u32>().read())
            && pressed
            && mgr.add(0xa0).cast::<i32>().read() == 0
            && mgr.add(0xd9).read() == 0;
        let allowed = mgr.add(0xd3).read() == 0
            && mgr.add(0xde).read() == 0
            && !(mgr.add(0xd6).read() == 1 && mgr.add(0xa8).cast::<i32>().read() == 0);
        // The native direct-toggle action sets mode 2 at +0x42244e5
        // before this call. Preserve it without taking over scripted views.
        let direct =
            !in_override && pressed && mgr.add(0xa0).cast::<i32>().read() == 0 && mode.read() == 2;
        let enter = !in_override && mode.read() == 0 && allowed && (!started || wrapped);
        if enter {
            set(mgr, 2);
        }
        if !(owned || returning || enter || direct) {
            original(mgr);
            return (false, false);
        }

        // Skip just the metadata expression for this call. The native
        // manager still handles temporary restrictions and resume (+d4).
        // Its only callee is the non-reentrant mode setter.
        let expression = mgr.add(0x30).cast::<usize>();
        let saved = expression.replace(0);
        original(mgr);
        expression.write(saved);
        // +0x422469e can save mode 2 during enforcement itself. While
        // +d7 is set the game uses that saved mode instead of arming +d4.
        let current = mode.read();
        let suspended = current != 2 && in_override && saved_mode.read() == 2;
        (
            current == 2,
            suspended || (resume.read() == 1 && current == 0),
        )
    }
}

unsafe extern "system" fn hood(mgr: *const u8) -> u8 {
    // SAFETY: the title's own live manager and unmodified predicate ABI.
    unsafe {
        if ACTIVE.load(Ordering::Acquire) && mgr.add(0x98).cast::<i32>().read() == 2 {
            return 0;
        }
        let original: unsafe extern "system" fn(*const u8) -> u8 =
            std::mem::transmute(HOOD.load(Ordering::Acquire));
        original(mgr)
    }
}

// Both the head helper and its caller use aligned vector loads/stores.
#[repr(C, align(16))]
#[derive(Clone, Copy)]
struct Vector([f32; 4]);

type Attach = unsafe extern "system" fn(*mut u8, *mut Vector, *const u8, *const u8, *mut Vector);
type Pitch = unsafe extern "system" fn(*mut u8, *mut Vector);

unsafe extern "system" fn attach(
    behavior: *mut u8,
    out: *mut Vector,
    player: *const u8,
    anchor: *const u8,
    offset: *mut Vector,
) {
    // SAFETY: +0x427e135 supplies aligned outputs, a live behavior, player
    // and anchor. +0x427e570 resolves modes 1..3 to the followed vehicle.
    unsafe {
        if ACTIVE.load(Ordering::Acquire)
            && player != anchor
            && !player.is_null()
            && !anchor.is_null()
        {
            let meta = behavior.add(0x48).cast::<*const u8>().read();
            if !meta.is_null()
                && matches!(meta.add(0x1c).cast::<u32>().read(), 1..=3)
                && has_head(
                    player,
                    std::mem::transmute(SKELETON.load(Ordering::Acquire)),
                    std::mem::transmute(BONE_INDEX.load(Ordering::Acquire)),
                )
            {
                let head: Attach = std::mem::transmute(HEAD.load(Ordering::Acquire));
                let pitch: Pitch = std::mem::transmute(PITCH.load(Ordering::Acquire));
                if let Some((pos, shift)) = vehicle_head(behavior, player, anchor, head, pitch) {
                    out.write(pos);
                    offset.write(shift);
                    return;
                }
            }
        }
        let original: Attach = std::mem::transmute(ATTACH.load(Ordering::Acquire));
        original(behavior, out, player, anchor, offset);
    }
}

type Skeleton = unsafe extern "system" fn(*const u8) -> *const u8;
type BoneIndex = unsafe extern "system" fn(*const u8, u32, *mut i32) -> u8;

unsafe fn has_head(player: *const u8, skeleton: Skeleton, lookup: BoneIndex) -> bool {
    // SAFETY: the live player supplied by the camera. Mirror +0x4a21016
    // through +0x4a2102e, checking for a missing skeleton before lookup.
    unsafe {
        let bones = skeleton(player);
        let mut index = -1;
        !bones.is_null() && lookup(bones, HEAD_TAG, &mut index) != 0 && index >= 0
    }
}

unsafe fn vehicle_head(
    behavior: *mut u8,
    player: *const u8,
    anchor: *const u8,
    head: Attach,
    pitch: Pitch,
) -> Option<(Vector, Vector)> {
    // With distinct entities and a nonzero bone, the head helper reads
    // only behavior+48, metadata+20 (head tag) and +b9 (blend flag).
    // Pass scratch storage for this call alone. Pitch needs the actual
    // behavior's curves and must never receive this short stand-in.
    #[repr(C, align(16))]
    struct Metadata([u32; 0xc0 / 4]);
    #[repr(C, align(16))]
    struct Scratch([usize; 10]);
    let mut meta = Metadata([0; 0xc0 / 4]);
    meta.0[0x20 / 4] = HEAD_TAG;
    let mut scratch = Scratch([0; 10]);
    scratch.0[0x48 / 8] = meta.0.as_ptr() as usize;
    let mut pos = Vector([0.; 4]);
    let mut shift = Vector([0.; 4]);
    // SAFETY: same arguments as native attachment with aligned locals.
    unsafe {
        head(
            scratch.0.as_mut_ptr().cast(),
            &mut pos,
            player,
            anchor,
            &mut shift,
        )
    };
    // A missing tag can leave world origin transformed into vehicle
    // space. Reject even finite positions beyond a conservative 6 m radius.
    let radius_sq = pos.0[..3].iter().map(|x| x * x).sum::<f32>();
    if !(radius_sq > 0. && radius_sq <= 36.) || !pos.0[3].is_finite() {
        return None;
    }
    // SAFETY: live original behavior and aligned offset vector.
    unsafe { pitch(behavior, &mut shift) };
    shift
        .0
        .iter()
        .all(|v| v.is_finite())
        .then_some((pos, shift))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn late_signature_mismatch_leaves_every_entry_untouched() {
        let hash = "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";
        let mut fp = larp_game::hooks::hooks(hash).unwrap().first_person.unwrap();
        let mut image = [0u8; 224];
        for (i, f) in [
            &mut fp.enforce,
            &mut fp.hood,
            &mut fp.attach,
            &mut fp.set_mode,
            &mut fp.head,
            &mut fp.cycle,
            &mut fp.next_distance,
            &mut fp.skeleton,
            &mut fp.bone_index,
            &mut fp.pitch,
        ]
        .into_iter()
        .enumerate()
        {
            f.rva = i * 20;
            image[f.rva..f.rva + f.entry.len()].copy_from_slice(f.entry);
        }
        fp.cycle_call.0 = 200;
        fp.wrap_call.0 = 210;
        image[200..205].copy_from_slice(&fp.cycle_call.1);
        image[210..215].copy_from_slice(&fp.wrap_call.1);
        image[fp.pitch.rva] ^= 1;
        let before = image;
        let base = image.as_mut_ptr() as usize;
        // SAFETY: all signatures fit the buffer, and the last mismatch
        // stops installation before any detour or function call.
        let result = unsafe { install_at(base, fp) };
        assert!(matches!(result, Err(DetourError::OtherCode(addr)) if addr == base + fp.pitch.rva));
        assert_eq!(image, before);
    }

    unsafe extern "system" fn set(mgr: *mut u8, value: i32) {
        unsafe {
            let mode = mgr.add(0x98).cast::<i32>();
            if mode.read() != value {
                mgr.add(0x9c).cast::<i32>().write(mode.read());
                mode.write(value);
            }
        }
    }

    unsafe extern "system" fn restrictions(mgr: *mut u8) {
        unsafe {
            // A nonzero metadata expression normally blocks this view.
            if mgr.add(0x30).cast::<usize>().read() != 0 || mgr.add(0xde).read() != 0 {
                if mgr.add(0x98).cast::<i32>().read() == 2 {
                    set(mgr, 0);
                    mgr.add(0xd4).write(u8::from(mgr.add(0xd7).read() == 0));
                }
            } else if mgr.add(0xd4).read() == 1 {
                set(mgr, 2);
                mgr.add(0xd4).write(0);
            }
        }
    }

    #[repr(C, align(8))]
    struct Manager([u8; 256]);

    impl Manager {
        fn frame(&mut self, enabled: bool, started: bool, state: (bool, bool)) -> (bool, bool) {
            // SAFETY: synthetic aligned storage covers all manager fields.
            unsafe {
                update(
                    self.0.as_mut_ptr(),
                    enabled,
                    started,
                    state.0,
                    state.1,
                    restrictions,
                    set,
                )
            }
        }
    }

    #[test]
    fn change_view_exits_then_reenters_only_on_wrap() {
        let mut m = Manager([0; 256]);
        m.0[0x30] = 9;
        let idle = (false, false);
        let active = m.frame(true, false, idle);
        assert_eq!(active, (true, false));
        assert_eq!(m.0[0x30], 9);
        m.0[0xdf] = 1;
        m.0[0xa0] = 2;
        assert_eq!(m.frame(true, true, active), idle);
        assert_eq!(m.0[0x98], 0);
        m.0[0xa0] = 0;
        m.0[0xac] = 1;
        assert_eq!(m.frame(true, true, idle), idle);
        m.0[0xb0] = 2;
        m.0[0xac] = 0;
        m.0[0xd9] = 1;
        assert_eq!(m.frame(true, true, idle), idle);
        m.0[0xd9] = 0;
        m.0[0xdf] = 0;
        assert_eq!(m.frame(true, true, idle), idle);
        m.0[0xdf] = 1;
        assert_eq!(m.frame(true, true, idle), idle);
        unsafe extern "system" fn leave_hood(mgr: *mut u8) {
            unsafe { mgr.add(0xd9).write(0) };
        }
        m.0[0xd9] = 1;
        unsafe { observe_cycle(m.0.as_mut_ptr(), leave_hood) };
        assert_eq!(m.frame(true, true, idle), active);
        assert_eq!(m.frame(false, true, active), idle);
        assert_eq!(m.0[0x98], 0);
        assert_eq!(m.0[0x30], 9);
    }

    #[test]
    fn only_a_native_wrap_enters_in_either_direction() {
        unsafe extern "system" fn step(mgr: *mut u8) {
            // Simulate the title's second lookup only on a real wrap.
            unsafe {
                CROSSED_END.set(mgr.read() == 1);
                mgr.add(0xac).write(mgr.add(1).read());
            }
        }
        let idle = (false, false);
        for (from, to, end) in [
            (0, 1, false),
            (1, 2, false),
            (2, 1, false),
            (1, 0, false),
            (0, 2, true),
            (2, 0, true),
        ] {
            let mut m = Manager([0; 256]);
            m.0[0xdf] = 1;
            m.0[0xb0] = from;
            m.0[0xac] = from;
            m.0[0] = end as u8;
            m.0[1] = to;
            unsafe { observe_cycle(m.0.as_mut_ptr(), step) };
            assert_eq!(m.frame(true, true, idle), (end, false));
        }
        let mut blocked = Manager([0; 256]);
        blocked.0[0xdf] = 1;
        blocked.0[0xac] = 2;
        blocked.0[0xb0] = 2;
        assert_eq!(blocked.frame(true, true, idle), idle);
    }

    #[test]
    fn native_restrictions_suspend_and_disabling_cancels_resume() {
        let mut m = Manager([0; 256]);
        m.0[0xde] = 1;
        let idle = (false, false);
        assert_eq!(m.frame(true, false, idle), idle);
        m.0[0xde] = 0;
        let active = m.frame(true, false, idle);
        m.0[0xde] = 1;
        let pending = m.frame(true, true, active);
        assert_eq!(pending, (false, true));
        m.0[0xde] = 0;
        assert_eq!(m.frame(true, true, pending), active);
        m.0[0xde] = 1;
        assert_eq!(m.frame(true, true, active), pending);
        assert_eq!(m.frame(false, true, pending), idle);
        assert_eq!(m.0[0xd4], 0);
        assert_eq!(m.0[0x98], 0);
    }

    #[test]
    fn restriction_saves_the_overridden_mode_during_enforcement() {
        let idle = (false, false);
        for disable_now in [false, true] {
            let mut m = Manager([0; 256]);
            m.0[0x30] = 9;
            let active = m.frame(true, false, idle);
            assert_eq!(active, (true, false));
            m.0[0xde] = 1;
            m.0[0xd7] = 1;
            assert_eq!(m.0[0x9c], 0);
            let state = m.frame(!disable_now, true, active);
            assert_eq!(m.0[0x98], 0);
            assert_eq!(m.0[0xd4], 0);
            if disable_now {
                assert_eq!(state, idle);
            } else {
                assert_eq!(m.0[0x9c], 2);
                assert_eq!(state, (false, true));
                assert_eq!(m.frame(false, true, state), idle);
            }
            assert_eq!(m.0[0x9c], 0);
        }
    }

    #[test]
    fn direct_toggle_and_override_restore_or_cancel() {
        let mut m = Manager([0; 256]);
        m.0[0x30] = 9;
        m.0[0xdf] = 1;
        m.0[0x98] = 2;
        let idle = (false, false);
        let active = m.frame(true, true, idle);
        assert_eq!(active, (true, false));
        m.0[0xdf] = 0;
        m.0[0xd7] = 1;
        m.0[0x98] = 1;
        m.0[0x9c] = 2;
        let paused = m.frame(true, true, active);
        assert_eq!(paused, (false, true));
        assert_eq!(m.frame(true, true, paused), paused);
        m.0[0xd7] = 0;
        m.0[0x98] = 2;
        m.0[0x9c] = 1;
        assert_eq!(m.frame(true, true, paused), active);
        m.0[0xd7] = 1;
        m.0[0x98] = 1;
        m.0[0x9c] = 2;
        assert_eq!(m.frame(false, true, active), idle);
        assert_eq!(m.0[0x98], 1);
        assert_eq!(m.0[0x9c], 0);
    }

    #[test]
    fn vehicle_requires_a_live_skeleton_and_head_tag() {
        unsafe extern "system" fn skeleton(player: *const u8) -> *const u8 {
            player
        }
        unsafe extern "system" fn lookup(bones: *const u8, tag: u32, out: *mut i32) -> u8 {
            unsafe { out.write(12) };
            u8::from(tag == HEAD_TAG && (bones.is_null() || unsafe { *bones == 1 }))
        }
        // The mock would incorrectly succeed for a null skeleton.
        unsafe {
            assert!(!has_head(std::ptr::null(), skeleton, lookup));
            assert!(!has_head(&0, skeleton, lookup));
            assert!(has_head(&1, skeleton, lookup));
        }
    }

    #[test]
    fn vehicle_vectors_are_aligned_and_invalid_positions_fall_back() {
        unsafe extern "system" fn head(
            _: *mut u8,
            pos: *mut Vector,
            _: *const u8,
            _: *const u8,
            _: *mut Vector,
        ) {
            unsafe { pos.write(Vector([0., 1., 2., 0.])) };
        }
        unsafe extern "system" fn missing(
            _: *mut u8,
            _: *mut Vector,
            _: *const u8,
            _: *const u8,
            _: *mut Vector,
        ) {
        }
        unsafe extern "system" fn distant(
            _: *mut u8,
            pos: *mut Vector,
            _: *const u8,
            _: *const u8,
            _: *mut Vector,
        ) {
            unsafe { pos.write(Vector([1800., 300., -40., 0.])) };
        }
        unsafe extern "system" fn pitch(_: *mut u8, shift: *mut Vector) {
            unsafe { shift.write(Vector([0., 0., 0.25, 0.])) };
        }
        unsafe extern "system" fn bad_pitch(_: *mut u8, shift: *mut Vector) {
            unsafe { shift.write(Vector([f32::NAN; 4])) };
        }
        assert_eq!(std::mem::align_of::<Vector>(), 16);
        // SAFETY: the mock helpers only use the local vectors.
        let run = |h, p| unsafe { vehicle_head(std::ptr::null_mut(), &0, &1, h, p) };
        assert_eq!(run(head, pitch).unwrap().1.0[2], 0.25);
        assert!(run(missing, pitch).is_none());
        assert!(run(distant, pitch).is_none());
        assert!(run(head, bad_pitch).is_none());
    }
}
