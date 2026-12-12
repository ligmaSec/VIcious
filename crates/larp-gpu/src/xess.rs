//! Intel XeSS super resolution (XeSS-SR) in place of the title's FidelityFX
//! upscaler: the third answer of [`crate::dlss`], whose four entry points
//! pass a context made for XeSS here. Through the public API of Intel's XeSS
//! SDK 3.0.2 (`xess.h`, `xess_d3d12.h`); only its exports are called.
//!
//! The optional runtime is Intel's `libxess.dll` from the official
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
//! output sizes. Each resource the title states in another state than XeSS
//! reads or writes it in (inputs non-pixel shader resources, the output
//! unordered access) is moved for the execution and back, as FSR's
//! dispatch does (`crate::fsr`). XeSS's quality preset is the first whose
//! range of input sizes holds the render size ([`presets_for`], checked
//! with the runtime's own `xessGetOptimalInputResolution`); the render
//! size on XeSS's path is never below the widest range's least
//! ([`MOST_SCALING`], `crate::dlss::render_size`), and a size no preset
//! takes is refused, not tried. XeSS has no sharpening: the layer's
//! ([`crate::sharpen`]) runs on its picture as on DLSS's.
//!
//! An XeSS context is made and initialised for one output size, render
//! range and set of flags ([`Feature`]); a change makes another, and the
//! one before is destroyed when the last host list that recorded it has
//! run ([`crate::host::HostList::hold`]), as XeSS asks.
//!
//! XeSS-SR is not thread-safe, and its guide asks every call to be made on
//! the thread that initialised it (`xess_sr_developer_guide_english.md`,
//! "Thread safety"). The title makes its context, dispatches and destroys
//! it on threads of its own, and a context's last share goes with a host
//! list recycled on any thread. So every call into the runtime is made on
//! one thread of the layer's ([`call`], [`later`]): the caller waits for the
//! answer (loading and probing, making a context, an execution recorded
//! into the caller's open list), except a context's destruction, which is
//! queued behind every call before it.
//!
//! A runtime that is missing, refuses the adapter or fails to initialise is
//! said once in the log and on the F10 status line, and FSR answers in its
//! place (`crate::dlss`).

use std::ffi::{CStr, c_char, c_void};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock, mpsc};

use windows::core::Interface;

use crate::object::This;

/// The runtime's DLL, by the SDK's own name.
pub(crate) const DLL: &str = "libxess.dll";

/// The most any quality preset scales by (ultra performance, XeSS 1.3+):
/// no preset takes a render size smaller than the output's by more.
pub(crate) const MOST_SCALING: f64 = 3.0;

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
// is made on XeSS's thread ([`call`]).
unsafe impl Send for Api {}
// SAFETY: as above.
unsafe impl Sync for Api {}

/// The runtime, at the first ask ([`prepare`], on XeSS's thread), or why
/// not.
static API: OnceLock<Result<Api, String>> = OnceLock::new();

/// [`prepare`] made a context on the host device: XeSS can answer.
static READY: AtomicBool = AtomicBool::new(false);

fn api() -> Option<&'static Api> {
    API.get().and_then(|a| a.as_ref().ok())
}

/// A value handed to XeSS's thread for a call the sender waits for (or, for
/// a context's destruction, one nothing else uses again): raw pointers the
/// runtime takes. Taken out whole ([`Sent::get`]) so a closure moves the
/// wrapper, not the pointer.
#[derive(Clone, Copy)]
struct Sent<T>(T);

// SAFETY: see the type's comment: each is used by one thread at a time.
unsafe impl<T> Send for Sent<T> {}

impl<T> Sent<T> {
    fn get(self) -> T {
        self.0
    }
}

type Job = Box<dyn FnOnce() + Send>;

/// The one thread every call into the runtime is made on (module comment).
struct Worker {
    jobs: mpsc::Sender<Job>,
    id: std::thread::ThreadId,
}

static WORKER: OnceLock<Result<Worker, String>> = OnceLock::new();

fn worker() -> Result<&'static Worker, String> {
    WORKER
        .get_or_init(|| {
            let (jobs, queue) = mpsc::channel::<Job>();
            std::thread::Builder::new()
                .name("larp XeSS".to_owned())
                .spawn(move || {
                    // It records into the title's lists, as a frame thread.
                    crate::host::frame_thread();
                    for job in queue {
                        job();
                    }
                })
                .map(|thread| Worker { jobs, id: thread.thread().id() })
                .map_err(|e| format!("XeSS's thread did not start ({e})"))
        })
        .as_ref()
        .map_err(Clone::clone)
}

fn on_worker() -> bool {
    WORKER.get().and_then(|w| w.as_ref().ok()).is_some_and(|w| w.id == std::thread::current().id())
}

const GONE: &str = "XeSS's thread has ended";

/// Runs `job` on XeSS's thread and waits for its answer.
fn call<R: Send + 'static>(job: impl FnOnce() -> R + Send + 'static) -> Result<R, String> {
    if on_worker() {
        return Ok(job());
    }
    let (answer, answered) = mpsc::sync_channel(1);
    worker()?
        .jobs
        .send(Box::new(move || {
            let _ = answer.send(job());
        }))
        .map_err(|_| GONE.to_owned())?;
    answered.recv().map_err(|_| GONE.to_owned())
}

/// Runs `job` on XeSS's thread after every call sent before it, not
/// waiting.
fn later(job: impl FnOnce() + Send + 'static) {
    if on_worker() {
        return job();
    }
    if let Ok(w) = worker() {
        let _ = w.jobs.send(Box::new(job));
    }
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

/// A context of the runtime's, destroyed with this on XeSS's thread, after
/// every call sent there before.
struct Handled(Handle);

impl Drop for Handled {
    fn drop(&mut self) {
        let handle = Sent(self.0);
        later(move || {
            let Some(api) = api() else { return };
            // SAFETY: a context of the runtime's, used by nothing still to
            // run (its lists have run, its calls were sent before this).
            let code = unsafe { (api.destroy)(handle.get()) };
            if !succeeded(code) {
                tracing::warn!(code, "XeSS upscaler: a context could not be destroyed");
            }
            DESTROYED.fetch_add(1, Relaxed);
        });
    }
}

/// The host device, as the runtime takes it.
fn device() -> Result<Sent<*mut c_void>, String> {
    let host = crate::host::host().ok_or("no host D3D12 device")?;
    Ok(Sent(host.device.as_raw()))
}

/// A context made on the host device `device`, not initialised. On XeSS's
/// thread.
fn create_context(api: &Api, device: *mut c_void) -> Result<Handled, String> {
    let mut handle = std::ptr::null_mut();
    // SAFETY: the export, the live host device and an out pointer.
    let code = unsafe { (api.create)(device, &mut handle) };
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
/// why XeSS is not used. [`ready`] from then on says which.
pub fn prepare() -> Result<String, String> {
    let _zone = larp_tracy::zone!("upscaler: XeSS prepare");
    // The host device on this thread: it is made where the others are.
    let device = device()?;
    let line = call(move || -> Result<String, String> {
        let api = API.get_or_init(|| load(&crate::xefg::folder()?)).as_ref().map_err(Clone::clone)?;
        let probe = create_context(api, device.get())?;
        // SAFETY: a live context.
        let driver = unsafe { (api.optimal_driver)(probe.0) };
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
    })??;
    READY.store(true, Relaxed);
    Ok(line)
}

/// XeSS can answer: [`prepare`] loaded the runtime and made a context on
/// the host device.
pub fn ready() -> bool {
    READY.load(Relaxed)
}

/// The runtime's version, once loaded.
pub fn version() -> Option<String> {
    api().map(|api| format!("{}.{}.{}", api.version.major, api.version.minor, api.version.patch))
}

/// The quality presets in the order they are tried for a render size of
/// `ratio` of the output's (output over render): native anti-aliasing at
/// 1:1, else the presets whose range of input sizes reaches down to it
/// (XeSS 1.3+: from the output size down to 1.5, 1.7, 2.0, 2.3 and 3.0
/// times smaller), the nearest first, then the rest from the smallest input
/// up. The runtime's answer for each decides ([`make_feature`]).
fn presets_for(ratio: f32) -> Vec<u32> {
    const RANGES: [(u32, f32); 5] = [
        (QUALITY_ULTRA_QUALITY, 1.5),
        (QUALITY_QUALITY, 1.7),
        (QUALITY_BALANCED, 2.0),
        (QUALITY_PERFORMANCE, 2.3),
        (QUALITY_ULTRA_PERFORMANCE, MOST_SCALING as f32),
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
    /// The states the title gives colour, depth, motion vectors, exposure
    /// and output in (`FfxApiResourceState` bits).
    pub(crate) states: [u32; 5],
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

    /// The exposure texture is read: XeSS was told so at its init.
    fn reads_exposure_texture(&self) -> bool {
        self.flags & INIT_EXPOSURE_SCALE_TEXTURE != 0
    }
}

/// Of the presets' answers in the order tried, the first whose range takes
/// `render`; none where no preset does (XeSS would refuse the execution).
fn first_taking(answers: impl IntoIterator<Item = Made>, render: [u32; 2]) -> Option<Made> {
    answers.into_iter().find(|made| made.takes(render))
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

// SAFETY: a runtime context used only on XeSS's thread.
unsafe impl Send for Feature {}
// SAFETY: as above.
unsafe impl Sync for Feature {}

/// Makes and initialises a context for an output of `output`, a render
/// size of `render` and `flags`: the first preset ([`presets_for`]) whose
/// range of input sizes (the runtime's own answer) holds `render`. None
/// holding it is refused: the size would be refused at every execution.
fn make_feature(render: [u32; 2], output: [u32; 2], flags: u32) -> Result<Feature, String> {
    let _zone = larp_tracy::zone!("upscaler: make the XeSS context");
    let device = device()?;
    // Init compiles XeSS's kernels and blocks: the watchdog is fed.
    let _fed = crate::pipeline::Feeding::new();
    call(move || make_feature_here(device.get(), render, output, flags))?
}

/// [`make_feature`], on XeSS's thread.
fn make_feature_here(device: *mut c_void, render: [u32; 2], output: [u32; 2], flags: u32) -> Result<Feature, String> {
    let api = api().ok_or("the runtime is not loaded")?;
    let handle = create_context(api, device)?;
    let out = Size { x: output[0], y: output[1] };
    let ratio = output[0] as f32 / render[0].max(1) as f32;
    let answers = presets_for(ratio).into_iter().filter_map(|quality| {
        let (mut optimal, mut least, mut most) = (Size::default(), Size::default(), Size::default());
        // SAFETY: a live context and writable sizes.
        let code = unsafe { (api.optimal_input)(handle.0, &out, quality, &mut optimal, &mut least, &mut most) };
        succeeded(code).then_some(Made { output, flags, quality, least: [least.x, least.y], most: [most.x, most.y] })
    });
    let Some(made) = first_taking(answers, render) else {
        REFUSED.fetch_add(1, Relaxed);
        return Err(format!(
            "no XeSS quality preset takes a render size of {}x{} for {}x{} (xessGetOptimalInputResolution)",
            render[0], render[1], output[0], output[1]
        ));
    };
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
    // SAFETY: a live, new context and parameters of the header's layout.
    let code = unsafe { (api.init)(handle.0, &params) };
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
    /// What the last feature that could not be made was asked for (the
    /// render size, the output size, the flags, as [`make_feature`] was
    /// given them): not tried again as long as the title asks the same.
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
    if !ready() {
        return Err("the runtime is not loaded".to_owned());
    }
    // The title gives an exposure texture unless it asks for auto exposure.
    let (auto, texture) = exposure_kind(ffx_flags, ffx_flags & crate::dlss::FFX_AUTO_EXPOSURE == 0);
    let feature = make_feature(max_render, max_upscale, init_flags(ffx_flags, auto, texture))?;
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
            "XeSS upscaler: a call failed; the title's upscaled picture is not written, and a fallback is selected at \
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
/// the pre-exposure (1 where it is not a finite number above 0, as DLSS
/// passes it), which XeSS applies on top of the exposure
/// (`xessSetExposureMultiplier`).
fn scales(inputs: &Inputs) -> [f32; 3] {
    let one = |v: f32| if v == 0.0 || !v.is_finite() { 1.0 } else { v };
    let pre = inputs.pre_exposure;
    [one(inputs.vectors_scale[0]), one(inputs.vectors_scale[1]), if pre.is_finite() && pre > 0.0 { 1.0 / pre } else { 1.0 }]
}

/// Which of the title's resources (by [`Inputs::states`]' places) are moved
/// for the execution, from the title's state to the one XeSS uses them in
/// and back, as legacy D3D12 states: those the title states in none of the
/// states XeSS needs (inputs a compute read, the output unordered access),
/// among those `used` and named with a host copy (`hosted`).
fn moves(states: [u32; 5], used: [bool; 5], hosted: [bool; 5]) -> Vec<(usize, u32, u32)> {
    const OUTPUT: usize = 4;
    let needs = |i: usize| if i == OUTPUT { crate::ffx::STATE_UNORDERED_ACCESS } else { crate::ffx::STATE_COMPUTE_READ };
    (0..5)
        .filter(|&i| used[i] && hosted[i] && states[i] & needs(i) == 0)
        .map(|i| (i, crate::fsr::legacy_state(states[i]), crate::fsr::legacy_state(needs(i))))
        .collect()
}

/// `ffxDispatch` on an XeSS context: `xessD3D12Execute` recorded into the
/// title's host list where the dispatch stands, then the layer's
/// sharpening.
pub(crate) fn dispatch(ctx: &Context, ffx_flags: u32, inputs: &Inputs, title_list: This) -> u32 {
    let _zone = larp_tracy::zone!("upscaler: XeSS execute");
    if !ready() {
        return crate::dlss::FFX_ERROR;
    }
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
        let (feature, old) = {
            let mut slot = ctx.feature.lock().unwrap_or_else(|e| e.into_inner());
            let fits = slot
                .as_ref()
                .is_some_and(|f| f.made.output == inputs.upscale && f.made.flags == flags && f.made.takes(inputs.render));
            let asked = (inputs.render, inputs.upscale, flags);
            let mut refused = ctx.refused.lock().unwrap_or_else(|e| e.into_inner());
            if fits {
                (slot.clone(), None)
            } else if *refused == Some(asked) {
                (None, slot.take())
            } else {
                // A new context: the one before stays with the lists that
                // recorded it until they have run.
                let made = match make_feature(inputs.render, inputs.upscale, flags) {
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
        // The exposure texture only where XeSS was told at its init it reads
        // one (HDR colour without its own exposure).
        let exposure = exposure.filter(|_| feature.made.reads_exposure_texture());
        let params = execute_params(
            inputs,
            color.as_raw(),
            depth.as_raw(),
            vectors.as_raw(),
            exposure.as_ref().map(|e| e.as_raw()),
            out.as_raw(),
        );
        // Each resource in the state XeSS uses it in, for the execution.
        let named = [inputs.color, inputs.depth, inputs.vectors, inputs.exposure, inputs.output];
        let used = [true, true, true, exposure.is_some(), true];
        let hosted = named.map(|r| !r.is_null() && crate::resource::host_side(r).is_some());
        let moved = moves(inputs.states, used, hosted);
        for &(i, from, to) in &moved {
            crate::barriers::title_transition(list, named[i] as usize, u32::MAX, from, to);
        }
        let scales = scales(inputs);
        let (on, params, recording) = (feature.clone(), Sent(params), Sent(list.list.as_raw()));
        crate::cardzones::own(list, "layer: XeSS upscaling");
        let result = call(move || {
            let Some(api) = api() else { return Err("the runtime is not loaded".to_owned()) };
            let [sx, sy, multiplier] = scales;
            let now = scales.map(f32::to_bits);
            let mut set = on.set.lock().unwrap_or_else(|e| e.into_inner());
            if *set != Some(now) {
                // SAFETY: a live, initialised context.
                let (velocity, exposure) = unsafe {
                    ((api.set_velocity_scale)(on.handle.0, sx, sy), (api.set_exposure_multiplier)(on.handle.0, multiplier))
                };
                if succeeded(velocity) && succeeded(exposure) {
                    *set = Some(now);
                } else {
                    // Either call can have changed the context. Never execute
                    // with a partially updated pair or cache its old values.
                    *set = None;
                    return Err(if !succeeded(velocity) {
                        describe("xessSetVelocityScale", velocity)
                    } else {
                        describe("xessSetExposureMultiplier", exposure)
                    });
                }
            }
            // SAFETY: a live context, the caller's open host list (it waits
            // for this) and live host resources in the states XeSS asks.
            Ok(unsafe { (api.execute)(on.handle.0, recording.get(), &params.get()) })
        })
        .and_then(|r| r);
        crate::cardzones::own(list, "layer: after upscaling");
        // XeSS left its own heaps, root signature and pipeline on the list.
        state.after_foreign(list);
        // The list's run needs the context: destroyed only after it.
        list.hold(Box::new(feature));
        match result {
            Ok(result) if succeeded(result) => {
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
            }
            Ok(result) => once_failed(&describe("xessD3D12Execute", result)),
            Err(why) => once_failed(&why),
        }
        // Sharpening expects a UAV and FG copies expect read layouts.
        // Restore the title states once, including on an SDK error.
        for &(i, from, to) in &moved {
            crate::barriers::title_transition(list, named[i] as usize, u32::MAX, to, from);
        }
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
            states: [0; 5],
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
        assert_eq!(scales(&inputs([0.0; 2], [1.0, 1.0], -2.0, false))[2], 1.0, "a pre-exposure below 0 is not used");
        assert_eq!(scales(&inputs([0.0; 2], [1.0, 1.0], f32::INFINITY, false))[2], 1.0);
    }

    #[test]
    fn the_exposure_texture_goes_only_where_the_init_said_so() {
        let made = |flags| Made { output: [2560, 1440], flags, quality: QUALITY_BALANCED, least: [1280, 720], most: [2560, 1440] };
        // LDR colour: the title may name a texture, XeSS is not told of one.
        let ldr = init_flags(0, false, true);
        assert!(!made(ldr).reads_exposure_texture());
        assert!(made(init_flags(FFX_HDR, false, true)).reads_exposure_texture());
        assert!(!made(init_flags(FFX_HDR, true, false)).reads_exposure_texture());
    }

    #[test]
    fn inputs_and_output_are_moved_to_xess_states_and_back() {
        use crate::ffx::{STATE_COMPUTE_READ, STATE_PIXEL_COMPUTE_READ, STATE_UNORDERED_ACCESS};
        const PIXEL_READ: u32 = 1 << 3;
        const RENDER_TARGET: u32 = 1 << 8;
        let all = [true; 5];
        // Already as XeSS uses them: nothing moves.
        let ready = [STATE_COMPUTE_READ, STATE_PIXEL_COMPUTE_READ, STATE_COMPUTE_READ, STATE_COMPUTE_READ, STATE_UNORDERED_ACCESS];
        assert!(moves(ready, all, all).is_empty());
        // Colour a pixel read, the output a render target: both moved, to
        // a non-pixel shader resource (0x40) and unordered access (0x8).
        let given = [PIXEL_READ, STATE_COMPUTE_READ, STATE_COMPUTE_READ, STATE_COMPUTE_READ, RENDER_TARGET];
        assert_eq!(moves(given, all, all), [(0, 0x80, 0x40), (4, 0x4, 0x8)]);
        // Not passed, or no host copy: left alone.
        let given = [PIXEL_READ, STATE_COMPUTE_READ, STATE_COMPUTE_READ, PIXEL_READ, STATE_UNORDERED_ACCESS];
        assert_eq!(moves(given, [true, true, true, false, true], all), [(0, 0x80, 0x40)]);
        assert!(moves(given, [true, true, true, false, true], [false, true, true, true, true]).is_empty());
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

    #[test]
    fn a_render_size_no_preset_takes_is_refused_not_tried() {
        // 2560x1440 at a third, on the grid of 16 rounded to the nearest
        // line: 848x480, 3.02 times smaller across, past ultra performance.
        let preset = |quality, least: [u32; 2]| Made { output: [2560, 1440], flags: 0, quality, least, most: [2560, 1440] };
        let answers = [
            preset(QUALITY_ULTRA_PERFORMANCE, [854, 480]),
            preset(QUALITY_PERFORMANCE, [1113, 626]),
            preset(QUALITY_AA, [2560, 1440]),
        ];
        assert_eq!(first_taking(answers, [848, 480]), None);
        // The size XeSS's path asks instead (`crate::dlss::render_size`).
        assert_eq!(first_taking(answers, [864, 480]).map(|m| m.quality), Some(QUALITY_ULTRA_PERFORMANCE));
        assert_eq!(first_taking(answers, [1280, 720]).map(|m| m.quality), Some(QUALITY_ULTRA_PERFORMANCE));
        assert_eq!(first_taking(answers[1..].iter().copied(), [1280, 720]).map(|m| m.quality), Some(QUALITY_PERFORMANCE));
    }

    #[test]
    fn calls_run_on_one_thread_whichever_thread_asks() {
        let here = call(|| std::thread::current().id()).unwrap();
        assert_ne!(here, std::thread::current().id());
        let elsewhere = std::thread::spawn(|| call(|| std::thread::current().id()).unwrap()).join().unwrap();
        assert_eq!(here, elsewhere);
        // A call from XeSS's thread runs there at once, and one queued for
        // later runs after the calls before it.
        assert_eq!(call(|| call(|| std::thread::current().id()).unwrap()).unwrap(), here);
        let (tx, rx) = mpsc::channel();
        later(move || tx.send(std::thread::current().id()).unwrap());
        assert_eq!(rx.recv().unwrap(), here);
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
        // Ultra performance's range takes the size XeSS's path asks for a
        // third of 2560x1440 (`crate::dlss::render_size`), not 848x480.
        let (mut optimal, mut least, mut most) = (Size::default(), Size::default(), Size::default());
        // SAFETY: a live context and writable sizes.
        let code = unsafe { (api.optimal_input)(handle, &out, QUALITY_ULTRA_PERFORMANCE, &mut optimal, &mut least, &mut most) };
        eprintln!("xessGetOptimalInputResolution(ultra performance): {code}, optimal {optimal:?}, least {least:?}, most {most:?}");
        let ultra = Made { output, flags: 0, quality: QUALITY_ULTRA_PERFORMANCE, least: [least.x, least.y], most: [most.x, most.y] };
        assert!(ultra.takes([864, 480]) && !ultra.takes([848, 480]));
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
