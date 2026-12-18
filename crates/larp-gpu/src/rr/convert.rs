//! The pass that makes Ray Reconstruction's guides ([`super`]) from the
//! title's G-buffer, recorded where the upscaler dispatch stands, ahead of
//! the evaluation that reads them (`convert.hlsl`).
//!
//! Its outputs ([`Outputs`]) are one set per render size, with two history
//! textures it writes in turn ([`history_pick`]): written and read on the
//! dispatch's list, ordered by their transitions. Its views ([`Views`]) are
//! all written when the dispatch is recorded, before the pass's table is
//! set, and never again while a list that named them may run: each
//! dispatch has its own heap, reused only once every list that named it
//! has been reset.
//!
//! The standard shader has no probe instructions. The optional audit
//! shader samples selected pixels into an independent, per-dispatch buffer.

mod probe;

use super::alignment::{self, Alignment, Last, Sample};

use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;

use crate::host::{HostList, transition};

const SOURCE: &str = include_str!("convert.hlsl");
const AUDIT_SOURCE: &str = concat!("#define RR_PROBE 1\n", include_str!("convert.hlsl"));
const CONSTANTS: u32 = 48;
/// Views in a heap: albedo, normals, specular, depth, the hit distance copy
/// and its marker, the motion vectors, the last frame's history; then the
/// outputs: albedo, specular, normals, hit distance, history, responsivity,
/// and optional sparse audit counters (null for ordinary frames).
const SRVS: u32 = 8;
const VIEWS: u32 = SRVS + 7;
const GROUP: u32 = 16;
/// Heaps kept at most: dispatches whose lists have not been reset yet.
const MOST_VIEWS: usize = 32;

// The pass's flags (`convert.hlsl`).
const HIT: u32 = 1;
const DEPTH: u32 = 2;
const DEPTH_INVERTED: u32 = 4;
const ALBEDO_DECODE: u32 = 8;
const CAMERA: u32 = 16;
const SPECULAR_SHIFT: u32 = 5;
const VECTORS: u32 = 128;
const HISTORY: u32 = 256;
const RESPONSIVITY: u32 = 512;
const PHASE: u32 = 1024;
const PREV_DEPTH: u32 = 2048;
const HIT_INCLUDES_VIEW_DEPTH: u32 = 4096;

/// The state our outputs rest in: read by NGX's evaluation, a compute
/// shader's read.
const REST: D3D12_RESOURCE_STATES = D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE;
/// Buffers rest as every submission leaves them: common.
const BUFFER_REST: D3D12_RESOURCE_STATES = D3D12_RESOURCE_STATE_COMMON;

/// The root signature and pipeline, made once.
struct Pass {
    root: ID3D12RootSignature,
    pipeline: ID3D12PipelineState,
}

// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Pass {}
// SAFETY: as above.
unsafe impl Sync for Pass {}

fn pass(device: &ID3D12Device) -> Result<&'static Pass, String> {
    static PASS: OnceLock<Result<Pass, String>> = OnceLock::new();
    PASS.get_or_init(|| {
        let made = (|| {
            let source = if alignment::options().audit { AUDIT_SOURCE } else { SOURCE };
            let code = crate::host::compile(source, windows::core::s!("main"), windows::core::s!("cs_5_1"))
                .map_err(|e| format!("the guide pass did not compile ({e})"))?;
            let root = root_signature(device)?;
            // SAFETY: the description points at the live code and root
            // signature through the call.
            unsafe {
                let pipeline: ID3D12PipelineState = device
                    .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                        pRootSignature: std::mem::transmute_copy(&root),
                        CS: D3D12_SHADER_BYTECODE { pShaderBytecode: code.as_ptr().cast(), BytecodeLength: code.len() },
                        ..Default::default()
                    })
                    .map_err(|e| format!("the guide pass's pipeline ({e})"))?;
                Ok(Pass { root, pipeline })
            }
        })();
        match &made {
            Ok(_) => tracing::info!("Ray Reconstruction: the guide pass is ready"),
            Err(why) => tracing::warn!("Ray Reconstruction: {why}; DLSS Super Resolution runs"),
        }
        made
    })
    .as_ref()
    .map_err(Clone::clone)
}

/// The pass's root signature, version 1.1: [`CONSTANTS`] root constants at
/// `b0`, then one table of the [`SRVS`] inputs from `t0` and the outputs
/// from `u0`. Its views are static (version 1.1's default): every one is
/// written at the dispatch ([`record`]), before the table is set, and none
/// changes until the list has run. Their data is volatile: the hit
/// distance copy is written on another list.
fn root_signature(device: &ID3D12Device) -> Result<ID3D12RootSignature, String> {
    let ranges = [
        D3D12_DESCRIPTOR_RANGE1 {
            RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
            NumDescriptors: SRVS,
            BaseShaderRegister: 0,
            RegisterSpace: 0,
            Flags: D3D12_DESCRIPTOR_RANGE_FLAG_DATA_VOLATILE,
            OffsetInDescriptorsFromTableStart: 0,
        },
        D3D12_DESCRIPTOR_RANGE1 {
            RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_UAV,
            NumDescriptors: VIEWS - SRVS,
            BaseShaderRegister: 0,
            RegisterSpace: 0,
            Flags: D3D12_DESCRIPTOR_RANGE_FLAG_DATA_VOLATILE,
            OffsetInDescriptorsFromTableStart: SRVS,
        },
    ];
    let params = [
        D3D12_ROOT_PARAMETER1 {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
            Anonymous: D3D12_ROOT_PARAMETER1_0 {
                Constants: D3D12_ROOT_CONSTANTS { ShaderRegister: 0, RegisterSpace: 0, Num32BitValues: CONSTANTS },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
        },
        D3D12_ROOT_PARAMETER1 {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
            Anonymous: D3D12_ROOT_PARAMETER1_0 {
                DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE1 {
                    NumDescriptorRanges: ranges.len() as u32,
                    pDescriptorRanges: ranges.as_ptr(),
                },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
        },
    ];
    let desc = D3D12_VERSIONED_ROOT_SIGNATURE_DESC {
        Version: D3D_ROOT_SIGNATURE_VERSION_1_1,
        Anonymous: D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 {
            Desc_1_1: D3D12_ROOT_SIGNATURE_DESC1 {
                NumParameters: params.len() as u32,
                pParameters: params.as_ptr(),
                NumStaticSamplers: 0,
                pStaticSamplers: std::ptr::null(),
                Flags: D3D12_ROOT_SIGNATURE_FLAG_NONE,
            },
        },
    };
    let mut blob: Option<windows::Win32::Graphics::Direct3D::ID3DBlob> = None;
    let mut error: Option<windows::Win32::Graphics::Direct3D::ID3DBlob> = None;
    // SAFETY: the description points at `params` and `ranges`, alive here;
    // the blobs' own bytes are read while they live.
    unsafe {
        if let Err(e) = D3D12SerializeVersionedRootSignature(&desc, &mut blob, Some(&mut error)) {
            let why = error.map_or_else(String::new, |error| {
                let text = std::slice::from_raw_parts(error.GetBufferPointer().cast::<u8>(), error.GetBufferSize());
                format!(": {}", String::from_utf8_lossy(text).trim_end())
            });
            return Err(format!("the guide pass's root signature was not serialized ({e}{why})"));
        }
        let blob = blob.ok_or("the guide pass's root signature was not serialized")?;
        let bytes = std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize());
        device.CreateRootSignature(0, bytes).map_err(|e| format!("the guide pass's root signature ({e})"))
    }
}

/// A committed resource of ours in the card's memory, in `state`, counted
/// with Ray Reconstruction's memory. Committed: its memory starts zeroed.
fn committed(
    device: &ID3D12Device,
    desc: &D3D12_RESOURCE_DESC,
    state: D3D12_RESOURCE_STATES,
) -> windows::core::Result<ID3D12Resource> {
    let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
    let mut made: Option<ID3D12Resource> = None;
    // SAFETY: plain creation of a resource.
    unsafe { device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, desc, state, None, &mut made) }?;
    let made = made.ok_or_else(windows::core::Error::empty)?;
    crate::hostmem::committed(crate::hostmem::Pool::RayReconstruction, &heap, &made);
    Ok(made)
}

/// A committed texture of ours in `state` ([`committed`]).
pub(crate) fn texture(
    device: &ID3D12Device,
    desc: &D3D12_RESOURCE_DESC,
    state: D3D12_RESOURCE_STATES,
    what: &str,
) -> Result<ID3D12Resource, String> {
    committed(device, desc, state)
        .map_err(|e| format!("{what} ({}x{} format {}) could not be made ({e})", desc.Width, desc.Height, desc.Format.0))
}

/// A committed buffer of ours of `bytes`, in the common state, zeroed
/// ([`committed`]).
pub(crate) fn buffer(
    device: &ID3D12Device,
    bytes: u64,
    flags: D3D12_RESOURCE_FLAGS,
    what: &str,
) -> Result<ID3D12Resource, String> {
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: bytes,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_UNKNOWN,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: flags,
        ..Default::default()
    };
    committed(device, &desc, BUFFER_REST).map_err(|e| format!("{what} ({bytes} bytes) could not be made ({e})"))
}

/// The guides of one render size, the pass's two histories, and which of
/// them the last pass wrote.
pub(crate) struct Outputs {
    size: [u32; 2],
    pub albedo: ID3D12Resource,
    pub specular: ID3D12Resource,
    pub normals: ID3D12Resource,
    pub hit: ID3D12Resource,
    pub responsivity: ID3D12Resource,
    history: [ID3D12Resource; 2],
    /// The last pass's frame and generation, and the history it wrote.
    last: Mutex<Option<Last>>,
}

// SAFETY: D3D12 resources, free-threaded.
unsafe impl Send for Outputs {}
// SAFETY: as above.
unsafe impl Sync for Outputs {}

static OUTPUTS: Mutex<Option<Arc<Outputs>>> = Mutex::new(None);

/// The guides for `size`: the set there is, or a new one (the old one goes
/// once the lists that named it have run).
pub(crate) fn outputs(size: [u32; 2]) -> Result<Arc<Outputs>, String> {
    let mut slot = OUTPUTS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(o) = slot.as_ref().filter(|o| o.size == size) {
        return Ok(o.clone());
    }
    let host = crate::host::host().ok_or("no host device")?;
    let desc = |format| D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Width: u64::from(size[0]),
        Height: size[1],
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        ..Default::default()
    };
    let wide = desc(DXGI_FORMAT_R16G16B16A16_FLOAT);
    let one = desc(DXGI_FORMAT_R16_FLOAT);
    let made = Arc::new(Outputs {
        size,
        albedo: texture(&host.device, &wide, REST, "the diffuse albedo guide")?,
        specular: texture(&host.device, &wide, REST, "the specular albedo guide")?,
        normals: texture(&host.device, &wide, REST, "the normal and roughness guide")?,
        hit: texture(&host.device, &one, REST, "the hit distance guide")?,
        responsivity: texture(&host.device, &one, REST, "the responsivity mask")?,
        history: [
            texture(&host.device, &wide, REST, "the guide pass's history")?,
            texture(&host.device, &wide, REST, "the guide pass's history")?,
        ],
        last: Mutex::new(None),
    });
    tracing::info!(
        size = format_args!("{}x{}", size[0], size[1]),
        "Ray Reconstruction: guides made (five RGBA16F with the pass's two histories, two R16F)"
    );
    *slot = Some(made.clone());
    Ok(made)
}

/// Drops cached guide textures and descriptor-heap rings when Ray
/// Reconstruction is disabled or switched away from. Any command list already
/// recorded retains its own `Arc` clones via `list.hold` until GPU completion.
pub(crate) fn release() {
    let old_outputs = OUTPUTS.lock().unwrap_or_else(|e| e.into_inner()).take();
    drop(old_outputs);
    let old_views = std::mem::take(&mut *VIEW_RING.lock().unwrap_or_else(|e| e.into_inner()));
    drop(old_views);
}

/// Which history the pass reads, if any, and which it writes, given what
/// the last pass did (`last`: its frame, generation and the history it
/// wrote): it reads the last frame's, written in the frame just before
/// this one and in this generation, unless the title resets the history;
/// it writes the other.
fn history_pick(last: Option<(u64, u64, usize)>, frame: u64, generation: u64, reset: bool) -> (Option<usize>, usize) {
    match last {
        None => (None, 0),
        Some((was, of, written)) => {
            let follows = frame != 0 && was.wrapping_add(1) == frame && of == generation && !reset;
            (follows.then_some(written), 1 - written)
        }
    }
}

/// A shader-visible heap of [`VIEWS`] views for one dispatch.
pub(crate) struct Views {
    heap: ID3D12DescriptorHeap,
    cpu: usize,
    gpu: u64,
    step: usize,
}

// SAFETY: a D3D12 heap, free-threaded; its views are written only by
// [`record`], while no list that may run holds it.
unsafe impl Send for Views {}
// SAFETY: as above.
unsafe impl Sync for Views {}

static VIEW_RING: Mutex<Vec<Arc<Views>>> = Mutex::new(Vec::new());

/// A heap no list holds, or a new one.
pub(crate) fn views() -> Result<Arc<Views>, String> {
    let mut ring = VIEW_RING.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(idle) = ring.iter().find(|v| Arc::strong_count(v) == 1) {
        return Ok(idle.clone());
    }
    if ring.len() >= MOST_VIEWS {
        return Err(format!("all {MOST_VIEWS} of the guide pass's heaps are still in use"));
    }
    let host = crate::host::host().ok_or("no host device")?;
    let kind = D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV;
    // SAFETY: plain creation and queries of a heap.
    let made = unsafe {
        let heap: ID3D12DescriptorHeap = host
            .device
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: kind,
                NumDescriptors: VIEWS,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })
            .map_err(|e| format!("the guide pass's heap could not be made ({e})"))?;
        Views {
            cpu: heap.GetCPUDescriptorHandleForHeapStart().ptr,
            gpu: heap.GetGPUDescriptorHandleForHeapStart().ptr,
            step: host.device.GetDescriptorHandleIncrementSize(kind) as usize,
            heap,
        }
    };
    let made = Arc::new(made);
    ring.push(made.clone());
    Ok(made)
}

fn srv_desc(format: DXGI_FORMAT) -> D3D12_SHADER_RESOURCE_VIEW_DESC {
    D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: format,
        ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 { Texture2D: D3D12_TEX2D_SRV { MipLevels: 1, ..Default::default() } },
    }
}

impl Views {
    fn at(&self, index: u32) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        D3D12_CPU_DESCRIPTOR_HANDLE { ptr: self.cpu + index as usize * self.step }
    }

    /// A shader resource view of `texture` (null: reads zero) in `format`.
    fn srv(&self, device: &ID3D12Device, index: u32, texture: Option<&ID3D12Resource>, format: DXGI_FORMAT) {
        // SAFETY: a view in our heap, of a live texture or none.
        unsafe { device.CreateShaderResourceView(texture, Some(&srv_desc(format)), self.at(index)) };
    }

    /// One pair of words per copy, the ticket and encoded sequence.
    fn word(&self, device: &ID3D12Device, index: u32, buffer: Option<&ID3D12Resource>, word: u32) {
        let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R32_UINT,
            ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Buffer: D3D12_BUFFER_SRV {
                    FirstElement: 2 * u64::from(word),
                    NumElements: 2,
                    StructureByteStride: 0,
                    Flags: D3D12_BUFFER_SRV_FLAG_NONE,
                },
            },
        };
        // SAFETY: a view in our heap, of a live buffer of ours or none.
        unsafe { device.CreateShaderResourceView(buffer, Some(&desc), self.at(index)) };
    }

    fn uav(&self, device: &ID3D12Device, index: u32, texture: &ID3D12Resource, format: DXGI_FORMAT) {
        let desc = D3D12_UNORDERED_ACCESS_VIEW_DESC {
            Format: format,
            ViewDimension: D3D12_UAV_DIMENSION_TEXTURE2D,
            Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 { Texture2D: D3D12_TEX2D_UAV::default() },
        };
        // SAFETY: a view in our heap of a live texture of ours.
        unsafe { device.CreateUnorderedAccessView(texture, None, Some(&desc), self.at(index)) };
    }
}

/// Whether `resource` is the typeless format of the view format `view`
/// (the G-buffer's: RGBA8 and RG16F).
pub(crate) fn typeless_of(view: u32, resource: u32) -> bool {
    matches!((view, resource), (28 | 29, 27) | (34, 33))
}

/// The format the pass reads a G-buffer target in, from the host texture's
/// format and the title's view format: an sRGB view of a typeless or sRGB
/// texture as sRGB (the sampler decodes), of a UNORM one as UNORM (the pass
/// decodes, [`ALBEDO_DECODE`]); RGBA8 as UNORM.
pub(crate) fn read_format(texture: &ID3D12Resource, view: u32) -> Result<DXGI_FORMAT, String> {
    // SAFETY: a plain query of a live texture.
    let desc = unsafe { texture.GetDesc() };
    if !covers(&desc, [1, 1]) {
        return Err("the texture cannot be read as a single 2D shader resource".to_owned());
    }
    let own = desc.Format.0 as u32;
    let format = match (view, own) {
        (29, 27 | 29) => 29,
        (29, 28) => 28,
        (28, 27 | 28) => 28,
        _ => return Err(format!("format {own} viewed as {view} is not read")),
    };
    Ok(DXGI_FORMAT(format as i32))
}

/// A format the pass reads the dispatch's depth in (its first plane), if it
/// knows the texture's (as `crate::mvfg` reads it).
fn depth_format(format: DXGI_FORMAT) -> Option<DXGI_FORMAT> {
    match format {
        DXGI_FORMAT_D32_FLOAT | DXGI_FORMAT_R32_TYPELESS | DXGI_FORMAT_R32_FLOAT => Some(DXGI_FORMAT_R32_FLOAT),
        DXGI_FORMAT_D32_FLOAT_S8X24_UINT | DXGI_FORMAT_R32G8X24_TYPELESS => Some(DXGI_FORMAT_R32_FLOAT_X8X24_TYPELESS),
        DXGI_FORMAT_D24_UNORM_S8_UINT | DXGI_FORMAT_R24G8_TYPELESS => Some(DXGI_FORMAT_R24_UNORM_X8_TYPELESS),
        DXGI_FORMAT_D16_UNORM | DXGI_FORMAT_R16_TYPELESS | DXGI_FORMAT_R16_UNORM => Some(DXGI_FORMAT_R16_UNORM),
        _ => None,
    }
}

/// A format the pass reads the dispatch's motion vectors in (their first
/// two channels), if they are floats.
fn vectors_format(format: DXGI_FORMAT) -> Option<DXGI_FORMAT> {
    match format {
        DXGI_FORMAT_R16G16_FLOAT | DXGI_FORMAT_R16G16_TYPELESS => Some(DXGI_FORMAT_R16G16_FLOAT),
        DXGI_FORMAT_R32G32_FLOAT | DXGI_FORMAT_R32G32_TYPELESS => Some(DXGI_FORMAT_R32G32_FLOAT),
        DXGI_FORMAT_R16G16B16A16_FLOAT | DXGI_FORMAT_R16G16B16A16_TYPELESS => Some(DXGI_FORMAT_R16G16B16A16_FLOAT),
        DXGI_FORMAT_R32G32B32A32_FLOAT | DXGI_FORMAT_R32G32B32A32_TYPELESS => Some(DXGI_FORMAT_R32G32B32A32_FLOAT),
        _ => None,
    }
}

/// From the dispatch's motion vectors to the pass's: a vector's value to
/// render pixels, and a render pixel's position to its vector's texel. The
/// title's scale takes a vector to pixels of the vectors' own size, the
/// render size's or the output's (`at_output`); a scale of 0 is 1, as
/// DLSS takes it ([`crate::dlss`]).
fn vector_mapping(scale: [f32; 2], at_output: bool, render: [u32; 2], upscale: [u32; 2]) -> ([f32; 2], [f32; 2]) {
    let scale = scale.map(|s| if s == 0.0 { 1.0 } else { s });
    if !at_output || upscale.contains(&0) || render.contains(&0) {
        return (scale, [1.0, 1.0]);
    }
    let ratio = [0, 1].map(|i| render[i] as f32 / upscale[i] as f32);
    ([scale[0] * ratio[0], scale[1] * ratio[1]], [1.0 / ratio[0], 1.0 / ratio[1]])
}

/// The dispatch's motion vectors: the title's texture, its scale and whether
/// it is at the output's size.
pub(crate) struct Vectors<'a> {
    pub texture: &'a ID3D12Resource,
    pub scale: [f32; 2],
    pub at_output: bool,
}

/// The hit distance copy a dispatch reads ([`super::hit::bind`]): its
/// texture, its marker's word and the ticket the word holds once the copy is
/// written, and the shift from a pixel to its texel.
pub(crate) struct HitCopy<'a> {
    pub texture: &'a ID3D12Resource,
    pub index: u32,
    pub ticket: u32,
    pub shift: u32,
    pub includes_view_depth: bool,
}

/// What the pass reads: the G-buffer's three targets in their read
/// formats ([`read_format`]); the dispatch's depth with whether it is
/// inverted, and its motion vectors; the hit distance copy.
pub(crate) struct Inputs<'a> {
    pub albedo: super::gbuffer::Readable<'a>,
    pub normals: super::gbuffer::Readable<'a>,
    pub specular: super::gbuffer::Readable<'a>,
    pub to_srv: &'a [crate::barriers::Texture],
    pub restore: &'a [crate::barriers::Texture],
    pub needs_sync: bool,
    pub depth: Option<(&'a ID3D12Resource, bool)>,
    pub vectors: Option<Vectors<'a>>,
    pub hit: Option<HitCopy<'a>>,
}

/// How the pass runs.
pub(crate) struct Settings {
    pub render: [u32; 2],
    pub upscale: [u32; 2],
    pub specular: super::SpecularAlbedo,
    pub camera: Option<crate::dlssfg::RrCamera>,
    pub(super) sample: Sample,
    pub(super) sequence: u32,
    pub(super) strict: bool,
    /// The render frame and generation ([`super::frame`]): whether the last
    /// pass's history is this one's last frame ([`history_pick`]).
    pub frame: u64,
    pub generation: u64,
    /// The title resets its history (a cut): the pass's is not read.
    pub reset: bool,
    /// Write the responsivity mask.
    pub responsivity: bool,
}

/// What a pass has, as its constants tell the shader.
struct Present {
    /// The depth, inverted or not.
    depth: Option<bool>,
    albedo_decode: bool,
    /// The hit distance copy's shift, ticket, and whether values include linear view depth.
    hit: Option<(u32, u32, bool)>,
    /// The motion vectors' scale to render pixels, and a render pixel's
    /// position to their texel's ([`vector_mapping`]).
    vectors: Option<([f32; 2], [f32; 2])>,
    history: bool,
    alignment: Alignment,
    phase: bool,
    probe_seed: Option<u8>,
}

/// The pass's constants (`convert.hlsl`'s `Constants`).
fn constants(s: &Settings, p: &Present) -> [u32; CONSTANTS as usize] {
    let mut flags = (u32::from(p.albedo_decode) * ALBEDO_DECODE)
        | (u32::from(p.history) * HISTORY)
        | (u32::from(s.responsivity) * RESPONSIVITY)
        | (s.specular.code() << SPECULAR_SHIFT);
    if let Some(inverted) = p.depth {
        flags |= DEPTH | (u32::from(inverted) * DEPTH_INVERTED);
    }
    let mut words = [0u32; CONSTANTS as usize];
    words[0] = s.render[0];
    words[1] = s.render[1];
    if let Some((shift, ticket, includes_view_depth)) = p.hit {
        flags |= HIT;
        if includes_view_depth {
            flags |= HIT_INCLUDES_VIEW_DEPTH;
        }
        words[3] = shift;
        words[24] = ticket;
    }
    if let Some(c) = &s.camera {
        flags |= CAMERA;
        words[4] = c.tan_half[0].to_bits();
        words[5] = c.tan_half[1].to_bits();
        words[6] = c.planes[0].to_bits();
        words[7] = c.planes[1].to_bits();
        for (at, axis) in [(8, c.right), (12, c.up), (16, c.back)] {
            for (i, v) in axis.into_iter().enumerate() {
                words[at + i] = v.to_bits();
            }
        }
    }
    if let Some((scale, texel)) = p.vectors {
        flags |= VECTORS;
        words[20] = scale[0].to_bits();
        words[21] = scale[1].to_bits();
        words[22] = texel[0].to_bits();
        words[23] = texel[1].to_bits();
    }
    if matches!(p.hit, Some((1, _, _))) && (p.phase || p.probe_seed.is_some()) {
        // An audit may observe the sequence without enabling rejection.
        if p.phase {
            flags |= PHASE;
        }
        words[25] = s.sequence;
    }
    let a = &p.alignment;
    words[26..28].copy_from_slice(&a.native_delta.map(f32::to_bits));
    words[28..30].copy_from_slice(&a.current.map(f32::to_bits));
    words[30..32].copy_from_slice(&a.delta.map(f32::to_bits));
    if let Some(rows) = a.projection {
        flags |= PREV_DEPTH;
        for (dst, row) in words[32..44].chunks_exact_mut(4).zip(rows) {
            dst.copy_from_slice(&row.map(f32::to_bits));
        }
        words[44..46].copy_from_slice(&a.tan_half.map(f32::to_bits));
        words[46..48].copy_from_slice(&a.previous.map(f32::to_bits));
    }
    if let Some(seed) = p.probe_seed {
        flags |= (u32::from(seed) + 1) << 16;
    }
    words[2] = flags;
    words
}

/// Never interpret an undersized or multisampled input as an ordinary
/// full-frame Texture2D.
fn covers(desc: &D3D12_RESOURCE_DESC, extent: [u32; 2]) -> bool {
    desc.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D
        && (desc.Flags.0 & D3D12_RESOURCE_FLAG_DENY_SHADER_RESOURCE.0) == 0
        && desc.DepthOrArraySize == 1
        && desc.SampleDesc.Count == 1
        && desc.Width >= u64::from(extent[0])
        && desc.Height >= extent[1]
}

/// Records the pass, returning whether depth and motion are both readable.
/// Each view is written here before setting the descriptor table.
pub(crate) fn record(
    list: &HostList,
    views: &Views,
    outputs: &Outputs,
    inputs: &Inputs<'_>,
    settings: &Settings,
) -> Result<bool, String> {
    let host = crate::host::host().ok_or("no host device")?;
    let pass = pass(&host.device)?;
    let markers = match &inputs.hit {
        Some(_) => Some(super::hit::markers()?),
        None => None,
    };
    let device = &host.device;
    let albedo_decode = inputs.albedo.1 == DXGI_FORMAT_R8G8B8A8_UNORM;
    views.srv(device, 0, Some(inputs.albedo.0), inputs.albedo.1);
    views.srv(device, 1, Some(inputs.normals.0), inputs.normals.1);
    views.srv(device, 2, Some(inputs.specular.0), inputs.specular.1);
    // SAFETY: plain queries of live textures.
    let desc = |texture: &ID3D12Resource| unsafe { texture.GetDesc() };
    let depth = inputs.depth.and_then(|(texture, inverted)| {
        let d = desc(texture);
        depth_format(d.Format).filter(|_| covers(&d, settings.render)).map(|f| (texture, f, inverted))
    });
    match depth {
        Some((texture, format, _)) => views.srv(device, 3, Some(texture), format),
        None => {
            static SAID: AtomicBool = AtomicBool::new(false);
            if !SAID.swap(true, Relaxed) {
                tracing::info!(
                    "Ray Reconstruction: the dispatch's depth is missing or incompatible; the sky is \
                     taken where the G-buffer is clear, and the hit distance is not reconstructed nor the mask made \
                     (said once)"
                );
            }
            views.srv(device, 3, None, DXGI_FORMAT_R32_FLOAT);
        }
    }
    views.srv(device, 4, inputs.hit.as_ref().map(|h| h.texture), DXGI_FORMAT_R16G16B16A16_FLOAT);
    views.word(device, 5, markers.map(|m| &m.buffer), inputs.hit.as_ref().map_or(0, |h| h.index));
    let vectors = inputs.vectors.as_ref().and_then(|v| {
        let d = desc(v.texture);
        let extent = if v.at_output { settings.upscale } else { settings.render };
        vectors_format(d.Format)
            .filter(|_| covers(&d, extent) && v.scale.iter().all(|n| n.is_finite()))
            .map(|f| (v, f))
    });
    let readable = depth.is_some() && vectors.is_some() && settings.sample.usable();
    if settings.strict && !readable {
        return Err("RR strict mode requires readable depth, motion vectors and valid jitter".to_owned());
    }
    match vectors {
        Some((v, format)) => views.srv(device, 6, Some(v.texture), format),
        None => {
            if let Some(v) = &inputs.vectors {
                static SAID: AtomicBool = AtomicBool::new(false);
                if !SAID.swap(true, Relaxed) {
                    tracing::info!(
                        format = desc(v.texture).Format.0,
                        "Ray Reconstruction: the motion texture, size or vector scale is incompatible; \
                         no last frame's hit distance nor mask (said once)"
                    );
                }
            }
            views.srv(device, 6, None, DXGI_FORMAT_R16G16_FLOAT);
        }
    }
    // From here nothing fails: the pass is recorded, so its history is
    // the one the next frame's reads.
    let valid = readable && settings.camera.is_some();
    let (read, write, previous) = {
        let mut guard = outputs.last.lock().unwrap_or_else(|e| e.into_inner());
        let last = *guard;
        let (candidate, write) = history_pick(last.map(|p| p.slot), settings.frame, settings.generation, settings.reset);
        let duplicate = last.is_some_and(|p| p.slot.0 == settings.frame && p.slot.1 == settings.generation);
        let previous = last.filter(|p| candidate.is_some() && valid && p.matches(settings.sample));
        *guard = Some(Last {
            slot: (settings.frame, settings.generation, write),
            sample: settings.sample,
            camera: settings.camera,
            usable: valid && !duplicate && settings.frame != 0,
        });
        (previous.map(|p| p.slot.2), write, previous)
    };
    let opts = alignment::options();
    let aligned = alignment::align(settings.sample, settings.camera, previous, opts);
    views.srv(device, 7, read.map(|r| &outputs.history[r]), DXGI_FORMAT_R16G16B16A16_FLOAT);
    views.uav(device, SRVS, &outputs.albedo, DXGI_FORMAT_R16G16B16A16_FLOAT);
    views.uav(device, SRVS + 1, &outputs.specular, DXGI_FORMAT_R16G16B16A16_FLOAT);
    views.uav(device, SRVS + 2, &outputs.normals, DXGI_FORMAT_R16G16B16A16_FLOAT);
    views.uav(device, SRVS + 3, &outputs.hit, DXGI_FORMAT_R16_FLOAT);
    views.uav(device, SRVS + 4, &outputs.history[write], DXGI_FORMAT_R16G16B16A16_FLOAT);
    views.uav(device, SRVS + 5, &outputs.responsivity, DXGI_FORMAT_R16_FLOAT);
    // 61 is coprime to the four sample positions. Include the first
    // eight dispatches to make short captures useful.
    let sample_now = opts.audit && {
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = N.fetch_add(1, Relaxed);
        n < 8 || n % 61 == 0
    };
    let probe = probe::bind(device, views, settings.frame, sample_now);
    let present = Present {
        alignment: aligned,
        phase: opts.phase,
        probe_seed: probe.as_ref().map(|_| settings.frame as u8),
        depth: depth.map(|(_, _, inverted)| inverted),
        albedo_decode,
        hit: inputs.hit.as_ref().map(|h| (h.shift, h.ticket, h.includes_view_depth)),
        vectors: vectors.map(|(v, _)| vector_mapping(v.scale, v.at_output, settings.render, settings.upscale)),
        history: read.is_some(),
    };
    if sample_now {
        tracing::info!(
            frame = settings.frame, generation = settings.generation, history = present.history,
            reset = settings.reset, native_jitter = ?settings.sample.native,
            guide_jitter = ?aligned.current, history_delta = ?aligned.delta,
            mv_jittered = settings.sample.view.jittered, mv_mapping = ?present.vectors,
            previous_projection = aligned.projection.is_some(), shift = ?settings.sample.view.shift,
            sequence = ?settings.sequence.checked_sub(1), hit = ?present.hit,
            "Ray Reconstruction: guide inputs"
        );
    }
    let words = constants(settings, &present);
    let written = [
        &outputs.albedo,
        &outputs.specular,
        &outputs.normals,
        &outputs.hit,
        &outputs.history[write],
        &outputs.responsivity,
    ];
    let mut before: Vec<_> = written.iter().map(|t| transition(t, REST, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)).collect();
    let mut after: Vec<_> = written.iter().map(|t| transition(t, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, REST)).collect();
    if let Some(m) = markers {
        // The marker is read by the pass as any shader resource, from the
        // common state every submission leaves a buffer in.
        before.push(transition(&m.buffer, BUFFER_REST, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE));
        after.push(transition(&m.buffer, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE, BUFFER_REST));
        list.keep(&m.buffer);
    }
    list.keep(&pass.root);
    list.keep(&pass.pipeline);
    crate::cardzones::own(list, CARD_GUIDES);
    if let Some(p) = &probe {
        p.before(list);
    }
    // SAFETY: an open list; our heap, root signature, pipeline, outputs
    // and markers, alive through the list's run (the caller holds the
    // views, the outputs and the copy on the list; the pass and the
    // markers are the run's); the inputs, the title's textures held by the
    // list and named on it as read, in the layouts the frame leaves them
    // in for its upscaler. Every barrier's before state is the state its
    // resource rests in: our textures in REST, the markers in common (as
    // every submission leaves a buffer).
    if inputs.needs_sync {
        crate::barriers::sync_before_shader_read_on(&list.list);
    }
    if !inputs.to_srv.is_empty() {
        crate::barriers::record_textures(&list.list, inputs.to_srv);
    }
    unsafe {
        list.list.ResourceBarrier(&before);
        list.list.SetDescriptorHeaps(&[Some(views.heap.clone())]);
        list.list.SetComputeRootSignature(&pass.root);
        list.list.SetPipelineState(&pass.pipeline);
        list.list.SetComputeRoot32BitConstants(0, CONSTANTS, words.as_ptr().cast(), 0);
        list.list.SetComputeRootDescriptorTable(1, D3D12_GPU_DESCRIPTOR_HANDLE { ptr: views.gpu });
        list.list.Dispatch(settings.render[0].div_ceil(GROUP), settings.render[1].div_ceil(GROUP), 1);
        list.list.ResourceBarrier(&after);
    }
    if !inputs.restore.is_empty() {
        crate::barriers::record_textures(&list.list, inputs.restore);
    }
    if let Some(p) = probe {
        p.after(list);
    }
    Ok(readable)
}

/// What the card's time in the guide pass goes under (`crate::cardzones`).
const CARD_GUIDES: &str = "layer: Ray Reconstruction's guides";

#[cfg(test)]
mod tests {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
    use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
    use windows::core::Interface;

    use super::*;

    #[test]
    fn the_guide_pass_compiles_for_the_card() {
        let code = crate::host::compile(SOURCE, windows::core::s!("main"), windows::core::s!("cs_5_1"))
            .expect("convert.hlsl must compile under FXC cs_5_1");
        assert!(!code.is_empty());
        let audit = crate::host::compile(AUDIT_SOURCE, windows::core::s!("main"), windows::core::s!("cs_5_1"))
            .expect("the sparse audit variant must compile");
        assert!(!audit.is_empty());
    }

    fn camera() -> crate::dlssfg::RrCamera {
        crate::dlssfg::RrCamera {
            eye: [0.0; 3],
            world_to_view: [[0.0; 4]; 4],
            view_to_clip: [[0.0; 4]; 4],
            right: [1.0, 2.0, 3.0],
            up: [4.0, 5.0, 6.0],
            back: [7.0, 8.0, 9.0],
            tan_half: [0.75, 0.5],
            planes: [0.25, 5000.0],
        }
    }

    fn settings() -> Settings {
        Settings {
            render: [2640, 1104],
            upscale: [3440, 1440],
            specular: super::super::SpecularAlbedo::Nvidia,
            camera: Some(camera()),
            sample: Sample::default(),
            sequence: 0,
            strict: false,
            frame: 7,
            generation: 2,
            reset: false,
            responsivity: true,
        }
    }

    #[test]
    fn the_constants_match_the_shaders_layout() {
        let present = Present {
            depth: Some(true),
            albedo_decode: false,
            hit: Some((1, 0xABCD, false)),
            vectors: Some(([0.5, -0.25], [1.5, 2.0])),
            history: true,
            alignment: Alignment::default(),
            phase: false,
            probe_seed: None,
        };
        let w = constants(&settings(), &present);
        assert_eq!(
            &w[..4],
            &[2640, 1104, HIT | DEPTH | DEPTH_INVERTED | CAMERA | VECTORS | HISTORY | RESPONSIVITY | (2 << SPECULAR_SHIFT), 1]
        );
        let f = |i: usize| f32::from_bits(w[i]);
        assert_eq!([f(4), f(5), f(6), f(7)], [0.75, 0.5, 0.25, 5000.0]);
        assert_eq!([8, 9, 10, 12, 13, 14, 16, 17, 18].map(f), [1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0, 9.0]);
        assert_eq!([f(20), f(21), f(22), f(23)], [0.5, -0.25, 1.5, 2.0]);
        assert_eq!(w[24], 0xABCD);
        // Nothing bound but the G-buffer: no flag but the decode and F0's
        // number (0).
        let bare = Present {
            depth: None, albedo_decode: true, hit: None, vectors: None, history: false,
            alignment: Alignment::default(), phase: false, probe_seed: None,
        };
        let s = Settings {
            camera: None,
            responsivity: false,
            specular: super::super::SpecularAlbedo::F0,
            ..settings()
        };
        let w = constants(&s, &bare);
        assert_eq!(w[2], ALBEDO_DECODE);
        assert_eq!((w[3], w[24]), (0, 0));
        for (name, value) in [
            ("HIT", HIT),
            ("DEPTH", DEPTH),
            ("DEPTH_INVERTED", DEPTH_INVERTED),
            ("ALBEDO_DECODE", ALBEDO_DECODE),
            ("CAMERA", CAMERA),
            ("VECTORS", VECTORS),
            ("HISTORY", HISTORY),
            ("RESPONSIVITY", RESPONSIVITY),
            ("PHASE", PHASE),
            ("PREV_DEPTH", PREV_DEPTH),
            ("HIT_INCLUDES_VIEW_DEPTH", HIT_INCLUDES_VIEW_DEPTH),
        ] {
            assert!(SOURCE.contains(&format!("#define {name} {value}u")), "{name}");
        }
        assert!(SOURCE.contains(&format!("#define SPECULAR_SHIFT {SPECULAR_SHIFT}")));
        assert!(SOURCE.contains(&format!("[numthreads({GROUP}, {GROUP}, 1)]")));
        // The table includes a null u6 in non-audit mode.
        assert_eq!((SRVS, VIEWS), (8, 15));
        let inputs = [
            "albedo_in",
            "normals_in",
            "specular_in",
            "depth_in",
            "hit_in",
            "hit_marker",
            "vectors_in",
            "history_in",
        ];
        for (n, input) in inputs.iter().enumerate() {
            assert!(SOURCE.contains(&format!("{input} : register(t{n});")), "{input}");
        }
        let outputs = ["albedo_out", "specular_out", "normals_out", "hit_out", "history_out", "responsivity_out", "probe_counts"];
        for (n, output) in outputs.iter().enumerate() {
            assert!(SOURCE.contains(&format!("{output} : register(u{n});")), "{output}");
        }
        // No view past them: the table has no more.
        assert_eq!(SOURCE.matches(": register(t").count(), SRVS as usize);
        assert_eq!(SOURCE.matches(": register(u").count(), (VIEWS - SRVS) as usize);
        assert!(SOURCE.contains("cbuffer Constants : register(b0)"));
    }

    #[test]
    fn extended_constants_preserve_the_ticket_and_pack_the_previous_camera() {
        let present = Present {
            depth: Some(true),
            albedo_decode: false,
            hit: Some((1, 0xFEDC_BA98, false)),
            vectors: Some(([1.0; 2], [1.0; 2])),
            history: true,
            phase: true,
            probe_seed: Some(255),
            alignment: Alignment {
                native_delta: [-0.25, 0.0], current: [0.25, 0.125], delta: [-0.25, 0.0],
                projection: Some([[1.0, 0.0, 0.0, 2.0], [0.0, 1.0, 0.0, 3.0], [0.0, 0.0, 1.0, 4.0]]),
                previous: [0.0, 0.125], tan_half: [1.0, 0.5],
            },
        };
        let s = Settings { sequence: 65536, ..settings() };
        let w = constants(&s, &present);
        assert_eq!(w.len(), 48);
        assert_eq!(w[2] >> 16, 256);
        assert_eq!(w[2] & (PREV_DEPTH | PHASE), PREV_DEPTH | PHASE);
        assert_eq!([w[24], w[25]], [0xFEDC_BA98, 65536]);
        let f = |i: usize| f32::from_bits(w[i]);
        assert_eq!([26, 27, 28, 29, 30, 31].map(f), [-0.25, 0.0, 0.25, 0.125, -0.25, 0.0]);
        assert_eq!([35, 39, 43, 44, 45, 46, 47].map(f), [2.0, 3.0, 4.0, 1.0, 0.5, 0.0, 0.125]);
        let observe = Present { phase: false, ..present };
        let w = constants(&s, &observe);
        assert_eq!((w[2] & PHASE, w[25]), (0, 65536));
        let full = Present { hit: Some((0, 7, true)), phase: true, ..observe };
        let w = constants(&s, &full);
        assert_eq!((w[2] & PHASE, w[25]), (0, 0));
        assert_eq!(w[2] & HIT_INCLUDES_VIEW_DEPTH, HIT_INCLUDES_VIEW_DEPTH);
    }

    #[test]
    fn reject_unreadable_and_undersized_textures() {
        let mut d = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D, Width: 640, Height: 480,
            DepthOrArraySize: 1, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        };
        assert!(covers(&d, [640, 480]));
        assert!(!covers(&d, [641, 480]));
        d.Flags = D3D12_RESOURCE_FLAG_DENY_SHADER_RESOURCE;
        assert!(!covers(&d, [640, 480]));
    }

    /// The render size the pass is run at here: one group covers it.
    const SIDE: u32 = 8;
    /// A row's pitch in a buffer a texture is copied from or to
    /// (`D3D12_TEXTURE_DATA_PITCH_ALIGNMENT`; no row here is longer).
    const ROW: u32 = 256;
    const TICKET: u32 = 42;

    /// A D3D12 device with a queue and an open list of a test's own, for the
    /// tests that run the pass itself (as `crate::indirect`'s runs its
    /// shader).
    struct Card {
        device: ID3D12Device,
        queue: ID3D12CommandQueue,
        allocator: ID3D12CommandAllocator,
        list: ID3D12GraphicsCommandList,
    }

    fn whole(texture: &ID3D12Resource) -> D3D12_TEXTURE_COPY_LOCATION {
        D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: a borrowed pointer the location never releases.
            pResource: unsafe { std::mem::transmute_copy(texture) },
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
        }
    }

    /// `SIDE` rows of `SIDE` texels of `format` from the start of `buffer`,
    /// [`ROW`] bytes apart.
    fn rows(buffer: &ID3D12Resource, format: DXGI_FORMAT) -> D3D12_TEXTURE_COPY_LOCATION {
        D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: as above.
            pResource: unsafe { std::mem::transmute_copy(buffer) },
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                    Offset: 0,
                    Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                        Format: format,
                        Width: SIDE,
                        Height: SIDE,
                        Depth: 1,
                        RowPitch: ROW,
                    },
                },
            },
        }
    }

    impl Card {
        fn new() -> Card {
            // One device for all the tests of a run: the pass's root
            // signature and pipeline are made once ([`pass`]), of the
            // device first asked for them.
            static DEVICE: OnceLock<ID3D12Device> = OnceLock::new();
            let device = DEVICE
                .get_or_init(|| {
                    let mut device: Option<ID3D12Device> = None;
                    // SAFETY: plain creation of a device on the default
                    // adapter.
                    unsafe { D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut device) }.expect("D3D12CreateDevice");
                    device.expect("a D3D12 device")
                })
                .clone();
            let kind = D3D12_COMMAND_LIST_TYPE_DIRECT;
            // SAFETY: plain creation of a queue, an allocator and a list of
            // the device.
            unsafe {
                let queue: ID3D12CommandQueue = device
                    .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: kind, ..Default::default() })
                    .expect("CreateCommandQueue");
                let allocator: ID3D12CommandAllocator =
                    device.CreateCommandAllocator(kind).expect("CreateCommandAllocator");
                let list: ID3D12GraphicsCommandList =
                    device.CreateCommandList(0, kind, &allocator, None).expect("CreateCommandList");
                Card { device, queue, allocator, list }
            }
        }

        fn resource(
            &self,
            heap: D3D12_HEAP_TYPE,
            desc: &D3D12_RESOURCE_DESC,
            state: D3D12_RESOURCE_STATES,
        ) -> ID3D12Resource {
            let heap = D3D12_HEAP_PROPERTIES { Type: heap, ..Default::default() };
            let mut made: Option<ID3D12Resource> = None;
            // SAFETY: plain creation of a resource.
            unsafe { self.device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, desc, state, None, &mut made) }
                .expect("CreateCommittedResource");
            made.expect("a resource")
        }

        /// A buffer of `bytes` the CPU writes (an upload heap's) or reads
        /// once the card has written it (a readback heap's), mapped.
        fn mapped(&self, heap: D3D12_HEAP_TYPE, bytes: u64) -> (ID3D12Resource, *mut u8) {
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Width: bytes,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                ..Default::default()
            };
            let state = match heap {
                D3D12_HEAP_TYPE_UPLOAD => D3D12_RESOURCE_STATE_GENERIC_READ,
                _ => D3D12_RESOURCE_STATE_COPY_DEST,
            };
            let buffer = self.resource(heap, &desc, state);
            let mut data = std::ptr::null_mut();
            // SAFETY: a buffer in a heap the CPU maps.
            unsafe { buffer.Map(0, None, Some(&mut data)) }.expect("Map");
            (buffer, data.cast())
        }

        /// A texture of `SIDE` by `SIDE` in `format`, in `state`.
        fn texture(
            &self,
            format: DXGI_FORMAT,
            flags: D3D12_RESOURCE_FLAGS,
            state: D3D12_RESOURCE_STATES,
        ) -> ID3D12Resource {
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Width: u64::from(SIDE),
                Height: SIDE,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Flags: flags,
                ..Default::default()
            };
            self.resource(D3D12_HEAP_TYPE_DEFAULT, &desc, state)
        }

        /// A texture of `format` that holds `texels` (a row after a row; `T`
        /// is a texel's bytes), as a shader reads it once the list has run:
        /// the copy is recorded, from the buffer returned with it (kept
        /// until then).
        fn holding<T: Copy>(&self, format: DXGI_FORMAT, texels: &[T]) -> (ID3D12Resource, ID3D12Resource) {
            assert_eq!(texels.len(), (SIDE * SIDE) as usize);
            assert!(std::mem::size_of::<T>() * SIDE as usize <= ROW as usize);
            let texture = self.texture(format, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST);
            let (buffer, data) = self.mapped(D3D12_HEAP_TYPE_UPLOAD, u64::from(ROW * SIDE));
            // SAFETY: each row is written within the buffer's ROW * SIDE
            // bytes; an open list, and a texture and a buffer in the states
            // a copy between them takes.
            unsafe {
                for (y, row) in texels.chunks(SIDE as usize).enumerate() {
                    let to = data.add(y * ROW as usize);
                    std::ptr::copy_nonoverlapping(row.as_ptr().cast::<u8>(), to, std::mem::size_of_val(row));
                }
                self.list.CopyTextureRegion(&whole(&texture), 0, 0, 0, &rows(&buffer, format), None);
                self.list.ResourceBarrier(&[transition(&texture, D3D12_RESOURCE_STATE_COPY_DEST, REST)]);
            }
            (texture, buffer)
        }

        /// Records the copy of `texture` (of `format`, written as an output
        /// of the pass) into a buffer the CPU reads once the list has run.
        fn read(&self, texture: &ID3D12Resource, format: DXGI_FORMAT) -> (ID3D12Resource, *const u8) {
            let (buffer, data) = self.mapped(D3D12_HEAP_TYPE_READBACK, u64::from(ROW * SIDE));
            // SAFETY: an open list; the texture leaves the state the pass
            // wrote it in for the one a copy reads it in.
            unsafe {
                self.list.ResourceBarrier(&[transition(
                    texture,
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                )]);
                self.list.CopyTextureRegion(&rows(&buffer, format), 0, 0, 0, &whole(texture), None);
            }
            (buffer, data.cast_const())
        }

        /// Runs what the list holds and waits for the card; the list is
        /// open again after.
        fn run(&self) {
            // SAFETY: the list holds only what this module recorded, of
            // resources alive here; plain waiting on a fence.
            unsafe {
                self.list.Close().expect("Close");
                self.queue.ExecuteCommandLists(&[Some(self.list.cast().expect("a command list"))]);
                let fence: ID3D12Fence = self.device.CreateFence(0, D3D12_FENCE_FLAG_NONE).expect("CreateFence");
                let event = CreateEventW(None, false, false, None).expect("CreateEventW");
                self.queue.Signal(&fence, 1).expect("Signal");
                fence.SetEventOnCompletion(1, event).expect("SetEventOnCompletion");
                WaitForSingleObject(event, INFINITE);
                let _ = CloseHandle(event);
                self.device.GetDeviceRemovedReason().expect("the device was removed");
                self.allocator.Reset().expect("the allocator's reset");
                self.list.Reset(&self.allocator, None).expect("the list's reset");
            }
        }
    }

    /// What a pass run here is given, over `SIDE` by `SIDE` pixels of one
    /// flat surface 5 m away that faces the camera, of specular reflectance
    /// 0.44.
    struct Given<'a> {
        /// The last frame's history: hit distance, view distance, normal.
        history: &'a [[f32; 4]],
        /// This frame's hit distances, a texel a pixel, as the reflections'
        /// filters store them while Ray Reconstruction takes the frames:
        /// below 0 a ray's own, above 0 one the filter took from the rays
        /// around it, 0 no sample there; `None` where the copy never came
        /// (its marker does not hold the ticket).
        hits: Option<&'a [f32]>,
        /// Every pixel's motion since the last frame, in pixels.
        motion: [f32; 2],
        /// The surface's smoothness, of 255.
        smoothness: u8,
        /// Whether the responsivity mask is asked for.
        mask: bool,
    }

    /// What a pass wrote at each pixel, a row after a row: the hit distance,
    /// the history it kept (hit distance, view distance, normal), and the
    /// mask (if asked for).
    struct Wrote {
        hit: Vec<f32>,
        kept: Vec<[f32; 4]>,
        mask: Vec<f32>,
    }

    /// Runs the pass itself: FXC's code, the root signature and the views
    /// as the game has them.
    fn pass_over(card: &Card, given: &Given<'_>) -> Wrote {
        variant(card, given, 0, 0, None, Alignment::default())
    }

    fn variant(
        card: &Card,
        given: &Given<'_>,
        captured: u32,
        expected: u32,
        other_depth: Option<usize>,
        aligned: Alignment,
    ) -> Wrote {
        const PLANES: [f32; 2] = [0.1, 1000.0];
        let pass = pass(&card.device).expect("the guide pass");
        let device = &card.device;
        let pixels = (SIDE * SIDE) as usize;
        let rgba8 = DXGI_FORMAT_R8G8B8A8_UNORM;
        let wide = DXGI_FORMAT_R32G32B32A32_FLOAT;
        let one = DXGI_FORMAT_R32_FLOAT;
        // Inverted depth of 5 m: 1 at the near plane, 0 at the far one.
        let depth = PLANES[0] * (PLANES[1] - 5.0) / ((PLANES[1] - PLANES[0]) * 5.0);
        let albedo = card.holding(rgba8, &vec![[128u8, 128, 128, 255]; pixels]);
        // The normal (0, 0, 1): both octahedral coordinates 2048 of 4095,
        // twelve bits each over green, blue and alpha.
        let normals = card.holding(rgba8, &vec![[given.smoothness, 0x00, 0x08, 0x80]; pixels]);
        let specular = card.holding(rgba8, &vec![[128u8, 128, 128, 0]; pixels]);
        let mut depths = vec![depth; pixels];
        if let Some(i) = other_depth {
            depths[i] = PLANES[0] * (PLANES[1] - 50.0) / ((PLANES[1] - PLANES[0]) * 50.0);
        }
        let depth = card.holding(one, &depths);
        let vectors = card.holding(DXGI_FORMAT_R32G32_FLOAT, &vec![given.motion; pixels]);
        let history = card.holding(wide, given.history);
        let copy = given.hits.map(|hits| {
            let texels: Vec<[f32; 4]> = hits.iter().map(|&hit| [hit, 0.0, 0.0, 0.0]).collect();
            card.holding(wide, &texels)
        });
        // The copy's marker: its ticket where the copy was written.
        let (marker, word) = card.mapped(D3D12_HEAP_TYPE_UPLOAD, 256);
        // SAFETY: the first two words of a mapped buffer of 256 bytes.
        unsafe {
            word.cast::<u32>().write(if given.hits.is_some() { TICKET } else { TICKET - 1 });
            word.cast::<u32>().add(1).write(captured);
        }
        let uav = |format| {
            card.texture(format, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)
        };
        let guides = [DXGI_FORMAT_R16G16B16A16_FLOAT; 3].map(uav);
        let (hit_out, history_out, mask_out) = (uav(one), uav(wide), uav(one));
        let kind = D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV;
        // SAFETY: plain creation and queries of a heap, as `views` makes
        // one.
        let views = unsafe {
            let heap: ID3D12DescriptorHeap = device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: kind,
                    NumDescriptors: VIEWS,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                    NodeMask: 0,
                })
                .expect("CreateDescriptorHeap");
            Views {
                cpu: heap.GetCPUDescriptorHandleForHeapStart().ptr,
                gpu: heap.GetGPUDescriptorHandleForHeapStart().ptr,
                step: device.GetDescriptorHandleIncrementSize(kind) as usize,
                heap,
            }
        };
        views.srv(device, 0, Some(&albedo.0), rgba8);
        views.srv(device, 1, Some(&normals.0), rgba8);
        views.srv(device, 2, Some(&specular.0), rgba8);
        views.srv(device, 3, Some(&depth.0), one);
        views.srv(device, 4, copy.as_ref().map(|c| &c.0), wide);
        views.word(device, 5, Some(&marker), 0);
        views.srv(device, 6, Some(&vectors.0), DXGI_FORMAT_R32G32_FLOAT);
        views.srv(device, 7, Some(&history.0), wide);
        for (n, guide) in guides.iter().enumerate() {
            views.uav(device, SRVS + n as u32, guide, DXGI_FORMAT_R16G16B16A16_FLOAT);
        }
        views.uav(device, SRVS + 3, &hit_out, one);
        views.uav(device, SRVS + 4, &history_out, wide);
        views.uav(device, SRVS + 5, &mask_out, one);
        let _ = probe::bind(device, &views, 0, false);
        let settings = Settings {
            render: [SIDE, SIDE],
            upscale: [SIDE, SIDE],
            specular: super::super::SpecularAlbedo::Nvidia,
            sample: Sample::default(),
            sequence: expected,
            strict: false,
            camera: Some(crate::dlssfg::RrCamera {
                eye: [0.0; 3],
                world_to_view: [[0.0; 4]; 4],
                view_to_clip: [[0.0; 4]; 4],
                right: [1.0, 0.0, 0.0],
                up: [0.0, 1.0, 0.0],
                back: [0.0, 0.0, 1.0],
                tan_half: [1.0, 1.0],
                planes: PLANES,
            }),
            frame: 2,
            generation: 1,
            reset: false,
            responsivity: given.mask,
        };
        let present = Present {
            depth: Some(true),
            albedo_decode: true,
            hit: Some((u32::from(expected != 0), TICKET, false)),
            vectors: Some(([1.0, 1.0], [1.0, 1.0])),
            history: true,
            alignment: aligned,
            phase: expected != 0,
            probe_seed: None,
        };
        let words = constants(&settings, &present);
        // SAFETY: an open list; the heap, the pass and every texture a view
        // names are alive until the list has run, below; the inputs are in
        // the state a shader reads them in, the outputs in the one it
        // writes them in.
        unsafe {
            card.list.SetDescriptorHeaps(&[Some(views.heap.clone())]);
            card.list.SetComputeRootSignature(&pass.root);
            card.list.SetPipelineState(&pass.pipeline);
            card.list.SetComputeRoot32BitConstants(0, CONSTANTS, words.as_ptr().cast(), 0);
            card.list.SetComputeRootDescriptorTable(1, D3D12_GPU_DESCRIPTOR_HANDLE { ptr: views.gpu });
            card.list.Dispatch(SIDE.div_ceil(GROUP), SIDE.div_ceil(GROUP), 1);
        }
        let hit_read = card.read(&hit_out, one);
        let history_read = card.read(&history_out, wide);
        // The mask is written only where it is asked for.
        let mask_read = given.mask.then(|| card.read(&mask_out, one));
        card.run();
        // Float `c` of the texel at (x, y), of `n` floats a texel.
        let float = |read: &(ID3D12Resource, *const u8), (x, y): (u32, u32), n: usize, c: usize| {
            // SAFETY: SIDE rows, ROW bytes apart, of SIDE texels each,
            // within the mapped buffer, which the card has written.
            unsafe { read.1.add((y * ROW) as usize + (x as usize * n + c) * 4).cast::<f32>().read_unaligned() }
        };
        let each = || (0..SIDE).flat_map(|y| (0..SIDE).map(move |x| (x, y)));
        Wrote {
            hit: each().map(|at| float(&hit_read, at, 1, 0)).collect(),
            kept: each().map(|at| [0, 1, 2, 3].map(|c| float(&history_read, at, 4, c))).collect(),
            mask: mask_read.iter().flat_map(|read| each().map(move |at| float(read, at, 1, 0))).collect(),
        }
    }

    const FAR: f32 = 65504.0;

    fn at(x: u32, y: u32) -> usize {
        (y * SIDE + x) as usize
    }

    /// A texel of the last frame: its hit distance, at `distance` along
    /// the view, facing the camera.
    fn texel(hit: f32, distance: f32) -> [f32; 4] {
        [hit, distance, 0.0, 0.0]
    }

    /// One of the surface the passes here are run over (5 m away).
    fn fresh(hit: f32) -> [f32; 4] {
        texel(hit, 5.0)
    }

    #[test]
    #[ignore = "requires a D3D12 device"]
    fn the_shader_checks_the_sample_owner_and_compensates_unjittered_motion() {
        let card = Card::new();
        let mut hits = vec![-4.0; (SIDE * SIDE) as usize];
        hits[at(1, 1)] = -80.0;
        let mut history = vec![fresh(4.0); hits.len()];
        history[at(5, 4)] = fresh(12.0);
        let given = Given { history: &history, hits: Some(&hits), motion: [0.0; 2], smoothness: 255, mask: false };
        for seq in 0..4u32 {
            // Cell (1,1) starts at offset (1,1), unlike (2,2) at (0,0).
            let x = 3 - (seq & 1);
            let y = 3 - (seq >> 1);
            let owner = at(x, y);
            let other = at(5 - x, y);
            let same = variant(&card, &given, seq + 1, seq + 1, Some(owner), Alignment::default());
            assert_eq!(same.hit[owner], 80.0);
            assert_eq!(same.hit[other], 4.0);
            let changed = variant(&card, &given, seq + 1, seq + 5, Some(owner), Alignment::default());
            assert_eq!(changed.hit[other], 80.0, "the same low bits do not prove a sequence match");
        }
        let missing = Given { hits: None, ..given };
        let aligned = Alignment { delta: [0.75, 0.0], ..Default::default() };
        let wrote = variant(&card, &missing, 0, 0, None, aligned);
        assert_eq!(wrote.kept[at(4, 4)][0], -12.0);
    }

    #[test]
    #[ignore = "requires a D3D12 device"]
    fn neighbour_uses_its_own_trace_offset() {
        let card = Card::new();
        let mut hits = vec![0.0; (SIDE * SIDE) as usize];
        hits[at(1, 2)] = -80.0;
        let history = vec![fresh(4.0); hits.len()];
        let given = Given { history: &history, hits: Some(&hits), motion: [0.0; 2], smoothness: 255, mask: false };
        // Cell (2,2) has no hit. Its left neighbour sampled (3,5) on
        // another surface. Both (2,4) and the nearest pixel (3,4) agree
        // with (4,4), so either incorrect lookup would return 80.
        let same = variant(&card, &given, 1, 1, Some(at(3, 5)), Alignment::default());
        assert_eq!(same.kept[at(4, 4)][0], -4.0);
        let mismatch = variant(&card, &given, 1, 5, Some(at(3, 5)), Alignment::default());
        // A neighbour's value is taken, and kept as not the pixel's own.
        assert_eq!((mismatch.hit[at(4, 4)], mismatch.kept[at(4, 4)][0]), (80.0, -80.0));
    }

    /// The history search on the card. It took the texel nearest in depth,
    /// the first read of those as near: a neighbour's 80 m replaced the
    /// pixel's own 2 m, and a neighbour's value already carried over once
    /// left the pixel with none (the second review's table).
    #[test]
    #[ignore = "requires a D3D12 device"]
    fn the_pass_takes_the_last_frames_own_sample_nearest_where_the_pixel_was() {
        let card = Card::new();
        // The pass with no sample this frame, after a last frame of the
        // same surface everywhere with no hit distance kept but at
        // `texels`, and every pixel moved by `motion` since.
        let after = |texels: &[((u32, u32), [f32; 4])], motion: [f32; 2]| {
            let mut history = vec![fresh(0.0); (SIDE * SIDE) as usize];
            for &((x, y), texel) in texels {
                history[at(x, y)] = texel;
            }
            let given = Given { history: &history, hits: None, motion, smoothness: 255, mask: false };
            let wrote = pass_over(&card, &given);
            (wrote.hit, wrote.kept)
        };
        let still = [0.0, 0.0];

        // No motion. The pixel's own texel held 2 m; its upper-left
        // neighbour 80 m, 80 m carried over (kept negative), or nothing.
        for upper_left in [80.0, -80.0, 0.0] {
            let (hit, kept) = after(&[((4, 4), fresh(2.0)), ((3, 3), fresh(upper_left))], still);
            assert_eq!(hit[at(4, 4)], 2.0, "upper-left neighbour {upper_left}");
            assert_eq!(kept[at(4, 4)][0], -2.0, "kept as carried over");
            assert!((kept[at(4, 4)][1] - 5.0).abs() < 0.01, "with this frame's view distance");
            // A pixel with one sample around it takes that one: the 2 m, a
            // diagonal away.
            assert_eq!(hit[at(5, 5)], 2.0, "upper-left neighbour {upper_left}");
            // Nothing within a pixel: not known, and kept as none.
            assert_eq!((hit[at(0, 7)], kept[at(0, 7)][0]), (FAR, 0.0));
        }
        // At the corner, where the nine texels are four.
        let (hit, _) = after(&[((0, 0), fresh(2.0)), ((1, 1), fresh(80.0)), ((1, 0), fresh(-80.0))], still);
        assert_eq!(hit[at(0, 0)], 2.0);

        // Its own texel's value was carried over: a neighbour's own is
        // taken; with only carried over values around, none is.
        let (hit, _) = after(&[((4, 4), fresh(-2.0)), ((5, 4), fresh(6.0))], still);
        assert_eq!(hit[at(4, 4)], 6.0);
        let (hit, kept) = after(&[((4, 4), fresh(-2.0)), ((5, 4), fresh(-6.0)), ((3, 3), fresh(-80.0))], still);
        assert_eq!((hit[at(4, 4)], kept[at(4, 4)][0]), (FAR, 0.0));

        // Two as near (a pixel to the left and to the right): the nearer in
        // depth, whichever is read first. A diagonal one nearer in depth
        // does not win over one nearer in pixels.
        let (hit, _) = after(&[((3, 4), texel(4.0, 5.2)), ((5, 4), texel(6.0, 5.0))], still);
        assert_eq!(hit[at(4, 4)], 6.0);
        let (hit, _) = after(&[((3, 4), texel(4.0, 5.0)), ((5, 4), texel(6.0, 5.2))], still);
        assert_eq!(hit[at(4, 4)], 4.0);
        let (hit, _) = after(&[((3, 3), texel(80.0, 5.0)), ((5, 4), texel(6.0, 5.3))], still);
        assert_eq!(hit[at(4, 4)], 6.0);

        // A texel of another surface (50 m away, or facing elsewhere) is no
        // candidate, however near.
        let (hit, _) = after(&[((4, 4), texel(80.0, 50.0)), ((5, 4), fresh(2.0))], still);
        assert_eq!(hit[at(4, 4)], 2.0);
        let (hit, _) = after(&[((4, 4), [80.0, 5.0, 0.9, 0.0]), ((5, 4), fresh(2.0))], still);
        assert_eq!(hit[at(4, 4)], 2.0);

        // Moved: the vectors lead 1.1 pixels to the right, 0.1 of a pixel
        // past the next texel's centre: that texel is the nearest, then the
        // one after it (0.9), then the pixel's own (1.1). At 0.9 of a pixel
        // the pixel's own comes second.
        let (hit, _) = after(&[((4, 4), fresh(7.0)), ((5, 4), fresh(3.0)), ((6, 4), fresh(9.0))], [1.1, 0.0]);
        assert_eq!(hit[at(4, 4)], 3.0);
        let last = [((4, 4), fresh(7.0)), ((5, 4), fresh(-3.0)), ((6, 4), fresh(9.0))];
        let (hit, _) = after(&last, [1.1, 0.0]);
        assert_eq!(hit[at(4, 4)], 9.0);
        let (hit, _) = after(&last, [0.9, 0.0]);
        assert_eq!(hit[at(4, 4)], 7.0);
    }

    /// The last frame is looked up only where it is needed, and what the
    /// pass writes is as when it was looked up at every pixel: this frame's
    /// samples stand whatever the last frame held, and the mask responds
    /// where a mirror's reflection has just changed and nowhere else.
    #[test]
    #[ignore = "requires a D3D12 device"]
    fn the_pass_keeps_this_frames_samples_and_makes_the_mask_from_the_last_frame() {
        let card = Card::new();
        let pixels = (SIDE * SIDE) as usize;
        let still = [0.0, 0.0];
        // This frame: rays of their own of 4 m everywhere, but a texel
        // without a sample (it takes a neighbour's), a miss, and a hit ten
        // times as far.
        let mut hits = vec![-4.0; pixels];
        hits[at(4, 4)] = 0.0;
        hits[at(1, 1)] = f32::NEG_INFINITY;
        hits[at(5, 2)] = -40.0;
        let want = |i: usize| if i == at(1, 1) { FAR } else if i == at(5, 2) { 40.0 } else { 4.0 };
        // Each is kept as this frame's own, but the neighbour's.
        let own = |i: usize| if i == at(4, 4) { -want(i) } else { want(i) };
        // The last frame: the same surface with 4 m everywhere, but the two
        // columns on the right, which were a wall 50 m away.
        let mut history = vec![fresh(4.0); pixels];
        for y in 0..SIDE {
            history[at(6, y)] = texel(33.0, 50.0);
            history[at(7, y)] = texel(33.0, 50.0);
        }

        // Without the mask the last frame is not looked up here: every
        // pixel has a hit distance.
        let given = Given { history: &history, hits: Some(&hits), motion: still, smoothness: 255, mask: false };
        let wrote = pass_over(&card, &given);
        for i in 0..pixels {
            assert_eq!((wrote.hit[i], wrote.kept[i][0]), (want(i), own(i)), "pixel {i}");
        }

        // With it, on a mirror: the same hit distances, and half
        // responsivity where the surface is newly in view (the right
        // column: its neighbours were the wall too), where the hit
        // distance jumped, and where a hit became a miss.
        let wrote = pass_over(&card, &Given { mask: true, ..given });
        for i in 0..pixels {
            assert_eq!((wrote.hit[i], wrote.kept[i][0]), (want(i), own(i)), "pixel {i}");
            let changed = i % SIDE as usize == 7 || i == at(1, 1) || i == at(5, 2);
            assert_eq!(wrote.mask[i], if changed { 0.5 } else { 0.0 }, "pixel {i}");
        }

        // A rough surface never responds: the last frame is not looked up,
        // and the mask is 0 at every pixel.
        let wrote = pass_over(&card, &Given { mask: true, smoothness: 100, ..given });
        for i in 0..pixels {
            assert_eq!((wrote.hit[i], wrote.mask[i]), (want(i), 0.0), "pixel {i}");
        }
    }

    /// A distance the reflections' filter took from the rays around a
    /// texel (stored above 0) is no ray's own: a neighbour's own ray on the
    /// same surface comes first, then the last frame's own, and the fill
    /// only after them. Whatever is taken, it is kept as not the pixel's
    /// own, so it is never taken from the history again.
    #[test]
    #[ignore = "requires a D3D12 device"]
    fn a_distance_the_filter_filled_in_is_the_last_resort_and_never_kept_as_a_rays() {
        let card = Card::new();
        let pixels = (SIDE * SIDE) as usize;
        let still = [0.0, 0.0];
        let run = |hits: &[f32], history: &[[f32; 4]]| {
            let given = Given { history, hits: Some(hits), motion: still, smoothness: 255, mask: false };
            let wrote = pass_over(&card, &given);
            (wrote.hit, wrote.kept)
        };
        let middle = at(4, 4);

        // Rays of their own of 4 m around a texel the filter filled with
        // 9 m: a neighbour's 4 m, not the 9 m, nor the last frame's 6 m.
        let mut hits = vec![-4.0; pixels];
        hits[middle] = 9.0;
        let (hit, kept) = run(&hits, &vec![fresh(6.0); pixels]);
        assert_eq!((hit[middle], kept[middle][0]), (4.0, -4.0));
        assert_eq!((hit[at(3, 4)], kept[at(3, 4)][0]), (4.0, 4.0));

        // Filled everywhere: the last frame's own 6 m, kept as carried over.
        let filled = vec![9.0; pixels];
        let (hit, kept) = run(&filled, &vec![fresh(6.0); pixels]);
        assert_eq!((hit[middle], kept[middle][0]), (6.0, -6.0));

        // With nothing of a ray's own in the last frame, none at all or
        // only values taken from elsewhere: the fill, kept below 0.
        for last in [0.0, -6.0] {
            let (hit, kept) = run(&filled, &vec![fresh(last); pixels]);
            for i in 0..pixels {
                assert_eq!((hit[i], kept[i][0]), (9.0, -9.0), "pixel {i}, last frame {last}");
            }
        }

        // And nothing at all: far, kept as none.
        let (hit, kept) = run(&vec![0.0; pixels], &vec![fresh(0.0); pixels]);
        assert_eq!((hit[middle], kept[middle][0]), (FAR, 0.0));
    }

    #[test]
    fn the_history_is_read_only_where_the_last_pass_was_the_frame_before_in_this_generation() {
        assert_eq!(history_pick(None, 7, 2, false), (None, 0), "the first pass");
        assert_eq!(history_pick(Some((6, 2, 0)), 7, 2, false), (Some(0), 1));
        assert_eq!(history_pick(Some((7, 2, 1)), 8, 2, false), (Some(1), 0), "in turn");
        assert_eq!(history_pick(Some((6, 2, 0)), 7, 2, true), (None, 1), "the title's reset");
        assert_eq!(history_pick(Some((6, 1, 0)), 7, 2, false), (None, 1), "a new generation");
        assert_eq!(history_pick(Some((5, 2, 0)), 7, 2, false), (None, 1), "a frame without a pass between");
        assert_eq!(history_pick(Some((7, 2, 0)), 7, 2, false), (None, 1), "a second pass in one frame");
        assert_eq!(history_pick(Some((u64::MAX, 2, 0)), 0, 2, false), (None, 1), "frames not hooked");
    }

    #[test]
    fn the_motion_vectors_are_taken_to_render_pixels_from_either_size() {
        assert_eq!(vector_mapping([1.0, 1.0], false, [2640, 1104], [3440, 1440]), ([1.0, 1.0], [1.0, 1.0]));
        assert_eq!(vector_mapping([0.0, -2.0], false, [2640, 1104], [3440, 1440]), ([1.0, -2.0], [1.0, 1.0]));
        let (scale, texel) = vector_mapping([2.0, 2.0], true, [1720, 720], [3440, 1440]);
        assert_eq!((scale, texel), ([1.0, 1.0], [2.0, 2.0]), "output-size vectors at half the render size");
        assert_eq!(vector_mapping([1.0, 1.0], true, [1720, 720], [0, 0]), ([1.0, 1.0], [1.0, 1.0]));
    }

    #[test]
    fn only_float_motion_vectors_and_known_depth_are_read() {
        assert_eq!(vectors_format(DXGI_FORMAT_R16G16_TYPELESS), Some(DXGI_FORMAT_R16G16_FLOAT));
        assert_eq!(vectors_format(DXGI_FORMAT_R16G16_FLOAT), Some(DXGI_FORMAT_R16G16_FLOAT));
        assert_eq!(vectors_format(DXGI_FORMAT_R32G32_TYPELESS), Some(DXGI_FORMAT_R32G32_FLOAT));
        assert_eq!(vectors_format(DXGI_FORMAT_R16G16_SNORM), None);
        assert_eq!(vectors_format(DXGI_FORMAT_R16G16_UNORM), None);
        assert_eq!(depth_format(DXGI_FORMAT_D32_FLOAT), Some(DXGI_FORMAT_R32_FLOAT));
        assert_eq!(depth_format(DXGI_FORMAT_R8_UNORM), None);
    }

    #[test]
    fn only_the_g_buffers_formats_are_read() {
        assert!(typeless_of(29, 27) && typeless_of(28, 27) && typeless_of(34, 33));
        assert!(!typeless_of(28, 28) && !typeless_of(29, 33));
    }
}
