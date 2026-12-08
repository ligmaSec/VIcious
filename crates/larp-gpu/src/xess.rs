//! Intel XeSS super resolution (XeSS-SR) in place of the title's FidelityFX
//! upscaler: the third answer of [`crate::dlss`], whose four entry points
//! pass a context made for XeSS here. Through the public API of Intel's XeSS
//! SDK 3.0.2 (`xess.h`, `xess_d3d12.h`); only its exports are called.
//!
//! The runtime is not fetched: Intel's `libxess.dll` from the official
//! `XeSS_SDK_3.0.2.zip`, copied unchanged with Intel's licence into `xess\`
//! beside the program (the folder of [`crate::xefg`]'s DLLs). It is loaded
//! from there by its full path, `LoadLibraryExW` searching only that folder
//! and System32. XeSS-SR runs on any card with Shader Model 6.4 (DP4a), so it
//! is offered wherever a context can be made on the host device
//! ([`prepare`]).
//!
//! A dispatch maps the title's FidelityFX inputs onto `xessD3D12Execute`
//! with DLSS's conventions (`crate::dlss`'s evaluation of the same
//! description): the jitter as it is (XeSS and FidelityFX both shear the
//! projection by `+2 Jx / width`, `-2 Jy / height`), the motion vectors'
//! scale as XeSS's velocity scale (1 where the title gives 0), the
//! pre-exposure divided out by XeSS's exposure multiplier, the context's
//! flags as XeSS's init flags ([`init_flags`]), the title's reset as a
//! history reset, and the title's render and output sizes as the input and
//! output sizes. XeSS's quality preset is the one whose range of input
//! sizes holds the render size ([`presets_for`], checked with the runtime's
//! own `xessGetOptimalInputResolution`). XeSS has no sharpening: the
//! layer's ([`crate::sharpen`]) runs on its picture as on DLSS's.
//!
//! An XeSS context is made and initialised for one output size, render
//! range and set of flags ([`Feature`]); a change makes another, and the
//! one before is destroyed when the last host list that recorded it has
//! run ([`crate::host::HostList::hold`]), as XeSS asks. The SDK is not
//! thread-safe: every call goes under one lock. A runtime that is missing,
//! refuses the adapter or fails to initialise is said once in the log and
//! on the F10 status line, and FSR answers in its place (`crate::dlss`).

use std::ffi::{CStr, c_char, c_void};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use windows::core::Interface;

use crate::object::This;

/// The runtime's DLL, by the SDK's own name.
pub(crate) const DLL: &str = "libxess.dll";

// xess.h (XeSS SDK 3.0.2).
const SUCCESS: i32 = 0;
const QUALITY_ULTRA_PERFORMANCE: u32 = 100;
const QUALITY_PERFORMANCE: u32 = 101;
const QUALITY_BALANCED: u32 = 102;
const QUALITY_QUALITY: u32 = 103;
const QUALITY_ULTRA_QUALITY: u32 = 104;
const QUALITY_AA: u32 = 106;
const INIT_HIGH_RES_MV: u32 = 1 << 0;
const INIT_INVERTED_DEPTH: u32 = 1 << 1;
const INIT_EXPOSURE_SCALE_TEXTURE: u32 = 1 << 2;
const INIT_LDR_INPUT_COLOR: u32 = 1 << 6;
const INIT_JITTERED_MV: u32 = 1 << 7;
const INIT_ENABLE_AUTOEXPOSURE: u32 = 1 << 8;
const LOG_WARNING: u32 = 2;

/// The SDK's results: below [`SUCCESS`] an error; above it a warning (an
/// old driver, a dump folder missing) with the call done.
fn succeeded(code: i32) -> bool {
    code >= SUCCESS
}

/// `xess_2d_t`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Size {
    x: u32,
    y: u32,
}

/// `xess_version_t`.
#[repr(C)]
#[derive(Default)]
struct Version {
    major: u16,
    minor: u16,
    patch: u16,
    reserved: u16,
}

/// `xess_d3d12_init_params_t`.
#[repr(C)]
struct InitParams {
    output: Size,
    quality: u32,
    flags: u32,
    creation_node_mask: u32,
    visible_node_mask: u32,
    temp_buffer_heap: *mut c_void,
    buffer_heap_offset: u64,
    temp_texture_heap: *mut c_void,
    texture_heap_offset: u64,
    pipeline_library: *mut c_void,
}

/// `xess_d3d12_execute_params_t`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct ExecuteParams {
    color: *mut c_void,
    velocity: *mut c_void,
    depth: *mut c_void,
    exposure_scale_texture: *mut c_void,
    responsive_mask: *mut c_void,
    output: *mut c_void,
    jitter: [f32; 2],
    exposure_scale: f32,
    reset_history: u32,
    input: Size,
    color_base: Size,
    velocity_base: Size,
    depth_base: Size,
    responsive_base: Size,
    reserved0: Size,
    output_base: Size,
    descriptor_heap: *mut c_void,
    descriptor_heap_offset: u32,
}

// Checked against the SDK 3.0.2 headers (clang-cl, x86_64-pc-windows-msvc,
// `XESS_PACK_B` = pack(8)).
const _: () = {
    assert!(size_of::<Size>() == 8);
    assert!(size_of::<Version>() == 8);
    assert!(size_of::<InitParams>() == 64);
    assert!(std::mem::offset_of!(InitParams, quality) == 8);
    assert!(std::mem::offset_of!(InitParams, flags) == 12);
    assert!(std::mem::offset_of!(InitParams, temp_buffer_heap) == 24);
    assert!(std::mem::offset_of!(InitParams, pipeline_library) == 56);
    assert!(size_of::<ExecuteParams>() == 136);
    assert!(std::mem::offset_of!(ExecuteParams, output) == 40);
    assert!(std::mem::offset_of!(ExecuteParams, jitter) == 48);
    assert!(std::mem::offset_of!(ExecuteParams, exposure_scale) == 56);
    assert!(std::mem::offset_of!(ExecuteParams, reset_history) == 60);
    assert!(std::mem::offset_of!(ExecuteParams, input) == 64);
    assert!(std::mem::offset_of!(ExecuteParams, color_base) == 72);
    assert!(std::mem::offset_of!(ExecuteParams, output_base) == 112);
    assert!(std::mem::offset_of!(ExecuteParams, descriptor_heap) == 120);
    assert!(std::mem::offset_of!(ExecuteParams, descriptor_heap_offset) == 128);
};

type Handle = *mut c_void;
type LogFn = unsafe extern "C" fn(*const c_char, u32);

/// The runtime's exports (`XESS_API`: the C convention, Win64's).
struct Api {
    _module: usize,
    version: Version,
    path: String,
    get_version: unsafe extern "C" fn(*mut Version) -> i32,
    create: unsafe extern "C" fn(*mut c_void, *mut Handle) -> i32,
    init: unsafe extern "C" fn(Handle, *const InitParams) -> i32,
    execute: unsafe extern "C" fn(Handle, *mut c_void, *const ExecuteParams) -> i32,
    destroy: unsafe extern "C" fn(Handle) -> i32,
    optimal_input: unsafe extern "C" fn(Handle, *const Size, u32, *mut Size, *mut Size, *mut Size) -> i32,
    set_velocity_scale: unsafe extern "C" fn(Handle, f32, f32) -> i32,
    set_exposure_multiplier: unsafe extern "C" fn(Handle, f32) -> i32,
    set_logging: unsafe extern "C" fn(Handle, u32, LogFn) -> i32,
    optimal_driver: unsafe extern "C" fn(Handle) -> i32,
}

// SAFETY: function pointers into a module loaded for the run; every call
// is made under [`LOCK`].
unsafe impl Send for Api {}
// SAFETY: as above.
unsafe impl Sync for Api {}

/// The runtime, at the first ask ([`prepare`]): loaded and a context made
/// on the host device, or why not.
static API: OnceLock<Result<Api, String>> = OnceLock::new();

/// XeSS-SR is not thread-safe (`xess_sr_developer_guide_english.md`,
/// "Thread safety"): every call into it goes under this.
static LOCK: Mutex<()> = Mutex::new(());

fn lock() -> MutexGuard<'static, ()> {
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Since the start: contexts made, destroyed and refused; since the last
/// report: executions, failures, dispatches with nothing recorded.
static CREATED: AtomicU64 = AtomicU64::new(0);
static DESTROYED: AtomicU64 = AtomicU64::new(0);
static REFUSED: AtomicU64 = AtomicU64::new(0);
static EXECUTED: AtomicU64 = AtomicU64::new(0);
static FAILED: AtomicU64 = AtomicU64::new(0);
static SKIPPED: AtomicU64 = AtomicU64::new(0);

/// Why the runtime's file is not in `dir`, with where to get it.
fn missing(dir: &Path) -> Result<(), String> {
    if dir.join(DLL).is_file() {
        return Ok(());
    }
    Err(format!(
        "no {DLL} in {}: copy it from the bin folder of Intel's XeSS_SDK_3.0.2.zip (github.com/intel/xess, \
         release v3.0.2) there unchanged, with its LICENSE.txt",
        dir.display()
    ))
}

/// Loads Intel's runtime from `dir`.
fn load(dir: &Path) -> Result<Api, String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::System::LibraryLoader::{
        GetProcAddress, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
    };
    missing(dir)?;
    let path = std::path::absolute(dir.join(DLL)).map_err(|e| e.to_string())?;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: a NUL-terminated full path; its own folder and System32 only.
    let module = unsafe {
        LoadLibraryExW(wide.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32)
    };
    if module.is_null() {
        return Err(format!("{} did not load ({})", path.display(), std::io::Error::last_os_error()));
    }
    // Kept for the run: contexts may live until the end.
    let find = |name: &CStr| {
        // SAFETY: a loaded module and a NUL-terminated name.
        unsafe { GetProcAddress(module, name.as_ptr().cast()) }
            .map(|f| f as *const c_void)
            .ok_or_else(|| format!("{DLL} has no {} export", name.to_string_lossy()))
    };
    // SAFETY: the SDK's exports, with the signatures of its headers.
    let mut api = unsafe {
        use std::mem::transmute as t;
        Api {
            _module: module as usize,
            version: Version::default(),
            path: path.display().to_string(),
            get_version: t(find(c"xessGetVersion")?),
            create: t(find(c"xessD3D12CreateContext")?),
            init: t(find(c"xessD3D12Init")?),
            execute: t(find(c"xessD3D12Execute")?),
            destroy: t(find(c"xessDestroyContext")?),
            optimal_input: t(find(c"xessGetOptimalInputResolution")?),
            set_velocity_scale: t(find(c"xessSetVelocityScale")?),
            set_exposure_multiplier: t(find(c"xessSetExposureMultiplier")?),
            set_logging: t(find(c"xessSetLoggingCallback")?),
            optimal_driver: t(find(c"xessIsOptimalDriver")?),
        }
    };
    let mut version = Version::default();
    // SAFETY: the export and a writable version.
    let code = unsafe { (api.get_version)(&mut version) };
    if !succeeded(code) {
        return Err(format!("xessGetVersion failed ({code})"));
    }
    api.version = version;
    Ok(api)
}

/// The SDK's log lines (warnings and errors).
unsafe extern "C" fn log(message: *const c_char, level: u32) {
    if message.is_null() {
        return;
    }
    // SAFETY: the SDK passes a NUL-terminated message, valid for the call.
    let text = unsafe { CStr::from_ptr(message) }.to_string_lossy();
    if level >= 3 {
        tracing::warn!(text = %text.trim_end(), "XeSS upscaler: SDK");
    } else {
        tracing::info!(text = %text.trim_end(), "XeSS upscaler: SDK");
    }
}

/// What an SDK result means, for the log and the status line.
fn result_name(code: i32) -> &'static str {
    match code {
        SUCCESS => "success",
        1 => "a dump folder is missing",
        2 => "an old driver",
        -1 => "the adapter is not supported (XeSS needs Shader Model 6.4)",
        -2 => "the driver is not supported",
        -3 => "not initialised",
        -4 => "an invalid argument",
        -5 => "out of video memory",
        -6 => "a device call failed",
        -7 => "not implemented",
        -8 => "an invalid context",
        -9 => "still in progress",
        -10 => "not supported in this configuration",
        -11 => "a library could not be loaded",
        -12 => "calls in the wrong order",
        _ => "an unknown failure",
    }
}

fn describe(call: &str, code: i32) -> String {
    format!("{call} returned {code} ({})", result_name(code))
}

/// A context of the runtime's, destroyed with this.
struct Handled(Handle);

impl Drop for Handled {
    fn drop(&mut self) {
        let Some(Ok(api)) = API.get() else { return };
        let _held = lock();
        // SAFETY: a context of the runtime's, used by nothing still to run.
        let code = unsafe { (api.destroy)(self.0) };
        if !succeeded(code) {
            tracing::warn!(code, "XeSS upscaler: a context could not be destroyed");
        }
        DESTROYED.fetch_add(1, Relaxed);
    }
}

/// A context made on the host device, not initialised.
fn create_context(api: &Api) -> Result<Handled, String> {
    let host = crate::host::host().ok_or("no host D3D12 device")?;
    let mut handle = std::ptr::null_mut();
    let _held = lock();
    // SAFETY: the export, the live host device and an out pointer.
    let code = unsafe { (api.create)(host.device.as_raw(), &mut handle) };
    if !succeeded(code) || handle.is_null() {
        REFUSED.fetch_add(1, Relaxed);
        return Err(describe("xessD3D12CreateContext", code));
    }
    CREATED.fetch_add(1, Relaxed);
    let made = Handled(handle);
    // SAFETY: a live context and a callback that lives for the run.
    unsafe { (api.set_logging)(handle, LOG_WARNING, log) };
    Ok(made)
}

/// Loads the runtime and makes a context on the host device, before the
/// title runs; the context is destroyed again. Ok: the line to print; Err:
/// why XeSS is not used.
pub fn prepare() -> Result<String, String> {
    let _zone = larp_tracy::zone!("upscaler: XeSS prepare");
    let api = API.get_or_init(|| load(&crate::xefg::folder()?)).as_ref().map_err(Clone::clone)?;
    let probe = create_context(api)?;
    let driver = {
        let _held = lock();
        // SAFETY: a live context.
        unsafe { (api.optimal_driver)(probe.0) }
    };
    drop(probe);
    let v = &api.version;
    Ok(format!(
        "{} {}.{}.{}{}",
        api.path,
        v.major,
        v.minor,
        v.patch,
        if driver == SUCCESS { String::new() } else { format!(" ({})", result_name(driver)) }
    ))
}

/// XeSS can answer: [`prepare`] loaded the runtime and made a context.
pub fn ready() -> bool {
    API.get().is_some_and(Result::is_ok)
}

/// The runtime's version, once loaded.
pub fn version() -> Option<String> {
    match API.get() {
        Some(Ok(api)) => Some(format!("{}.{}.{}", api.version.major, api.version.minor, api.version.patch)),
        _ => None,
    }
}

/// The quality presets in the order they are tried for a render size of
/// `ratio` of the output's (output over render): native anti-aliasing at
/// 1:1, else the presets whose range of input sizes reaches down to it
/// (XeSS 1.3+: up to 1.5, 1.7, 2.0, 2.3 and 3.0 times smaller), the
/// nearest first, then the rest from the smallest input up.
fn presets_for(ratio: f32) -> Vec<u32> {
    const RANGES: [(u32, f32); 5] = [
        (QUALITY_ULTRA_QUALITY, 1.5),
        (QUALITY_QUALITY, 1.7),
        (QUALITY_BALANCED, 2.0),
        (QUALITY_PERFORMANCE, 2.3),
        (QUALITY_ULTRA_PERFORMANCE, 3.0),
    ];
    // A size on the title's grid lies a little to either side of its mode.
    const SLACK: f32 = 0.01;
    let mut order = Vec::with_capacity(6);
    if ratio <= 1.0 + SLACK {
        order.push(QUALITY_AA);
    }
    order.extend(RANGES.iter().filter(|r| r.1 + SLACK >= ratio).map(|r| r.0));
    order.extend(RANGES.iter().rev().filter(|r| r.1 + SLACK < ratio).map(|r| r.0));
    if !order.contains(&QUALITY_AA) {
        order.push(QUALITY_AA);
    }
    order
}

fn preset_name(quality: u32) -> &'static str {
    match quality {
        QUALITY_ULTRA_PERFORMANCE => "ultra performance",
        QUALITY_PERFORMANCE => "performance",
        QUALITY_BALANCED => "balanced",
        QUALITY_QUALITY => "quality",
        QUALITY_ULTRA_QUALITY => "ultra quality",
        105 => "ultra quality plus",
        QUALITY_AA => "native anti-aliasing",
        _ => "unknown",
    }
}

/// XeSS's init flags for a FidelityFX context's `ffx_flags`
/// (`FFX_UPSCALE_ENABLE_*`), as DLSS takes them (`crate::dlss`
/// `make_feature`): HDR colour unless the title says HDR, motion vectors
/// at the output size, jittered, inverted depth; the exposure found by XeSS
/// (`auto_exposure`) or read from the title's 1x1 texture
/// (`exposure_texture`), neither for LDR colour, which XeSS asks to be
/// given an exposure of 1.
fn init_flags(ffx_flags: u32, auto_exposure: bool, exposure_texture: bool) -> u32 {
    use crate::dlss::{FFX_DEPTH_INVERTED, FFX_DISPLAY_RESOLUTION_MV, FFX_HDR, FFX_MV_JITTERED};
    let hdr = ffx_flags & FFX_HDR != 0;
    let mut flags = 0;
    if !hdr {
        flags |= INIT_LDR_INPUT_COLOR;
    }
    if ffx_flags & FFX_DISPLAY_RESOLUTION_MV != 0 {
        flags |= INIT_HIGH_RES_MV;
    }
    if ffx_flags & FFX_MV_JITTERED != 0 {
        flags |= INIT_JITTERED_MV;
    }
    if ffx_flags & FFX_DEPTH_INVERTED != 0 {
        flags |= INIT_INVERTED_DEPTH;
    }
    if hdr && auto_exposure {
        flags |= INIT_ENABLE_AUTOEXPOSURE;
    } else if hdr && exposure_texture {
        flags |= INIT_EXPOSURE_SCALE_TEXTURE;
    }
    flags
}

/// The title's dispatch, as [`crate::dlss`] reads it from the FidelityFX
/// description (`ffxDispatchDescUpscale`).
pub(crate) struct Inputs {
    pub(crate) color: This,
    pub(crate) depth: This,
    pub(crate) vectors: This,
    pub(crate) exposure: This,
    pub(crate) output: This,
    pub(crate) jitter: [f32; 2],
    pub(crate) vectors_scale: [f32; 2],
    pub(crate) render: [u32; 2],
    pub(crate) upscale: [u32; 2],
    pub(crate) pre_exposure: f32,
    pub(crate) reset: bool,
    pub(crate) planes: [f32; 2],
    pub(crate) fov: f32,
}

/// What a feature is made for: the output size, the flags, and the range of
/// render sizes its preset takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Made {
    output: [u32; 2],
    flags: u32,
    quality: u32,
    least: [u32; 2],
    most: [u32; 2],
}

impl Made {
    fn takes(&self, render: [u32; 2]) -> bool {
        (0..2).all(|i| (self.least[i]..=self.most[i]).contains(&render[i]))
    }
}

/// An initialised XeSS context. Destroyed when the last share goes: the
/// title's context's, and each host list's that recorded it, let go once
/// the list has run.
struct Feature {
    handle: Handled,
    made: Made,
    /// The velocity scale and exposure multiplier last set (bits), so each
    /// is set again only when the title changes it.
    set: Mutex<Option<[u32; 3]>>,
}

// SAFETY: a runtime context used only under [`LOCK`].
unsafe impl Send for Feature {}
// SAFETY: as above.
unsafe impl Sync for Feature {}

/// Makes and initialises a context for an output of `output`, render sizes
/// up to `render` and `flags`: the first preset ([`presets_for`]) whose
/// range of input sizes (the runtime's own answer) holds `render`.
fn make_feature(api: &Api, render: [u32; 2], output: [u32; 2], flags: u32) -> Result<Feature, String> {
    let _zone = larp_tracy::zone!("upscaler: make the XeSS context");
    let handle = create_context(api)?;
    let out = Size { x: output[0], y: output[1] };
    let ratio = output[0] as f32 / render[0].max(1) as f32;
    let mut chosen = None;
    {
        let _held = lock();
        for quality in presets_for(ratio) {
            let (mut optimal, mut least, mut most) = (Size::default(), Size::default(), Size::default());
            // SAFETY: a live context and writable sizes.
            let code = unsafe { (api.optimal_input)(handle.0, &out, quality, &mut optimal, &mut least, &mut most) };
            if !succeeded(code) {
                continue;
            }
            let made = Made { output, flags, quality, least: [least.x, least.y], most: [most.x, most.y] };
            if made.takes(render) {
                chosen = Some(made);
                break;
            }
            chosen.get_or_insert(made);
        }
    }
    let Some(made) = chosen else { return Err("xessGetOptimalInputResolution gave no preset".to_owned()) };
    if !made.takes(render) {
        tracing::warn!(
            render = format_args!("{}x{}", render[0], render[1]),
            output = format_args!("{}x{}", output[0], output[1]),
            least = format_args!("{}x{}", made.least[0], made.least[1]),
            most = format_args!("{}x{}", made.most[0], made.most[1]),
            "XeSS upscaler: no preset's input range holds the render size; the nearest is tried"
        );
    }
    let params = InitParams {
        output: out,
        quality: made.quality,
        flags,
        creation_node_mask: 1,
        visible_node_mask: 1,
        temp_buffer_heap: std::ptr::null_mut(),
        buffer_heap_offset: 0,
        temp_texture_heap: std::ptr::null_mut(),
        texture_heap_offset: 0,
        pipeline_library: std::ptr::null_mut(),
    };
    let code = {
        let _held = lock();
        // Init compiles XeSS's kernels and blocks: the watchdog is fed.
        let _fed = crate::pipeline::Feeding::new();
        // SAFETY: a live, new context and parameters of the header's layout.
        unsafe { (api.init)(handle.0, &params) }
    };
    if !succeeded(code) {
        REFUSED.fetch_add(1, Relaxed);
        return Err(describe("xessD3D12Init", code));
    }
    tracing::info!(
        render = format_args!("{}x{}", render[0], render[1]),
        output = format_args!("{}x{}", output[0], output[1]),
        preset = preset_name(made.quality),
        least = format_args!("{}x{}", made.least[0], made.least[1]),
        most = format_args!("{}x{}", made.most[0], made.most[1]),
        flags = format_args!("{flags:#x}"),
        "XeSS upscaler: context made"
    );
    Ok(Feature { handle, made, set: Mutex::new(None) })
}

/// The XeSS side of a FidelityFX context the title made.
pub(crate) struct Context {
    feature: Mutex<Option<Arc<Feature>>>,
    /// What the last feature that could not be made was asked for: not
    /// tried again as long as the title asks the same.
    refused: Mutex<Option<([u32; 2], [u32; 2], u32)>>,
}

/// The exposure the title's context and a dispatch ask: XeSS finds it
/// (the context's flag, or no texture given, as DLSS), else the texture.
fn exposure_kind(ffx_flags: u32, texture: bool) -> (bool, bool) {
    let auto = ffx_flags & crate::dlss::FFX_AUTO_EXPOSURE != 0 || !texture;
    (auto, !auto && texture)
}

/// A context for the title's `ffx_flags`, its largest render and output
/// sizes: a feature is made at once, so that a runtime that refuses is
/// known before the title dispatches. Err: why, and the title's context is
/// then made for another upscaler.
pub(crate) fn create(ffx_flags: u32, max_render: [u32; 2], max_upscale: [u32; 2]) -> Result<Context, String> {
    let Some(Ok(api)) = API.get() else { return Err("the runtime is not loaded".to_owned()) };
    // The title gives an exposure texture unless it asks for auto exposure.
    let (auto, texture) = exposure_kind(ffx_flags, ffx_flags & crate::dlss::FFX_AUTO_EXPOSURE == 0);
    let feature = make_feature(api, max_render, max_upscale, init_flags(ffx_flags, auto, texture))?;
    Ok(Context { feature: Mutex::new(Some(Arc::new(feature))), refused: Mutex::new(None) })
}

/// A call failed at a dispatch: said once, counted, and XeSS is given up
/// for the run, so that the title's next frame reset, which the layer then
/// asks for, makes its context for FSR ([`crate::dlss`]).
fn once_failed(what: &str) {
    FAILED.fetch_add(1, Relaxed);
    static SAID: AtomicBool = AtomicBool::new(false);
    if !SAID.swap(true, Relaxed) {
        tracing::error!(
            what,
            "XeSS upscaler: a call failed; the title's upscaled picture is not written, and FSR takes XeSS's place at \
             the title's next frame reset (said once; counted)"
        );
    }
    crate::dlss::missing(crate::dlss::XESS, what);
}

/// The execution's parameters for the title's dispatch on host resources.
fn execute_params(
    inputs: &Inputs,
    color: *mut c_void,
    depth: *mut c_void,
    vectors: *mut c_void,
    exposure: Option<*mut c_void>,
    output: *mut c_void,
) -> ExecuteParams {
    ExecuteParams {
        color,
        velocity: vectors,
        depth,
        exposure_scale_texture: exposure.unwrap_or(std::ptr::null_mut()),
        responsive_mask: std::ptr::null_mut(),
        output,
        // FidelityFX's convention is XeSS's (module comment): as it is.
        jitter: inputs.jitter,
        exposure_scale: 1.0,
        reset_history: u32::from(inputs.reset),
        input: Size { x: inputs.render[0], y: inputs.render[1] },
        color_base: Size::default(),
        velocity_base: Size::default(),
        depth_base: Size::default(),
        responsive_base: Size::default(),
        reserved0: Size::default(),
        output_base: Size::default(),
        descriptor_heap: std::ptr::null_mut(),
        descriptor_heap_offset: 0,
    }
}

/// The velocity scale and exposure multiplier for a dispatch: the motion
/// vectors' scale (1 where the title gives 0, as DLSS) and the inverse of
/// the pre-exposure (1 where it is 0 or not finite), which XeSS applies on
/// top of the exposure (`xessSetExposureMultiplier`).
fn scales(inputs: &Inputs) -> [f32; 3] {
    let one = |v: f32| if v == 0.0 || !v.is_finite() { 1.0 } else { v };
    [one(inputs.vectors_scale[0]), one(inputs.vectors_scale[1]), 1.0 / one(inputs.pre_exposure)]
}

/// `ffxDispatch` on an XeSS context: `xessD3D12Execute` recorded into the
/// title's host list where the dispatch stands, then the layer's
/// sharpening.
pub(crate) fn dispatch(ctx: &Context, ffx_flags: u32, max_render: [u32; 2], inputs: &Inputs, title_list: This) -> u32 {
    let _zone = larp_tracy::zone!("upscaler: XeSS execute");
    let Some(Ok(api)) = API.get() else { return crate::dlss::FFX_ERROR };
    let mut code = crate::dlss::FFX_ERROR;
    let mut ran = false;
    crate::list::with_state(title_list, |list, state| {
        ran = true;
        let found = (
            crate::dlss::input_resource(list, inputs.color),
            crate::dlss::input_resource(list, inputs.depth),
            crate::dlss::input_resource(list, inputs.vectors),
            crate::dlss::output_resource(list, inputs.output),
        );
        let (Some(color), Some(depth), Some(vectors), Some(out)) = found else {
            SKIPPED.fetch_add(1, Relaxed);
            static SAID: AtomicBool = AtomicBool::new(false);
            if !SAID.swap(true, Relaxed) {
                tracing::warn!(
                    colour = found.0.is_some(),
                    depth = found.1.is_some(),
                    motion_vectors = found.2.is_some(),
                    output = found.3.is_some(),
                    "XeSS upscaler: a dispatch recorded nothing; a resource the title named has no host copy (false), \
                     and the output keeps what it had (said once; counted)"
                );
            }
            return;
        };
        let exposure = crate::dlss::input_resource(list, inputs.exposure);
        let (auto, texture) = exposure_kind(ffx_flags, exposure.is_some());
        let flags = init_flags(ffx_flags, auto, texture);
        let wanted_render = [max_render[0].max(inputs.render[0]), max_render[1].max(inputs.render[1])];
        let (feature, old) = {
            let mut slot = ctx.feature.lock().unwrap_or_else(|e| e.into_inner());
            let fits = slot
                .as_ref()
                .is_some_and(|f| f.made.output == inputs.upscale && f.made.flags == flags && f.made.takes(inputs.render));
            let asked = (wanted_render, inputs.upscale, flags);
            let mut refused = ctx.refused.lock().unwrap_or_else(|e| e.into_inner());
            if fits {
                (slot.clone(), None)
            } else if *refused == Some(asked) {
                (None, slot.take())
            } else {
                // A new context: the one before stays with the lists that
                // recorded it until they have run.
                let made = match make_feature(api, inputs.render, inputs.upscale, flags) {
                    Ok(f) => Some(Arc::new(f)),
                    Err(why) => {
                        once_failed(&why);
                        None
                    }
                };
                *refused = made.is_none().then_some(asked);
                let old = std::mem::replace(&mut *slot, made.clone());
                (made, old)
            }
        };
        drop(old);
        let Some(feature) = feature else { return };
        let params = execute_params(
            inputs,
            color.as_raw(),
            depth.as_raw(),
            vectors.as_raw(),
            texture.then(|| exposure.as_ref().map(|e| e.as_raw())).flatten(),
            out.as_raw(),
        );
        let [sx, sy, multiplier] = scales(inputs);
        let result = {
            let _held = lock();
            let mut set = feature.set.lock().unwrap_or_else(|e| e.into_inner());
            let now = [sx.to_bits(), sy.to_bits(), multiplier.to_bits()];
            if *set != Some(now) {
                // SAFETY: a live, initialised context.
                unsafe {
                    (api.set_velocity_scale)(feature.handle.0, sx, sy);
                    (api.set_exposure_multiplier)(feature.handle.0, multiplier);
                }
                *set = Some(now);
            }
            // SAFETY: a live context, an open host list and live host
            // resources in the states XeSS asks (inputs non-pixel shader
            // resources, the output unordered access: `crate::dlss`).
            unsafe { (api.execute)(feature.handle.0, list.list.as_raw(), &params) }
        };
        // XeSS left its own heaps, root signature and pipeline on the list.
        state.after_foreign(list);
        // The list's run needs the context: destroyed only after it.
        list.hold(Box::new(feature));
        if !succeeded(result) {
            once_failed(&describe("xessD3D12Execute", result));
            return;
        }
        EXECUTED.fetch_add(1, Relaxed);
        code = crate::dlss::FFX_OK;
        crate::sharpen::record(list, state, out.as_raw(), ffx_flags & crate::dlss::FFX_HDR != 0);
        // The frame's depth, motion vectors and camera, for the frame
        // generated at its present.
        crate::dlssfg::dispatched(
            list,
            title_list,
            &crate::dlssfg::Dispatched {
                depth: inputs.depth,
                vectors: inputs.vectors,
                render: inputs.render,
                upscale: inputs.upscale,
                vectors_scale: inputs.vectors_scale,
                jitter: inputs.jitter,
                reset: inputs.reset,
                planes: inputs.planes,
                fov: inputs.fov,
                depth_inverted: ffx_flags & crate::dlss::FFX_DEPTH_INVERTED != 0,
                vectors_jittered: ffx_flags & crate::dlss::FFX_MV_JITTERED != 0,
                vectors_at_output: ffx_flags & crate::dlss::FFX_DISPLAY_RESOLUTION_MV != 0,
            },
        );
    });
    if !ran {
        SKIPPED.fetch_add(1, Relaxed);
    }
    code
}

/// The XeSS part of the upscaler's report line (diagnostics builds).
#[cfg(feature = "diagnostics")]
pub(crate) fn report(frames: f64) -> String {
    let per = |v: &AtomicU64| v.swap(0, Relaxed) as f64 / frames;
    format!(
        "XeSS {:.2} executed, {:.2} failed, {:.2} with nothing recorded; since the start {} contexts made, {} \
         destroyed, {} refused",
        per(&EXECUTED),
        per(&FAILED),
        per(&SKIPPED),
        CREATED.load(Relaxed),
        DESTROYED.load(Relaxed),
        REFUSED.load(Relaxed),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dlss::{FFX_AUTO_EXPOSURE, FFX_DEPTH_INVERTED, FFX_DISPLAY_RESOLUTION_MV, FFX_HDR, FFX_MV_JITTERED};

    #[test]
    fn constants_match_the_sdk_3_0_2_headers() {
        assert_eq!(
            [QUALITY_ULTRA_PERFORMANCE, QUALITY_PERFORMANCE, QUALITY_BALANCED, QUALITY_QUALITY, QUALITY_ULTRA_QUALITY, QUALITY_AA],
            [100, 101, 102, 103, 104, 106]
        );
        assert_eq!(
            [INIT_HIGH_RES_MV, INIT_INVERTED_DEPTH, INIT_EXPOSURE_SCALE_TEXTURE, INIT_LDR_INPUT_COLOR, INIT_JITTERED_MV, INIT_ENABLE_AUTOEXPOSURE],
            [1, 2, 4, 64, 128, 256]
        );
        assert_eq!(size_of::<ExecuteParams>(), 136);
        assert_eq!(size_of::<InitParams>(), 64);
        assert!(succeeded(2), "an old driver is a warning, the call done");
        assert!(!succeeded(-1));
    }

    #[test]
    fn the_title_flags_map_as_dlss_takes_them() {
        assert_eq!(init_flags(0, true, false), INIT_LDR_INPUT_COLOR, "LDR colour: no auto exposure");
        assert_eq!(init_flags(FFX_HDR, true, false), INIT_ENABLE_AUTOEXPOSURE);
        assert_eq!(init_flags(FFX_HDR, false, true), INIT_EXPOSURE_SCALE_TEXTURE);
        assert_eq!(
            init_flags(FFX_HDR | FFX_DISPLAY_RESOLUTION_MV | FFX_MV_JITTERED | FFX_DEPTH_INVERTED, true, false),
            INIT_HIGH_RES_MV | INIT_JITTERED_MV | INIT_INVERTED_DEPTH | INIT_ENABLE_AUTOEXPOSURE
        );
        // The exposure: XeSS's own with the context's flag or no texture.
        assert_eq!(exposure_kind(FFX_AUTO_EXPOSURE, true), (true, false));
        assert_eq!(exposure_kind(0, false), (true, false));
        assert_eq!(exposure_kind(0, true), (false, true));
    }

    fn inputs(jitter: [f32; 2], scale: [f32; 2], pre_exposure: f32, reset: bool) -> Inputs {
        let none = std::ptr::null_mut();
        Inputs {
            color: none,
            depth: none,
            vectors: none,
            exposure: none,
            output: none,
            jitter,
            vectors_scale: scale,
            render: [1280, 720],
            upscale: [2560, 1440],
            pre_exposure,
            reset,
            planes: [0.1, 1000.0],
            fov: 1.0,
        }
    }

    #[test]
    fn jitter_reset_and_sizes_pass_as_the_title_gives_them() {
        let i = inputs([-0.25, 0.375], [1280.0, -720.0], 2.0, true);
        let (c, d, v, o) = (1usize as *mut c_void, 2usize as *mut c_void, 3usize as *mut c_void, 4usize as *mut c_void);
        let p = execute_params(&i, c, d, v, None, o);
        assert_eq!(p.jitter, [-0.25, 0.375], "jitter not negated: FidelityFX's sign is XeSS's, as DLSS takes it");
        assert_eq!(p.reset_history, 1);
        assert_eq!((p.input.x, p.input.y), (1280, 720));
        assert_eq!((p.color, p.depth, p.velocity, p.output), (c, d, v, o));
        assert!(p.exposure_scale_texture.is_null());
        assert_eq!(p.exposure_scale, 1.0);
        assert_eq!(execute_params(&inputs([0.0; 2], [0.0; 2], 0.0, false), c, d, v, None, o).reset_history, 0);
    }

    #[test]
    fn motion_scale_and_pre_exposure_map_as_dlss_takes_them() {
        assert_eq!(scales(&inputs([0.0; 2], [1280.0, -720.0], 2.0, false)), [1280.0, -720.0, 0.5]);
        assert_eq!(scales(&inputs([0.0; 2], [0.0, 0.0], 0.0, false)), [1.0, 1.0, 1.0], "0 is 1, as DLSS");
        assert_eq!(scales(&inputs([0.0; 2], [1.0, 1.0], f32::NAN, false))[2], 1.0);
    }

    #[test]
    fn the_preset_tried_first_takes_the_render_size() {
        // The settings' modes at their ratios, a little off for the grid.
        assert_eq!(presets_for(1.0)[0], QUALITY_AA);
        assert_eq!(presets_for(1.5)[0], QUALITY_ULTRA_QUALITY);
        assert_eq!(presets_for(1.73)[0], QUALITY_BALANCED);
        assert_eq!(presets_for(2.0)[0], QUALITY_BALANCED);
        assert_eq!(presets_for(2.2)[0], QUALITY_PERFORMANCE);
        assert_eq!(presets_for(3.0)[0], QUALITY_ULTRA_PERFORMANCE);
        // Past every range: the widest first.
        assert_eq!(presets_for(3.07)[0], QUALITY_ULTRA_PERFORMANCE);
        for r in [1.0, 1.5, 2.0, 3.07] {
            let mut all = presets_for(r);
            all.sort();
            assert_eq!(all, [100, 101, 102, 103, 104, 106], "every preset once at {r}");
        }
        let made = Made { output: [2560, 1440], flags: 0, quality: QUALITY_BALANCED, least: [1280, 720], most: [2560, 1440] };
        assert!(made.takes([1280, 720]));
        assert!(!made.takes([1264, 720]));
    }

    /// On the system's first D3D12 adapter, with the runtime from
    /// `LARP_XESS_TEST_DIR`: a context is made, its preset's input range
    /// asked, it is initialised for 1280x720 to 2560x1440 as the title's
    /// HDR context, and one execution on blank textures runs to its end.
    #[test]
    #[ignore = "needs libxess.dll from Intel's XeSS SDK 3.0.2 in LARP_XESS_TEST_DIR and a D3D12 adapter"]
    fn the_sdk_upscales_on_the_adapter() {
        use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
        use windows::Win32::Graphics::Direct3D12::*;
        use windows::Win32::Graphics::Dxgi::Common::*;
        let dir = std::path::PathBuf::from(std::env::var_os("LARP_XESS_TEST_DIR").expect("LARP_XESS_TEST_DIR"));
        let api = load(&dir).unwrap_or_else(|why| panic!("{why}"));
        eprintln!("libxess {}.{}.{}", api.version.major, api.version.minor, api.version.patch);
        let mut device: Option<ID3D12Device> = None;
        // SAFETY: plain device creation.
        unsafe { D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut device) }.expect("a D3D12 device");
        let device = device.unwrap();
        {
            use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory4};
            // SAFETY: plain factory creation and a query by the device's LUID.
            let adapter: Option<IDXGIAdapter1> = unsafe {
                CreateDXGIFactory1::<IDXGIFactory4>().ok().and_then(|f| f.EnumAdapterByLuid(device.GetAdapterLuid()).ok())
            };
            // SAFETY: a live adapter.
            if let Some(desc) = adapter.and_then(|a| unsafe { a.GetDesc1() }.ok()) {
                let len = desc.Description.iter().position(|&c| c == 0).unwrap_or(desc.Description.len());
                eprintln!("adapter: {} ({:04x}:{:04x})", String::from_utf16_lossy(&desc.Description[..len]), desc.VendorId, desc.DeviceId);
            }
        }
        let mut handle = std::ptr::null_mut();
        // SAFETY: the export on a live device.
        let code = unsafe { (api.create)(device.as_raw(), &mut handle) };
        eprintln!("xessD3D12CreateContext: {code} ({})", result_name(code));
        assert!(succeeded(code) && !handle.is_null(), "XeSS refused the adapter");
        // SAFETY: a live context; the callback lives for the run.
        unsafe { (api.set_logging)(handle, LOG_WARNING, log) };
        // SAFETY: a live context.
        eprintln!("xessIsOptimalDriver: {}", unsafe { (api.optimal_driver)(handle) });
        let (render, output) = ([1280u32, 720u32], [2560u32, 1440u32]);
        let out = Size { x: output[0], y: output[1] };
        let quality = presets_for(2.0)[0];
        let (mut optimal, mut least, mut most) = (Size::default(), Size::default(), Size::default());
        // SAFETY: a live context and writable sizes.
        let code = unsafe { (api.optimal_input)(handle, &out, quality, &mut optimal, &mut least, &mut most) };
        eprintln!("xessGetOptimalInputResolution({}): {code}, optimal {optimal:?}, least {least:?}, most {most:?}", preset_name(quality));
        assert!(succeeded(code));
        let flags = init_flags(crate::dlss::FFX_HDR | crate::dlss::FFX_DEPTH_INVERTED, true, false);
        let params = InitParams {
            output: out,
            quality,
            flags,
            creation_node_mask: 1,
            visible_node_mask: 1,
            temp_buffer_heap: std::ptr::null_mut(),
            buffer_heap_offset: 0,
            temp_texture_heap: std::ptr::null_mut(),
            texture_heap_offset: 0,
            pipeline_library: std::ptr::null_mut(),
        };
        let started = std::time::Instant::now();
        // SAFETY: a live context and parameters of the header's layout.
        let code = unsafe { (api.init)(handle, &params) };
        eprintln!("xessD3D12Init: {code} ({}) in {:?}", result_name(code), started.elapsed());
        assert!(succeeded(code), "XeSS did not initialise");
        let texture = |size: [u32; 2], format, flags, state| {
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Width: u64::from(size[0]),
                Height: size[1],
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Flags: flags,
                ..Default::default()
            };
            let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
            let mut made: Option<ID3D12Resource> = None;
            // SAFETY: plain creation of a texture.
            unsafe { device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, state, None, &mut made) }
                .expect("a texture");
            made.unwrap()
        };
        let read = D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE;
        let color = texture(render, DXGI_FORMAT_R16G16B16A16_FLOAT, D3D12_RESOURCE_FLAG_NONE, read);
        let vectors = texture(render, DXGI_FORMAT_R16G16_FLOAT, D3D12_RESOURCE_FLAG_NONE, read);
        let depth = texture(render, DXGI_FORMAT_R32_FLOAT, D3D12_RESOURCE_FLAG_NONE, read);
        let target = texture(
            output,
            DXGI_FORMAT_R16G16B16A16_FLOAT,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        );
        // SAFETY: plain creation of a queue, an allocator, a list and a fence.
        let (queue, allocator, fence): (ID3D12CommandQueue, ID3D12CommandAllocator, ID3D12Fence) = unsafe {
            (
                device
                    .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() })
                    .unwrap(),
                device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap(),
                device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap(),
            )
        };
        // SAFETY: as above.
        let list: ID3D12GraphicsCommandList =
            unsafe { device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None) }.unwrap();
        let mut i = inputs([0.25, -0.25], [1.0, 1.0], 1.0, true);
        i.render = render;
        i.upscale = output;
        let exec = execute_params(&i, color.as_raw(), depth.as_raw(), vectors.as_raw(), None, target.as_raw());
        // SAFETY: a live, initialised context, an open list and live
        // textures in the states XeSS asks.
        let code = unsafe { (api.execute)(handle, list.as_raw(), &exec) };
        eprintln!("xessD3D12Execute: {code} ({})", result_name(code));
        assert!(succeeded(code));
        // SAFETY: the list recorded above, its queue and fence.
        unsafe {
            list.Close().unwrap();
            queue.ExecuteCommandLists(&[Some(list.cast().unwrap())]);
            queue.Signal(&fence, 1).unwrap();
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        // SAFETY: a live fence.
        while unsafe { fence.GetCompletedValue() } < 1 {
            assert!(std::time::Instant::now() < deadline, "the execution did not finish");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        // SAFETY: a live device.
        let removed = unsafe { device.GetDeviceRemovedReason() };
        eprintln!("executed; device removed reason: {removed:?}");
        assert!(removed.is_ok());
        // SAFETY: the context, nothing of it still to run.
        unsafe { (api.destroy)(handle) };
    }
}
