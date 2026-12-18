//! Hooks in the title's own code, placed before it runs: the table for
//! the build is `larp_game::hooks`, the detours are the loader's, and
//! what a hook learns goes to the graphics side.

pub(crate) mod first_person;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// The retail build the title patches here are for (its image's BLAKE3), as gamingwithhomie's main names it.
const RETAIL_BUILD: &str = "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";

static MAP_MIN_ZOOM_TARGET: AtomicUsize = AtomicUsize::new(0);
static MAP_LAYER_OPACITY_TARGET: AtomicUsize = AtomicUsize::new(0);
static MAP_GEOM_DRAW_TARGET: AtomicUsize = AtomicUsize::new(0);
static MAP_PERSPECTIVE_TARGET: AtomicUsize = AtomicUsize::new(0);
static MAP_BLIP_PIP_MIX_TARGET: AtomicUsize = AtomicUsize::new(0);

unsafe extern "system" fn map_min_zoom_hook(minimum: f32, map_field: *const u8) -> f32 {
    // SAFETY: the checked call passes the configured minimum in xmm0 and
    // the live camera's map field in rdx. Preserve the title's calculation.
    unsafe {
        let original: unsafe extern "system" fn(f32, *const u8) -> f32 =
            std::mem::transmute(MAP_MIN_ZOOM_TARGET.load(Ordering::Acquire));
        let stock = original(minimum, map_field);
        larp_hle::modules::gameinput::menuhook::map_min_zoom(map_field, stock)
    }
}

unsafe extern "system" fn map_layer_opacity_hook(
    state: *const u8,
    desc: *const u8,
    zoom: f32,
) -> f32 {
    // SAFETY: verified call 0x02A6_2241 -> 0x007D_F2A0 (`rcx = S`, `rdx = desc`, `xmm2 = zoom`).
    unsafe {
        let original: unsafe extern "system" fn(*const u8, *const u8, f32) -> f32 =
            std::mem::transmute(MAP_LAYER_OPACITY_TARGET.load(Ordering::Acquire));
        let sel = larp_hle::modules::gameinput::menuhook::map_selection_zoom_for_state(
            state as u64,
            zoom,
        );
        original(state, desc, sel)
    }
}

unsafe extern "system" fn map_geom_draw_hook(draw: *mut u8, params: *mut u8) {
    // SAFETY: verified call 0x02A6_2565 -> 0x02A6_B600 (`rcx = D`, `rdx = caller-local params`
    // with `f32` zoom at `+0x30`, never mutated by callee).
    unsafe {
        let original: unsafe extern "system" fn(*mut u8, *mut u8) =
            std::mem::transmute(MAP_GEOM_DRAW_TARGET.load(Ordering::Acquire));
        if params.is_null() {
            original(draw, params);
            return;
        }
        let zoom_slot = params.add(0x30).cast::<f32>();
        let raw = zoom_slot.read();
        let sel = larp_hle::modules::gameinput::menuhook::map_selection_zoom_for_draw(
            draw as u64,
            raw,
        );
        let changed = sel.to_bits() != raw.to_bits();
        if changed {
            zoom_slot.write(sel);
        }
        original(draw, params);
        if changed {
            zoom_slot.write(raw);
        }
    }
}

unsafe extern "system" fn map_perspective_hook(
    renderer: *mut u8,
    fov: f32,
    aspect: f32,
    near: f32,
    far: f32,
    flag: u8,
) {
    // SAFETY: verified call 0x00AC_A635 -> 0x051D_15D0 (`rcx = R|D`, `xmm1..3`, stack `far`, `flag`).
    unsafe {
        let original: unsafe extern "system" fn(*mut u8, f32, f32, f32, f32, u8) =
            std::mem::transmute(MAP_PERSPECTIVE_TARGET.load(Ordering::Acquire));
        let far = larp_hle::modules::gameinput::menuhook::map_far_plane_for_renderer(
            renderer as u64,
            far,
        );
        original(renderer, fov, aspect, near, far, flag);
    }
}

unsafe extern "C" fn map_sublayer_vis_xmm(regs: *mut larp_loader::callhook::XmmRegs) {
    // SAFETY: verified call 0x0096_56ED -> 0x055B_3E40 (`r12 = R`, `xmm2 = zoom`).
    let r = unsafe { &mut *regs };
    let raw = r.xmm_f32(2);
    let sel = larp_hle::modules::gameinput::menuhook::map_selection_zoom_for_update(r.r12, raw);
    if sel.to_bits() != raw.to_bits() {
        r.set_xmm_f32(2, sel);
    }
}

unsafe extern "C" fn map_region_draw_xmm(regs: *mut larp_loader::callhook::XmmRegs) {
    // SAFETY: verified call 0x010D_DC29 -> 0x02A6_5B10 (`rsi = D`, `xmm1 = 1 / zoom`).
    let r = unsafe { &mut *regs };
    let raw = r.xmm_f32(1);
    let inv = larp_hle::modules::gameinput::menuhook::map_inv_selection_zoom_for_draw(r.rsi, raw);
    if inv.to_bits() != raw.to_bits() {
        r.set_xmm_f32(1, inv);
    }
}

unsafe extern "C" fn map_residency_load_xmm(regs: *mut larp_loader::callhook::XmmRegs) {
    // SAFETY: verified load 0x0542_1534 (`rsi = R`, `xmm0 = [rsi + 0x73C]`).
    let r = unsafe { &mut *regs };
    let raw = r.xmm_f32(0);
    let sel = larp_hle::modules::gameinput::menuhook::map_selection_zoom_for_update(r.rsi, raw);
    if sel.to_bits() != raw.to_bits() {
        r.set_xmm_f32(0, sel);
    }
}

unsafe extern "C" fn map_label_load_xmm(regs: *mut larp_loader::callhook::XmmRegs) {
    // SAFETY: verified load 0x01FB_E471 (`rsi = R`, `xmm1 = [rdi + 0x0C]`).
    let r = unsafe { &mut *regs };
    let raw = r.xmm_f32(1);
    let sel = larp_hle::modules::gameinput::menuhook::map_selection_zoom_for_update(r.rsi, raw);
    if sel.to_bits() != raw.to_bits() {
        r.set_xmm_f32(1, sel);
    }
}

unsafe extern "C" fn map_extent_cap_load_xmm(regs: *mut larp_loader::callhook::XmmRegs) {
    // SAFETY: verified load 0x02A6_195E (`rcx = D`, `xmm3 = 8192.0f` cap).
    let r = unsafe { &mut *regs };
    let cap = larp_hle::modules::gameinput::menuhook::map_extent_cap_for_draw(r.rcx);
    r.set_xmm_f32(3, cap);
}

unsafe extern "system" fn map_blip_pip_mix_hook(
    blip: *mut u8,
    cache: *mut u8,
    args: *mut u8,
    pip_wrapper: *mut u8,
    force_refresh: u8,
) {
    // SAFETY: verified call 0x02A5_DE9E -> 0x02A5_E4B0 (`rcx = B`, `rdx = cache`,
    // `r8 = A`, `r9 = pip sprite wrapper`, stack arg5 = pip-just-created flag).
    unsafe {
        let original: larp_hle::modules::gameinput::menuhook::BlipPipMixFn =
            std::mem::transmute(MAP_BLIP_PIP_MIX_TARGET.load(Ordering::Acquire));
        larp_hle::modules::gameinput::menuhook::map_blip_pip_mix(
            original,
            blip,
            cache,
            args,
            pip_wrapper,
            force_refresh,
        );
    }
}

unsafe extern "C" fn map_blip_scale_xmm(regs: *mut larp_loader::callhook::XmmRegs) {
    // SAFETY: verified mul 0x02A5_DED2 (`rsi = B`, `rdi = cache`, `rbx = A`, `r12 = C`,
    // `xmm2 = base_scale * A.scale`).
    let r = unsafe { &mut *regs };
    let raw = r.xmm_f32(2);
    let scaled = unsafe {
        larp_hle::modules::gameinput::menuhook::map_blip_scale_for_update(
            r.rsi, r.rdi, r.rbx, r.r12, raw,
        )
    };
    if scaled.to_bits() != raw.to_bits() {
        r.set_xmm_f32_low(2, scaled);
    }
}

fn decode_call_target(base: usize, site: larp_game::hooks::CallSite) -> Option<usize> {
    if site.bytes[0] != 0xE8 {
        return None;
    }
    let [_, a, b, c, d] = site.bytes;
    Some((base + site.rva + 5).wrapping_add_signed(i32::from_le_bytes([a, b, c, d]) as isize))
}

/// Installs the pause-map zoom-out floor hook together with the exterior
/// renderer selection, extent-cap, far-plane, and POI minimization hooks as one
/// atomic unit. All eleven instruction signatures are verified before patching
/// a single byte, and the floor hook is installed last so a partial allocation
/// failure leaves all renderer and marker hooks inert.
pub fn map_min_zoom(blake3_hex: &str, base: usize) {
    let Some(m) = larp_game::hooks::hooks(blake3_hex).and_then(|h| h.map_unzoom) else {
        tracing::warn!("hook: no pause map zoom-out sites for this build");
        return;
    };
    if !larp_hle::modules::gameinput::menuhook::map_lifecycle_hooked() {
        tracing::warn!(
            "hook: pause map zoom-out skipped (map lifecycle invalidation hooks unavailable)"
        );
        return;
    }
    let checks: [(&str, usize, &[u8]); 11] = [
        ("min_zoom", m.min_zoom.rva, &m.min_zoom.bytes),
        ("layer_opacity", m.layer_opacity.rva, &m.layer_opacity.bytes),
        ("sublayer_vis", m.sublayer_vis.rva, &m.sublayer_vis.bytes),
        ("geom_draw", m.geom_draw.rva, &m.geom_draw.bytes),
        ("perspective", m.perspective.rva, &m.perspective.bytes),
        ("region_draw", m.region_draw.rva, &m.region_draw.bytes),
        ("blip_pip_mix", m.blip_pip_mix.rva, &m.blip_pip_mix.bytes),
        ("residency_load", m.residency_load.rva, m.residency_load.bytes),
        ("label_load", m.label_load.rva, m.label_load.bytes),
        ("extent_cap_load", m.extent_cap_load.rva, m.extent_cap_load.bytes),
        ("blip_scale_mul", m.blip_scale_mul.rva, m.blip_scale_mul.bytes),
    ];
    for (name, rva, expected) in checks {
        // SAFETY: title image is mapped at `base` and no title threads run yet.
        let found = unsafe { std::slice::from_raw_parts((base + rva) as *const u8, expected.len()) };
        if found != expected {
            tracing::warn!(
                "hook: pause map zoom-out aborted before patching ({name} at title+{rva:#x} bytes mismatch)"
            );
            return;
        }
    }
    if m.extent_cap_load.bytes.len() == 8 {
        let disp = i32::from_le_bytes(m.extent_cap_load.bytes[4..8].try_into().unwrap());
        let cap_addr = (base + m.extent_cap_load.rva + 8).wrapping_add_signed(disp as isize);
        // SAFETY: verified RIP-relative float constant in the mapped title image.
        let cap_bits = unsafe { (cap_addr as *const u32).read_unaligned() };
        if cap_bits != 8192.0f32.to_bits() {
            tracing::warn!(
                "hook: pause map zoom-out aborted before patching (extent cap bits {cap_bits:#x} != 8192.0f)"
            );
            return;
        }
    }
    let (
        Some(min_target),
        Some(opacity_target),
        Some(sublayer_target),
        Some(geom_target),
        Some(persp_target),
        Some(region_target),
        Some(blip_pip_target),
    ) = (
        decode_call_target(base, m.min_zoom),
        decode_call_target(base, m.layer_opacity),
        decode_call_target(base, m.sublayer_vis),
        decode_call_target(base, m.geom_draw),
        decode_call_target(base, m.perspective),
        decode_call_target(base, m.region_draw),
        decode_call_target(base, m.blip_pip_mix),
    ) else {
        tracing::warn!("hook: pause map zoom-out aborted (invalid call-site opcode)");
        return;
    };

    MAP_MIN_ZOOM_TARGET.store(min_target, Ordering::Release);
    MAP_LAYER_OPACITY_TARGET.store(opacity_target, Ordering::Release);
    MAP_GEOM_DRAW_TARGET.store(geom_target, Ordering::Release);
    MAP_PERSPECTIVE_TARGET.store(persp_target, Ordering::Release);
    MAP_BLIP_PIP_MIX_TARGET.store(blip_pip_target, Ordering::Release);

    // SAFETY: all eleven sites were byte-verified above before title threads start.
    // Passive renderer and marker hooks go in first; `min_zoom` goes in last so any
    // error leaves `FLOOR_SNAPSHOT` empty and every hook a pure passthrough.
    let installed = (|| -> Result<(), String> {
        unsafe {
            larp_loader::call_site(
                base + m.layer_opacity.rva,
                &m.layer_opacity.bytes,
                map_layer_opacity_hook as *const () as usize,
            )
            .map_err(|e| format!("layer_opacity: {e}"))?;
            larp_loader::callhook::redirect_call_xmm(
                base + m.sublayer_vis.rva,
                sublayer_target,
                map_sublayer_vis_xmm,
            )
            .map_err(|e| format!("sublayer_vis: {e}"))?;
            larp_loader::call_site(
                base + m.geom_draw.rva,
                &m.geom_draw.bytes,
                map_geom_draw_hook as *const () as usize,
            )
            .map_err(|e| format!("geom_draw: {e}"))?;
            larp_loader::call_site(
                base + m.perspective.rva,
                &m.perspective.bytes,
                map_perspective_hook as *const () as usize,
            )
            .map_err(|e| format!("perspective: {e}"))?;
            larp_loader::callhook::redirect_call_xmm(
                base + m.region_draw.rva,
                region_target,
                map_region_draw_xmm,
            )
            .map_err(|e| format!("region_draw: {e}"))?;
            larp_loader::call_site(
                base + m.blip_pip_mix.rva,
                &m.blip_pip_mix.bytes,
                map_blip_pip_mix_hook as *const () as usize,
            )
            .map_err(|e| format!("blip_pip_mix: {e}"))?;
            larp_loader::callhook::hook_xmm_site(
                base + m.residency_load.rva,
                m.residency_load.bytes,
                true,
                map_residency_load_xmm,
            )
            .map_err(|e| format!("residency_load: {e}"))?;
            larp_loader::callhook::hook_xmm_site(
                base + m.label_load.rva,
                m.label_load.bytes,
                true,
                map_label_load_xmm,
            )
            .map_err(|e| format!("label_load: {e}"))?;
            larp_loader::callhook::hook_xmm_site(
                base + m.extent_cap_load.rva,
                m.extent_cap_load.bytes,
                false,
                map_extent_cap_load_xmm,
            )
            .map_err(|e| format!("extent_cap_load: {e}"))?;
            larp_loader::callhook::hook_xmm_site(
                base + m.blip_scale_mul.rva,
                m.blip_scale_mul.bytes,
                true,
                map_blip_scale_xmm,
            )
            .map_err(|e| format!("blip_scale_mul: {e}"))?;
            larp_loader::call_site(
                base + m.min_zoom.rva,
                &m.min_zoom.bytes,
                map_min_zoom_hook as *const () as usize,
            )
            .map_err(|e| format!("min_zoom: {e}"))?;
        }
        Ok(())
    })();

    match installed {
        Ok(()) => {
            larp_hle::modules::gameinput::menuhook::set_map_min_zoom_hooked(true);
            tracing::info!("hook: pause map zoom-out installed (11 sites)");
        }
        Err(e) => tracing::warn!("hook: pause map zoom-out skipped ({e})"),
    }
}

/// Lets the retail build's per-object tint lookup (`+0x50EB750`) give up
/// when the object is not in the table. The title probes the table's
/// 16-slot groups until it finds the key and never stops at an empty slot,
/// so a missing key spins its render worker forever and no frame begins
/// again. That happens when an object is still in a view's draw list after
/// its entry was removed, as when the house repairs task completes. The
/// probe's step to the next group (`+0x50EB9D1`) jumps to int3 padding
/// (`+0x55E824D`), which returns through the function's own exit
/// (`+0x50EB910`) if the group has an empty slot and steps on otherwise.
/// The object then draws without its tint. Call before the title runs.
pub fn tint_lookup_exit(blake3_hex: &str, base: usize) {
    const STEP: usize = 0x050E_B9D1;
    const CAVE: usize = 0x055E_824D;
    const EXIT: usize = 0x050E_B910;
    const LOOP: usize = 0x050E_B80F;
    if blake3_hex != RETAIL_BUILD {
        return;
    }
    let rel = |from_end: usize, to: usize| ((to as i64 - from_end as i64) as i32).to_le_bytes();
    let mut cave = vec![
        0x4C, 0x8D, 0x1C, 0xC0, // lea r11, [rax + rax*8]
        0x49, 0xC1, 0xE3, 0x04, // shl r11, 4
        0xC4, 0xA1, 0x7A, 0x6F, 0x0C, 0x1A, // vmovdqu xmm1, [rdx + r11]
        0xC5, 0x79, 0xD7, 0xD9, // vpmovmskb r11d, xmm1: one bit per empty (0x80) slot
        0x45, 0x85, 0xDB, // test r11d, r11d
        0x0F, 0x85, // jne EXIT
    ];
    cave.extend(rel(CAVE + cave.len() + 4, EXIT));
    cave.extend([0xFF, 0xC0, 0xE9]); // inc eax; jmp LOOP
    cave.extend(rel(CAVE + cave.len() + 4, LOOP));
    let padding = vec![0xCC; cave.len()];
    let mut step = vec![0xE9];
    step.extend(rel(STEP + 5, CAVE));
    step.extend([0x90, 0x90]);
    let stock_step = [0xFF, 0xC0, 0xE9, 0x37, 0xFE, 0xFF, 0xFF]; // inc eax; jmp LOOP
    // SAFETY: verified retail build hash, and no title code runs yet; both
    // writes check the exact stock bytes first, and the padding is written
    // before the jump into it.
    let placed = unsafe {
        larp_loader::patch(base + CAVE, &padding, &cave)
            .and_then(|()| larp_loader::patch(base + STEP, &stock_step, &step))
    };
    match placed {
        Ok(()) => tracing::info!("hook: tint lookup returns on a missing key"),
        Err(e) => tracing::warn!("hook: tint lookup not patched: {e}"),
    }
}

/// Patches the title's constant buffer uploads in the image at `base` to
/// allocate on 256 bytes of the transient pool, if it is a build we have
/// them for (`larp_game::hooks::Hooks::constant_alignments`): a table's
/// constant view in the fed graphics heap is then on 256 bytes of its card
/// buffer, and bound where it is with no copy where no heap view reads it
/// (`larp_gpu`'s `draw::table_constants`). Without them such a view is
/// copied into the list's scratch memory there, as any view off 256 bytes
/// is. Call before the title runs.
pub fn constant_uploads(blake3_hex: &str, base: usize) {
    let Some(hooks) = larp_game::hooks::hooks(blake3_hex).filter(|h| !h.constant_alignments.is_empty()) else {
        tracing::warn!("hook: none for this build (constant buffer uploads): tables' constant views are copied");
        return;
    };
    let placed = hooks
        .constant_alignments
        .iter()
        // SAFETY: the table is for this exact image (its hash), mapped at
        // `base`, and no title code runs yet; `mov r8d, 10h` becomes
        // `mov r8d, 100h`.
        .filter(|&&rva| match unsafe {
            larp_loader::patch(base + rva, &[0x41, 0xB8, 0x10, 0, 0, 0], &[0x41, 0xB8, 0, 1, 0, 0])
        } {
            Ok(()) => true,
            Err(e) => {
                tracing::warn!("hook: constant alignment at title+{rva:#x} not patched: {e}");
                false
            }
        })
        .count();
    tracing::debug!(
        "hook: {placed} of {} constant buffer uploads allocate on 256 bytes of the transient pool (bound in place)",
        hooks.constant_alignments.len()
    );
}

/// Whether the title is in its mode without an audio output, as the last
/// [`audio_output_mode`] saw it.
static AUDIO_NO_OUTPUT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Entered at `aud_engine_set_no_output_q(engine, on)`: says when the title
/// gives up on an audio output, and when it has one again after that.
unsafe extern "C" fn audio_output_mode(regs: *mut larp_loader::callhook::Regs) {
    // SAFETY: the thunk passes its saved registers.
    let on = unsafe { (*regs).rdx } & 0xFF != 0;
    let was = AUDIO_NO_OUTPUT.swap(on, Ordering::Relaxed);
    // The title drops its output while it is being ended; that is no fault.
    if on && !was && larp_hle::modules::lifecycle::ending() {
        tracing::debug!("audio: the title let its output go while ending");
    } else if on && !was {
        tracing::warn!(
            "audio: the title found no audio output it could use and runs without sound (it may stay silent until the playback device changes or the game restarts)"
        );
    } else if !on && was {
        tracing::info!("audio: the title has an output again");
    }
}

/// Points the early return of the title's audio mix, taken when it has no
/// output stream, at the function's own exit that gives the stream
/// manager's lock back, and says when the title runs without an output
/// (`larp_game::hooks::AudioMixUnlock`), if it is a build we have them
/// for. Without the first, once the title's setup of the playback device
/// has failed the audio thread waits for the lock forever and the title
/// breaks when an effect command buffer is full. Call before the title
/// runs.
pub fn audio_mix_unlock(blake3_hex: &str, base: usize) {
    let Some(p) = larp_game::hooks::hooks(blake3_hex).and_then(|h| h.audio_mix_unlock.as_ref()) else {
        tracing::warn!(
            "hook: none for this build (audio mix lock): without a playback device the title's audio stalls and it breaks"
        );
        return;
    };
    let f = &p.no_output;
    // SAFETY: the table is for this exact image (its hash), mapped at
    // `base`, and no title code runs yet; `hook_entry` checks the prologue,
    // which is whole instructions without a relative operand.
    if let Err(e) = unsafe { larp_loader::callhook::hook_entry(base + f.rva, f.entry, audio_output_mode) } {
        tracing::warn!("hook: audio output mode not watched: {e}");
    }
    // SAFETY: the table is for this exact image (its hash), mapped at
    // `base`; a read of its code.
    let tail = unsafe { std::slice::from_raw_parts((base + p.tail) as *const u8, p.tail_bytes.len()) };
    if tail != p.tail_bytes {
        tracing::warn!(
            "hook: audio mix lock not patched: the unlocking exit at title+{:#x} is {tail:02x?}, expected {:02x?}",
            p.tail,
            p.tail_bytes
        );
        return;
    }
    let Some(new) = p.patched() else {
        tracing::warn!("hook: audio mix lock not patched: the unlocking exit is out of a jump's reach");
        return;
    };
    // SAFETY: as above, and no title code runs yet; a `je rel32` becomes
    // one of the same length to another exit of the same function.
    match unsafe { larp_loader::patch(base + p.rva, &p.bytes, &new) } {
        Ok(()) => tracing::debug!("hook: the audio mix gives the stream lock back when it has no output stream"),
        Err(e) => tracing::warn!("hook: audio mix lock at title+{:#x} not patched: {e}", p.rva),
    }
}

/// The write-combined heap's size given to the title in place of the
/// console's: the most its allocator's u32 offsets hold, on the heap's
/// 2 MiB pages.
const WC_HEAP: u64 = 0xF000_0000;
/// The back-buffer bump pool's floor size given to the title in place of the
/// console's (192 MiB): fits two 4K planes (double- or triple-buffered),
/// while the waste break is NOPped so smaller resolutions do not trip it.
const BACKBUFFER_POOL: u32 = 0x0C00_0000;
/// Upper cap for dynamic back-buffer bump pool sizing (512 MiB).
const BACKBUFFER_POOL_MAX: u64 = 0x2000_0000;
/// The alias pool's pages given to the title in place of the console's
/// (2 GiB): the title turns the count into bytes in 32 bits.
const ALIAS_PAGES: u32 = 0x8000;

/// Call-site target and `g_devcfg` addresses for dynamic back-buffer pool sizing.
static BACKBUFFER_POOL_CREATE: AtomicUsize = AtomicUsize::new(0);
static BACKBUFFER_DEVCFG_OUTPUT: AtomicUsize = AtomicUsize::new(0);
static BACKBUFFER_DEVCFG_UI: AtomicUsize = AtomicUsize::new(0);
static BACKBUFFER_DEVCFG_UI_OVERLAY: AtomicUsize = AtomicUsize::new(0);

/// Computes the back-buffer pool byte size required for boot output `(out_w, out_h)`
/// and optional UI overlay plane `(ui_w, ui_h)`, 64 KiB aligned and clamped to
/// `[BACKBUFFER_POOL, BACKBUFFER_POOL_MAX]`. Returns `(bytes, clamped)`.
///
/// Stock 16:9 console modes keep the 192 MiB floor unchanged, except 4K with
/// its UI plane on (two 4K planes, ~256 MiB at the rate below, where the
/// floor holds a 4K plane beside a 1440p one at most). For custom outputs,
/// the console allocates ~16.2 B/px across the active planes (triple-
/// buffered 4 B/px targets plus alignment padding); budgeting 20 B/px + 16 MiB
/// leaves headroom and stays below 512 MiB for every resolution accepted by
/// `validate_output_size` (4:3..=32:9, max ~442 MiB at 4096x1152 + 7680x2160).
fn dynamic_backbuffer_pool_bytes(out_w: u32, out_h: u32, ui_on: bool, ui_w: u32, ui_h: u32) -> (u64, bool) {
    if larp_game::settings::is_stock_output_size(out_w, out_h) && !(ui_on && (out_w, out_h) == (3840, 2160)) {
        return (u64::from(BACKBUFFER_POOL), false);
    }
    let out_px = u64::from(out_w).saturating_mul(u64::from(out_h));
    let ui_px = if ui_on {
        u64::from(ui_w).saturating_mul(u64::from(ui_h))
    } else {
        0
    };
    let raw = out_px
        .saturating_add(ui_px)
        .saturating_mul(20)
        .saturating_add(16 << 20);
    let aligned = (raw.saturating_add(0xFFFF)) & !0xFFFF;
    let clamped = aligned > BACKBUFFER_POOL_MAX;
    (aligned.clamp(u64::from(BACKBUFFER_POOL), BACKBUFFER_POOL_MAX), clamped)
}

/// Call-site wrapper for `0x5C8F990(mgr, callback, desc)` at `0x247AD64`.
/// Raises `[desc + 8]` (pool byte size) when ultrawide output + aspect-matched
/// UI overlay planes need more than the 192 MiB floor.
extern "system" fn backbuffer_pool_creating(mgr: u64, cb: u64, desc: *mut u8) -> u64 {
    if !desc.is_null() {
        let out_addr = BACKBUFFER_DEVCFG_OUTPUT.load(Ordering::Acquire);
        let ui_addr = BACKBUFFER_DEVCFG_UI.load(Ordering::Acquire);
        let ui_flag_addr = BACKBUFFER_DEVCFG_UI_OVERLAY.load(Ordering::Acquire);
        if out_addr != 0 && ui_addr != 0 && ui_flag_addr != 0 {
            // SAFETY: `g_devcfg` globals in the mapped title image, populated
            // during `rdev_init` before back-buffer pool creation, and `desc`
            // is the live pool descriptor whose `+0x8` field was just written.
            unsafe {
                let out_p = out_addr as *const u32;
                let ui_p = ui_addr as *const u32;
                let out_w = out_p.read_volatile();
                let out_h = out_p.add(1).read_volatile();
                let ui_w = ui_p.read_volatile();
                let ui_h = ui_p.add(1).read_volatile();
                let ui_on = (ui_flag_addr as *const u8).read_volatile() != 0;
                let size_ptr = desc.add(8).cast::<u64>();
                let cur = size_ptr.read_unaligned();
                let (needed, clamped) = dynamic_backbuffer_pool_bytes(out_w, out_h, ui_on, ui_w, ui_h);
                let final_size = cur.max(needed);
                if final_size != cur {
                    size_ptr.write_unaligned(final_size);
                }
                static LOGGED: AtomicBool = AtomicBool::new(false);
                if !LOGGED.swap(true, Ordering::Relaxed) {
                    if clamped {
                        tracing::warn!(
                            out_w,
                            out_h,
                            ui_on,
                            ui_w,
                            ui_h,
                            cap_mib = BACKBUFFER_POOL_MAX >> 20,
                            "backbuffer: requested pool exceeded cap and was clamped"
                        );
                    }
                    println!(
                        "backbuffer     devcfg output {out_w}x{out_h}, UI overlay {} ({ui_w}x{ui_h}), pool {} MiB",
                        if ui_on { "on" } else { "off" },
                        final_size >> 20,
                    );
                }
            }
        }
    }
    // SAFETY: target stored before `call_site` patched the call instruction.
    let original: extern "system" fn(u64, u64, *mut u8) -> u64 =
        unsafe { std::mem::transmute(BACKBUFFER_POOL_CREATE.load(Ordering::Acquire)) };
    original(mgr, cb, desc)
}

/// `xmem_extheap_alloc_vfn` and `xmem_extheap_free_vfn` as they were.
static WC_HEAP_ALLOC: AtomicUsize = AtomicUsize::new(0);
static WC_HEAP_FREE: AtomicUsize = AtomicUsize::new(0);

/// In place of `xmem_extheap_alloc_vfn(allocator, size, align)`: the
/// function as it was, then the pages of what it handed out are committed
/// if the allocator is the write-combined heap's (`larp_gpu::wcdemand`).
extern "system" fn wc_heap_alloc(allocator: u64, size: u64, align: u64) -> u64 {
    // SAFETY: the function as it was, with its arguments.
    let original: extern "system" fn(u64, u64, u64) -> u64 =
        unsafe { std::mem::transmute(WC_HEAP_ALLOC.load(Ordering::Acquire)) };
    let at = original(allocator, size, align);
    larp_hle::wcdemand::allocated(allocator as usize, at as usize, size as usize);
    at
}

/// In place of `xmem_extheap_free_vfn(allocator, address)`: the pages only
/// this allocation holds are given back, then the function as it was.
extern "system" fn wc_heap_free(allocator: u64, at: u64) -> u64 {
    larp_hle::wcdemand::freeing(allocator as usize, at as usize);
    // SAFETY: the function as it was, with its arguments; its `rax` is passed back.
    let original: extern "system" fn(u64, u64) -> u64 =
        unsafe { std::mem::transmute(WC_HEAP_FREE.load(Ordering::Acquire)) };
    original(allocator, at)
}

/// Gives the title's write-combined heap and its alias pool room past the
/// console's (`larp_game::hooks::Capacities`), in the image at `base`,
/// if it is a build we have them for. Both are sized for the console's
/// memory, by the model the title sees, and the title stops at a break
/// when its render targets do not fit: at the render sizes and quality
/// options this host is given they do not (the pool's placer wanted 811
/// and 1293 MiB of its 710; the heap had no range for a target of the
/// output's size). Here neither size is memory: the heap is a reservation
/// committed as the title allocates from it (`larp_gpu::wcdemand`), and
/// the pool's pages are a section never committed, its targets and buffers
/// on the card only (`larp_gpu::regions`).
///
/// The pool's page numbers lie in a table in the image with room for 1 GiB
/// of pages, so the table moves to memory of ours near the image and the
/// four instructions that address it are aimed there; without that the
/// pool keeps the console's size. Call before the title runs.
pub fn capacities(blake3_hex: &str, base: usize) {
    let Some(c) = larp_game::hooks::hooks(blake3_hex).and_then(|h| h.capacities.as_ref()) else {
        tracing::warn!("hook: none for this build (capacities): the write-combined heap and the alias pool are the console's");
        return;
    };
    larp_hle::title_wc_heap(base + c.wc_heap_allocator);
    // The heap committed as it is used: both entries hooked, or the heap
    // stays the title's own commit (at the size patched below).
    let entries = [
        ("xmem_extheap_alloc_vfn", c.wc_heap_alloc, wc_heap_alloc as *const () as usize, &WC_HEAP_ALLOC),
        ("xmem_extheap_free_vfn", c.wc_heap_free, wc_heap_free as *const () as usize, &WC_HEAP_FREE),
    ];
    // SAFETY: the image is mapped at `base`; each entry's bytes are read.
    let differs = entries
        .iter()
        .find(|(_, f, ..)| unsafe { std::slice::from_raw_parts((base + f.rva) as *const u8, f.entry.len()) } != f.entry);
    match differs {
        Some((name, f, ..)) => tracing::warn!("hook: {name} at title+{:#x} is not the code the table names", f.rva),
        None => {
            // SAFETY: the table is for this exact image (its hash), mapped at `base`, its
            // entries compared above, and no title code runs yet. The alloc's detour goes
            // first: alone it commits pages that are committed already.
            let placed = entries.iter().all(|&(name, f, hook, original)| {
                match unsafe { larp_loader::detour(base + f.rva, f.entry, f.rip_relative, hook, original) } {
                    Ok(()) => true,
                    Err(e) => {
                        tracing::warn!("hook: {name} at title+{:#x} not placed: {e}", f.rva);
                        false
                    }
                }
            });
            if placed {
                larp_hle::wcdemand::arm(base + c.wc_heap_allocator);
                tracing::debug!("hook: write-combined heap reserved, committed as the title allocates from it");
            }
        }
    }
    // SAFETY (every patch below): the table is for this exact image (its
    // hash), mapped at `base`; each patch replaces bytes it compares
    // first with as many, and no title code runs yet.
    let heap = c
        .wc_heap
        .iter()
        .filter(|&&(rva, size)| match unsafe {
            larp_loader::patch(base + rva, &size.to_le_bytes(), &WC_HEAP.to_le_bytes())
        } {
            Ok(()) => true,
            Err(e) => {
                tracing::warn!("hook: write-combined heap size at title+{rva:#x} not patched: {e}");
                false
            }
        })
        .count();
    tracing::debug!(
        "hook: write-combined heap of {WC_HEAP:#x} bytes in {heap} of {} rows of the title's sizes",
        c.wc_heap.len()
    );

    // Back-buffer bump pool: remove the unused-space <= 2 MiB break first
    // (otherwise enlarging the pool would trip it even at 4K), then raise
    // both console models' pool sizes so higher resolutions fit on Series S
    // (which allocates both a main plane and a 4K UI plane) and lower
    // resolutions do not break on either model.
    // SAFETY: the table is for this exact image (its hash), mapped at
    // `base`; `patch` compares the old bytes first, and no title code runs yet.
    match unsafe { larp_loader::patch(base + c.backbuffer_waste_break, &[0x76, 0x01, 0xCC], &[0x90, 0x90, 0x90]) } {
        Ok(()) => {
            let pools = c
                .backbuffer_pool
                .iter()
                .filter(|&&(rva, opcode, size)| {
                    let code = |n: u32| {
                        let mut code = [opcode; 5];
                        code[1..].copy_from_slice(&n.to_le_bytes());
                        code
                    };
                    match unsafe { larp_loader::patch(base + rva, &code(size), &code(BACKBUFFER_POOL)) } {
                        Ok(()) => true,
                        Err(e) => {
                            tracing::warn!("hook: back-buffer pool size at title+{rva:#x} not patched: {e}");
                            false
                        }
                    }
                })
                .count();
            tracing::debug!(
                "hook: back-buffer pool of {BACKBUFFER_POOL:#x} bytes ({} MiB) in {pools} of {} console models' sizes, waste break removed",
                BACKBUFFER_POOL >> 20,
                c.backbuffer_pool.len()
            );
            BACKBUFFER_POOL_CREATE.store(base + c.backbuffer_pool_create_target, Ordering::Release);
            BACKBUFFER_DEVCFG_OUTPUT.store(base + c.devcfg_output, Ordering::Release);
            BACKBUFFER_DEVCFG_UI.store(base + c.devcfg_ui, Ordering::Release);
            BACKBUFFER_DEVCFG_UI_OVERLAY.store(base + c.devcfg_ui_overlay, Ordering::Release);
            // SAFETY: verified call site for this build hash; waste break was
            // already NOPped above, and no title code runs yet.
            match unsafe {
                larp_loader::call_site(
                    base + c.backbuffer_pool_create.rva,
                    &c.backbuffer_pool_create.bytes,
                    backbuffer_pool_creating as *const () as usize,
                )
            } {
                Ok(()) => tracing::debug!(
                    "hook: back-buffer pool creation at title+{:#x} (dynamic sizing up to {} MiB)",
                    c.backbuffer_pool_create.rva,
                    BACKBUFFER_POOL_MAX >> 20,
                ),
                Err(e) => tracing::warn!(
                    "hook: back-buffer pool creation at title+{:#x} not placed: {e}; pool stays at {} MiB",
                    c.backbuffer_pool_create.rva,
                    BACKBUFFER_POOL >> 20,
                ),
            }
        }
        Err(e) => tracing::warn!(
            "hook: back-buffer waste break at title+{:#x} not patched: {e}; back-buffer pool left at the console's size",
            c.backbuffer_waste_break
        ),
    }

    let table = match larp_loader::near_data(base + c.alias_page_table, ALIAS_PAGES as usize * 8) {
        Ok(table) => table,
        Err(e) => {
            tracing::warn!("hook: alias pool not enlarged: {e}");
            return;
        }
    };
    // An instruction that addresses the table, aimed at `to`.
    let lea = |rva: usize, head: [u8; 3], to: usize| -> Option<[u8; 7]> {
        let disp = i32::try_from(to as i64 - (base + rva + 7) as i64).ok()?;
        let mut code = [0u8; 7];
        code[..3].copy_from_slice(&head);
        code[3..].copy_from_slice(&disp.to_le_bytes());
        Some(code)
    };
    let image = base + c.alias_page_table;
    let mut moved = 0;
    for &(rva, head) in &c.alias_page_table_uses {
        let done = match (lea(rva, head, image), lea(rva, head, table)) {
            (Some(old), Some(new)) => unsafe { larp_loader::patch(base + rva, &old, &new) }.map_err(|e| e.to_string()),
            _ => Err("the table of ours is out of reach".to_owned()),
        };
        if let Err(e) = done {
            tracing::warn!("hook: alias pool not enlarged: its page table's use at title+{rva:#x}: {e}");
            break;
        }
        moved += 1;
    }
    if moved < c.alias_page_table_uses.len() {
        // All four or none: the page allocation fills the table the placer reads.
        for &(rva, head) in &c.alias_page_table_uses[..moved] {
            if let (Some(old), Some(new)) = (lea(rva, head, image), lea(rva, head, table)) {
                // SAFETY: as above; the bytes written a moment ago.
                let _ = unsafe { larp_loader::patch(base + rva, &new, &old) };
            }
        }
        return;
    }
    let pages = c
        .alias_pages
        .iter()
        .filter(|&&(rva, opcode, count)| {
            let code = |n: u32| {
                let mut code = [opcode; 5];
                code[1..].copy_from_slice(&n.to_le_bytes());
                code
            };
            match unsafe { larp_loader::patch(base + rva, &code(count), &code(ALIAS_PAGES)) } {
                Ok(()) => true,
                Err(e) => {
                    tracing::warn!("hook: alias pool page count at title+{rva:#x} not patched: {e}");
                    false
                }
            }
        })
        .count();
    if pages > 0 {
        larp_hle::alias_pool_pages(ALIAS_PAGES as usize);
    }
    tracing::debug!(
        "hook: alias pool of {ALIAS_PAGES:#x} pages ({} MiB) in {pages} of {} console models' counts, its page table moved to {table:#x}",
        ALIAS_PAGES as usize >> 4,
        c.alias_pages.len()
    );
}

/// `slot_ensure` as it was, and the title's lock functions and the range
/// allocator's lock token, as addresses (`larp_game::hooks::RangeAllocator`).
static SLOT_ENSURE: AtomicUsize = AtomicUsize::new(0);
static RANGE_LOCK: [AtomicUsize; 3] = [const { AtomicUsize::new(0) }; 3];

/// In place of `slot_ensure(owner, size, slot)`: the function, with the
/// range allocator's lock held from its unlocked size check to its last
/// allocation, so two workers cannot both allocate a slot's live node.
/// The lock is the title's own and recursive: the frees and allocations
/// inside take it again as they did.
extern "system" fn slot_ensuring(owner: u64, size: u64, slot: u64) -> u64 {
    let [lock_fn, unlock_fn, lock] = [0, 1, 2].map(|i| RANGE_LOCK[i].load(Ordering::Acquire));
    // SAFETY: the title's function as it was and its lock functions, whose
    // addresses were stored before the detour was placed; the registers
    // reach the function as its caller set them.
    unsafe {
        let original: extern "system" fn(u64, u64, u64) -> u64 = std::mem::transmute(SLOT_ENSURE.load(Ordering::Acquire));
        let enter: extern "system" fn(usize) = std::mem::transmute(lock_fn);
        let leave: extern "system" fn(usize) = std::mem::transmute(unlock_fn);
        enter(lock);
        let result = original(owner, size, slot);
        leave(lock);
        result
    }
}

/// Detours the title's `slot_ensure` in the image at `base` to run under
/// its range allocator's lock, and has `is_free_node` refuse 0xFFFF, if it
/// is a build we have the offsets for (`larp_game::hooks::RangeAllocator`).
/// Without the first two workers can link one node twice, and the title
/// hangs minutes to hours into play at a busy place and ends at its
/// watchdog. Call before the title runs.
pub fn range_allocator(blake3_hex: &str, base: usize) {
    let Some(r) = larp_game::hooks::hooks(blake3_hex).and_then(|h| h.range_allocator) else {
        tracing::warn!("hook: none for this build (range allocator): its race can hang the title");
        return;
    };
    for (i, rva) in [r.lock_fn, r.unlock_fn, r.lock].into_iter().enumerate() {
        RANGE_LOCK[i].store(base + rva, Ordering::Release);
    }
    let f = r.slot_ensure;
    // SAFETY: the table is for this exact image (its hash), mapped at
    // `base`, and no title code runs yet.
    match unsafe {
        larp_loader::detour(base + f.rva, f.entry, f.rip_relative, slot_ensuring as *const () as usize, &SLOT_ENSURE)
    } {
        Ok(()) => tracing::debug!("hook: range allocator's slot_ensure at title+{:#x} runs under its lock", f.rva),
        Err(e) => tracing::warn!("hook: range allocator's slot_ensure at title+{:#x} not placed: {e}; its race can hang the title", f.rva),
    }

    // `cmp [rip+disp32], cx; je +0Ah` becomes `jbe +0Ah`.
    let at = r.is_free_node_head;
    let Ok(disp) = i32::try_from(r.head as i64 - (at + 7) as i64) else {
        tracing::warn!("hook: range allocator's is_free_node at title+{at:#x} not patched: its head is out of reach");
        return;
    };
    let mut old = [0x66, 0x39, 0x0D, 0, 0, 0, 0, 0x74, 0x0A];
    old[3..7].copy_from_slice(&disp.to_le_bytes());
    let mut new = old;
    new[7] = 0x76;
    // SAFETY: as above; the patch compares all nine bytes first.
    match unsafe { larp_loader::patch(base + at, &old, &new) } {
        Ok(()) => tracing::debug!("hook: range allocator's is_free_node at title+{at:#x} refuses indices from its head up"),
        Err(e) => tracing::warn!("hook: range allocator's is_free_node at title+{at:#x} not patched: {e}"),
    }
}

/// The title's functions as they were, for the detours below, and where
/// its globals for the pager's windows are.
static RELEASE: AtomicUsize = AtomicUsize::new(0);
static RELEASE_MAP: AtomicUsize = AtomicUsize::new(0);
static VERTEX_FILLS: [AtomicUsize; 3] = [const { AtomicUsize::new(0) }; 3];
static WINDOW_GLOBALS: [AtomicUsize; 3] = [const { AtomicUsize::new(0) }; 3];

/// The pager's windows as the title's globals hold them now.
fn pager_windows() -> larp_hle::streamed::Windows {
    // SAFETY: the title's globals, eight bytes each, in its mapped image
    // (their addresses were stored before any detour could run).
    let read = |i: usize| unsafe { (WINDOW_GLOBALS[i].load(Ordering::Relaxed) as *const usize).read_volatile() };
    larp_hle::streamed::Windows { cpu: read(0), size: read(1), gpu: read(2) }
}

/// The physical chunks of a resource map as the title lays it out: counts
/// of virtual and physical chunks at +0 and +1, chunks of 24 bytes
/// `{source, destination, size}` from +16, the physical ones after the
/// virtual ones; (destination, size) of each.
///
/// # Safety
/// `map` is a resource map the title passed to one of its functions, alive
/// for the call.
unsafe fn physical_chunks(map: *const u8) -> Vec<(usize, usize)> {
    // SAFETY: by the contract, the header and the chunks it counts.
    unsafe {
        let (virtuals, physicals) = (usize::from(map.read()), usize::from(map.add(1).read()));
        (virtuals..virtuals + physicals)
            .map(|i| {
                let chunk = map.add(16 + 24 * i).cast::<u64>();
                (chunk.add(1).read_unaligned() as usize, chunk.add(2).read_unaligned() as usize)
            })
            .collect()
    }
}

/// In place of `xmem_pager_writeback_ranges_if_unaliased_q(map)`, with the
/// layer's allocator in the pager's place (`larp_gpu::pager`): the map's
/// physical chunks are final. The title's function does nothing else on a
/// console with a GPU, and with the pager's windows one it writes the
/// chunks' cache lines back, which is the console's concern and not the
/// host's. It has no result (what it leaves in the register is the window's
/// address or its loop's counter).
extern "system" fn chunks_placed(map: *const u8) {
    // SAFETY: the map the title passed, alive for this call.
    let chunks = unsafe { physical_chunks(map) };
    larp_hle::streamed::placed(pager_windows(), &chunks);
}

/// In place of `xmem_stream_free_single_chunk_q(address, size,
/// is_physical)`: a physical chunk stops being final, then the function
/// gives it back (from then on it can be handed out again).
extern "system" fn chunk_released(address: u64, size: u64, is_physical: u64) -> u64 {
    // SAFETY: as above, three arguments.
    let original: extern "system" fn(u64, u64, u64) -> u64 =
        unsafe { std::mem::transmute(RELEASE.load(Ordering::Acquire)) };
    // A byte, in the low byte of its register.
    if is_physical & 0xff != 0 {
        larp_hle::streamed::released(
            pager_windows(),
            address as usize,
            size as usize,
            larp_hle::streamed::Release::Chunk,
        );
    }
    original(address, size, is_physical)
}

/// In place of `xmem_resource_map_release_q(manager, map)`: the map's
/// physical chunks that go back other than through
/// `xmem_stream_free_single_chunk_q` (under 0x801 bytes, to the tiny slab;
/// all of a map with a page count at +2) stop being final, then the
/// function releases the map.
extern "system" fn map_released(manager: usize, map: *const u8) -> u64 {
    // SAFETY: as above, two arguments.
    let original: extern "system" fn(usize, *const u8) -> u64 =
        unsafe { std::mem::transmute(RELEASE_MAP.load(Ordering::Acquire)) };
    // SAFETY: the map the title passed, alive for this call.
    let (whole, chunks) = unsafe { (map.add(2).cast::<u16>().read_unaligned() != 0, physical_chunks(map)) };
    let windows = pager_windows();
    for (address, size) in chunks {
        if address != 0 && (whole || size < 0x801) {
            larp_hle::streamed::released(windows, address, size, larp_hle::streamed::Release::InMap);
        }
    }
    original(manager, map)
}

/// In place of one of the three functions that write the vertices of a
/// vertex-buffer editor copy (`fn(owner, ...)`): the function itself, then
/// the bytes of the vertex buffer of the copy the owner now shows are final
/// (`larp_gpu::streamed::filled`). The buffer has no resource of the API
/// (bind 9: `gbuf_wants_d3d_resource` is false), so its range is read from
/// the title's buffer object.
fn vertex_copy_filled<const N: usize>(owner: u64, b: u64, c: u64, d: u64) -> u64 {
    // SAFETY: the function as it was; it takes at most four integer
    // arguments and its `rax` is passed back as it comes.
    let original: extern "system" fn(u64, u64, u64, u64) -> u64 =
        unsafe { std::mem::transmute(VERTEX_FILLS[N].load(Ordering::Acquire)) };
    let result = original(owner, b, c, d);
    // SAFETY: the owner the title passed, alive for this call: its current
    // copy at +32 (null if none was made), the copy's vertex buffer object
    // at +32 (null if its creation failed), which the copy keeps alive.
    let (memory, len) = unsafe {
        let copy = (owner as *const u8).add(32).cast::<usize>().read_unaligned();
        let buffer = if copy == 0 { 0 } else { (copy as *const u8).add(32).cast::<usize>().read_unaligned() };
        if buffer == 0 {
            (0, 0)
        } else {
            let buffer = resource_at(buffer as *const u8);
            (buffer.memory, buffer.len)
        }
    };
    larp_hle::streamed::filled(pager_windows(), memory, len);
    result
}

extern "system" fn vertex_copy_filled_0(owner: u64, b: u64, c: u64, d: u64) -> u64 {
    vertex_copy_filled::<0>(owner, b, c, d)
}

extern "system" fn vertex_copy_filled_1(owner: u64, b: u64, c: u64, d: u64) -> u64 {
    vertex_copy_filled::<1>(owner, b, c, d)
}

extern "system" fn vertex_copy_filled_2(owner: u64, b: u64, c: u64, d: u64) -> u64 {
    vertex_copy_filled::<2>(owner, b, c, d)
}

/// Detours the streaming pager's placement and releases of chunks in the
/// image at `base`, if it is a build we have them for: what they say makes
/// physical chunks final for the host copies (`larp_gpu::streamed`).
/// Call before the title runs.
pub fn streamed_final(blake3_hex: &str, base: usize) {
    let Some(chunks) = larp_game::hooks::hooks(blake3_hex).and_then(|h| h.streamed) else {
        tracing::warn!("hook: none for this build (streamed chunks): no streamed chunk is final");
        return;
    };
    for (slot, rva) in WINDOW_GLOBALS.iter().zip([chunks.window_a, chunks.window_size, chunks.window_b]) {
        slot.store(base + rva, Ordering::Relaxed);
    }
    // The vertex copies' fills: without them a vertex copy's piece keeps
    // the bytes it had when it was made (`larp_gpu::pieces::filled`).
    let fills = [
        ("gbuf_vertex_copy_fill_q", vertex_copy_filled_0 as *const () as usize),
        ("gbuf_vertex_copy_fill_from_editor_q", vertex_copy_filled_1 as *const () as usize),
        ("gbuf_vertex_copy_fill_b_q", vertex_copy_filled_2 as *const () as usize),
    ];
    for (((name, hook), f), original) in fills.into_iter().zip(&chunks.vertex_copy_fills).zip(&VERTEX_FILLS) {
        // SAFETY: the table is for this exact image (its hash), mapped at
        // `base`, and no title code runs yet.
        match unsafe { larp_loader::detour(base + f.rva, f.entry, f.rip_relative, hook, original) } {
            Ok(()) => tracing::debug!("hook: {name} at title+{:#x} (streamed chunks)", f.rva),
            Err(e) => tracing::warn!(
                "hook: {name} at title+{:#x} not placed: {e}; vertex copies it fills keep the bytes \
                 they were made with (streamed chunks)",
                f.rva
            ),
        }
    }
    // The releases first: a placement detoured without them would leave
    // ranges final after their release.
    let detours = [
        ("xmem_stream_free_single_chunk_q", &chunks.release, chunk_released as *const () as usize, &RELEASE),
        ("xmem_resource_map_release_q", &chunks.release_map, map_released as *const () as usize, &RELEASE_MAP),
    ];
    for (name, f, hook, original) in detours {
        // SAFETY: the table is for this exact image (its hash), mapped at
        // `base`, and no title code runs yet.
        match unsafe { larp_loader::detour(base + f.rva, f.entry, f.rip_relative, hook, original) } {
            Ok(()) => tracing::debug!("hook: {name} at title+{:#x} (streamed chunks)", f.rva),
            Err(e) => {
                tracing::warn!(
                    "hook: {name} at title+{:#x} not placed: {e}; no streamed chunk is final \
                     (streamed chunks)",
                    f.rva
                );
                return;
            }
        }
    }
    let f = &chunks.place;
    // SAFETY: as above; the function is replaced for good (its entry is
    // compared first).
    match unsafe { larp_loader::replace(base + f.rva, f.entry, chunks_placed as *const () as usize) } {
        Ok(()) => tracing::debug!(
            "hook: xmem_pager_writeback_ranges_if_unaliased_q at title+{:#x} replaced (streamed chunks)",
            f.rva
        ),
        Err(e) => {
            tracing::warn!(
                "hook: xmem_pager_writeback_ranges_if_unaliased_q at title+{:#x} not replaced: {e}; no \
                 streamed chunk is final (streamed chunks)",
                f.rva
            );
            return;
        }
    }
}

/// Where the title keeps what the replacements of its pager read: the
/// windows' bases and size, the prereserved window and its size (offsets
/// resolved to addresses), and the functions the readback's destination
/// calls.
static PAGER_GLOBALS: std::sync::OnceLock<PagerGlobals> = std::sync::OnceLock::new();

struct PagerGlobals {
    window_a: usize,
    window_size: usize,
    window_b: usize,
    prereserved: usize,
    prereserved_size: usize,
    readback: larp_game::hooks::ReadbackCalls,
    base: usize,
}

fn pager_globals() -> &'static PagerGlobals {
    PAGER_GLOBALS.get().expect("set before the replacements are placed")
}

/// In place of `xmem_pager_init(window_size, pool_size)`: the arena of the
/// layer's allocator, of the window's size (the prereserved window's, which
/// overrides the argument as in the title's code), in the title's window's
/// address range (XMem flags 0x21: from 4 GiB to 2^40), published as both
/// windows; no pool, no pool view, no queue. Beside it, by the same call,
/// the range of the pieces' addresses (`larp_gpu::pieces`), of the
/// same size: reserved, never backed. 0 if the windows are set already, or
/// the arena cannot be reserved (said).
extern "system" fn pager_init(window_size: u64, _pool_size: u64) -> u64 {
    let g = pager_globals();
    // SAFETY: the title's globals, eight bytes each, in its mapped image.
    let read = |at: usize| unsafe { (at as *const u64).read_volatile() };
    if read(g.window_a) != 0 {
        return 0;
    }
    let (pre, pre_size) = (read(g.prereserved), read(g.prereserved_size));
    let size = if pre != 0 && pre_size != 0 { pre_size } else { window_size } as usize;
    const MEM_RESERVE: u32 = 0x2000;
    const PAGE_READWRITE: u32 = 4;
    let arena =
        larp_hle::modules::xmem::XMemVirtualAlloc(std::ptr::null_mut(), size, MEM_RESERVE, 0x21, PAGE_READWRITE);
    if arena.is_null() {
        larp_hle::pager::not_reserved(size);
        return 0;
    }
    larp_hle::pager::open(arena as usize, size);
    let pieces =
        larp_hle::modules::xmem::XMemVirtualAlloc(std::ptr::null_mut(), size, MEM_RESERVE, 0x21, PAGE_READWRITE);
    if pieces.is_null() {
        larp_hle::pieces::not_reserved(size);
    } else {
        larp_hle::pieces::open(pieces as usize, size);
    }
    // SAFETY: the title's globals, as above; no title thread reads them
    // before the init returns.
    unsafe {
        (g.window_size as *mut u64).write_volatile(size as u64);
        (g.window_b as *mut u64).write_volatile(arena as u64);
        (g.window_a as *mut u64).write_volatile(arena as u64);
    }
    1
}

/// In place of `xmem_pager_alloc_resource_map(cmds, map)`.
extern "system" fn pager_alloc_map(_cmds: usize, map: *mut u8) -> u64 {
    // SAFETY: the title's resource map, alive for the call.
    u64::from(unsafe { larp_hle::pager::alloc_map(map) })
}

/// In place of `xmem_pager_free_resource_map(cmds, map)`.
extern "system" fn pager_free_map(_cmds: usize, map: *mut u8) {
    // SAFETY: as above.
    unsafe { larp_hle::pager::free_map(map) }
}

/// In place of `xmem_pager_span_encode(address, size)`: no span of pool
/// pages, so every read names its destination by address.
extern "system" fn pager_span_encode(_address: u64, _size: u64) -> u64 {
    0
}

/// In place of `xmem_readback_item_alloc_dest_q(item)` (0x1409799E0, read
/// in its disassembly): it sizes the item and says where the CPU reads the
/// texture, as the title's does with three differences. The copy into a
/// block of the general heap is made whenever `tex_readback_copy_wanted_q`
/// says so (the title's test that window A is not window B is gone: the
/// card's memory is apart from the processor's here, always); the
/// texture's address is taken as it is (the title moves one in window B
/// into window A; the allocator's arena is both windows); and an item over
/// a texture the card writes reads a block of the layer's (below).
///
/// The item (`rage_tex_readback_item`): +8 its descriptor (width +8, height
/// +0xA, depth +0xC, dimension +0xE, format +0xF), +0x18 the CPU's source,
/// +0x24 the size, +0x30 the texture, +0x38 the getter, +0x40 the mip
/// (eight bytes copied), +0x48 the kind, +0x50 the copy's destination,
/// +0x58 the row pitch. The texture (`rage_gpu_resource`): +8 the count,
/// +0xC the stride (low 12 bits), +0xE the bind flags, +0x10 the memory
/// flags, +0x18 the memory, +0x20 the resource, +0x30 the attribute list,
/// +0x38 its descriptor, whose byte +0xC (+0x44) holds the flags.
extern "system" fn readback_dest(item: *mut u8) -> u64 {
    let g = pager_globals();
    let calls = &g.readback;
    let at = |rva: usize| g.base + rva;
    // SAFETY: the title's functions at their offsets in this build, with
    // the signatures read in their disassembly.
    let (substitute, blocks, bits, getter, set_getter, copy_wanted, new16, plain_size) = unsafe {
        (
            std::mem::transmute::<usize, extern "system" fn(u32) -> u32>(at(calls.substitute)),
            std::mem::transmute::<usize, extern "system" fn(u32, u32, u32) -> u32>(at(calls.blocks)),
            std::mem::transmute::<usize, extern "system" fn(u32) -> u32>(at(calls.bits)),
            std::mem::transmute::<usize, extern "system" fn(*mut u8) -> usize>(at(calls.getter)),
            std::mem::transmute::<usize, extern "system" fn(*mut u8, usize)>(at(calls.set_getter)),
            std::mem::transmute::<usize, extern "system" fn(usize, u8) -> u64>(at(calls.copy_wanted)),
            std::mem::transmute::<usize, extern "system" fn(u64) -> u64>(at(calls.new16)),
            std::mem::transmute::<usize, extern "system" fn(*mut u8) -> u32>(at(calls.plain_size)),
        )
    };
    // SAFETY: the item the title passed and its texture, alive for the call,
    // at the offsets above.
    unsafe {
        let mut format = u32::from(item.add(0xF).read());
        if (format <= 0x37 && (0x0080_0100_0010_0000u64 >> format) & 1 != 0) || format == 0x76 {
            format = substitute(format);
            item.add(0xF).write(format as u8);
        }
        let texture = item.add(0x30).cast::<*mut u8>().read_unaligned();
        // Block-compressed formats (BC1 to BC5, BC6H and BC7, and 121 to 124):
        // a row of blocks is four rows of pixels.
        let bc = (format.wrapping_sub(0x46) as u8) < 0xF
            || (format.wrapping_sub(0x5E) as u8) < 6
            || (format.wrapping_sub(0x79) as u8) < 4;
        let shift = u32::from(bc) * 2;
        let width = blocks(u32::from(item.add(8).cast::<u16>().read_unaligned()), format, 0);
        let height = blocks(u32::from(item.add(0xA).cast::<u16>().read_unaligned()), format, 0);
        // Bits times width, in bytes (per row of blocks for a compressed
        // format), on 256 bytes, at least 256.
        let row = (bits(format).wrapping_mul(width) >> ((shift ^ 3) & 31)).wrapping_add(0xFF) & 0xFFFF_FF00;
        let pitch = if row >= 0x101 { row } else { 0x100 };
        item.add(0x58).cast::<u32>().write_unaligned(pitch);
        let depth =
            if item.add(0xE).read() == 3 { u32::from(item.add(0xC).cast::<u16>().read_unaligned()) } else { 1 };
        item.add(0x24).cast::<u32>().write_unaligned(depth.wrapping_mul(height).wrapping_mul(pitch >> shift));
        item.add(0x50).cast::<u64>().write_unaligned(0);
        // A texture the card writes: the console's reader read its memory
        // in place, through a layout of the texture's. Here the item reads
        // a block of the layer's holding the item's level, rows in order at
        // the item's pitch (`crate::copyback::item_block`), through the
        // layout of the item's description (its level the first) in the
        // plain layout: swizzle mode (byte 8) 0 and flags byte 0xC without
        // 0x10, which would force a tiled mode (`tex_desc_to_d3d_desc`).
        let resource = texture.add(0x20).cast::<usize>().read_unaligned();
        if crate::copyback::card_written(resource) {
            let mut block = [0u64; 4];
            let b = block.as_mut_ptr().cast::<u8>();
            std::ptr::copy_nonoverlapping(item.add(8).cast_const(), b, 14);
            b.add(8).write(0);
            b.add(0xC).write(b.add(0xC).read() & !0x10);
            b.add(0xE).write(texture.add(0x10).read() & 3);
            b.add(0x18).cast::<u32>().write_unaligned(u32::from(texture.add(0xE).cast::<u16>().read_unaligned()));
            b.add(0x1C).write(item.add(0x48).read());
            let layout = getter(b);
            set_getter(item, layout);
            return crate::copyback::item_block(item as usize, resource, layout);
        }
        // The getter's block: the texture's descriptor (its first 14
        // bytes), the memory flags' low two bits, the item's mip (eight
        // bytes), the bind flags, the kind. The title leaves byte 15 and
        // the last three as its stack held them; here they are 0.
        let mut block = [0u64; 4];
        let b = block.as_mut_ptr().cast::<u8>();
        b.cast::<u64>().write_unaligned(texture.add(0x38).cast::<u64>().read_unaligned());
        b.add(6).cast::<u64>().write_unaligned(texture.add(0x3E).cast::<u64>().read_unaligned());
        b.add(0xE).write(texture.add(0x10).read() & 3);
        b.add(0x10).cast::<u64>().write_unaligned(item.add(0x40).cast::<u64>().read_unaligned());
        b.add(0x18).cast::<u32>().write_unaligned(u32::from(texture.add(0xE).cast::<u16>().read_unaligned()));
        b.add(0x1C).write(item.add(0x48).read());
        set_getter(item, getter(b));
        let mut memory = texture.add(0x18).cast::<u64>().read_unaligned();
        if memory == 0 {
            // The resource's GPU address (its vtable's +88).
            let resource = texture.add(0x20).cast::<*mut usize>().read_unaligned();
            let vtable = resource.read() as *const usize;
            let gpu_address: extern "system" fn(*mut usize) -> u64 = std::mem::transmute(vtable.add(11).read());
            memory = gpu_address(resource);
        }
        let bytes = u32::from(texture.add(0xC).cast::<u16>().read_unaligned() & 0xFFF)
            .wrapping_mul(texture.add(8).cast::<u32>().read_unaligned());
        if copy_wanted(texture.add(0x30).cast::<usize>().read_unaligned(), texture.add(0x44).read()) != 0 {
            memory = new16(u64::from(bytes));
            item.add(0x50).cast::<u64>().write_unaligned(memory);
        }
        item.add(0x18).cast::<u64>().write_unaligned(memory);
        let size = if bytes != 0 { bytes } else { plain_size(item.add(8)) };
        item.add(0x24).cast::<u32>().write_unaligned(size);
        u64::from(size)
    }
}

/// Replaces the streaming pager's entry points in the image at `base` with
/// the layer's allocator (`larp_gpu::pager`). All or none: every entry
/// is compared before the first is written. The layer serves streamed
/// memory only through the allocator, so a build with no table, or an
/// image whose entries are not the code the table names, is an error that
/// stops the run. Call before the title runs, and before
/// [`streamed_final`], which follows it.
/// `budget`: the pool budget the launch asked for in the title's place, in
/// bytes (`larp_gpu::pager`, `lower_budget`).
pub fn stream_pager(blake3_hex: &str, base: usize, budget: Option<u64>) -> Result<(), String> {
    let Some(p) = larp_game::hooks::hooks(blake3_hex).and_then(|h| h.stream_pager) else {
        return Err("no table of the streaming pager's entry points for this build (stream pager): the layer serves \
                    streamed memory only through its allocator in the pager's place"
            .into());
    };
    let replacements = [
        ("xmem_pager_init", p.init, pager_init as *const () as usize),
        ("xmem_pager_alloc_resource_map", p.alloc_map, pager_alloc_map as *const () as usize),
        ("xmem_pager_free_resource_map", p.free_map, pager_free_map as *const () as usize),
        ("xmem_pager_span_encode", p.span_encode, pager_span_encode as *const () as usize),
        ("xmem_readback_item_alloc_dest_q", p.readback_dest, readback_dest as *const () as usize),
    ];
    // SAFETY: the image is mapped at `base`; each entry's bytes are read.
    let differs = replacements
        .iter()
        .find(|(_, f, _)| unsafe { std::slice::from_raw_parts((base + f.rva) as *const u8, f.entry.len()) } != f.entry);
    if let Some((name, f, _)) = differs {
        return Err(format!(
            "{name} at title+{:#x} is not the code the table names (stream pager): the layer serves streamed memory \
             only through its allocator in the pager's place",
            f.rva
        ));
    }
    let _ = PAGER_GLOBALS.set(PagerGlobals {
        window_a: base + p.window_a,
        window_size: base + p.window_size,
        window_b: base + p.window_b,
        prereserved: base + p.prereserved,
        prereserved_size: base + p.prereserved_size,
        readback: p.readback_calls,
        base,
    });
    larp_hle::pager::install(
        larp_hle::pager::Title {
            lock: base + p.lock,
            lock_fn: base + p.lock_fn,
            unlock_fn: base + p.unlock_fn,
            used: base + p.used,
            budget: base + p.budget,
            starved: base + p.starved,
            peak: base + p.peak,
            categories: base + p.categories,
        },
        larp_hle::modules::dstorage::destination_in_flight,
        budget,
    );
    for (name, f, hook) in replacements {
        // SAFETY: the table is for this exact image (its hash), mapped at
        // `base`, its entries compared above, and no title code runs yet.
        match unsafe { larp_loader::replace(base + f.rva, f.entry, hook) } {
            Ok(()) => tracing::debug!("hook: {name} at title+{:#x} replaced (stream pager)", f.rva),
            // With some replaced and not all, hand-outs and releases would
            // go to two allocators.
            Err(e) => panic!("{name} at title+{:#x} not replaced after its entry was compared: {e}; the pager would be \
                              half replaced", f.rva),
        }
    }
    Ok(())
}

/// The title's function that calls a render phase, as it was; the offset
/// of the phase's number in its record; and for each number the names of
/// its zone on the card's rows and of its zone on the recording thread.
static PHASE_INVOKE: AtomicUsize = AtomicUsize::new(0);
static PHASE_ID: AtomicUsize = AtomicUsize::new(0);
static PHASE_NAMES: std::sync::OnceLock<Vec<(&'static str, &'static str)>> = std::sync::OnceLock::new();

/// In place of the title's call of a render phase: the same call, with the
/// phase named to the layer for as long as it records
/// (`larp_hle::cardzones::title_records`), and a zone on this thread.
extern "system" fn phase_invoke(phase: usize) -> u64 {
    // SAFETY: the address the detour stored, of the function's moved start.
    let original: extern "system" fn(usize) -> u64 = unsafe { std::mem::transmute(PHASE_INVOKE.load(Ordering::Acquire)) };
    // SAFETY: the title's record of the phase, which it is about to read.
    let id = unsafe { ((phase + PHASE_ID.load(Ordering::Relaxed)) as *const u32).read_unaligned() };
    let names = PHASE_NAMES.get().and_then(|names| names.get(id as usize)).copied();
    let _zone = larp_tracy::Zone::named(names.map_or("title records a phase", |n| n.1));
    let before = larp_hle::cardzones::title_records(names.map(|n| n.0));
    let result = original(phase);
    larp_hle::cardzones::title_records(before);
    result
}

/// In a build that is a profiler's client: detours the title's call of a
/// render phase in the image at `base`, if it is a build we have it for,
/// so the zones of the card's time are grouped by the phase whose work
/// they are. Call before the title runs.
pub fn render_phases(blake3_hex: &str, base: usize) {
    if !larp_tracy::ON {
        return;
    }
    const WITHOUT: &str = "the zones of the card's time are not grouped by the title's phases";
    let Some(phases) = larp_game::hooks::hooks(blake3_hex).and_then(|h| h.render_phases) else {
        tracing::warn!("hook: none for this build (render phases): {WITHOUT}");
        return;
    };
    PHASE_ID.store(phases.id, Ordering::Relaxed);
    let _ = PHASE_NAMES.set(
        (0..256u32)
            .map(|id| -> (&'static str, &'static str) {
                let text = match phases.names.iter().find(|(n, _)| *n == id) {
                    Some((_, name)) => format!("phase {id}: {name}"),
                    None => format!("phase {id}"),
                };
                let recorded = format!("title records {text}");
                (Box::leak(text.into_boxed_str()), Box::leak(recorded.into_boxed_str()))
            })
            .collect(),
    );
    let f = phases.invoke;
    // SAFETY: the table is for this exact image (its hash), mapped at
    // `base`, and no title code runs yet.
    match unsafe { larp_loader::detour(base + f.rva, f.entry, f.rip_relative, phase_invoke as *const () as usize, &PHASE_INVOKE) } {
        Ok(()) => tracing::debug!("hook: frame_render_phase_invoke at title+{:#x} (render phases)", f.rva),
        Err(e) => tracing::warn!("hook: frame_render_phase_invoke at title+{:#x} not placed: {e}; {WITHOUT} (render phases)", f.rva),
    }
}

/// `frame_render_phases_create` as it was.
static PHASES_CREATE: AtomicUsize = AtomicUsize::new(0);

/// In place of `frame_render_phases_create()`: the function, which ends
/// with the title's own wait for all its pipeline jobs, then the layer's
/// wait for the host pipelines of what it created
/// (`larp_gpu::pipeline`, `make::wait_until_all_made`).
extern "system" fn phases_created() -> u64 {
    // SAFETY: the function as it was; it takes no argument.
    let original: extern "system" fn() -> u64 = unsafe { std::mem::transmute(PHASES_CREATE.load(Ordering::Acquire)) };
    let result = original();
    larp_hle::modules::d3d12x::wait_until_all_made();
    result
}

/// Detours the routine that builds the title's render phases in the image
/// at `base`, if it is a build we have it for: the title then waits there
/// for the host pipelines too, and its world does not start before they
/// are made. Call before the title runs.
pub fn render_phases_create(blake3_hex: &str, base: usize) {
    const WITHOUT: &str = "a first run's world starts while its pipelines are still being made";
    let Some(f) = larp_game::hooks::hooks(blake3_hex).and_then(|h| h.render_phases_create) else {
        tracing::warn!("hook: none for this build (frame_render_phases_create): {WITHOUT}");
        return;
    };
    // SAFETY: the table is for this exact image (its hash), mapped at
    // `base`, and no title code runs yet.
    match unsafe { larp_loader::detour(base + f.rva, f.entry, f.rip_relative, phases_created as *const () as usize, &PHASES_CREATE) } {
        Ok(()) => tracing::debug!("hook: frame_render_phases_create at title+{:#x} (held until every pipeline is made)", f.rva),
        Err(e) => tracing::warn!("hook: frame_render_phases_create at title+{:#x} not placed: {e}; {WITHOUT}", f.rva),
    }
}

/// `frame_game_state_ingame_tick_q` as it was.
static INGAME_TICK: AtomicUsize = AtomicUsize::new(0);

/// In place of `frame_game_state_ingame_tick_q(state)`: the function,
/// between the driver's sleep with the start of a frame's simulation and
/// that simulation's end (`larp_gpu::reflex`).
extern "system" fn ingame_ticking(state: usize) -> usize {
    // SAFETY: the function as it was; its caller passes the state alone.
    let original: extern "system" fn(usize) -> usize = unsafe { std::mem::transmute(INGAME_TICK.load(Ordering::Acquire)) };
    larp_hle::reflex::tick_begin();
    let result = original(state);
    larp_hle::reflex::tick_end();
    result
}

/// `frame_post_frame_token` as it was.
static POST_FRAME_TOKEN: AtomicUsize = AtomicUsize::new(0);

/// In place of `frame_post_frame_token(token)`, which the render thread
/// calls as it begins a frame: the frame takes its number
/// (`larp_gpu::reflex`), a change of upscaler not yet taken asks for the
/// title's frame reset (`larp_gpu::dlss` `render_frame_begins`), then
/// the function, which posts the item the submit thread runs.
extern "system" fn frame_token_posting(token: u64) -> u64 {
    // SAFETY: the function as it was.
    let original: extern "system" fn(u64) -> u64 = unsafe { std::mem::transmute(POST_FRAME_TOKEN.load(Ordering::Acquire)) };
    larp_hle::reflex::frame_posted(token);
    larp_hle::dlss::render_frame_begins();
    larp_hle::settings::rt_reflection_render_frame_begins();
    original(token)
}

/// Detours the title's in-game tick and its render thread's posting of a
/// frame's token item in the image at `base`, if it is a build we have them
/// for: the driver's low latency mode then decides when a frame's
/// simulation starts, the frame's number goes with it to its present, and
/// the render thread's frame begin is where the upscaler asks for a frame reset
/// (the third place, the frame heaps' flip, is a heap event's hook). Call
/// before the title runs.
pub fn reflex(blake3_hex: &str, base: usize) {
    let hooks = larp_game::hooks::hooks(blake3_hex);
    const NO_TICK: &str = "Reflex's markers have no simulation and its sleep is not called";
    const NO_POST: &str = "no present carries its tick's frame number, and a change of upscaler waits for the next start";
    let places = [
        ("frame_game_state_ingame_tick_q", hooks.and_then(|h| h.ingame_tick), ingame_ticking as *const () as usize, &INGAME_TICK, NO_TICK),
        ("frame_post_frame_token", hooks.and_then(|h| h.post_frame_token), frame_token_posting as *const () as usize, &POST_FRAME_TOKEN, NO_POST),
    ];
    for (name, function, replacement, original, without) in places {
        let Some(f) = function else {
            tracing::warn!("hook: none for this build ({name}): {without}");
            continue;
        };
        // SAFETY: the table is for this exact image (its hash), mapped at
        // `base`, and no title code runs yet.
        match unsafe { larp_loader::detour(base + f.rva, f.entry, f.rip_relative, replacement, original) } {
            Ok(()) => {
                tracing::debug!("hook: {name} at title+{:#x} (Reflex)", f.rva);
                if std::ptr::eq(original, &POST_FRAME_TOKEN) {
                    larp_hle::dlss::render_thread_hooked();
                    larp_hle::settings::rt_reflection_render_thread_hooked();
                }
            }
            Err(e) => tracing::warn!("hook: {name} at title+{:#x} not placed: {e}; {without}", f.rva),
        }
    }
}

/// The two functions that bind a global block's shared table, as they
/// were; where the title's byte per block is and how many blocks there are;
/// the lock one thread holds while a block's table is rewritten; first
/// binds that took the lock, and those of them that found another thread
/// holding it.
static GLOBAL_TABLE_BINDS: [AtomicUsize; 2] = [const { AtomicUsize::new(0) }; 2];
static GLOBAL_TABLE_WRITTEN: [AtomicUsize; 2] = [const { AtomicUsize::new(0) }; 2];
static GLOBAL_TABLE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
static GLOBAL_TABLE_COUNTS: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];
thread_local! {
    /// This thread is inside a bind that holds the lock (a block's setter
    /// may bind another block).
    static GLOBAL_TABLE_INSIDE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// In place of `desc_global_table_bind_gfx_q(context, block)` and
/// `desc_global_table_bind_compute_q(context, block)`: the function, with
/// one thread at a time in it while the block's byte says its table is not
/// written this frame. The first thread rewrites the table and sets the
/// byte; the others wait, find the byte set and bind the address alone, so
/// no thread rewrites a table that another already records draws from
/// (`larp_game::hooks::GlobalTables`). A bind that finds the byte set
/// takes no lock: the byte is set after the last entry is written.
///
/// The title takes no lock here: two threads that find the byte clear both
/// rewrite the table, and a rewrite first writes the entry of the render
/// slot's state as the null view and then puts a view of a fresh copy
/// there. The console's card reads the entries when the lists run, after
/// every rewrite; the layer reads them as each draw is recorded
/// (`larp_gpu` `table_lists`), where a draw on one thread met another
/// thread's rewrite and read that entry as null for one frame.
fn global_table_bound<const N: usize>(context: u64, block: u64) -> u64 {
    // SAFETY: the function as it was, two integer arguments.
    let original: extern "system" fn(u64, u64) -> u64 =
        unsafe { std::mem::transmute(GLOBAL_TABLE_BINDS[N].load(Ordering::Acquire)) };
    let index = block as u32 as usize;
    let written = index < GLOBAL_TABLE_WRITTEN[1].load(Ordering::Relaxed)
        // SAFETY: the title's array of a byte per block, in its image.
        && unsafe { ((GLOBAL_TABLE_WRITTEN[0].load(Ordering::Relaxed) + index) as *const u8).read_volatile() } & 1 != 0;
    if written || GLOBAL_TABLE_INSIDE.get() {
        return original(context, block);
    }
    let held = match GLOBAL_TABLE_LOCK.try_lock() {
        Ok(held) => held,
        Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => {
            let waited = GLOBAL_TABLE_COUNTS[1].fetch_add(1, Ordering::Relaxed) + 1;
            if waited.is_power_of_two() {
                tracing::debug!(
                    "global tables: a frame's first bind found another thread in one {waited} times so far, of {} \
                     first binds",
                    GLOBAL_TABLE_COUNTS[0].load(Ordering::Relaxed) + 1
                );
            }
            GLOBAL_TABLE_LOCK.lock().unwrap_or_else(|e| e.into_inner())
        }
    };
    GLOBAL_TABLE_COUNTS[0].fetch_add(1, Ordering::Relaxed);
    GLOBAL_TABLE_INSIDE.set(true);
    let result = original(context, block);
    GLOBAL_TABLE_INSIDE.set(false);
    drop(held);
    result
}

extern "system" fn global_table_bound_gfx(context: u64, block: u64) -> u64 {
    global_table_bound::<0>(context, block)
}

extern "system" fn global_table_bound_compute(context: u64, block: u64) -> u64 {
    global_table_bound::<1>(context, block)
}

/// Detours the two functions that bind a global block's shared table in
/// the image at `base`, if it is a build we have them for, so that one
/// thread rewrites a block's table in a frame and no other thread records
/// from it meanwhile. Call before the title runs.
pub fn global_tables(blake3_hex: &str, base: usize) {
    const WITHOUT: &str = "threads that record may rewrite a shared table of views while another reads it";
    let Some(tables) = larp_game::hooks::hooks(blake3_hex).and_then(|h| h.global_tables) else {
        tracing::warn!("hook: none for this build (global tables): {WITHOUT}");
        return;
    };
    GLOBAL_TABLE_WRITTEN[0].store(base + tables.written, Ordering::Relaxed);
    GLOBAL_TABLE_WRITTEN[1].store(tables.blocks, Ordering::Relaxed);
    let binds = [
        ("desc_global_table_bind_gfx_q", global_table_bound_gfx as *const () as usize),
        ("desc_global_table_bind_compute_q", global_table_bound_compute as *const () as usize),
    ];
    for (((name, hook), f), original) in binds.into_iter().zip(&tables.binds).zip(&GLOBAL_TABLE_BINDS) {
        // SAFETY: the table is for this exact image (its hash), mapped at
        // `base`, and no title code runs yet.
        match unsafe { larp_loader::detour(base + f.rva, f.entry, f.rip_relative, hook, original) } {
            Ok(()) => tracing::debug!("hook: {name} at title+{:#x} (global tables)", f.rva),
            Err(e) => tracing::warn!("hook: {name} at title+{:#x} not placed: {e}; {WITHOUT} (global tables)", f.rva),
        }
    }
}

/// The two fill functions as they were (graphics, async compute).
static TABLE_FILLS: [AtomicUsize; 2] = [const { AtomicUsize::new(0) }; 2];

/// In place of a descriptor table fill `fn(binding block, layout, table)`:
/// the function fills the table, then the layer is told the table and its
/// layout, for the bind that follows on this thread
/// (`larp_gpu::tablefill`).
fn table_filled<const N: usize>(block: u64, layout: u64, table: u64) -> u64 {
    // SAFETY: the function as it was, three integer arguments; it returns
    // nothing, and `rax` is passed back as it comes.
    let original: extern "system" fn(u64, u64, u64) -> u64 =
        unsafe { std::mem::transmute(TABLE_FILLS[N].load(Ordering::Acquire)) };
    let result = original(block, layout, table);
    larp_hle::tablefill::filled(table, layout);
    result
}

extern "system" fn table_filled_gfx(block: u64, layout: u64, table: u64) -> u64 {
    table_filled::<0>(block, layout, table)
}

extern "system" fn table_filled_compute(block: u64, layout: u64, table: u64) -> u64 {
    table_filled::<1>(block, layout, table)
}

/// Detours the two functions that fill a transient descriptor table in the
/// image at `base`, and places the title's array of persistent tables, so
/// that the layer is told what each table a draw binds holds. Without them
/// (another build, or a detour not placed) no transient table is described
/// and every draw or dispatch that reads one is dropped: the layer has no
/// other way to a table's contents. Call before the title runs.
pub fn descriptor_tables(blake3_hex: &str, base: usize) {
    const WITHOUT: &str = "every draw or dispatch that reads a transient descriptor table is dropped";
    let Some(tables) = larp_game::hooks::hooks(blake3_hex).and_then(|h| h.descriptor_tables) else {
        tracing::error!("hook: none for this build (descriptor table fills): {WITHOUT}");
        return;
    };
    larp_hle::tablefill::persistent_tables(
        base + tables.objects,
        tables.count,
        base + tables.made,
        tables.layout_at,
        tables.table_at,
    );
    let fills = [
        ("descriptor_table_fill", table_filled_gfx as *const () as usize),
        ("cctx_descriptor_table_fill_impl", table_filled_compute as *const () as usize),
    ];
    for (((name, hook), f), original) in fills.into_iter().zip(&tables.fills).zip(&TABLE_FILLS) {
        // SAFETY: the table is for this exact image (its hash), mapped at
        // `base`, and no title code runs yet.
        match unsafe { larp_loader::detour(base + f.rva, f.entry, f.rip_relative, hook, original) } {
            Ok(()) => tracing::debug!("hook: {name} at title+{:#x} (descriptor tables)", f.rva),
            Err(e) => tracing::error!("hook: {name} at title+{:#x} not placed: {e}; {WITHOUT}", f.rva),
        }
    }
}

/// The title's functions as they were, for the write-combined heap's
/// detours below.
#[cfg(feature = "diagnostics")]
static RING_LOCK: AtomicUsize = AtomicUsize::new(0);
static TEX_UNLOCK: AtomicUsize = AtomicUsize::new(0);
static RELEASE_PARTS: AtomicUsize = AtomicUsize::new(0);
static RING_FILL: AtomicUsize = AtomicUsize::new(0);
static BUFFER_RELEASE: AtomicUsize = AtomicUsize::new(0);
/// The functions that make rings whose members are taken, as they were.
static TAKEN_RINGS: [AtomicUsize; 4] = [const { AtomicUsize::new(0) }; 4];
/// The functions that make rings whose members are buffer objects, as they
/// were.
static OBJECT_RINGS: [AtomicUsize; 1] = [const { AtomicUsize::new(0) }; 1];
/// The open-lock diagnostic's rings: where their globals are, and their
/// offsets in the image (their names).
#[cfg(feature = "diagnostics")]
static WATCHED_RINGS: [(AtomicUsize, AtomicUsize); 2] = [const { (AtomicUsize::new(0), AtomicUsize::new(0)) }; 2];

/// A title buffer's fields the write-combined heap's events need, as
/// `larp_game::hooks::WcHeapWrites` lays them out, and its bind flags
/// (+0xE, two bytes) for the diagnostics.
///
/// # Safety
/// `resource` is a resource object the title passed to one of its
/// functions, alive for the call.
pub(crate) unsafe fn resource_at(resource: *const u8) -> larp_hle::wcheap::Resource {
    // SAFETY: by the contract, the object's header.
    unsafe {
        let count = resource.add(8).cast::<u32>().read_unaligned() as usize;
        let stride = (resource.add(0xC).cast::<u16>().read_unaligned() & 0xFFF) as usize;
        larp_hle::wcheap::Resource {
            mem_flags: resource.add(0x10).cast::<u16>().read_unaligned(),
            bind: resource.add(0xE).cast::<u16>().read_unaligned(),
            memory: resource.add(0x18).cast::<u64>().read_unaligned() as usize,
            len: count * stride,
        }
    }
}

/// A title lock as it is now (`rage_tex_lock`).
///
/// # Safety
/// `lock` is a lock the title passed to one of its functions, alive for
/// the call; its resource, if not null, is alive too.
pub(crate) unsafe fn lock_at(lock: *const u8) -> larp_hle::wcheap::Lock {
    // SAFETY: by the contract, the lock's 64 bytes and its resource.
    unsafe {
        let resource = lock.add(0x30).cast::<u64>().read_unaligned() as *const u8;
        larp_hle::wcheap::Lock {
            ptr: lock.cast::<u64>().read_unaligned() as usize,
            size: lock.add(0x18).cast::<u32>().read_unaligned() as usize,
            mode: lock.add(0x3C).read(),
            resource: (!resource.is_null()).then(|| resource_at(resource)),
        }
    }
}

/// In place of `gbuf_ring_lock_write(ring, lock) -> bool` (diagnostics
/// builds): the function (which ends in `tex_lock`, told above), then a
/// lock of a watched ring is told to the open-lock diagnostic.
#[cfg(feature = "diagnostics")]
extern "system" fn ring_locked(ring: usize, lock: *mut u8) -> u64 {
    // SAFETY: as above, two arguments.
    let original: extern "system" fn(usize, *mut u8) -> u64 =
        unsafe { std::mem::transmute(RING_LOCK.load(Ordering::Acquire)) };
    let result = original(ring, lock);
    if result & 0xff != 0 {
        watched_ring_locked(ring, lock);
    }
    result
}

/// A ring lock that succeeded, if the ring is one the open-lock
/// diagnostic watches: its member locked, its members and its counter.
#[cfg(feature = "diagnostics")]
fn watched_ring_locked(ring: usize, lock: *const u8) {
    for (global, name) in &WATCHED_RINGS {
        let global = global.load(Ordering::Relaxed);
        // SAFETY: the title's global, eight bytes in its mapped image.
        if global == 0 || unsafe { (global as *const usize).read_volatile() } != ring {
            continue;
        }
        // SAFETY: the ring the title locked and the lock it passed, alive
        // for this call (`rage_gpu_buffer_ring`: members +0, flags +0x18,
        // counter +0x20; the lock's resource +0x30; a member's memory
        // +0x18).
        unsafe {
            let ring_at = ring as *const u8;
            let count: u8 = if ring_at.add(0x18).cast::<u32>().read_unaligned() & 2 != 0 { 3 } else { 2 };
            let resource = lock.add(0x30).cast::<usize>().read_unaligned();
            let mut members = [0usize; 3];
            let mut member = None;
            for i in 0..count as usize {
                let buffer = ring_at.add(8 * i).cast::<usize>().read_unaligned();
                if buffer != 0 {
                    members[i] = (buffer as *const u8).add(0x18).cast::<usize>().read_unaligned();
                }
                if buffer == resource {
                    member = Some(i as u8);
                }
            }
            let counter = ring_at.add(0x20).cast::<u64>().read_unaligned();
            larp_hle::wcheap::watched_ring_locked(name.load(Ordering::Relaxed), ring, member, members, count, counter);
        }
        return;
    }
}

/// In place of `tex_unlock(lock)`: the end of the write window is told,
/// then the function runs with the lock's mode left for the Unmap it makes
/// (the texture events take it there: `tex_lock` never passes the mode to
/// the API), and the mode is taken back after it.
extern "system" fn tex_unlocking(lock: *mut u8) -> u64 {
    // SAFETY: as above, one argument; `rax` is passed back as it comes.
    let original: extern "system" fn(*mut u8) -> u64 =
        unsafe { std::mem::transmute(TEX_UNLOCK.load(Ordering::Acquire)) };
    // SAFETY: the lock the title passed, alive for this call.
    let l = unsafe { lock_at(lock) };
    larp_hle::wcheap::unlocking(l);
    larp_hle::texevents::unlocking(Some(l.mode));
    let result = original(lock);
    larp_hle::texevents::unlocking(None);
    result
}

/// In place of `gbuf_release(buffer)`: a buffer on borrowed memory is told
/// released (one that owns its memory is told by `gbuf_release_parts`,
/// which this calls) and a buffer over streamed memory ended, its piece
/// with it (`larp_gpu::pieces`: this is where the title ends a buffer
/// object's resource, from every class's destructor and for an object it
/// makes again); then the function runs.
extern "system" fn buffer_released(buffer: *const u8) -> u64 {
    // SAFETY: as above, one argument; `rax` passed back.
    let original: extern "system" fn(*const u8) -> u64 =
        unsafe { std::mem::transmute(BUFFER_RELEASE.load(Ordering::Acquire)) };
    // SAFETY: the buffer the title passed, alive for this call.
    let resource = unsafe { resource_at(buffer) };
    larp_hle::pieces::ended(buffer as usize, resource.memory);
    larp_hle::wcheap::buffer_releasing(resource);
    original(buffer)
}

/// In place of `gbuf_ring_fill(ring, flags, factory) -> bool`: the buffers
/// created while it runs on this thread are ring members.
extern "system" fn ring_filled(ring: *mut u8, flags: u32, factory: *const u8) -> u64 {
    // SAFETY: as above, three arguments; `rax` passed back.
    let original: extern "system" fn(*mut u8, u32, *const u8) -> u64 =
        unsafe { std::mem::transmute(RING_FILL.load(Ordering::Acquire)) };
    larp_hle::wcheap::ring_filling(true);
    let result = original(ring, flags, factory);
    larp_hle::wcheap::ring_filling(false);
    result
}

/// In place of function `N` of those that make rings whose members are
/// taken (at most three arguments; the four argument registers are passed
/// as found): the ring members made while it runs on this thread are the
/// GPU's.
extern "system" fn taken_rings_made<const N: usize>(a: u64, b: u64, c: u64, d: u64) -> u64 {
    // SAFETY: the function as it was; `rax` passed back.
    let original: extern "system" fn(u64, u64, u64, u64) -> u64 =
        unsafe { std::mem::transmute(TAKEN_RINGS[N].load(Ordering::Acquire)) };
    larp_hle::wcheap::taken_rings_making(true);
    let result = original(a, b, c, d);
    larp_hle::wcheap::taken_rings_making(false);
    result
}

/// In place of function `N` of those that make rings whose members are
/// buffer objects despite their bind (at most three arguments; the four
/// argument registers are passed as found): the ring members made while it
/// runs on this thread are in the CPU-written class.
extern "system" fn object_rings_made<const N: usize>(a: u64, b: u64, c: u64, d: u64) -> u64 {
    // SAFETY: the function as it was; `rax` passed back.
    let original: extern "system" fn(u64, u64, u64, u64) -> u64 =
        unsafe { std::mem::transmute(OBJECT_RINGS[N].load(Ordering::Acquire)) };
    larp_hle::wcheap::object_rings_making(true);
    let result = original(a, b, c, d);
    larp_hle::wcheap::object_rings_making(false);
    result
}

/// In place of `gbuf_release_parts(parts)`: the buffer's memory is told
/// released, then the function gives it back.
extern "system" fn buffer_parts_released(parts: *const u8) -> u64 {
    // SAFETY: as above, one argument; `rax` passed back.
    let original: extern "system" fn(*const u8) -> u64 =
        unsafe { std::mem::transmute(RELEASE_PARTS.load(Ordering::Acquire)) };
    // SAFETY: the parts record the title passed, alive for this call.
    let (memory, cpu_kind) =
        unsafe { (parts.add(0x18).cast::<u64>().read_unaligned() as usize, parts.add(0x10).read()) };
    larp_hle::wcheap::released(memory, cpu_kind);
    original(parts)
}

/// Detours the write-combined heap's write windows (`gbuf_ring_lock_write`,
/// `tex_unlock`) and its buffers' release in the image at `base`, if it is
/// a build we have them for, and has the replacements of `tex_lock` and
/// `gbuf_create_resource` tell their events (`crate::pieces`): what they
/// say makes buffers there final for the host copies
/// (`larp_gpu::wcheap`). Call before the title runs.
pub fn wcheap_final(blake3_hex: &str, base: usize) {
    let Some(writes) = larp_game::hooks::hooks(blake3_hex).and_then(|h| h.wcheap) else {
        tracing::warn!("hook: none for this build (write-combined heap): nothing in the write-combined heap is final");
        return;
    };
    // The ends first: the release (without it a range would stay final
    // over memory handed to another owner), the unlock, then the lock's
    // event and the ring fill, then the creation's event. A failure leaves
    // the rest unplaced, and what is placed makes nothing final without
    // what follows it. The ring fill goes before the creation's event:
    // without it a ring member could not be told apart from a buffer the GPU
    // is given, and no creation is seen.
    let detours = [
        ("gbuf_release_parts", &writes.release, buffer_parts_released as *const () as usize, &RELEASE_PARTS),
        ("tex_unlock", &writes.unlock, tex_unlocking as *const () as usize, &TEX_UNLOCK),
        ("gbuf_ring_fill", &writes.ring_fill, ring_filled as *const () as usize, &RING_FILL),
    ];
    for (i, (name, f, hook, original)) in detours.into_iter().enumerate() {
        // SAFETY: the table is for this exact image (its hash), mapped at
        // `base`, and no title code runs yet.
        match unsafe { larp_loader::detour(base + f.rva, f.entry, f.rip_relative, hook, original) } {
            Ok(()) => tracing::debug!("hook: {name} at title+{:#x} (write-combined heap)", f.rva),
            Err(e) => {
                tracing::warn!(
                    "hook: {name} at title+{:#x} not placed: {e}; the hooks after it are not placed \
                     (write-combined heap)",
                    f.rva
                );
                if i == 2 {
                    crate::pieces::wcheap_hooked(false);
                }
                return;
            }
        }
    }
    crate::pieces::wcheap_hooked(true);
    // The rings whose members are taken: without a hook its rings'
    // members are mirrored ring members, as every other ring's.
    let hooks = [
        taken_rings_made::<0> as *const () as usize,
        taken_rings_made::<1> as *const () as usize,
        taken_rings_made::<2> as *const () as usize,
        taken_rings_made::<3> as *const () as usize,
    ];
    for ((f, hook), original) in writes.taken_rings.iter().zip(hooks).zip(&TAKEN_RINGS) {
        // SAFETY: as above.
        match unsafe { larp_loader::detour(base + f.rva, f.entry, f.rip_relative, hook, original) } {
            Ok(()) => tracing::debug!("hook: a creation of taken rings at title+{:#x} (write-combined heap)", f.rva),
            Err(e) => tracing::warn!(
                "hook: a creation of taken rings at title+{:#x} not placed: {e}; its rings' members are \
                 mirrored (write-combined heap)",
                f.rva
            ),
        }
    }
    // The rings whose members are buffer objects: without a hook its rings'
    // members are mirrored ring members, as every other ring's with a
    // copy-destination bind.
    let hooks = [object_rings_made::<0> as *const () as usize];
    for ((f, hook), original) in writes.object_rings.iter().zip(hooks).zip(&OBJECT_RINGS) {
        // SAFETY: as above.
        match unsafe { larp_loader::detour(base + f.rva, f.entry, f.rip_relative, hook, original) } {
            Ok(()) => tracing::debug!("hook: a creation of object rings at title+{:#x} (write-combined heap)", f.rva),
            Err(e) => tracing::warn!(
                "hook: a creation of object rings at title+{:#x} not placed: {e}; its rings' members are \
                 mirrored (write-combined heap)",
                f.rva
            ),
        }
    }
    // The open-lock diagnostic's rings and its detour of the ring lock.
    #[cfg(feature = "diagnostics")]
    {
        let watched = &writes.watched_rings;
        for ((global, name), &rva) in WATCHED_RINGS.iter().zip(watched.rings) {
            global.store(base + rva, Ordering::Relaxed);
            name.store(rva, Ordering::Relaxed);
        }
        larp_hle::wcheap::watch_rings(larp_hle::wcheap::RingWatch {
            tls_index: larp_loader::title_tls_index(),
            flags_at: watched.thread_flags,
            flags_mask: watched.thread_mask,
            live_counter: base + watched.live_counter,
            snapshot_counter: base + watched.snapshot_counter,
        });
        let f = &writes.ring_lock;
        let hook = ring_locked as *const () as usize;
        // SAFETY: as above.
        match unsafe { larp_loader::detour(base + f.rva, f.entry, f.rip_relative, hook, &RING_LOCK) } {
            Ok(()) => tracing::debug!("hook: gbuf_ring_lock_write at title+{:#x} (write-combined heap, diagnostics)", f.rva),
            Err(e) => tracing::debug!(
                "hook: gbuf_ring_lock_write at title+{:#x} not placed: {e}; the watched rings' line is empty \
                 (write-combined heap, diagnostics)",
                f.rva
            ),
        }
    }
    // The release of a buffer on borrowed memory: without it no such
    // buffer is registered (`larp_gpu::wcheap::created_borrowed`), and
    // a piece ends only when its object is made again or the allocator
    // takes its memory back (so too where a failure above left this
    // unplaced).
    let f = &writes.buffer_release;
    let hook = buffer_released as *const () as usize;
    // SAFETY: as above.
    match unsafe { larp_loader::detour(base + f.rva, f.entry, f.rip_relative, hook, &BUFFER_RELEASE) } {
        Ok(()) => {
            larp_hle::wcheap::borrowed_releases_seen();
            tracing::debug!("hook: gbuf_release at title+{:#x} (write-combined heap; a piece's end)", f.rva);
        }
        Err(e) => tracing::warn!(
            "hook: gbuf_release at title+{:#x} not placed: {e}; no buffer on borrowed memory is registered \
             (write-combined heap), and no piece ends with its buffer object",
            f.rva
        ),
    }
}

/// The title's upscaler pick as it was, and where its caps are.
static PICK_MODE: AtomicUsize = AtomicUsize::new(0);
static UPSCALER_CAPS: AtomicUsize = AtomicUsize::new(0);
/// True only after `frame_upscaler_pick_mode`'s detour actually succeeded.
static PICK_MODE_HOOKED: AtomicBool = AtomicBool::new(false);
/// True when host DLSS/FSR imports and `fsr_render_size` were hooked by `upscaler_mode`.
static HOST_UPSCALER_HOOKED: AtomicBool = AtomicBool::new(false);

/// Whether this run uses the Series S profile at a non-1080p output size.
/// Console FSR4 (mode 7) asserts 1920x1080 and divides by zero otherwise, so
/// without host DLSS/FSR we must fall back to the title's own upscaler (6).
fn series_s_non_1080p() -> bool {
    if larp_hle::console::current() != larp_hle::console::Console::SeriesS {
        return false;
    }
    let out = larp_hle::settings::run_output().or_else(larp_hle::settings::requested_output);
    matches!(out, Some((w, h)) if (w, h) != (1920, 1080))
}

/// In place of `frame_upscaler_pick_mode() -> u32`: the function itself,
/// then where it picked the title's own upscaler (6) on a device that is
/// not a Series S, FidelityFX (7) under the same condition on the caps as
/// its Series S branch (0x40), read after the call (it fills them on first
/// use), while the settings have DLSS or FSR as the title last took them
/// (`larp_gpu::dlss` `answers`). FidelityFX is then answered by that.
/// On Series S when host DLSS/FSR is not active: maps FidelityFX (7) back
/// to the title's own upscaler (6) whenever host FidelityFX imports are
/// hooked (so F10 "Off" takes effect even at 1920x1080) or when running at a
/// non-1080p output without host imports (avoiding console FSR4's 1080p
/// assertion while preserving native mode 7 at 1920x1080).
extern "system" fn upscaler_mode_picked() -> u32 {
    // SAFETY: what the detour stored before this could be reached: the
    // function as it was, which takes nothing and returns the mode in eax.
    let original: extern "system" fn() -> u32 = unsafe { std::mem::transmute(PICK_MODE.load(Ordering::Acquire)) };
    let picked = original();
    // SAFETY: the title's global, a byte in its mapped image.
    let caps = unsafe { (UPSCALER_CAPS.load(Ordering::Relaxed) as *const u8).read_volatile() };
    let host_hooked = HOST_UPSCALER_HOOKED.load(Ordering::Acquire);
    let host_answers = host_hooked && larp_hle::dlss::answers();
    if picked == 7 && !host_answers && (host_hooked || series_s_non_1080p()) {
        static SAID_GUARD: AtomicBool = AtomicBool::new(false);
        if !SAID_GUARD.swap(true, Ordering::Relaxed) {
            tracing::info!(
                host_hooked,
                "upscaler: Series S without host DLSS/FSR active; returning title upscaler (6) instead of FidelityFX (7)"
            );
        }
        return 6;
    }
    let answered = if picked == 6 && caps & 0x40 != 0 && host_answers { 7 } else { picked };
    if host_hooked {
        larp_hle::dlss::mode_picked(picked, answered);
    }
    answered
}

/// On Series S, if host DLSS/FSR did not detour `frame_upscaler_pick_mode`
/// (e.g. `LARP_UPSCALER=off` or neither runtime is available), installs the
/// lightweight `mode.pick` detour so non-1080p resolutions do not enter the
/// console FSR4 path that asserts 1920x1080. Returns `Err` if a non-1080p
/// output was requested on Series S and the guard could not be installed.
/// Call right after `dlss()`.
pub fn upscaler_series_s_guard(blake3_hex: &str, base: usize) -> Result<(), String> {
    if larp_hle::console::current() != larp_hle::console::Console::SeriesS {
        return Ok(());
    }
    if PICK_MODE_HOOKED.load(Ordering::Acquire) {
        return Ok(());
    }
    let needs_guard = matches!(
        larp_hle::settings::requested_output(),
        Some((w, h)) if (w, h) != (1920, 1080)
    );
    let Some(mode) = larp_game::hooks::hooks(blake3_hex).and_then(|h| h.upscaler_mode) else {
        if needs_guard {
            return Err(
                "Series S non-1080p output requires the upscaler mode hook (console FSR4 asserts 1920x1080), \
                 which is unavailable for this build"
                    .to_owned(),
            );
        }
        return Ok(());
    };
    UPSCALER_CAPS.store(base + mode.caps, Ordering::Relaxed);
    let f = &mode.pick;
    let entry = upscaler_mode_picked as *const () as usize;
    // SAFETY: verified for this build hash, mapped at `base`, no title code runs yet.
    match unsafe { larp_loader::detour(base + f.rva, f.entry, f.rip_relative, entry, &PICK_MODE) } {
        Ok(()) => {
            PICK_MODE_HOOKED.store(true, Ordering::Release);
            tracing::debug!(
                "hook: frame_upscaler_pick_mode at title+{:#x} (Series S non-1080p FSR guard)",
                f.rva
            );
            Ok(())
        }
        Err(e) => {
            if needs_guard {
                return Err(format!(
                    "Series S non-1080p output requires the upscaler mode hook at title+{:#x} \
                     (console FSR4 asserts 1920x1080), but installing it failed: {e}",
                    f.rva
                ));
            }
            tracing::warn!(
                "hook: frame_upscaler_pick_mode at title+{:#x} not placed for Series S guard: {e}",
                f.rva
            );
            Ok(())
        }
    }
}

/// The title's viewport records, as addresses ([`camera_source`]).
static VIEWPORTS: std::sync::OnceLock<(larp_game::hooks::Viewports, usize, u32)> = std::sync::OnceLock::new();

/// The calling thread's block of the title's static thread-local data.
/// The title's code reads it as slot 0 of the thread's TLS array (it was
/// built as the process's executable); the loader maps the title as a
/// library with a TLS index of its own and redirects those loads
/// (`larp_loader::title_tls_index`), so code of ours that does what a
/// title function does takes the block from that index. Slot 0 is another
/// module's block: a write at a title offset there lands past its end, in
/// whatever the heap put behind it.
pub(crate) fn title_tls_block() -> usize {
    let array: usize;
    // SAFETY: reads the TEB's pointer to the calling thread's TLS array.
    unsafe { std::arch::asm!("mov {}, gs:[0x58]", out(reg) array, options(nostack, readonly, preserves_flags)) };
    let index = larp_loader::title_tls_index().unwrap_or(0) as usize;
    // SAFETY: the array has a slot for every TLS index of the process.
    unsafe { ((array + index * 8) as *const usize).read() }
}

/// The camera of the frame the calling thread draws, from the title's
/// viewport record: the one `pass_postfx_chain_q` takes its upscaler's
/// planes and field of view from, picked as it picks it (by the thread's
/// flags). For frame generation (`larp_gpu::dlssfg`), which checks it
/// against the dispatch.
fn camera() -> Option<larp_hle::dlssfg::Camera> {
    let (v, base, tls_index) = VIEWPORTS.get()?;
    let array: usize;
    // SAFETY: reads the TEB's pointer to the calling thread's TLS array.
    unsafe { std::arch::asm!("mov {}, gs:[0x58]", out(reg) array, options(nostack, readonly, preserves_flags)) };
    if array == 0 {
        return None;
    }
    // SAFETY: the thread's TLS array and, if the thread has one, the
    // title's static block in it (the dispatch is recorded by a thread of
    // the title's); the title's globals in its mapped image, the index
    // bounded so that the record read is inside it.
    unsafe {
        let block = ((array + 8 * *tls_index as usize) as *const usize).read();
        if block == 0 {
            return None;
        }
        let flags = ((block + v.thread_flags) as *const u32).read_unaligned();
        let index = ((base + v.index[usize::from(flags & v.thread_mask != 0)]) as *const i32).read_volatile();
        if !(0..16).contains(&index) {
            return None;
        }
        let record = base + v.table + index as usize * v.record;
        let matrix = ((record + v.camera) as *const [[f32; 4]; 4]).read_volatile();
        let [near, far, fov_degrees, aspect] = ((record + v.perspective) as *const [f32; 4]).read_volatile();
        Some(larp_hle::dlssfg::Camera { matrix, near, far, fov_degrees, aspect })
    }
}

/// Gives frame generation the title's camera, if this build's viewport
/// records are known; false if not. Call before the title runs.
pub fn camera_source(blake3_hex: &str, base: usize) -> bool {
    let Some(viewports) = larp_game::hooks::hooks(blake3_hex).and_then(|h| h.viewports) else {
        return false;
    };
    let Some(tls_index) = larp_loader::title_tls_index() else {
        return false;
    };
    let _ = VIEWPORTS.set((viewports, base, tls_index));
    larp_hle::dlssfg::set_camera_source(camera);
    true
}

/// The FidelityFX object's render size as it was.
static FSR_RENDER_SIZE: AtomicUsize = AtomicUsize::new(0);

/// The frame reset's callback that sets the sizes, as it was.
static RESET_SIZES: AtomicUsize = AtomicUsize::new(0);

/// In place of `frame_reset_cb_output_render_size()`: what the settings ask
/// of the upscaler is taken (`larp_gpu::dlss` `resetting`), then the function
/// itself, which asks the upscaler's pick and render size, as does every
/// callback of the reset after it.
extern "system" fn reset_sizes() {
    larp_hle::dlss::resetting();
    // SAFETY: what the detour stored before this could be reached: the
    // function as it was, which takes nothing and returns nothing.
    let original: extern "system" fn() = unsafe { std::mem::transmute(RESET_SIZES.load(Ordering::Acquire)) };
    original()
}

/// In place of `frame_upscaler_fsr_render_size`: the function itself, then
/// a render size of ours over its results. On a device that is not a
/// Series S the function gives the output size, which no state of the
/// title renders at (its own upscaler renders at 0.6667 of the output on
/// both consoles, its Series S branch here too) and whose render targets
/// the title's write-combined heap has no room for.
/// The render size on the path DLSS or FSR answers is the part of the output size
/// the settings ask for, on the title's grid (`larp_gpu::dlss`
/// `render_size`); the title's own on its consoles is 0.6667, DLSS Quality.
extern "system" fn fsr_render_size(fsr: usize, width: *mut i32, height: *mut i32, out_width: i32, out_height: i32) -> i32 {
    type Original = extern "system" fn(usize, *mut i32, *mut i32, i32, i32) -> i32;
    // SAFETY: what the detour stored before this could be reached: the
    // function as it was.
    let original: Original = unsafe { std::mem::transmute(FSR_RENDER_SIZE.load(Ordering::Acquire)) };
    let result = original(fsr, width, height, out_width, out_height);
    if !HOST_UPSCALER_HOOKED.load(Ordering::Acquire) {
        return result;
    }
    let (w, h) = larp_hle::dlss::render_size(out_width, out_height);
    // SAFETY: the two results the title's function has just written.
    unsafe {
        width.write(w);
        height.write(h);
    }
    h
}

/// Detours the title's upscaler pick in the image at `base` so that the
/// FidelityFX path is taken (`LARP_UPSCALER`), and that path's render size;
/// false if not placed, which leaves the pick as it was. Call before the
/// title runs.
pub fn upscaler_mode(base: usize, mode: &larp_game::hooks::UpscalerMode) -> bool {
    UPSCALER_CAPS.store(base + mode.caps, Ordering::Relaxed);
    // The render size first: the path is not taken without it.
    let f = &mode.render_size;
    let entry = fsr_render_size as *const () as usize;
    // SAFETY: the table is for this exact image (its hash), mapped at
    // `base`, and no title code runs yet.
    match unsafe { larp_loader::detour(base + f.rva, f.entry, f.rip_relative, entry, &FSR_RENDER_SIZE) } {
        Ok(()) => tracing::debug!(
            "hook: frame_upscaler_fsr_render_size at title+{:#x} (LARP_UPSCALER): the settings' part of the output size",
            f.rva
        ),
        Err(e) => {
            println!("dlss           not used: frame_upscaler_fsr_render_size at title+{:#x} not placed: {e}", f.rva);
            larp_hle::dlss::not_used("a hook of the title's upscaler was not placed");
            return false;
        }
    }
    let f = &mode.pick;
    let entry = upscaler_mode_picked as *const () as usize;
    // SAFETY: the table is for this exact image (its hash), mapped at
    // `base`, and no title code runs yet.
    match unsafe { larp_loader::detour(base + f.rva, f.entry, f.rip_relative, entry, &PICK_MODE) } {
        Ok(()) => {
            PICK_MODE_HOOKED.store(true, Ordering::Release);
            HOST_UPSCALER_HOOKED.store(true, Ordering::Release);
            tracing::debug!(
                "hook: frame_upscaler_pick_mode at title+{:#x} (LARP_UPSCALER): the FidelityFX path, answered by DLSS or FSR",
                f.rva
            );
            // The frame reset last: a change of the settings while the
            // title runs needs it, the start does not.
            let f = &mode.reset_sizes;
            let entry = reset_sizes as *const () as usize;
            // SAFETY: as above.
            match unsafe { larp_loader::detour(base + f.rva, f.entry, f.rip_relative, entry, &RESET_SIZES) } {
                Ok(()) => {
                    larp_hle::dlss::reset_hooked(base + mode.reset_request);
                    tracing::debug!(
                        "hook: frame_reset_cb_output_render_size at title+{:#x} (LARP_UPSCALER): the settings' \
                         upscaler and render size taken at the title's frame reset",
                        f.rva
                    );
                }
                Err(e) => tracing::warn!(
                    "upscaler: frame_reset_cb_output_render_size at title+{:#x} not placed: {e}; a change of upscaler \
                     or its render size waits for the next start",
                    f.rva
                ),
            }
            true
        }
        Err(e) => {
            println!("dlss           not used: frame_upscaler_pick_mode at title+{:#x} not placed: {e}", f.rva);
            larp_hle::dlss::not_used("a hook of the title's upscaler was not placed");
            false
        }
    }
}

/// `xmem_alloc_wc_256_or_break` and `xmem_free_bvh` as they were.
static BVH_ALLOC: AtomicUsize = AtomicUsize::new(0);
static BVH_FREE: AtomicUsize = AtomicUsize::new(0);

/// In place of `xmem_alloc_wc_256_or_break(size)`: a host buffer's card address
/// (`larp_gpu::bvh::structure_block`), or what the function as it was makes, a block of the
/// write-combined heap.
extern "system" fn bvh_alloc(size: u64) -> u64 {
    larp_hle::bvh::structure_block(size, |size| {
        // SAFETY: the function as it was, which takes the size and returns the address.
        let original: extern "system" fn(u64) -> u64 =
            unsafe { std::mem::transmute(BVH_ALLOC.load(Ordering::Acquire)) };
        original(size)
    })
}

/// In place of `xmem_free_bvh(memory)`: the layer ends what it holds at the address
/// (`larp_gpu::bvh::structure_freed`), then the function as it was gives the memory back
/// unless it was a buffer of the layer's. The function returns nothing (it ends in jumps to
/// the two frees, or returns what a test left in `rax`; the callers read in the database call
/// it for nothing back), so 0 stands for it when it does not run.
extern "system" fn bvh_freed(memory: u64) -> u64 {
    if !larp_hle::bvh::structure_freed(memory) {
        return 0;
    }
    // SAFETY: the function as it was, which takes the address; its `rax` is passed back.
    let original: extern "system" fn(u64) -> u64 = unsafe { std::mem::transmute(BVH_FREE.load(Ordering::Acquire)) };
    original(memory)
}

/// Detours `xmem_alloc_wc_256_or_break` and `xmem_free_bvh` in the image at `base`, both or
/// neither (both entries compared first), and gives `larp_gpu::bvh` the structure arena's
/// global and the allocation-failure counts. True when both are in place: only then may the
/// builder's imports be hooked (`run.rs` `bvh_builder`), so that the title's structure memory
/// is the layer's buffers exactly when the layer builds the title's structures. Until the
/// imports are hooked the detours run the functions as they were. Call before the title runs.
pub fn bvh_memory(blake3_hex: &str, base: usize) -> bool {
    let hooks = larp_game::hooks::hooks(blake3_hex);
    let (Some(alloc), Some(free), Some(arena)) =
        (hooks.and_then(|h| h.bvh_alloc), hooks.and_then(|h| h.bvh_free), hooks.and_then(|h| h.bvh_arena))
    else {
        tracing::warn!("hook: none for this build (xmem_alloc_wc_256_or_break, xmem_free_bvh, g_mem_bvh_arena_q)");
        return false;
    };
    // SAFETY: the image is mapped at `base`; each entry's bytes are read.
    let differs = [("xmem_alloc_wc_256_or_break", alloc), ("xmem_free_bvh", free)]
        .into_iter()
        .find(|(_, f)| unsafe { std::slice::from_raw_parts((base + f.rva) as *const u8, f.entry.len()) } != f.entry);
    if let Some((name, f)) = differs {
        tracing::warn!("hook: {name} at title+{:#x} is not the code the table names", f.rva);
        return false;
    }
    larp_hle::bvh::arena_at(base + arena, hooks.and_then(|h| h.bvh_alloc_fail).map(|rva| base + rva));
    let placed = [
        ("xmem_alloc_wc_256_or_break", alloc, bvh_alloc as *const () as usize, &BVH_ALLOC),
        ("xmem_free_bvh", free, bvh_freed as *const () as usize, &BVH_FREE),
    ];
    for (name, f, hook, original) in placed {
        // SAFETY: the table is for this exact image (its hash), mapped at `base`, its entry
        // compared above, and no title code runs yet. A detour placed before the other fails
        // runs the function as it was until the imports are hooked, which they then are not.
        match unsafe { larp_loader::detour(base + f.rva, f.entry, f.rip_relative, hook, original) } {
            Ok(()) => tracing::debug!("hook: {name} at title+{:#x} (host ray tracing)", f.rva),
            Err(e) => {
                tracing::warn!("hook: {name} at title+{:#x} not placed: {e}", f.rva);
                return false;
            }
        }
    }
    true
}

/// `desc_view_pool_free` as it was.
static VIEW_POOL_FREE: AtomicUsize = AtomicUsize::new(0);

/// In place of `desc_view_pool_free(slot)`: the layer is told that the
/// slot is no texture's any more; the slot's record is made to read as no
/// view and the slot is held back from the title's pool until no list in
/// flight can name it, when the function as it was pushes it
/// (`larp_gpu::slotfree`); then the layer is told that the slot holds no
/// view (`larp_gpu::descriptor`). The function's `rax` was its
/// compare-and-exchange's leftover, which no caller reads:
/// `desc_view_free_slot` and `gbuf_release_parts` return nothing, and
/// `desc_view_free_slot_nocheck` leaves `rax` as it came when the view has
/// no slot.
extern "system" fn view_pool_freed(slot: u64) -> u64 {
    larp_hle::view_slot_freeing(slot);
    larp_hle::slotfree::defer(slot);
    larp_hle::view_slot_freed(slot);
    0
}

/// Detours `desc_view_pool_free` in the image at `base`, if it is a build
/// we have it for: a view slot the title frees is told to the layer, which
/// no device call does. Call before the title runs.
pub fn view_pool_free(blake3_hex: &str, base: usize) {
    const WITHOUT: &str = "a freed view slot is found by the sweep of the buffer views picked by index";
    let Some(f) = larp_game::hooks::hooks(blake3_hex).and_then(|h| h.view_pool_free) else {
        tracing::warn!("hook: none for this build (desc_view_pool_free): {WITHOUT}");
        return;
    };
    // SAFETY: the table is for this exact image (its hash), mapped at `base`, and no title
    // code runs yet.
    match unsafe { larp_loader::detour(base + f.rva, f.entry, f.rip_relative, view_pool_freed as *const () as usize, &VIEW_POOL_FREE) } {
        Ok(()) => {
            larp_hle::slotfree::placed(VIEW_POOL_FREE.load(Ordering::Acquire));
            tracing::debug!("hook: desc_view_pool_free at title+{:#x} (freed view slots, held back from the pool)", f.rva);
        }
        Err(e) => tracing::warn!("hook: desc_view_pool_free at title+{:#x} not placed: {e}; {WITHOUT}", f.rva),
    }
}

/// In place of `tex_stream_band_from_thresholds(d2, thresholds, n, scale)`:
/// the title's band (`larp_game::hooks` `Hooks::stream_band` has its
/// rule), less the levels the texture detail asks for
/// (`larp_hle::cardmem::texture_drop`), at least 0.
///
/// The title asks for a texture's levels by band, one mip level a band, 3
/// the finest, from its distance against thresholds four times apart (two
/// times in distance). So every band less k is every streamed texture asked
/// for k levels coarser at every distance: the finest k levels of those
/// near the camera, and as far out as their bands reach. Scaling the
/// thresholds instead (the title's free-memory scale, the view's scale
/// terms) moves the bands outward but leaves the nearest textures whole, and
/// misses paths that build thresholds without that term or shrinks the
/// range of entities streamed at all. The title drops the
/// levels through its own jobs and sets its own views; a texture whose
/// class has fewer levels is capped by the title after this, as before.
extern "system" fn stream_band(d2: f32, thresholds: *const f32, n: u32, scale: f32) -> u32 {
    let x = d2 * scale;
    // With none the title reads nothing (the pointer need not be one).
    let i = if n == 0 {
        0
    } else {
        // SAFETY: the title's `n` thresholds, as the function it replaces
        // reads them.
        let thresholds = unsafe { std::slice::from_raw_parts(thresholds, n as usize) };
        thresholds.iter().position(|&t| t > x).unwrap_or(n as usize)
    };
    let band = 3u32.saturating_sub(i as u32);
    band.saturating_sub(larp_hle::cardmem::texture_drop())
}

/// Replaces the title's band choice of streamed textures in the image at
/// `base` ([`stream_band`]), if it is a build we have it for: the texture
/// detail of the menu then takes effect. Call before the title runs.
pub fn stream_band_choice(blake3_hex: &str, base: usize) {
    const WITHOUT: &str = "the texture detail option does nothing";
    let Some(f) = larp_game::hooks::hooks(blake3_hex).and_then(|h| h.stream_band) else {
        tracing::warn!("hook: none for this build (tex_stream_band_from_thresholds): {WITHOUT}");
        return;
    };
    // SAFETY: the table is for this exact image (its hash), mapped at `base`, its entry compared by
    // the call; the replacement has the function's signature and no title code runs yet.
    match unsafe { larp_loader::replace(base + f.rva, f.entry, stream_band as *const () as usize) } {
        Ok(()) => {
            larp_hle::cardmem::texture_drop_placed();
            tracing::debug!("hook: tex_stream_band_from_thresholds at title+{:#x} replaced (texture detail)", f.rva);
        }
        Err(e) => tracing::warn!("hook: tex_stream_band_from_thresholds at title+{:#x} not replaced: {e}; {WITHOUT}", f.rva),
    }
}

/// `frame_settings_mgr_apply` and `frame_settings_mgr_update` as they were.
static SETTINGS_APPLY: AtomicUsize = AtomicUsize::new(0);
#[cfg(feature = "diagnostics")]
static SETTINGS_UPDATE: AtomicUsize = AtomicUsize::new(0);
/// `frame_settings_mgr_needs_update` as it was.
static SETTINGS_ASK: AtomicUsize = AtomicUsize::new(0);
/// `frame_settings_needs_restart_cmp` as it was.
static SETTINGS_COMPARE_RESTART: AtomicUsize = AtomicUsize::new(0);

/// In place of `frame_settings_mgr_apply(manager, settings, flag)`: the
/// layer's settings go into the block (`larp_hle::settings`), then the
/// function applies it. Every reader of the settings reads them from the
/// block this makes current. After it, Free Aim goes back over the
/// targeting its callbacks copied, while the mouse aims
/// (`larp_hle::modules::gameinput::aim`).
extern "system" fn settings_applied(manager: usize, settings: usize, flag: u32) -> u64 {
    // SAFETY: the title's settings block, 0x6F8 bytes, which it is about to
    // read whole on this thread.
    unsafe { larp_hle::settings::applying(settings as *mut u8) };
    // SAFETY: the function as it was, with its own arguments.
    let original: extern "system" fn(usize, usize, u32) -> u64 =
        unsafe { std::mem::transmute(SETTINGS_APPLY.load(Ordering::Acquire)) };
    let applied = original(manager, settings, flag);
    // SAFETY: the title's settings manager, on the thread of the apply that
    // just returned.
    unsafe { larp_hle::modules::gameinput::aim::title_applied(manager) };
    applied
}

/// In place of `frame_settings_mgr_update(manager)`, in a diagnostics
/// build: counted (`larp_hle::settings`). The function takes its one
/// argument in rcx and returns in al.
#[cfg(feature = "diagnostics")]
extern "system" fn settings_updated(manager: usize) -> u64 {
    // SAFETY: the title's settings manager.
    unsafe { larp_hle::settings::updating(manager) };
    // SAFETY: the function as it was, with its argument.
    let original: extern "system" fn(usize) -> u64 = unsafe { std::mem::transmute(SETTINGS_UPDATE.load(Ordering::Acquire)) };
    original(manager)
}

/// In place of `frame_settings_mgr_needs_update(manager)`, the condition
/// of the update's node: a change of the layer's settings that takes
/// effect in this run goes to the manager's set first
/// (`larp_hle::settings::asking`), then the condition answers with what
/// the set left pending. One argument in rcx; `al` returned.
extern "system" fn settings_asked(manager: usize) -> u64 {
    // SAFETY: the title's settings manager, at the entry of its update's
    // condition.
    unsafe { larp_hle::settings::asking(manager) };
    // SAFETY: the function as it was, with its argument.
    let original: extern "system" fn(usize) -> u64 = unsafe { std::mem::transmute(SETTINGS_ASK.load(Ordering::Acquire)) };
    original(manager)
}

/// In place of `frame_settings_needs_restart_cmp(out_flags, cur_sys, new_sys)`:
/// runs the title's own restart comparison, then also flags a frame reset if
/// any of the reset-callback-only fields omitted from the title's comparator
/// (`larp_game::settings::EXTRA_RESET_FIELDS`) differ between `cur_sys` and
/// `new_sys`.
extern "system" fn settings_compare_restart(out_flags: *mut u8, cur_sys: *const u8, new_sys: *const u8) {
    // SAFETY: the function as it was (`rcx = out_flags`, `rdx = cur_sys`, `r8 = new_sys`).
    let original: extern "system" fn(*mut u8, *const u8, *const u8) =
        unsafe { std::mem::transmute(SETTINGS_COMPARE_RESTART.load(Ordering::Acquire)) };
    original(out_flags, cur_sys, new_sys);
    if !out_flags.is_null() && !cur_sys.is_null() && !new_sys.is_null() {
        // SAFETY: `cur_sys` and `new_sys` point to `rage__fwSystemSettingsCollection`
        // (`block + 0x450`) with the twelve `EXTRA_RESET_FIELDS` initialized, and
        // `out_flags` is writable.
        unsafe {
            if (*out_flags & 1) == 0 && larp_game::settings::extra_reset_fields_differ(cur_sys, new_sys) {
                *out_flags |= 1;
            }
        }
    }
}

/// `pass_rain_collision_render_prepare_q` as it was.
static RAIN_PREPARE: AtomicUsize = AtomicUsize::new(0);

/// In place of `pass_rain_collision_render_prepare_q(phase)`: the function
/// copies the phase's view for its depth draws, then the layer copies the
/// height range that goes with that view (`larp_hle::rainrange`).
extern "system" fn rain_collision_prepared(phase: usize) -> u64 {
    // SAFETY: the function as it was, with its own argument.
    let original: extern "system" fn(usize) -> u64 = unsafe { std::mem::transmute(RAIN_PREPARE.load(Ordering::Acquire)) };
    let result = original(phase);
    // SAFETY: the rain collision phase object, whose prepare this is.
    unsafe { larp_hle::rainrange::prepared(phase) };
    result
}

/// In place of `pass_rain_collision_phase_get()` at the height map build's
/// two calls: the load after each reads the copy's top or bottom.
extern "system" fn rain_height_range_read() -> usize {
    larp_hle::rainrange::read()
}

/// Detours the rain collision phase's prepare and retargets the height
/// map build's two reads of the phase's height range in the image at
/// `base`, if it is a build we have them for: the build then turns a
/// frame's depth into heights with the range that depth was drawn with,
/// not with what the next tick has made of it (`larp_hle::rainrange`).
/// Call before the title runs.
pub fn rain_height_range(blake3_hex: &str, base: usize) {
    const WITHOUT: &str = "the height map's build reads the range as the tick leaves it (heights off for a frame when it changes)";
    let Some(r) = larp_game::hooks::hooks(blake3_hex).and_then(|h| h.rain_height_range.as_ref()) else {
        tracing::warn!("hook: none for this build (rain height range): {WITHOUT}");
        return;
    };
    for site in &r.reads {
        // SAFETY: the table is for this exact image (its hash), mapped at `base`.
        if unsafe { std::slice::from_raw_parts((base + site.rva) as *const u8, 5) } != site.bytes {
            tracing::warn!("hook: the height map build's call at title+{:#x} is not the code the table names: {WITHOUT}", site.rva);
            return;
        }
    }
    larp_hle::rainrange::hooked(r);
    let f = &r.prepare;
    // SAFETY: the table is for this exact image (its hash), mapped at `base`, and no title
    // code runs yet.
    match unsafe {
        larp_loader::detour(base + f.rva, f.entry, f.rip_relative, rain_collision_prepared as *const () as usize, &RAIN_PREPARE)
    } {
        Ok(()) => tracing::debug!("hook: pass_rain_collision_render_prepare_q at title+{:#x} (the height range copied with the view)", f.rva),
        Err(e) => {
            tracing::warn!("hook: pass_rain_collision_render_prepare_q at title+{:#x} not placed: {e}; {WITHOUT}", f.rva);
            return;
        }
    }
    for site in &r.reads {
        // SAFETY: a direct call of this exact image, compared above; the hook has the called
        // function's signature; no title code runs yet.
        match unsafe { larp_loader::call_site(base + site.rva, &site.bytes, rain_height_range_read as *const () as usize) } {
            Ok(()) => tracing::debug!("hook: the height map build's call at title+{:#x} reads the copied height range", site.rva),
            Err(e) => panic!(
                "the height map build's call at title+{:#x} not changed after it was compared: {e}; its two reads would \
                 be of different ranges",
                site.rva
            ),
        }
    }
}

static HEAT_HAZE: AtomicUsize = AtomicUsize::new(0);

unsafe extern "system" fn heat_haze_enabled(config: *const u8) -> u8 {
    if larp_hle::heat_haze::disabled() {
        return 0;
    }
    // SAFETY: detour publishes the trampoline before installing the jump.
    // Forward the original configuration pointer and return the predicate's byte unchanged.
    unsafe {
        let original: unsafe extern "system" fn(*const u8) -> u8 = std::mem::transmute(HEAT_HAZE.load(Ordering::Acquire));
        original(config)
    }
}

/// `larp_reflection_constants_upload` as it was.
static RR_REFLECTION_CONSTANTS_UPLOAD: AtomicUsize = AtomicUsize::new(0);
/// Address of `larp_reflection_option_38` (`i32`, initial `4`) in the title image.
static RR_OPTION_38_ADDR: AtomicUsize = AtomicUsize::new(0);
/// Last positive `larp_reflection_option_38` written by the title (`0x1eea9e0`).
static RR_OPTION_38_SAVED: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(4);
/// Whether this hook actively overrode a positive `option_38` to `0` (so we
/// never overwrite a title-owned `0` on non-RR runs or clobber a title rewrite).
static RR_OPTION_38_OVERRIDDEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Detour for `larp_reflection_constants_upload()` (`0x358df90`, render thread):
/// overrides a positive `larp_reflection_option_38` (`0x6b4e030`) to `0` while
/// DLSS Ray Reconstruction denoiser bypass is actively armed, and restores the
/// saved positive value only when relinquishing our own override.
extern "system" fn rr_reflection_constants_uploading() {
    let addr = RR_OPTION_38_ADDR.load(Ordering::Acquire);
    if addr != 0 {
        let ptr = addr as *mut i32;
        // SAFETY: `ptr` is the verified `.data` `i32` global `larp_reflection_option_38`
        // inside the mapped title image; only the render thread runs this upload
        // and `larp_reflection_resources_setup` runs sequentially on frame reset.
        let cur = unsafe { ptr.read() };
        if larp_hle::rr::bypass_active() {
            if cur > 0 {
                RR_OPTION_38_SAVED.store(cur, Ordering::Relaxed);
                RR_OPTION_38_OVERRIDDEN.store(true, Ordering::Relaxed);
                // SAFETY: as above.
                unsafe { ptr.write(0) };
                static SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
                if !SAID.swap(true, Ordering::Relaxed) {
                    tracing::info!("Ray Reconstruction: skipping opaque reflection bilateral blur (option_38 = 0)");
                }
            }
        } else if RR_OPTION_38_OVERRIDDEN.swap(false, Ordering::Relaxed) && cur == 0 {
            let saved = RR_OPTION_38_SAVED.load(Ordering::Relaxed);
            // SAFETY: as above.
            unsafe { ptr.write(saved) };
        }
    }
    // SAFETY: detour publishes the trampoline before installing the jump; the
    // original function takes no arguments and returns void.
    let original: extern "system" fn() = unsafe { std::mem::transmute(RR_REFLECTION_CONSTANTS_UPLOAD.load(Ordering::Acquire)) };
    original();
}

/// Ray-tracing quality rows in the retail build (`0x100` bytes per tier 0..=3,
/// stochastic reflection resolution shifts at `+0x20`), active tier (`i32`),
/// reflection resolve mode (`u8`: 0 direct, 1 via 2x upscaler), and reflection
/// sequence counter. Adapted from `808squigg/Fidelity` (`048cf7d7`,
/// GPL-3.0-or-later) / `larp-rt-ultra` (`sov87`).
const RT_QUALITY_ROWS: usize = 0x06B4_D760;
const RT_ROW: usize = 0x100;
const RT_ROW_SHIFTS: usize = 0x20;
const RT_ACTIVE_TIER: usize = 0x06B4_DEF4;
const RT_RESOLVE: usize = 0x06B4_DF58;
const RR_TRACE_ENABLED: usize = 0x0876_E10C;
const RR_REFLECT_ENABLED: usize = 0x0876_E1C0;
const RR_REFLECT_SEQUENCE: usize = 0x0876_E1F0;

static REFLECTIONS_BASE: AtomicUsize = AtomicUsize::new(0);

fn rr_reflection_sequence() -> Option<u32> {
    let base = REFLECTIONS_BASE.load(Ordering::Relaxed);
    if base == 0 {
        return None;
    }
    // SAFETY: fixed aligned `.data`/`.bss` locations in the hash-checked
    // retail build; reject any observed concurrent update mid-read.
    unsafe {
        let counter = (base + RR_REFLECT_SEQUENCE) as *const u32;
        let seq = counter.read_volatile();
        if seq <= 0xffff
            && ((base + RR_TRACE_ENABLED) as *const u8).read_volatile() == 1
            && ((base + RR_REFLECT_ENABLED) as *const u8).read_volatile() == 1
            && counter.read_volatile() == seq
        {
            Some(seq)
        } else {
            None
        }
    }
}

fn rr_reflections() -> Option<larp_hle::rr::Reflections> {
    let base = REFLECTIONS_BASE.load(Ordering::Relaxed);
    if base == 0 {
        return None;
    }
    // SAFETY: writable `.data` globals of the hash-checked retail build.
    unsafe {
        let tier = ((base + RT_ACTIVE_TIER) as *const i32).read_volatile();
        if !(0..4).contains(&tier) {
            return Some(larp_hle::rr::Reflections { tier, shifts: [-1; 3] });
        }
        let shifts = match larp_hle::settings::rt_reflection_active_shift() {
            Some(shift) => [shift as i32; 3],
            None => {
                let row = base + RT_QUALITY_ROWS + tier as usize * RT_ROW;
                ((row + RT_ROW_SHIFTS) as *const [i32; 3]).read_volatile()
            }
        };
        Some(larp_hle::rr::Reflections { tier, shifts })
    }
}

fn rr_reflections_direct() -> Option<bool> {
    let base = REFLECTIONS_BASE.load(Ordering::Relaxed);
    if base == 0 {
        return None;
    }
    // SAFETY: writable `.data` byte in the hash-checked retail build.
    let resolve = unsafe { ((base + RT_RESOLVE) as *const u8).read_volatile() };
    match resolve {
        0 => Some(true),
        1 => Some(false),
        _ => None,
    }
}

/// Gives DLSS Ray Reconstruction (`LARP_RR`) the reflections' resolution
/// shifts, phase sequence counter, and direct-resolve flag for the verified
/// retail build. Call before title threads start.
pub fn reflection_source(blake3_hex: &str, base: usize) -> bool {
    if blake3_hex != RETAIL_BUILD {
        return false;
    }
    REFLECTIONS_BASE.store(base, Ordering::Relaxed);
    larp_hle::rr::set_reflection_source(rr_reflections);
    larp_hle::rr::set_sequence_source(rr_reflection_sequence);
    larp_hle::rr::set_direct_source(rr_reflections_direct);
    true
}

/// Detours `larp_reflection_constants_upload` (`0x358df90`) after verifying all
/// three code byte guards (`0x358df90`, `0x358e54a`, `0x52d22f0`) and the
/// initial `option_38` global value (`4`), enabling live opaque bilateral-blur
/// skipping while DLSS Ray Reconstruction is actively denoising.
pub fn rr_bilateral_bypass(blake3_hex: &str, base: usize) {
    let Some(h) = larp_game::hooks::hooks(blake3_hex).and_then(|hooks| hooks.rr_bilateral_bypass) else {
        tracing::warn!("hook: no RR opaque bilateral-blur bypass for this build");
        return;
    };
    let site_ok = unsafe {
        std::slice::from_raw_parts((base + h.option_38_site_rva) as *const u8, h.option_38_site_bytes.len())
            == h.option_38_site_bytes
    };
    if !site_ok {
        tracing::warn!(
            "hook: RR bilateral-blur bypass aborted: byte guard mismatch at title+{:#x}",
            h.option_38_site_rva
        );
        return;
    }
    let aux_ok = unsafe {
        std::slice::from_raw_parts((base + h.aux_enabled_rva) as *const u8, h.aux_enabled_bytes.len())
            == h.aux_enabled_bytes
    };
    if !aux_ok {
        tracing::warn!(
            "hook: RR bilateral-blur bypass aborted: byte guard mismatch at title+{:#x}",
            h.aux_enabled_rva
        );
        return;
    }
    let option_addr = base + h.option_38_rva;
    // SAFETY: mapped `.data` global in the title image before title threads start.
    let initial = unsafe { (option_addr as *const i32).read() };
    if initial != h.option_38_expected_initial {
        tracing::warn!(
            initial,
            expected = h.option_38_expected_initial,
            "hook: RR bilateral-blur bypass aborted: unexpected initial option_38 at title+{:#x}",
            h.option_38_rva
        );
        return;
    }
    RR_OPTION_38_SAVED.store(initial, Ordering::Relaxed);
    RR_OPTION_38_ADDR.store(option_addr, Ordering::Release);
    let hook = rr_reflection_constants_uploading as *const () as usize;
    // SAFETY: all byte guards and initial global state verified before patching.
    match unsafe {
        larp_loader::detour(
            base + h.constants_upload.rva,
            h.constants_upload.entry,
            h.constants_upload.rip_relative,
            hook,
            &RR_REFLECTION_CONSTANTS_UPLOAD,
        )
    } {
        Ok(()) => {
            larp_hle::rr::note_bilateral_hooked();
            tracing::debug!(
                "hook: RR opaque bilateral-blur bypass at title+{:#x} (option_38 at title+{:#x} = {initial})",
                h.constants_upload.rva,
                h.option_38_rva
            );
        }
        Err(e) => {
            RR_OPTION_38_ADDR.store(0, Ordering::Release);
            tracing::warn!(
                "hook: RR opaque bilateral-blur bypass at title+{:#x} unchanged: {e}",
                h.constants_upload.rva
            );
        }
    }
}

/// Let the title skip mask generation and select its fallback texture when
/// heat haze is off. Install before the title runs so the mode can change live.
pub fn heat_haze(blake3_hex: &str, base: usize) {
    let Some(f) = larp_game::hooks::hooks(blake3_hex).and_then(|h| h.heat_haze.as_ref()) else {
        tracing::warn!("hook: no heat haze predicate for this build");
        return;
    };
    // SAFETY: the hash selects this image and detour checks both complete instructions.
    let hook = heat_haze_enabled as *const () as usize;
    match unsafe { larp_loader::detour(base + f.rva, f.entry, f.rip_relative, hook, &HEAT_HAZE) } {
        Ok(()) => tracing::debug!("hook: heat haze predicate at title+{:#x}", f.rva),
        Err(e) => tracing::warn!("hook: heat haze predicate at title+{:#x} unchanged: {e}", f.rva),
    }
}

const RT_REFL_ROW_LEN: usize = 256;

#[repr(C, align(16))]
struct AlignedTierRow(std::cell::UnsafeCell<[u8; RT_REFL_ROW_LEN]>);

// SAFETY: `larp_reflection_resources_setup` runs sequentially on the render thread
// during boot and frame resets, and `RT_REFL_ROW_LOCK` serializes writes into the
// 256-byte row copy before returning its pointer for immediate consumption.
unsafe impl Sync for AlignedTierRow {}

static RT_REFL_TIER_TARGET: AtomicUsize = AtomicUsize::new(0);
static RT_REFL_ROW: AlignedTierRow = AlignedTierRow(std::cell::UnsafeCell::new([0u8; RT_REFL_ROW_LEN]));
static RT_REFL_ROW_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
static RT_REFL_LOGGED_MODE: std::sync::atomic::AtomicU8 =
    std::sync::atomic::AtomicU8::new(larp_hle::settings::RT_REFL_TITLE);

/// Call-site wrapper for `larp_gi_get_quality_tier(tier)` at `0x1EEAA4A` inside
/// `larp_reflection_resources_setup` (`0x1EEA9E0`), the sole reader of the three
/// stochastic RT reflection resolution shift dwords (`+0x20`, `+0x24`, `+0x28`).
extern "system" fn rt_reflection_tier_hook(tier: i32) -> *const u8 {
    // SAFETY: target stored with Release ordering before `call_site` patched `0x1EEAA4A`.
    let original: extern "system" fn(i32) -> *const u8 =
        unsafe { std::mem::transmute(RT_REFL_TIER_TARGET.load(Ordering::Acquire)) };
    let row = original(tier);
    let mode = larp_hle::settings::rt_reflection_take_mode();
    if row.is_null() {
        return row;
    }
    let prev = RT_REFL_LOGGED_MODE.swap(mode, Ordering::Relaxed);
    let Some(shift) = larp_hle::settings::rt_reflection_shift(mode) else {
        if prev != mode {
            println!("rt reflections tier {tier}: restored title GI tier reflection shift");
        }
        return row;
    };
    let _guard = RT_REFL_ROW_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    // SAFETY: `row` points to a 256-byte entry in `larp_gi_quality_tier_table`;
    // `RT_REFL_ROW` is 16-byte aligned and read only by `larp_reflection_resources_setup`
    // on the render thread during boot and frame resets.
    unsafe {
        let dst = &mut *RT_REFL_ROW.0.get();
        std::ptr::copy_nonoverlapping(row, dst.as_mut_ptr(), RT_REFL_ROW_LEN);
        let shift_bytes = shift.to_le_bytes();
        dst[0x20..0x24].copy_from_slice(&shift_bytes);
        dst[0x24..0x28].copy_from_slice(&shift_bytes);
        dst[0x28..0x2C].copy_from_slice(&shift_bytes);
        if prev != mode {
            println!(
                "rt reflections tier {tier}: override shift={shift} ({}) for opaque/alpha/water",
                if shift == 0 { "full 1x" } else { "half 1/2x" },
            );
        }
        dst.as_ptr()
    }
}

/// Hooks the GI quality tier lookup inside `larp_reflection_resources_setup`
/// (`0x1EEAA4A -> 0x5451E10`) so `rt_reflection_resolution` can decouple
/// stochastic RT reflection resolution (`full` 1x / `half` 1/2x) from Screen-Probe
/// RTGI and Irradiance Cache tiers. Default (`title`) is a pure passthrough.
pub fn rt_reflection_resolution(blake3_hex: &str, base: usize) {
    let Some(r) = larp_game::hooks::hooks(blake3_hex).and_then(|h| h.rt_reflection_resolution) else {
        tracing::warn!("hook: none for this build (rt_reflection_resolution)");
        return;
    };
    let Some(decoded_target) = decode_call_target(base, r.tier_call) else {
        tracing::warn!("hook: rt_reflection_resolution skipped (invalid call-site opcode)");
        return;
    };
    let expected_target = base + r.tier_target;
    if decoded_target != expected_target {
        tracing::warn!(
            "hook: rt_reflection_resolution skipped (decoded target {decoded_target:#x} != {expected_target:#x})"
        );
        return;
    }
    // SAFETY: title image is mapped at `base` and no title threads run yet.
    let found_site = unsafe { std::slice::from_raw_parts((base + r.tier_call.rva) as *const u8, r.site_bytes.len()) };
    if found_site != r.site_bytes {
        tracing::warn!(
            "hook: rt_reflection_resolution skipped (site at title+{:#x} bytes mismatch)",
            r.tier_call.rva
        );
        return;
    }
    // SAFETY: as above.
    let found_entry = unsafe { std::slice::from_raw_parts(expected_target as *const u8, r.tier_entry.len()) };
    if found_entry != r.tier_entry {
        tracing::warn!(
            "hook: rt_reflection_resolution skipped (target at title+{:#x} bytes mismatch)",
            r.tier_target
        );
        return;
    }
    RT_REFL_TIER_TARGET.store(expected_target, Ordering::Release);
    // SAFETY: call site and target bytes verified above; no title threads run yet.
    match unsafe {
        larp_loader::call_site(
            base + r.tier_call.rva,
            &r.tier_call.bytes,
            rt_reflection_tier_hook as *const () as usize,
        )
    } {
        Ok(()) => {
            larp_hle::settings::rt_reflection_hooked(base + r.reset_request);
            tracing::debug!(
                "hook: rt_reflection_resolution call site at title+{:#x} -> title+{:#x}",
                r.tier_call.rva,
                r.tier_target
            );
        }
        Err(e) => tracing::warn!(
            "hook: rt_reflection_resolution at title+{:#x} not placed: {e}",
            r.tier_call.rva
        ),
    }
}

/// One byte-checked code edit for [`ultra_plus_structures`]: at `rva`, whole
/// instructions `old` become same-length whole instructions `new`.
struct TitleEdit {
    rva: usize,
    old: &'static [u8],
    new: &'static [u8],
}

/// Build 1.0.2.1 RT structure pool setup (`title+0x325e740`, called by pool
/// init at `title+0xbfb0b0` with `bvh_quality`). Stock code checks only
/// `level == 0` and `cmp ecx, 3; je +0x3e` (`title+0x325e744`), so level 4
/// (`bvh_quality = ultra+`) falls through into the Medium/High branch
/// (384-entry tables, 500 MiB structure arena) instead of Ultra's 1,024-entry
/// tables and 700 MiB arena. Changing `0x74` (`je`) to `0x7d` (`jge`) routes
/// levels 3 and 4 into Ultra's pool while keeping 0..=2 unchanged.
///
/// Adapted from `808squigg/Fidelity` (`048cf7d7`, GPL-3.0-or-later).
const ULTRA_PLUS_POOL: [TitleEdit; 1] = [TitleEdit {
    rva: 0x0325_e744,
    old: &[0x83, 0xF9, 0x03, 0x74, 0x3E],
    new: &[0x83, 0xF9, 0x03, 0x7D, 0x3E],
}];

/// Byte-checked slice patch used by tests to validate `TitleEdit` matching and
/// mismatch-abort behavior without touching executable memory.
#[cfg(test)]
fn apply_title_edit_slice(bytes: &mut [u8], edit: &TitleEdit) -> Result<(), &'static str> {
    if edit.old.len() != edit.new.len() || bytes.len() < edit.old.len() {
        return Err("length mismatch");
    }
    if &bytes[..edit.old.len()] != edit.old {
        return Err("expected bytes mismatch");
    }
    bytes[..edit.new.len()].copy_from_slice(edit.new);
    Ok(())
}

/// Patches Build 1.0.2.1's RT structure pool setup (`title+0x325e744`) so
/// `bvh_quality = ultra+` (level 4) uses Ultra's 1,024-entry / 700 MiB
/// structure pool instead of falling back to Medium/High's 384-entry / 500 MiB
/// pool. Byte-checked; aborts cleanly on mismatch. Call before the title runs.
pub fn ultra_plus_structures(blake3_hex: &str, base: usize) {
    if blake3_hex != RETAIL_BUILD {
        tracing::debug!("hook: none for this build (ultra+ RT structure pool)");
        return;
    }
    for edit in ULTRA_PLUS_POOL {
        // SAFETY: `RETAIL_BUILD` image mapped at `base`, before title threads
        // run; `larp_loader::patch` validates `edit.old` before writing.
        match unsafe { larp_loader::patch(base + edit.rva, edit.old, edit.new) } {
            Ok(()) => tracing::info!(
                "hook: ultra+ RT structure pool at title+{:#x} routes bvh_quality >= 3 to Ultra's pool (1024 entries / 700 MiB)",
                edit.rva
            ),
            Err(e) => tracing::warn!(
                "hook: ultra+ RT structure pool at title+{:#x} not patched: {e}",
                edit.rva
            ),
        }
    }
}

#[cfg(test)]
mod ultra_plus_tests {
    use super::{ULTRA_PLUS_POOL, apply_title_edit_slice};

    #[test]
    fn ultra_plus_pool_edit_routes_level_3_and_above_to_ultra_branch() {
        let [edit] = ULTRA_PLUS_POOL;
        assert_eq!(edit.rva, 0x0325_e740 + 4);
        assert_eq!(edit.old, &[0x83, 0xF9, 0x03, 0x74, 0x3E]);
        assert_eq!(edit.old.len(), edit.new.len());
        let differing: Vec<usize> = (0..edit.old.len()).filter(|&i| edit.old[i] != edit.new[i]).collect();
        assert_eq!(differing, vec![3]);
        assert_eq!(edit.new[3], 0x7D);
        // `title+0x325e744` + 5 bytes (`cmp ecx, 3; jge +0x3e`) + 0x3e = `0x325e787`.
        assert_eq!(edit.rva + edit.new.len() + usize::from(edit.new[4]), 0x0325_e787);
    }

    #[test]
    fn ultra_plus_pool_byte_check_patches_on_match_and_aborts_on_mismatch() {
        let [edit] = ULTRA_PLUS_POOL;
        let mut matched = [0x83, 0xF9, 0x03, 0x74, 0x3E, 0x85, 0xC9];
        assert!(apply_title_edit_slice(&mut matched, &edit).is_ok());
        assert_eq!(matched, [0x83, 0xF9, 0x03, 0x7D, 0x3E, 0x85, 0xC9]);

        let mut mismatched = [0x83, 0xF9, 0x03, 0x75, 0x3E, 0x85, 0xC9];
        let original = mismatched;
        assert!(apply_title_edit_slice(&mut mismatched, &edit).is_err());
        assert_eq!(mismatched, original);
    }
}

/// Detours the title's settings apply and its settings manager's update
/// in the image at `base`, if it is a build we have them for: the layer's
/// settings (the settings file and the menu, `larp_hle::settings`,
/// among them the frame-rate cap of `LARP_FRAME_RATE`) reach the title
/// at its own points. Call before the title runs, after the settings are
/// loaded.
pub fn settings(blake3_hex: &str, base: usize) {
    let Some(m) = larp_game::hooks::hooks(blake3_hex).and_then(|h| h.settings.as_ref()) else {
        tracing::warn!("hook: none for this build (frame_settings_mgr_apply): the title's settings are not changed");
        return;
    };
    let f = &m.apply;
    // SAFETY: the table is for this exact image (its hash), mapped at `base`, and no title
    // code runs yet.
    match unsafe {
        larp_loader::detour(base + f.rva, f.entry, f.rip_relative, settings_applied as *const () as usize, &SETTINGS_APPLY)
    } {
        Ok(()) => {
            tracing::debug!("hook: frame_settings_mgr_apply at title+{:#x} (settings)", f.rva);
            if let Some(t) = m.targeting {
                // SAFETY: the table is for this exact image (its hash),
                // mapped at `base`; no title code runs yet.
                unsafe { larp_hle::modules::gameinput::aim::install(base, t, m.current_at) };
            } else {
                tracing::warn!("hook: no targeting table for this build: mouse aiming keeps the title's aim assist");
            }
        }
        Err(e) => {
            tracing::warn!("settings: frame_settings_mgr_apply at title+{:#x} not placed: {e}; the title's settings are not changed", f.rva);
            return;
        }
    }
    let f = &m.needs_update;
    // SAFETY: as above.
    let live = match unsafe {
        larp_loader::detour(base + f.rva, f.entry, f.rip_relative, settings_asked as *const () as usize, &SETTINGS_ASK)
    } {
        Ok(()) => {
            tracing::debug!("hook: frame_settings_mgr_needs_update at title+{:#x} (settings changed while the title runs)", f.rva);
            true
        }
        Err(e) => {
            tracing::warn!("settings: frame_settings_mgr_needs_update at title+{:#x} not placed: {e}; every change waits for the next start", f.rva);
            false
        }
    };
    let compare_restart = if live {
        if let Some(f) = m.compare_restart.as_ref() {
            // SAFETY: as above.
            match unsafe {
                larp_loader::detour(
                    base + f.rva,
                    f.entry,
                    f.rip_relative,
                    settings_compare_restart as *const () as usize,
                    &SETTINGS_COMPARE_RESTART,
                )
            } {
                Ok(()) => {
                    tracing::debug!("hook: frame_settings_needs_restart_cmp at title+{:#x} (extra live resets)", f.rva);
                    true
                }
                Err(e) => {
                    tracing::warn!(
                        "settings: frame_settings_needs_restart_cmp at title+{:#x} not placed: {e}; extra reset-only fields wait for the next start",
                        f.rva
                    );
                    false
                }
            }
        } else {
            false
        }
    } else {
        false
    };
    #[cfg(feature = "diagnostics")]
    {
        let f = &m.update;
        // SAFETY: as above.
        match unsafe {
            larp_loader::detour(base + f.rva, f.entry, f.rip_relative, settings_updated as *const () as usize, &SETTINGS_UPDATE)
        } {
            Ok(()) => tracing::debug!("hook: frame_settings_mgr_update at title+{:#x} (counted)", f.rva),
            Err(e) => tracing::debug!("settings: frame_settings_mgr_update at title+{:#x} not placed: {e}; its calls are not counted", f.rva),
        }
    }
    larp_hle::settings::hooked(m, live, compare_restart);
}

/// Mip streaming's decisions as they were, for the diagnostics counts
/// (`larp_gpu::texevents::mips`): add entry, eligible, lower caps,
/// records' expiry, handle release, record init, owner band (the swap-in's
/// count is taken by its replacement, `crate::mips`).
#[cfg(feature = "diagnostics")]
static MIP_COUNTS: [AtomicUsize; 7] = [const { AtomicUsize::new(0) }; 7];

/// # Safety
/// Slot `i` of [`MIP_COUNTS`] holds the function as it was, of type `F`.
#[cfg(feature = "diagnostics")]
unsafe fn mip_original<F: Copy>(i: usize) -> F {
    let at = MIP_COUNTS[i].load(Ordering::Acquire);
    // SAFETY: by the contract, a function pointer of type `F`.
    unsafe { std::mem::transmute_copy(&at) }
}

/// In place of `tex_mip_job_add_entry_q(job, texinfo, target, prio)`:
/// four register arguments, nothing read above its return address; `rax`
/// (0 added, 1 the job's pages, 2 its ring) passed back.
#[cfg(feature = "diagnostics")]
extern "system" fn mip_add_entry(job: u64, texinfo: u64, target: u64, prio: u64) -> u64 {
    use larp_hle::texevents::mips;
    // SAFETY: the function as it was (`mip_counts`).
    let original: extern "system" fn(u64, u64, u64, u64) -> u64 = unsafe { mip_original(0) };
    let queued = mips::queued(texinfo as usize);
    let outcome = original(job, texinfo, target, prio);
    mips::asked(texinfo as usize, target as u8, queued, outcome as u32);
    outcome
}

/// In place of `tex_mip_request_eligible_q(class, slot, job, target,
/// force)`: the fifth argument is on the stack and is passed on there;
/// the result is al.
#[cfg(feature = "diagnostics")]
extern "system" fn mip_eligible(class: u64, slot: u64, job: u64, target: u64, force: u64) -> u64 {
    // SAFETY: the function as it was (`mip_counts`).
    let original: extern "system" fn(u64, u64, u64, u64, u64) -> u64 = unsafe { mip_original(1) };
    let result = original(class, slot, job, target, force);
    larp_hle::texevents::mips::eligible(
        class as u32,
        slot as u16,
        job as usize,
        target as u8,
        force as u8 != 0,
        result as u8 != 0,
    );
    result
}

/// In place of `tex_stream_budget_lower_caps(&saved, shortfall, lo, hi)`.
#[cfg(feature = "diagnostics")]
extern "system" fn mip_lower_caps(saved: u64, shortfall: u64, lo: u64, hi: u64) -> u64 {
    // SAFETY: the function as it was (`mip_counts`).
    let original: extern "system" fn(u64, u64, u64, u64) -> u64 = unsafe { mip_original(2) };
    let read = || {
        if saved == 0 {
            return 0;
        }
        // SAFETY: the title's i64 the function adds to, alive through its call.
        unsafe { (saved as *const i64).read_unaligned() }
    };
    let before = read();
    let result = original(saved, shortfall, lo, hi);
    larp_hle::texevents::mips::lowered(shortfall as i64, read().wrapping_sub(before));
    result
}

/// In place of `tex_stream_records_expire_q(map)`: the thread marked while
/// it runs.
#[cfg(feature = "diagnostics")]
extern "system" fn mip_expire(map: u64) -> u64 {
    // SAFETY: the function as it was (`mip_counts`).
    let original: extern "system" fn(u64) -> u64 = unsafe { mip_original(3) };
    larp_hle::texevents::mips::expiring(true);
    let result = original(map);
    larp_hle::texevents::mips::expiring(false);
    result
}

/// In place of `tex_stream_handle_release(&handle)`: a live handle counted
/// before the call (which clears it).
#[cfg(feature = "diagnostics")]
extern "system" fn mip_release(handle: u64) -> u64 {
    // SAFETY: the function as it was (`mip_counts`).
    let original: extern "system" fn(u64) -> u64 = unsafe { mip_original(4) };
    // SAFETY: the title's handle dword, alive through its own call.
    if handle != 0 && unsafe { (handle as *const u32).read_unaligned() } & 0x1FFF_FFFF != 0 {
        larp_hle::texevents::mips::released();
    }
    original(handle)
}

/// In place of `tex_stream_record_init_q`: seven arguments, the last three
/// on the stack (the sixth a float, passed on by its bits).
#[cfg(feature = "diagnostics")]
extern "system" fn mip_record_init(a: u64, b: u64, c: u64, d: u64, e: u64, f: u64, g: u64) -> u64 {
    // SAFETY: the function as it was (`mip_counts`).
    let original: extern "system" fn(u64, u64, u64, u64, u64, u64, u64) -> u64 = unsafe { mip_original(5) };
    larp_hle::texevents::mips::record_made();
    original(a, b, c, d, e, f, g)
}

/// In place of `tex_stream_owner_set_band(owner, band)`: the owner's band
/// (+13 bits 4-6) read before the call.
#[cfg(feature = "diagnostics")]
extern "system" fn mip_set_band(owner: u64, band: u64) -> u64 {
    // SAFETY: the function as it was (`mip_counts`).
    let original: extern "system" fn(u64, u64) -> u64 = unsafe { mip_original(6) };
    // SAFETY: the title's owner, alive through its own call.
    let old = if owner != 0 { (unsafe { (owner as *const u8).add(13).read() } >> 4) & 7 } else { 4 };
    larp_hle::texevents::mips::band_set(old, band as u8);
    original(owner, band)
}

/// Diagnostics builds: detours mip streaming's decisions and the stream
/// records' life in the image at `base`, if it is a build we have them
/// for, for the counts that follow each mip slot and the stream memory's
/// state (`larp_gpu::texevents::mips`). Call before the title runs.
#[cfg(feature = "diagnostics")]
pub fn mip_counts(blake3_hex: &str, base: usize) {
    let Some(m) = larp_game::hooks::hooks(blake3_hex).and_then(|h| h.mip_counts) else {
        tracing::debug!("hook: none for this build (mip counts): mip slots are not followed");
        return;
    };
    larp_hle::texevents::mips::hooked(larp_hle::texevents::mips::Globals {
        slots: base + m.slots,
        classes: base + m.classes,
        limits: base + m.limits,
        starved: base + m.starved,
        pressure: base + m.pressure,
        reserve: base + m.reserve,
        used: base + m.used,
        budget: base + m.budget,
        step: base + m.step,
        view: base + m.view,
        scales: base + m.scales,
        mip_bias: base + m.mip_bias,
        motion: base + m.motion,
    });
    let detours: [(&str, &larp_game::hooks::Function, usize); 7] = [
        ("tex_mip_job_add_entry_q", &m.add_entry, mip_add_entry as *const () as usize),
        ("tex_mip_request_eligible_q", &m.eligible, mip_eligible as *const () as usize),
        ("tex_stream_budget_lower_caps", &m.lower_caps, mip_lower_caps as *const () as usize),
        ("tex_stream_records_expire_q", &m.expire, mip_expire as *const () as usize),
        ("tex_stream_handle_release", &m.release, mip_release as *const () as usize),
        ("tex_stream_record_init_q", &m.record_init, mip_record_init as *const () as usize),
        ("tex_stream_owner_set_band", &m.set_band, mip_set_band as *const () as usize),
    ];
    for (i, (name, f, hook)) in detours.into_iter().enumerate() {
        // SAFETY: the table is for this exact image (its hash), mapped at
        // `base`, and no title code runs yet.
        match unsafe { larp_loader::detour(base + f.rva, f.entry, f.rip_relative, hook, &MIP_COUNTS[i]) } {
            Ok(()) => tracing::debug!("hook: {name} at title+{:#x} (mip counts)", f.rva),
            Err(e) => tracing::debug!("hook: {name} at title+{:#x} not placed: {e} (mip counts)", f.rva),
        }
    }
}

/// `tex_bink_writeback_frame_planes` as it was, and where its player's
/// fields are (`larp_game::hooks::VideoPlanes`).
static WRITEBACK: AtomicUsize = AtomicUsize::new(0);
static VIDEO_FIELDS: [AtomicUsize; 9] = [const { AtomicUsize::new(0) }; 9];

/// In place of `tex_bink_writeback_frame_planes(player)`: the function
/// itself (it only writes cache lines back), then, as it decides, the
/// present planes of the set just decoded are told to the texture events
/// (`larp_gpu::texevents::video_written`) with their window-A pointers,
/// or why it did nothing. Wrapped: one argument in rcx, nothing read above
/// its return address; the other argument registers are passed on as they
/// come and `rax` is passed back.
extern "system" fn planes_written_back(player: u64, b: u64, c: u64, d: u64) -> u64 {
    use larp_hle::texevents::VideoSkip;
    // SAFETY: the function as it was.
    let original: extern "system" fn(u64, u64, u64, u64) -> u64 =
        unsafe { std::mem::transmute(WRITEBACK.load(Ordering::Acquire)) };
    let result = original(player, b, c, d);
    let field = |i: usize| VIDEO_FIELDS[i].load(Ordering::Relaxed);
    let [no_textures_at, state_at, playing, set_at, sets_at, set_stride, plane_stride, sets, planes] =
        std::array::from_fn(field);
    let p = player as *const u8;
    if p.is_null() {
        return result;
    }
    // SAFETY: the player the title passed, alive through its own call; the
    // offsets are the build's (`VideoPlanes`).
    let (no_textures, state) = unsafe { (p.add(no_textures_at).read(), p.add(state_at).read()) };
    if no_textures != 0 {
        larp_hle::texevents::video_skipped(VideoSkip::NoTextures);
        return result;
    }
    if usize::from(state) != playing {
        larp_hle::texevents::video_skipped(VideoSkip::NotPlaying);
        return result;
    }
    // SAFETY: as above.
    let set = unsafe { p.add(set_at).cast::<u32>().read_unaligned() };
    if set as usize >= sets {
        larp_hle::texevents::video_skipped(VideoSkip::SetIndex);
        return result;
    }
    let mut present = Vec::with_capacity(planes);
    for plane in 0..planes {
        // SAFETY: as above: the set's planes, 16 bytes each.
        let (buffer, allocate) = unsafe {
            let at = p.add(sets_at + set_stride * set as usize + plane_stride * plane);
            (at.cast::<u64>().read_unaligned(), at.add(8).cast::<u32>().read_unaligned())
        };
        if allocate != 0 && buffer != 0 {
            present.push((plane as u32, buffer as usize));
        }
    }
    larp_hle::texevents::video_written(pager_windows(), player as usize, set, &present);
    result
}

/// Detours the video player's write-back of a decoded frame's planes in
/// the image at `base`, if it is a build we have it for and the pager's
/// windows are known (`streamed_final` placed its detours: the plane
/// pointers are window-A addresses): each plane of the set just decoded
/// goes up whole into the host textures at its window-B address
/// (`larp_gpu::texevents`). Call after `streamed_final`, before the
/// title runs.
pub fn video_planes(blake3_hex: &str, base: usize) {
    let Some(v) = larp_game::hooks::hooks(blake3_hex).and_then(|h| h.video_planes) else {
        tracing::warn!("hook: none for this build (video planes): video planes get no statement of their write-back (texture events)");
        return;
    };
    if WINDOW_GLOBALS[0].load(Ordering::Relaxed) == 0 {
        tracing::warn!(
            "hook: tex_bink_writeback_frame_planes not placed: the pager's windows are not known; video \
             planes get no statement of their write-back (texture events)"
        );
        return;
    }
    let fields = [
        v.no_textures_at,
        v.state_at,
        usize::from(v.playing),
        v.set_at,
        v.sets_at,
        v.set_stride,
        v.plane_stride,
        v.sets as usize,
        v.planes as usize,
    ];
    for (slot, value) in VIDEO_FIELDS.iter().zip(fields) {
        slot.store(value, Ordering::Relaxed);
    }
    let f = &v.writeback;
    // SAFETY: the table is for this exact image (its hash), mapped at
    // `base`, and no title code runs yet.
    match unsafe {
        larp_loader::detour(base + f.rva, f.entry, f.rip_relative, planes_written_back as *const () as usize, &WRITEBACK)
    } {
        Ok(()) => tracing::debug!("hook: tex_bink_writeback_frame_planes at title+{:#x} (texture events)", f.rva),
        Err(e) => tracing::warn!(
            "hook: tex_bink_writeback_frame_planes at title+{:#x} not placed: {e}; video planes get no \
             statement of their write-back (texture events)",
            f.rva
        ),
    }
}

/// TEMPORARY (phone audio): `aud_speech_line_play_q` and the two speech
/// prepares as they were.
#[cfg(feature = "diagnostics")]
static LINE_PLAY: AtomicUsize = AtomicUsize::new(0);
#[cfg(feature = "diagnostics")]
static PREPARE_SOUND: AtomicUsize = AtomicUsize::new(0);
#[cfg(feature = "diagnostics")]
static PREPARE_WITH_DSP: AtomicUsize = AtomicUsize::new(0);

/// A title string of at most 96 bytes, or `-` for a null pointer.
#[cfg(feature = "diagnostics")]
fn title_str(at: usize) -> String {
    if at == 0 {
        return "-".into();
    }
    // SAFETY: a string the title reads in the same function.
    let bytes = (0..96).map(|i| unsafe { ((at + i) as *const u8).read() }).take_while(|&b| b != 0);
    String::from_utf8_lossy(&bytes.collect::<Vec<_>>()).into_owned()
}

/// In place of `aud_speech_line_play_q(line, params)`: the function, and a
/// line naming the line, its volume type and route, the player index the
/// route set, the result and the speech sound and owner it made, which the
/// prepare lines name.
#[cfg(feature = "diagnostics")]
extern "system" fn speech_line_play(line: usize, params: usize) -> u64 {
    // SAFETY: the function as it was.
    let original: extern "system" fn(usize, usize) -> u64 = unsafe { std::mem::transmute(LINE_PLAY.load(Ordering::Acquire)) };
    // SAFETY: the title's line and its sound parameters, which the function reads.
    let ((context, other, kind), route, player) = unsafe {
        let desc = ((line + 48) as *const usize).read();
        let names = if desc == 0 {
            ("-".to_string(), "-".to_string(), u32::MAX)
        } else {
            (
                title_str((desc as *const usize).read()),
                title_str(((desc + 8) as *const usize).read()),
                ((desc + 16) as *const u32).read(),
            )
        };
        (names, ((params + 96) as *const u32).read(), ((params + 404) as *const u8).read())
    };
    let result = original(line, params);
    // SAFETY: as above; the sound the function stored, live unless its state is 6.
    let (sound, owner) = unsafe {
        let sound = ((line + 24) as *const usize).read();
        let live = sound != 0 && ((sound + 532) as *const u32).read() != 6;
        (sound, if live { ((sound + 456) as *const usize).read() } else { 0 })
    };
    tracing::debug!(
        %context,
        %other,
        volume_type = kind,
        route = format_args!("{route:#010x}"),
        player,
        played = result as u8,
        sound = format_args!("{sound:#x}"),
        owner = format_args!("{owner:#x}"),
        "speech line"
    );
    result
}

/// The last result each speech owner's prepare gave, by function.
#[cfg(feature = "diagnostics")]
fn speech_prepared(which: &'static str, owner: usize, slot: usize, result: u32) {
    static LAST: std::sync::Mutex<Option<std::collections::HashMap<(&'static str, usize), u32>>> = std::sync::Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    let before = last.get_or_insert_with(Default::default).insert((which, owner), result);
    if before != Some(result) {
        tracing::debug!(
            owner = format_args!("{owner:#x}"),
            slot = format_args!("{slot:#x}"),
            before = ?before,
            result,
            "speech {which}: result changed (0 ready, 1 pending, 2 failed)"
        );
    }
}

#[cfg(feature = "diagnostics")]
extern "system" fn speech_prepare_sound(owner: usize, slot: usize, a3: usize) -> u64 {
    // SAFETY: the function as it was.
    let original: extern "system" fn(usize, usize, usize) -> u64 = unsafe { std::mem::transmute(PREPARE_SOUND.load(Ordering::Acquire)) };
    let result = original(owner, slot, a3);
    speech_prepared("prepare", owner, slot, result as u32);
    result
}

#[cfg(feature = "diagnostics")]
extern "system" fn speech_prepare_with_dsp(owner: usize, slot: usize, a3: usize) -> u64 {
    // SAFETY: the function as it was.
    let original: extern "system" fn(usize, usize, usize) -> u64 = unsafe { std::mem::transmute(PREPARE_WITH_DSP.load(Ordering::Acquire)) };
    let result = original(owner, slot, a3);
    speech_prepared("prepare with DSP presets", owner, slot, result as u32);
    result
}

/// TEMPORARY (phone audio): detours the title's speech line play and its
/// speech prepares, in a diagnostics build, to log what each line does.
/// Call before the title runs.
#[cfg(feature = "diagnostics")]
pub fn speech(blake3_hex: &str, base: usize) {
    let Some(s) = larp_game::hooks::hooks(blake3_hex).and_then(|h| h.speech) else {
        tracing::warn!("hook: none for this build (speech): no speech lines are logged");
        return;
    };
    let hooks: [(&str, larp_game::hooks::Function, usize, &AtomicUsize); 3] = [
        ("aud_speech_line_play_q", s.line_play, speech_line_play as *const () as usize, &LINE_PLAY),
        ("aud_speech_prepare_sound_q", s.prepare_sound, speech_prepare_sound as *const () as usize, &PREPARE_SOUND),
        ("aud_speech_prepare_with_dsp_q", s.prepare_with_dsp, speech_prepare_with_dsp as *const () as usize, &PREPARE_WITH_DSP),
    ];
    for (name, f, hook, original) in hooks {
        // SAFETY: the table is for this exact image (its hash), mapped at
        // `base`, and no title code runs yet.
        match unsafe { larp_loader::detour(base + f.rva, f.entry, f.rip_relative, hook, original) } {
            Ok(()) => tracing::debug!("hook: {name} at title+{:#x} (speech lines)", f.rva),
            Err(e) => tracing::warn!("hook: {name} at title+{:#x} not placed: {e} (speech lines)", f.rva),
        }
    }
}
