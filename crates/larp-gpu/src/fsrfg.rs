//! AMD FSR frame generation: the second of [`crate::dlssfg`]'s two
//! generators, through AMD's runtime ([`crate::ffx`]), which runs the newest
//! version the card has (FSR 4's frame generation on the cards that have
//! it, else FSR 3.1's frame interpolation), or the one
//! `LARP_FSR_FG_VERSION` names ([`pinned_provider`]). It generates one
//! frame to each of the title's.
//!
//! It is driven by hand (`frame-interpolation-api.md`, "Dispatch frame
//! generation"): AMD's replacement swap chain is not made, since
//! [`crate::dlssfg`] shows and paces the pictures itself. The configuration
//! and the preparation name `FFX_FRAMEGENERATION_FLAG_NO_SWAPCHAIN_CONTEXT_NOTIFY`
//! (the generation has no flags), which keeps the
//! context off the swap chain, as AMD's sample does where it has no
//! replacement swap chain (`fsrapirendermodule.cpp`).
//!
//! A frame of the title's is given to it by three calls, in the order FSR 4
//! requires (`frame-interpolation-ml.md`, "Call order"), all recorded at the
//! title's present on [`crate::dlssfg`]'s list, on the graphics queue
//! (no asynchronous work): the configuration; the preparation, with the
//! frame's depth, motion vectors, jitter and camera, as the title gives
//! them to its own FidelityFX upscaler; and the generation, with the
//! title's picture in and the frame before it out. The three name one
//! frame number, one more than the last frame's: any other step, or a
//! reset, starts the generation anew.
//!
//! The context is not thread-safe (`frame-interpolation-api.md`, "Thread
//! safety"): it is made, used and destroyed under [`crate::dlssfg`]'s lock
//! of its presenting side.
//!
//! **AMD's swap chain** (`LARP_FSR_FG_PROXY=1`, launcher `FSR_FG_PROXY=1`):
//! the layer's swap chain is wrapped by AMD's frame generation swap chain
//! ([`wrap`]) when it is made. The context is then configured onto it, with
//! a generation callback and without `NO_SWAPCHAIN_CONTEXT_NOTIFY`; a frame
//! is given by the configuration and the preparation only, and the title's
//! own picture is presented at once: AMD's swap chain generates the frame
//! before it and shows both, paced by its own thread, as on Windows.

use std::ffi::c_void;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};

use windows::Win32::Graphics::Direct3D12::{ID3D12GraphicsCommandList, ID3D12Resource};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_FORMAT_R10G10B10A2_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT};
use windows::core::Interface;

use crate::ffx::{self, Header, OK, Resource};

/// `FfxApiCreateContextFramegenerationFlags`.
const MOTION_VECTORS_AT_OUTPUT: u32 = 1 << 1;
const MOTION_VECTORS_JITTERED: u32 = 1 << 2;
const DEPTH_INVERTED: u32 = 1 << 3;
const HIGH_DYNAMIC_RANGE: u32 = 1 << 5;

/// `FfxApiDispatchFrameGenerationFlags`: the debug marks
/// (`FFX_FRAMEGENERATION_FLAG_DRAW_DEBUG_*`) and
/// `FFX_FRAMEGENERATION_FLAG_NO_SWAPCHAIN_CONTEXT_NOTIFY`.
const DRAW_DEBUG_TEAR_LINES: u32 = 1 << 0;
const DRAW_DEBUG_RESET_INDICATORS: u32 = 1 << 1;
const DRAW_DEBUG_VIEW: u32 = 1 << 2;
const NO_SWAP_CHAIN: u32 = 1 << 3;
const DRAW_DEBUG_PACING_LINES: u32 = 1 << 4;

/// The flags of a frame's configuration and of its preparation: off the
/// swap chain unless AMD's presents (`proxy`), and the debug marks
/// `LARP_FSR_DEBUG` asks for ([`ffx::debug_marks`]). The pacing lines are
/// drawn by AMD's swap chain as it presents, so they are asked for only
/// under it.
fn frame_flags(proxy: bool, marks: ffx::DebugMarks) -> u32 {
    let mut flags = if proxy { 0 } else { NO_SWAP_CHAIN };
    for (on, flag) in [
        (marks.tear, DRAW_DEBUG_TEAR_LINES),
        (marks.reset, DRAW_DEBUG_RESET_INDICATORS),
        (marks.view, DRAW_DEBUG_VIEW),
        (marks.pacing && proxy, DRAW_DEBUG_PACING_LINES),
    ] {
        if on {
            flags |= flag;
        }
    }
    flags
}

/// The frame-generation API level used by these descriptions (4.0.1).
/// PrepareV2 and the direct-generation descriptions used here are available
/// at this level. Requesting 4.0.2 makes the 4.0.1 ML provider reject context
/// creation with FFX_API_RETURN_ERROR_PARAMETER, even with valid inputs.
/// This selects the API contract, not a provider or an upscaler model.
const HEADERS_VERSION: u32 = (4 << 22) | 1;

/// `FfxApiBackbufferTransferFunction`.
const TRANSFER_SRGB: u32 = 0;
const TRANSFER_PQ: u32 = 1;
const TRANSFER_SCRGB: u32 = 2;

/// `ffxCreateContextDescFrameGeneration`.
#[repr(C)]
struct CreateDesc {
    header: Header,
    flags: u32,
    display: [u32; 2],
    max_render: [u32; 2],
    format: u32,
}

/// `ffxCreateContextDescFrameGenerationVersion`.
#[repr(C)]
struct CreateVersion {
    header: Header,
    version: u32,
}

/// `ffxConfigureDescFrameGeneration`.
#[repr(C)]
struct Configure {
    header: Header,
    swap_chain: *mut c_void,
    present_callback: *const c_void,
    present_callback_context: *mut c_void,
    generation_callback: *const c_void,
    generation_callback_context: *mut c_void,
    enabled: bool,
    allow_async: bool,
    hudless: Resource,
    flags: u32,
    only_generated: bool,
    rect: [i32; 4],
    frame: u64,
}

/// `ffxDispatchDescFrameGenerationPrepareV2`.
#[repr(C)]
struct Prepare {
    header: Header,
    frame: u64,
    flags: u32,
    list: *mut c_void,
    render: [u32; 2],
    jitter: [f32; 2],
    vectors_scale: [f32; 2],
    frame_ms: f32,
    reset: bool,
    near: f32,
    far: f32,
    fov: f32,
    meters: f32,
    depth: Resource,
    vectors: Resource,
    position: [f32; 3],
    up: [f32; 3],
    right: [f32; 3],
    forward: [f32; 3],
}

/// `ffxDispatchDescFrameGeneration`.
#[repr(C)]
struct Generate {
    header: Header,
    list: *mut c_void,
    picture: Resource,
    outputs: [Resource; 4],
    count: u32,
    reset: bool,
    transfer: u32,
    luminance: [f32; 2],
    rect: [i32; 4],
    frame: u64,
}

/// `FfxApiEffectMemoryUsage` and `ffxQueryDescFrameGenerationGetGPUMemoryUsage`.
#[repr(C)]
#[derive(Default)]
struct MemoryUsage {
    total: u64,
    aliasable: u64,
}

#[repr(C)]
struct MemoryQuery {
    header: Header,
    usage: *mut MemoryUsage,
}

// The headers' layouts on x64.
const _: () = {
    assert!(std::mem::size_of::<Resource>() == 48);
    assert!(std::mem::size_of::<CreateDesc>() == 40);
    assert!(std::mem::size_of::<Configure>() == 144);
    assert!(std::mem::size_of::<Prepare>() == 232);
    assert!(std::mem::size_of::<Generate>() == 312);
};

/// The context's creation flags for these inputs and pictures; a context
/// is made again when they change.
pub(crate) fn flags(
    depth_inverted: bool,
    vectors_jittered: bool,
    vectors_at_output: bool,
    picture: DXGI_FORMAT,
    space: u32,
) -> u32 {
    let mut flags = 0;
    for (on, flag) in [
        (depth_inverted, DEPTH_INVERTED),
        (vectors_jittered, MOTION_VECTORS_JITTERED),
        (vectors_at_output, MOTION_VECTORS_AT_OUTPUT),
        (transfer(picture, space).0, HIGH_DYNAMIC_RANGE),
    ] {
        if on {
            flags |= flag;
        }
    }
    flags
}

/// Whether a picture of this format, presented by the title in the colour
/// space `space`, is high dynamic range ([`transfer`]); ANR's frame
/// generation (`crate::anrfg`) is told the same.
pub(crate) fn hdr_picture(picture: DXGI_FORMAT, space: u32) -> bool {
    transfer(picture, space).0
}

/// Whether a picture of this format, presented by the title in the colour
/// space `space` (`DXGI_COLOR_SPACE_TYPE`), is high dynamic range, with the
/// transfer function and the luminance range (least, most, in nits) the
/// generation is told for it. A half-float picture is linear scRGB; under
/// HDR output (`crate::hdr`) the title's 10-bit picture is ST 2084, up to
/// the peak it was told to tonemap for. A studio range one is not told as
/// that: the generation has no word for its range.
fn transfer(picture: DXGI_FORMAT, space: u32) -> (bool, u32, [f32; 2]) {
    if picture == DXGI_FORMAT_R16G16B16A16_FLOAT {
        // scRGB's 1.0 is 80 nits: a range of 0 to 80 leaves its values
        // as they are in the runtime's linear colour.
        (true, TRANSFER_SCRGB, [0.0, 80.0])
    } else if picture == DXGI_FORMAT_R10G10B10A2_UNORM && crate::hdr::active() && crate::hdr::space_is_full_pq(space) {
        (true, TRANSFER_PQ, [0.0, crate::hdr::title_peak().clamp(1.0, 10000.0)])
    } else {
        (false, TRANSFER_SRGB, [0.0, 0.0])
    }
}

/// What a context is made with, besides its description.
#[derive(Debug, Clone)]
struct Attempt {
    /// The version to make it with (its id and name, from
    /// [`ffx::versions`]); `None`: the newest, which the runtime picks.
    version: Option<(u64, String)>,
    /// The headers' version told in `ffxCreateContextDescFrameGenerationVersion`;
    /// `None`: that description is left out.
    declared: Option<u32>,
}

impl std::fmt::Display for Attempt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.version {
            Some((_, name)) => write!(f, "version {name}")?,
            None => write!(f, "the newest version")?,
        }
        match self.declared {
            Some(v) => write!(f, ", telling headers {}.{}.{}", v >> 22, (v >> 12) & 0x3ff, v & 0xfff),
            None => write!(f, ", telling no headers' version"),
        }
    }
}

/// The index in [`attempts`] of the way that last made a context
/// (`usize::MAX`: none yet).
static WORKED: AtomicUsize = AtomicUsize::new(usize::MAX);

/// A version's name as the runtime gives it ("4.0.1 *") as the SDK's
/// version number (`FFX_SDK_MAKE_VERSION`).
fn version_number(name: &str) -> Option<u32> {
    let mut parts = name.split_whitespace().next()?.split('.').map(|p| p.parse::<u32>().ok());
    let (major, minor, patch) = (parts.next()??, parts.next()??, parts.next()??);
    Some((major << 22) | (minor << 12) | patch)
}

/// `LARP_FSR_FG_VERSION`: the frame generation a context is made on in
/// place of the newest, a version (`3.1`, `4`: the first offered of it) or
/// a provider's id (`id:<hex>`, as the start-up line gives them). Read
/// once. `None`: unset or empty.
fn version_asked() -> Option<&'static str> {
    static ASKED: OnceLock<Option<String>> = OnceLock::new();
    ASKED.get_or_init(|| std::env::var("LARP_FSR_FG_VERSION").ok().filter(|v| !v.trim().is_empty())).as_deref()
}

/// The provider `LARP_FSR_FG_VERSION` names among those `offered`
/// ([`ffx::pinned`]). `None`: no pin, or one that names none offered (said
/// once), and the runtime picks the newest.
fn pinned_provider(offered: &[(u64, String)]) -> Option<(u64, String)> {
    let asked = version_asked()?;
    static SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    match ffx::pinned(Some(asked), offered) {
        Ok(pick) => {
            if let Some((id, name)) = &pick
                && !SAID.swap(true, Relaxed)
            {
                tracing::info!(
                    asked,
                    version = %name,
                    id = format_args!("{id:#x}"),
                    "FSR frame generation: LARP_FSR_FG_VERSION names the version a context is made on (said once)"
                );
            }
            pick
        }
        Err(why) => {
            if !SAID.swap(true, Relaxed) {
                tracing::warn!("FSR frame generation: LARP_FSR_FG_VERSION {why}; the runtime picks the newest (said once)");
            }
            None
        }
    }
}

/// The ways a context is tried, in order, of the versions the runtime
/// offers (`offered`, newest first). First the newest, as the headers
/// these descriptions are from are told to it; then the same without
/// telling the headers' version, and telling the version it runs instead,
/// in case it refuses headers newer than itself; then each older version
/// it offers, as the first.
///
/// With a version pinned (`pin`, [`pinned_provider`]) the pin's ways come
/// before all of those: that version named to the runtime, in the same
/// three tellings. The rest follow in case the runtime refuses the pin,
/// less the one that is the pin's first way again. The second value is how
/// many of the ways are the pin's (0 without one).
fn attempts(offered: &[(u64, String)], pin: Option<&(u64, String)>) -> (Vec<Attempt>, usize) {
    let mut attempts = Vec::new();
    if let Some((id, name)) = pin {
        let version = Some((*id, name.clone()));
        attempts.push(Attempt { version: version.clone(), declared: Some(HEADERS_VERSION) });
        attempts.push(Attempt { version: version.clone(), declared: None });
        if let Some(own) = version_number(name).filter(|&v| v != HEADERS_VERSION) {
            attempts.push(Attempt { version, declared: Some(own) });
        }
    }
    let pinned = attempts.len();
    attempts.push(Attempt { version: None, declared: Some(HEADERS_VERSION) });
    attempts.push(Attempt { version: None, declared: None });
    if let Some(own) = offered.first().and_then(|(_, name)| version_number(name)).filter(|&v| v != HEADERS_VERSION) {
        attempts.push(Attempt { version: None, declared: Some(own) });
    }
    for (id, name) in offered.iter().skip(1).filter(|(id, _)| pin.is_none_or(|(pinned, _)| pinned != id)) {
        attempts.push(Attempt { version: Some((*id, name.clone())), declared: Some(HEADERS_VERSION) });
    }
    (attempts, pinned)
}

/// The order `count` ways are tried in: the one that last made a context
/// (`last`, [`WORKED`]) first, then the rest as listed. With a version
/// pinned (the first `pinned` ways are its) a way that is not the pin's is
/// never put first, even if it was the one that worked: the pin is tried
/// before it at every making, so the remembered way cannot pass it by.
fn order(count: usize, pinned: usize, last: usize) -> Vec<usize> {
    let first = (last < count && (pinned == 0 || last < pinned)).then_some(last);
    first.into_iter().chain((0..count).filter(|&i| Some(i) != first)).collect()
}

/// Makes a context the way `attempt` says. Err: the runtime's code.
fn create(
    api: &ffx::Api,
    mut backend: ffx::BackendDx12,
    size: [u32; 2],
    format: DXGI_FORMAT,
    render: [u32; 2],
    flags: u32,
    attempt: &Attempt,
) -> Result<ffx::Context, u32> {
    let mut next: *mut Header = std::ptr::addr_of_mut!(backend.header);
    let mut version = CreateVersion { header: Header { kind: ffx::CREATE_FRAMEGENERATION_VERSION, next }, version: 0 };
    if let Some(declared) = attempt.declared {
        version.version = declared;
        next = std::ptr::addr_of_mut!(version.header);
    }
    let mut chosen = ffx::OverrideVersion { header: Header { kind: ffx::OVERRIDE_VERSION, next }, id: 0 };
    if let Some((id, _)) = &attempt.version {
        chosen.id = *id;
        next = std::ptr::addr_of_mut!(chosen.header);
    }
    let mut desc = CreateDesc {
        header: Header { kind: ffx::CREATE_FRAMEGENERATION, next },
        flags,
        display: size,
        max_render: render,
        format: ffx::surface_format(format),
    };
    let mut handle: ffx::Context = std::ptr::null_mut();
    // The runtime may make its pipelines here: the watchdog is fed.
    let fed = crate::pipeline::Feeding::new();
    // SAFETY: a chain of descriptions that live until the call returns;
    // no allocation callbacks.
    let result = unsafe { (api.create)(&mut handle, &mut desc.header, std::ptr::null()) };
    drop(fed);
    if result == OK && !handle.is_null() {
        return Ok(handle);
    }
    if !handle.is_null() {
        // SAFETY: what the runtime handed back from a failed creation.
        unsafe { (api.destroy)(&mut handle, std::ptr::null()) };
    }
    Err(if result == OK { ffx::ERROR } else { result })
}

/// `ffxCreateContextDescFrameGenerationSwapChainWrapDX12`.
#[repr(C)]
struct WrapDx12 {
    header: Header,
    swap_chain: *mut *mut c_void,
    queue: *mut c_void,
}

/// `ffxCreateContextDescFrameGenerationSwapChainVersionDX12`.
#[repr(C)]
struct SwapChainVersion {
    header: Header,
    version: u32,
}

/// `ffxDispatchDescFrameGenerationSwapChainWaitForPresentsDX12`.
#[repr(C)]
struct WaitForPresents {
    header: Header,
}

/// `ffxOverrideVersion`: the provider to make, by an id the versions
/// query gave.
#[repr(C)]
struct OverrideVersion {
    header: Header,
    id: u64,
}

/// `FFX_FRAMEGENERATION_SWAPCHAIN_DX12_VERSION` (4.0.0).
const SWAP_CHAIN_VERSION: u32 = 4 << 22;

/// AMD's swap chain was asked for (`LARP_FSR_FG_PROXY=1`).
pub(crate) fn proxy_asked() -> bool {
    static ASKED: OnceLock<bool> = OnceLock::new();
    *ASKED.get_or_init(|| std::env::var("LARP_FSR_FG_PROXY").is_ok_and(|v| v.trim() == "1"))
}

/// The context of AMD's swap chain, once [`wrap`] made it (0: none). Kept
/// for the run: it owns the swap chain the layer presents to.
static SWAP_CONTEXT: AtomicUsize = AtomicUsize::new(0);

/// Whether the layer's swap chain is AMD's: FSR frame generation is then
/// given to it rather than generated and paced by the layer.
pub(crate) fn proxy() -> bool {
    SWAP_CONTEXT.load(Relaxed) != 0
}

/// Wraps `swap_chain`, presenting on `queue`, in AMD's frame generation swap
/// chain when it was asked for and the runtime has one; the swap chain to
/// present to from then on. `None`: the layer's own stays.
pub(crate) fn wrap(
    swap_chain: &windows::Win32::Graphics::Dxgi::IDXGISwapChain3,
    queue: &windows::Win32::Graphics::Direct3D12::ID3D12CommandQueue,
) -> Option<windows::Win32::Graphics::Dxgi::IDXGISwapChain3> {
    use windows::Win32::Graphics::Dxgi::{IDXGISwapChain3, IDXGISwapChain4};
    if !proxy_asked() || proxy() {
        return None;
    }
    let Some(api) = ffx::api() else {
        tracing::warn!("FSR frame generation: AMD's swap chain was asked for, but there is no FidelityFX runtime");
        return None;
    };
    let four: IDXGISwapChain4 = swap_chain.cast().ok()?;
    // One reference of ours goes in; on success the runtime gives back its
    // swap chain in its place, with one reference of ours.
    let mut raw = four.into_raw();
    // The swap chains the runtime offers, newest first as it lists them:
    // the one named by `LARP_FSR_SWAPCHAIN_VERSION` (a part of its name),
    // else the newest of FSR 4's, else the runtime's own pick.
    let offered = ffx::versions(ffx::CREATE_FGSWAPCHAIN_WRAP_DX12);
    let wanted = std::env::var("LARP_FSR_SWAPCHAIN_VERSION").ok().filter(|v| !v.trim().is_empty());
    let pick = match &wanted {
        Some(w) => offered.iter().find(|(_, name)| name.contains(w.trim())),
        None => offered.iter().find(|(_, name)| name.starts_with('4')),
    };
    tracing::info!(
        offered = ?offered.iter().map(|(_, name)| name.as_str()).collect::<Vec<_>>(),
        picked = pick.map_or("the runtime's", |(_, name)| name.as_str()),
        "FSR frame generation: AMD's swap chain versions"
    );
    let mut version = SwapChainVersion {
        header: Header::new(ffx::CREATE_FGSWAPCHAIN_VERSION_DX12),
        version: SWAP_CHAIN_VERSION,
    };
    let mut override_version = OverrideVersion {
        header: Header { kind: ffx::OVERRIDE_VERSION, next: &mut version.header },
        id: pick.map_or(0, |(id, _)| *id),
    };
    let chained: *mut Header = if pick.is_some() { &mut override_version.header } else { &mut version.header };
    let mut desc = WrapDx12 {
        header: Header { kind: ffx::CREATE_FGSWAPCHAIN_WRAP_DX12, next: chained },
        swap_chain: &mut raw,
        queue: queue.as_raw(),
    };
    let mut handle: ffx::Context = std::ptr::null_mut();
    // SAFETY: descriptions that live until the call returns; a live swap
    // chain and queue.
    let result = unsafe { (api.create)(&mut handle, &mut desc.header, std::ptr::null()) };
    // SAFETY: the one reference of ours, to the swap chain the call left there.
    let back = unsafe { IDXGISwapChain4::from_raw(raw) };
    if result != OK || handle.is_null() {
        tracing::warn!(result, "FSR frame generation: AMD's swap chain could not be made; the layer's own stays");
        return None;
    }
    SWAP_CONTEXT.store(handle as usize, Relaxed);
    let provider = ffx::provider(&mut handle).unwrap_or_else(|| "?".to_owned());
    tracing::info!(provider, "FSR frame generation: AMD's swap chain presents and paces the frames");
    back.cast::<IDXGISwapChain3>().ok()
}

/// AMD's swap chain calls this from its own thread to record a frame's
/// generation (`FfxApiFrameGenerationDispatchFunc`): passed on to the
/// context, whose handle is the user context.
unsafe extern "C" fn generation_callback(params: *mut Header, context: *mut c_void) -> u32 {
    let Some(api) = ffx::api() else { return ffx::ERROR };
    let mut handle: ffx::Context = context;
    // SAFETY: the runtime's description and a live context of ours (the
    // swap chain is told to stop calling before it is destroyed).
    unsafe { (api.dispatch)(&mut handle, params) }
}

/// The planes the layer draws over the title's picture (its interface),
/// for AMD's swap chain's present callback to draw over every picture it
/// shows: copies of the title's last ones, kept by `crate::dlssfg`.
#[derive(Clone)]
pub(crate) struct UiPlanes {
    pub planes: Vec<(ID3D12Resource, DXGI_FORMAT)>,
    pub size: [u32; 2],
    pub format: DXGI_FORMAT,
}

static INTERFACE: std::sync::Mutex<Option<UiPlanes>> = std::sync::Mutex::new(None);

/// The interface drawn over AMD's swap chain's pictures from now on (none:
/// the pictures as they are).
pub(crate) fn set_interface(interface: Option<UiPlanes>) {
    *INTERFACE.lock().unwrap_or_else(|e| e.into_inner()) = interface;
}

/// `ffxCallbackDescFrameGenerationPresent`.
#[repr(C)]
struct PresentParams {
    header: Header,
    device: *mut c_void,
    command_list: *mut c_void,
    current: Resource,
    current_ui: Resource,
    output: Resource,
    generated: bool,
    frame: u64,
}

const _: () = assert!(std::mem::size_of::<PresentParams>() == 192);

/// A D3D12 state for an `FfxApiResourceState`.
fn d3d12_state(state: u32) -> windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_STATES {
    use windows::Win32::Graphics::Direct3D12::*;
    let mut out = D3D12_RESOURCE_STATE_COMMON.0;
    for (bit, d3d) in [
        (1 << 1, D3D12_RESOURCE_STATE_UNORDERED_ACCESS),
        (1 << 2, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE),
        (1 << 3, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE),
        (1 << 4, D3D12_RESOURCE_STATE_COPY_SOURCE),
        (1 << 5, D3D12_RESOURCE_STATE_COPY_DEST),
        (1 << 6, D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT),
        (1 << 8, D3D12_RESOURCE_STATE_RENDER_TARGET),
    ] {
        if state & bit != 0 {
            out |= d3d.0;
        }
    }
    D3D12_RESOURCE_STATES(out)
}

/// Render target views of our own for the present callback, which runs on
/// AMD's swap chain's thread and must not share the host's: a ring.
struct Views {
    heap: windows::Win32::Graphics::Direct3D12::ID3D12DescriptorHeap,
    start: usize,
    step: usize,
    next: AtomicUsize,
}

const VIEW_RING: usize = 16;

fn views(host: &crate::host::Host) -> Option<&'static Views> {
    use windows::Win32::Graphics::Direct3D12::*;
    static VIEWS: OnceLock<Option<Views>> = OnceLock::new();
    VIEWS
        .get_or_init(|| {
            let desc = D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
                NumDescriptors: VIEW_RING as u32,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_NONE,
                NodeMask: 0,
            };
            // SAFETY: plain object creation on the host device.
            let heap: ID3D12DescriptorHeap = unsafe { host.device.CreateDescriptorHeap(&desc) }.ok()?;
            // SAFETY: as above.
            let start = unsafe { heap.GetCPUDescriptorHandleForHeapStart() }.ptr;
            let step = unsafe { host.device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV) } as usize;
            Some(Views { heap, start, step, next: AtomicUsize::new(0) })
        })
        .as_ref()
}

/// AMD's swap chain calls this for every picture it shows, real or
/// generated (`FfxApiPresentCallbackFunc`), to put it into the buffer that
/// is presented: copied, with the interface drawn over it. Without it the
/// swap chain copies the picture as it is.
unsafe extern "C" fn present_callback(params: *mut PresentParams, _context: *mut c_void) -> u32 {
    use windows::Win32::Graphics::Direct3D12::*;
    let Some(host) = crate::host::host() else { return ffx::ERROR };
    // SAFETY: the runtime's description, live through the call.
    let p = unsafe { &*params };
    // SAFETY: borrowed pointers the runtime gives for the call.
    let (Some(list), Some(current), Some(output)) = (unsafe {
        (
            ID3D12GraphicsCommandList::from_raw_borrowed(&p.command_list),
            ID3D12Resource::from_raw_borrowed(&p.current.resource),
            ID3D12Resource::from_raw_borrowed(&p.output.resource),
        )
    }) else {
        return ffx::ERROR;
    };
    let (current_state, output_state) = (d3d12_state(p.current.state), d3d12_state(p.output.state));
    let interface = INTERFACE.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let out_size = [p.output.description.width, p.output.description.height];
    let interface = interface.filter(|i| !i.planes.is_empty() && i.size == out_size);
    let to = |resource: &ID3D12Resource, from: D3D12_RESOURCE_STATES, to: D3D12_RESOURCE_STATES| {
        if from != to {
            // SAFETY: an open list the runtime gave and its resources.
            unsafe { crate::barriers::resource_barrier(list, &[crate::host::transition(resource, from, to)]) };
        }
    };
    to(current, current_state, D3D12_RESOURCE_STATE_COPY_SOURCE);
    to(output, output_state, D3D12_RESOURCE_STATE_COPY_DEST);
    // SAFETY: as above.
    unsafe { list.CopyResource(output, current) };
    let mut last = D3D12_RESOURCE_STATE_COPY_DEST;
    if let (Some(interface), Some(views)) = (interface, views(host)) {
        to(output, last, D3D12_RESOURCE_STATE_RENDER_TARGET);
        last = D3D12_RESOURCE_STATE_RENDER_TARGET;
        let slot = views.next.fetch_add(1, Relaxed) % VIEW_RING;
        let target = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: views.start + slot * views.step };
        // SAFETY: a slot of our own heap and the runtime's live buffer.
        unsafe { host.device.CreateRenderTargetView(output, None, target) };
        let _ = &views.heap;
        for (plane, viewed) in &interface.planes {
            crate::planes::record_to(host, list, target, interface.size, interface.format, plane, *viewed, true);
        }
    }
    to(output, last, output_state);
    to(current, D3D12_RESOURCE_STATE_COPY_SOURCE, current_state);
    OK
}

/// A frame generation context of the runtime's.
pub(crate) struct Context {
    handle: ffx::Context,
    /// The swap chain it was configured onto under AMD's swap chain (0: none).
    configured_onto: AtomicUsize,
    /// The number of the next frame given to it.
    next: AtomicU64,
    /// The version the runtime runs for it, as it names it, and that
    /// provider's id (0: not said).
    pub(crate) provider: String,
    pub(crate) provider_id: u64,
    /// The card memory it took, in bytes (0: not said).
    pub(crate) memory: u64,
}

// SAFETY: the runtime's handle, used under [`crate::dlssfg`]'s lock.
unsafe impl Send for Context {}
// SAFETY: as above.
unsafe impl Sync for Context {}

impl Drop for Context {
    fn drop(&mut self) {
        let Some(api) = ffx::api() else { return };
        // Under AMD's swap chain: generation off first, and its presents
        // waited for, so it calls this context no more.
        let onto = self.configured_onto.load(Relaxed);
        set_interface(None);
        if onto != 0 {
            let off = Configure {
                header: Header::new(ffx::CONFIGURE_FRAMEGENERATION),
                swap_chain: onto as *mut c_void,
                present_callback: std::ptr::null(),
                present_callback_context: std::ptr::null_mut(),
                generation_callback: std::ptr::null(),
                generation_callback_context: std::ptr::null_mut(),
                enabled: false,
                allow_async: false,
                hudless: Resource::NONE,
                flags: 0,
                only_generated: false,
                rect: [0; 4],
                frame: self.next.load(Relaxed),
            };
            // SAFETY: a context the runtime made; the description lives until the call returns.
            unsafe { (api.configure)(&mut self.handle, &off.header) };
            let mut swap: ffx::Context = SWAP_CONTEXT.load(Relaxed) as ffx::Context;
            if !swap.is_null() {
                let wait = WaitForPresents { header: Header::new(ffx::DISPATCH_FGSWAPCHAIN_WAIT_FOR_PRESENTS_DX12) };
                // SAFETY: the swap chain's context, kept for the run.
                unsafe { (api.dispatch)(&mut swap, &wait.header) };
            }
        }
        // Every list of ours that named the context has run (as for NGX's
        // feature, `crate::dlssfg`). The SDK's shutdown configures the
        // context off first to flush its replacement swap chain's work,
        // which there is none of here.
        // SAFETY: a context the runtime made.
        let result = unsafe { (api.destroy)(&mut self.handle, std::ptr::null()) };
        if result != OK {
            tracing::warn!(result, "FSR frame generation: the context could not be destroyed");
        }
    }
}

/// What one generation is given.
pub(crate) struct Frame<'a> {
    /// The swap chain the pictures are shown on.
    pub swap_chain: *mut c_void,
    /// Our copies of the frame's depth and motion vectors, in the state of
    /// a shader's read outside the pixel stage.
    pub depth: &'a ID3D12Resource,
    pub vectors: &'a ID3D12Resource,
    /// The title's picture, in the same state; and the generated one's
    /// texture, in the state of unordered access. Each is left as it was.
    pub picture: &'a ID3D12Resource,
    pub output: &'a ID3D12Resource,
    pub size: [u32; 2],
    pub format: DXGI_FORMAT,
    /// The colour space the title presents the picture in
    /// (`DXGI_COLOR_SPACE_TYPE`).
    pub space: u32,
    pub render: [u32; 2],
    /// As the title gives them to its upscaler: jitter in render pixels,
    /// the motion vectors' scale to pixels, the two plane distances in its
    /// order and the vertical field of view in radians.
    pub jitter: [f32; 2],
    pub vectors_scale: [f32; 2],
    pub planes: [f32; 2],
    pub fov: f32,
    pub frame_ms: f32,
    pub reset: bool,
    /// The camera in the world: its position and its unit axes.
    pub position: [f32; 3],
    pub up: [f32; 3],
    pub right: [f32; 3],
    pub forward: [f32; 3],
}

impl Context {
    /// A context for pictures of `size` and `format`, from inputs of
    /// `render` at most, with creation `flags` ([`flags`]).
    ///
    /// The ways of [`attempts`] are tried in turn, in [`order`] (the one
    /// that last worked first, behind a pinned version's), until one makes
    /// it: each that fails is logged with the runtime's code.
    pub(crate) fn make(size: [u32; 2], format: DXGI_FORMAT, render: [u32; 2], flags: u32) -> Result<Context, String> {
        let api = ffx::api().ok_or("no FidelityFX runtime")?;
        let backend = ffx::backend().ok_or("no host device")?;
        let offered = ffx::versions(ffx::CREATE_FRAMEGENERATION);
        let (attempts, pinned) = attempts(&offered, pinned_provider(&offered).as_ref());
        let order = order(attempts.len(), pinned, WORKED.load(Relaxed));
        let mut failed = Vec::new();
        let mut made = None;
        for i in order {
            let attempt = &attempts[i];
            match create(api, backend, size, format, render, flags, attempt) {
                Ok(handle) => {
                    if !failed.is_empty() {
                        tracing::warn!(way = %attempt, "FSR frame generation: the context was made another way");
                    }
                    WORKED.store(i, Relaxed);
                    made = Some(handle);
                    break;
                }
                Err(result) => {
                    tracing::warn!(way = %attempt, result, "FSR frame generation: the context could not be made this way");
                    failed.push(format!("{attempt}: FidelityFX {result}"));
                }
            }
        }
        let Some(mut handle) = made else {
            return Err(format!("the context could not be made ({})", failed.join("; ")));
        };
        let (provider_id, provider) = ffx::provider_id(&mut handle).unwrap_or_else(|| (0, "?".to_owned()));
        let mut usage = MemoryUsage::default();
        let mut query = MemoryQuery { header: Header::new(ffx::QUERY_FRAMEGENERATION_GPU_MEMORY_USAGE), usage: &mut usage };
        // SAFETY: a context the runtime made; it writes the usage.
        let memory = if unsafe { (api.query)(&mut handle, &mut query.header) } == OK { usage.total } else { 0 };
        Ok(Context { handle, configured_onto: AtomicUsize::new(0), next: AtomicU64::new(0), provider, provider_id, memory })
    }

    /// Records the generation of the frame before `f`'s picture on `list`;
    /// Err: the call that failed and its code.
    pub(crate) fn generate(&self, list: &ID3D12GraphicsCommandList, f: &Frame) -> Result<(), String> {
        let api = ffx::api().ok_or("no FidelityFX runtime")?;
        // The runtime makes its pipelines at the first generation: the
        // watchdog is fed.
        let _fed = crate::pipeline::Feeding::new();
        let frame = self.next.fetch_add(1, Relaxed);
        let rect = [0, 0, f.size[0] as i32, f.size[1] as i32];
        let mut handle = self.handle;
        // Under AMD's swap chain it generates and shows the frame itself:
        // the context goes onto it, with the callback that records the
        // generation, and only the configuration and preparation are ours.
        let onto = proxy();
        let own_flags = frame_flags(onto, ffx::debug_marks());
        let configure = Configure {
            header: Header::new(ffx::CONFIGURE_FRAMEGENERATION),
            swap_chain: f.swap_chain,
            // Under AMD's swap chain: the interface drawn over every
            // picture it shows, real or generated.
            present_callback: if onto { present_callback as *const c_void } else { std::ptr::null() },
            present_callback_context: std::ptr::null_mut(),
            generation_callback: if onto { generation_callback as *const c_void } else { std::ptr::null() },
            generation_callback_context: if onto { self.handle } else { std::ptr::null_mut() },
            enabled: true,
            allow_async: false,
            hudless: Resource::NONE,
            flags: own_flags,
            only_generated: false,
            rect,
            frame,
        };
        if onto {
            self.configured_onto.store(f.swap_chain as usize, Relaxed);
        }
        // SAFETY: a context the runtime made and a description that lives
        // until the call returns.
        let result = unsafe { (api.configure)(&mut handle, &configure.header) };
        if result != OK {
            return Err(format!("configuring returned FidelityFX {result}"));
        }
        let prepare = Prepare {
            header: Header::new(ffx::DISPATCH_FRAMEGENERATION_PREPARE_V2),
            frame,
            flags: own_flags,
            list: list.as_raw(),
            render: f.render,
            jitter: f.jitter,
            vectors_scale: f.vectors_scale.map(|v| if v == 0.0 { 1.0 } else { v }),
            frame_ms: f.frame_ms,
            reset: f.reset,
            near: f.planes[0],
            far: f.planes[1],
            fov: f.fov,
            // As AMD's sample: the runtime's own unit.
            meters: 0.0,
            depth: ffx::resource(f.depth, ffx::STATE_COMPUTE_READ),
            vectors: ffx::resource(f.vectors, ffx::STATE_COMPUTE_READ),
            position: f.position,
            up: f.up,
            right: f.right,
            forward: f.forward,
        };
        // SAFETY: as above; an open list of ours and live textures.
        let result = unsafe { (api.dispatch)(&mut handle, &prepare.header) };
        if result != OK {
            return Err(format!("the preparation returned FidelityFX {result}"));
        }
        if onto {
            return Ok(());
        }
        let mut outputs = [Resource::NONE; 4];
        outputs[0] = ffx::resource(f.output, ffx::STATE_UNORDERED_ACCESS);
        let (_, transfer, luminance) = transfer(f.format, f.space);
        let generate = Generate {
            header: Header::new(ffx::DISPATCH_FRAMEGENERATION),
            list: list.as_raw(),
            picture: ffx::resource(f.picture, ffx::STATE_COMPUTE_READ),
            outputs,
            count: 1,
            reset: f.reset,
            transfer,
            luminance,
            rect,
            frame,
        };
        // SAFETY: as above.
        let result = unsafe { (api.dispatch)(&mut handle, &generate.header) };
        if result != OK {
            return Err(format!("the generation returned FidelityFX {result}"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The frame generations of an FSR 4 card, as the runtime lists them.
    fn offered() -> Vec<(u64, String)> {
        vec![(0x40, "4.0.2".to_owned()), (0x31, "3.1.6".to_owned())]
    }

    /// Each way as (the version's id named to the runtime, the headers'
    /// version told).
    fn ways(attempts: &[Attempt]) -> Vec<(Option<u64>, Option<u32>)> {
        attempts.iter().map(|a| (a.version.as_ref().map(|v| v.0), a.declared)).collect()
    }

    const V402: u32 = (4 << 22) | 2;
    const V316: u32 = (3 << 22) | (1 << 12) | 6;

    #[test]
    fn without_a_pin_the_newest_is_tried_first_and_the_way_that_worked_before_it() {
        let (tried, pinned) = attempts(&offered(), None);
        assert_eq!(pinned, 0);
        assert_eq!(
            ways(&tried),
            [(None, Some(HEADERS_VERSION)), (None, None), (None, Some(V402)), (Some(0x31), Some(HEADERS_VERSION))]
        );
        // Nothing worked yet: as listed.
        assert_eq!(order(4, 0, usize::MAX), [0, 1, 2, 3]);
        // The way that last worked goes first, whichever it is.
        assert_eq!(order(4, 0, 0), [0, 1, 2, 3]);
        assert_eq!(order(4, 0, 3), [3, 0, 1, 2]);
        // An index of a longer list (no such way now) is not used.
        assert_eq!(order(4, 0, 4), [0, 1, 2, 3]);
        // Nothing offered: the runtime's pick alone.
        assert_eq!(ways(&attempts(&[], None).0), [(None, Some(HEADERS_VERSION)), (None, None)]);
    }

    #[test]
    fn a_pinned_version_is_tried_before_every_other_way() {
        let offered = offered();
        // The older one pinned: named to the runtime in the three tellings,
        // then the ways without a pin, less the pin's first again.
        let (tried, pinned) = attempts(&offered, Some(&offered[1]));
        assert_eq!(pinned, 3);
        assert_eq!(
            ways(&tried),
            [
                (Some(0x31), Some(HEADERS_VERSION)),
                (Some(0x31), None),
                (Some(0x31), Some(V316)),
                (None, Some(HEADERS_VERSION)),
                (None, None),
                (None, Some(V402)),
            ]
        );
        // The newest pinned: named as well, so the pick does not rest on
        // the runtime's.
        let (tried, pinned) = attempts(&offered, Some(&offered[0]));
        assert_eq!(pinned, 3);
        assert_eq!(ways(&tried)[..3], [(Some(0x40), Some(HEADERS_VERSION)), (Some(0x40), None), (Some(0x40), Some(V402))]);
        assert_eq!(
            ways(&tried)[3..],
            [(None, Some(HEADERS_VERSION)), (None, None), (None, Some(V402)), (Some(0x31), Some(HEADERS_VERSION))]
        );
    }

    #[test]
    fn the_way_that_last_worked_cannot_pass_a_pin_by() {
        // One of the pin's own ways worked: it goes first.
        assert_eq!(order(6, 3, 1), [1, 0, 2, 3, 4, 5]);
        assert_eq!(order(6, 3, 2), [2, 0, 1, 3, 4, 5]);
        // A way that is not the pin's worked (the runtime refused the pin):
        // the pin's ways are still tried first at the next making.
        for last in 3..6 {
            assert_eq!(order(6, 3, last), [0, 1, 2, 3, 4, 5], "{last}");
        }
        assert_eq!(order(6, 3, usize::MAX), [0, 1, 2, 3, 4, 5]);
    }

    #[test]
    fn a_frames_flags_are_the_swap_chains_and_the_debug_marks_asked() {
        let none = ffx::DebugMarks::default();
        // No mark asked: as before, off the swap chain unless AMD's presents.
        assert_eq!(frame_flags(false, none), NO_SWAP_CHAIN);
        assert_eq!(frame_flags(true, none), 0);
        // Each mark is its bit of the header's.
        let one = |list: &str, proxy: bool| frame_flags(proxy, ffx::DebugMarks::parse(list).0);
        assert_eq!(one("tear", false), NO_SWAP_CHAIN | 1);
        assert_eq!(one("reset", false), NO_SWAP_CHAIN | 2);
        assert_eq!(one("view", false), NO_SWAP_CHAIN | 4);
        assert_eq!(one("tear,reset,view", false), 0xf);
        assert_eq!(one("tear,reset,view", true), 0x7);
        // The pacing lines are AMD's swap chain's: only under it.
        assert_eq!(one("pacing", false), NO_SWAP_CHAIN);
        assert_eq!(one("pacing", true), 0x10);
        assert_eq!(one("tear,reset,view,pacing", false), 0xf);
        assert_eq!(one("tear,reset,view,pacing", true), 0x17);
        // A word that names no mark sets nothing.
        assert_eq!(one("lines,tear", false), NO_SWAP_CHAIN | 1);
    }

    #[test]
    fn the_pin_takes_the_values_the_upscalers_does() {
        let offered = offered();
        assert_eq!(ffx::pinned(Some("3.1"), &offered), Ok(Some((0x31, "3.1.6".to_owned()))));
        assert_eq!(ffx::pinned(Some("4"), &offered), Ok(Some((0x40, "4.0.2".to_owned()))));
        assert_eq!(ffx::pinned(Some("id:31"), &offered), Ok(Some((0x31, "3.1.6".to_owned()))));
        assert!(ffx::pinned(Some("2"), &offered).is_err());
    }
}
