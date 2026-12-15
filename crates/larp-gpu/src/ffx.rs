//! AMD's FidelityFX runtime on the host: the loader
//! `amd_fidelityfx_loader_dx12.dll` and the effect libraries beside it
//! (`amd_fidelityfx_upscaler_dx12.dll`, `amd_fidelityfx_framegeneration_dx12.dll`),
//! from the folder `LARP_FSR_PATH` names. FSR upscaling ([`crate::dlss`])
//! and FSR frame generation ([`crate::dlssfg`]) call it through [`api`].
//!
//! The runtime is loaded and called by function pointer, not linked:
//! nothing of AMD's is part of this program. Its API is the public one of
//! the SDK's headers (`ffx_api.h`, `dx12/ffx_api_dx12.h`, `ffx_upscale.h`,
//! `ffx_framegeneration.h`): five calls taking chains of descriptions, each
//! headed by its type and the next in the chain. The loader picks, for each
//! effect, the newest version the device has (FSR 4 on the AMD cards that
//! have it, else FSR 3.1); [`prepare`] says which versions it offers.

use std::ffi::c_void;
use std::sync::OnceLock;

use windows::core::Interface;

/// `ffxReturnCode_t` values (`FfxApiReturnCodes`).
pub const OK: u32 = 0;
pub const ERROR: u32 = 1;
pub const UNKNOWN_DESCTYPE: u32 = 2;
pub const PARAMETER: u32 = 6;

/// Description types (`ffx_api.h`, `ffx_api_dx12.h`, `ffx_upscale.h`,
/// `ffx_framegeneration.h`).
pub const QUERY_GET_VERSIONS: u64 = 4;
pub const QUERY_GET_PROVIDER_VERSION: u64 = 6;
pub const CREATE_BACKEND_DX12: u64 = 0x0000_0002;
pub const CREATE_UPSCALE: u64 = 0x0001_0000;
pub const DISPATCH_UPSCALE: u64 = 0x0001_0001;
pub const QUERY_UPSCALE_JITTER_PHASE_COUNT: u64 = 0x0001_0004;
pub const QUERY_UPSCALE_JITTER_OFFSET: u64 = 0x0001_0005;
/// `FFX_API_CONFIGURE_DESC_TYPE_UPSCALE_KEYVALUE`: one of the upscaler's
/// tuning values, by its key.
pub const CONFIGURE_UPSCALE_KEYVALUE: u64 = 0x0001_0007;
pub const QUERY_UPSCALE_GPU_MEMORY: u64 = 0x0001_0008;
pub const CREATE_UPSCALE_VERSION: u64 = 0x0001_000B;
pub const CREATE_FRAMEGENERATION: u64 = 0x0002_0001;
pub const CONFIGURE_FRAMEGENERATION: u64 = 0x0002_0002;
pub const DISPATCH_FRAMEGENERATION: u64 = 0x0002_0003;
pub const DISPATCH_FRAMEGENERATION_PREPARE: u64 = 0x0002_0004;
pub const DISPATCH_FRAMEGENERATION_PREPARE_CAMERAINFO: u64 = 0x0002_000A;
pub const QUERY_FRAMEGENERATION_GPU_MEMORY_USAGE: u64 = 0x0002_0007;
pub const DISPATCH_FRAMEGENERATION_PREPARE_V2: u64 = 0x0002_000C;
pub const CREATE_FRAMEGENERATION_VERSION: u64 = 0x0002_000E;
/// The frame generation swap chain (`ffx_api_framegeneration_dx12.h`):
/// wrapping a swap chain, its version, and waiting for its presents.
pub const CREATE_FGSWAPCHAIN_WRAP_DX12: u64 = 0x0003_0001;
/// `FFX_API_DESC_TYPE_OVERRIDE_VERSION`: chained at creation to pick a
/// provider by an id from [`versions`].
pub const OVERRIDE_VERSION: u64 = 5;
pub const DISPATCH_FGSWAPCHAIN_WAIT_FOR_PRESENTS_DX12: u64 = 0x0003_0007;
pub const CREATE_FGSWAPCHAIN_VERSION_DX12: u64 = 0x0003_000B;

/// `FfxApiResourceState`: the state a resource named in a description is
/// in, and is left in, around the call that records with it.
pub const STATE_UNORDERED_ACCESS: u32 = 1 << 1;
pub const STATE_COMPUTE_READ: u32 = 1 << 2;
pub const STATE_PIXEL_COMPUTE_READ: u32 = (1 << 3) | (1 << 2);

/// `FfxApiResourceDescription`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct ResourceDescription {
    pub kind: u32,
    pub format: u32,
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    pub mip_count: u32,
    pub flags: u32,
    pub usage: u32,
}

/// `FfxApiResource`: a resource named in a description.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Resource {
    pub resource: *mut c_void,
    pub description: ResourceDescription,
    pub state: u32,
}

impl Resource {
    /// None named.
    pub const NONE: Resource = Resource {
        resource: std::ptr::null_mut(),
        description: ResourceDescription { kind: 0, format: 0, width: 0, height: 0, depth: 0, mip_count: 0, flags: 0, usage: 0 },
        state: 0,
    };
}

/// `ffxApiGetSurfaceFormatDX12`: a DXGI format as the runtime names it
/// (0, unknown, for the ones it has none for).
pub fn surface_format(format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT) -> u32 {
    use windows::Win32::Graphics::Dxgi::Common::*;
    match format {
        DXGI_FORMAT_R32G32B32A32_TYPELESS => 1,
        DXGI_FORMAT_R32G32B32A32_UINT => 2,
        DXGI_FORMAT_R32G32B32A32_FLOAT => 3,
        DXGI_FORMAT_R16G16B16A16_FLOAT => 4,
        DXGI_FORMAT_R32G32_FLOAT => 6,
        DXGI_FORMAT_X32_TYPELESS_G8X24_UINT | DXGI_FORMAT_X24_TYPELESS_G8_UINT | DXGI_FORMAT_R8_UINT => 7,
        DXGI_FORMAT_R24G8_TYPELESS | DXGI_FORMAT_D24_UNORM_S8_UINT | DXGI_FORMAT_R24_UNORM_X8_TYPELESS | DXGI_FORMAT_R32_UINT => 8,
        DXGI_FORMAT_R8G8B8A8_TYPELESS => 9,
        DXGI_FORMAT_R8G8B8A8_UNORM => 10,
        DXGI_FORMAT_R8G8B8A8_SNORM => 11,
        DXGI_FORMAT_R8G8B8A8_UNORM_SRGB => 12,
        DXGI_FORMAT_B8G8R8A8_TYPELESS => 13,
        DXGI_FORMAT_B8G8R8A8_UNORM => 14,
        DXGI_FORMAT_B8G8R8A8_UNORM_SRGB => 15,
        DXGI_FORMAT_R11G11B10_FLOAT => 16,
        DXGI_FORMAT_R10G10B10A2_UNORM => 17,
        DXGI_FORMAT_R16G16_FLOAT => 18,
        DXGI_FORMAT_R16G16_UINT => 19,
        DXGI_FORMAT_R16_FLOAT => 21,
        DXGI_FORMAT_R16_UINT => 22,
        DXGI_FORMAT_D16_UNORM | DXGI_FORMAT_R16_UNORM => 23,
        DXGI_FORMAT_R16_SNORM => 24,
        DXGI_FORMAT_R8_UNORM | DXGI_FORMAT_A8_UNORM => 25,
        DXGI_FORMAT_R8G8_UNORM => 26,
        DXGI_FORMAT_R8G8_UINT => 27,
        DXGI_FORMAT_R32G8X24_TYPELESS
        | DXGI_FORMAT_D32_FLOAT_S8X24_UINT
        | DXGI_FORMAT_R32_FLOAT_X8X24_TYPELESS
        | DXGI_FORMAT_D32_FLOAT
        | DXGI_FORMAT_R32_FLOAT => 28,
        DXGI_FORMAT_R9G9B9E5_SHAREDEXP => 29,
        DXGI_FORMAT_R16G16B16A16_TYPELESS => 30,
        DXGI_FORMAT_R32G32_TYPELESS => 31,
        DXGI_FORMAT_R10G10B10A2_TYPELESS => 32,
        DXGI_FORMAT_R16G16_TYPELESS => 33,
        DXGI_FORMAT_R16_TYPELESS => 34,
        DXGI_FORMAT_R8_TYPELESS => 35,
        DXGI_FORMAT_R8G8_TYPELESS => 36,
        DXGI_FORMAT_R32_TYPELESS => 37,
        DXGI_FORMAT_R8_SNORM => 39,
        _ => 0,
    }
}

/// `ffxApiGetResourceDX12`: a texture of the host device in `state`, as a
/// description names it.
pub fn resource(texture: &windows::Win32::Graphics::Direct3D12::ID3D12Resource, state: u32) -> Resource {
    use windows::Win32::Graphics::Direct3D12::{
        D3D12_RESOURCE_DIMENSION_TEXTURE1D, D3D12_RESOURCE_DIMENSION_TEXTURE2D, D3D12_RESOURCE_DIMENSION_TEXTURE3D,
        D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
    };
    use windows::Win32::Graphics::Dxgi::Common::*;
    // SAFETY: a live resource.
    let desc = unsafe { texture.GetDesc() };
    /// `FfxApiResourceUsage`.
    const DEPTH_TARGET: u32 = 1 << 2;
    const STENCIL_TARGET: u32 = 1 << 5;
    const UAV: u32 = 1 << 1;
    let mut usage = match desc.Format {
        DXGI_FORMAT_D16_UNORM | DXGI_FORMAT_D32_FLOAT => DEPTH_TARGET,
        DXGI_FORMAT_D24_UNORM_S8_UINT | DXGI_FORMAT_D32_FLOAT_S8X24_UINT => DEPTH_TARGET | STENCIL_TARGET,
        _ => 0,
    };
    if desc.Flags.contains(D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS) {
        usage |= UAV;
    }
    // `FfxApiResourceType` (`ffxApiGetResourceDX12`): buffer 0, 1D 1, 2D 2,
    // cube 3 (a 2D texture of six layers), 3D 4.
    let kind = match (desc.Dimension, desc.DepthOrArraySize) {
        (D3D12_RESOURCE_DIMENSION_TEXTURE1D, _) => 1,
        (D3D12_RESOURCE_DIMENSION_TEXTURE2D, 6) => 3,
        (D3D12_RESOURCE_DIMENSION_TEXTURE2D, _) => 2,
        (D3D12_RESOURCE_DIMENSION_TEXTURE3D, _) => 4,
        _ => 0,
    };
    Resource {
        resource: texture.as_raw(),
        description: ResourceDescription {
            kind,
            format: surface_format(desc.Format),
            width: desc.Width as u32,
            height: desc.Height,
            depth: u32::from(desc.DepthOrArraySize),
            mip_count: u32::from(desc.MipLevels),
            flags: 0,
            usage,
        },
        state,
    }
}

/// `ffxApiHeader`: every description starts with one.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Header {
    pub kind: u64,
    pub next: *mut Header,
}

impl Header {
    pub const fn new(kind: u64) -> Self {
        Self { kind, next: std::ptr::null_mut() }
    }
}

/// `ffxCreateBackendDX12Desc`: chained to an effect's creation, the device
/// it runs on.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct BackendDx12 {
    pub header: Header,
    pub device: *mut c_void,
}

/// `ffxOverrideVersion`: chained to an effect's creation, the version (an
/// id [`versions`] gives) to make it with instead of the newest.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct OverrideVersion {
    pub header: Header,
    pub id: u64,
}

/// `ffxQueryDescGetVersions`.
#[repr(C)]
struct GetVersions {
    header: Header,
    create_desc_type: u64,
    device: *mut c_void,
    count: *mut u64,
    ids: *mut u64,
    names: *mut *const u8,
}

/// `ffxQueryGetProviderVersion`.
#[repr(C)]
pub struct ProviderVersion {
    pub header: Header,
    pub id: u64,
    pub name: *const u8,
}

pub type Context = *mut c_void;
type Create = unsafe extern "C" fn(*mut Context, *mut Header, *const c_void) -> u32;
type Destroy = unsafe extern "C" fn(*mut Context, *const c_void) -> u32;
type Configure = unsafe extern "C" fn(*mut Context, *const Header) -> u32;
type Query = unsafe extern "C" fn(*mut Context, *mut Header) -> u32;
type Dispatch = unsafe extern "C" fn(*mut Context, *const Header) -> u32;

/// The runtime's five calls. A context is not thread-safe
/// (`frame-interpolation-api.md`, "Thread safety"): each is used under a
/// lock of its own.
pub struct Api {
    pub create: Create,
    pub destroy: Destroy,
    pub configure: Configure,
    pub query: Query,
    pub dispatch: Dispatch,
}

static API: OnceLock<Api> = OnceLock::new();

/// The runtime, once [`prepare`] loaded it.
pub fn api() -> Option<&'static Api> {
    API.get()
}

/// A [`BackendDx12`] for the host device; `None` before the device is made.
pub fn backend() -> Option<BackendDx12> {
    let host = crate::host::host()?;
    Some(BackendDx12 { header: Header::new(CREATE_BACKEND_DX12), device: host.device.as_raw() })
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn export(module: usize, name: &std::ffi::CStr) -> Result<usize, String> {
    use windows_sys::Win32::System::LibraryLoader::GetProcAddress;
    // SAFETY: a loaded module and a terminated name.
    match unsafe { GetProcAddress(module as _, name.as_ptr().cast()) } {
        Some(f) => Ok(f as usize),
        None => Err(format!("the FidelityFX loader has no {}", name.to_string_lossy())),
    }
}

/// The versions the runtime offers on the host device for an effect,
/// newest first as the runtime lists them: (id, name).
pub fn versions(create_desc_type: u64) -> Vec<(u64, String)> {
    let (Some(api), Some(host)) = (api(), crate::host::host()) else { return Vec::new() };
    let mut count = 0u64;
    let mut q = GetVersions {
        header: Header::new(QUERY_GET_VERSIONS),
        create_desc_type,
        device: host.device.as_raw(),
        count: &mut count,
        ids: std::ptr::null_mut(),
        names: std::ptr::null_mut(),
    };
    // SAFETY: the runtime's query with no context; it writes the count.
    if unsafe { (api.query)(std::ptr::null_mut(), &mut q.header) } != OK || count == 0 {
        return Vec::new();
    }
    let mut ids = vec![0u64; count as usize];
    let mut names = vec![std::ptr::null::<u8>(); count as usize];
    q.ids = ids.as_mut_ptr();
    q.names = names.as_mut_ptr();
    // SAFETY: arrays of `count` entries, as the first call said.
    if unsafe { (api.query)(std::ptr::null_mut(), &mut q.header) } != OK {
        return Vec::new();
    }
    ids.iter()
        .zip(&names)
        .take(count as usize)
        .map(|(&id, &name)| {
            let text = if name.is_null() {
                String::from("?")
            } else {
                // SAFETY: a terminated string the runtime keeps.
                unsafe { std::ffi::CStr::from_ptr(name.cast()) }.to_string_lossy().into_owned()
            };
            (id, text)
        })
        .collect()
}

/// The three numbers of a version as the runtime names it ("3.1.6", or
/// with more after a space: "4.0.1 *"). `None`: not three numbers.
pub(crate) fn version_numbers(name: &str) -> Option<(u32, u32, u32)> {
    let mut parts = name.split_whitespace().next()?.split('.').map(|p| p.parse::<u32>().ok());
    let numbers = (parts.next()??, parts.next()??, parts.next()??);
    parts.next().is_none().then_some(numbers)
}

/// What a version pin names (`LARP_FSR_VERSION`): one of the providers
/// [`versions`] lists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Pin {
    /// The start of a version's name, in whole numbers: `4`, `3.1`, `3.1.6`.
    Version(String),
    /// A provider's id, written `id:<hex>`: two providers can share a name.
    Id(u64),
}

impl Pin {
    /// A pin's text: numbers with dots between them, or `id:` and a hex
    /// number (with or without `0x`). `None`: neither.
    pub(crate) fn parse(text: &str) -> Option<Pin> {
        let text = text.trim();
        if let Some(id) = text.get(..3).filter(|p| p.eq_ignore_ascii_case("id:")).map(|_| text[3..].trim()) {
            let digits = id.strip_prefix("0x").or_else(|| id.strip_prefix("0X")).unwrap_or(id);
            // (`from_str_radix` alone would take a sign.)
            let hex = !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_hexdigit());
            return hex.then(|| u64::from_str_radix(digits, 16).ok()).flatten().map(Pin::Id);
        }
        let numbers = !text.is_empty() && text.split('.').all(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
        numbers.then(|| Pin::Version(text.to_owned()))
    }

    /// The first provider of `offered` (in the runtime's order, newest
    /// first) the pin names: the one of its id, or the first whose name
    /// starts with its numbers, whole (`3.1` names 3.1.6, not 3.10.0).
    pub(crate) fn pick<'a>(&self, offered: &'a [(u64, String)]) -> Option<&'a (u64, String)> {
        match self {
            Pin::Id(id) => offered.iter().find(|(offered, _)| offered == id),
            Pin::Version(numbers) => offered.iter().find(|(_, name)| {
                name.trim_start().strip_prefix(numbers.as_str()).is_some_and(|rest| !rest.starts_with(|c: char| c.is_ascii_digit()))
            }),
        }
    }
}

/// The provider a version pin's text names among those `offered`.
/// `Ok(None)`: no pin (unset or empty), the runtime picks the newest;
/// `Err`: the pin is not understood or names none offered, in words for
/// the log, and the runtime picks the newest as well.
pub(crate) fn pinned(text: Option<&str>, offered: &[(u64, String)]) -> Result<Option<(u64, String)>, String> {
    let Some(text) = text.map(str::trim).filter(|t| !t.is_empty()) else { return Ok(None) };
    let pin = Pin::parse(text).ok_or_else(|| {
        format!("\"{text}\" is not a version (as 3.1 or 4) nor a provider's id (as id:<hex>); offered: {}", listed(offered))
    })?;
    match pin.pick(offered) {
        Some(provider) => Ok(Some(provider.clone())),
        None => Err(format!("\"{text}\" names none of the versions offered here: {}", listed(offered))),
    }
}

/// `LARP_FSR_DEBUG`: the debug marks FSR is asked to draw, a list of words
/// with commas between them. Of FSR frame generation (`crate::fsrfg`):
/// `tear` its tear lines, `reset` its reset indicators, `view` its debug
/// view, `pacing` its pacing lines (drawn by AMD's swap chain, so only
/// under `LARP_FSR_FG_PROXY=1`). Of the FSR upscaler (`crate::fsr`):
/// `upscaler`, its debug view.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct DebugMarks {
    pub tear: bool,
    pub reset: bool,
    pub view: bool,
    pub pacing: bool,
    pub upscaler: bool,
}

impl DebugMarks {
    /// The marks a list names (any case, spaces around the words), and
    /// the words of it that name none, which are left out.
    pub(crate) fn parse(list: &str) -> (DebugMarks, Vec<String>) {
        let mut marks = DebugMarks::default();
        let mut unknown = Vec::new();
        for word in list.split(',').map(str::trim).filter(|w| !w.is_empty()) {
            match word.to_ascii_lowercase().as_str() {
                "tear" => marks.tear = true,
                "reset" => marks.reset = true,
                "view" => marks.view = true,
                "pacing" => marks.pacing = true,
                "upscaler" => marks.upscaler = true,
                _ => unknown.push(word.to_owned()),
            }
        }
        (marks, unknown)
    }
}

/// The debug marks `LARP_FSR_DEBUG` asks for; none when it is unset. Read
/// once, at the first ask: the words that name no mark are said then, in
/// one line.
pub(crate) fn debug_marks() -> DebugMarks {
    static MARKS: OnceLock<DebugMarks> = OnceLock::new();
    *MARKS.get_or_init(|| {
        let Ok(list) = std::env::var("LARP_FSR_DEBUG") else { return DebugMarks::default() };
        let (marks, unknown) = DebugMarks::parse(&list);
        if !unknown.is_empty() {
            tracing::warn!(
                "FSR: LARP_FSR_DEBUG names no debug mark by {}; left out (the marks: tear, reset, view, pacing, upscaler)",
                unknown.join(", ")
            );
        }
        if marks != DebugMarks::default() {
            tracing::info!(?marks, "FSR: LARP_FSR_DEBUG asks for debug marks");
        }
        marks
    })
}

/// The setting that has Proton's AMD driver shim (`amdxc64.dll`) report
/// FP8 matrix work on RDNA3, emulated: `DXIL_SPIRV_CONFIG=wmma_rdna3_workaround`.
const FP8_EMULATION: (&std::ffi::CStr, &std::ffi::CStr) = (c"DXIL_SPIRV_CONFIG", c"wmma_rdna3_workaround");

/// While one lives, [`FP8_EMULATION`] is out of the environment the shim
/// reads (ucrtbase's: it asks `getenv` at each support check), so FSR 4's
/// upscaler made meanwhile takes its INT8 model, as without the setting.
/// With the setting its FP8 model, emulated, took over a minute to compile
/// at the first dispatch in one run, and AMD's shim itself warns against
/// it. FSR 4's frame generation has only the FP8 model and is made with
/// the setting. vkd3d-proton's shader translator reads it once, at the
/// first shader it translates, and keeps it.
pub(crate) struct WithoutFp8Emulation {
    putenv: Option<unsafe extern "C" fn(*const u8, *const u8) -> i32>,
}

impl WithoutFp8Emulation {
    pub(crate) fn new() -> Self {
        type Getenv = unsafe extern "C" fn(*const u8) -> *const u8;
        type Putenv = unsafe extern "C" fn(*const u8, *const u8) -> i32;
        let none = WithoutFp8Emulation { putenv: None };
        let ucrt = wide("ucrtbase.dll");
        // SAFETY: a terminated name; the module is loaded in every process
        // under Wine (the shim imports it).
        let module = unsafe { windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(ucrt.as_ptr()) };
        if module.is_null() {
            return none;
        }
        let (Ok(getenv), Ok(putenv)) = (export(module as usize, c"getenv"), export(module as usize, c"_putenv_s")) else {
            return none;
        };
        // SAFETY: ucrtbase's exports, of these signatures.
        let (getenv, putenv) =
            unsafe { (std::mem::transmute::<usize, Getenv>(getenv), std::mem::transmute::<usize, Putenv>(putenv)) };
        let (name, value) = FP8_EMULATION;
        // SAFETY: a terminated name; the value is read at once.
        let now = unsafe { getenv(name.as_ptr().cast()) };
        // SAFETY: a terminated string of the environment's.
        if now.is_null() || unsafe { std::ffi::CStr::from_ptr(now.cast()) } != value {
            return none;
        }
        // SAFETY: terminated strings; an empty value takes the name out.
        if unsafe { putenv(name.as_ptr().cast(), c"".as_ptr().cast()) } != 0 {
            return none;
        }
        static SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if !SAID.swap(true, std::sync::atomic::Ordering::Relaxed) {
            tracing::info!(
                "FSR: DXIL_SPIRV_CONFIG is out of the AMD shim's sight while the upscaler is made, so it takes FSR 4's \
                 INT8 model, not the FP8 one emulated (said once)"
            );
        }
        WithoutFp8Emulation { putenv: Some(putenv) }
    }
}

impl Drop for WithoutFp8Emulation {
    fn drop(&mut self) {
        if let Some(putenv) = self.putenv {
            let (name, value) = FP8_EMULATION;
            // SAFETY: terminated strings.
            unsafe { putenv(name.as_ptr().cast(), value.as_ptr().cast()) };
        }
    }
}

/// The version a made context runs, as the runtime names it.
pub fn provider(context: &mut Context) -> Option<String> {
    provider_id(context).map(|(_, name)| name)
}

/// The provider a made context runs: its id, as [`versions`] lists it, and
/// the version the runtime names it by. Two providers can share a name (two
/// upscalers are "4.1.2"); the id tells them apart.
pub fn provider_id(context: &mut Context) -> Option<(u64, String)> {
    let api = api()?;
    let mut q = ProviderVersion { header: Header::new(QUERY_GET_PROVIDER_VERSION), id: 0, name: std::ptr::null() };
    // SAFETY: a context the runtime made; it writes the id and the name's
    // pointer.
    if unsafe { (api.query)(context, &mut q.header) } != OK || q.name.is_null() {
        return None;
    }
    // SAFETY: a terminated string the runtime keeps.
    Some((q.id, unsafe { std::ffi::CStr::from_ptr(q.name.cast()) }.to_string_lossy().into_owned()))
}

/// The versions of a list as the log names them, each with its provider's
/// id, in the list's order: "4.1.2 (id 0x1a), 3.1.6 (id 0x2b)"; "none" for
/// an empty list.
fn listed(versions: &[(u64, String)]) -> String {
    if versions.is_empty() {
        return "none".to_owned();
    }
    versions.iter().map(|(id, name)| format!("{name} (id {id:#x})")).collect::<Vec<_>>().join(", ")
}

/// Loads the runtime from `LARP_FSR_PATH` once the host device is made.
/// Ok: the line to print, with the versions offered on this device; Err:
/// why FSR is not there. Calling again returns the first answer.
pub fn prepare() -> Result<String, String> {
    static ANSWER: OnceLock<Result<String, String>> = OnceLock::new();
    ANSWER.get_or_init(load).clone()
}

/// Resolves the folder containing `amd_fidelityfx_loader_dx12.dll`: explicit
/// `LARP_FSR_PATH`, else `fsr/`, `bin/fsr/`, or the executable's own folder
/// beside `larp.exe` (matching native Windows layouts).
fn resolve_fsr_folder(
    env_fsr: Option<&str>,
    exe_dir: Option<&std::path::Path>,
) -> Result<String, String> {
    if let Some(folder) = env_fsr.map(str::trim).filter(|p| !p.is_empty()) {
        return Ok(folder.to_owned());
    }
    if let Some(dir) = exe_dir {
        for cand in [dir.join("fsr"), dir.join("bin").join("fsr"), dir.to_path_buf()] {
            if cand.join("amd_fidelityfx_loader_dx12.dll").is_file() {
                return Ok(cand.to_string_lossy().into_owned());
            }
        }
    }
    Err(
        "LARP_FSR_PATH unset and no amd_fidelityfx_loader_dx12.dll in fsr\\ beside larp.exe"
            .to_owned(),
    )
}

fn load() -> Result<String, String> {
    use windows_sys::Win32::System::LibraryLoader::{LOAD_WITH_ALTERED_SEARCH_PATH, LoadLibraryExW};
    crate::host::host().ok_or("no host D3D12 device")?;
    let exe_dir = std::env::current_exe().ok().and_then(|p| p.parent().map(std::path::Path::to_path_buf));
    let folder = resolve_fsr_folder(std::env::var("LARP_FSR_PATH").ok().as_deref(), exe_dir.as_deref())?;
    let path = format!(r"{}\amd_fidelityfx_loader_dx12.dll", folder.trim_end_matches(['\\', '/']));
    let w = wide(&path);
    // SAFETY: a terminated path. The altered search finds the effect
    // libraries the loader loads from its own folder.
    let module = unsafe { LoadLibraryExW(w.as_ptr(), std::ptr::null_mut(), LOAD_WITH_ALTERED_SEARCH_PATH) };
    if module.is_null() {
        return Err(format!("no FidelityFX loader at {path}"));
    }
    let module = module as usize;
    let (create, destroy, configure, query, dispatch) = (
        export(module, c"ffxCreateContext")?,
        export(module, c"ffxDestroyContext")?,
        export(module, c"ffxConfigure")?,
        export(module, c"ffxQuery")?,
        export(module, c"ffxDispatch")?,
    );
    // SAFETY: the loader's exports, of these signatures (`ffx_api.h`).
    let api = unsafe {
        Api {
            create: std::mem::transmute::<usize, Create>(create),
            destroy: std::mem::transmute::<usize, Destroy>(destroy),
            configure: std::mem::transmute::<usize, Configure>(configure),
            query: std::mem::transmute::<usize, Query>(query),
            dispatch: std::mem::transmute::<usize, Dispatch>(dispatch),
        }
    };
    let _ = API.set(api);
    let upscaler = listed(&versions(CREATE_UPSCALE));
    let framegeneration = listed(&versions(CREATE_FRAMEGENERATION));
    Ok(format!("FidelityFX loader {path}; upscaler versions {upscaler}; frame generation versions {framegeneration}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_are_listed_with_their_ids() {
        // Two upscalers of one name, as the runtime lists them on an FSR 4
        // card: only the id tells them apart.
        let offered = [
            (0x1234_5678_9abc_def0, "4.1.2".to_owned()),
            (0x0fed_cba9_8765_4321, "4.1.2".to_owned()),
            (0x2a, "3.1.6".to_owned()),
        ];
        assert_eq!(
            listed(&offered),
            "4.1.2 (id 0x123456789abcdef0), 4.1.2 (id 0xfedcba987654321), 3.1.6 (id 0x2a)"
        );
        assert_eq!(listed(&[]), "none");
    }

    #[test]
    fn the_debug_marks_are_the_words_of_the_list_and_the_rest_is_named() {
        assert_eq!(DebugMarks::parse(""), (DebugMarks::default(), vec![]));
        assert_eq!(DebugMarks::parse(" , ,"), (DebugMarks::default(), vec![]));
        let only = |list: &str| DebugMarks::parse(list).0;
        assert_eq!(only("tear"), DebugMarks { tear: true, ..Default::default() });
        assert_eq!(only("reset"), DebugMarks { reset: true, ..Default::default() });
        assert_eq!(only("view"), DebugMarks { view: true, ..Default::default() });
        assert_eq!(only("pacing"), DebugMarks { pacing: true, ..Default::default() });
        assert_eq!(only("upscaler"), DebugMarks { upscaler: true, ..Default::default() });
        let all = DebugMarks { tear: true, reset: true, view: true, pacing: true, upscaler: true };
        assert_eq!(DebugMarks::parse("tear,reset,view,pacing,upscaler"), (all, vec![]));
        assert_eq!(DebugMarks::parse(" Tear , RESET,view ,pacing,tear, Upscaler"), (all, vec![]));
        // Frame generation's view and the upscaler's are two words.
        assert!(!only("view").upscaler && !only("upscaler").view);
        // Words that name no mark are given back, as written, and the rest
        // of the list still counts.
        let (marks, unknown) = DebugMarks::parse("tear, lines ,1,view,Everything");
        assert_eq!(marks, DebugMarks { tear: true, view: true, ..Default::default() });
        assert_eq!(unknown, ["lines", "1", "Everything"]);
    }

    #[test]
    fn a_versions_numbers_are_read_from_its_name() {
        assert_eq!(version_numbers("3.1.6"), Some((3, 1, 6)));
        assert_eq!(version_numbers("4.0.1 *"), Some((4, 0, 1)));
        assert_eq!(version_numbers(" 2.3.4"), Some((2, 3, 4)));
        for name in ["", "?", "3.1", "3.1.x", "3.1.6.1", "v3.1.6"] {
            assert_eq!(version_numbers(name), None, "{name:?}");
        }
    }

    /// The upscalers of an FSR 4 card, as the runtime lists them: two of
    /// one name.
    fn upscalers() -> Vec<(u64, String)> {
        vec![(0xa1, "4.1.2".to_owned()), (0xb2, "4.1.2".to_owned()), (0xc3, "3.1.6".to_owned()), (0xd4, "2.3.4".to_owned())]
    }

    #[test]
    fn a_pin_by_version_takes_the_first_offered_of_that_version() {
        let offered = upscalers();
        let id = |text: &str| pinned(Some(text), &offered).map(|p| p.map(|(id, _)| id));
        // Of two with one name, the first as the runtime lists them.
        assert_eq!(id("4"), Ok(Some(0xa1)));
        assert_eq!(id("4.1"), Ok(Some(0xa1)));
        assert_eq!(id("4.1.2"), Ok(Some(0xa1)));
        assert_eq!(id("3.1"), Ok(Some(0xc3)));
        assert_eq!(id(" 3.1.6 "), Ok(Some(0xc3)));
        assert_eq!(id("2"), Ok(Some(0xd4)));
        assert_eq!(pinned(Some("3"), &offered), Ok(Some((0xc3, "3.1.6".to_owned()))));
        // Whole numbers: 3.1 is not 3.10 or 3.16, 4 is not 41.
        let odd = [(1, "41.0.0".to_owned()), (2, "3.10.0".to_owned()), (3, "3.16".to_owned()), (4, "3.1.6 *".to_owned())];
        assert_eq!(Pin::parse("4").unwrap().pick(&odd), None);
        assert_eq!(Pin::parse("3.1").unwrap().pick(&odd), Some(&odd[3]));
        assert_eq!(Pin::parse("3.1.6").unwrap().pick(&odd), Some(&odd[3]));
    }

    #[test]
    fn a_pin_by_id_tells_two_of_one_name_apart() {
        let offered = upscalers();
        assert_eq!(pinned(Some("id:b2"), &offered), Ok(Some((0xb2, "4.1.2".to_owned()))));
        assert_eq!(pinned(Some("id:0xB2"), &offered), Ok(Some((0xb2, "4.1.2".to_owned()))));
        assert_eq!(pinned(Some("ID: a1"), &offered), Ok(Some((0xa1, "4.1.2".to_owned()))));
        assert_eq!(Pin::parse("id:ffffffffffffffff"), Some(Pin::Id(u64::MAX)));
        // An id is not read as a version, nor a version as an id.
        assert_eq!(Pin::parse("id:4"), Some(Pin::Id(4)));
        assert_eq!(Pin::parse("4"), Some(Pin::Version("4".to_owned())));
    }

    #[test]
    fn a_pin_that_names_nothing_falls_to_the_newest_and_says_why() {
        let offered = upscalers();
        // No pin: nothing to say.
        assert_eq!(pinned(None, &offered), Ok(None));
        assert_eq!(pinned(Some(""), &offered), Ok(None));
        assert_eq!(pinned(Some("  "), &offered), Ok(None));
        // Not offered: the list is named.
        for text in ["5", "3.2", "4.1.3", "id:99", "3.1.6.1"] {
            let why = pinned(Some(text), &offered).unwrap_err();
            assert!(why.contains(text) && why.contains("3.1.6 (id 0xc3)"), "{text}: {why}");
        }
        // Not understood.
        for text in ["newest", "fsr3", "3.", ".1", "3..1", "id:", "id:xyz", "id:1ffffffffffffffff", "v4", "-4", "id:+a1", "id:0x+a1"] {
            assert_eq!(Pin::parse(text), None, "{text}");
            assert!(pinned(Some(text), &offered).is_err(), "{text}");
        }
        // Nothing offered at all.
        assert!(pinned(Some("4"), &[]).unwrap_err().contains("none"));
    }

    #[test]
    fn fsr_folder_falls_back_to_relative_windows_dirs() {
        let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("larp-fsr-dir-{}-{nonce}", std::process::id()));
        std::fs::create_dir_all(root.join("fsr")).unwrap();
        assert!(resolve_fsr_folder(None, Some(&root)).is_err());
        std::fs::write(root.join("fsr").join("amd_fidelityfx_loader_dx12.dll"), b"stub").unwrap();
        assert_eq!(
            resolve_fsr_folder(None, Some(&root)).unwrap(),
            root.join("fsr").to_string_lossy().into_owned()
        );
        assert_eq!(resolve_fsr_folder(Some("C:\\custom\\fsr"), Some(&root)).unwrap(), "C:\\custom\\fsr");
        std::fs::remove_dir_all(&root).unwrap();
    }
}
