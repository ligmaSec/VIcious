//! Intel XeSS frame generation (XeSS-FG, 2x), through the public swap-chain
//! API of Intel's XeSS SDK 3.0.2: the fourth of [`crate::dlssfg`]'s
//! choices, and the only one that owns the swap chain it presents to.
//!
//! The optional runtime uses Intel's
//! `libxess_fg.dll` and `libxell.dll` (its latency reduction, which XeSS-FG
//! requires), from the official `XeSS_SDK_3.0.2.zip` release, copied
//! unchanged with Intel's licence into `xess\` beside the program. Both are
//! loaded from that one folder by their full paths, with `LoadLibraryExW`
//! limited to that folder and System32 (no current folder, no `PATH`). Only
//! the SDK's exported API is used; nothing of the runtime is patched.
//!
//! XeSS-FG is made with the swap chain (`crate::host`'s presenter): the
//! swap chain the layer presents to is then the SDK's proxy, which shows
//! the generated frame and the title's own, each at its time. It cannot be
//! put under or taken from a swap chain already made, so choosing it, or
//! another generator after it, is for the next start only; meanwhile the
//! run keeps the generator it started with (`crate::dlssfg`). It is not
//! made beside AMD's swap chain (`LARP_FSR_FG_PROXY`), and Streamline is
//! left out of a run that starts with it ([`crate::streamline::left_out`]):
//! each of them owns the swap chain too.
//!
//! At each present the layer tags the frame's depth and motion vectors
//! (its copies of what the title gave its upscaler, [`crate::dlssfg`]) and
//! the scene before the title's interface plane is blended over it (the
//! HUD-less colour), so the interface is composed over the generated frame
//! rather than interpolated; a frame with an interface plane whose HUD-less
//! colour cannot be used is shown without a generated frame. Missing DLLs, an adapter the SDK refuses or a
//! failed setup are said once in the log and on the F10 status line, and
//! the title's frames are presented as they are.
//!
//! XeLL runs in low latency mode, as XeSS-FG needs: its sleep and the
//! simulation's and submission's markers come from [`crate::reflex`]'s
//! places in the title's frame (the game tick, the origin event), with the
//! frame's number there, which is also the present ID here; the end of the
//! submission and the present's markers stand around the present's list
//! and Present. NVIDIA's Reflex is off meanwhile.
//!
//! The SDK ABI and swap-chain setup are adapted from ReVIctory's
//! GPL-3.0-or-later XeSS-FG integration and checked against the SDK 3.0.2
//! headers (`xefg_swapchain.h`, `xefg_swapchain_d3d12.h`, `xell.h`).

use std::ffi::{CStr, c_char, c_void};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D12::{
    D3D12_FENCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_SOURCE, ID3D12CommandQueue, ID3D12Device, ID3D12Fence,
    ID3D12GraphicsCommandList, ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::{DXGI_SWAP_CHAIN_DESC1, IDXGIFactory2, IDXGISwapChain3, IDXGISwapChain4};
use windows::core::{GUID, Interface};

/// The runtime's two DLLs, by the SDK's own names.
pub(crate) const FG_DLL: &str = "libxess_fg.dll";
pub(crate) const XELL_DLL: &str = "libxell.dll";
const SUCCESS: i32 = 0;

/// The SDK's result codes: below [`SUCCESS`] an error; above it a warning
/// (`XEFG_SWAPCHAIN_RESULT_WARNING_*`, e.g. 2: an old driver), with the call
/// done.
fn succeeded(code: i32) -> bool {
    code >= SUCCESS
}

// xefg_swapchain.h / xefg_swapchain_d3d12.h, xell.h (XeSS SDK 3.0.2).
/// `maxInterpolatedFrames` asking for the most the SDK supports on the
/// adapter (`XEFG_SWAPCHAIN_USE_MAX_SUPPORTED_INTERPOLATED_FRAMES`).
const USE_MAX_SUPPORTED: u32 = u32::MAX;
/// The most the layer asks for (4x), as for the other generators.
const MOST_ASKED: u32 = 3;
const INIT_INVERTED_DEPTH: u32 = 1 << 0;
const RES_HUDLESS_COLOR: u32 = 0;
const RES_DEPTH: u32 = 1;
const RES_MOTION_VECTOR: u32 = 2;
const RV_ONLY_NOW: u32 = 1;
const UI_MODE_AUTO: u32 = 0;
const UI_MODE_NONE: u32 = 1;
const LOG_WARNING: u32 = 2;
const XELL_RENDERSUBMIT_END: u32 = 3;
const XELL_PRESENT_START: u32 = 4;
const XELL_PRESENT_END: u32 = 5;

#[repr(C)]
struct InitParams {
    application_swap_chain: *mut c_void,
    init_flags: u32,
    max_interpolated_frames: u32,
    creation_node_mask: u32,
    visible_node_mask: u32,
    temp_buffer_heap: *mut c_void,
    buffer_heap_offset: u64,
    temp_texture_heap: *mut c_void,
    texture_heap_offset: u64,
    pipeline_library: *mut c_void,
    ui_mode: u32,
}

#[repr(C)]
struct ResourceData {
    kind: u32,
    validity: u32,
    base: [u32; 2],
    size: [u32; 2],
    resource: *mut c_void,
    incoming_state: i32,
}

#[repr(C)]
struct FrameConstants {
    view: [f32; 16],
    projection: [f32; 16],
    jitter: [f32; 2],
    motion_scale: [f32; 2],
    reset_history: u32,
    frame_render_time: f32,
}

#[repr(C)]
#[derive(Default)]
struct PresentStatus {
    frames_presented: u32,
    frame_gen_result: i32,
    is_frame_gen_enabled: u32,
}

#[repr(C)]
struct SleepParams {
    minimum_interval_us: u32,
    /// Bit 0: low latency mode on.
    bits: u32,
}

const _: () = assert!(size_of::<InitParams>() == 72);
const _: () = assert!(size_of::<ResourceData>() == 40);
const _: () = assert!(size_of::<FrameConstants>() == 152);
const _: () = assert!(size_of::<PresentStatus>() == 12);
const _: () = assert!(size_of::<SleepParams>() == 8);

type Handle = *mut c_void;
type LogFn = unsafe extern "C" fn(*const c_char, u32, *mut c_void);

/// A module `LoadLibraryExW` loaded, freed when this drops.
struct Module(usize);

impl Drop for Module {
    fn drop(&mut self) {
        // SAFETY: this owns one LoadLibraryExW reference.
        unsafe { windows_sys::Win32::Foundation::FreeLibrary(self.0 as _) };
    }
}

struct Api {
    _fg_module: Module,
    _xell_module: Module,
    create: unsafe extern "C" fn(*mut c_void, *mut Handle) -> i32,
    set_logging: unsafe extern "C" fn(Handle, u32, LogFn, *mut c_void) -> i32,
    set_latency: unsafe extern "C" fn(Handle, Handle) -> i32,
    init_from_desc: unsafe extern "C" fn(
        Handle,
        HWND,
        *const DXGI_SWAP_CHAIN_DESC1,
        *const c_void,
        *mut c_void,
        *mut c_void,
        *const InitParams,
    ) -> i32,
    swap_chain_ptr: unsafe extern "C" fn(Handle, *const GUID, *mut *mut c_void) -> i32,
    set_enabled: unsafe extern "C" fn(Handle, u32) -> i32,
    init_params: Option<unsafe extern "C" fn(Handle, *mut InitParams) -> i32>,
    set_count: Option<unsafe extern "C" fn(Handle, u32) -> i32>,
    set_ui_composition: Option<unsafe extern "C" fn(Handle, u32) -> i32>,
    tag_resource: unsafe extern "C" fn(Handle, *mut c_void, u32, *const ResourceData) -> i32,
    tag_constants: unsafe extern "C" fn(Handle, u32, *const FrameConstants) -> i32,
    set_present_id: unsafe extern "C" fn(Handle, u32) -> i32,
    last_status: unsafe extern "C" fn(Handle, *mut PresentStatus) -> i32,
    destroy: unsafe extern "C" fn(Handle) -> i32,
    xell_create: unsafe extern "C" fn(*mut c_void, *mut Handle) -> i32,
    xell_sleep_mode: unsafe extern "C" fn(Handle, *const SleepParams) -> i32,
    xell_sleep: unsafe extern "C" fn(Handle, u32) -> i32,
    xell_marker: unsafe extern "C" fn(Handle, u32, u32) -> i32,
    xell_destroy: unsafe extern "C" fn(Handle) -> i32,
}

// SAFETY: function pointers into modules this owns, loaded for the run;
// every call is made under the host presenter's lock.
unsafe impl Send for Api {}
// SAFETY: as above.
unsafe impl Sync for Api {}

static API: OnceLock<Result<Api, String>> = OnceLock::new();

/// The folder of the runtime: `xess` beside the program.
pub(crate) fn folder() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| format!("the program's folder is not known ({e})"))?;
    Ok(exe.parent().ok_or("the program's folder is not known")?.join("xess"))
}

/// Why the runtime's files are not in `dir`, with where to get them.
fn missing(dir: &Path) -> Result<(), String> {
    for name in [FG_DLL, XELL_DLL] {
        if !dir.join(name).is_file() {
            return Err(format!(
                "no {name} in {}: copy libxess_fg.dll and libxell.dll from the bin folder of Intel's \
                 XeSS_SDK_3.0.2.zip (github.com/intel/xess, release v3.0.2) there unchanged",
                dir.display()
            ));
        }
    }
    Ok(())
}

/// Loads Intel's frame generation and latency reduction from `dir`.
fn load(dir: &Path) -> Result<Api, String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::System::LibraryLoader::{
        GetProcAddress, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
    };
    missing(dir)?;
    let open = |name: &str| -> Result<Module, String> {
        let path = std::path::absolute(dir.join(name)).map_err(|e| e.to_string())?;
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        // SAFETY: a NUL-terminated full path; its own folder and System32 only.
        let module = unsafe {
            LoadLibraryExW(wide.as_ptr(), null_mut(), LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32)
        };
        if module.is_null() {
            return Err(format!("{} did not load ({})", path.display(), std::io::Error::last_os_error()));
        }
        Ok(Module(module as usize))
    };
    let xell = open(XELL_DLL)?;
    let fg = open(FG_DLL)?;
    let find = |module: &Module, name: &CStr| {
        // SAFETY: a loaded module and a NUL-terminated name.
        unsafe { GetProcAddress(module.0 as _, name.as_ptr().cast()) }
            .map(|f| f as *const c_void)
            .ok_or_else(|| format!("no {} export", name.to_string_lossy()))
    };
    // SAFETY: the SDK's exports, with the signatures of its headers.
    let api = unsafe {
        use std::mem::transmute as t;
        Api {
            create: t(find(&fg, c"xefgSwapChainD3D12CreateContext")?),
            set_logging: t(find(&fg, c"xefgSwapChainSetLoggingCallback")?),
            set_latency: t(find(&fg, c"xefgSwapChainSetLatencyReduction")?),
            init_from_desc: t(find(&fg, c"xefgSwapChainD3D12InitFromSwapChainDesc")?),
            swap_chain_ptr: t(find(&fg, c"xefgSwapChainD3D12GetSwapChainPtr")?),
            set_enabled: t(find(&fg, c"xefgSwapChainSetEnabled")?),
            init_params: find(&fg, c"xefgSwapChainD3D12GetInitializationParameters").ok().map(|f| t(f)),
            set_count: find(&fg, c"xefgSwapChainSetNumInterpolatedFrames").ok().map(|f| t(f)),
            set_ui_composition: find(&fg, c"xefgSwapChainSetUiCompositionState").ok().map(|f| t(f)),
            tag_resource: t(find(&fg, c"xefgSwapChainD3D12TagFrameResource")?),
            tag_constants: t(find(&fg, c"xefgSwapChainTagFrameConstants")?),
            set_present_id: t(find(&fg, c"xefgSwapChainSetPresentId")?),
            last_status: t(find(&fg, c"xefgSwapChainGetLastPresentStatus")?),
            destroy: t(find(&fg, c"xefgSwapChainDestroy")?),
            xell_create: t(find(&xell, c"xellD3D12CreateContext")?),
            xell_sleep_mode: t(find(&xell, c"xellSetSleepMode")?),
            xell_sleep: t(find(&xell, c"xellSleep")?),
            xell_marker: t(find(&xell, c"xellAddMarkerData")?),
            xell_destroy: t(find(&xell, c"xellDestroyContext")?),
            _fg_module: fg,
            _xell_module: xell,
        }
    };
    Ok(api)
}

unsafe extern "C" fn log(message: *const c_char, level: u32, _: *mut c_void) {
    if message.is_null() {
        return;
    }
    // SAFETY: the SDK passes a NUL-terminated message for this call.
    let text = unsafe { CStr::from_ptr(message) }.to_string_lossy();
    if level >= 3 {
        tracing::warn!(%text, "XeSS frame generation: SDK");
    } else {
        tracing::info!(%text, "XeSS frame generation: SDK");
    }
}

fn sdk() -> Result<&'static Api, String> {
    API.get_or_init(|| load(&folder()?)).as_ref().map_err(Clone::clone)
}

/// The swap chain was made with XeSS-FG under it, and it is not destroyed.
static LIVE: AtomicBool = AtomicBool::new(false);
/// Generated frames the SDK reported for the last present.
static GENERATED: AtomicU32 = AtomicU32::new(0);

/// The most frames the proxy can generate to each of the title's, as the
/// SDK applied at its making (1 until then).
static MOST: AtomicU32 = AtomicU32::new(1);

/// The most frames XeSS-FG generates to each of the title's in this run (1
/// until its swap chain is made).
pub(crate) fn most() -> u32 {
    MOST.load(Ordering::Relaxed)
}
/// How the swap chain was made: [`MADE_NONE`] before it is.
static MADE: AtomicU32 = AtomicU32::new(MADE_NONE);
const MADE_NONE: u32 = 0;
const MADE_PLAIN: u32 = 1;
const MADE_XESS: u32 = 2;
/// Why XeSS-FG was not made for the swap chain, when it was asked for, or
/// was given up after it was ([`give_up`]).
static FAILED: Mutex<Option<String>> = Mutex::new(None);
/// XeSS-FG was given up for the rest of the run ([`give_up`]).
static GAVE_UP: AtomicBool = AtomicBool::new(false);

/// The XeLL context of the live presentation (0: none), for the calls the
/// title's threads make through [`crate::reflex`]: [`xell_sleep`] and
/// [`xell_mark`]. Taken for writing before the context is destroyed.
static XELL: RwLock<usize> = RwLock::new(0);

/// XeLL's frame ID for a frame number of [`crate::reflex`]'s, which is
/// also XeSS-FG's present ID for it.
pub(crate) fn frame_id(frame: u64) -> u32 {
    frame as u32
}

fn with_xell(call: impl FnOnce(&Api, Handle) -> i32) -> bool {
    let context = XELL.read().unwrap_or_else(|e| e.into_inner());
    match API.get() {
        // SAFETY (the callers'): a live context, not destroyed while read.
        Some(Ok(api)) if *context != 0 => succeeded(call(api, *context as Handle)),
        _ => false,
    }
}

/// XeLL's sleep before `frame`'s simulation begins (the title's update
/// thread, before the game tick reads the pads): the first call for the
/// frame, as Intel's guide asks with low latency mode on.
pub(crate) fn xell_sleep(frame: u64) -> bool {
    // SAFETY: the live context; one call for each new frame number.
    with_xell(|api, context| unsafe { (api.xell_sleep)(context, frame_id(frame)) })
}

/// XeLL's marker `kind` (`xell_latency_marker_type_t`) for `frame`.
pub(crate) fn xell_mark(frame: u64, kind: u32) -> bool {
    // SAFETY: the live context.
    with_xell(|api, context| unsafe { (api.xell_marker)(context, frame_id(frame), kind) })
}

/// XeSS-FG presents through the swap chain now.
pub(crate) fn live() -> bool {
    LIVE.load(Ordering::Acquire)
}

/// The frames XeSS-FG generated to the title's last one (0 or 1).
pub(crate) fn generated_each() -> u32 {
    if live() { GENERATED.load(Ordering::Relaxed) } else { 0 }
}

/// Why XeSS-FG cannot be in a run beside Streamline (`streamline`: set up)
/// or AMD's swap chain (`proxy`: asked for), if it cannot: each of them
/// owns the swap chain as XeSS-FG would.
pub(crate) fn conflict(streamline: bool, proxy: bool) -> Result<(), String> {
    if proxy {
        return Err("AMD's FSR swap chain (FSR_FG_PROXY=1) owns the swap chain in this run, as XeSS frame \
                    generation would: start without FSR_FG_PROXY to use XeSS"
            .to_owned());
    }
    if streamline {
        return Err("NVIDIA Streamline owns the swap chain in this run, as XeSS frame generation would: \
                    start with XeSS as the frame generator (Streamline is then left out)"
            .to_owned());
    }
    Ok(())
}

/// Whether XeSS-FG can be made in this run, else why not: nothing else that
/// owns the swap chain, and the runtime's files where they belong.
pub(crate) fn offered() -> Result<(), String> {
    offered_beside(crate::streamline::active())
}

/// Whether a restart with XeSS as the generator would make XeSS-FG, else
/// why not: as [`offered`], but Streamline set up in this run does not
/// count, as a run that starts with XeSS leaves it out
/// ([`crate::streamline::left_out`]).
pub(crate) fn offered_at_restart() -> Result<(), String> {
    offered_beside(false)
}

/// [`offered`], with Streamline set up (`streamline`) or not.
fn offered_beside(streamline: bool) -> Result<(), String> {
    if GAVE_UP.load(Ordering::Acquire) {
        return Err(FAILED.lock().unwrap_or_else(|e| e.into_inner()).clone().unwrap_or_default());
    }
    conflict(streamline, crate::fsrfg::proxy_asked())?;
    if let Some(Err(why)) = API.get() {
        return Err(why.clone());
    }
    missing(&folder()?)
}

/// How this run's swap chain was made: with XeSS-FG under it (`Some(true)`),
/// without (`Some(false)`), or not yet (`None`). A generator of the other
/// kind is for the next start (`crate::dlssfg`).
pub(crate) fn swap_chain_kind() -> Option<bool> {
    match MADE.load(Ordering::Acquire) {
        MADE_XESS => Some(true),
        MADE_PLAIN => Some(false),
        _ => None,
    }
}

/// The host made the swap chain, with XeSS-FG under it (`xess`) or not.
pub(crate) fn swap_chain_made(xess: bool) {
    MADE.store(if xess { MADE_XESS } else { MADE_PLAIN }, Ordering::Release);
}

/// XeSS-FG is given up for the rest of the run: its swap chain goes, and the
/// next one is made without it (the title's frames shown as they are).
pub(crate) fn give_up(why: &str) {
    let why = format!("given up for the rest of the run: {why}");
    tracing::error!("XeSS frame generation: {why}; a plain swap chain is made, and the title's frames are presented as they are");
    *FAILED.lock().unwrap_or_else(|e| e.into_inner()) = Some(why);
    GAVE_UP.store(true, Ordering::Release);
    LIVE.store(false, Ordering::Release);
    GENERATED.store(0, Ordering::Relaxed);
}

fn failed(why: String) {
    let mut slot = FAILED.lock().unwrap_or_else(|e| e.into_inner());
    if slot.is_none() {
        tracing::warn!(why = %why, "XeSS frame generation: not made; the title's frames are presented as they are");
        *slot = Some(why);
    }
}

/// What the F10 status line says while XeSS is the generator asked for
/// and `asked` frames are asked for each of the title's (not 0).
pub(crate) fn status(asked: u32) -> String {
    let why = FAILED.lock().unwrap_or_else(|e| e.into_inner()).clone();
    status_of(asked, MADE.load(Ordering::Acquire), live(), generated_each(), why, offered(), crate::dlss::on())
}

/// [`status`] from what it reads.
fn status_of(
    asked: u32,
    made: u32,
    live: bool,
    generated: u32,
    failed: Option<String>,
    offered: Result<(), String>,
    upscaler: bool,
) -> String {
    if let Some(why) = failed {
        return format!("Not there: XeSS: {why}. The title's frames are shown as they are.");
    }
    if !live {
        if let Err(why) = offered {
            return format!("Not there: XeSS: {why}.");
        }
        if made == MADE_PLAIN {
            return "XeSS: this run's swap chain was made without it; it takes effect at the next start.".to_owned();
        }
    }
    if !upscaler {
        return "Needs the layer's upscaler (DLSS, FSR or XeSS) on.".to_owned();
    }
    let mut said = if live && generated > 0 {
        format!("XeSS generates {generated} to each frame ({}x); its swap chain shows and paces them.", generated + 1)
    } else {
        "XeSS: taken at the title's next present.".to_owned()
    };
    if asked > most() {
        said.push_str(&format!(" Its most is {}x.", most() + 1));
    }
    said
}

/// Rebuild the unjittered, reverse-Z projection solely from the upscaler
/// dispatch when the title's camera does not match it.
pub(crate) fn dispatch_matrices(render: [u32; 2], planes: [f32; 2], fov: f32) -> Option<([f32; 16], [f32; 16])> {
    let near = planes[0].min(planes[1]);
    let far = planes[0].max(planes[1]);
    if planes.iter().any(|p| p.is_nan())
        || !near.is_finite()
        || near <= 0.0
        || far <= near
        || !(0.01..3.1).contains(&fov)
        || render.contains(&0)
    {
        return None;
    }
    let sy = (fov * 0.5).tan().recip();
    let sx = sy * render[1] as f32 / render[0] as f32;
    let a = near / (far - near);
    let b = near * (1.0 + a);
    let view = [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0];
    let projection = [sx, 0.0, 0.0, 0.0, 0.0, sy, 0.0, 0.0, 0.0, 0.0, a, -1.0, 0.0, 0.0, b, 0.0];
    Some((view, projection))
}

/// One frame's inputs, each texture in COPY_SOURCE on the present's list.
pub(crate) struct Frame<'a> {
    pub depth: &'a ID3D12Resource,
    pub motion: &'a ID3D12Resource,
    /// The title lays an interface plane over the scene.
    pub hud: bool,
    /// The scene without the title's interface, its size and what it is;
    /// None with `hud` where it could not be drawn.
    pub hudless: Option<(&'a ID3D12Resource, [u32; 2], &'static str)>,
    pub render: [u32; 2],
    pub view: [f32; 16],
    pub projection: [f32; 16],
    pub jitter: [f32; 2],
    pub motion_scale: [f32; 2],
    pub reset: bool,
    /// The frames asked for to each of the title's (1 or more).
    pub generated: u32,
}

fn ui_mode(can_toggle_composition: bool) -> u32 {
    // AUTO lets the SDK choose the composition mode from the inputs tagged
    // each frame. BACKBUFFER_HUDLESS would require a tag even with UI
    // composition off.
    if can_toggle_composition { UI_MODE_AUTO } else { UI_MODE_NONE }
}

/// A frame's input for `kind`: `resource` in COPY_SOURCE, of `size`, read
/// on the present's list only (RV_ONLY_NOW).
fn tag(kind: u32, resource: &ID3D12Resource, size: [u32; 2]) -> ResourceData {
    ResourceData {
        kind,
        validity: RV_ONLY_NOW,
        base: [0, 0],
        size,
        resource: resource.as_raw(),
        incoming_state: D3D12_RESOURCE_STATE_COPY_SOURCE.0,
    }
}

/// How a frame's interface is handled: with no interface plane (`hud`
/// false) nothing to keep out, Ok(false); with one, its HUD-less colour
/// tagged (`tag_hudless`) for the SDK to compose the interface over the
/// generated frame, Ok(true), where it can (`can_compose`: the SDK has
/// xefgSwapChainSetUiCompositionState). Else Err(why): the frame gets no
/// generated frame rather than one with the interface interpolated.
fn hud_handling(hud: bool, can_compose: bool, tag_hudless: impl FnOnce() -> bool) -> Result<bool, &'static str> {
    if !hud {
        return Ok(false);
    }
    if !can_compose {
        return Err("this XeSS runtime has no xefgSwapChainSetUiCompositionState");
    }
    if !tag_hudless() {
        return Err("the SDK refused the HUD-less colour");
    }
    Ok(true)
}

/// On a rejected toggle, keeps the last known SDK state; tried again on the
/// next frame. Some(true): changed; Some(false): unchanged; None: refused.
fn update_ui_composition(current: &mut bool, wanted: bool, set: impl FnOnce(bool) -> bool) -> Option<bool> {
    if *current == wanted {
        return Some(false);
    }
    if !set(wanted) {
        return None;
    }
    *current = wanted;
    Some(true)
}

/// The fence value that must complete before the proxy is resized or
/// released, and whether it was signalled since work was last added.
#[derive(Default)]
struct Completion {
    value: u64,
    state: FenceState,
}

#[derive(Default)]
enum FenceState {
    #[default]
    Complete,
    Unsignalled,
    Pending,
}

impl Completion {
    fn work_added(&mut self) {
        self.state = FenceState::Unsignalled;
    }

    fn after_wait<T>(
        &mut self,
        signal: impl FnOnce(u64) -> bool,
        wait: impl FnOnce(u64) -> bool,
        action: impl FnOnce() -> T,
    ) -> Option<T> {
        if matches!(self.state, FenceState::Unsignalled) {
            let value = self.value + 1;
            if !signal(value) {
                return None;
            }
            self.value = value;
            self.state = FenceState::Pending;
        }
        if matches!(self.state, FenceState::Pending) {
            if !wait(self.value) {
                return None;
            }
            self.state = FenceState::Complete;
        }
        Some(action())
    }
}

fn wait_for_fence(value: u64, deadline: Instant, completed: impl Fn() -> u64) -> bool {
    loop {
        match completed() {
            // D3D12 uses UINT64_MAX to report a removed device.
            u64::MAX => return false,
            done if done >= value => return true,
            _ if Instant::now() >= deadline => return false,
            _ => std::thread::sleep(Duration::from_micros(200)),
        }
    }
}

/// XeSS-FG's context and XeLL's under the host's swap chain (its proxy).
pub(crate) struct Presentation {
    api: &'static Api,
    fg: Handle,
    xell: Handle,
    queue: ID3D12CommandQueue,
    fence: ID3D12Fence,
    completion: Completion,
    // Keep the last proxy reference until the initialization queue retires.
    proxy: Option<IDXGISwapChain4>,
    enabled: bool,
    ui_composition: bool,
    id: u32,
    last_frame: Option<u64>,
    last_present: Option<Instant>,
    logged_presents: bool,
    logged_inputs: bool,
    pub(crate) no_tearing: bool,
    last_diagnostic: Option<(&'static str, i32)>,
    /// The warning codes said.
    warned: Vec<i32>,
    /// XeLL slept before the frame being presented ([`crate::reflex`]): its
    /// markers go to XeLL under [`Self::id`].
    slept: bool,
    /// Why the last frame with an interface plane was given no generated
    /// frame, while that is so ([`hud_handling`]).
    hud_skipped: Option<&'static str>,
    /// The frames the SDK is set to generate to each of the title's (its
    /// default: the most it was made for).
    count: u32,
    /// A count the SDK refused to be set to: not asked again until another
    /// is asked for (the SDK says its calls are costly).
    count_refused: Option<u32>,
}

// SAFETY: the host presenter's mutex owns and serializes the SDK handles.
unsafe impl Send for Presentation {}

impl Drop for Presentation {
    fn drop(&mut self) {
        // The host keeps its presenter for the run; this covers a context
        // dropped during setup, and the end of the process.
        let mut proxy = self.proxy.take();
        if self.shutdown(|| drop(proxy.take())).is_none() {
            // A timeout must not release the last in-flight proxy reference.
            std::mem::forget(proxy);
            tracing::warn!("XeSS frame generation: keeping the context and its queue until the process exits");
            std::mem::forget((self.queue.clone(), self.fence.clone()));
        }
    }
}

/// Attempts XeSS proxy creation with `desc`, retrying once with 2 back buffers
/// if a higher buffer count is rejected, before any permanent failure is recorded.
fn try_proxy_with_buffer_fallback<T>(
    desc: &DXGI_SWAP_CHAIN_DESC1,
    mut make: impl FnMut(&DXGI_SWAP_CHAIN_DESC1) -> Result<T, String>,
) -> Result<(T, u32), String> {
    match make(desc) {
        Ok(made) => Ok((made, desc.BufferCount)),
        Err(why) if desc.BufferCount > 2 => {
            tracing::warn!(
                wanted = desc.BufferCount,
                %why,
                "XeSS frame generation: retrying proxy creation with 2 swap chain buffers"
            );
            let mut fallback = *desc;
            fallback.BufferCount = 2;
            make(&fallback).map(|made| (made, 2))
        }
        Err(why) => Err(why),
    }
}

impl Presentation {
    /// The swap chain for `hwnd` as XeSS-FG's proxy, made on `queue` (the
    /// host's graphics queue) through `factory`, its presentation, and the
    /// applied back-buffer count; None (said once, in the log and the status
    /// line) if it is not offered or the SDK refused.
    pub(crate) fn create(
        factory: &IDXGIFactory2,
        device: &ID3D12Device,
        queue: &ID3D12CommandQueue,
        hwnd: HWND,
        desc: &DXGI_SWAP_CHAIN_DESC1,
    ) -> Option<(IDXGISwapChain3, Self, u32)> {
        if let Err(why) = offered() {
            failed(why);
            return None;
        }
        match try_proxy_with_buffer_fallback(desc, |d| Self::create_proxy(factory, device, queue, hwnd, d)) {
            Ok(((proxy, pres), buffers)) => Some((proxy, pres, buffers)),
            Err(why) => {
                failed(why);
                None
            }
        }
    }

    fn create_proxy(
        factory: &IDXGIFactory2,
        device: &ID3D12Device,
        queue: &ID3D12CommandQueue,
        hwnd: HWND,
        desc: &DXGI_SWAP_CHAIN_DESC1,
    ) -> Result<(IDXGISwapChain3, Self), String> {
        let api = sdk()?;
        tracing::info!(folder = %folder().map(|f| f.display().to_string()).unwrap_or_default(), "XeSS frame generation: runtime loaded");
        // SAFETY: a fence on the device of the queue the proxy presents on.
        let fence = unsafe { device.CreateFence(0, D3D12_FENCE_FLAG_NONE) }
            .map_err(|e| format!("no completion fence ({e})"))?;
        let mut xell = null_mut();
        // SAFETY: the live device; the SDK returns an owned XeLL context.
        let code = unsafe { (api.xell_create)(device.as_raw(), &mut xell) };
        if code < SUCCESS || xell.is_null() {
            return Err(format!("XeLL refused the device (xellD3D12CreateContext {code})"));
        }
        let sleep = SleepParams { minimum_interval_us: 0, bits: 1 };
        let mut fg = null_mut();
        // SAFETY: the device and the XeLL context live through setup.
        let code = unsafe {
            let code = (api.xell_sleep_mode)(xell, &sleep);
            if code >= SUCCESS { (api.create)(device.as_raw(), &mut fg) } else { code }
        };
        if code < SUCCESS || fg.is_null() {
            // SAFETY: owned here until handed to the presentation.
            unsafe { (api.xell_destroy)(xell) };
            return Err(format!(
                "the SDK refused the adapter or driver (xefgSwapChainD3D12CreateContext or xellSetSleepMode {code})"
            ));
        }
        let mut made = Self {
            api,
            fg,
            xell,
            queue: queue.clone(),
            fence,
            completion: Completion::default(),
            proxy: None,
            enabled: false,
            ui_composition: false,
            id: 0,
            last_frame: None,
            last_present: None,
            logged_presents: false,
            logged_inputs: false,
            no_tearing: false,
            last_diagnostic: None,
            warned: Vec::new(),
            hud_skipped: None,
            slept: false,
            count: 1,
            count_refused: None,
        };
        let params = InitParams {
            application_swap_chain: null_mut(),
            init_flags: INIT_INVERTED_DEPTH,
            // The most where the count can be read back and changed;
            // else one, the SDK's floor.
            max_interpolated_frames: if api.init_params.is_some() && api.set_count.is_some() {
                USE_MAX_SUPPORTED
            } else {
                1
            },
            creation_node_mask: 0,
            visible_node_mask: 0,
            temp_buffer_heap: null_mut(),
            buffer_heap_offset: 0,
            temp_texture_heap: null_mut(),
            texture_heap_offset: 0,
            pipeline_library: null_mut(),
            ui_mode: ui_mode(api.set_ui_composition.is_some()),
        };
        let mut chain = null_mut();
        // SAFETY: the API is loaded and owns its proxy; inputs are live
        // native objects. On failure `made` drops and destroys the contexts.
        let code = unsafe {
            (api.set_logging)(fg, LOG_WARNING, log, null_mut());
            let code = (api.set_latency)(fg, xell);
            let code = if code >= SUCCESS {
                made.completion.work_added();
                (api.init_from_desc)(fg, hwnd, desc, null(), queue.as_raw(), factory.as_raw(), &params)
            } else {
                code
            };
            if code >= SUCCESS { (api.swap_chain_ptr)(fg, &IDXGISwapChain4::IID, &mut chain) } else { code }
        };
        if !chain.is_null() {
            // SAFETY: the returned interface is an owned COM reference.
            made.proxy = Some(unsafe { IDXGISwapChain4::from_raw(chain) });
        }
        let Some(chain) = made.proxy.as_ref().filter(|_| succeeded(code)) else {
            return Err(format!("the SDK could not make its swap chain (code {code})"));
        };
        let proxy = chain
            .cast::<IDXGISwapChain3>()
            .map_err(|e| format!("its swap chain is no IDXGISwapChain3 ({e})"))?;
        let applied = api.init_params.and_then(|get| {
            let mut back = InitParams { max_interpolated_frames: 0, ..params };
            // SAFETY: an initialized context; the struct has the header's layout.
            succeeded(unsafe { get(fg, &mut back) }).then_some(back.max_interpolated_frames)
        });
        made.count = applied.unwrap_or(1).max(1);
        // Made for the most the SDK supports and that not read back: it
        // is told one, the count the layer then goes by.
        if applied.is_none() && params.max_interpolated_frames == USE_MAX_SUPPORTED && !made.set_count(1) {
            tracing::warn!(
                "XeSS frame generation: the count it was made for could not be read, nor set to one; it may \
                 generate more to each of the title's frames than the layer counts"
            );
        }
        if made.count > MOST_ASKED && !made.set_count(MOST_ASKED) {
            made.count = 1;
            if let Some(set) = api.set_count {
                // SAFETY: as above; one is always within the SDK's range.
                unsafe { set(fg, 1) };
            }
        }
        MOST.store(made.count, Ordering::Relaxed);
        *XELL.write().unwrap_or_else(|e| e.into_inner()) = made.xell as usize;
        LIVE.store(true, Ordering::Release);
        tracing::info!(
            width = desc.Width,
            height = desc.Height,
            format = desc.Format.0,
            max_multiplier = made.count + 1,
            sdk_most = ?applied,
            ui_composition = api.set_ui_composition.is_some(),
            "XeSS frame generation: proxy swap chain initialized"
        );
        Ok((proxy, made))
    }

    /// Sets the SDK to generate `count` frames to each of the title's.
    fn set_count(&mut self, count: u32) -> bool {
        let Some(set) = self.api.set_count else { return false };
        // SAFETY: an initialized context, under the presenter's lock.
        let code = unsafe { set(self.fg, count) };
        let done = self.result("number of generated frames", code);
        if done {
            tracing::info!(multiplier = count + 1, "XeSS frame generation: generated frames to each of the title's set");
            self.count = count;
        }
        done
    }

    fn enable(&mut self, on: bool) -> bool {
        if on == self.enabled {
            return true;
        }
        // SAFETY: an initialized context, under the presenter's lock.
        let code = unsafe { (self.api.set_enabled)(self.fg, u32::from(on)) };
        let done = self.result(if on { "enable" } else { "disable" }, code);
        if done {
            self.enabled = on;
        }
        if !on {
            self.last_frame = None;
            GENERATED.store(0, Ordering::Relaxed);
        }
        done
    }

    fn after_queue_completion<T>(&mut self, action: impl FnOnce() -> T) -> Option<T> {
        // Generation starts anew after; a refusal (said) does not hold the
        // wait up: Intel asks only for the wait.
        self.enable(false);
        self.last_present = None;
        // Intel's sample fences the initialization queue before the proxy's
        // ResizeBuffers and before releasing the proxy and destroying the
        // context (samples/basic_sample_frame_generation, v3.0.2); the guide
        // asks that the lists that tag resources have run. This covers those
        // and the SDK's work on that queue; the SDK owns its internal
        // queue's work.
        let queue = &self.queue;
        let fence = &self.fence;
        self.completion.after_wait(
            // SAFETY: the initialization queue and this presentation's fence.
            |value| unsafe { queue.Signal(fence, value) }.is_ok(),
            // SAFETY: the fence is live and owned here.
            |value| wait_for_fence(value, Instant::now() + Duration::from_millis(250), || unsafe { fence.GetCompletedValue() }),
            action,
        )
    }

    /// Runs `resize_proxy` (the proxy's ResizeBuffers) once the queue work
    /// that involves it has completed; None if that could not be confirmed
    /// in time. Keep the proxy alive and retry the pending wait next time.
    pub(crate) fn resize<T>(&mut self, resize_proxy: impl FnOnce() -> T) -> Option<T> {
        let result = self.after_queue_completion(resize_proxy)?;
        self.completion.work_added();
        Some(result)
    }

    /// Releases the proxy (`release_proxy`) and destroys the contexts once
    /// the queue work that involves them has completed.
    pub(crate) fn shutdown(&mut self, release_proxy: impl FnOnce()) -> Option<()> {
        if self.fg.is_null() {
            return Some(());
        }
        self.after_queue_completion(release_proxy)?;
        // SAFETY: the queue wait is complete, the proxy released, and XeLL
        // stays alive through XeSS-FG's destruction.
        let code = unsafe { (self.api.destroy)(self.fg) };
        if !succeeded(code) {
            tracing::debug!(code, "XeSS frame generation: the SDK did not destroy the context");
            return None;
        }
        self.fg = null_mut();
        LIVE.store(false, Ordering::Release);
        GENERATED.store(0, Ordering::Relaxed);
        // No thread of the title's calls it any more once this is held.
        let mut shared = XELL.write().unwrap_or_else(|e| e.into_inner());
        if *shared == self.xell as usize {
            *shared = 0;
        }
        // SAFETY: XeSS-FG no longer uses this owned XeLL context.
        unsafe { (self.api.xell_destroy)(self.xell) };
        Some(())
    }

    /// Tags `input` (None: generate nothing to this frame) on `list`, the
    /// present's list, before it is closed: the SDK records copies of the
    /// tagged textures into it.
    pub(crate) fn before_present(&mut self, list: &ID3D12GraphicsCommandList, frame: u64, input: Option<Frame<'_>>) {
        self.completion.work_added();
        let now = Instant::now();
        let interval = self.last_present.replace(now).map(|last| now.duration_since(last));
        // The present ID is XeLL's frame ID for the frame ([`crate::reflex`]
        // numbers it at its game tick, where XeLL sleeps and its simulation
        // and submission are marked); one of its own where it has none.
        let (number, slept) = crate::reflex::xess_present_id();
        self.id = frame_id(number);
        self.slept = slept;
        // A repeated picture or failed sleep has no matched simulation.
        // Still set the present ID below, without generating across the gap.
        let input = input.filter(|_| slept);
        // The count asked for, before anything of the frame is tagged; one
        // the SDK refused is not asked again until another is.
        if let Some(input) = &input {
            let wanted = input.generated.clamp(1, most());
            if self.count_refused.is_some_and(|refused| refused != wanted) {
                self.count_refused = None;
            }
            if wanted != self.count && self.count_refused.is_none() {
                self.count_refused = (!self.set_count(wanted)).then_some(wanted);
            }
        }
        // A frame whose interface would be interpolated (its HUD-less
        // colour cannot be used) is shown without a generated frame.
        let input = input.and_then(|input| {
            let compose = self.api.set_ui_composition.is_some();
            let hud = hud_handling(input.hud, compose, || {
                let Some((resource, size, _)) = input.hudless else { return false };
                // SAFETY: the caller transitioned and holds this texture for
                // the list; RV_ONLY_NOW: the SDK records its copy on it.
                let code = unsafe {
                    (self.api.tag_resource)(self.fg, list.as_raw(), self.id, &tag(RES_HUDLESS_COLOR, resource, size))
                };
                self.result("HUD-less input", code)
            });
            match hud {
                Ok(has_hudless) => {
                    self.hud_skipped = None;
                    Some((input, has_hudless))
                }
                Err(why) => {
                    if self.hud_skipped != Some(why) {
                        tracing::warn!(
                            why,
                            "XeSS frame generation: the title's interface cannot be kept out of the generated frame; \
                             frames with it are shown without generation (said again when the reason changes)"
                        );
                        self.hud_skipped = Some(why);
                    }
                    None
                }
            }
        });
        if let Some((input, has_hudless)) = input {
            let frame_ms = interval.map_or(0.0, |elapsed| elapsed.as_secs_f32() * 1000.0);
            let (api, fg) = (self.api, self.fg);
            let ui_changed = update_ui_composition(&mut self.ui_composition, has_hudless, |on| {
                // SAFETY: the initialized context, owned here.
                api.set_ui_composition.is_some_and(|set| succeeded(unsafe { set(fg, u32::from(on)) }))
            });
            let constants = FrameConstants {
                view: input.view,
                projection: input.projection,
                jitter: input.jitter,
                motion_scale: input.motion_scale,
                reset_history: u32::from(
                    input.reset
                        || ui_changed == Some(true)
                        || self.last_frame.and_then(|last| last.checked_add(1)) != Some(frame),
                ),
                frame_render_time: frame_ms,
            };
            // SAFETY: both textures are in COPY_SOURCE and the caller holds
            // them until this list has run.
            let code = unsafe {
                let mut code = (self.api.tag_resource)(self.fg, list.as_raw(), self.id, &tag(RES_DEPTH, input.depth, input.render));
                if code >= SUCCESS {
                    code = (self.api.tag_resource)(
                        self.fg,
                        list.as_raw(),
                        self.id,
                        &tag(RES_MOTION_VECTOR, input.motion, input.render),
                    );
                }
                if code >= SUCCESS {
                    code = (self.api.tag_constants)(self.fg, self.id, &constants);
                }
                code
            };
            let accepted = self.result("frame inputs", code);
            if accepted && ui_changed.is_some() && self.enable(true) {
                if ui_changed == Some(true) {
                    let source = input.hudless.filter(|_| has_hudless).map(|(_, _, source)| source);
                    tracing::info!(
                        source = source.unwrap_or("none: no interface plane over the scene"),
                        "XeSS frame generation: HUD-less input changed"
                    );
                }
                if !self.logged_inputs {
                    tracing::info!(render = ?input.render, hudless = has_hudless, "XeSS frame generation: frame inputs accepted");
                    self.logged_inputs = true;
                }
                self.last_frame = Some(frame);
            } else {
                if ui_changed.is_none() {
                    tracing::debug!("XeSS frame generation: UI composition toggle refused; nothing generated to this frame");
                }
                self.enable(false);
            }
        } else {
            self.enable(false);
        }
        self.set_present_id();
    }

    /// The SDK needs the ID before every Present, including a retry of the
    /// same picture without DXGI_PRESENT_ALLOW_TEARING.
    pub(crate) fn set_present_id(&mut self) {
        // SAFETY: the frame ID of the resources tagged above.
        let code = unsafe { (self.api.set_present_id)(self.fg, self.id) };
        if !self.result("present ID", code) {
            self.enable(false);
        }
    }

    /// Whether the SDK did `operation` (`code` not below [`SUCCESS`]); a
    /// failure is said once, and a warning once for each code.
    fn result(&mut self, operation: &'static str, code: i32) -> bool {
        if code > SUCCESS && !self.warned.contains(&code) {
            self.warned.push(code);
            tracing::warn!(operation, code, "XeSS frame generation: the SDK warns (XEFG_SWAPCHAIN_RESULT_WARNING_*; said once)");
        }
        if !succeeded(code) {
            self.diagnostic(operation, code);
        }
        succeeded(code)
    }

    fn diagnostic(&mut self, operation: &'static str, code: i32) {
        if self.last_diagnostic.is_none() {
            tracing::warn!(operation, code, "XeSS frame generation: the SDK returned a failure (said once)");
            self.last_diagnostic = Some((operation, code));
        }
    }

    /// XeLL's marker `kind` for the frame being presented, where XeLL slept
    /// before it (its first call for a frame ID must be the sleep).
    fn mark(&self, kind: u32) {
        if self.slept {
            // SAFETY: the live context, under the presenter's lock.
            unsafe { (self.api.xell_marker)(self.xell, self.id, kind) };
        }
    }

    /// The present's list, the frame's last, has been sent to the queue.
    pub(crate) fn submitted(&mut self) {
        self.mark(XELL_RENDERSUBMIT_END);
    }

    /// Right before Present on the proxy.
    pub(crate) fn present_starting(&mut self) {
        self.mark(XELL_PRESENT_START);
    }

    /// Right after Present on the proxy (`success`: it returned S_OK); the
    /// frames generated to this one.
    pub(crate) fn presented(&mut self, success: bool) -> u32 {
        let mut status = PresentStatus::default();
        self.mark(XELL_PRESENT_END);
        // SAFETY: the present for this ID has returned.
        let code = unsafe { (self.api.last_status)(self.fg, &mut status) };
        let status_read = self.result("present status", code);
        let generated = if success && status_read && succeeded(status.frame_gen_result) && status.is_frame_gen_enabled != 0 {
            status.frames_presented.saturating_sub(1).min(self.count)
        } else {
            0
        };
        if !success || !status_read {
            self.last_frame = None;
            self.last_present = None;
        }
        GENERATED.store(generated, Ordering::Relaxed);
        if self.enabled && status_read && !self.result("interpolation", status.frame_gen_result) {
            self.enable(false);
        }
        if generated > 0 && !self.logged_presents {
            tracing::info!(
                frames_presented = status.frames_presented,
                multiplier = self.count + 1,
                "XeSS frame generation: first generated frame presented"
            );
            self.logged_presents = true;
        }
        generated
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn xess_is_not_made_beside_another_owner_of_the_swap_chain() {
        assert!(conflict(false, false).is_ok());
        assert!(conflict(true, false).unwrap_err().contains("Streamline"));
        assert!(conflict(false, true).unwrap_err().contains("FSR_FG_PROXY"));
        assert!(conflict(true, true).is_err());
        // Streamline in this run is no reason a restart with XeSS would
        // fail (it is left out then); the runtime's files still are.
        assert!(offered_beside(true).unwrap_err().contains("Streamline"));
        assert!(!offered_beside(false).is_err_and(|why| why.contains("Streamline")));
    }

    #[test]
    fn missing_runtime_files_are_named_with_where_to_get_them() {
        let dir = std::env::temp_dir().join(format!("larp-xefg-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let why = missing(&dir).unwrap_err();
        assert!(why.contains(FG_DLL) && why.contains("XeSS_SDK_3.0.2.zip"), "{why}");
        std::fs::write(dir.join(FG_DLL), b"MZ").unwrap();
        assert!(missing(&dir).unwrap_err().contains(XELL_DLL));
        std::fs::write(dir.join(XELL_DLL), b"MZ").unwrap();
        assert!(missing(&dir).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_status_line_says_why_and_when_a_restart_is_needed() {
        let on = |asked, made, live, generated| status_of(asked, made, live, generated, None, Ok(()), true);
        assert!(on(1, MADE_NONE, false, 0).contains("next present"));
        assert!(on(1, MADE_PLAIN, false, 0).contains("next start"));
        assert!(on(1, MADE_XESS, true, 0).contains("next present"));
        assert!(on(1, MADE_XESS, true, 1).contains("(2x)"));
        assert!(on(3, MADE_XESS, true, 1).contains("Its most is 2x"));
        let refused = status_of(1, MADE_PLAIN, false, 0, Some("no libxess_fg.dll".into()), Ok(()), true);
        assert!(refused.starts_with("Not there: XeSS: no libxess_fg.dll") && refused.contains("as they are"), "{refused}");
        let conflict = status_of(1, MADE_NONE, false, 0, None, Err("FSR_FG_PROXY".into()), true);
        assert!(conflict.contains("FSR_FG_PROXY"));
        assert!(status_of(1, MADE_XESS, true, 1, None, Ok(()), false).contains("upscaler"));
    }

    /// With Intel's runtime in the folder `LARP_XESS_TEST_DIR` names: both
    /// DLLs load the way the layer loads them and every export binds.
    #[test]
    #[ignore = "needs libxess_fg.dll and libxell.dll from Intel's XeSS SDK 3.0.2 in LARP_XESS_TEST_DIR"]
    fn the_sdk_runtime_loads_and_its_exports_bind() {
        let dir = PathBuf::from(std::env::var_os("LARP_XESS_TEST_DIR").expect("LARP_XESS_TEST_DIR"));
        let api = load(&dir).unwrap_or_else(|why| panic!("{why}"));
        assert!(api.set_ui_composition.is_some(), "SDK 3.0.2 has xefgSwapChainSetUiCompositionState");
    }

    /// As above, on the system's first D3D12 adapter: whether XeLL and
    /// XeSS-FG accept the device (no swap chain is made).
    #[test]
    #[ignore = "needs Intel's XeSS SDK 3.0.2 runtime in LARP_XESS_TEST_DIR and a D3D12 adapter"]
    fn the_sdk_accepts_the_adapter() {
        use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
        use windows::Win32::Graphics::Direct3D12::D3D12CreateDevice;
        let dir = PathBuf::from(std::env::var_os("LARP_XESS_TEST_DIR").expect("LARP_XESS_TEST_DIR"));
        let api = load(&dir).unwrap_or_else(|why| panic!("{why}"));
        let mut device: Option<ID3D12Device> = None;
        // SAFETY: plain device creation.
        unsafe { D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut device) }.expect("a D3D12 device");
        let device = device.unwrap();
        let (mut xell, mut fg) = (null_mut(), null_mut());
        // SAFETY: the SDK's exports on a live device; each context is destroyed.
        unsafe {
            let code = (api.xell_create)(device.as_raw(), &mut xell);
            eprintln!("xellD3D12CreateContext: {code}");
            let code = (api.create)(device.as_raw(), &mut fg);
            eprintln!("xefgSwapChainD3D12CreateContext: {code}");
            if !fg.is_null() {
                (api.destroy)(fg);
            }
            if !xell.is_null() {
                (api.xell_destroy)(xell);
            }
            assert!(code >= SUCCESS, "XeSS-FG refused the adapter: {code}");
        }
    }

    #[test]
    fn warnings_are_successes_and_errors_are_not() {
        assert!(succeeded(SUCCESS));
        assert!(succeeded(2), "XEFG_SWAPCHAIN_RESULT_WARNING_OLD_DRIVER");
        assert!(succeeded(6), "XEFG_SWAPCHAIN_RESULT_WARNING_RESOURCE_SIZES_MISMATCH");
        assert!(!succeeded(-1));
    }

    #[test]
    fn hudless_init_allows_frames_without_a_hudless_tag() {
        assert_eq!(ui_mode(true), 0); // XEFG_SWAPCHAIN_UI_MODE_AUTO
        assert_eq!(ui_mode(false), 1); // XEFG_SWAPCHAIN_UI_MODE_NONE
    }

    #[test]
    fn a_frame_whose_interface_would_be_interpolated_is_not_generated_to() {
        assert_eq!(hud_handling(false, true, || unreachable!()), Ok(false));
        assert_eq!(hud_handling(false, false, || unreachable!()), Ok(false), "no interface: nothing to keep out");
        assert_eq!(hud_handling(true, true, || true), Ok(true));
        assert!(hud_handling(true, true, || false).unwrap_err().contains("refused"));
        assert!(hud_handling(true, false, || unreachable!()).unwrap_err().contains("SetUiCompositionState"));
    }

    #[test]
    fn hud_composition_follows_input_and_retries_a_failed_toggle() {
        let mut enabled = false;
        assert_eq!(update_ui_composition(&mut enabled, false, |_| unreachable!()), Some(false));
        assert_eq!(update_ui_composition(&mut enabled, true, |on| on), Some(true));
        assert_eq!(update_ui_composition(&mut enabled, false, |_| false), None);
        assert!(enabled);
        assert_eq!(update_ui_composition(&mut enabled, false, |on| !on), Some(true));
        assert!(!enabled);
    }

    #[test]
    fn dispatch_matrices_need_sane_planes_and_field_of_view() {
        assert!(dispatch_matrices([1920, 1080], [0.1, 1000.0], 1.0).is_some());
        assert!(dispatch_matrices([1920, 1080], [1000.0, 0.1], 1.0).is_some(), "inverted depth swaps the planes");
        assert!(dispatch_matrices([1920, 1080], [0.0, 1000.0], 1.0).is_none());
        assert!(dispatch_matrices([1920, 1080], [f32::NAN, 1000.0], 1.0).is_none());
        assert!(dispatch_matrices([0, 1080], [0.1, 1000.0], 1.0).is_none());
        assert!(dispatch_matrices([1920, 1080], [0.1, 1000.0], 3.5).is_none());
    }

    #[test]
    fn resize_waits_for_confirmed_completion() {
        let mut completion = Completion::default();
        completion.work_added();
        let resize_calls = Cell::new(0);
        let resize = || resize_calls.set(resize_calls.get() + 1);
        assert_eq!(completion.after_wait(|_| false, |_| unreachable!(), resize), None);
        assert_eq!(
            completion.after_wait(|value| value == 1, |value| wait_for_fence(value, Instant::now(), || 0), resize),
            None
        );
        assert_eq!(
            completion.after_wait(|_| unreachable!(), |value| wait_for_fence(value, Instant::now(), || u64::MAX), resize),
            None
        );
        assert_eq!(resize_calls.get(), 0);
        assert_eq!(
            completion.after_wait(|_| unreachable!(), |value| wait_for_fence(value, Instant::now(), || 1), resize),
            Some(())
        );
        assert_eq!(resize_calls.get(), 1);
    }

    #[test]
    fn new_work_requires_a_new_signal_even_if_the_old_wait_is_pending() {
        let mut completion = Completion::default();
        completion.work_added();
        assert_eq!(completion.after_wait(|value| value == 1, |_| false, || unreachable!()), None::<()>);
        completion.work_added();
        assert_eq!(completion.after_wait(|value| value == 2, |value| value == 2, || ()), Some(()));
    }

    #[test]
    fn proxy_creation_falls_back_from_three_to_two_buffers() {
        let mut desc = DXGI_SWAP_CHAIN_DESC1::default();
        desc.BufferCount = 3;

        // 3 succeeds directly without retry.
        let mut tried = Vec::new();
        let ok = try_proxy_with_buffer_fallback(&desc, |d| {
            tried.push(d.BufferCount);
            Ok(d.BufferCount * 10)
        });
        assert_eq!(ok, Ok((30, 3)));
        assert_eq!(tried, vec![3]);

        // 3 refused -> retries with 2 and succeeds with applied count 2.
        tried.clear();
        let fallback_ok = try_proxy_with_buffer_fallback(&desc, |d| {
            tried.push(d.BufferCount);
            if d.BufferCount == 3 { Err("3 refused".to_owned()) } else { Ok(d.BufferCount * 10) }
        });
        assert_eq!(fallback_ok, Ok((20, 2)));
        assert_eq!(tried, vec![3, 2]);

        // Both 3 and 2 refused -> propagates final error after one fallback.
        tried.clear();
        let both_fail: Result<(u32, u32), String> = try_proxy_with_buffer_fallback(&desc, |d| {
            tried.push(d.BufferCount);
            Err(format!("{} refused", d.BufferCount))
        });
        assert_eq!(both_fail, Err("2 refused".to_owned()));
        assert_eq!(tried, vec![3, 2]);

        // 2 refused -> no redundant retry.
        desc.BufferCount = 2;
        tried.clear();
        let two_fail: Result<(u32, u32), String> = try_proxy_with_buffer_fallback(&desc, |d| {
            tried.push(d.BufferCount);
            Err("2 refused".to_owned())
        });
        assert_eq!(two_fail, Err("2 refused".to_owned()));
        assert_eq!(tried, vec![2]);
    }
}
