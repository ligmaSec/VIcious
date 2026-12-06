//! Native 1:1 mouse camera look, title-thread HUD/ECS state sampler, and
//! vehicle camera auto-centre bypass.
//!
//! - `look_pull` is detoured so every camera update samples HUD quick-select,
//!   pause/modal screens, and vehicle seat on the title's own thread
//!   (`radial::sample_on_title_thread`), then adds raw 1:1 mouse counts directly
//!   to `LookInputBlock` in radians (bypassing stick deadzone, acceleration,
//!   response curves, and turn caps).
//! - `camFollowAutoCenter::Update` call site is hooked so when
//!   `mouse::auto_centre_bypassed()` is active in a vehicle, the auto-centre
//!   springs are reset to the camera's current heading/pitch after each tick.

use std::sync::atomic::{AtomicUsize, Ordering};

use larp_game::hooks::NativeMouse;
use larp_hle::modules::gameinput::radial::VehicleSeat;
use larp_hle::modules::gameinput::{mouse, radial};

static ORIGINAL_LOOK: AtomicUsize = AtomicUsize::new(0);
static AUTO_CENTRE_TARGET: AtomicUsize = AtomicUsize::new(0);
static BASE: AtomicUsize = AtomicUsize::new(0);
static ENGINE_TIME_MS: AtomicUsize = AtomicUsize::new(0);

/// Installs the look-input detour and vehicle auto-centre hook if the build
/// defines them. Call before any title code runs.
pub fn install(blake3_hex: &str, base: usize) {
    let Some(NativeMouse {
        look_pull,
        auto_centre_call,
        engine_time_ms,
        hud_wheel,
    }) = larp_game::hooks::hooks(blake3_hex).and_then(|h| h.native_mouse)
    else {
        tracing::warn!("hook: native mouse look has no entry for this build");
        return;
    };

    radial::install(base, hud_wheel);
    ENGINE_TIME_MS.store(engine_time_ms, Ordering::Relaxed);
    BASE.store(base, Ordering::Release);

    // Always install `look_pull` even if `LARP_NATIVE_MOUSE=0` so title-thread
    // HUD/pause/vehicle-seat sampling stays live; `look_pull_hook` skips camera
    // injection when `!mouse::enabled()`.
    // SAFETY: verified offsets for this exact image hash; no title threads run yet.
    match unsafe {
        larp_loader::detour(
            base + look_pull.rva,
            look_pull.entry,
            look_pull.rip_relative,
            look_pull_hook as *const () as usize,
            &ORIGINAL_LOOK,
        )
    } {
        Ok(()) => tracing::info!(
            at = format_args!("{:#x}", base + look_pull.rva),
            mouse_look = mouse::enabled(),
            "hook: native 1:1 mouse camera look placed"
        ),
        Err(e) => tracing::warn!(
            at = format_args!("{:#x}", base + look_pull.rva),
            "hook: native mouse look not placed: {e}"
        ),
    }

    // Resolve the original `camFollowAutoCenter::Update` target from the rel32 call.
    if let Some(rel) = auto_centre_call.bytes.get(1..5).and_then(|s| s.try_into().ok()) {
        let rel = i32::from_le_bytes(rel);
        let call_addr = base + auto_centre_call.rva;
        let target = (call_addr + 5).wrapping_add_signed(rel as isize);
        AUTO_CENTRE_TARGET.store(target, Ordering::Release);
        // SAFETY: verified 5-byte `E8` call site for this exact image hash; no title threads run yet.
        match unsafe {
            larp_loader::call_site(
                call_addr,
                &auto_centre_call.bytes,
                auto_centre_hook as *const () as usize,
            )
        } {
            Ok(()) => tracing::info!(
                at = format_args!("{call_addr:#x}"),
                target = format_args!("{target:#x}"),
                "hook: vehicle camera auto-centre bypass placed"
            ),
            Err(e) => tracing::warn!(
                at = format_args!("{call_addr:#x}"),
                "hook: vehicle auto-centre hook not placed: {e}"
            ),
        }
    }
    // Install title menu hover-to-select & map cursor/pan/zoom hooks for retail 1.0.2.1.
    // SAFETY: mapped title image before title threads run; prologues checked inside.
    unsafe { larp_hle::modules::gameinput::menuhook::install(blake3_hex, base) };
}

extern "system" fn look_pull_hook(block: *mut u8, arg: u32) {
    let original = ORIGINAL_LOOK.load(Ordering::Acquire);
    if original == 0 {
        return;
    }
    // SAFETY: trampoline produced by `larp_loader::detour` with identical signature.
    let original: extern "system" fn(*mut u8, u32) = unsafe { std::mem::transmute(original) };
    original(block, arg);

    // Sample HUD wheel, pause/modal state, and vehicle seat on the title's own thread.
    let (radial_active, paused) = radial::sample_on_title_thread();

    if !mouse::enabled() || !ptr_ok(block) {
        return;
    }
    if radial_active {
        // Quick-select wheel consumes raw counts on the gameinput poll thread.
        return;
    }
    if paused || larp_hle::settings::menu_open() || larp_hle::modules::gameinput::menuhook::map_active() {
        // Discard accumulated motion only; preserve held buttons and wheel queue.
        mouse::clear_motion();
        return;
    }
    let base = BASE.load(Ordering::Acquire);
    let time_at = ENGINE_TIME_MS.load(Ordering::Relaxed);
    if base == 0 || time_at == 0 {
        return;
    }
    let (dx, dy) = mouse::take_frame_delta(block as usize);
    if dx == 0 && dy == 0 {
        return;
    }
    // SAFETY: mapped static .data millisecond clock inside the title image.
    let now = unsafe { ((base + time_at) as *const u32).read_unaligned() };
    // SAFETY: `block` is the live `LookInputBlock` just populated by `original`.
    unsafe { apply(block, dx, dy, now) };
}

extern "system" fn auto_centre_hook(ac: usize, flag: u32) {
    let target = AUTO_CENTRE_TARGET.load(Ordering::Acquire);
    if target == 0 {
        return;
    }
    // SAFETY: original `camFollowAutoCenter::Update(this, flag)` resolved from the call site.
    let original: extern "system" fn(usize, u32) = unsafe { std::mem::transmute(target) };

    let saved = if mouse::auto_centre_bypassed()
        && (flag & 0xFF) == 0
        && radial::vehicle_seat() != VehicleSeat::None
        && ptr_ok(ac as *const u8)
    {
        // SAFETY: `+0xd8` and `+0xe0` hold pointers to camera heading and pitch floats.
        unsafe {
            let h_ptr = ((ac + 0xD8) as *const u64).read_unaligned();
            let p_ptr = ((ac + 0xE0) as *const u64).read_unaligned();
            if ptr_ok(h_ptr as *const u8) && ptr_ok(p_ptr as *const u8) {
                let h = (h_ptr as *const f32).read_unaligned();
                let p = (p_ptr as *const f32).read_unaligned();
                (h.is_finite() && p.is_finite()).then_some((h, p))
            } else {
                None
            }
        }
    } else {
        None
    };

    original(ac, flag);

    if let Some((h, p)) = saved {
        // SAFETY: `ac` is the live `camFollowAutoCenter` instance just updated.
        unsafe { reset_auto_centre(ac as *mut u8, h, p) };
    }
}

unsafe fn reset_spring(spring: *mut u8, val: f32) {
    // SAFETY: `camDampedSpring` 0x1c-byte layout from `camFollowAutoCenter::Reset`.
    unsafe {
        spring.cast::<f32>().write_unaligned(val);
        spring.add(0x04).cast::<f32>().write_unaligned(0.0);
        spring.add(0x10).cast::<f32>().write_unaligned(val);
        spring.add(0x18).cast::<f32>().write_unaligned(1.0);
    }
}

unsafe fn reset_auto_centre(ac: *mut u8, h: f32, p: f32) {
    let out = [h, p, 0.0f32, 0.0f32];
    // SAFETY: `camFollowAutoCenter` layout verified against `0x0B6_9900`.
    unsafe {
        let out_ptr = (ac.add(0xE8) as *const u64).read_unaligned();
        if ptr_ok(out_ptr as *const u8) {
            (out_ptr as *mut [f32; 4]).write_unaligned(out);
        }
        ac.add(0xF0).cast::<[f32; 4]>().write_unaligned(out);
        reset_spring(ac.add(0x48), 0.0);
        reset_spring(ac.add(0x64), 0.0);
        reset_spring(ac.add(0x80), h);
        reset_spring(ac.add(0x9C), p);
        ac.add(0x178).cast::<f32>().write_unaligned(0.0);
    }
}

fn ptr_ok(ptr: *const u8) -> bool {
    let at = ptr as usize;
    at >= 0x1_0000 && (at >> 47) == 0 && (at & 3) == 0
}

unsafe fn apply(block: *mut u8, dx: i32, dy: i32, now: u32) {
    // SAFETY: `block` is the live `LookInputBlock` (`+0x00..+0x98`).
    unsafe {
        let zoom_x = (block.add(0x30) as *const f32).read_unaligned();
        let zoom_y = (block.add(0x34) as *const f32).read_unaligned();
        let (dh, dp) = mouse::camera_delta(
            dx,
            dy,
            mouse::sensitivity(),
            zoom_x,
            zoom_y,
            mouse::invert_y(),
        );

        let heading = block.cast::<f32>();
        let pitch = block.add(0x04).cast::<f32>();
        let h = heading.read_unaligned();
        let p = pitch.read_unaligned();
        heading.write_unaligned(if h.is_finite() { h + dh } else { dh });
        pitch.write_unaligned(if p.is_finite() { p + dp } else { dp });

        block.add(0x8C).cast::<f32>().write_unaligned(1.0);
        block.add(0x90).cast::<u32>().write_unaligned(now);
        block.add(0x94).write(1);
    }
}
