//! Live Scaleform button prompt hooks:
//! 1. Detours `scaleform.gfx.Extensions.getEdgeAAMode` (`0x4D4_7700`) so calls
//!    with `null` return [`super::active_style_index`] (`0=Xbox, 1=PS5, 2=Keys`)
//!    without touching real non-null `DisplayObject` calls.
//! 2. Replaces `URLBuilder::BuildURL` (`movie_address_builder`) to serve a
//!    single combined 3-variant `input_icons.gfx` movie (Xbox + user's PS5 or
//!    procedural PlayStation + Key Caps + patched `mx.core:SpriteAsset`
//!    `DoABC2`) so every active HUD, pause, wheel, and hint prompt updates live
//!    on the next frame with zero movie reloads.

use std::ffi::{CString, c_char, c_void};
use std::mem::offset_of;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

use larp_formats::gfx;
use larp_game::hooks::PromptMovies;
use windows_sys::Win32::System::Memory::{PAGE_READWRITE, VirtualProtect};

use crate::modules::gameinput::bindings;
use crate::modules::ps5_icons;

const TEXT_BUFFER_BYTES: usize = 512;
const LARGEST_MOVIE_BYTES: usize = 256 << 10;
const MOST_COMBINED: usize = 8;
const MOST_STORED: usize = 64;
const STRING_FLAG_MASK: usize = 3;
const STRING_TEXT_OFFSET_BYTES: usize = 12;

/// Scaleform AS3 `Value` layout (verified from `0x4D4_7759..0x4D4_7790`).
#[repr(C)]
struct As3Value {
    flags: u32,
    _pad: [u32; 3],
    payload: u64,
}

const _: () = assert!(offset_of!(As3Value, payload) == 0x10);

type GetEdgeAaModeFn = unsafe extern "system" fn(
    thunk: *const c_void,
    vm: *mut c_void,
    this_val: *const c_void,
    result: *mut As3Value,
    argc: u32,
    argv: *const As3Value,
);
type As3ReleaseFn = unsafe extern "system" fn(value: *mut As3Value);

static ORIG_GET_EDGE_AA_MODE: AtomicUsize = AtomicUsize::new(0);
static AS3_RELEASE_1: OnceLock<As3ReleaseFn> = OnceLock::new();
static AS3_RELEASE_2: OnceLock<As3ReleaseFn> = OnceLock::new();

#[repr(transparent)]
#[derive(Clone, Copy, Debug)]
struct UiString(usize);

#[repr(C)]
struct Location {
    kind: u32,
    name: UiString,
}

const _: () = assert!(offset_of!(Location, kind) == 0 && offset_of!(Location, name) == 8);

type BuildAddress = unsafe extern "system" fn(*mut c_void, *mut UiString, *const Location);
type AssignString = unsafe extern "system" fn(*mut UiString, *const c_char);

struct Title {
    build_address: BuildAddress,
    assign_string: AssignString,
}

static TITLE: OnceLock<Title> = OnceLock::new();
static LIVE_INSTALLED: AtomicBool = AtomicBool::new(false);
static LIVE_VERIFIED: AtomicBool = AtomicBool::new(false);
static SERVED_LOGGED: AtomicBool = AtomicBool::new(false);

/// Whether BOTH live Scaleform hooks (`getEdgeAAMode` + `URLBuilder::BuildURL`)
/// are installed and active.
pub fn live_installed() -> bool {
    LIVE_INSTALLED.load(Ordering::Acquire)
}

/// Whether Scaleform's `_larpSync` has been observed calling our `getEdgeAAMode`
/// sentinel at runtime.
pub fn live_verified() -> bool {
    LIVE_VERIFIED.load(Ordering::Acquire)
}

/// Detour for `scaleform.gfx.Extensions.getEdgeAAMode(dispObj)`.
///
/// When both live hooks are active and the call matches our AS3 `null` sentinel
/// (sent exclusively by our injected `_larpSync` on `mx.core:SpriteAsset`),
/// returns [`super::active_style_index`] as an AS3 `uint`
/// (`0 = Xbox, 1 = PlayStation, 2 = Keys`). All other calls forward untouched.
unsafe extern "system" fn get_edge_aa_mode_hook(
    thunk: *const c_void,
    vm: *mut c_void,
    this_val: *const c_void,
    result: *mut As3Value,
    argc: u32,
    argv: *const As3Value,
) {
    let is_null_sentinel = LIVE_INSTALLED.load(Ordering::Acquire)
        && argc == 1
        && !argv.is_null()
        && {
            // SAFETY: `argv` holds `argc == 1` AS3 argument passed by the VM.
            let val = unsafe { &*argv };
            let tag = val.flags & 0x1F;
            // Match only AS3 `undefined` (0) or `null` object types (>= 10)
            // with zero payload, excluding primitives (bool/int/uint/number).
            val.payload == 0 && (tag == 0 || tag >= 10)
        };
    if is_null_sentinel {
        if vm.is_null() || result.is_null() {
            return;
        }
        // Respect pending VM exception flag at `[vm + 0xB8] & 1`.
        // SAFETY: `vm` is the live Scaleform AS3 VM passed by the caller.
        if unsafe { *((vm as *const u8).add(0xB8)) } & 1 != 0 {
            return;
        }
        if !LIVE_VERIFIED.swap(true, Ordering::AcqRel) {
            tracing::info!("prompts: live Scaleform _larpSync verified via getEdgeAAMode(null)");
        }
        // Release any ref-counted value currently stored in `result`, matching
        // the original thunk at `0x4D4_775D..0x4D4_7790`.
        // SAFETY: `result` is the out-slot owned by the AS3 VM.
        let flags = unsafe { (*result).flags };
        if (flags & 0x1E) >= 0x0A {
            if (flags & (1 << 9)) != 0 {
                if let Some(rel2) = AS3_RELEASE_2.get() {
                    // SAFETY: verified title release helper for bit-9 AS3 values.
                    unsafe { rel2(result) };
                }
            } else if let Some(rel1) = AS3_RELEASE_1.get() {
                // SAFETY: verified title release helper for standard AS3 values.
                unsafe { rel1(result) };
            }
        }
        let style = super::active_style_index();
        // SAFETY: `result` is writable; `kUInt` tag is 3, `u32` payload at +0x10.
        unsafe {
            let cur = (*result).flags;
            (*result).flags = (cur & !0x1F) | 3;
            ((result as *mut u8).add(0x10) as *mut u32).write_unaligned(style);
        }
        return;
    }

    static SEEN_OTHER: AtomicBool = AtomicBool::new(false);
    if !LIVE_VERIFIED.load(Ordering::Relaxed)
        && argc >= 1
        && !argv.is_null()
        && !SEEN_OTHER.swap(true, Ordering::Relaxed)
    {
        // SAFETY: `argc >= 1` and `argv` is non-null.
        let val = unsafe { &*argv };
        tracing::info!(
            argc,
            flags = format_args!("{:#x}", val.flags),
            tag = val.flags & 0x1F,
            payload = format_args!("{:#x}", val.payload),
            "prompts: observed non-sentinel getEdgeAAMode call"
        );
    }

    let orig = ORIG_GET_EDGE_AA_MODE.load(Ordering::Acquire);
    if orig != 0 {
        // SAFETY: trampoline produced by `larp_loader::detour` with identical signature.
        let orig: GetEdgeAaModeFn = unsafe { std::mem::transmute(orig) };
        unsafe { orig(thunk, vm, this_val, result, argc, argv) };
    }
}

/// Installs both `Extensions::getEdgeAAMode` and `URLBuilder::BuildURL` hooks.
///
/// If either offset/signature verification fails, leaves the live hooks inactive
/// so `dstorage` falls back to single-style replacement safely.
///
/// # Safety
/// `base` is the mapped and bound title image of `image_size` bytes and no
/// title thread runs yet.
pub unsafe fn install(
    base: usize,
    image_size: usize,
    offsets: &PromptMovies,
) -> Result<(), String> {
    let inside = |rva: usize, len: usize| rva.checked_add(len).is_some_and(|e| e <= image_size);

    if !inside(offsets.movie_address_builder, 8) || !offsets.movie_address_builder.is_multiple_of(8) {
        return Err(format!(
            "movie_address_builder slot {:#x} is outside the image or unaligned",
            offsets.movie_address_builder
        ));
    }
    if !inside(offsets.movie_address_builder_target, 1)
        || !inside(offsets.string_assign, 1)
        || !inside(offsets.get_edge_aa_mode.rva, offsets.get_edge_aa_mode.entry.len())
        || !inside(offsets.as3_release_1, 1)
        || !inside(offsets.as3_release_2, 1)
    {
        return Err("one or more prompt hook offsets lie outside the image".to_owned());
    }

    let slot = (base + offsets.movie_address_builder) as *mut usize;
    // SAFETY: aligned 8-byte slot inside the mapped image; no title thread runs yet.
    let current_builder = unsafe { slot.read_unaligned() };
    let expected_builder = base + offsets.movie_address_builder_target;
    if current_builder != expected_builder {
        return Err(format!(
            "movie_address_builder slot holds {current_builder:#x}, expected {expected_builder:#x}"
        ));
    }

    // Store AS3 release helpers BEFORE activating the `getEdgeAAMode` detour.
    // SAFETY: verified code addresses inside the mapped image.
    let rel1: As3ReleaseFn = unsafe { std::mem::transmute(base + offsets.as3_release_1) };
    let rel2: As3ReleaseFn = unsafe { std::mem::transmute(base + offsets.as3_release_2) };
    let _ = AS3_RELEASE_1.set(rel1);
    let _ = AS3_RELEASE_2.set(rel2);

    // 1. Detour `Extensions::getEdgeAAMode` first (verifies exact prologue bytes).
    // SAFETY: verified entry bytes and no title threads running yet.
    unsafe {
        larp_loader::detour(
            base + offsets.get_edge_aa_mode.rva,
            offsets.get_edge_aa_mode.entry,
            offsets.get_edge_aa_mode.rip_relative,
            get_edge_aa_mode_hook as *const () as usize,
            &ORIG_GET_EDGE_AA_MODE,
        )
    }
    .map_err(|e| format!("getEdgeAAMode detour failed: {e}"))?;

    // 2. Patch `URLBuilder::BuildURL` vtable pointer.
    // SAFETY: verified target and assign_string addresses inside the mapped image.
    let title = Title {
        build_address: unsafe { std::mem::transmute::<usize, BuildAddress>(current_builder) },
        assign_string: unsafe {
            std::mem::transmute::<usize, AssignString>(base + offsets.string_assign)
        },
    };
    TITLE
        .set(title)
        .map_err(|_| "prompt movie hook already installed".to_owned())?;

    let mut old = 0u32;
    // SAFETY: aligned 8-byte slot inside the image, temporarily writable before title start.
    if unsafe { VirtualProtect(slot as *const c_void, 8, PAGE_READWRITE, &mut old) } == 0 {
        return Err(format!(
            "movie_address_builder slot could not be made writable: {}",
            std::io::Error::last_os_error()
        ));
    }
    // SAFETY: slot is writable and 8 bytes inside image.
    unsafe { slot.write_unaligned(movie_address as *const () as usize) };
    let mut ignored = 0u32;
    // SAFETY: restore original protection.
    unsafe { VirtualProtect(slot as *const c_void, 8, old, &mut ignored) };

    LIVE_INSTALLED.store(true, Ordering::Release);
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
struct InMemory<'a> {
    address: usize,
    len: usize,
    tag: &'a str,
}

impl<'a> InMemory<'a> {
    fn parse(text: &'a str) -> Option<Self> {
        let (fields, tag) = text.strip_prefix("memory:$")?.split_once(':')?;
        let mut fields = fields.split(',');
        let address = usize::from_str_radix(fields.next()?, 16).ok()?;
        let len: usize = fields.next()?.parse().ok()?;
        (address != 0 && (gfx::HEADER_BYTES..=LARGEST_MOVIE_BYTES).contains(&len)).then_some(Self {
            address,
            len,
            tag,
        })
    }
}

fn address_text(movie: &[u8], generation: u64, name: &str) -> Option<CString> {
    // Keep the requested movie name after the final colon so parent movie imports
    // resolve identically; include `v3` and bindings generation so a key rebind
    // produces a distinct Scaleform cache key.
    CString::new(format!(
        "memory:${:016X},{},0:larp:v3:{generation}:{name}",
        movie.as_ptr().addr(),
        movie.len()
    ))
    .ok()
}

struct UiText {
    bytes: [u8; TEXT_BUFFER_BYTES],
    len: usize,
}

impl UiText {
    fn as_str(&self) -> &str {
        self.bytes
            .get(..self.len)
            .and_then(|text| std::str::from_utf8(text).ok())
            .unwrap_or_default()
    }

    unsafe fn read(string: UiString) -> Option<Self> {
        let block = string.0 & !STRING_FLAG_MASK;
        if block == 0 {
            return None;
        }
        let from = block.checked_add(STRING_TEXT_OFFSET_BYTES)? as *const u8;
        let mut text = Self {
            bytes: [0; TEXT_BUFFER_BYTES],
            len: 0,
        };
        for at in 0..TEXT_BUFFER_BYTES {
            // SAFETY: live Scaleform UTF-8 string terminated with NUL.
            let byte = unsafe { from.add(at).read() };
            if byte == 0 {
                text.len = at;
                let valid = std::str::from_utf8(text.bytes.get(..at)?).is_ok();
                return (valid && at > 0).then_some(text);
            }
            *text.bytes.get_mut(at)? = byte;
        }
        None
    }
}

unsafe fn copy_of(memory: &InMemory) -> Option<Box<[u8]>> {
    let from = memory.address as *const u8;
    // SAFETY: caller guarantees `memory` points to readable title bytes for this call.
    let header = unsafe { from.cast::<[u8; gfx::HEADER_BYTES]>().read_unaligned() };
    if !gfx::names_movie(&header, memory.len) {
        return None;
    }
    let mut copy = Vec::with_capacity(memory.len);
    // SAFETY: copying `memory.len` bytes into freshly allocated buffer of same capacity.
    unsafe {
        from.copy_to_nonoverlapping(copy.as_mut_ptr(), memory.len);
        copy.set_len(memory.len);
    }
    Some(copy.into_boxed_slice())
}

struct Combined {
    generation: u64,
    original: Box<[u8]>,
    movie: &'static [u8],
}

struct Stored {
    tag: String,
    address: usize,
    len: usize,
    original: Box<[u8]>,
}

struct FallbackMovie {
    style: super::IconStyle,
    generation: u64,
    original: Box<[u8]>,
    movie: &'static [u8],
}

struct Kept {
    combined: Vec<Combined>,
    fallbacks: Vec<FallbackMovie>,
    stored: Vec<Stored>,
}

/// Never held across a call into title code, GFx combining, or logging.
static KEPT: Mutex<Kept> = Mutex::new(Kept {
    combined: Vec::new(),
    fallbacks: Vec::new(),
    stored: Vec::new(),
});

fn kept() -> MutexGuard<'static, Kept> {
    KEPT.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Returns the cached combined 3-variant movie for `(original, bindings_gen)`,
/// building it outside the lock on a cache miss and enforcing a strict leak cap
/// (`MOST_COMBINED`) without evicting published buffers.
fn get_or_build_combined(original: &[u8]) -> Option<(&'static [u8], u64)> {
    let generation = bindings::generation();
    {
        let k = kept();
        if let Some(hit) = k
            .combined
            .iter()
            .find(|c| c.generation == generation && *c.original == *original)
        {
            return Some((hit.movie, hit.generation));
        }
        if k.combined.len() >= MOST_COMBINED {
            // Hard allocation budget reached: reuse the newest published buffer
            // for this original rather than leaking additional permanent copies.
            return k
                .combined
                .iter()
                .rev()
                .find(|c| *c.original == *original)
                .map(|c| (c.movie, c.generation));
        }
    }

    // Build combined 3-variant movie outside the mutex.
    let built = super::build_combined_movie(original)?;

    let mut k = kept();
    if let Some(hit) = k
        .combined
        .iter()
        .find(|c| c.generation == generation && *c.original == *original)
    {
        return Some((hit.movie, hit.generation));
    }
    if k.combined.len() >= MOST_COMBINED {
        return k
            .combined
            .iter()
            .rev()
            .find(|c| *c.original == *original)
            .map(|c| (c.movie, c.generation));
    }
    // Scaleform may read the `memory:$...` buffer for the lifetime of the
    // process; entries are never evicted so lookups always find them again.
    let leaked: &'static [u8] = Box::leak(built.into_boxed_slice());
    k.combined.push(Combined {
        generation,
        original: original.to_vec().into_boxed_slice(),
        movie: leaked,
    });
    drop(k);

    tracing::info!(
        generation,
        movie_bytes = leaked.len(),
        ps5_custom = ps5_icons::custom_gfx().is_some(),
        "prompts: built combined 3-variant live-switching input_icons.gfx"
    );
    Some((leaked, generation))
}

/// Fallback when 3-variant combining fails: serve the custom PS5 asset or a
/// single-style redraw through the same `memory:$` URL so PS5 icons are never
/// silently lost.
fn get_or_build_fallback(original: &[u8]) -> Option<(&'static [u8], u64)> {
    let style = super::resolved_style();
    if style == super::IconStyle::Xbox {
        return None;
    }
    if style == super::IconStyle::PlayStation
        && let Some(gfx) = ps5_icons::custom_gfx()
    {
        return Some((gfx, 0));
    }
    let generation = if style == super::IconStyle::KeyCaps {
        bindings::generation()
    } else {
        0
    };
    {
        let k = kept();
        if let Some(hit) = k
            .fallbacks
            .iter()
            .find(|f| f.style == style && f.generation == generation && *f.original == *original)
        {
            return Some((hit.movie, hit.generation));
        }
        if k.fallbacks.len() >= MOST_COMBINED {
            return k
                .fallbacks
                .iter()
                .rev()
                .find(|f| f.style == style && *f.original == *original)
                .map(|f| (f.movie, f.generation));
        }
    }
    let built = super::draw_single_style(original, style)?;
    let mut k = kept();
    if let Some(hit) = k
        .fallbacks
        .iter()
        .find(|f| f.style == style && f.generation == generation && *f.original == *original)
    {
        return Some((hit.movie, hit.generation));
    }
    if k.fallbacks.len() >= MOST_COMBINED {
        return k
            .fallbacks
            .iter()
            .rev()
            .find(|f| f.style == style && *f.original == *original)
            .map(|f| (f.movie, f.generation));
    }
    let leaked: &'static [u8] = Box::leak(built.into_boxed_slice());
    k.fallbacks.push(FallbackMovie {
        style,
        generation,
        original: original.to_vec().into_boxed_slice(),
        movie: leaked,
    });
    Some((leaked, generation))
}

unsafe fn remember_handed_over(memory: &InMemory) {
    if memory.tag.starts_with("larp:") {
        return;
    }
    // SAFETY: forwarded from `movie_address`.
    let Some(bytes) = (unsafe { copy_of(memory) }) else {
        return;
    };
    let is_icons = ps5_icons::is_icon_movie(&bytes);
    if is_icons {
        super::remember_original(&bytes);
        // Pre-warm the combined movie on hand-over outside the lock so the
        // very first import/load hits the cache immediately.
        let _ = get_or_build_combined(&bytes);
    }
    let mut k = kept();
    k.stored.retain(|s| s.tag != memory.tag);
    if !is_icons {
        return;
    }
    if k.stored.len() >= MOST_STORED {
        k.stored.remove(0);
    }
    k.stored.push(Stored {
        tag: memory.tag.to_owned(),
        address: memory.address,
        len: memory.len,
        original: bytes,
    });
}

fn serve_loaded_by_movie(
    title: &Title,
    out: *mut UiString,
    kind: u32,
    name: UiString,
    memory: &InMemory,
) {
    if memory.tag.starts_with("larp:") {
        return;
    }
    // SAFETY: `name` is owned by the caller for this call.
    let Some(name_text) = (unsafe { UiText::read(name) }) else {
        return;
    };

    // Match either a previously tracked hand-over or an `input_icons` request.
    let original = {
        let k = kept();
        k.stored
            .iter()
            .find(|s| s.tag == memory.tag && s.address == memory.address && s.len == memory.len)
            .map(|s| s.original.clone())
    }
    .or_else(|| {
        if !name_text.as_str().to_ascii_lowercase().contains("input_icons") {
            return None;
        }
        // SAFETY: `memory` names readable bytes for this call.
        let copy = unsafe { copy_of(memory) }?;
        if !ps5_icons::is_icon_movie(&copy) {
            return None;
        }
        super::remember_original(&copy);
        Some(super::original().unwrap_or(copy))
    });

    let Some(original) = original else {
        return;
    };
    let (served_movie, generation, is_combined) = match get_or_build_combined(&original) {
        Some((combined, generation)) => (combined, generation, true),
        None => match get_or_build_fallback(&original) {
            Some((fallback, generation)) => (fallback, generation, false),
            None => return,
        },
    };
    let Some(text) = address_text(served_movie, generation, name_text.as_str()) else {
        return;
    };
    // SAFETY: assigns our `memory:$...` URL into `out` via the title's own helper.
    unsafe { (title.assign_string)(out, text.as_ptr()) };
    if !SERVED_LOGGED.swap(true, Ordering::Relaxed) {
        tracing::info!(
            kind,
            name = name_text.as_str(),
            bytes = served_movie.len(),
            combined = is_combined,
            "prompts: serving icon movie via URLBuilder"
        );
    }
}

extern "system" fn movie_address(this: *mut c_void, out: *mut UiString, location: *const Location) {
    let Some(title) = TITLE.get() else {
        return;
    };
    // SAFETY: original `URLBuilder::BuildURL` with original arguments.
    unsafe { (title.build_address)(this, out, location) };
    if out.is_null() || location.is_null() {
        return;
    }
    // SAFETY: `location` is valid for this call.
    let Location { kind, name } = unsafe { location.read_unaligned() };
    // Kind 0: store hand-over. Kinds 1 (Import) and 3 (LoadedByAMovie) share
    // the same store lookup mask (0xA) in `BuildURL` (`0x141a3007d`).
    if !matches!(kind, 0 | 1 | 3) {
        return;
    }
    // SAFETY: `out` was just populated by `title.build_address`.
    let Some(answer) = (unsafe { UiText::read(out.read_unaligned()) }) else {
        return;
    };
    let Some(memory) = InMemory::parse(answer.as_str()) else {
        return;
    };
    match kind {
        // SAFETY: `memory` points to live store bytes for this call.
        0 => unsafe { remember_handed_over(&memory) },
        1 | 3 => serve_loaded_by_movie(title, out, kind, name, &memory),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_memory_url_fields() {
        assert_eq!(
            InMemory::parse("memory:$00000000DEADBEEF,300,0:tag-one"),
            Some(InMemory {
                address: 0xDEAD_BEEF,
                len: 300,
                tag: "tag-one",
            })
        );
        assert_eq!(InMemory::parse("memory:$0,300,0:tag"), None);
        assert_eq!(InMemory::parse("memory:$1000,4,0:too-short"), None);
        assert_eq!(
            InMemory::parse(&format!("memory:$1000,{},0:too-big", LARGEST_MOVIE_BYTES + 1)),
            None
        );
    }
}
