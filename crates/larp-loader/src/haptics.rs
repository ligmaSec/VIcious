//! DualSense 4-channel USB audio: the title's haptics on the controller's
//! actuators and its controller-speaker sounds on the controller's speaker.
//!
//! Haptics: hooks the title's `PadHaptics` software submix (the mixer's
//! per-group output step, `base + 0x4e59960`, run on the title's mixer thread
//! once per frame for each live group) and plays its stereo haptics audio on
//! channels 3 and 4 of the DualSense's 4-channel 48 kHz USB WASAPI endpoint.
//!
//! Speaker: the sounds behind the title's "Controller Speaker" setting (phone,
//! GPS, cop radio, some mini-game audio) carry effect route 6. The PS5 build
//! sends route 6 to a mono `Pad` mix group that feeds only its pad's speaker.
//! This build never creates `Pad`: its mixer rewrites a route-6 voice to route
//! 2 (`SFX Mix`, the TV) and its route lookup returns 0 for route 6. With the
//! speaker on, a detour on the title's group creator (`0x14180e380`) adds the
//! same mono `Pad` group right after `PadHaptics`, with the title's own
//! creator and mono mix-bus setup (`0x14083fcd0`), and puts it on the mixer's
//! render list. The route-6 jump-table entry is pointed at a stub of ours that
//! returns `Pad`'s index, the rewrite to route 2 is made a no-op, and the
//! route-6 special branch is removed, so those voices mix into `Pad` itself.
//! `Pad` has no send to the TV, so the sounds leave the TV rather than being
//! copied. The output-step hook copies `Pad` to channels 1 and 2. Capture is
//! after the title's own gain chain, so volume follows the title's settings.
//! Every byte the speaker path calls or patches is checked first
//! ([`pad_audio::check_speaker_sites`]); on a mismatch nothing of it is
//! written and the mixer is left as it was. The controller's speaker sink
//! starts muted; [`sony_pad`] adds the HID audio routing to its USB reports
//! once this path is in place.
//!
//! The cop scanner is positional, so routing it into `Pad` would silence it
//! (`Pad` has none of the scanner bus's sends). `LARP_SPEAKER_SCANNER=1`
//! instead copies the `ScannerPos`/`ScannerFE` buses when `SFX Mix`, which the
//! engine renders after the buses that send into it, reaches its output
//! step: the TV keeps the scanner and the speaker gets a copy.
//!
//! DualSense-only (automatically pauses when a DualShock 4 is the active
//! controller). Without a DualSense on USB the route-6 patch is not installed,
//! so the speaker sounds stay on the TV instead of going to a pad that is not
//! there. Environment switches (`LARP_*`, falling back to `VICTORY_*`):
//! - `LARP_HAPTICS_GAIN_DB`: haptics gain in dB (default `8.0`).
//! - `LARP_SPEAKER=0`: leave the speaker sounds on the TV (default on when a
//!   DualSense is on USB); `LARP_SPEAKER=1` forces the route before a pad is
//!   seen.
//! - `LARP_SPEAKER_GAIN_DB`: speaker gain in dB on top of the title's mix
//!   (default `10.0`).
//! - `LARP_SPEAKER_SCANNER=1`: also play the cop scanner on the speaker.
//! - `LARP_HAPTICS_LOG=1`: log the first captured frames.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::time::Duration;

use crate::pad_audio::{self, FRAME, Ring};
use crate::sony_pad::{self, PadKind};

const OUTPUT_STEP: usize = 0x4e5_9960;
const OUTPUT_PROLOGUE: [u8; 17] = [
    0x56, 0x57, 0x53, 0x48, 0x81, 0xec, 0xa0, 0x00, 0x00, 0x00,
    0x48, 0x8b, 0xb1, 0xb0, 0x07, 0x00, 0x00,
];
const OUTPUT_UNWIND: [u8; 16] = [
    0x01, 0x0a, 0x05, 0x00, 0x0a, 0x01, 0x14, 0x00,
    0x03, 0x30, 0x02, 0x70, 0x01, 0x60, 0x00, 0x00,
];
/// The mix group manager (a pointer) and the group indices (u16 fields of the
/// title's audio engine object; 0xffff until the group exists).
const MANAGER: usize = 0xa92_4088;
const PAD_HAPTICS_ID: usize = 0xaa3_6944;
const SFX_MIX_ID: usize = 0xaa3_6932;
const SCANNER_FE_ID: usize = 0xaa3_692e;
const SCANNER_POS_ID: usize = 0xaa3_6930;
/// In the manager: group count (u32) and the groups (pointer).
const GROUP_COUNT: usize = 0x14;
const GROUPS: usize = 0x18;
const GROUP_SIZE: usize = 0x820;
/// In a group: channel buffer pointers, channel count, creation index (u32)
/// and name hash (u32).
const GROUP_BUFFERS: usize = 0x670;
const GROUP_CHANNELS: usize = 0x7d0;
const GROUP_INDEX: usize = 0x7d4;
const GROUP_HASH: usize = 0x810;
/// In the manager: the groups the mixer renders each frame (inline, pointers),
/// their count right after them, and the "list changed" flag, as the title's
/// own appender (`0x1458fbaa0`) uses them.
const ACTIVE_LIST: usize = 0x1240;
const ACTIVE_COUNT: usize = 0x12d0;
const ACTIVE_DIRTY: usize = 0x1558;
const ACTIVE_MAX: usize = (ACTIVE_COUNT - ACTIVE_LIST) / 8;
/// The PS5 build's controller-speaker mix group, and the lower-case joaat of
/// its name, which the title stores at group+0x810.
const PAD_NAME: &[u8] = b"Pad\0";
const PAD_HASH: u32 = 0x4a0c_ad48;

const RATE: u32 = 48_000;
const RING: usize = 4096;
const BACKLOG: usize = 2048;
/// How often the speaker routing is sent again while it plays (the audio
/// stack and other pad reports can reset the controller's routing). The USB
/// player and [`crate::bt_audio`] share it.
pub(crate) const SPEAKER_REFRESH: Duration = Duration::from_secs(10);
const DEFAULT_HAPTICS_GAIN_DB: f32 = 8.0;
const DEFAULT_SPEAKER_GAIN_DB: f32 = 10.0;
/// Groups the speaker can take at once: `Pad`, `ScannerPos`, `ScannerFE`.
const SPEAKER_GROUPS: usize = 3;

static IMAGE: AtomicUsize = AtomicUsize::new(0);
static TRAMPOLINE: AtomicUsize = AtomicUsize::new(0);
/// What to call for the title's group creator as it was.
static CREATE_ORIGINAL: AtomicUsize = AtomicUsize::new(0);
static LOG: AtomicBool = AtomicBool::new(false);
static DESCRIBED: AtomicBool = AtomicBool::new(false);
static SPEAKER_DESCRIBED: AtomicBool = AtomicBool::new(false);
/// Linear gains, as f32 bits.
static GAIN: AtomicU32 = AtomicU32::new(0);
static SPEAKER_GAIN: AtomicU32 = AtomicU32::new(0);
/// The settings gave the speaker's gain ([`ask_speaker_gain`]): the install
/// leaves it.
static SPEAKER_GAIN_ASKED: AtomicBool = AtomicBool::new(false);
/// Whether route 6 is patched to reach `Pad`, and whether the scanner buses
/// are copied to the speaker too.
static SPEAKER_ON: AtomicBool = AtomicBool::new(false);
static SCANNER_ON: AtomicBool = AtomicBool::new(false);
/// `Pad`'s creation index (`u32::MAX` until it exists) and its manager.
static PAD_INDEX: AtomicU32 = AtomicU32::new(u32::MAX);
static PAD_MANAGER: AtomicUsize = AtomicUsize::new(0);
/// What the route-6 stub returns: `Pad`'s index once it is on the render
/// list, 0 (the lookup's old fall-through) until then.
static ROUTE_RESULT: AtomicU32 = AtomicU32::new(0);

struct Rings {
    haptics: Ring,
    /// One ring per captured speaker group (0 = a free slot), summed on
    /// playback, so the groups need no shared frame boundary.
    speaker: [(usize, Ring); SPEAKER_GROUPS],
}

static RINGS: Mutex<Option<Rings>> = Mutex::new(None);

/// Drains up to `want` frames of the title's actuator stream into `out_h` and of
/// its controller-speaker stream into `out_s` (summing the captured groups;
/// `scratch` is a buffer of `want` frames the caller keeps), and says how many of
/// each it had. `None` when the mixer has not been hooked (or is gone), which is
/// how a player loop knows to stop.
pub(crate) fn drain(
    want: usize,
    out_h: &mut [[f32; 2]],
    out_s: &mut [[f32; 2]],
    scratch: &mut [[f32; 2]],
) -> Option<(usize, usize)> {
    let mut guard = RINGS.lock().unwrap_or_else(|e| e.into_inner());
    let rings = guard.as_mut()?;
    rings.haptics.trim(BACKLOG);
    let got_h = rings.haptics.pop_into(&mut out_h[..want]);
    out_s[..want].fill([0.0; 2]);
    let mut got_s = 0;
    for (group, ring) in &mut rings.speaker {
        if *group == 0 {
            continue;
        }
        ring.trim(BACKLOG);
        let n = ring.pop_into(&mut scratch[..want]);
        got_s = got_s.max(n);
        for (dst, src) in out_s[..n].iter_mut().zip(&scratch[..n]) {
            dst[0] += src[0];
            dst[1] += src[1];
        }
    }
    Some((got_h, got_s))
}

#[derive(Clone, Copy)]
enum Target {
    Haptics,
    Speaker,
}

/// A group by its index field in the title's audio engine object, once the
/// group exists.
unsafe fn group_by_id(base: usize, id_offset: usize) -> Option<usize> {
    // SAFETY: globals of the mapped title image.
    let id = unsafe { std::ptr::read_volatile((base + id_offset) as *const u16) };
    if id == 0xffff {
        return None;
    }
    // SAFETY: as above.
    unsafe { group_by_index(base, usize::from(id)) }
}

/// A group by its creation index.
unsafe fn group_by_index(base: usize, index: usize) -> Option<usize> {
    // SAFETY: globals of the mapped title image; the manager and its groups are
    // the title's, alive while its mixer runs.
    unsafe {
        let manager = std::ptr::read_volatile((base + MANAGER) as *const usize);
        if manager == 0 {
            return None;
        }
        let count = std::ptr::read_volatile((manager + GROUP_COUNT) as *const u32) as usize;
        let groups = std::ptr::read_volatile((manager + GROUPS) as *const usize);
        (index < count && groups != 0).then(|| groups + index * GROUP_SIZE)
    }
}

unsafe extern "system" fn output_step(group: usize, a2: usize, a3: usize, a4: usize) -> usize {
    let base = IMAGE.load(Ordering::Relaxed);
    // SAFETY: called on the title's mixer thread with a valid group pointer,
    // after the frame's mix and effects.
    unsafe {
        if SPEAKER_ON.load(Ordering::Relaxed) {
            let pad = PAD_INDEX.load(Ordering::Relaxed);
            if pad != u32::MAX && group_by_index(base, pad as usize) == Some(group) {
                take(group, Target::Speaker);
            }
            if SCANNER_ON.load(Ordering::Relaxed) && group_by_id(base, SFX_MIX_ID) == Some(group) {
                for id in [SCANNER_POS_ID, SCANNER_FE_ID] {
                    if let Some(scanner) = group_by_id(base, id) {
                        take(scanner, Target::Speaker);
                    }
                }
            }
        }
        if group_by_id(base, PAD_HAPTICS_ID) == Some(group) {
            take(group, Target::Haptics);
        }
        let original = TRAMPOLINE.load(Ordering::Relaxed);
        std::mem::transmute::<usize, unsafe extern "system" fn(usize, usize, usize, usize) -> usize>(
            original,
        )(group, a2, a3, a4)
    }
}

/// Copies a group's frame into one of the rings. A mono group feeds both
/// sides. Never blocks the mixer thread: a frame the player holds the lock
/// for is dropped.
///
/// # Safety
/// `group` is one of the title's mix groups, during an output step.
unsafe fn take(group: usize, target: Target) {
    // SAFETY: fields of the title's group; its buffers hold FRAME floats each.
    unsafe {
        let channels = std::ptr::read_volatile((group + GROUP_CHANNELS) as *const u32) as usize;
        if channels == 0 {
            return;
        }
        let buffers = (group + GROUP_BUFFERS) as *const *const f32;
        let left = *buffers;
        let right = if channels >= 2 { *buffers.add(1) } else { left };
        if left.is_null() || right.is_null() {
            return;
        }
        let described = match target {
            Target::Haptics => &DESCRIBED,
            Target::Speaker => &SPEAKER_DESCRIBED,
        };
        if LOG.load(Ordering::Relaxed) && !described.swap(true, Ordering::Relaxed) {
            tracing::info!(
                group = format_args!("{group:#x}"),
                channels,
                speaker = matches!(target, Target::Speaker),
                "haptics: capturing a mix group"
            );
        }
        let left = std::slice::from_raw_parts(left, FRAME);
        let right = std::slice::from_raw_parts(right, FRAME);
        let Ok(mut guard) = RINGS.try_lock() else {
            return;
        };
        let Some(rings) = guard.as_mut() else {
            return;
        };
        match target {
            // With the pad's feedback off the actuators get silence, so the
            // player keeps its pace.
            Target::Haptics if !sony_pad::feedback() => {
                const SILENCE: [f32; FRAME] = [0.0; FRAME];
                rings.haptics.push(&SILENCE, &SILENCE);
            }
            Target::Haptics => {
                crate::pad_trace::haptics(left, right);
                rings.haptics.push(left, right)
            }
            Target::Speaker => {
                let slot = match rings.speaker.iter().position(|(g, _)| *g == group) {
                    Some(slot) => Some(slot),
                    None => rings.speaker.iter().position(|(g, _)| *g == 0),
                };
                if let Some(slot) = slot {
                    rings.speaker[slot].0 = group;
                    rings.speaker[slot].1.push(left, right);
                }
            }
        }
    }
}

/// In place of the title's mix-group creator; adds `Pad` once the title has
/// created `PadHaptics`. The arguments are passed through as they came.
unsafe extern "system" fn group_create(
    manager: usize,
    name: usize,
    channels: usize,
    a4: usize,
    a5: usize,
    a6: usize,
) -> usize {
    let original = CREATE_ORIGINAL.load(Ordering::Acquire);
    // SAFETY: the title's function as it was, with its own arguments.
    let group = unsafe {
        std::mem::transmute::<
            usize,
            unsafe extern "system" fn(usize, usize, usize, usize, usize, usize) -> usize,
        >(original)(manager, name, channels, a4, a5, a6)
    };
    // SAFETY: `name` is the title's NUL-terminated group name for this call.
    if group != 0 && unsafe { is_pad_haptics(name as *const u8) } {
        // The title creates `PadHaptics` near the end of its group setup: the
        // manager is live, and appending `Pad` now moves no existing index.
        // SAFETY: on the thread that is setting up the title's groups.
        unsafe { create_pad_group(IMAGE.load(Ordering::Relaxed), manager) };
    }
    group
}

/// Whether `name` is `PadHaptics` (in any case).
///
/// # Safety
/// `name` is null or a NUL-terminated string.
unsafe fn is_pad_haptics(name: *const u8) -> bool {
    const WANT: &[u8] = b"PadHaptics\0";
    if name.is_null() {
        return false;
    }
    for (i, want) in WANT.iter().enumerate() {
        // SAFETY: stops at the string's NUL or the first difference.
        let c = unsafe { *name.add(i) };
        if !c.eq_ignore_ascii_case(want) {
            return false;
        }
    }
    true
}

/// Creates the PS5 build's mono `Pad` group with the title's own creator and
/// mix-bus setup, puts it on the render list and points route 6 at it.
///
/// # Safety
/// On the thread that owns the title's mixer manager, from the group creator,
/// with the manager and its group array live.
unsafe fn create_pad_group(base: usize, manager: usize) {
    if !SPEAKER_ON.load(Ordering::Relaxed) || base == 0 || manager == 0 {
        return;
    }
    // Keep `Pad` across a re-created `PadHaptics` while it is still ours;
    // make it again if the manager was rebuilt.
    if PAD_MANAGER.load(Ordering::Relaxed) == manager {
        let index = PAD_INDEX.load(Ordering::Relaxed);
        // SAFETY: as `group_by_index`; the group, if present, is live.
        if index != u32::MAX
            && let Some(group) = unsafe { group_by_index(base, index as usize) }
            // SAFETY: the name hash field of a live title group.
            && unsafe { std::ptr::read_volatile((group + GROUP_HASH) as *const u32) } == PAD_HASH
        {
            return;
        }
    }
    // Until the new group is on the render list, route 6 keeps the old
    // fall-through.
    ROUTE_RESULT.store(0, Ordering::Release);
    PAD_INDEX.store(u32::MAX, Ordering::Relaxed);
    let original = CREATE_ORIGINAL.load(Ordering::Acquire);
    if original == 0 {
        return;
    }
    // SAFETY: the title's creator as it was. The arguments are the ones the
    // title passes for its mono `ScannerPos` group: name, 1 channel, flag 1,
    // 0, and -1 (the default).
    let group = unsafe {
        std::mem::transmute::<
            usize,
            unsafe extern "system" fn(usize, usize, usize, usize, usize, usize) -> usize,
        >(original)(manager, PAD_NAME.as_ptr() as usize, 1, 1, 0, 0xffff_ffff)
    };
    if group == 0 {
        tracing::warn!("haptics: the title did not create the controller-speaker group");
        return;
    }
    // SAFETY: a field of the group the title just made.
    let index = unsafe { std::ptr::read_volatile((group + GROUP_INDEX) as *const u32) };
    // SAFETY: the title's mono mix-bus setup (entry checked at install), with
    // the arguments it gets for `ScannerPos`. Without it the mixer faults
    // when a positional voice is mixed into the group.
    unsafe {
        std::mem::transmute::<usize, unsafe extern "system" fn(u32, u32, u8)>(
            base + pad_audio::GROUP_SETUP,
        )(index, 1, 1)
    };
    PAD_MANAGER.store(manager, Ordering::Relaxed);
    PAD_INDEX.store(index, Ordering::Relaxed);
    // SAFETY: the title's manager and render list are live on this thread.
    let rendered = unsafe { activate(manager, group) };
    if rendered {
        ROUTE_RESULT.store(index, Ordering::Release);
    }
    tracing::info!(
        index,
        group = format_args!("{group:#x}"),
        rendered,
        route = pad_audio::PAD_ROUTE,
        "haptics: created the controller-speaker mix group"
    );
}

/// Puts `group` on the mixer's render list, as the title's own appender does;
/// returns whether it is on the list. The list is inline in the manager, so a
/// full list is left alone.
///
/// # Safety
/// The title's manager and its render list are live on this thread.
unsafe fn activate(manager: usize, group: usize) -> bool {
    // SAFETY: fields of the title's live manager.
    unsafe {
        let count_ptr = (manager + ACTIVE_COUNT) as *mut u32;
        let count = std::ptr::read_volatile(count_ptr) as usize;
        let list = (manager + ACTIVE_LIST) as *mut usize;
        if count > ACTIVE_MAX {
            tracing::warn!(count, "haptics: the mixer's render list is not the expected layout");
            return false;
        }
        if (0..count).any(|i| std::ptr::read_volatile(list.add(i)) == group) {
            return true;
        }
        if count == ACTIVE_MAX {
            tracing::warn!(count, "haptics: the mixer's render list is full; the speaker stays off");
            return false;
        }
        std::ptr::write_volatile(list.add(count), group);
        std::ptr::write_volatile(count_ptr, (count + 1) as u32);
        std::ptr::write_volatile((manager + ACTIVE_DIRTY) as *mut u8, 1);
        true
    }
}

/// Builds the 17-byte `jmp qword ptr [rip + 0]` absolute indirect jump patch
/// plus 3 trailing NOPs that replaces [`OUTPUT_PROLOGUE`].
fn build_jump_patch(dest: u64) -> [u8; 17] {
    let mut patch = [0x90u8; 17];
    // FF 25 00 00 00 00 = jmp qword ptr [rip + 0]
    patch[0..6].copy_from_slice(&[0xFF, 0x25, 0x00, 0x00, 0x00, 0x00]);
    patch[6..14].copy_from_slice(&dest.to_le_bytes());
    patch
}

/// Hooks `PadHaptics` mixer output, adds the speaker path when asked, and
/// starts the DualSense USB WASAPI thread.
///
/// # Safety
/// The title image of `size` bytes at `base` stays mapped and has not started running yet.
pub unsafe fn install(hash_known: bool, base: usize, size: usize) {
    use windows_sys::Win32::System::Diagnostics::Debug::{
        FlushInstructionCache, IMAGE_RUNTIME_FUNCTION_ENTRY, RtlAddFunctionTable, RtlDeleteFunctionTable,
    };
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE, PAGE_READWRITE,
        VirtualAlloc, VirtualFree, VirtualProtect,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    if !hash_known || !sony_pad::enabled() {
        return;
    }
    LOG.store(
        sony_pad::env_var("HAPTICS_LOG").is_some_and(|v| v.trim() == "1"),
        Ordering::Relaxed,
    );
    if OUTPUT_STEP + OUTPUT_PROLOGUE.len() > size {
        return;
    }
    let at = base + OUTPUT_STEP;
    // SAFETY: inside mapped image (checked above).
    let found = unsafe { std::slice::from_raw_parts(at as *const u8, OUTPUT_PROLOGUE.len()) };
    if found != OUTPUT_PROLOGUE {
        tracing::debug!("haptics: mixer prologue mismatch; skipping");
        return;
    }

    // SAFETY: fresh page for trampoline + unwind table.
    let page = unsafe { VirtualAlloc(std::ptr::null(), 0x1000, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE) }.cast::<u8>();
    if page.is_null() {
        return;
    }

    // SAFETY: writing into our freshly allocated 4 KiB page.
    unsafe {
        std::ptr::copy_nonoverlapping(OUTPUT_PROLOGUE.as_ptr(), page, 17);
        // mov rax, imm64; jmp rax
        *page.add(17) = 0x48;
        *page.add(18) = 0xB8;
        let back = (at + 17) as u64;
        std::ptr::copy_nonoverlapping(back.to_le_bytes().as_ptr(), page.add(19), 8);
        *page.add(27) = 0xFF;
        *page.add(28) = 0xE0;

        std::ptr::copy_nonoverlapping(OUTPUT_UNWIND.as_ptr(), page.add(48), OUTPUT_UNWIND.len());
        let rf = IMAGE_RUNTIME_FUNCTION_ENTRY {
            BeginAddress: 0,
            EndAddress: 29,
            Anonymous: windows_sys::Win32::System::Diagnostics::Debug::IMAGE_RUNTIME_FUNCTION_ENTRY_0 {
                UnwindInfoAddress: 48,
            },
        };
        let rf_ptr = page.add(64).cast::<IMAGE_RUNTIME_FUNCTION_ENTRY>();
        rf_ptr.write(rf);
        if !RtlAddFunctionTable(rf_ptr, 1, page as u64) {
            VirtualFree(page.cast(), 0, MEM_RELEASE);
            return;
        }
        let mut old = 0;
        if VirtualProtect(page.cast(), 0x1000, PAGE_EXECUTE_READ, &mut old) == 0 {
            RtlDeleteFunctionTable(rf_ptr);
            VirtualFree(page.cast(), 0, MEM_RELEASE);
            return;
        }
        FlushInstructionCache(GetCurrentProcess(), page.cast(), 29);

        *RINGS.lock().unwrap_or_else(|e| e.into_inner()) = Some(Rings {
            haptics: Ring::new(RING),
            speaker: std::array::from_fn(|_| (0, Ring::new(RING))),
        });
        let gain = pad_audio::gain(sony_pad::env_var("HAPTICS_GAIN_DB").as_deref(), DEFAULT_HAPTICS_GAIN_DB);
        GAIN.store(gain.to_bits(), Ordering::Relaxed);
        if !SPEAKER_GAIN_ASKED.load(Ordering::Relaxed) {
            let asked = pad_audio::gain(sony_pad::env_var("SPEAKER_GAIN_DB").as_deref(), DEFAULT_SPEAKER_GAIN_DB);
            SPEAKER_GAIN.store(asked.to_bits(), Ordering::Relaxed);
        }
        let speaker_gain = f32::from_bits(SPEAKER_GAIN.load(Ordering::Relaxed));
        TRAMPOLINE.store(page as usize, Ordering::Relaxed);
        IMAGE.store(base, Ordering::Relaxed);

        let dest = (output_step as unsafe extern "system" fn(usize, usize, usize, usize) -> usize as usize) as u64;
        let patch = build_jump_patch(dest);

        if VirtualProtect(at as *const _, patch.len(), PAGE_EXECUTE_READWRITE, &mut old) == 0 {
            RtlDeleteFunctionTable(rf_ptr);
            VirtualFree(page.cast(), 0, MEM_RELEASE);
            return;
        }
        std::ptr::copy_nonoverlapping(patch.as_ptr(), at as *mut u8, patch.len());
        VirtualProtect(at as *const _, patch.len(), old, &mut old);
        FlushInstructionCache(GetCurrentProcess(), at as *const _, patch.len());

        // The speaker path rides on the output-step hook just placed. Only a
        // DualSense can play it: with no pad (or a DualShock 4) leaving route 6
        // on `Pad` would take the phone, GPS and radio sounds off the TV with
        // nowhere to go. Over USB that means its audio endpoint, over Bluetooth
        // the audio reports written straight to its hidraw node.
        let setting = sony_pad::env_var("SPEAKER");
        let requested = setting.as_deref().is_none_or(|v| v.trim() != "0");
        let forced = setting.as_deref().is_some_and(|v| v.trim() == "1");
        let possible = forced || sony_pad::dualsense_audio_present();
        if requested && !possible {
            tracing::info!(
                "haptics: no DualSense on USB or Bluetooth; controller-speaker sounds stay on the TV"
            );
        }
        let speaker = requested && possible && install_speaker(base, size);
        if speaker {
            SCANNER_ON.store(
                sony_pad::env_var("SPEAKER_SCANNER").is_some_and(|v| v.trim() == "1"),
                Ordering::Relaxed,
            );
            SPEAKER_ON.store(true, Ordering::Release);
            sony_pad::set_speaker_routing(true);
        }

        if let Err(e) = std::thread::Builder::new()
            .name("sony-pad: haptics".into())
            .spawn(player::run)
        {
            tracing::warn!(error = %e, "haptics: player thread did not start");
            return;
        }
        tracing::info!(
            gain_db = format_args!("{:.1}", 20.0 * gain.log10()),
            speaker,
            speaker_gain_db = format_args!("{:.1}", 20.0 * speaker_gain.log10()),
            speaker_scanner = SCANNER_ON.load(Ordering::Relaxed),
            "haptics: hooked PadHaptics mixer for DualSense audio actuators and speaker"
        );
    }
}

/// The linear gain the title's actuator stream is played at.
pub(crate) fn haptics_gain() -> f32 {
    f32::from_bits(GAIN.load(Ordering::Relaxed))
}

/// The linear gain the controller-speaker stream is played at.
pub(crate) fn speaker_gain() -> f32 {
    f32::from_bits(SPEAKER_GAIN.load(Ordering::Relaxed))
}

/// Whether the controller-speaker route is installed on the title's mixer.
pub(crate) fn speaker_played() -> bool {
    SPEAKER_ON.load(Ordering::Relaxed)
}

/// Sets the gain of the controller-speaker sounds on the pad's speaker, in dB
/// on top of the title's mix (`None`: the default). The next mixed frame
/// plays with it, so the settings menu changes it while the title runs.
pub fn ask_speaker_gain(db: Option<f32>) {
    let db = db.filter(|db| db.is_finite()).unwrap_or(DEFAULT_SPEAKER_GAIN_DB);
    SPEAKER_GAIN.store(pad_audio::gain_of(db).to_bits(), Ordering::Relaxed);
    SPEAKER_GAIN_ASKED.store(true, Ordering::Relaxed);
}

/// A line for the settings menu when the speaker is not played on; empty
/// while it is.
pub fn speaker_status() -> String {
    if SPEAKER_ON.load(Ordering::Relaxed) {
        String::new()
    } else {
        "the controller's speaker is not played on: it needs a DualSense on USB or Bluetooth, and LARP_SPEAKER=0 turns it off".to_owned()
    }
}

/// Recreates the PS5 build's controller-speaker routing: the group-creator
/// detour that adds `Pad`, and route 6 pointed at it. Every site is checked
/// before anything is written; returns whether all of it is in place.
///
/// # Safety
/// The title image of `size` bytes at `base` is mapped and has not started running yet.
unsafe fn install_speaker(base: usize, size: usize) -> bool {
    use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
    use windows_sys::Win32::System::Memory::{PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE, VirtualProtect};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    // SAFETY: `check_speaker_sites` reads only inside `[base, base + size)`.
    let checked = pad_audio::check_speaker_sites(size, |offset, out| unsafe {
        std::ptr::copy_nonoverlapping((base + offset) as *const u8, out.as_mut_ptr(), out.len());
    });
    if let Err(site) = checked {
        tracing::warn!(
            ?site,
            "haptics: the title's mixer is not the expected code; the speaker sounds stay on the TV"
        );
        return false;
    }

    // The route-6 stub, in a page of ours within reach of the jump table.
    let Ok(page) = crate::tls::near(base, size) else {
        tracing::warn!("haptics: no page near the title for the speaker route; the sounds stay on the TV");
        return false;
    };
    let stub = page as usize;
    let table = base + pad_audio::ROUTE_TABLE;
    let Some(entry) = pad_audio::route_entry(stub, table) else {
        return false;
    };
    let code = pad_audio::route_stub(&ROUTE_RESULT as *const AtomicU32 as u64);
    // SAFETY: our fresh page, made executable once written.
    unsafe {
        std::ptr::copy_nonoverlapping(code.as_ptr(), page, code.len());
        let mut old = 0;
        if VirtualProtect(page.cast(), 0x1000, PAGE_EXECUTE_READ, &mut old) == 0 {
            return false;
        }
        FlushInstructionCache(GetCurrentProcess(), page.cast(), code.len());
    }

    // SAFETY: the creator's entry was checked above; nothing runs yet.
    if let Err(e) = unsafe {
        crate::detour::detour(
            base + pad_audio::GROUP_CREATE,
            &pad_audio::GROUP_CREATE_ENTRY,
            &[],
            group_create as unsafe extern "system" fn(usize, usize, usize, usize, usize, usize) -> usize
                as usize,
            &CREATE_ORIGINAL,
        )
    } {
        tracing::warn!(error = %e, "haptics: group creation not hooked; the speaker sounds stay on the TV");
        return false;
    }

    // Route 6 -> the stub; keep route-6 voices on route 6 (not `SFX Mix`);
    // let them take the normal mix path instead of the route-6 branch. All
    // three are made writable before any is written, so they go in together.
    let writes: [(usize, &[u8]); 3] = [
        (base + pad_audio::PAD_ROUTE_ENTRY, &entry.to_le_bytes()),
        (base + pad_audio::PAD_REMAP, &(pad_audio::PAD_ROUTE as u32).to_le_bytes()),
        (base + pad_audio::PAD_BRANCH, &[0x90; 6]),
    ];
    let mut olds = [0u32; 3];
    for (i, &(at, bytes)) in writes.iter().enumerate() {
        // SAFETY: checked sites inside the mapped image.
        if unsafe { VirtualProtect(at as *const _, bytes.len(), PAGE_EXECUTE_READWRITE, &mut olds[i]) } == 0 {
            for (j, &(at, bytes)) in writes[..i].iter().enumerate() {
                let mut old = 0;
                // SAFETY: giving back the protection taken above.
                unsafe { VirtualProtect(at as *const _, bytes.len(), olds[j], &mut old) };
            }
            tracing::warn!("haptics: the title's mixer would not become writable; the speaker sounds stay on the TV");
            return false;
        }
    }
    for &(at, bytes) in &writes {
        // SAFETY: writable checked sites.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), at as *mut u8, bytes.len()) };
    }
    // Sites share pages: the protection goes back only once all are written,
    // and last to first, so a page ends as it was before its first site.
    for (i, &(at, bytes)) in writes.iter().enumerate().rev() {
        // SAFETY: giving back the protection taken above.
        unsafe {
            let mut old = 0;
            VirtualProtect(at as *const _, bytes.len(), olds[i], &mut old);
            FlushInstructionCache(GetCurrentProcess(), at as *const _, bytes.len());
        }
    }
    true
}

mod player {
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};

    use windows::Win32::Foundation::PROPERTYKEY;
    use windows::Win32::Media::Audio::{
        AUDCLNT_SHAREMODE_SHARED, DEVICE_STATE_ACTIVE, IAudioClient, IAudioRenderClient,
        IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, eRender,
    };
    use windows::Win32::System::Com::StructuredStorage::PropVariantClear;
    use windows::Win32::System::Com::{
        CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
        STGM_READ,
    };
    use windows::Win32::System::Variant::VT_LPWSTR;
    use windows::core::GUID;

    use super::{
        GAIN, PadKind, RATE, RINGS, SPEAKER_GAIN, SPEAKER_ON, SPEAKER_REFRESH, drain, pad_audio,
        sony_pad,
    };

    const FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
        fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
        pid: 14,
    };
    const BUFFER_HNS: i64 = 400_000;
    const TARGET_FRAMES: u32 = RATE / 1000 * 25;
    const FLOAT_TAG: u16 = 3;
    const EXTENSIBLE_TAG: u16 = 0xfffe;
    const FLOAT_SUBTYPE: GUID = GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);

    pub fn run() {
        // SAFETY: COM initialization for this thread.
        if let Err(e) = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok() {
            tracing::warn!(error = %e, "haptics: CoInitializeEx failed");
            return;
        }
        let mut announced = false;
        while !sony_pad::is_stopping() {
            if sony_pad::active_kind() == Some(PadKind::DualShock4) {
                clear_rings();
                std::thread::sleep(Duration::from_secs(3));
                continue;
            }
            // A Bluetooth DualSense has no audio endpoint: its speaker and
            // actuators are fed HID reports of their own, on this same thread.
            if sony_pad::bt_audio_path().is_some() {
                announced = false;
                crate::bt_audio::run();
                clear_rings();
                // The pump returns early on a write failure or a pad swap.
                // Without a pause here this loop rescans hidraw as fast as it
                // can and floods the log.
                std::thread::sleep(Duration::from_secs(1));
                continue;
            }
            // SAFETY: COM calls on this initialized thread.
            match unsafe { find() } {
                Ok(Some((device, name))) => {
                    announced = false;
                    // SAFETY: valid device from `find`.
                    let _ = unsafe { play(&device, &name) };
                }
                Ok(None) if !announced => {
                    tracing::debug!("haptics: no 4-ch DualSense USB audio endpoint found yet; retrying");
                    announced = true;
                }
                _ => {}
            }
            clear_rings();
            std::thread::sleep(Duration::from_secs(3));
        }
    }

    fn clear_rings() {
        if let Some(rings) = RINGS.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            rings.haptics.clear();
            for (group, ring) in &mut rings.speaker {
                *group = 0;
                ring.clear();
            }
        }
    }

    fn is_dualsense(name: &str) -> bool {
        name.contains("DualSense") || name.contains("Wireless Controller")
    }

    unsafe fn find() -> windows::core::Result<Option<(IMMDevice, String)>> {
        // SAFETY: COM enumeration and property queries.
        unsafe {
            let devices: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let list = devices.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)?;
            for i in 0..list.GetCount()? {
                let device = list.Item(i)?;
                let Ok(store) = device.OpenPropertyStore(STGM_READ) else { continue };
                let Ok(mut value) = store.GetValue(&FRIENDLY_NAME) else { continue };
                let inner = &value.Anonymous.Anonymous;
                let name = if inner.vt == VT_LPWSTR && !inner.Anonymous.pwszVal.is_null() {
                    inner.Anonymous.pwszVal.to_string().unwrap_or_default()
                } else {
                    String::new()
                };
                let _ = PropVariantClear(&mut value);
                if !is_dualsense(&name) {
                    continue;
                }
                let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
                let format = client.GetMixFormat()?;
                let channels = (*format).nChannels;
                CoTaskMemFree(Some(format.cast()));
                if channels == 4 {
                    return Ok(Some((device, name)));
                }
            }
            Ok(None)
        }
    }

    unsafe fn play(device: &IMMDevice, name: &str) -> windows::core::Result<()> {
        // SAFETY: WASAPI shared-mode render loop.
        unsafe {
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
            let format = client.GetMixFormat()?;
            let f = *format;
            let float = f.wFormatTag == FLOAT_TAG
                || (f.wFormatTag == EXTENSIBLE_TAG && f.cbSize >= 22 && {
                    let sub = (format as *const u8).add(24).cast::<GUID>().read_unaligned();
                    sub == FLOAT_SUBTYPE
                });
            let channels = usize::from(f.nChannels);
            let rate = f.nSamplesPerSec;
            let bits = f.wBitsPerSample;
            let init = client.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, BUFFER_HNS, 0, format, None);
            CoTaskMemFree(Some(format.cast()));
            init?;
            if channels < 4 || !((float && bits == 32) || (!float && bits == 16)) {
                static LOGGED_FMT: std::sync::atomic::AtomicBool =
                    std::sync::atomic::AtomicBool::new(false);
                if !LOGGED_FMT.swap(true, Ordering::Relaxed) {
                    tracing::warn!(
                        name,
                        channels,
                        rate,
                        bits,
                        float,
                        "haptics: unsupported DualSense endpoint mix format; skipping audio haptics"
                    );
                }
                return Ok(());
            }
            if rate != RATE {
                tracing::warn!(rate, "haptics: DualSense endpoint rate is not 48 kHz");
            }
            let buf_frames = client.GetBufferSize()?;
            let render: IAudioRenderClient = client.GetService()?;
            client.Start()?;
            sony_pad::set_haptics_active(true);
            let speaker = SPEAKER_ON.load(Ordering::Relaxed);
            // Opening the audio interface can reset the controller's routing.
            if speaker {
                sony_pad::refresh_output();
            }
            tracing::info!(
                name,
                channels,
                rate,
                bits,
                float,
                speaker,
                "haptics: playing 4-ch USB audio (speaker on 1/2, actuators on 3/4)"
            );

            let target = TARGET_FRAMES.min(buf_frames);
            let mut haptics = vec![[0.0f32; 2]; buf_frames as usize];
            let mut speaker_mix = vec![[0.0f32; 2]; buf_frames as usize];
            let mut part = vec![[0.0f32; 2]; buf_frames as usize];
            let mut mixed = vec![0.0f32; buf_frames as usize * channels];
            let mut refreshed = Instant::now();

            while !sony_pad::is_stopping() && sony_pad::active_kind() != Some(PadKind::DualShock4) {
                std::thread::sleep(Duration::from_millis(3));
                if speaker && refreshed.elapsed() >= SPEAKER_REFRESH {
                    sony_pad::refresh_output();
                    refreshed = Instant::now();
                }
                let Ok(pad) = client.GetCurrentPadding() else { break };
                if pad >= target {
                    continue;
                }
                let want = (target - pad) as usize;
                let Some((got_h, got_s)) =
                    drain(want, &mut haptics[..want], &mut speaker_mix[..want], &mut part[..want])
                else {
                    break;
                };
                // Nothing to play: let the endpoint run dry (it plays silence)
                // rather than add latency ahead of the next sound.
                let got = got_h.max(got_s);
                if got == 0 {
                    continue;
                }
                let out = &mut mixed[..got * channels];
                pad_audio::interleave(
                    &haptics[..got_h],
                    &speaker_mix[..got_s],
                    f32::from_bits(GAIN.load(Ordering::Relaxed)),
                    f32::from_bits(SPEAKER_GAIN.load(Ordering::Relaxed)),
                    channels,
                    out,
                );
                let Ok(dst) = render.GetBuffer(got as u32) else { break };
                if float {
                    std::ptr::copy_nonoverlapping(out.as_ptr(), dst.cast::<f32>(), out.len());
                } else {
                    let pcm = std::slice::from_raw_parts_mut(dst.cast::<i16>(), out.len());
                    for (o, &s) in pcm.iter_mut().zip(out.iter()) {
                        *o = pad_audio::to_i16(s);
                    }
                }
                if render.ReleaseBuffer(got as u32, 0).is_err() {
                    break;
                }
            }

            sony_pad::set_haptics_active(false);
            let _ = client.Stop();
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iced_x86::{Decoder, DecoderOptions, Mnemonic};

    #[test]
    fn jump_patch_decodes_to_indirect_rip_zero() {
        let base_rip: u64 = 0x14000_0000 + OUTPUT_STEP as u64;
        let dest: u64 = 0x7FF7_DEAD_BEEF_1234;
        let patch = build_jump_patch(dest);
        let mut decoder = Decoder::with_ip(64, &patch, base_rip, DecoderOptions::NONE);
        let insn = decoder.decode();
        assert_eq!(insn.mnemonic(), Mnemonic::Jmp);
        assert_eq!(insn.len(), 6);
        assert!(insn.is_ip_rel_memory_operand());
        assert_eq!(insn.ip_rel_memory_address(), base_rip + 6);
        assert_eq!(u64::from_le_bytes(patch[6..14].try_into().unwrap()), dest);
        assert_eq!(&patch[14..17], &[0x90, 0x90, 0x90]);
    }

    #[test]
    fn render_list_holds_18_groups() {
        assert_eq!(ACTIVE_MAX, 18);
    }

    #[test]
    fn recognizes_pad_haptics_by_name() {
        // SAFETY: NUL-terminated literals.
        unsafe {
            assert!(is_pad_haptics(c"PadHaptics".as_ptr().cast()));
            assert!(is_pad_haptics(c"padhaptics".as_ptr().cast()));
            assert!(!is_pad_haptics(c"PadHaptic".as_ptr().cast()));
            assert!(!is_pad_haptics(c"PadHapticsX".as_ptr().cast()));
            assert!(!is_pad_haptics(c"Pad".as_ptr().cast()));
            assert!(!is_pad_haptics(std::ptr::null()));
        }
    }
}
