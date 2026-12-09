//! The display and what the system shell does for a title: HDR mode, screen
//! timeout deferrals, launching URIs, screenshots.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ffi::{c_char, c_void};

use super::xgameruntime::{
    Guid, HRESULT, Interface, Methods, NOT_SUPPORTED, Object, S_OK, add_ref, missing, put, text,
};

/// HDR mode; asked for with this interface id since 2020.
pub const HDR_PROVIDER: Guid = Guid::new(
    0x03f0_fe74,
    0xfdd9,
    0x4e5c,
    [0xb6, 0x30, 0xf9, 0x33, 0x9c, 0x47, 0xac, 0xc5],
);
pub const HDR_IID: Guid = Guid::new(
    0x35f0_7670,
    0x706e,
    0x4bfb,
    [0x94, 0x76, 0x09, 0x07, 0x98, 0xc5, 0xeb, 0xf3],
);
/// Launching URIs and screen timeout deferrals; the interface id is the
/// provider's.
pub const SHELL: Guid = Guid::new(
    0x1b33_9674,
    0x328d,
    0x4283,
    [0xa2, 0x00, 0x31, 0x71, 0xf1, 0x8d, 0x36, 0x39],
);
/// Screenshots and clips.
pub const CAPTURE_PROVIDER: Guid = Guid::new(
    0xa4f1_aee2,
    0x4bf1,
    0x4485,
    [0xb0, 0x08, 0xa7, 0xc2, 0x6d, 0x52, 0xac, 0x27],
);
/// As the title (2026) asks for it; it calls 0x28 (take a
/// screenshot) with the public API's arguments.
pub const CAPTURE_IID_2026: Guid = Guid::new(
    0x22e6_72d7,
    0xb4e3,
    0x406c,
    [0xbd, 0x50, 0x8f, 0x0d, 0x25, 0x23, 0x6f, 0x9e],
);

pub static HDR_OBJECT: Object = Object::new("hdr", &HDR_VTABLE);
pub static SHELL_OBJECT: Object = Object::new("shell", &SHELL_VTABLE);
pub static CAPTURE_OBJECT: Object = Object::new("capture", &CAPTURE_VTABLE);

pub const INTERFACES: &[Interface] = &[
    (HDR_PROVIDER, HDR_IID, &HDR_OBJECT),
    (SHELL, SHELL, &SHELL_OBJECT),
    (CAPTURE_PROVIDER, CAPTURE_IID_2026, &CAPTURE_OBJECT),
];

type This = *const Object;

/// `XDisplayHdrModeInfo`: the luminance the title's tonemapper aims for.
#[repr(C)]
struct HdrModeInfo {
    min_tone_map_luminance: f32,
    max_tone_map_luminance: f32,
    max_full_frame_tone_map_luminance: f32,
}

/// `XDisplayTryEnableHdrMode`: 1 (enabled) where the layer presents HDR
/// (`larp_gpu::hdr`: `LARP_HDR`, and in `auto` an output of the host in HDR
/// mode), with the luminance the title is to tonemap for; else 2
/// (disabled), and the title renders SDR. The title asks once, as its
/// device starts (title+0x5a38910 with a place for the info; at
/// title+0x2481ca0, enumerating display modes, without one), and with HDR
/// mode on it allows 10-bit and half-float pictures.
extern "system" fn try_enable_hdr(_: This, preference: u32, info: *mut c_void) -> u32 {
    if !larp_gpu::hdr::enable() {
        tracing::debug!(preference, "HDR mode: disabled (SDR presentation)");
        return 2;
    }
    let (min, max, full_frame) = larp_gpu::hdr::title_luminance();
    let info = info.cast::<HdrModeInfo>();
    if !info.is_null() {
        // SAFETY: the title passes room for the info, or null.
        unsafe {
            info.write_unaligned(HdrModeInfo {
                min_tone_map_luminance: min,
                max_tone_map_luminance: max,
                max_full_frame_tone_map_luminance: full_frame,
            });
        }
    }
    tracing::debug!(preference, min, max, full_frame, "HDR mode: enabled");
    1
}

/// Nothing launches URIs for the title: no store, browser or console app
/// exists here, and the console's are online services.
extern "system" fn launch_uri(_: This, _user: *const c_void, uri: *const c_char) -> HRESULT {
    tracing::debug!(uri = text(uri).unwrap_or_default(), "URI: not launched");
    NOT_SUPPORTED
}

/// A deferral keeps the host display on, as on the console, through a
/// power request; the handle is that request.
extern "system" fn acquire_deferral(_: This, out: *mut *mut c_void) -> HRESULT {
    use windows_sys::Win32::System::Power::{
        PowerCreateRequest, PowerRequestDisplayRequired, PowerSetRequest,
    };
    use windows_sys::Win32::System::Threading::{
        POWER_REQUEST_CONTEXT_SIMPLE_STRING, REASON_CONTEXT,
    };
    if out.is_null() {
        return super::xasync::E_INVALIDARG;
    }
    let mut reason: Vec<u16> = "Title display deferral\0".encode_utf16().collect();
    let mut context = REASON_CONTEXT {
        Flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING,
        ..Default::default()
    };
    context.Reason.SimpleReasonString = reason.as_mut_ptr();
    // SAFETY: a valid context; the string is copied by the call.
    let request = unsafe { PowerCreateRequest(&context) };
    if request as isize == -1 {
        return last_error();
    }
    // SAFETY: the request we just created.
    if unsafe { PowerSetRequest(request, PowerRequestDisplayRequired) } == 0 {
        let hr = last_error();
        // SAFETY: as above; not handed out.
        unsafe { windows_sys::Win32::Foundation::CloseHandle(request) };
        return hr;
    }
    put(out, request)
}

extern "system" fn close_deferral(_: This, handle: *mut c_void) {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Power::{PowerClearRequest, PowerRequestDisplayRequired};
    if !handle.is_null() {
        // SAFETY: a request from `acquire_deferral`.
        unsafe {
            PowerClearRequest(handle, PowerRequestDisplayRequired);
            CloseHandle(handle);
        }
    }
}

fn last_error() -> HRESULT {
    // SAFETY: no preconditions.
    let code = unsafe { windows_sys::Win32::Foundation::GetLastError() };
    (0x8007_0000 | (code & 0xffff)) as i32
}

/// `XAppCaptureTakeScreenshotResult`: the shot's local id, then the
/// formats it is kept in (`XAppCaptureScreenshotFormatFlag`). 252 bytes:
/// the title's one caller (0x14223C9B0, a callback 0x14223C950 registers)
/// has it at the top of its frame, 252 bytes below its saved registers.
#[repr(C)]
struct ScreenshotResult {
    local_id: [u8; 250],
    formats: u16,
}
const _: () = assert!(size_of::<ScreenshotResult>() == 252 && std::mem::offset_of!(ScreenshotResult, formats) == 250);

/// `XAppCaptureScreenshotFormatFlag::SDR`.
const SDR: u16 = 1;

/// `XAppCaptureTakeScreenshot(user, result)`, which photo mode's shutter
/// calls. The picture shown two presents from now is saved whole as
/// `photo_<date>_<time>_<ms>.png` (`larp_gpu::capture::photo`) in
/// [`photo_folder`]; the local id is the file's name and the format SDR,
/// as the picture is saved (an HDR10 screen's rolled off to SDR). The
/// title keeps only the result code: when this failed, it said it could
/// not save the photo. One is taken at a time: while an earlier one is
/// still to be saved this fails with [`PHOTO_BUSY`] and takes nothing.
/// Not the console's capture gallery: the title's own photo gallery does
/// not list these.
extern "system" fn take_screenshot(_: This, _user: *const c_void, result: *mut ScreenshotResult) -> HRESULT {
    if result.is_null() {
        return super::xasync::E_INVALIDARG;
    }
    let name = format!("photo_{}.png", local_stamp());
    let path = photo_folder().join(&name);
    if !larp_gpu::capture::photo(path.clone()) {
        tracing::warn!("screenshot: not taken, an earlier one is still being saved");
        return PHOTO_BUSY;
    }
    tracing::info!(path = %path.display(), "screenshot: taken, the picture two presents from now");
    let mut out = ScreenshotResult { local_id: [0; 250], formats: SDR };
    let id = &name.as_bytes()[..name.len().min(out.local_id.len() - 1)];
    out.local_id[..id.len()].copy_from_slice(id);
    // SAFETY: checked non-null; the title passes room for the result.
    unsafe { result.write_unaligned(out) };
    S_OK
}

/// A screenshot asked for while an earlier one is still to be saved
/// (`HRESULT_FROM_WIN32(ERROR_BUSY)`): the title says the photo was not
/// saved, as it is not.
const PHOTO_BUSY: HRESULT = 0x8007_00AA_u32 as i32;

/// Where screenshots go: `LARP_PHOTO_DIR`, else `screenshots` beside the
/// title's saves (`crate::runtime::Title::screenshots`).
fn photo_folder() -> std::path::PathBuf {
    match std::env::var_os("LARP_PHOTO_DIR").filter(|d| !d.is_empty()) {
        Some(dir) => std::path::PathBuf::from(dir),
        None => crate::runtime::title().screenshots(),
    }
}

/// The local time as `<date>_<time>_<milliseconds>`.
fn local_stamp() -> String {
    let mut t = windows_sys::Win32::Foundation::SYSTEMTIME::default();
    // SAFETY: a plain query into a structure of ours.
    unsafe { windows_sys::Win32::System::SystemInformation::GetLocalTime(&mut t) };
    format!(
        "{:04}{:02}{:02}_{:02}{:02}{:02}_{:03}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond, t.wMilliseconds
    )
}

static HDR_VTABLE: Methods<5> = Methods([
    missing::<0> as *const (),
    add_ref as *const (),
    add_ref as *const (),
    missing::<3> as *const (),
    try_enable_hdr as *const (), // 0x20
]);

static SHELL_VTABLE: Methods<6> = Methods([
    missing::<0> as *const (),
    add_ref as *const (),
    add_ref as *const (),
    launch_uri as *const (),       // 0x18
    acquire_deferral as *const (), // 0x20
    close_deferral as *const (),   // 0x28
]);

static CAPTURE_VTABLE: Methods<6> = Methods([
    missing::<0> as *const (),
    add_ref as *const (),
    add_ref as *const (),
    missing::<3> as *const (),    // 0x18 diagnostic screenshot
    missing::<4> as *const (),    // 0x20 diagnostic clip
    take_screenshot as *const (), // 0x28
]);
