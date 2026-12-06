//! Native widescreen, arbitrary resolution, and live FOV-scale hooks.
//!
//! All four hooks use `larp_loader::call_site` against independently verified
//! call instructions in the title image (`larp_game::hooks::Widescreen`):
//!
//! 1. `boot_mode_lookup` (`0x1E0FD1E -> 0x5C46E90`): preserves a requested
//!    non-stock output resolution while keeping the matched stock mode's
//!    refresh rate.
//! 2. `aspect_update_call` (`0x73C774 -> 0x73C790`): supplies the real output
//!    aspect ratio to the cached camera aspect global (`0x6C32270`), leaving
//!    `0x73C790` untouched for UI classification.
//! 3. `fov_aspect_call` (`0x416323B -> 0x3DDC350`): returns `16/9` for aspects
//!    wider than `16/9` so vertical FOV stays Hor+ instead of zooming in.
//! 4. `fov_apply_call` (`0x41621D8 -> 0x4163180`): applies the live
//!    `fov_scale` multiplier to the camera's vertical FOV and clamps to
//!    `[1.0, 130.0]` degrees.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use larp_game::settings::is_stock_output_size;

const WIDE_16_9: f32 = 16.0 / 9.0;
const ASPECT_EPSILON: f32 = 0.005;
const FOV_MIN_DEG: f32 = 1.0;
const FOV_MAX_DEG: f32 = 130.0;

static BOOT_MODE_LOOKUP: AtomicUsize = AtomicUsize::new(0);
static ASPECT_UPDATE_TARGET: AtomicUsize = AtomicUsize::new(0);
static FOV_ASPECT_TARGET: AtomicUsize = AtomicUsize::new(0);
static FOV_APPLY_TARGET: AtomicUsize = AtomicUsize::new(0);
static CAMERA_FOV_AT: AtomicUsize = AtomicUsize::new(0);
static DEVCFG_OUTPUT: AtomicUsize = AtomicUsize::new(0);

/// Immutable 16-byte-aligned `[width, height, refresh_num, refresh_den]`
/// published once via `OnceLock` so the title's `vmovups xmm0, [rax]` load
/// never races with any concurrent writer.
#[repr(C, align(16))]
struct ModeEntry([u32; 4]);

static CUSTOM_MODE: OnceLock<ModeEntry> = OnceLock::new();

/// Reads the boot output dimensions from `g_devcfg` if already populated,
/// falling back to `settings::run_output()` / `settings::requested_output()`.
fn active_output_size() -> Option<(u32, u32)> {
    let addr = DEVCFG_OUTPUT.load(Ordering::Acquire);
    if addr != 0 {
        // SAFETY: `g_devcfg + 0x114` is two `u32` fields inside the mapped title image.
        let (w, h) = unsafe {
            let p = addr as *const u32;
            (p.read_volatile(), p.add(1).read_volatile())
        };
        if w > 0 && h > 0 {
            return Some((w, h));
        }
    }
    larp_hle::settings::run_output().or_else(larp_hle::settings::requested_output)
}

/// Call-site wrapper for `0x5C46E90(mode_list, requested_mode) -> *const [u32; 4]`.
extern "system" fn boot_mode_lookup(list: *const u8, req: *const u32) -> *const u32 {
    // SAFETY: target stored before `call_site` patched the call instruction.
    let original: extern "system" fn(*const u8, *const u32) -> *const u32 =
        unsafe { std::mem::transmute(BOOT_MODE_LOOKUP.load(Ordering::Acquire)) };
    let found = original(list, req);

    let Some((rw, rh)) = larp_hle::settings::requested_output() else {
        return found;
    };
    if is_stock_output_size(rw, rh) || found.is_null() {
        return found;
    }

    // SAFETY: `found` is a non-null pointer to a 16-byte `[w, h, num, den]`
    // mode entry returned by `0x5C46E90`.
    let (fw, fh, rnum, rden) = unsafe {
        (
            found.read(),
            found.add(1).read(),
            found.add(2).read(),
            found.add(3).read(),
        )
    };
    if (fw, fh) == (rw, rh) {
        return found;
    }

    let entry = CUSTOM_MODE.get_or_init(|| ModeEntry([rw, rh, rnum, rden]));

    static LOGGED: AtomicBool = AtomicBool::new(false);
    if !LOGGED.swap(true, Ordering::Relaxed) {
        println!(
            "widescreen     boot mode lookup matched {fw}x{fh}@{rnum}/{rden}; preserving requested {rw}x{rh}"
        );
    }
    entry.0.as_ptr()
}

/// Call-site wrapper for `0x73C790() -> f32` inside `0x73C770`.
extern "system" fn aspect_update() -> f32 {
    if let Some((w, h)) = active_output_size() {
        let aspect = w as f32 / h as f32;
        if aspect.is_finite() && (aspect - WIDE_16_9).abs() > ASPECT_EPSILON {
            static LOGGED: AtomicBool = AtomicBool::new(false);
            if !LOGGED.swap(true, Ordering::Relaxed) {
                tracing::debug!(
                    width = w,
                    height = h,
                    aspect,
                    "widescreen: cached camera aspect overridden to output aspect"
                );
            }
            return aspect;
        }
    }
    // SAFETY: target stored before `call_site` patched the call instruction.
    let original: extern "system" fn() -> f32 =
        unsafe { std::mem::transmute(ASPECT_UPDATE_TARGET.load(Ordering::Acquire)) };
    original()
}

/// Call-site wrapper for `0x3DDC350(aspect: f32) -> f32` inside `0x4163180`.
extern "system" fn fov_aspect(aspect: f32) -> f32 {
    if aspect > WIDE_16_9 + ASPECT_EPSILON {
        return WIDE_16_9;
    }
    // SAFETY: target stored before `call_site` patched the call instruction.
    let original: extern "system" fn(f32) -> f32 =
        unsafe { std::mem::transmute(FOV_ASPECT_TARGET.load(Ordering::Acquire)) };
    original(aspect)
}

/// Call-site wrapper for `0x4163180(camera: *mut u8)` inside `0x41621D8`.
extern "system" fn fov_apply(camera: *mut u8) {
    // SAFETY: target stored before `call_site` patched the call instruction.
    let original: extern "system" fn(*mut u8) =
        unsafe { std::mem::transmute(FOV_APPLY_TARGET.load(Ordering::Acquire)) };
    original(camera);

    let scale = larp_hle::settings::fov_scale();
    if camera.is_null() || !scale.is_finite() || (scale - 1.0).abs() <= 1e-4 {
        return;
    }
    let fov_at = CAMERA_FOV_AT.load(Ordering::Relaxed);
    // SAFETY: `camera` is the live camera object just written at `+fov_at` by `0x4163180`.
    unsafe {
        let ptr = camera.add(fov_at).cast::<f32>();
        let fov = ptr.read();
        if fov.is_finite() && fov > 0.0 {
            ptr.write((fov * scale).clamp(FOV_MIN_DEG, FOV_MAX_DEG));
        }
    }
}

/// Places the widescreen, custom-resolution, and live FOV-scale call-site
/// hooks for this build in the mapped title image at `base`. Call before the
/// title runs.
pub fn install(blake3_hex: &str, base: usize) {
    let Some(w) = larp_game::hooks::hooks(blake3_hex).and_then(|h| h.widescreen) else {
        tracing::warn!("hook: none for this build (widescreen): custom resolutions and fov_scale are not hooked");
        return;
    };

    BOOT_MODE_LOOKUP.store(base + w.boot_mode_lookup_target, Ordering::Release);
    ASPECT_UPDATE_TARGET.store(base + w.aspect_update_target, Ordering::Release);
    FOV_ASPECT_TARGET.store(base + w.fov_aspect_target, Ordering::Release);
    FOV_APPLY_TARGET.store(base + w.fov_apply_target, Ordering::Release);
    CAMERA_FOV_AT.store(w.camera_fov_at, Ordering::Release);
    DEVCFG_OUTPUT.store(base + w.devcfg_output, Ordering::Release);

    let sites = [
        ("boot_mode_lookup", w.boot_mode_lookup, boot_mode_lookup as *const () as usize),
        ("aspect_update", w.aspect_update_call, aspect_update as *const () as usize),
        ("fov_aspect", w.fov_aspect_call, fov_aspect as *const () as usize),
        ("fov_apply", w.fov_apply_call, fov_apply as *const () as usize),
    ];

    let mut placed = 0usize;
    for (name, site, hook) in sites {
        // SAFETY: `site` is verified for this exact build hash, mapped at `base`,
        // `call_site` checks the expected 5 bytes before patching, and no title
        // code runs yet.
        match unsafe { larp_loader::call_site(base + site.rva, &site.bytes, hook) } {
            Ok(()) => {
                placed += 1;
                tracing::debug!("hook: widescreen {name} at title+{:#x}", site.rva);
            }
            Err(e) => {
                tracing::warn!("hook: widescreen {name} at title+{:#x} not placed: {e}", site.rva);
            }
        }
    }
    tracing::debug!("hook: widescreen placed {placed} of {} call sites", sites.len());
}
