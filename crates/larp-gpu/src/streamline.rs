//! NVIDIA Streamline (`sl.interposer.dll` and its plugins): DLSS frame
//! generation, generated, presented and paced by Streamline itself, with
//! Reflex through Streamline as DLSS-G requires. It is how the layer does
//! DLSS frame generation ([`crate::dlssfg`]); pacing generated frames is
//! what Streamline is for, and the layer has no pacing of its own for them.
//!
//! Set up at the start of every run whose folder has the files, on a card
//! and driver that support DLSS frame generation: Streamline has to be
//! there before the swap chain is made, which is then made through
//! Streamline's factory and is Streamline's proxy (Present, GetBuffer,
//! ResizeBuffers and GetCurrentBackBufferIndex go through it), with frame
//! generation on or off. The integration is Streamline's "manual hooking":
//! the device and queues stay the system's; only the factory, and through
//! it the swap chain, are Streamline's. Where it is not set up (no files,
//! another card, an old driver) the swap chain is the system's, Reflex is
//! the driver's own ([`crate::reflex`]) and DLSS frame generation is not
//! offered.
//!
//! The files are looked for in `LARP_STREAMLINE_DIR`, else in the folder
//! `streamline` beside the program: `sl.interposer.dll` (its signature is
//! checked before it is loaded; it checks its plugins' itself), `sl.common`,
//! `sl.dlss_g`, `sl.reflex`, `sl.pcl` and the model `nvngx_dlssg.dll`.
//! Streamline sets NVIDIA's NGX up in the process with its plugin folders as
//! NGX's model folders, and the layer's own NGX set-up for DLSS upscaling
//! ([`crate::dlss`]) then finds its model only there: with Streamline up and
//! `nvngx_dlss.dll` in `LARP_DLSS_PATH` alone, NGX answers "feature not
//! found" (0xBAD00004). So `LARP_DLSS_PATH` is Streamline's second plugin
//! folder, after its own.
//!
//! Per frame of the title, at its present (`crate::dlssfg`): its camera as
//! Streamline's constants, its depth and motion vectors (the layer's copies
//! of them) and, where the title lays its interface over its picture as
//! planes of their own, its picture without them as the HUD-less colour,
//! tagged on a list of ours that runs before the present; then the present,
//! which Streamline turns into the title's frame and the generated ones,
//! each shown at its time. The frame's number is the one Reflex's markers
//! carry ([`crate::reflex`]), so the constants and the present match.

use std::ffi::{CStr, c_char, c_void};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};

use windows::Win32::Graphics::Direct3D12::{ID3D12Device, ID3D12GraphicsCommandList, ID3D12Resource};
use windows::Win32::Graphics::Dxgi::IDXGIFactory2;
use windows::core::Interface;

/// Streamline 2.14.16, the SDK these structures are from.
const SDK_VERSION: u64 = (2 << 48) | (14 << 32) | (16 << 16) | 0xfedc;

/// `sl::Result::eOk` and `sl::Result::eWarnOutOfVRAM` (Streamline 2.14.16).
const RESULT_OK: i32 = 0;
const RESULT_WARN_OUT_OF_VRAM: i32 = 39;

/// Both `slDLSSGSetOptions` and `slDLSSGGetState` still succeed and populate
/// state when returning `eWarnOutOfVRAM` (39) on tight-VRAM GPUs.
#[inline]
const fn dlssg_result_ok(result: i32) -> bool {
    result == RESULT_OK || result == RESULT_WARN_OUT_OF_VRAM
}

const FEATURE_REFLEX: u32 = 3;
const FEATURE_PCL: u32 = 4;
const FEATURE_DLSS_G: u32 = 1000;

/// `PreferenceFlags`.
const DISABLE_CL_STATE_TRACKING: u64 = 1 << 0;
const USE_MANUAL_HOOKING: u64 = 1 << 2;
/// Needed for slSetTagForFrame (tags by frame token); without it every tag is refused.
const USE_FRAME_BASED_RESOURCE_TAGGING: u64 = 1 << 7;

const BUFFER_DEPTH: u32 = 0;
const BUFFER_MOTION_VECTORS: u32 = 1;
const BUFFER_HUDLESS: u32 = 2;

/// `ResourceLifecycle::eOnlyValidNow`: Streamline copies the resource on
/// the list it is tagged with.
const ONLY_VALID_NOW: u32 = 0;

/// `DLSSGFlags::eRetainResourcesWhenOff`.
const RETAIN_RESOURCES_WHEN_OFF: u32 = 1 << 3;

const INVALID_FLOAT: f32 = f32::MAX;

#[repr(C)]
#[derive(Clone, Copy)]
struct Guid(u32, u16, u16, [u8; 8]);

/// `sl::BaseStructure`.
#[repr(C)]
struct Base {
    next: *mut c_void,
    kind: Guid,
    version: usize,
}

impl Base {
    const fn new(kind: Guid, version: usize) -> Self {
        Base { next: std::ptr::null_mut(), kind, version }
    }
}

#[repr(C)]
struct Preferences {
    base: Base,
    show_console: bool,
    log_level: u32,
    paths_to_plugins: *const *const u16,
    num_paths_to_plugins: u32,
    path_to_logs_and_data: *const u16,
    allocate_callback: *const c_void,
    release_callback: *const c_void,
    log_message_callback: Option<unsafe extern "C" fn(u32, *const c_char)>,
    flags: u64,
    features_to_load: *const u32,
    num_features_to_load: u32,
    application_id: u32,
    engine: u32,
    engine_version: *const c_char,
    project_id: *const c_char,
    render_api: u32,
}

/// `sl::AdapterInfo`.
#[repr(C)]
struct AdapterInfo {
    base: Base,
    device_luid: *mut u8,
    device_luid_size_in_bytes: u32,
    vk_physical_device: *mut c_void,
}

#[repr(C)]
struct Viewport {
    base: Base,
    value: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct Extent {
    pub top: u32,
    pub left: u32,
    pub width: u32,
    pub height: u32,
}

#[repr(C)]
struct Resource {
    base: Base,
    kind: u8,
    native: *mut c_void,
    memory: *mut c_void,
    view: *mut c_void,
    state: u32,
    width: u32,
    height: u32,
    native_format: u32,
    mip_levels: u32,
    array_layers: u32,
    gpu_virtual_address: u64,
    flags: u32,
    usage: u32,
    internal_flags: u16,
    reserved: u16,
}

#[repr(C)]
struct ResourceTag {
    base: Base,
    resource: *mut Resource,
    kind: u32,
    lifecycle: u32,
    extent: Extent,
}

/// `sl::Constants` (version 2). Matrices are row-major, without jitter.
#[repr(C)]
pub(crate) struct Constants {
    base: Base,
    pub view_to_clip: [[f32; 4]; 4],
    pub clip_to_view: [[f32; 4]; 4],
    pub clip_to_lens_clip: [[f32; 4]; 4],
    pub clip_to_prev_clip: [[f32; 4]; 4],
    pub prev_clip_to_clip: [[f32; 4]; 4],
    /// In render pixels.
    pub jitter: [f32; 2],
    pub mvec_scale: [f32; 2],
    pub pinhole_offset: [f32; 2],
    pub position: [f32; 3],
    pub up: [f32; 3],
    pub right: [f32; 3],
    pub forward: [f32; 3],
    pub near: f32,
    pub far: f32,
    /// Vertical, radians.
    pub fov: f32,
    pub aspect: f32,
    motion_vectors_invalid_value: f32,
    pub depth_inverted: u8,
    pub camera_motion_included: u8,
    pub motion_vectors_3d: u8,
    pub reset: u8,
    pub orthographic: u8,
    pub motion_vectors_dilated: u8,
    pub motion_vectors_jittered: u8,
    pub min_relative_linear_depth_object_separation: f32,
}

impl Default for Constants {
    fn default() -> Self {
        let identity = [[1.0, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0], [0.0, 0.0, 0.0, 1.0]];
        Constants {
            base: Base::new(Guid(0xdcd35ad7, 0x4e4a, 0x4bad, [0xa9, 0x0c, 0xe0, 0xc4, 0x9e, 0xb2, 0x3a, 0xfe]), 2),
            view_to_clip: identity,
            clip_to_view: identity,
            clip_to_lens_clip: identity,
            clip_to_prev_clip: identity,
            prev_clip_to_clip: identity,
            jitter: [0.0; 2],
            mvec_scale: [1.0; 2],
            pinhole_offset: [0.0; 2],
            position: [0.0; 3],
            up: [0.0, 1.0, 0.0],
            right: [1.0, 0.0, 0.0],
            forward: [0.0, 0.0, 1.0],
            near: INVALID_FLOAT,
            far: INVALID_FLOAT,
            fov: INVALID_FLOAT,
            aspect: INVALID_FLOAT,
            motion_vectors_invalid_value: INVALID_FLOAT,
            depth_inverted: 0,
            camera_motion_included: 1,
            motion_vectors_3d: 0,
            reset: 0,
            orthographic: 0,
            motion_vectors_dilated: 0,
            motion_vectors_jittered: 0,
            min_relative_linear_depth_object_separation: 40.0,
        }
    }
}

/// `sl::DLSSGOptions` (version 5).
#[repr(C)]
struct DlssgOptions {
    base: Base,
    mode: u32,
    num_frames_to_generate: u32,
    flags: u32,
    dynamic_res_width: u32,
    dynamic_res_height: u32,
    num_back_buffers: u32,
    mvec_depth_width: u32,
    mvec_depth_height: u32,
    color_width: u32,
    color_height: u32,
    color_buffer_format: u32,
    mvec_buffer_format: u32,
    depth_buffer_format: u32,
    hudless_buffer_format: u32,
    ui_buffer_format: u32,
    on_error_callback: *const c_void,
    reserved15: u8,
    queue_parallelism_mode: u32,
    enable_user_interface_recomposition: u8,
    dynamic_target_frame_rate: f32,
}

/// `sl::DLSSGState` (version 4).
#[repr(C)]
struct DlssgState {
    base: Base,
    estimated_vram_usage_in_bytes: u64,
    status: u32,
    min_width_or_height: u32,
    num_frames_actually_presented: u32,
    num_frames_to_generate_max: u32,
    reserved4: u8,
    is_vsync_support_available: u8,
    inputs_processing_completion_fence: *mut c_void,
    last_present_inputs_processing_completion_fence_value: u64,
    is_dynamic_mfg_supported: u8,
}

/// `sl::ReflexOptions`.
#[repr(C)]
struct ReflexOptions {
    base: Base,
    mode: u32,
    frame_limit_us: u32,
    use_markers_to_optimize: bool,
    virtual_key: u16,
    id_thread: u32,
}

const _: () = {
    assert!(size_of::<Base>() == 32);
    assert!(size_of::<Preferences>() == 144);
    assert!(size_of::<Viewport>() == 40);
    assert!(size_of::<AdapterInfo>() == 56);
    assert!(size_of::<Resource>() == 112);
    assert!(size_of::<ResourceTag>() == 64);
    assert!(size_of::<Constants>() == 456);
    assert!(size_of::<DlssgOptions>() == 120);
    assert!(size_of::<DlssgState>() == 88);
    assert!(size_of::<ReflexOptions>() == 48);
};

type Token = *const c_void;

struct Api {
    upgrade_interface: unsafe extern "C" fn(*mut *mut c_void) -> i32,
    new_frame_token: unsafe extern "C" fn(*mut Token, *const u32) -> i32,
    set_constants: unsafe extern "C" fn(*const Constants, Token, *const Viewport) -> i32,
    set_tag_for_frame: unsafe extern "C" fn(Token, *const Viewport, *const ResourceTag, u32, *mut c_void) -> i32,
    dlssg_set_options: unsafe extern "C" fn(*const Viewport, *const DlssgOptions) -> i32,
    dlssg_get_state: unsafe extern "C" fn(*const Viewport, *mut DlssgState, *const DlssgOptions) -> i32,
    reflex_set_options: unsafe extern "C" fn(*const ReflexOptions) -> i32,
    reflex_sleep: unsafe extern "C" fn(Token) -> i32,
    pcl_set_marker: unsafe extern "C" fn(u32, Token) -> i32,
    free_resources: Option<unsafe extern "C" fn(u32, *const Viewport) -> i32>,
    shutdown: unsafe extern "C" fn() -> i32,
}

// SAFETY: function pointers into a library loaded for the whole run.
unsafe impl Send for Api {}
unsafe impl Sync for Api {}

static API: OnceLock<Result<Api, String>> = OnceLock::new();
static SHUT_DOWN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static SL_SHUTDOWN_CALLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static DLSSG_EVER_SET: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Outcome of a bounded pre-exit GPU idle wait.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DrainStatus {
    /// Target work completed on a live (non-removed) device.
    Idle,
    /// Timeout expired or synchronization call failed while device was not known removed.
    TimedOut,
    /// Host D3D12 device was removed (`DXGI_ERROR_DEVICE_REMOVED` / `u64::MAX` fence).
    Removed,
}

struct CallGateState {
    shutting_down: bool,
    in_flight: usize,
}

/// Synchronizes external Streamline callers (`reflex_sleep`, `marker`, etc.)
/// with pre-exit teardown so `slFreeResources` / `slShutdown` never run while
/// another thread is executing inside the Streamline interposer.
struct CallGate {
    state: std::sync::Mutex<CallGateState>,
    idle: std::sync::Condvar,
}

struct CallGuard<'a> {
    gate: &'a CallGate,
}

impl Drop for CallGuard<'_> {
    fn drop(&mut self) {
        let mut s = self.gate.state.lock().unwrap_or_else(|e| e.into_inner());
        s.in_flight = s.in_flight.saturating_sub(1);
        if s.in_flight == 0 && s.shutting_down {
            self.gate.idle.notify_all();
        }
    }
}

impl CallGate {
    const fn new() -> Self {
        Self {
            state: std::sync::Mutex::new(CallGateState { shutting_down: false, in_flight: 0 }),
            idle: std::sync::Condvar::new(),
        }
    }

    fn enter(&self) -> Option<CallGuard<'_>> {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.shutting_down {
            return None;
        }
        s.in_flight += 1;
        Some(CallGuard { gate: self })
    }

    fn mark_shut_down(&self) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.shutting_down = true;
    }

    fn begin_shutdown(&self, timeout: std::time::Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.shutting_down = true;
        while s.in_flight > 0 {
            let Some(rem) = deadline.checked_duration_since(std::time::Instant::now()) else {
                return false;
            };
            if rem.is_zero() {
                return false;
            }
            let (guard, _) = self.idle.wait_timeout(s, rem).unwrap_or_else(|e| e.into_inner());
            s = guard;
        }
        true
    }
}

static CALL_GATE: CallGate = CallGate::new();

struct ApiGuard {
    _call: CallGuard<'static>,
    api: &'static Api,
}

impl ApiGuard {
    fn api(&self) -> &'static Api {
        self.api
    }
}

fn is_active_given(initialized: bool, shut_down: bool) -> bool {
    initialized && !shut_down
}

/// Whether Streamline is set up: the swap chain is its proxy, Reflex goes
/// through it and DLSS frame generation is there. Returns `false` once
/// pre-exit shutdown has run.
pub fn active() -> bool {
    is_active_given(matches!(API.get(), Some(Ok(_))), SHUT_DOWN.load(std::sync::atomic::Ordering::Acquire))
}

fn enter_api() -> Option<ApiGuard> {
    if SHUT_DOWN.load(std::sync::atomic::Ordering::Acquire) {
        return None;
    }
    let call = CALL_GATE.enter()?;
    let api = API.get()?.as_ref().ok()?;
    Some(ApiGuard { _call: call, api })
}

/// For the settings menu and the log: why Streamline is not set up, if it
/// is not.
pub fn status() -> Option<String> {
    match API.get() {
        Some(Err(why)) => Some(why.clone()),
        _ => None,
    }
}

/// Leaves Streamline out of the run (`why`, for [`status`]): another owner
/// of the swap chain was asked for at the start (`crate::xefg`).
pub(crate) fn left_out(why: String) {
    tracing::info!("Streamline: left out ({why})");
    let _ = API.set(Err(why));
}

/// Sets Streamline up for `device`: right after the host device is made,
/// before any swap chain.
pub(crate) fn init(device: &ID3D12Device) {
    let found = API.get_or_init(|| load(device));
    match found {
        Ok(_) => tracing::info!(
            "Streamline: on; DLSS frame generation and Reflex go through it, the swap chain is its proxy"
        ),
        Err(why) => tracing::info!(
            "Streamline: not set up ({why}); no DLSS frame generation, Reflex is the driver's own, the swap chain \
             the system's"
        ),
    }
}

/// Resolves the Streamline plugin folder: explicit `LARP_STREAMLINE_DIR`, else
/// the first of `streamline\` and `bin\streamline\` beside `larp.exe` containing
/// `sl.interposer.dll` (falling back to `streamline\` so missing-file errors stay clear).
fn resolve_folder(env_sl: Option<&std::ffi::OsStr>, exe_dir: Option<&std::path::Path>) -> Option<std::path::PathBuf> {
    if let Some(dir) = env_sl.filter(|d| !d.is_empty()) {
        return Some(dir.into());
    }
    let exe_dir = exe_dir?;
    let candidates = [exe_dir.join("streamline"), exe_dir.join("bin").join("streamline")];
    if let Some(found) = candidates.iter().find(|p| p.join("sl.interposer.dll").is_file()) {
        return Some(found.clone());
    }
    Some(candidates[0].clone())
}

/// The folder of Streamline's files.
fn folder() -> Option<std::path::PathBuf> {
    let exe_dir = std::env::current_exe().ok().and_then(|p| p.parent().map(std::path::Path::to_path_buf));
    resolve_folder(std::env::var_os("LARP_STREAMLINE_DIR").as_deref(), exe_dir.as_deref())
}

/// Resolves the secondary DLSS plugin folder for Streamline: explicit
/// `LARP_DLSS_PATH`, else the first of `dlss\` and `bin\dlss\` beside `larp.exe`
/// containing `nvngx_dlss.dll` or `nvngx_dlssd.dll`, else the first existing one.
fn resolve_dlss_plugin_dir(
    env_dlss: Option<&std::ffi::OsStr>,
    exe_dir: Option<&std::path::Path>,
) -> Option<std::ffi::OsString> {
    if let Some(dir) = env_dlss.filter(|d| !d.is_empty()) {
        return Some(dir.to_owned());
    }
    let exe_dir = exe_dir?;
    let candidates = [exe_dir.join("dlss"), exe_dir.join("bin").join("dlss")];
    let has_model = |p: &std::path::Path| p.join("nvngx_dlss.dll").is_file() || p.join("nvngx_dlssd.dll").is_file();
    candidates
        .iter()
        .find(|p| has_model(p))
        .or_else(|| candidates.iter().find(|p| p.is_dir()))
        .map(|p| p.as_os_str().to_owned())
}

fn normalize_windows_dir_key(path: &std::ffi::OsStr) -> String {
    let normalized = path.to_string_lossy().replace('/', "\\");
    let trimmed = normalized.trim_end_matches('\\');
    if trimmed.is_empty() || (trimmed.len() == 2 && trimmed.as_bytes()[1] == b':') {
        normalized.to_ascii_lowercase()
    } else {
        trimmed.to_ascii_lowercase()
    }
}

fn plugin_search_paths(dir: &std::path::Path, dlss: Option<&std::ffi::OsStr>) -> Vec<std::ffi::OsString> {
    let mut paths = vec![dir.as_os_str().to_os_string()];
    if let Some(dlss) = dlss
        && normalize_windows_dir_key(dlss) != normalize_windows_dir_key(dir.as_os_str())
    {
        paths.push(dlss.to_os_string());
    }
    paths
}

fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    s.encode_wide().chain(Some(0)).collect()
}

/// Cap on remembered Streamline error keys so a message carrying a changing
/// counter or address cannot grow the table without bound over a long run.
const MAX_LOG_DEDUP_ENTRIES: usize = 256;

struct LogDedup {
    seen: Vec<String>,
}

impl LogDedup {
    const fn new() -> Self {
        Self { seen: Vec::new() }
    }

    /// Returns `true` when `log_key(text)` is not currently in the bounded LRU
    /// cache (recording it and evicting the least-recently-seen entry when full),
    /// and `false` on repeats.
    fn should_log(&mut self, text: &str) -> bool {
        let key = log_key(text);
        if let Some(pos) = self.seen.iter().position(|s| s == key) {
            if pos + 1 < self.seen.len() {
                self.seen[pos..].rotate_left(1);
            }
            return false;
        }
        if self.seen.len() == MAX_LOG_DEDUP_ENTRIES {
            self.seen.remove(0);
        }
        self.seen.push(key.to_owned());
        true
    }
}

fn split_bracket(s: &str) -> Option<(&str, &str)> {
    s.strip_prefix('[')?.split_once(']')
}

fn is_wall_clock_tag(tag: &str) -> bool {
    tag.as_bytes().first().is_some_and(u8::is_ascii_digit)
        && tag.bytes().all(|b| b.is_ascii_digit() || matches!(b, b'-' | b':' | b'.' | b'/' | b' '))
        && tag.bytes().any(|b| matches!(b, b'-' | b':'))
}

fn is_level_tag(tag: &str) -> bool {
    ["error", "warn", "warning", "info", "debug", "verbose"]
        .iter()
        .any(|s| tag.eq_ignore_ascii_case(s))
}

/// Streamline elapsed timers (`0s:000ms:693us`, `2014s:799ms:415us`).
fn is_elapsed_tag(tag: &str) -> bool {
    let mut parts = tag.split(':');
    let (Some(sec), Some(ms), Some(us), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    let digits_with_suffix = |part: &str, suffix: &str| {
        part.strip_suffix(suffix)
            .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
    };
    digits_with_suffix(sec, "s") && digits_with_suffix(ms, "ms") && digits_with_suffix(us, "us")
}

/// Strips Streamline's per-call bracketed header fields in order:
/// optional wall-clock timestamp, `[streamline]`, optional severity,
/// optional `[tid:...]`, and optional elapsed timer (`[Xs:Yms:Zus]`).
/// Everything after the header is preserved verbatim as the deduplication key.
fn log_key(text: &str) -> &str {
    let mut rest = text.trim_start();
    while let Some((tag, after)) = split_bracket(rest)
        && is_wall_clock_tag(tag)
    {
        rest = after.trim_start();
    }
    let Some((tag, after)) = split_bracket(rest) else {
        return text;
    };
    if !tag.eq_ignore_ascii_case("streamline") {
        return text;
    }
    rest = after.trim_start();

    if let Some((tag, after)) = split_bracket(rest)
        && is_level_tag(tag)
    {
        rest = after.trim_start();
    }
    if let Some((tag, after)) = split_bracket(rest)
        && tag.as_bytes().get(..4).is_some_and(|p| p.eq_ignore_ascii_case(b"tid:"))
    {
        rest = after.trim_start();
    }
    if let Some((tag, after)) = split_bracket(rest)
        && is_elapsed_tag(tag)
    {
        rest = after.trim_start();
    }
    rest
}

fn log_error_once(text: &str) -> bool {
    use std::sync::Mutex;
    static SEEN: Mutex<LogDedup> = Mutex::new(LogDedup::new());
    SEEN.lock().unwrap_or_else(|e| e.into_inner()).should_log(text)
}

fn contains_ascii_icase(haystack: &str, needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack.as_bytes().windows(needle.len()).any(|w| w.eq_ignore_ascii_case(needle))
}

/// Whether `haystack` contains `needle` (ASCII case-insensitive) as a
/// standalone hex token (not embedded inside a longer hexadecimal number).
fn contains_hex_token_icase(haystack: &str, needle: &[u8]) -> bool {
    let bytes = haystack.as_bytes();
    if needle.is_empty() || bytes.len() < needle.len() {
        return false;
    }
    for i in 0..=bytes.len() - needle.len() {
        if bytes[i..i + needle.len()].eq_ignore_ascii_case(needle) {
            let prev_hex = i > 0 && bytes[i - 1].is_ascii_hexdigit();
            let next_hex = i + needle.len() < bytes.len() && bytes[i + needle.len()].is_ascii_hexdigit();
            if !prev_hex && !next_hex {
                return true;
            }
        }
    }
    false
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NgxLogHint {
    /// `0xBAD00005` (`NVSDK_NGX_Result_FAIL_InvalidParameter`).
    InvalidParameter,
    /// `0xBAD0000C` (`NVSDK_NGX_Result_FAIL_OutOfDate`).
    OutOfDate,
}

/// Classifies a Streamline log line mentioning NGX `0xBAD00005`
/// (`NVSDK_NGX_Result_FAIL_InvalidParameter`) or `0xBAD0000C`
/// (`NVSDK_NGX_Result_FAIL_OutOfDate`).
fn classify_ngx_log_hint(text: &str) -> Option<NgxLogHint> {
    if contains_hex_token_icase(text, b"bad0000c") || contains_ascii_icase(text, b"fail_outofdate") {
        Some(NgxLogHint::OutOfDate)
    } else if contains_hex_token_icase(text, b"bad00005") || contains_ascii_icase(text, b"fail_invalidparameter") {
        Some(NgxLogHint::InvalidParameter)
    } else {
        None
    }
}

unsafe extern "C" fn log_message(kind: u32, message: *const c_char) {
    if message.is_null() {
        return;
    }
    // SAFETY: Streamline's terminated message, for the call.
    let text = unsafe { CStr::from_ptr(message) }.to_string_lossy();
    let text = text.trim_end();
    match kind {
        2 => {
            if log_error_once(text) {
                tracing::error!("Streamline: {text} (repeats suppressed)");
            }
        }
        1 => tracing::warn!("Streamline: {text}"),
        _ => tracing::debug!("Streamline: {text}"),
    }
    match classify_ngx_log_hint(text) {
        Some(NgxLogHint::InvalidParameter) => {
            static INVALID_PARAM_SAID: AtomicBool = AtomicBool::new(false);
            if !INVALID_PARAM_SAID.swap(true, Relaxed) {
                tracing::warn!(
                    "Streamline reported NGX 0xbad00005 (NVSDK_NGX_Result_FAIL_InvalidParameter): this can occur when \
                     nvngx_dlss.dll and nvngx_dlssg.dll (or Streamline) come from mismatched DLSS versions or receive \
                     incompatible parameters; check that both DLLs are from a matching release (said once)"
                );
            }
        }
        Some(NgxLogHint::OutOfDate) => {
            static OUT_OF_DATE_SAID: AtomicBool = AtomicBool::new(false);
            if !OUT_OF_DATE_SAID.swap(true, Relaxed) {
                tracing::warn!(
                    "Streamline reported NGX 0xbad0000c (NVSDK_NGX_Result_FAIL_OutOfDate): nvngx_dlss.dll, \
                     nvngx_dlssg.dll, or the GPU driver is out of date; update both DLLs and the driver to a \
                     matching release (said once)"
                );
            }
        }
        None => {}
    }
}

fn load(device: &ID3D12Device) -> Result<Api, String> {
    use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    let dir = folder().ok_or("no folder for its files")?;
    let interposer = dir.join("sl.interposer.dll");
    if !interposer.is_file() {
        return Err(format!("no {}", interposer.display()));
    }
    verify_signature(&interposer)?;
    let path = wide(interposer.as_os_str());
    // SAFETY: a terminated full path to a signed library.
    let module = unsafe { LoadLibraryW(path.as_ptr()) };
    if module.is_null() {
        return Err(format!("{} would not load", interposer.display()));
    }
    let export = |name: &CStr| {
        // SAFETY: a loaded module and a terminated name.
        unsafe { GetProcAddress(module, name.as_ptr().cast()) }
            .map(|f| f as *mut c_void)
            .ok_or_else(|| format!("sl.interposer.dll has no {}", name.to_string_lossy()))
    };
    type Init = unsafe extern "C" fn(*const Preferences, u64) -> i32;
    type SetDevice = unsafe extern "C" fn(*mut c_void) -> i32;
    type FeatureFunction = unsafe extern "C" fn(u32, *const c_char, *mut *mut c_void) -> i32;
    type FeatureSupported = unsafe extern "C" fn(u32, *const AdapterInfo) -> i32;
    type Shutdown = unsafe extern "C" fn() -> i32;
    type FreeResources = unsafe extern "C" fn(u32, *const Viewport) -> i32;
    // SAFETY: each export is Streamline's function of that name, with its
    // signature from the SDK's `sl_core_api.h`.
    let free_resources = export(c"slFreeResources")
        .ok()
        .map(|f| unsafe { std::mem::transmute::<*mut c_void, FreeResources>(f) });
    let (sl_init, shutdown, supported, set_device, feature_function, upgrade_interface, new_frame_token, set_constants, set_tag_for_frame) = unsafe {
        (
            std::mem::transmute::<*mut c_void, Init>(export(c"slInit")?),
            std::mem::transmute::<*mut c_void, Shutdown>(export(c"slShutdown")?),
            std::mem::transmute::<*mut c_void, FeatureSupported>(export(c"slIsFeatureSupported")?),
            std::mem::transmute::<*mut c_void, SetDevice>(export(c"slSetD3DDevice")?),
            std::mem::transmute::<*mut c_void, FeatureFunction>(export(c"slGetFeatureFunction")?),
            std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*mut *mut c_void) -> i32>(export(c"slUpgradeInterface")?),
            std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*mut Token, *const u32) -> i32>(export(c"slGetNewFrameToken")?),
            std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*const Constants, Token, *const Viewport) -> i32>(export(
                c"slSetConstants",
            )?),
            std::mem::transmute::<*mut c_void, unsafe extern "C" fn(Token, *const Viewport, *const ResourceTag, u32, *mut c_void) -> i32>(
                export(c"slSetTagForFrame")?,
            ),
        )
    };
    // Kept for the run: Streamline may read the preferences' strings later.
    // Its own folder first, then DLSS's (explicit `LARP_DLSS_PATH`, else
    // `dlss\` or `bin\dlss\` beside `larp.exe`), deduplicated when identical.
    let exe_dir = std::env::current_exe().ok().and_then(|p| p.parent().map(std::path::Path::to_path_buf));
    let dlss = resolve_dlss_plugin_dir(std::env::var_os("LARP_DLSS_PATH").as_deref(), exe_dir.as_deref());
    let paths: &'static [*const u16] = Box::leak(
        plugin_search_paths(&dir, dlss.as_deref())
            .into_iter()
            .map(|p| Box::leak(wide(&p).into_boxed_slice()).as_ptr())
            .collect::<Vec<_>>()
            .into_boxed_slice(),
    );
    let features: &'static [u32; 3] = &[FEATURE_DLSS_G, FEATURE_REFLEX, FEATURE_PCL];
    let preferences = Preferences {
        base: Base::new(Guid(0x1ca10965, 0xbf8e, 0x432b, [0x8d, 0xa1, 0x67, 0x16, 0xd8, 0x79, 0xfb, 0x14]), 1),
        show_console: false,
        log_level: 1,
        paths_to_plugins: paths.as_ptr(),
        num_paths_to_plugins: paths.len() as u32,
        path_to_logs_and_data: std::ptr::null(),
        allocate_callback: std::ptr::null(),
        release_callback: std::ptr::null(),
        log_message_callback: Some(log_message),
        // No over-the-air updates: only the signed files in the folder.
        flags: USE_MANUAL_HOOKING | DISABLE_CL_STATE_TRACKING | USE_FRAME_BASED_RESOURCE_TAGGING,
        features_to_load: features.as_ptr(),
        num_features_to_load: features.len() as u32,
        application_id: 0,
        engine: 0,
        engine_version: c"1.0".as_ptr(),
        project_id: c"6f1a7c9e-2b54-4d3f-9a1e-7c2d5b8e4f31".as_ptr(),
        render_api: 1,
    };
    // SAFETY: preferences of the SDK's layout, alive for the call (its
    // pointers for the run).
    let result = unsafe { sl_init(&preferences, SDK_VERSION) };
    if result != 0 {
        return Err(format!("slInit: result {result} (sl_result.h)"));
    }
    // From here Streamline is initialised: all of it is there, or it is
    // shut down again and the run goes on without it.
    let set_up = || -> Result<Api, String> {
        // Frame generation on this card, system and driver, before anything
        // is made for it: the card the host device is on.
        // SAFETY: the host device.
        let mut luid = unsafe { device.GetAdapterLuid() };
        let adapter = AdapterInfo {
            base: Base::new(Guid(0x0677315f, 0xa746, 0x4492, [0x9f, 0x42, 0xcb, 0x61, 0x42, 0xc9, 0xc3, 0xd4]), 1),
            device_luid: std::ptr::from_mut(&mut luid).cast(),
            device_luid_size_in_bytes: size_of_val(&luid) as u32,
            vk_physical_device: std::ptr::null_mut(),
        };
        // SAFETY: an adapter description of the SDK's layout, alive for the call.
        let result = unsafe { supported(FEATURE_DLSS_G, &adapter) };
        if result != 0 {
            return Err(format!(
                "DLSS frame generation is not supported here: slIsFeatureSupported result {result} (sl_result.h: 2 the \
                 driver is too old, 3 the system is, 4 hardware-accelerated GPU scheduling is off, 6 or 7 not on this \
                 card)"
            ));
        }
        // SAFETY: the host device, which lives as long as the process.
        let result = unsafe { set_device(device.as_raw()) };
        if result != 0 {
            return Err(format!("slSetD3DDevice: result {result}"));
        }
        let function = |feature: u32, name: &CStr| {
            let mut f = std::ptr::null_mut();
            // SAFETY: a feature number, a terminated name and the out pointer.
            let result = unsafe { feature_function(feature, name.as_ptr(), &mut f) };
            if result != 0 || f.is_null() {
                Err(format!("{}: result {result} (is its plugin in the folder?)", name.to_string_lossy()))
            } else {
                Ok(f)
            }
        };
        // SAFETY: each is the feature's function of that name, with its
        // signature from the SDK's `sl_dlss_g.h`, `sl_reflex.h` and `sl_pcl.h`.
        let api = unsafe {
            Api {
                upgrade_interface,
                new_frame_token,
                set_constants,
                set_tag_for_frame,
                dlssg_set_options: std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*const Viewport, *const DlssgOptions) -> i32>(
                    function(FEATURE_DLSS_G, c"slDLSSGSetOptions")?,
                ),
                dlssg_get_state: std::mem::transmute::<
                    *mut c_void,
                    unsafe extern "C" fn(*const Viewport, *mut DlssgState, *const DlssgOptions) -> i32,
                >(function(FEATURE_DLSS_G, c"slDLSSGGetState")?),
                reflex_set_options: std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*const ReflexOptions) -> i32>(function(
                    FEATURE_REFLEX,
                    c"slReflexSetOptions",
                )?),
                reflex_sleep: std::mem::transmute::<*mut c_void, unsafe extern "C" fn(Token) -> i32>(function(
                    FEATURE_REFLEX,
                    c"slReflexSleep",
                )?),
                pcl_set_marker: std::mem::transmute::<*mut c_void, unsafe extern "C" fn(u32, Token) -> i32>(function(
                    FEATURE_PCL,
                    c"slPCLSetMarker",
                )?),
                free_resources,
                shutdown,
            }
        };
        Ok(api)
    };
    let api = set_up();
    if api.is_err() {
        // SAFETY: Streamline's own shutdown, after its init; nothing of ours holds anything of it.
        unsafe { shutdown() };
    }
    api
}

/// Checks the Authenticode signature of `path` (`WinVerifyTrust`, no
/// prompt, no revocation lookup).
fn verify_signature(path: &std::path::Path) -> Result<(), String> {
    #[repr(C)]
    struct FileInfo {
        size: u32,
        path: *const u16,
        file: *mut c_void,
        subject: *const Guid,
    }
    #[repr(C)]
    struct TrustData {
        size: u32,
        policy_callback_data: *mut c_void,
        sip_client_data: *mut c_void,
        ui_choice: u32,
        revocation_checks: u32,
        union_choice: u32,
        file: *mut FileInfo,
        state_action: u32,
        state_data: *mut c_void,
        url_reference: *const u16,
        provider_flags: u32,
        ui_context: u32,
        signature_settings: *mut c_void,
    }
    #[link(name = "wintrust")]
    unsafe extern "system" {
        fn WinVerifyTrust(window: *mut c_void, action: *const Guid, data: *mut TrustData) -> i32;
    }
    const GENERIC_VERIFY_V2: Guid = Guid(0x00aac56b, 0xcd44, 0x11d0, [0x8c, 0xc2, 0x00, 0xc0, 0x4f, 0xc2, 0x95, 0xee]);
    let name = wide(path.as_os_str());
    let mut file = FileInfo { size: size_of::<FileInfo>() as u32, path: name.as_ptr(), file: std::ptr::null_mut(), subject: std::ptr::null() };
    let mut data = TrustData {
        size: size_of::<TrustData>() as u32,
        policy_callback_data: std::ptr::null_mut(),
        sip_client_data: std::ptr::null_mut(),
        ui_choice: 2,        // WTD_UI_NONE
        revocation_checks: 0, // WTD_REVOKE_NONE
        union_choice: 1,     // WTD_CHOICE_FILE
        file: &mut file,
        state_action: 1, // WTD_STATEACTION_VERIFY
        state_data: std::ptr::null_mut(),
        url_reference: std::ptr::null(),
        provider_flags: 0x10, // WTD_REVOCATION_CHECK_NONE
        ui_context: 0,
        signature_settings: std::ptr::null_mut(),
    };
    // SAFETY: structures of the layouts `wintrust.h` gives, alive for the
    // calls; the state is closed again.
    let status = unsafe {
        let status = WinVerifyTrust(std::ptr::null_mut(), &GENERIC_VERIFY_V2, &mut data);
        data.state_action = 2; // WTD_STATEACTION_CLOSE
        WinVerifyTrust(std::ptr::null_mut(), &GENERIC_VERIFY_V2, &mut data);
        status
    };
    if status != 0 {
        return Err(format!("{} is not validly signed (WinVerifyTrust {:#010x})", path.display(), status as u32));
    }
    Ok(())
}

/// `factory` as Streamline's proxy, through which the swap chain is made;
/// `None` without Streamline or if it refused.
pub(crate) fn upgrade_factory(factory: &IDXGIFactory2) -> Option<IDXGIFactory2> {
    let guard = enter_api()?;
    let api = guard.api();
    // The proxy takes over this reference.
    let mut raw = factory.clone().into_raw();
    // SAFETY: a DXGI factory's pointer with a reference of its own.
    let result = unsafe { (api.upgrade_interface)(&mut raw) };
    // SAFETY: on success the proxy, else the factory, each with that reference.
    let upgraded = unsafe { IDXGIFactory2::from_raw(raw) };
    if result != 0 {
        tracing::error!(result, "Streamline: slUpgradeInterface refused the factory; the swap chain is the system's and DLSS frame generation shows no frames of its own");
        return None;
    }
    Some(upgraded)
}

fn token(api: &Api, frame: u64) -> Option<Token> {
    let index = frame as u32;
    let mut token: Token = std::ptr::null();
    // SAFETY: the out pointer and the frame's number.
    let result = unsafe { (api.new_frame_token)(&mut token, &index) };
    (result == 0 && !token.is_null()).then_some(token)
}

fn viewport() -> Viewport {
    Viewport { base: Base::new(Guid(0x171b6435, 0x9b3c, 0x4fc8, [0x99, 0x94, 0xfb, 0xe5, 0x25, 0x69, 0xaa, 0xa4]), 1), value: 0 }
}

/// Results other than success, said once each per call.
fn said(call: &'static str, result: i32) {
    use std::sync::Mutex;
    static SAID: Mutex<Vec<(&str, i32)>> = Mutex::new(Vec::new());
    if result == 0 {
        return;
    }
    let mut seen = SAID.lock().unwrap_or_else(|e| e.into_inner());
    if !seen.contains(&(call, result)) {
        seen.push((call, result));
        tracing::warn!(result, "Streamline: {call} did not succeed (sl_result.h; said once per result)");
    }
}

fn reflex_mode_with(api: &Api, mode: u32) -> bool {
    let options = ReflexOptions {
        base: Base::new(Guid(0xf03af81a, 0x6d0b, 0x4902, [0xa6, 0x51, 0xc4, 0x96, 0x5e, 0x21, 0x54, 0x34]), 1),
        mode,
        frame_limit_us: 0,
        use_markers_to_optimize: true,
        virtual_key: 0,
        id_thread: 0,
    };
    // SAFETY: options of the SDK's layout, alive for the call.
    let result = unsafe { (api.reflex_set_options)(&options) };
    said("slReflexSetOptions", result);
    result == 0
}

/// Reflex's mode through Streamline: 0 off, 1 low latency, 2 with boost.
/// False if Streamline refused it.
pub(crate) fn reflex_mode(mode: u32) -> bool {
    let Some(guard) = enter_api() else { return false };
    reflex_mode_with(guard.api(), mode)
}

/// Reflex's sleep before the simulation of frame `frame`.
pub(crate) fn reflex_sleep(frame: u64) -> bool {
    let Some(guard) = enter_api() else { return false };
    let api = guard.api();
    let Some(token) = token(api, frame) else { return false };
    // SAFETY: a token Streamline gave.
    let result = unsafe { (api.reflex_sleep)(token) };
    said("slReflexSleep", result);
    result == 0
}

/// A latency marker (`PCLMarker`: 0 simulation start .. 5 present end) for
/// frame `frame`.
pub(crate) fn marker(kind: u32, frame: u64) -> bool {
    let Some(guard) = enter_api() else { return false };
    let api = guard.api();
    let Some(token) = token(api, frame) else { return false };
    // SAFETY: a marker of the enum and a token Streamline gave.
    let result = unsafe { (api.pcl_set_marker)(kind, token) };
    said("slPCLSetMarker", result);
    result == 0
}

/// The camera of frame `frame`.
pub(crate) fn set_constants(frame: u64, constants: &Constants) -> bool {
    let Some(guard) = enter_api() else { return false };
    let api = guard.api();
    let Some(token) = token(api, frame) else { return false };
    let viewport = viewport();
    // SAFETY: constants of the SDK's layout and a token Streamline gave.
    let result = unsafe { (api.set_constants)(constants, token, &viewport) };
    said("slSetConstants", result);
    result == 0
}

/// One of frame `frame`'s inputs: a texture of ours in legacy state
/// `state`, and the part of it the frame uses.
pub(crate) struct Tag<'a> {
    pub texture: &'a ID3D12Resource,
    pub state: u32,
    pub extent: Extent,
}

/// Tags frame `frame`'s depth, motion vectors and (if there is one) its
/// HUD-less picture on `list`, which runs before its present: Streamline
/// copies each there.
pub(crate) fn tag(frame: u64, list: &ID3D12GraphicsCommandList, depth: Tag, vectors: Tag, hudless: Option<Tag>) -> bool {
    let Some(guard) = enter_api() else { return false };
    let api = guard.api();
    let Some(token) = token(api, frame) else { return false };
    let resource = |t: &Tag| {
        // SAFETY: a live texture of ours.
        let desc = unsafe { t.texture.GetDesc() };
        Resource {
            base: Base::new(Guid(0x3a9d70cf, 0x2418, 0x4b72, [0x83, 0x91, 0x13, 0xf8, 0x72, 0x1c, 0x72, 0x61]), 1),
            kind: 0,
            native: t.texture.as_raw(),
            memory: std::ptr::null_mut(),
            view: std::ptr::null_mut(),
            state: t.state,
            width: desc.Width as u32,
            height: desc.Height,
            native_format: desc.Format.0 as u32,
            mip_levels: u32::from(desc.MipLevels),
            array_layers: u32::from(desc.DepthOrArraySize),
            gpu_virtual_address: 0,
            flags: desc.Flags.0 as u32,
            usage: 0,
            internal_flags: 0,
            reserved: 0,
        }
    };
    let mut resources: Vec<(Resource, u32, Extent)> =
        vec![(resource(&depth), BUFFER_DEPTH, depth.extent), (resource(&vectors), BUFFER_MOTION_VECTORS, vectors.extent)];
    if let Some(h) = &hudless {
        resources.push((resource(h), BUFFER_HUDLESS, h.extent));
    }
    let tags: Vec<ResourceTag> = resources
        .iter_mut()
        .map(|(r, kind, extent)| ResourceTag {
            base: Base::new(Guid(0x4c6a5aad, 0xb445, 0x496c, [0x87, 0xff, 0x1a, 0xf3, 0x84, 0x5b, 0xe6, 0x53]), 1),
            resource: r,
            kind: *kind,
            lifecycle: ONLY_VALID_NOW,
            extent: *extent,
        })
        .collect();
    let viewport = viewport();
    // SAFETY: tags of the SDK's layout over resources alive for the call;
    // an open list of ours.
    let result = unsafe { (api.set_tag_for_frame)(token, &viewport, tags.as_ptr(), tags.len() as u32, list.as_raw()) };
    said("slSetTagForFrame", result);
    result == 0
}

/// The DLSS-G options last given: 0 for none yet, else 1 + mode * 8 +
/// frames generated.
static GIVEN: AtomicU32 = AtomicU32::new(0);

const fn dlssg_flags(retain_when_off: bool) -> u32 {
    if retain_when_off { RETAIN_RESOURCES_WHEN_OFF } else { 0 }
}

fn dlssg_set_with(api: &Api, on: bool, count: u32, retain_when_off: bool) -> bool {
    let key = 1 + u32::from(on) * 8 + count;
    if retain_when_off && GIVEN.load(Relaxed) == key {
        return true;
    }
    let options = DlssgOptions {
        base: Base::new(Guid(0xfac5f1cb, 0x2dfd, 0x4f36, [0xa1, 0xe6, 0x3a, 0x9e, 0x86, 0x52, 0x56, 0xc5]), 5),
        mode: u32::from(on),
        num_frames_to_generate: count.max(1),
        flags: dlssg_flags(retain_when_off),
        dynamic_res_width: 0,
        dynamic_res_height: 0,
        num_back_buffers: 0,
        mvec_depth_width: 0,
        mvec_depth_height: 0,
        color_width: 0,
        color_height: 0,
        color_buffer_format: 0,
        mvec_buffer_format: 0,
        depth_buffer_format: 0,
        hudless_buffer_format: 0,
        ui_buffer_format: 0,
        on_error_callback: std::ptr::null(),
        reserved15: 2,
        queue_parallelism_mode: 0,
        enable_user_interface_recomposition: 0,
        dynamic_target_frame_rate: 0.0,
    };
    let viewport = viewport();
    // SAFETY: options of the SDK's layout, alive for the call.
    let result = unsafe { (api.dlssg_set_options)(&viewport, &options) };
    said("slDLSSGSetOptions", result);
    let ok = dlssg_result_ok(result);
    if ok {
        if on {
            DLSSG_EVER_SET.store(true, std::sync::atomic::Ordering::Release);
        }
        GIVEN.store(if retain_when_off { key } else { 0 }, Relaxed);
        tracing::debug!(on, count, retain_when_off, result, "Streamline: DLSS-G options given");
    }
    ok
}

fn dlssg_set(on: bool, count: u32, retain_when_off: bool) -> bool {
    let Some(guard) = enter_api() else { return false };
    dlssg_set_with(guard.api(), on, count, retain_when_off)
}

/// DLSS-G on (`count` frames generated to each of the title's) or off,
/// for the presents after this; given only where it changes. Its resources
/// are kept while it is off, so transient menu/cutscene skips come back
/// without a stall.
pub(crate) fn dlssg(on: bool, count: u32) -> bool {
    dlssg_set(on, count, true)
}

/// Turns DLSS-G off without `RETAIN_RESOURCES_WHEN_OFF` so Streamline releases
/// its internal optical-flow/swap-chain resources at the next `Present` (used
/// on input-geometry changes, swap-chain resize, explicit shutdown, and
/// stuck-1x recovery). Clears the cached option key so the next `dlssg(true)`
/// always re-arms Streamline cleanly.
pub(crate) fn dlssg_reset(count: u32) -> bool {
    GIVEN.store(0, Relaxed);
    dlssg_set(false, count, false)
}

/// DLSS-G's state: its status bits (`DLSSGStatus`, 0 fine), the frames it
/// presented to each of the title's since the last ask, and the most it
/// can generate to one.
pub(crate) fn dlssg_state() -> Option<(u32, u32, u32)> {
    let guard = enter_api()?;
    let api = guard.api();
    let mut state = DlssgState {
        base: Base::new(Guid(0xcc8ac8e1, 0xa179, 0x44f5, [0x97, 0xfa, 0xe7, 0x41, 0x12, 0xf9, 0xbc, 0x61]), 4),
        estimated_vram_usage_in_bytes: 0,
        status: 0,
        min_width_or_height: 0,
        num_frames_actually_presented: 0,
        num_frames_to_generate_max: 0,
        reserved4: 0,
        is_vsync_support_available: 0,
        inputs_processing_completion_fence: std::ptr::null_mut(),
        last_present_inputs_processing_completion_fence_value: 0,
        is_dynamic_mfg_supported: 0,
    };
    let viewport = viewport();
    // SAFETY: a state of the SDK's layout for it to write; no options.
    let result = unsafe { (api.dlssg_get_state)(&viewport, &mut state, std::ptr::null()) };
    said("slDLSSGGetState", result);
    dlssg_result_ok(result).then_some((state.status, state.num_frames_actually_presented, state.num_frames_to_generate_max))
}

/// Marks Streamline as shut down without waiting on external callers or
/// invoking `slShutdown()` (used when the host device is already removed so
/// exit cannot hang inside the driver).
pub(crate) fn mark_shut_down() {
    SHUT_DOWN.store(true, std::sync::atomic::Ordering::Release);
    CALL_GATE.mark_shut_down();
}

/// Exclusive handle proving all external Streamline callers have returned and
/// no new external callers can enter while pre-exit teardown executes.
pub(crate) struct ShutdownGuard {
    api: Option<&'static Api>,
}

/// Closes the external Streamline call gate and waits up to `timeout_ms` for
/// any in-flight `reflex_sleep` / `marker` / `tag` call on other threads to
/// finish. Returns `None` if an external caller is still stuck inside the
/// interposer after `timeout_ms` (caller must retain resources and skip
/// `slFreeResources` / `slShutdown`).
pub(crate) fn begin_shutdown(timeout_ms: u32) -> Option<ShutdownGuard> {
    SHUT_DOWN.store(true, std::sync::atomic::Ordering::Release);
    if !CALL_GATE.begin_shutdown(std::time::Duration::from_millis(u64::from(timeout_ms))) {
        return None;
    }
    let api = API.get().and_then(|res| res.as_ref().ok());
    Some(ShutdownGuard { api })
}

impl ShutdownGuard {
    pub(crate) fn is_loaded(&self) -> bool {
        self.api.is_some()
    }

    pub(crate) fn had_dlssg_options(&self) -> bool {
        DLSSG_EVER_SET.load(std::sync::atomic::Ordering::Acquire) || GIVEN.load(Relaxed) != 0
    }

    pub(crate) fn dlssg_reset(&self, count: u32) -> bool {
        let Some(api) = self.api else { return false };
        GIVEN.store(0, Relaxed);
        dlssg_set_with(api, false, count, false)
    }

    pub(crate) fn reflex_off(&self) -> bool {
        let Some(api) = self.api else { return false };
        reflex_mode_with(api, 0)
    }

    /// Waits up to `timeout_ms` for Streamline DLSS-G's async inputs-processing
    /// completion fence (`DlssgState::inputs_processing_completion_fence`)
    /// before releasing pinned input buffers or shutting down Streamline.
    pub(crate) fn wait_dlssg_inputs_fence(&self, timeout_ms: u32, had_dlssg: bool) -> DrainStatus {
        if crate::host::device_removed() {
            return DrainStatus::Removed;
        }
        let Some(api) = self.api else {
            return DrainStatus::Idle;
        };
        let mut state = DlssgState {
            base: Base::new(Guid(0xcc8ac8e1, 0xa179, 0x44f5, [0x97, 0xfa, 0xe7, 0x41, 0x12, 0xf9, 0xbc, 0x61]), 4),
            estimated_vram_usage_in_bytes: 0,
            status: 0,
            min_width_or_height: 0,
            num_frames_actually_presented: 0,
            num_frames_to_generate_max: 0,
            reserved4: 0,
            is_vsync_support_available: 0,
            inputs_processing_completion_fence: std::ptr::null_mut(),
            last_present_inputs_processing_completion_fence_value: 0,
            is_dynamic_mfg_supported: 0,
        };
        let viewport = viewport();
        // SAFETY: valid `DlssgState` layout; null options queries current state.
        let result = unsafe { (api.dlssg_get_state)(&viewport, &mut state, std::ptr::null()) };
        if crate::host::device_removed() {
            return DrainStatus::Removed;
        }
        if !dlssg_result_ok(result) {
            if had_dlssg {
                tracing::warn!(result, "Streamline: slDLSSGGetState failed during shutdown; treating DLSS-G inputs as not idle");
                return DrainStatus::TimedOut;
            }
            return DrainStatus::Idle;
        }
        let ptr = state.inputs_processing_completion_fence;
        let value = state.last_present_inputs_processing_completion_fence_value;
        if ptr.is_null() || value == 0 {
            return DrainStatus::Idle;
        }
        // SAFETY: Streamline owns the `ID3D12Fence` COM reference; `ManuallyDrop`
        // borrows it without releasing Streamline's reference.
        let fence = std::mem::ManuallyDrop::new(unsafe { windows::Win32::Graphics::Direct3D12::ID3D12Fence::from_raw(ptr) });
        let completed = unsafe { fence.GetCompletedValue() };
        if completed == u64::MAX || crate::host::device_removed() {
            return DrainStatus::Removed;
        }
        if completed >= value {
            return DrainStatus::Idle;
        }
        use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
        use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
        let Ok(event) = (unsafe { CreateEventW(None, false, false, None) }) else {
            tracing::warn!(value, "Streamline: CreateEventW for DLSS-G inputs fence failed");
            return DrainStatus::TimedOut;
        };
        let status = if let Err(e) = unsafe { fence.SetEventOnCompletion(value, event) } {
            tracing::warn!(error = %e, value, "Streamline: SetEventOnCompletion on DLSS-G fence failed");
            let after = unsafe { fence.GetCompletedValue() };
            if after == u64::MAX || crate::host::device_removed() {
                DrainStatus::Removed
            } else {
                DrainStatus::TimedOut
            }
        } else {
            let waited = unsafe { WaitForSingleObject(event, timeout_ms) };
            let after = unsafe { fence.GetCompletedValue() };
            if after == u64::MAX || crate::host::device_removed() {
                DrainStatus::Removed
            } else if waited != WAIT_OBJECT_0 || after < value {
                tracing::warn!(waited = waited.0, completed = after, value, "Streamline: DLSS-G inputs fence wait did not complete");
                DrainStatus::TimedOut
            } else {
                DrainStatus::Idle
            }
        };
        let _ = unsafe { CloseHandle(event) };
        status
    }

    /// Calls `slFreeResources(FEATURE_DLSS_G, &viewport)` when exported by the
    /// loaded interposer, while the swap chain and D3D12 device are idle and valid.
    pub(crate) fn free_dlssg_resources(&self) {
        let Some(api) = self.api else { return };
        let Some(free) = api.free_resources else { return };
        let viewport = viewport();
        // SAFETY: Streamline is initialized, external callers are gated, and GPU queues are idle.
        let result = unsafe { free(FEATURE_DLSS_G, &viewport) };
        if result != RESULT_OK {
            tracing::debug!(result, "Streamline: slFreeResources(DLSS_G) returned non-zero");
        }
    }

    /// Idempotently calls `slShutdown()` while all threads are still alive, the
    /// GPU is idle, external callers are drained, and the proxied swap chain has
    /// already been dropped. Keeps `sl.interposer.dll` mapped so OS
    /// `DLL_PROCESS_DETACH` becomes a safe no-op.
    pub(crate) fn finish_shutdown(&self) {
        let Some(api) = self.api else { return };
        if SL_SHUTDOWN_CALLED.swap(true, std::sync::atomic::Ordering::AcqRel) {
            return;
        }
        // SAFETY: called once at pre-exit after GPU drain, external caller drain, and swap-chain drop.
        let result = unsafe { (api.shutdown)() };
        tracing::info!(result, "Streamline: slShutdown complete");
    }
}

#[cfg(test)]
mod dlssg_result_tests {
    use super::{CallGate, RETAIN_RESOURCES_WHEN_OFF, RESULT_OK, RESULT_WARN_OUT_OF_VRAM, dlssg_flags, dlssg_result_ok, is_active_given};
    use std::sync::{Arc, Barrier};
    use std::time::Duration;

    #[test]
    fn active_gate_disables_after_shutdown() {
        assert!(!is_active_given(false, false));
        assert!(is_active_given(true, false));
        assert!(!is_active_given(true, true));
        assert!(!is_active_given(false, true));
    }

    #[test]
    fn call_gate_waits_for_in_flight_caller_then_blocks_new_entries() {
        let gate = Arc::new(CallGate::new());
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));

        let g = Arc::clone(&gate);
        let e = Arc::clone(&entered);
        let r = Arc::clone(&release);
        let worker = std::thread::spawn(move || {
            let guard = g.enter().expect("gate open before shutdown");
            e.wait();
            r.wait();
            drop(guard);
        });

        entered.wait();
        let g2 = Arc::clone(&gate);
        let shutdown = std::thread::spawn(move || g2.begin_shutdown(Duration::from_secs(2)));

        // Wait until shutdown has closed the gate to new callers.
        let spin_until = std::time::Instant::now() + Duration::from_secs(1);
        while gate.enter().is_some() {
            assert!(std::time::Instant::now() < spin_until, "shutdown did not close call gate");
            std::thread::yield_now();
        }
        release.wait();
        worker.join().unwrap();
        assert!(shutdown.join().unwrap());
        assert!(gate.enter().is_none());
    }

    #[test]
    fn call_gate_times_out_when_caller_is_stuck_and_stays_closed() {
        let gate = CallGate::new();
        let held = gate.enter().expect("gate open");
        assert!(!gate.begin_shutdown(Duration::from_millis(15)));
        assert!(gate.enter().is_none());
        drop(held);
        assert!(gate.enter().is_none());
    }

    #[test]
    fn call_gate_mark_shut_down_does_not_wait_on_in_flight_caller() {
        let gate = CallGate::new();
        let _held = gate.enter().expect("gate open");
        gate.mark_shut_down();
        assert!(gate.enter().is_none());
    }

    #[test]
    fn dlssg_accepts_ok_and_warn_out_of_vram_only() {
        assert!(dlssg_result_ok(RESULT_OK));
        assert!(dlssg_result_ok(RESULT_WARN_OUT_OF_VRAM));
        assert!(!dlssg_result_ok(1));
        assert!(!dlssg_result_ok(25));
        assert!(!dlssg_result_ok(38));
        assert!(!dlssg_result_ok(40));
        assert!(!dlssg_result_ok(-1));
    }

    #[test]
    fn dlssg_reset_clears_retain_flag() {
        assert_eq!(dlssg_flags(true), RETAIN_RESOURCES_WHEN_OFF);
        assert_eq!(dlssg_flags(false), 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_key_strips_streamline_header_variants() {
        let expected = "rsync.cpp:660[setDynamicMFGParams] RSYNC: setDynamicMFGParams failed with status 1";
        let variants = [
            "[11-42-59][streamline][error][tid:26968][0s:000ms:693us]rsync.cpp:660[setDynamicMFGParams] RSYNC: setDynamicMFGParams failed with status 1",
            "[11-43-00][streamline][error][tid:99999][12s:345ms:678us]rsync.cpp:660[setDynamicMFGParams] RSYNC: setDynamicMFGParams failed with status 1",
            "[streamline][error][tid:52156][14s:954ms:054us]rsync.cpp:660[setDynamicMFGParams] RSYNC: setDynamicMFGParams failed with status 1",
            "[streamline][error]rsync.cpp:660[setDynamicMFGParams] RSYNC: setDynamicMFGParams failed with status 1",
            "[12-09-2026 14:23:05][streamline][error][tid:1][0s:001ms:002us]rsync.cpp:660[setDynamicMFGParams] RSYNC: setDynamicMFGParams failed with status 1",
            "[11-42-59][Streamline][ERROR][TID:1][0s:001ms:002us] rsync.cpp:660[setDynamicMFGParams] RSYNC: setDynamicMFGParams failed with status 1",
        ];
        for line in variants {
            assert_eq!(log_key(line), expected, "line: {line}");
        }
    }

    #[test]
    fn log_key_preserves_meaningful_brackets_and_non_streamline_lines() {
        assert_eq!(
            log_key("[streamline][error][0x887a0005] device removed"),
            "[0x887a0005] device removed"
        );
        assert_ne!(
            log_key("[streamline][error][0x887a0005] failed"),
            log_key("[streamline][error][0x887a0006] failed")
        );
        assert_eq!(
            log_key("[11-42-59][streamline][error][tid:1][0s:001ms:002us][1/2] failed"),
            "[1/2] failed"
        );
        assert_ne!(
            log_key("[11-42-59][streamline][error][tid:1][0s:001ms:002us][1/2] failed"),
            log_key("[11-42-59][streamline][error][tid:1][0s:001ms:002us][2/2] failed")
        );
        assert_ne!(
            log_key("[streamline][error][1/2] failed"),
            log_key("[streamline][error][2/2] failed")
        );
        assert_eq!(
            log_key("[11-42-59][streamline][error][tid:1][0s:001ms:002us][1s] failed"),
            "[1s] failed"
        );
        assert_eq!(log_key("[streamline][error][1ms] timeout"), "[1ms] timeout");
        assert_ne!(
            log_key("[streamline][error][1ms] timeout"),
            log_key("[streamline][error][2ms] timeout")
        );
        assert_ne!(
            log_key("[11-42-59][streamline][error][tid:1][0s:001ms:002us][funcA] failed"),
            log_key("[11-42-59][streamline][error][tid:1][0s:001ms:002us][funcB] failed")
        );
        assert_eq!(log_key("[0s:001ms:002us] plain line"), "[0s:001ms:002us] plain line");
        assert_eq!(log_key("[foo] mentions [streamline] later"), "[foo] mentions [streamline] later");
        assert_eq!(log_key("[€€][streamline][error][€€€] body"), "[€€][streamline][error][€€€] body");
        assert_eq!(log_key("[streamline][error][€€€] body"), "[€€€] body");
        assert_eq!(log_key("[11-42-59][streamline][error][tid:1][0s:001ms:002us]"), "");
    }

    #[test]
    fn dedup_suppresses_repeats_across_timestamps_and_threads() {
        let mut dedup = LogDedup::new();
        let frame1 = "[11-42-59][streamline][error][tid:100][0s:016ms:000us]rsync.cpp:660[setDynamicMFGParams] RSYNC: setDynamicMFGParams failed with status 1";
        let frame2 = "[11-42-59][streamline][error][tid:200][0s:033ms:123us]rsync.cpp:660[setDynamicMFGParams] RSYNC: setDynamicMFGParams failed with status 1";
        let other = "[11-42-59][streamline][error][tid:100][0s:001ms:000us]generic.cpp:1408[setReflexSyncFG] NvAPI_D3D_SetReflexSync(...) failed error -3";

        assert!(dedup.should_log(frame1));
        assert!(!dedup.should_log(frame2));
        assert!(dedup.should_log(other));
        assert!(!dedup.should_log(other));
    }

    #[test]
    fn dedup_lru_evicts_cold_entries_and_suppresses_post_saturation_repeats() {
        let mut dedup = LogDedup::new();
        for i in 0..MAX_LOG_DEDUP_ENTRIES {
            let msg = format!("[11-42-59][streamline][error][tid:1][0s:000ms:001us]file.cpp:{i}[fn] err {i}");
            assert!(dedup.should_log(&msg));
        }
        assert_eq!(dedup.seen.len(), MAX_LOG_DEDUP_ENTRIES);

        // Touch entry 0 so it moves to the MRU end; entry 1 is now the LRU entry.
        let hot_repeat = "[11-43-05][streamline][error][tid:9][6s:000ms:000us]file.cpp:0[fn] err 0";
        assert!(!dedup.should_log(hot_repeat));

        // A new error past saturation logs once, evicts entry 1, and suppresses repeats.
        let overflow1 = "[11-43-06][streamline][error][tid:9][7s:000ms:000us]file.cpp:999[fn] overflow";
        let overflow2 = "[11-43-07][streamline][error][tid:4][8s:000ms:000us]file.cpp:999[fn] overflow";
        assert!(dedup.should_log(overflow1));
        assert!(!dedup.should_log(overflow2));
        assert_eq!(dedup.seen.len(), MAX_LOG_DEDUP_ENTRIES);

        // The hot entry stayed cached while the evicted cold entry can log again.
        assert!(!dedup.should_log(hot_repeat));
        let evicted = "[11-43-08][streamline][error][tid:9][9s:000ms:000us]file.cpp:1[fn] err 1";
        assert!(dedup.should_log(evicted));
    }

    #[test]
    fn classifies_ngx_error_log_lines() {
        assert_eq!(
            classify_ngx_log_hint("ngx.cpp:123 failed with 0xBAD00005"),
            Some(NgxLogHint::InvalidParameter)
        );
        assert_eq!(
            classify_ngx_log_hint("error 0xbad00005 during dlssg init"),
            Some(NgxLogHint::InvalidParameter)
        );
        assert_eq!(
            classify_ngx_log_hint("status=(BAD00005)"),
            Some(NgxLogHint::InvalidParameter)
        );
        assert_eq!(
            classify_ngx_log_hint("NVSDK_NGX_Result_FAIL_InvalidParameter"),
            Some(NgxLogHint::InvalidParameter)
        );
        assert_eq!(
            classify_ngx_log_hint("ngx.cpp:456 failed with 0xBAD0000C"),
            Some(NgxLogHint::OutOfDate)
        );
        assert_eq!(
            classify_ngx_log_hint("NVSDK_NGX_Result_FAIL_OutOfDate"),
            Some(NgxLogHint::OutOfDate)
        );
        assert_eq!(classify_ngx_log_hint("ptr=0x123bad000050"), None);
        assert_eq!(classify_ngx_log_hint("ptr=0x123bad0000c0"), None);
        assert_eq!(classify_ngx_log_hint("0xbad00004 feature not found"), None);
        assert_eq!(classify_ngx_log_hint(""), None);
    }

    #[test]
    fn relative_folder_discovery_skips_empty_dir_for_populated_fallback() {
        let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("larp-sl-dirs-{}-{nonce}", std::process::id()));
        let empty_sl = root.join("streamline");
        let populated_sl = root.join("bin").join("streamline");
        let empty_dlss = root.join("dlss");
        let populated_dlss = root.join("bin").join("dlss");
        std::fs::create_dir_all(&empty_sl).unwrap();
        std::fs::create_dir_all(&populated_sl).unwrap();
        std::fs::create_dir_all(&empty_dlss).unwrap();
        std::fs::create_dir_all(&populated_dlss).unwrap();
        std::fs::write(populated_sl.join("sl.interposer.dll"), b"stub").unwrap();
        std::fs::write(populated_dlss.join("nvngx_dlss.dll"), b"stub").unwrap();

        assert_eq!(resolve_folder(None, Some(&root)), Some(populated_sl));
        assert_eq!(
            resolve_folder(Some(std::ffi::OsStr::new("C:\\custom\\sl")), Some(&root)),
            Some(std::path::PathBuf::from("C:\\custom\\sl"))
        );
        assert_eq!(resolve_dlss_plugin_dir(None, Some(&root)), Some(populated_dlss.into_os_string()));
        assert_eq!(
            plugin_search_paths(
                std::path::Path::new("C:\\game\\streamline"),
                Some(std::ffi::OsStr::new("c:/game/streamline/")),
            ),
            vec![std::ffi::OsString::from("C:\\game\\streamline")]
        );
        assert_eq!(
            plugin_search_paths(
                std::path::Path::new("C:\\game\\streamline"),
                Some(std::ffi::OsStr::new("C:\\game\\dlss")),
            ),
            vec![
                std::ffi::OsString::from("C:\\game\\streamline"),
                std::ffi::OsString::from("C:\\game\\dlss"),
            ]
        );
        std::fs::remove_dir_all(&root).unwrap();
    }
}
