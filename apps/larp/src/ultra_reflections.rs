//! Direct full-resolution reflection resolve and aliased tile-buffer teardown
//! guard for Build 1.0.2.1.
//!
//! Adapted from `808squigg/Fidelity` (`048cf7d7`, GPL-3.0-or-later); retail
//! Build 1.0.2.1 addresses and function prologues originate from
//! `larp-rt-ultra` 2.0.0 (`sov87`, `docs/IMPLEMENTATION_GUIDE.md`). Every
//! entry prologue and the read-only screen-probe clamp check are validated
//! against the mapped image before any detour is placed.
//!
//! Coordinates cleanly with VIcious's `rt_reflection_resolution` call-site
//! hook (`title+0x1EEAA4A`, `0x6A` bytes past `sr_init_reset`'s entry):
//!
//! - **Direct resolve (`title+0x6B4DF58`):** `0` routes full-resolution
//!   reflections directly to lighting; `1` routes half-resolution reflections
//!   through the title's 2x upscaler. The title ships `1` at every tier and
//!   its time-of-day/weather update can rewrite it. We set `0` whenever
//!   reflections are traced at full 1x resolution (`rt_reflection_resolution =
//!   full`, or `rt_reflection_resolution = title` with `ACTIVE_TIER == 3`
//!   GI Ultra), and `1` whenever reflections are traced at half resolution
//!   (`rt_reflection_resolution = half`, even at GI Ultra, or `title` below
//!   GI Ultra).
//! - **Screen-probe spacing clamp (`title+0x6B4DC88`):** Read once at install
//!   (`== 32`) as a layout sanity guard and intentionally **never written**.
//!   Resetting it on GI Ultra caused flickering streetlight illumination on
//!   foliage/grass in upstream Fidelity testing.
//! - **Teardown double-free guard (`SR_Destroy`, `title+0x358D170`):** When
//!   reflections allocate at full 1x resolution (GI Ultra or
//!   `rt_reflection_resolution = full`), `sr_init_reset` aliases the three
//!   tile buffers/views at `title+0x876E640` and `+0x876E660` to their
//!   partners at `+0x876E680` and `+0x876E6A0`, and `SR_Destroy` frees both
//!   arrays. Clearing matching nonzero entries in the first array before
//!   `SR_Destroy` runs ensures each object is freed once.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// Retail Build 1.0.2.1 BLAKE3 digest.
const BUILD: &str = "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";

/// A title function detoured by this module: name, RVA, and leading whole
/// instructions verified before patching.
struct Entry {
    name: &'static str,
    rva: usize,
    bytes: &'static [u8],
}

/// `sr_frame_update()`, once per frame on the render thread:
/// `push rsi; push rbx; sub rsp, 28h`.
const FRAME_UPDATE: Entry = Entry {
    name: "sr_frame_update",
    rva: 0x22_AEE0,
    bytes: &[0x56, 0x53, 0x48, 0x83, 0xEC, 0x28],
};
/// `sr_init_reset(i64)`, reflection resource reset:
/// `push rbp; push r15; push r14`.
const RESET: Entry = Entry {
    name: "sr_init_reset",
    rva: 0x1EE_A9E0,
    bytes: &[0x55, 0x41, 0x57, 0x41, 0x56],
};
/// `SR_Destroy()`, reflection resource teardown:
/// `push r15; push r14; push r13`.
const DESTROY: Entry = Entry {
    name: "SR_Destroy",
    rva: 0x358_D170,
    bytes: &[0x41, 0x57, 0x41, 0x56, 0x41, 0x55],
};

/// Active ray-tracing GI tier (`i32`: `0` Low .. `3` Ultra), written by reset.
const ACTIVE_TIER: usize = 0x6B4_DEF4;
/// Reflection resolve path (`u8`): `0` direct, `1` through the 2x upscaler.
const RESOLVE: usize = 0x6B4_DF58;
/// Screen-probe spacing clamp (`i32`, initial `32`). Verified read-only at
/// install; never written.
const PROBE_CLAMP: usize = 0x6B4_DC88;
const PROBE_CLAMP_START: i32 = 32;
/// Tile buffer/view pointer arrays (three `u64` entries each) aliased during
/// full-resolution reflection setup: `(freed_first, partner)`.
const TILES: [(usize, usize); 2] = [(0x876_E640, 0x876_E680), (0x876_E660, 0x876_E6A0)];

static BASE: AtomicUsize = AtomicUsize::new(0);
static FRAME_UPDATE_WAS: AtomicUsize = AtomicUsize::new(0);
static RESET_WAS: AtomicUsize = AtomicUsize::new(0);
static DESTROY_WAS: AtomicUsize = AtomicUsize::new(0);
static SAID_DIRECT: AtomicBool = AtomicBool::new(false);
static SAID_TEARDOWN: AtomicBool = AtomicBool::new(false);

/// Computes the reflection resolve mode (`0` direct, `1` 2x upscaler) from
/// the title's active GI tier and VIcious's `rt_reflection_resolution` shift
/// override (`Some(0)` full 1x, `Some(1)` half 1/2x, `None` title default).
const fn resolve_for(tier: i32, shift_override: Option<u32>) -> u8 {
    match shift_override {
        Some(0) => 0,
        Some(_) => 1,
        None => {
            if tier == 3 {
                0
            } else {
                1
            }
        }
    }
}

/// Clears each entry in `first` that aliases the same nonzero object pointer
/// in `second`; returns the number of entries cleared.
fn unalias(first: &mut [u64; 3], second: &[u64; 3]) -> usize {
    let mut cleared = 0;
    for (a, b) in first.iter_mut().zip(second) {
        if *a != 0 && *a == *b {
            *a = 0;
            cleared += 1;
        }
    }
    cleared
}

/// Reads a title global at `rva`.
///
/// # Safety
/// `base` must be the mapped [`BUILD`] image and `rva` a valid aligned data
/// address within it.
unsafe fn read<T: Copy>(base: usize, rva: usize) -> T {
    // SAFETY: guaranteed by caller contract.
    unsafe { std::ptr::read_volatile((base + rva) as *const T) }
}

/// Writes a title global at `rva`.
///
/// # Safety
/// As [`read`], and `rva` must lie in writable `.data` owned by the render
/// thread.
unsafe fn write<T: Copy>(base: usize, rva: usize, value: T) {
    // SAFETY: guaranteed by caller contract.
    unsafe { std::ptr::write_volatile((base + rva) as *mut T, value) }
}

/// Synchronizes `RESOLVE` (`title+0x6B4DF58`) to match the active GI tier and
/// `rt_reflection_resolution` shift override. Returns the active GI tier.
///
/// # Safety
/// As [`write`].
unsafe fn sync_resolve(base: usize, shift_override: Option<u32>) -> i32 {
    // SAFETY: guaranteed by caller contract.
    unsafe {
        let tier = read::<i32>(base, ACTIVE_TIER);
        let want = resolve_for(tier, shift_override);
        if read::<u8>(base, RESOLVE) != want {
            write(base, RESOLVE, want);
            if want == 0 && !SAID_DIRECT.swap(true, Ordering::Relaxed) {
                let reason = if shift_override == Some(0) {
                    "rt_reflection_resolution = full"
                } else {
                    "GI Ultra"
                };
                tracing::info!(
                    "{reason}: full-resolution reflections resolved directly (title+{:#x} = 0, bypassing the 2x upscaler)",
                    RESOLVE
                );
            }
        }
        tier
    }
}

/// Detour for `sr_frame_update()`: restores `RESOLVE` using the latched active
/// reflection shift override (in case time-of-day/weather rewrote it), then
/// forwards to the original function.
extern "system" fn frame_update(a: usize, b: usize, c: usize, d: usize) -> u64 {
    let base = BASE.load(Ordering::Acquire);
    if base != 0 {
        // SAFETY: verified mapped image `.data` on the render thread.
        unsafe {
            sync_resolve(base, larp_hle::settings::rt_reflection_active_shift());
        }
    }
    // SAFETY: trampoline published before installing detour.
    let was: extern "system" fn(usize, usize, usize, usize) -> u64 =
        unsafe { std::mem::transmute(FRAME_UPDATE_WAS.load(Ordering::Acquire)) };
    was(a, b, c, d)
}

/// Detour for `sr_init_reset(i64)`: syncs `RESOLVE` before the reset using the
/// requested shift override, runs the original reset (which latches
/// `rt_reflection_resolution` at `title+0x1EEAA4A` and updates `ACTIVE_TIER`),
/// then syncs `RESOLVE` again with the latched active override. Leaves
/// `PROBE_CLAMP` untouched.
extern "system" fn reset(a: usize, b: usize, c: usize, d: usize) -> u64 {
    let base = BASE.load(Ordering::Acquire);
    if base != 0 {
        // SAFETY: verified mapped image `.data` on the render thread.
        unsafe {
            sync_resolve(base, larp_hle::settings::rt_reflection_asked_shift());
        }
    }
    // SAFETY: trampoline published before installing detour.
    let was: extern "system" fn(usize, usize, usize, usize) -> u64 =
        unsafe { std::mem::transmute(RESET_WAS.load(Ordering::Acquire)) };
    let result = was(a, b, c, d);
    if base != 0 {
        // SAFETY: as above.
        unsafe {
            let tier = sync_resolve(base, larp_hle::settings::rt_reflection_active_shift());
            tracing::debug!("GI: reflections reset at tier {tier}");
        }
    }
    result
}

/// Detour for `SR_Destroy()`: unaliases duplicate tile buffer/view pointers
/// before the title frees both arrays, preventing double-frees on reset/exit
/// when reflections were allocated at full 1x resolution.
extern "system" fn destroy(a: usize, b: usize, c: usize, d: usize) -> u64 {
    let base = BASE.load(Ordering::Acquire);
    if base != 0 {
        let mut cleared = 0;
        for (first, second) in TILES {
            // SAFETY: two `[u64; 3]` pointer tables owned by reflection
            // teardown on this thread.
            unsafe {
                let mut a = read::<[u64; 3]>(base, first);
                cleared += unalias(&mut a, &read::<[u64; 3]>(base, second));
                write(base, first, a);
            }
        }
        if cleared != 0 && !SAID_TEARDOWN.swap(true, Ordering::Relaxed) {
            tracing::info!(
                "reflections teardown: cleared {cleared} aliased tile pointer(s) so each object is freed once"
            );
        }
    }
    // SAFETY: trampoline published before installing detour.
    let was: extern "system" fn(usize, usize, usize, usize) -> u64 =
        unsafe { std::mem::transmute(DESTROY_WAS.load(Ordering::Acquire)) };
    was(a, b, c, d)
}

/// Installs the three byte-checked Build 1.0.2.1 detours (`SR_Destroy`,
/// `sr_init_reset`, `sr_frame_update`) after validating all entry prologues
/// and the read-only `PROBE_CLAMP == 32` layout guard. Aborts cleanly with no
/// detours placed if any check fails. Call before the title runs.
pub fn install(blake3_hex: &str, base: usize) {
    const WITHOUT: &str = "full-resolution reflections stay on the 2x upscaler and teardown is unguarded";
    if blake3_hex != BUILD {
        tracing::debug!("hook: none for this build (ultra_reflections)");
        return;
    }
    for e in [&FRAME_UPDATE, &RESET, &DESTROY] {
        // SAFETY: verified `BUILD` image mapped at `base`, before title threads start.
        if unsafe { std::slice::from_raw_parts((base + e.rva) as *const u8, e.bytes.len()) } != e.bytes {
            tracing::warn!("hook: {} at title+{:#x} bytes mismatch: {WITHOUT}", e.name, e.rva);
            return;
        }
    }
    // SAFETY: as above; read-only sanity check (never written).
    let clamp: i32 = unsafe { read(base, PROBE_CLAMP) };
    if clamp != PROBE_CLAMP_START {
        tracing::warn!(
            "hook: screen-probe clamp at title+{PROBE_CLAMP:#x} is {clamp}, expected {PROBE_CLAMP_START}: {WITHOUT}"
        );
        return;
    }
    BASE.store(base, Ordering::Release);
    let mut placed = 0usize;
    for (e, hook, was) in [
        (&DESTROY, destroy as *const () as usize, &DESTROY_WAS),
        (&RESET, reset as *const () as usize, &RESET_WAS),
        (&FRAME_UPDATE, frame_update as *const () as usize, &FRAME_UPDATE_WAS),
    ] {
        // SAFETY: entry bytes verified above; hooks preserve register args and
        // forward to the trampoline; no title threads run yet.
        match unsafe { larp_loader::detour(base + e.rva, e.bytes, &[], hook, was) } {
            Ok(()) => {
                placed += 1;
                tracing::debug!("hook: {} at title+{:#x} (ultra_reflections)", e.name, e.rva);
            }
            Err(err) => {
                if placed == 0 {
                    BASE.store(0, Ordering::Release);
                }
                tracing::warn!("hook: {} at title+{:#x} not placed: {err}; {WITHOUT}", e.name, e.rva);
                return;
            }
        }
    }
    tracing::info!(
        "hook: full-resolution reflection direct resolve and SR_Destroy teardown guard active (probe clamp untouched)"
    );
}

#[cfg(test)]
mod tests {
    use super::{DESTROY, FRAME_UPDATE, RESET, resolve_for, unalias};

    #[test]
    fn resolve_for_coordinates_gi_tier_and_reflection_resolution_override() {
        // `rt_reflection_resolution = title` (`None`): direct at GI Ultra (3) only.
        assert_eq!(resolve_for(3, None), 0);
        for tier in [-1, 0, 1, 2, 4] {
            assert_eq!(resolve_for(tier, None), 1, "title mode tier {tier}");
        }
        // `rt_reflection_resolution = full` (`Some(0)`): direct at every GI tier.
        for tier in [-1, 0, 1, 2, 3, 4] {
            assert_eq!(resolve_for(tier, Some(0)), 0, "full mode tier {tier}");
        }
        // `rt_reflection_resolution = half` (`Some(1)`): 2x upscaler even at GI Ultra.
        for tier in [-1, 0, 1, 2, 3, 4] {
            assert_eq!(resolve_for(tier, Some(1)), 1, "half mode tier {tier}");
        }
    }

    #[test]
    fn unalias_clears_only_matching_nonzero_entries() {
        let mut first = [0x10, 0x20, 0];
        assert_eq!(unalias(&mut first, &[0x10, 0x30, 0]), 1);
        assert_eq!(first, [0, 0x20, 0]);

        let mut distinct = [0x10, 0x20, 0x30];
        assert_eq!(unalias(&mut distinct, &[0x11, 0x21, 0x31]), 0);
        assert_eq!(distinct, [0x10, 0x20, 0x30]);

        let mut all_aliased = [0x100, 0x200, 0x300];
        assert_eq!(unalias(&mut all_aliased, &[0x100, 0x200, 0x300]), 3);
        assert_eq!(all_aliased, [0, 0, 0]);
    }

    #[test]
    fn entries_are_at_least_five_bytes_and_do_not_overlap_rt_reflection_call_site() {
        const RT_REFL_CALL_SITE_RVA: usize = 0x1EE_AA4A;
        for e in [&FRAME_UPDATE, &RESET, &DESTROY] {
            assert!(e.bytes.len() >= 5, "{}", e.name);
        }
        assert_ne!(FRAME_UPDATE.rva, RESET.rva);
        assert_ne!(RESET.rva, DESTROY.rva);
        assert_ne!(FRAME_UPDATE.rva, DESTROY.rva);
        // `sr_init_reset` detour sits at function entry, well before the
        // `rt_reflection_resolution` call-site hook at `0x1EEAA4A`.
        assert!(RESET.rva + RESET.bytes.len() <= RT_REFL_CALL_SITE_RVA);
    }

    /// `PROBE_CLAMP` is read once at install as a sanity check and never written.
    #[test]
    fn probe_clamp_is_read_only_and_never_written() {
        let source = include_str!("ultra_reflections.rs");
        let wrote = concat!("write(base, PROBE", "_CLAMP");
        assert_eq!(source.matches(wrote).count(), 0);
        let read = concat!("read(base, PROBE", "_CLAMP)");
        assert_eq!(source.matches(read).count(), 1);
    }
}
