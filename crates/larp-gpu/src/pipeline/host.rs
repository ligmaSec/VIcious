//! Host pipelines for title pipelines (decision 0007, step 3): the
//! title's graphics state with the translated shaders, under a root
//! signature of our own that the translated shaders' bindings define
//! (`larp_shader::emit`): per stage one block of root constants for the
//! user data, root views for the title's root views, static samplers for
//! the immediate samplers, and directly indexed heaps.

use std::ffi::{CStr, CString};
use std::sync::Arc;

use larp_shader::emit::{ROOT_CBV_SPACE, SAMPLER_SPACE, USER_DATA_SPACE};
use windows::Win32::Graphics::Direct3D::ID3DBlob;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::PCSTR;

use super::{Shader, Translated};
use crate::host::host;

/// A stream's graphics state, owned (the title's stream lives only for the
/// creation call). Subobjects the stream leaves out keep D3D12's defaults.
pub(crate) struct GraphicsState {
    blend: D3D12_BLEND_DESC,
    sample_mask: u32,
    rasterizer: D3D12_RASTERIZER_DESC,
    depth: D3D12_DEPTH_STENCIL_DESC,
    depth_bounds: bool,
    /// Input elements, their names pointing into `names`.
    inputs: Vec<D3D12_INPUT_ELEMENT_DESC>,
    names: Vec<CString>,
    strip_cut: D3D12_INDEX_BUFFER_STRIP_CUT_VALUE,
    pub(crate) topology: D3D12_PRIMITIVE_TOPOLOGY_TYPE,
    pub(crate) targets: D3D12_RT_FORMAT_ARRAY,
    depth_format: DXGI_FORMAT,
    samples: DXGI_SAMPLE_DESC,
}

impl Default for GraphicsState {
    fn default() -> Self {
        let target = D3D12_RENDER_TARGET_BLEND_DESC {
            SrcBlend: D3D12_BLEND_ONE,
            DestBlend: D3D12_BLEND_ZERO,
            BlendOp: D3D12_BLEND_OP_ADD,
            SrcBlendAlpha: D3D12_BLEND_ONE,
            DestBlendAlpha: D3D12_BLEND_ZERO,
            BlendOpAlpha: D3D12_BLEND_OP_ADD,
            LogicOp: D3D12_LOGIC_OP_NOOP,
            RenderTargetWriteMask: D3D12_COLOR_WRITE_ENABLE_ALL.0 as u8,
            ..Default::default()
        };
        let keep = D3D12_DEPTH_STENCILOP_DESC {
            StencilFailOp: D3D12_STENCIL_OP_KEEP,
            StencilDepthFailOp: D3D12_STENCIL_OP_KEEP,
            StencilPassOp: D3D12_STENCIL_OP_KEEP,
            StencilFunc: D3D12_COMPARISON_FUNC_ALWAYS,
        };
        GraphicsState {
            blend: D3D12_BLEND_DESC {
                RenderTarget: [target; 8],
                ..Default::default()
            },
            sample_mask: u32::MAX,
            rasterizer: D3D12_RASTERIZER_DESC {
                FillMode: D3D12_FILL_MODE_SOLID,
                CullMode: D3D12_CULL_MODE_BACK,
                DepthClipEnable: true.into(),
                ..Default::default()
            },
            depth: D3D12_DEPTH_STENCIL_DESC {
                DepthEnable: true.into(),
                DepthWriteMask: D3D12_DEPTH_WRITE_MASK_ALL,
                DepthFunc: D3D12_COMPARISON_FUNC_LESS,
                StencilReadMask: 0xff,
                StencilWriteMask: 0xff,
                FrontFace: keep,
                BackFace: keep,
                ..Default::default()
            },
            depth_bounds: false,
            inputs: Vec::new(),
            names: Vec::new(),
            strip_cut: D3D12_INDEX_BUFFER_STRIP_CUT_VALUE_DISABLED,
            topology: D3D12_PRIMITIVE_TOPOLOGY_TYPE_UNDEFINED,
            targets: D3D12_RT_FORMAT_ARRAY::default(),
            depth_format: DXGI_FORMAT_UNKNOWN,
            samples: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
        }
    }
}

/// Integer render target formats: D3D12 cannot blend into them.
fn integer_format(f: DXGI_FORMAT) -> bool {
    matches!(
        f,
        DXGI_FORMAT_R32G32B32A32_UINT
            | DXGI_FORMAT_R32G32B32A32_SINT
            | DXGI_FORMAT_R32G32B32_UINT
            | DXGI_FORMAT_R32G32B32_SINT
            | DXGI_FORMAT_R16G16B16A16_UINT
            | DXGI_FORMAT_R16G16B16A16_SINT
            | DXGI_FORMAT_R32G32_UINT
            | DXGI_FORMAT_R32G32_SINT
            | DXGI_FORMAT_R10G10B10A2_UINT
            | DXGI_FORMAT_R8G8B8A8_UINT
            | DXGI_FORMAT_R8G8B8A8_SINT
            | DXGI_FORMAT_R16G16_UINT
            | DXGI_FORMAT_R16G16_SINT
            | DXGI_FORMAT_R32_UINT
            | DXGI_FORMAT_R32_SINT
            | DXGI_FORMAT_R8G8_UINT
            | DXGI_FORMAT_R8G8_SINT
            | DXGI_FORMAT_R16_UINT
            | DXGI_FORMAT_R16_SINT
            | DXGI_FORMAT_R8_UINT
            | DXGI_FORMAT_R8_SINT
    )
}

/// The title's blend state as the host takes it: blending off on integer
/// render targets. The console ignores blending there, and titles leave it
/// on (the world sets it on an `R8_UINT` target), but D3D12 does not allow
/// it: vkd3d-proton refuses such a pipeline with `E_INVALIDARG` ("using
/// integer format is not supported"), and its draws are lost. With one
/// description for every target, each target gets its own copy so the
/// others keep theirs.
fn host_blend(blend: &D3D12_BLEND_DESC, targets: &D3D12_RT_FORMAT_ARRAY) -> D3D12_BLEND_DESC {
    let count = (targets.NumRenderTargets as usize).min(8);
    let per_target = blend.IndependentBlendEnable.as_bool();
    let blends = |i: usize| {
        blend.RenderTarget[if per_target { i } else { 0 }]
            .BlendEnable
            .as_bool()
    };
    if !(0..count).any(|i| integer_format(targets.RTFormats[i]) && blends(i)) {
        return *blend;
    }
    let mut host = *blend;
    if !per_target {
        host.IndependentBlendEnable = true.into();
        host.RenderTarget = [blend.RenderTarget[0]; 8];
    }
    for i in 0..count {
        if integer_format(targets.RTFormats[i]) {
            host.RenderTarget[i].BlendEnable = false.into();
        }
    }
    host
}

impl GraphicsState {
    /// Takes in one subobject of a stream: its type, then its data at +4
    /// (+8 for those holding pointers). Whether it took anything from it.
    ///
    /// # Safety
    /// `at` points at a whole subobject of type `kind`.
    pub(crate) unsafe fn read(&mut self, kind: u32, at: *const u8) -> bool {
        // SAFETY: the caller passes a whole subobject.
        unsafe {
            let data = at.add(4);
            match kind {
                8 => self.blend = data.cast::<D3D12_BLEND_DESC>().read_unaligned(),
                9 => self.sample_mask = data.cast::<u32>().read_unaligned(),
                10 => self.rasterizer = data.cast::<D3D12_RASTERIZER_DESC>().read_unaligned(),
                11 => {
                    self.depth = data.cast::<D3D12_DEPTH_STENCIL_DESC>().read_unaligned();
                    self.depth_bounds = false;
                }
                21 => {
                    let d = data.cast::<D3D12_DEPTH_STENCIL_DESC1>().read_unaligned();
                    self.depth_bounds = d.DepthBoundsTestEnable.as_bool();
                    self.depth = D3D12_DEPTH_STENCIL_DESC {
                        DepthEnable: d.DepthEnable,
                        DepthWriteMask: d.DepthWriteMask,
                        DepthFunc: d.DepthFunc,
                        StencilEnable: d.StencilEnable,
                        StencilReadMask: d.StencilReadMask,
                        StencilWriteMask: d.StencilWriteMask,
                        FrontFace: d.FrontFace,
                        BackFace: d.BackFace,
                    };
                }
                12 => {
                    let layout = at.add(8).cast::<D3D12_INPUT_LAYOUT_DESC>().read_unaligned();
                    if layout.pInputElementDescs.is_null() {
                        return false;
                    }
                    let elements = std::slice::from_raw_parts(
                        layout.pInputElementDescs,
                        layout.NumElements as usize,
                    );
                    self.names = elements
                        .iter()
                        .map(|e| CStr::from_ptr(e.SemanticName.0.cast()).to_owned())
                        .collect();
                    self.inputs = elements
                        .iter()
                        .zip(&self.names)
                        .map(|(e, name)| D3D12_INPUT_ELEMENT_DESC {
                            SemanticName: PCSTR(name.as_ptr().cast()),
                            Format: DXGI_FORMAT(
                                crate::resource::pc_format(e.Format.0 as u32) as i32
                            ),
                            ..*e
                        })
                        .collect();
                }
                13 => {
                    self.strip_cut =
                        D3D12_INDEX_BUFFER_STRIP_CUT_VALUE(data.cast::<i32>().read_unaligned())
                }
                14 => {
                    self.topology =
                        D3D12_PRIMITIVE_TOPOLOGY_TYPE(data.cast::<i32>().read_unaligned())
                }
                15 => {
                    self.targets = data.cast::<D3D12_RT_FORMAT_ARRAY>().read_unaligned();
                    for f in &mut self.targets.RTFormats {
                        f.0 = crate::resource::target_format(crate::resource::pc_format(
                            f.0 as u32,
                        )) as i32;
                    }
                }
                16 => {
                    let f = data.cast::<u32>().read_unaligned();
                    self.depth_format = DXGI_FORMAT(crate::resource::pc_format(f) as i32);
                }
                17 => self.samples = data.cast::<DXGI_SAMPLE_DESC>().read_unaligned(),
                _ => return false,
            }
        }
        true
    }

    /// Everything the state holds, as text: part of a pipeline's name in
    /// its blob on disk and of the key a title pipeline has across runs.
    pub(crate) fn describe(&self) -> String {
        let inputs: Vec<String> = self
            .inputs
            .iter()
            .zip(&self.names)
            .map(|(e, name)| {
                format!(
                    "{name:?} {} {} {} {} {} {}",
                    e.SemanticIndex, e.Format.0, e.InputSlot, e.AlignedByteOffset, e.InputSlotClass.0, e.InstanceDataStepRate
                )
            })
            .collect();
        let bounds = if self.depth_bounds {
            " depth-bounds"
        } else {
            ""
        };
        format!(
            "{:?} {} {:?} {:?}{bounds} {inputs:?} {} {} {:?} {} {:?}",
            self.blend,
            self.sample_mask,
            self.rasterizer,
            self.depth,
            self.strip_cut.0,
            self.topology.0,
            self.targets,
            self.depth_format.0,
            self.samples
        )
    }

    /// The targets it draws to, as text: their formats and the depth
    /// format (`make::listed`'s choice of quad mask variants).
    pub(crate) fn target_set(&self) -> String {
        format!("{:?} {}", self.targets, self.depth_format.0)
    }

    fn depth1(&self) -> D3D12_DEPTH_STENCIL_DESC1 {
        let d = &self.depth;
        D3D12_DEPTH_STENCIL_DESC1 {
            DepthEnable: d.DepthEnable,
            DepthWriteMask: d.DepthWriteMask,
            DepthFunc: d.DepthFunc,
            StencilEnable: d.StencilEnable,
            StencilReadMask: d.StencilReadMask,
            StencilWriteMask: d.StencilWriteMask,
            FrontFace: d.FrontFace,
            BackFace: d.BackFace,
            DepthBoundsTestEnable: self.depth_bounds.into(),
        }
    }

    /// The vertex buffer slots the input layout reads.
    fn slots(&self) -> u32 {
        self.inputs
            .iter()
            .fold(0, |m, e| m | 1 << e.InputSlot.min(31))
    }

    /// The input elements with their byte offsets worked out.
    fn elements(&self) -> Vec<Input> {
        let mut next = [0u32; 32];
        self.inputs
            .iter()
            .map(|e| {
                let slot = e.InputSlot.min(31) as usize;
                let format = e.Format.0 as u32;
                let offset = if e.AlignedByteOffset == D3D12_APPEND_ALIGNED_ELEMENT {
                    next[slot]
                } else {
                    e.AlignedByteOffset
                };
                let bytes = crate::resource::element(format).map_or(0, |(b, _)| b as u32);
                next[slot] = offset + bytes;
                Input {
                    slot: slot as u32,
                    offset,
                    format,
                    per_instance: e.InputSlotClass == D3D12_INPUT_CLASSIFICATION_PER_INSTANCE_DATA,
                }
            })
            .collect()
    }
}

/// One input element: vertex buffer slot, byte offset, format.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Input {
    pub(crate) slot: u32,
    pub(crate) offset: u32,
    pub(crate) format: u32,
    pub(crate) per_instance: bool,
}

/// The console's own primitive topology types.
const RECTANGLES: i32 = 19;
const QUADS: i32 = 32;

/// One stage of a host pipeline and where its bindings go.
pub(crate) struct Stage {
    pub(crate) shader: Arc<Shader>,
    /// The root parameter of its user data, and its size in dwords.
    pub(crate) user_data: Option<(u32, u32)>,
    /// Root parameters of its root views: (title root parameter, ours).
    pub(crate) root_cbvs: Vec<(u8, u32)>,
    pub(crate) root_srvs: Vec<(u8, u32)>,
    /// Root UAVs: one-view tables.
    pub(crate) root_uavs: Vec<(u8, u32)>,
    /// The program walks structures by the sites table
    /// (`larp_shader::emit::sites::listed`) and binds no host structure
    /// view: what `crate::rt::walks_bound` is told of at each bind.
    pub(crate) walks_listed: bool,
    /// Its replacement picks structures from the view heap
    /// (`crate::shader_replace::heap_structures`): each bind keeps what the
    /// heap's structure slots show (`crate::rt::heap_structures`).
    pub(crate) heap_structures: bool,
    /// The stage runs its program's quad mask variant (`Shader::quad_translated`).
    pub(crate) quad: bool,
    /// The stage runs its program's translation with constant buffers
    /// (`Shader::constant_translated`).
    pub(crate) constant: bool,
    /// Optional mesh-output-pruned translation (`LARP_MESH_PRUNE=1`).
    pub(crate) pruned: Option<Arc<Translated>>,
    /// The root parameters of its tables' constant views bound as constant buffers
    /// (`table_cbvs`), by position.
    pub(crate) table_cbvs: Vec<u32>,
    /// Why this pipeline uses the selected or original translation.
    pub(super) source: StageSource,
    /// The root parameter of the table its static samplers are read through,
    /// and the list's first slot in host sampler heaps
    /// (`crate::descriptor::host::sampler_list`).
    pub(crate) sampler_table: Option<(u32, u32)>,
    /// What a bind reads of the stage's program ([`Plan`]).
    pub(crate) plan: Plan,
}

/// What a bind of a stage reads of its program alone, laid out once when
/// the host pipeline is made (`crate::draw`'s `bind` and `table_lists`).
pub(crate) struct Plan {
    /// It reads its view tables through lists (`t<SLOT_TABLES>`).
    pub(crate) lists: bool,
    /// It reads title memory by address (`t<SLOT_MEMORY>`); it traces a
    /// host structure (a structure view's root SRV).
    pub(crate) memory: bool,
    pub(crate) structures: bool,
    /// The root SRV slots whose raw view's early bytes the shader adds
    /// (`USER_VIEW_BIAS`), one bit per slot.
    pub(crate) biased: [u64; 4],
    /// The user-data entry that holds structure view k's title address:
    /// (root parameter, dword).
    pub(crate) structure_user: [Option<(u8, u32)>; larp_shader::emit::sites::RTAS_VIEWS as usize],
    /// The used-resource entries read through tables.
    pub(crate) table_used: Vec<larp_shader::UsedResource>,
    /// The tables whose user-data dword the stage reads or whose entries it
    /// names, by root parameter in order.
    pub(crate) tables: Vec<TablePlan>,
}

/// One table of a [`Plan`].
pub(crate) struct TablePlan {
    pub(crate) slot: u8,
    /// Its used-resource entries.
    pub(crate) used: Vec<larp_shader::UsedResource>,
    /// The kind the stage names entry k as (its first used-resource entry
    /// there), for k up to the highest entry it names.
    pub(crate) named: Vec<Option<larp_shader::ResourceType>>,
    /// The entries it names, a bit each (entry k: bit k % 64 of word
    /// k / 64): what a bind tests a list's owed entries against.
    pub(crate) named_bits: Vec<u64>,
    /// The views it picks by a root constant (`root_indexed_views`).
    pub(crate) indexed: Vec<larp_shader::resource::RootIndexedView>,
    /// The entries the shader moves halves through (`half_views`), in order,
    /// each once; and their dwords as the shader gives them.
    pub(crate) halves: Vec<u32>,
    pub(crate) half_dwords: Vec<u32>,
    /// The entries whose dword the shader takes as a view's slot alone
    /// (`slot_views`), as bits (entry k is bit k % 64 of word k / 64);
    /// `every_slot`: every entry of the table. At the others a buffer
    /// view's bytes may be named by their place.
    pub(crate) slot_bits: Vec<u64>,
    pub(crate) every_slot: bool,
    /// The constant views in the table bound as constant buffers
    /// (`table_cbvs`): dword of the view, position in the stage's, and the
    /// end of the bytes the program reads of it as a constant buffer (at
    /// most 64 KiB).
    pub(crate) cbvs: Vec<(u32, usize, u32)>,
    /// The constant views in the table the shader reads (`constant_reads`):
    /// dword of the view, end of its reads at fixed offsets, reads at
    /// computed ones. Diagnostics builds.
    #[cfg(feature = "diagnostics")]
    pub(crate) constant_reads: Vec<(u32, u32, u32)>,
}

impl Plan {
    fn of(t: &Translated) -> Plan {
        use larp_shader::RootType;
        use larp_shader::emit::{SLOT_MEMORY, SLOT_TABLES, USER_VIEW_BIAS, sites};
        let host = &t.host;
        let mut biased = [0u64; 4];
        for u in host.user_data.iter().filter(|u| u.root == RootType::Other(USER_VIEW_BIAS)) {
            biased[usize::from(u.slot / 64)] |= 1 << (u.slot % 64);
        }
        let mut structure_user = [None; sites::RTAS_VIEWS as usize];
        for (k, user) in structure_user.iter_mut().enumerate() {
            *user = host
                .user_data
                .iter()
                .find(|u| u.root == RootType::Other(sites::USER_RTAS + k as u32))
                .map(|u| (u.slot, u.dword));
        }
        let table_used: Vec<_> = t.used.iter().filter(|u| u.root == RootType::Table).copied().collect();
        let mut slots: Vec<u8> = host
            .user_data
            .iter()
            .filter(|u| u.root == RootType::Table)
            .map(|u| u.slot)
            .chain(table_used.iter().map(|u| u.slot))
            .collect();
        slots.sort_unstable();
        slots.dedup();
        let tables = slots
            .into_iter()
            .map(|slot| {
                let used: Vec<_> = table_used.iter().filter(|u| u.slot == slot).copied().collect();
                let mut named = Vec::new();
                for u in &used {
                    let k = (u.table_offset_dwords / 8) as usize;
                    if named.len() <= k {
                        named.resize(k + 1, None);
                    }
                    named[k].get_or_insert(u.kind);
                }
                let mut named_bits = vec![0u64; named.len().div_ceil(64)];
                for (k, _) in named.iter().enumerate().filter(|(_, kind)| kind.is_some()) {
                    named_bits[k / 64] |= 1 << (k % 64);
                }
                let half_dwords: Vec<u32> = host.half_views.iter().filter(|h| h.0 == slot).map(|h| h.1).collect();
                let mut halves: Vec<u32> = half_dwords.iter().map(|d| d / 8).collect();
                halves.sort_unstable();
                halves.dedup();
                TablePlan {
                    slot,
                    used,
                    named,
                    named_bits,
                    indexed: host.root_indexed_views.iter().filter(|v| v.table_slot == slot).copied().collect(),
                    halves,
                    half_dwords,
                    slot_bits: {
                        let mut bits = Vec::new();
                        for v in host.slot_views.iter().filter(|v| v.0 == slot && v.1 != larp_shader::emit::EVERY_ENTRY) {
                            let at = v.1 as usize / 64;
                            if bits.len() <= at {
                                bits.resize(at + 1, 0u64);
                            }
                            bits[at] |= 1 << (v.1 % 64);
                        }
                        bits
                    },
                    every_slot: host.slot_views.contains(&(slot, larp_shader::emit::EVERY_ENTRY)),
                    cbvs: host
                        .table_cbvs
                        .iter()
                        .enumerate()
                        .filter(|(_, c)| c.0 == slot)
                        .map(|(n, c)| {
                            let end = host.constant_reads.iter().find(|r| (r.0, r.1) == *c).map_or(0, |r| r.2);
                            (c.1, n, end.min(0x1_0000))
                        })
                        .collect(),
                    #[cfg(feature = "diagnostics")]
                    constant_reads: host
                        .constant_reads
                        .iter()
                        .filter(|r| r.0 == slot)
                        .map(|&(_, dword, end, computed)| (dword, end, computed))
                        .collect(),
                }
            })
            .collect();
        Plan {
            // (A table's constant view bound as a constant buffer is found through
            // its table's list, read or not.)
            lists: host.root_srvs.contains(&SLOT_TABLES) || !host.table_cbvs.is_empty(),
            memory: host.root_srvs.contains(&SLOT_MEMORY),
            structures: host.root_srvs.iter().any(|&s| sites::is_rtas_slot(s)),
            biased,
            structure_user,
            table_used,
            tables,
        }
    }

    /// Whether the shader adds the early bytes of root SRV `slot`'s raw view.
    pub(crate) fn biased(&self, slot: u8) -> bool {
        self.biased[usize::from(slot / 64)] & 1 << (slot % 64) != 0
    }
}

impl Stage {
    fn dxil_bytes(&self) -> Option<Arc<[u8]>> {
        if let Some(pruned) = &self.pruned {
            return match &*pruned.dxil.lock().unwrap_or_else(|e| e.into_inner()) {
                super::DxilSlot::Pinned(bytes) => Some(bytes.clone()),
                _ => None,
            };
        }
        self.shader.dxil_bytes(super::DxilVariant::selected(self.quad, self.constant, self.source.uses_original()))
    }

    pub(crate) fn translated(&self) -> &Translated {
        if let Some(pruned) = &self.pruned {
            return pruned;
        }
        if self.source.uses_original() {
            return self
                .shader
                .translate_unreplaced(self.quad)
                .expect("original translation was cached before pipeline construction");
        }
        if self.quad {
            self.shader.quad_translated()
        } else if self.constant {
            self.shader.constant_translated()
        } else {
            self.shader.translated()
        }
        .expect("host pipelines are made from translated shaders")
    }
}

fn should_retry_without_replacement(device_healthy: bool, any_replaced: bool) -> bool {
    device_healthy && any_replaced
}

enum BuildOutcome {
    PassedOver,
    Refused,
    RootSignatureRefused,
    NoRoom,
    MissingDxil,
}

// A stage runs its translation with constant buffers where `constant` is asked, its
// program's stage is chosen (`super::constant_buffers_for`) and it has one; a quad mask
// variant's stages never do.
fn constant_of(s: &Shader, quad: bool, constant: bool) -> bool {
    constant && !quad && super::constant_buffers_for(s) && s.constant_translated().is_some()
}
fn translation(s: &Shader, quad: bool, constant: bool) -> Option<&Translated> {
    if quad {
        s.quad_translated()
    } else if constant_of(s, quad, constant) {
        s.constant_translated()
    } else {
        s.translated()
    }
}

// Both exclusions and retries use the original bindings and bytecode.
// Only a retry means that host PSO creation refused a replacement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StageSource {
    Selected,
    MeshOnlyExcluded,
    Retry,
}

impl StageSource {
    fn select(s: &Shader, mesh: bool, retry: bool) -> Self {
        if retry {
            Self::Retry
        } else if !mesh && s.stage == "pixel" && s.translated().is_some_and(|t| t.mesh_only) {
            Self::MeshOnlyExcluded
        } else {
            Self::Selected
        }
    }

    fn uses_original(self) -> bool {
        self != Self::Selected
    }
}

fn linked_translation(s: &Shader, quad: bool, constant: bool, mesh: bool) -> Option<&Translated> {
    if StageSource::select(s, mesh, false).uses_original() {
        s.translate_unreplaced(quad)
    } else {
        translation(s, quad, constant)
    }
}

/// The exact unpruned MS and optional linked PS for one creation attempt.
/// Keep the bytes alive across signature inspection and PSO creation, even
/// when the warm-up worker sheds the original translation concurrently.
pub(super) struct MeshLink {
    bytes: Vec<Arc<[u8]>>,
    plan: Option<larp_shader::emit::MeshPrunePlan>,
}

impl MeshLink {
    pub(super) fn new(
        mesh: &Shader,
        pixel: Option<(&Shader, bool)>,
        constant: bool,
        fallbacks: Option<&[bool]>,
    ) -> Option<Self> {
        let selected = |s: &Shader, quad, index: usize| {
            let fallback = fallbacks.is_some_and(|v| v[index]);
            let t = if fallback { s.translate_unreplaced(quad) } else { translation(s, quad, constant) }?;
            let cb = !fallback && constant_of(s, quad, constant);
            let variant = super::DxilVariant::selected(quad, cb, fallback);
            Some((s.dxil_bytes(variant)?, t.replaced))
        };
        let (ms, replaced) = selected(mesh, false, 0)?;
        let mut bytes = vec![ms];
        if let Some((ps, quad)) = pixel {
            // Missing bytes on a present stage must never imply depth-only.
            bytes.push(selected(ps, quad, 1)?.0);
        }
        let plan = if replaced {
            None
        } else {
            larp_shader::emit::mesh_ps_inputs(bytes.get(1).map(AsRef::as_ref))
                .and_then(|inputs| larp_shader::emit::mesh_pruning_plan(&bytes[0], &inputs))
        };
        Some(Self { bytes, plan })
    }

    /// Validate the requested link before skipping a warm PSO. A changed
    /// replacement can affect bindings even when the live subset is identical.
    pub(super) fn hash_into(&self, hash: &mut blake3::Hasher) {
        hash.update(b"mesh-link-v1");
        hash.update(&[self.bytes.len() as u8, u8::from(self.plan.is_some())]);
        for bytes in &self.bytes {
            hash.update(blake3::hash(bytes).as_bytes());
        }
        if let Some(plan) = &self.plan {
            hash.update(&plan.live.digest);
        }
    }
}

pub(crate) struct HostPipeline {
    /// A compute pipeline (else graphics).
    pub(crate) compute: bool,
    /// A mesh pipeline (graphics without vertex input).
    pub(crate) mesh: bool,
    pub(crate) pso: ID3D12PipelineState,
    /// The pipeline of the program's second version (`crate::shader_replace::second`), bound
    /// in about half the frames ([`second_frame`]).
    pub(crate) second: Option<ID3D12PipelineState>,
    /// One-tap denoiser bypass pipeline (`LARP_RR_BYPASS=1`), bound strictly
    /// when DLSS Ray Reconstruction is actively denoising (`crate::rr::bypass_active`).
    pub(crate) rr_bypass: Option<ID3D12PipelineState>,
    /// The pipeline made a second time to compare with this one, bound in about half the frames
    /// (`crate::pipeline::constant_buffers_compared`); it has none itself.
    pub(crate) alt: Option<Box<HostPipeline>>,
    /// It is another's `alt`: its time goes under the name with " [B]".
    pub(crate) is_alt: bool,
    pub(crate) root: ID3D12RootSignature,
    /// Vertex, then pixel stage, or the compute stage.
    pub(crate) stages: Vec<Stage>,
    /// The vertex buffer slots it reads (bit per slot).
    pub(crate) slots: u32,
    pub(crate) inputs: Vec<Input>,
    /// Has the geometry stage that completes the console's rectangles
    /// (`larp_shader::emit::rect_list_gs`): its rectangle draws go out
    /// as the title gives them, three vertices a rectangle.
    pub(crate) rects: bool,
    /// Its shaders, for reports of slow submissions.
    pub(crate) name: String,
    /// Its depth, stencil, cull and blend state in short, for the frame
    /// listing (empty for compute).
    #[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
    pub(crate) state: String,
    /// The title's sample count and sample mask for it (1 and all enabled for
    /// compute): what the quad sample mask is compared with
    /// (`crate::draw::State::quad_class`).
    pub(crate) samples: u32,
    pub(crate) sample_mask: u32,
    /// A quad mask variant (`super::quad_pipeline`) of a title pipeline with
    /// no pixel stage, which it was given (`super::quad_mask_stage`).
    pub(crate) quad_stage: bool,
    /// What the card's time spent in it goes under (`crate::cardzones::pipeline`): made at its
    /// first mark and kept for the run.
    /// The second entry is the second version's.
    pub(crate) card_name: [std::sync::OnceLock<&'static str>; 2],
}

/// Whether this frame runs the second versions of what is compared (`HostPipeline::compared`,
/// `crate::shader_replace::second`): about half the frames, by a bit of the frame number's hash.
pub(crate) fn second_frame() -> bool {
    crate::queue::presented().wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 63 != 0
}

/// Logs a pipeline that gets no host pipeline, once per reason.
fn refuse(reason: &'static str, shaders: &[Arc<Shader>]) -> Option<HostPipeline> {
    static SEEN: std::sync::Mutex<Vec<&str>> = std::sync::Mutex::new(Vec::new());
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if !seen.contains(&reason) {
        seen.push(reason);
        tracing::warn!(?shaders, "host pipeline: none for this pipeline, {reason}");
    }
    None
}

impl HostPipeline {
    /// The pipeline a dispatch runs: this one, or in about half the frames the one
    /// made a second time to compare with it (`alt`). Taken once per dispatch,
    /// before the bind: the two differ in their root parameters.
    ///
    /// Which frames: a bit of the frame number's hash, not odd and even ones nor
    /// pairs. A pass the title runs with more work every second or fourth frame
    /// otherwise gives all of it to one version (seen: programs at 26 times the
    /// other version's time by odd and even, at twice by pairs).
    pub(crate) fn compared(&self) -> &HostPipeline {
        self.alt.as_deref().filter(|_| second_frame()).unwrap_or(self)
    }

    /// A host pipeline for vertex and pixel shaders with the graphics
    /// state `g`, or for one compute shader. With `quad`, the quad mask
    /// variant of the graphics one (`super::quad_pipeline`). With `constant`,
    /// each chosen stage of its program's translation with constant buffers
    /// where it has one (`Shader::constant_translated`).
    pub(crate) fn new(
        shaders: &[Arc<Shader>],
        g: Option<&GraphicsState>,
        quad: bool,
        constant: bool,
    ) -> Option<HostPipeline> {
        let Some(host) = host() else {
            super::cache_gc::note_host_failure();
            return None;
        };
        Self::make_on(
            &host.device,
            host.mesh_shaders(),
            host.depth_bounds(),
            || {
                host.log_messages();
            },
            shaders,
            g,
            quad,
            constant,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn make_on(
        device: &ID3D12Device,
        mesh_shaders: bool,
        depth_bounds_supported: bool,
        log_messages: impl Fn(),
        shaders: &[Arc<Shader>],
        g: Option<&GraphicsState>,
        quad: bool,
        constant: bool,
    ) -> Option<HostPipeline> {
        let _zone = larp_tracy::zone!("host pipeline", "{shaders:?}");
        // For the report when the host device is removed: what this thread
        // has on disk from here on.
        super::blobs::label(format!("{shaders:?}"));
        let find = |stage| shaders.iter().find(|s| s.stage == stage);
        let compute = match shaders {
            [cs] if cs.stage == "compute" => Some(cs),
            _ => None,
        };
        if compute.is_none()
            && shaders
                .iter()
                .any(|s| !matches!(s.stage, "vertex" | "pixel" | "mesh"))
        {
            return refuse(
                "only vertex, mesh, pixel and compute stages are translated",
                shaders,
            );
        }
        let mesh = find("mesh");
        if quad && compute.is_some() {
            return refuse("a quad mask variant of a compute pipeline", shaders);
        }
        // The variant's pixel stage where the pipeline has none.
        let quad_stage = match (quad, find("pixel"), mesh.or(find("vertex"))) {
            (true, None, Some(first)) => Some(super::quad_mask_stage(first, false)?),
            _ => None,
        };
        // Each stage, and whether it runs its program's quad mask variant.
        let stages = if let Some(cs) = compute {
            vec![(cs, D3D12_SHADER_VISIBILITY_ALL, false)]
        } else {
            let first = match (mesh, find("vertex")) {
                (Some(ms), _) => (ms, D3D12_SHADER_VISIBILITY_MESH, false),
                (None, Some(vs)) => (vs, D3D12_SHADER_VISIBILITY_VERTEX, false),
                (None, None) => return refuse("no vertex or mesh shader", shaders),
            };
            let mut stages = vec![first];
            stages.extend(find("pixel").map(|ps| (ps, D3D12_SHADER_VISIBILITY_PIXEL, quad)));
            stages.extend(quad_stage.as_ref().map(|ps| (ps, D3D12_SHADER_VISIBILITY_PIXEL, false)));
            stages
        };
        if mesh.is_some() && !mesh_shaders {
            return refuse("the host GPU has no mesh shaders (or no shader model 6.6)", shaders);
        }
        let constant = constant && stages.iter().any(|&(s, _, quad)| constant_of(s, quad, true));
        for &(s, _, quad) in &stages {
            linked_translation(s, quad, constant, mesh.is_some())?;
        }
        // The synthetic pixel stage is last, after the first stage it matches.
        let quad_stage_index = quad_stage.as_ref().map(|_| stages.len() - 1);
        let try_build = |build_stages: &[(&Arc<Shader>, D3D12_SHADER_VISIBILITY, bool)], fallbacks: Option<&[bool]>| {
            Self::build_once(
                device,
                depth_bounds_supported,
                &log_messages,
                shaders,
                build_stages,
                compute.is_some(),
                mesh.is_some(),
                quad_stage.is_some(),
                g,
                quad,
                constant,
                fallbacks,
            )
        };
        match try_build(&stages, None) {
            Ok(pso) => Some(pso),
            Err(BuildOutcome::PassedOver | BuildOutcome::NoRoom | BuildOutcome::MissingDxil) => None,
            Err(first_err) => {
                let replaced = |s: &Shader, q| linked_translation(s, q, constant, mesh.is_some()).is_some_and(|t| t.replaced);
                let any_replaced = stages.iter().any(|&(s, _, q)| replaced(s, q));
                // SAFETY: plain COM query on a live device.
                let healthy = unsafe { device.GetDeviceRemovedReason() }.is_ok();
                if !should_retry_without_replacement(healthy, any_replaced) {
                    if !healthy || (!constant && matches!(first_err, BuildOutcome::RootSignatureRefused)) {
                        super::cache_gc::note_host_failure();
                    }
                    return None;
                }
                let fallbacks: Vec<bool> = stages
                    .iter()
                    .map(|&(s, _, q)| replaced(s, q) && s.translate_unreplaced(q).is_some())
                    .collect();
                if !fallbacks.iter().any(|&fallback| fallback) {
                    if !healthy || (!constant && matches!(first_err, BuildOutcome::RootSignatureRefused)) {
                        super::cache_gc::note_host_failure();
                    }
                    return None;
                }
                // The synthetic pixel stage's input signature came from the
                // first stage. Rebuild it when that stage uses its fallback.
                let fallback_quad_stage = if quad_stage_index.is_some() && fallbacks[0] {
                    Some(super::quad_mask_stage(stages[0].0, true)?)
                } else {
                    None
                };
                let mut fallback_stages = stages.clone();
                if let (Some(index), Some(stage)) = (quad_stage_index, fallback_quad_stage.as_ref()) {
                    fallback_stages[index].0 = stage;
                }
                tracing::warn!(
                    ?shaders,
                    "host pipeline: refused with shader replacement on healthy device, retrying with translated stages"
                );
                super::manifest::fallback();
                match try_build(&fallback_stages, Some(&fallbacks)) {
                    Ok(pso) => Some(pso),
                    Err(BuildOutcome::RootSignatureRefused) => {
                        if !constant {
                            super::cache_gc::note_host_failure();
                        }
                        None
                    }
                    Err(BuildOutcome::PassedOver | BuildOutcome::Refused | BuildOutcome::NoRoom | BuildOutcome::MissingDxil) => None,
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn build_once(
        device: &ID3D12Device,
        depth_bounds_supported: bool,
        log_messages: &dyn Fn(),
        shaders: &[Arc<Shader>],
        stages: &[(&Arc<Shader>, D3D12_SHADER_VISIBILITY, bool)],
        is_compute: bool,
        is_mesh: bool,
        has_quad_stage: bool,
        g: Option<&GraphicsState>,
        quad: bool,
        constant: bool,
        fallbacks: Option<&[bool]>,
    ) -> Result<HostPipeline, BuildOutcome> {
        // Repeat on replacement and constant-buffer retries: the actual
        // linked pixel signature (including a synthetic quad PS) can change.
        let link = if is_mesh && larp_shader::emit::mesh_prune() {
            let pixel = stages.get(1).map(|&(s, _, q)| (s.as_ref(), q));
            Some(MeshLink::new(stages[0].0, pixel, constant, fallbacks).ok_or(BuildOutcome::MissingDxil)?)
        } else {
            None
        };
        // The root signature the translated shaders' bindings define.
        let mut params: Vec<D3D12_ROOT_PARAMETER1> = Vec::new();
        // The ranges table parameters point at, alive until the root
        // signature is made.
        let mut ranges: Vec<Box<D3D12_DESCRIPTOR_RANGE1>> = Vec::new();
        let mut samplers = Vec::new();
        // Each stage's static samplers (stage, visibility, samplers): a table
        // or static samplers, chosen once the other parameters are known.
        let mut stage_samplers = Vec::new();
        let mut bound = Vec::new();
        for (k, &(shader, visibility, quad)) in stages.iter().enumerate() {
            let source = StageSource::select(shader, is_mesh, fallbacks.is_some_and(|v| v[k]));
            let cb = !source.uses_original() && constant_of(shader, quad, constant);
            let stage_pruned = if k == 0 && let Some(plan) = link.as_ref().and_then(|l| l.plan.as_ref()) {
                let pruned = shader.mesh_pruned_translated(plan, cb);
                if pruned.is_none() {
                    super::manifest::fallback();
                }
                pruned
            } else {
                None
            };
            let translated = if let Some(pruned) = &stage_pruned {
                Some(pruned.as_ref())
            } else if source.uses_original() {
                shader.translate_unreplaced(quad)
            } else {
                translation(shader, quad, constant)
            }
            .ok_or(BuildOutcome::Refused)?;
            let t = &translated.host;
            let mut stage = Stage {
                shader: shader.clone(),
                user_data: None,
                root_cbvs: Vec::new(),
                root_srvs: Vec::new(),
                root_uavs: Vec::new(),
                walks_listed: !t.root_srvs.iter().any(|&s| larp_shader::emit::sites::is_rtas_slot(s))
                    && u64::from_str_radix(&shader.hash, 16).is_ok_and(larp_shader::emit::sites::listed),
                heap_structures: !source.uses_original() && crate::shader_replace::heap_structures(&shader.hash),
                quad,
                constant: cb,
                pruned: stage_pruned.clone(),
                table_cbvs: Vec::new(),
                source,
                sampler_table: None,
                plan: Plan::of(translated),
            };
            let dwords = t.user_data_dwords();
            if dwords > 0 {
                stage.user_data = Some((params.len() as u32, dwords));
                params.push(D3D12_ROOT_PARAMETER1 {
                    ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
                    Anonymous: D3D12_ROOT_PARAMETER1_0 {
                        Constants: D3D12_ROOT_CONSTANTS {
                            ShaderRegister: 0,
                            RegisterSpace: USER_DATA_SPACE,
                            Num32BitValues: dwords,
                        },
                    },
                    ShaderVisibility: visibility,
                });
            }
            for (slots, kind, out) in [
                (
                    &t.root_cbvs,
                    D3D12_ROOT_PARAMETER_TYPE_CBV,
                    &mut stage.root_cbvs,
                ),
                (
                    &t.root_srvs,
                    D3D12_ROOT_PARAMETER_TYPE_SRV,
                    &mut stage.root_srvs,
                ),
                (
                    &t.root_uavs,
                    D3D12_ROOT_PARAMETER_TYPE_UAV,
                    &mut stage.root_uavs,
                ),
            ] {
                for &slot in slots {
                    let uav = kind == D3D12_ROOT_PARAMETER_TYPE_UAV;
                    // A one-view table: the title's root UAVs, a view of
                    // the buffer's host copy whose size bounds the shader's
                    // writes, and our table lists (`SLOT_TABLES`), which the
                    // view of the scratch chunk bounds. Everything else is a
                    // root descriptor: the title's root SRVs and constant
                    // views, at their bytes in the host copy
                    // (`crate::draw`), and ours (the tables of strides and
                    // of raw view shifts, the directory of title memory by
                    // address and its fault notes, ray tracing's).
                    let tabled = if uav {
                        !(slot == larp_shader::emit::SLOT_FAULTS
                            || slot == larp_shader::emit::sites::SLOT_RT_COUNTS
                            || crate::rt::is_positions_slot(slot))
                    } else {
                        kind == D3D12_ROOT_PARAMETER_TYPE_SRV && slot == larp_shader::emit::SLOT_TABLES
                    };
                    if tabled {
                        ranges.push(Box::new(D3D12_DESCRIPTOR_RANGE1 {
                            RangeType: if uav {
                                D3D12_DESCRIPTOR_RANGE_TYPE_UAV
                            } else {
                                D3D12_DESCRIPTOR_RANGE_TYPE_SRV
                            },
                            NumDescriptors: 1,
                            BaseShaderRegister: u32::from(slot),
                            RegisterSpace: ROOT_CBV_SPACE,
                            Flags: D3D12_DESCRIPTOR_RANGE_FLAG_DESCRIPTORS_VOLATILE
                                | D3D12_DESCRIPTOR_RANGE_FLAG_DATA_VOLATILE,
                            OffsetInDescriptorsFromTableStart: 0,
                        }));
                        let range: *const D3D12_DESCRIPTOR_RANGE1 = &**ranges.last().expect("just pushed");
                        out.push((slot, params.len() as u32));
                        params.push(D3D12_ROOT_PARAMETER1 {
                            ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
                            Anonymous: D3D12_ROOT_PARAMETER1_0 {
                                DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE1 {
                                    NumDescriptorRanges: 1,
                                    pDescriptorRanges: range,
                                },
                            },
                            ShaderVisibility: visibility,
                        });
                        continue;
                    }
                    out.push((slot, params.len() as u32));
                    params.push(D3D12_ROOT_PARAMETER1 {
                        ParameterType: kind,
                        Anonymous: D3D12_ROOT_PARAMETER1_0 {
                            Descriptor: D3D12_ROOT_DESCRIPTOR1 {
                                ShaderRegister: u32::from(slot),
                                RegisterSpace: ROOT_CBV_SPACE,
                                Flags: D3D12_ROOT_DESCRIPTOR_FLAG_DATA_VOLATILE,
                            },
                        },
                        ShaderVisibility: visibility,
                    });
                }
            }
            // A table's constant view as a constant buffer: a root view at
            // the constants (`crate::draw`'s bind).
            for n in 0..t.table_cbvs.len() as u32 {
                stage.table_cbvs.push(params.len() as u32);
                params.push(D3D12_ROOT_PARAMETER1 {
                    ParameterType: D3D12_ROOT_PARAMETER_TYPE_CBV,
                    Anonymous: D3D12_ROOT_PARAMETER1_0 {
                        Descriptor: D3D12_ROOT_DESCRIPTOR1 {
                            ShaderRegister: n,
                            RegisterSpace: larp_shader::emit::TABLE_CBV_SPACE,
                            Flags: D3D12_ROOT_DESCRIPTOR_FLAG_DATA_VOLATILE,
                        },
                    },
                    ShaderVisibility: visibility,
                });
            }
            let mut these = Vec::new();
            for (n, s) in t.static_samplers.iter().enumerate() {
                these.push(D3D12_STATIC_SAMPLER_DESC {
                    Filter: D3D12_FILTER(s.filter as i32),
                    AddressU: D3D12_TEXTURE_ADDRESS_MODE(s.address[0] as i32),
                    AddressV: D3D12_TEXTURE_ADDRESS_MODE(s.address[1] as i32),
                    AddressW: D3D12_TEXTURE_ADDRESS_MODE(s.address[2] as i32),
                    MipLODBias: s.mip_lod_bias,
                    MaxAnisotropy: s.max_anisotropy,
                    ComparisonFunc: D3D12_COMPARISON_FUNC(s.comparison as i32),
                    BorderColor: D3D12_STATIC_BORDER_COLOR(s.border as i32),
                    MinLOD: s.min_lod,
                    MaxLOD: s.max_lod,
                    ShaderRegister: n as u32,
                    RegisterSpace: SAMPLER_SPACE,
                    ShaderVisibility: visibility,
                });
            }
            if !these.is_empty() {
                stage_samplers.push((bound.len(), visibility, these));
            }
            bound.push(stage);
        }
        // Static samplers are read through a table at their list in the host
        // sampler heap (`crate::descriptor::host::SAMPLER_LISTS_BASE`: under
        // vkd3d-proton's descriptor heap a static sampler's address is
        // compiled into the pipeline anew in each run, so the driver's cache
        // never serves it), one root dword a stage, so where the 64 are
        // taken (or the lists' slots are) they stay static samplers.
        let cost: u32 = params
            .iter()
            .map(|p| match p.ParameterType {
                // SAFETY: the union's member of that parameter type.
                D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS => unsafe { p.Anonymous.Constants.Num32BitValues },
                D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE => 1,
                _ => 2,
            })
            .sum();
        let wanted = !stage_samplers.is_empty() && crate::descriptor::host::sampler_lists_wanted();
        let tables = wanted && cost + stage_samplers.len() as u32 <= 64;
        // A graphics pipeline whose constant buffers alone would leave its samplers static (made
        // anew in every run, never served from the driver's cache): made without them (`make`).
        let cbv_cost = 2 * bound.iter().map(|s| s.table_cbvs.len() as u32).sum::<u32>();
        if constant && !is_compute && wanted && !tables && cost - cbv_cost + stage_samplers.len() as u32 <= 64 {
            tracing::debug!(?shaders, "constant buffers: no room for the sampler tables with them");
            return Err(BuildOutcome::NoRoom);
        }
        for (at_stage, visibility, these) in stage_samplers {
            let Some(at) = tables.then(|| crate::descriptor::host::sampler_list(&these)).flatten() else {
                samplers.extend(these);
                continue;
            };
            ranges.push(Box::new(D3D12_DESCRIPTOR_RANGE1 {
                RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SAMPLER,
                NumDescriptors: these.len() as u32,
                BaseShaderRegister: 0,
                RegisterSpace: SAMPLER_SPACE,
                Flags: D3D12_DESCRIPTOR_RANGE_FLAG_NONE,
                OffsetInDescriptorsFromTableStart: 0,
            }));
            let range: *const D3D12_DESCRIPTOR_RANGE1 = &**ranges.last().expect("just pushed");
            bound[at_stage].sampler_table = Some((params.len() as u32, at));
            params.push(D3D12_ROOT_PARAMETER1 {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
                Anonymous: D3D12_ROOT_PARAMETER1_0 {
                    DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE1 { NumDescriptorRanges: 1, pDescriptorRanges: range },
                },
                ShaderVisibility: visibility,
            });
        }
        let (root, root_blob) = match root_signature(device, &params, &samplers, is_compute) {
            Ok(root) => root,
            Err(e) => {
                tracing::warn!(error = %e, ?shaders, "host root signature: refused");
                return Err(BuildOutcome::RootSignatureRefused);
            }
        };
        super::sampler_pin::observe(&samplers);
        // Own the exact variants selected above through all driver calls,
        // including both rectangle attempts and cached-blob retries.
        let dxils = if let Some(mut link) = link {
            if bound[0].pruned.is_some() {
                link.bytes[0] = bound[0].dxil_bytes().ok_or(BuildOutcome::MissingDxil)?;
            }
            link.bytes
        } else if let Some(bytes) = bound.iter().map(Stage::dxil_bytes).collect::<Option<Vec<_>>>() {
            bytes
        } else {
            tracing::warn!(?shaders, "host pipeline: shader DXIL unavailable");
            return Err(BuildOutcome::MissingDxil);
        };
        let code = |i: usize| {
            dxils.get(i).map_or(
                D3D12_SHADER_BYTECODE::default(),
                |bytes| D3D12_SHADER_BYTECODE {
                    pShaderBytecode: bytes.as_ptr().cast(),
                    BytecodeLength: bytes.len(),
                },
            )
        };
        super::blobs::label(describe_bound_stages(&bound));
        if is_compute {
            let desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
                // SAFETY: a borrowed pointer the description never releases.
                pRootSignature: unsafe { std::mem::transmute_copy(&root) },
                CS: code(0),
                ..Default::default()
            };
            let name = super::blobs::name("compute", &root_blob, &[&code_bytes(&code(0))], "");
            // Before the host compiles it: a crash in the driver's compiler
            // leaves this line without the "made" line after it.
            tracing::trace!(?shaders, "host pipeline: creating");
            let made = super::blobs::pipeline(
                device,
                &name,
                "compute",
                // SAFETY: the description points at live data; the cached
                // blob outlives the call.
                |cached| unsafe {
                    device.CreateComputePipelineState(&*with_cached(&desc, cached, |d, c| d.CachedPSO = c))
                },
            );
            let pso = match made {
                Ok(pso) => pso,
                Err(_) if super::blobs::passed_over() => return Err(BuildOutcome::PassedOver),
                Err(e) => {
                    tracing::warn!(error = %e, ?shaders, "host pipeline: refused");
                    log_messages();
                    return Err(BuildOutcome::Refused);
                }
            };
            tracing::trace!(?shaders, "host pipeline: made");
            crate::host::name(&pso, || format!("{shaders:?}"));
            // (Not for a program run once per console wave of its group (`USER_WAVE_PART`): a
            // second version made with another `LARP_WAVE_PARTS` would run a different number of
            // times or rows.)
            let part = larp_shader::native::RootType::Other(larp_shader::emit::USER_WAVE_PART);
            let stage = &bound[0];
            let unparted = !stage.source.uses_original() && !stage.translated().host.user_data.iter().any(|u| u.root == part);
            let second = unparted.then(|| crate::shader_replace::second(&stage.shader.hash)).flatten().filter(|bytes| {
                crate::shader_replace::second_fits(&code_bytes(&code(0)), bytes)
                    .inspect_err(|why| tracing::warn!(?shaders, why, "second shader version: left out, it does not fit"))
                    .is_ok()
            });
            let second = second.and_then(|bytes| {
                let cs = D3D12_SHADER_BYTECODE { pShaderBytecode: bytes.as_ptr().cast(), BytecodeLength: bytes.len() };
                let desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    // SAFETY: a borrowed pointer the description never releases.
                    pRootSignature: unsafe { std::mem::transmute_copy(&root) },
                    CS: cs,
                    ..Default::default()
                };
                let name = super::blobs::name("compute", &root_blob, &[&code_bytes(&cs)], "");
                super::blobs::label(format!("[compute {} (ab-second)]", stage.shader.hash));
                // SAFETY: the description points at live data; the cached blob outlives the call.
                super::blobs::pipeline(device, &name, "compute", |cached| unsafe {
                    device.CreateComputePipelineState(&*with_cached(&desc, cached, |d, c| d.CachedPSO = c))
                })
                .inspect_err(|e| tracing::warn!(error = %e, ?shaders, "second shader version: host pipeline refused"))
                .ok()
            });
            let rr_bypass = unparted
                .then(|| crate::shader_replace::rr_bypass(&stage.shader.hash))
                .flatten()
                .filter(|bypass| {
                    let translated = stage.translated();
                    crate::shader_replace::rr_bypass_fits(
                        &stage.shader.hash,
                        &code_bytes(&code(0)),
                        bypass,
                        &translated.host,
                        translated.replaced,
                        second.is_some(),
                    )
                        .inspect_err(|why| {
                            tracing::warn!(
                                hash = %stage.shader.hash,
                                why,
                                "Ray Reconstruction bypass (LARP_RR_BYPASS=1): left out, shader does not fit"
                            );
                        })
                        .is_ok()
                })
                .and_then(|bypass| {
                    let bytes = &bypass.bytes;
                    let cs = D3D12_SHADER_BYTECODE { pShaderBytecode: bytes.as_ptr().cast(), BytecodeLength: bytes.len() };
                    let desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
                        // SAFETY: a borrowed pointer the description never releases.
                        pRootSignature: unsafe { std::mem::transmute_copy(&root) },
                        CS: cs,
                        ..Default::default()
                    };
                    let name = super::blobs::name("compute", &root_blob, &[&code_bytes(&cs)], "");
                    super::blobs::label(format!("[compute {} (rr-bypass)]", stage.shader.hash));
                    // SAFETY: the description points at live data; the cached blob outlives the call.
                    super::blobs::pipeline(device, &name, "compute", |cached| unsafe {
                        device.CreateComputePipelineState(&*with_cached(&desc, cached, |d, c| d.CachedPSO = c))
                    })
                    .inspect(|_| {
                        crate::rr::note_bypass_pso_ready();
                        tracing::info!(
                            hash = %stage.shader.hash,
                            "Ray Reconstruction bypass (LARP_RR_BYPASS=1): one-tap compute PSO ready"
                        );
                    })
                    .inspect_err(|e| {
                        tracing::warn!(
                            error = %e,
                            hash = %stage.shader.hash,
                            "Ray Reconstruction bypass (LARP_RR_BYPASS=1): host pipeline refused"
                        );
                    })
                    .ok()
                });
            return Ok(HostPipeline {
                compute: true,
                mesh: false,
                pso,
                second,
                rr_bypass,
                alt: None,
                is_alt: false,
                root,
                stages: bound,
                name: format!("{shaders:?}"),
                slots: 0,
                inputs: Vec::new(),
                rects: false,
                state: String::new(),
                samples: 1,
                sample_mask: u32::MAX,
                quad_stage: false,
                card_name: Default::default(),
            });
        }
        let Some(g) = g else {
            refuse("graphics state not kept (plain description)", shaders);
            return Err(BuildOutcome::Refused);
        };
        let depth_bounds = if g.depth_bounds {
            if depth_bounds_supported {
                true
            } else {
                static SEEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                if SEEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 4 {
                    tracing::warn!(
                        "depth bounds test: a pipeline enables it and the host GPU does not support it, its draws pass \
                         at every depth"
                    );
                }
                false
            }
        } else {
            false
        };
        // The variant's sample mask: all enabled, the quad mask in its place.
        let sample_mask = if quad { u32::MAX } else { g.sample_mask };
        let state = if quad { format!("{} quad mask", g.describe()) } else { g.describe() };
        if is_mesh {
            // "triangles": the stream names its topology (`mesh_pipeline`).
            let name = super::blobs::name(
                "mesh triangles",
                &root_blob,
                &[&code_bytes(&code(0)), &code_bytes(&code(1))],
                &state,
            );
            // Before the host compiles it: a crash in the driver's compiler
            // leaves this line without the "made" line after it.
            tracing::trace!(?shaders, "host pipeline: creating");
            let pso = match mesh_pipeline(device, &root, code(0), code(1), g, sample_mask, depth_bounds, &name) {
                Ok(pso) => pso,
                // Its blob is on disk: not made now (`super::blobs::unless_on_disk`).
                Err(_) if super::blobs::passed_over() => return Err(BuildOutcome::PassedOver),
                Err(e) => {
                    tracing::warn!(error = %e, ?shaders, "host mesh pipeline: refused");
                    log_messages();
                    return Err(BuildOutcome::Refused);
                }
            };
            tracing::trace!(?shaders, "host mesh pipeline: made");
            crate::host::name(&pso, || format!("{shaders:?}"));
            return Ok(HostPipeline {
                compute: false,
                mesh: true,
                pso,
                second: None,
                rr_bypass: None,
                alt: None,
                is_alt: false,
                root,
                stages: bound,
                name: format!("{shaders:?}"),
                slots: 0,
                inputs: Vec::new(),
                rects: false,
                state: String::new(),
                samples: g.samples.Count.max(1),
                sample_mask: g.sample_mask,
                quad_stage: has_quad_stage,
                card_name: Default::default(),
            });
        }

        // A pipeline the title makes for rectangles gets a geometry stage
        // that completes each one from the three vertices the vertex
        // shader made. Without it (refused here or by the host) the draws
        // fall back on what `draw` does for rectangles.
        let mut rect_gs = None;
        if g.topology.0 == RECTANGLES {
            let vs = &dxils[0];
            match larp_shader::emit::rect_list_gs(vs, dxils.get(1).map(AsRef::as_ref)) {
                Ok(gs) => rect_gs = Some(gs),
                Err(e) => {
                    super::manifest::fallback();
                    tracing::warn!(error = %e, ?shaders, "rectangle geometry stage: not made, the draws fall back");
                }
            }
        }
        let mut desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
            // SAFETY: a borrowed pointer the description never releases.
            pRootSignature: unsafe { std::mem::transmute_copy(&root) },
            VS: code(0),
            PS: code(1),
            GS: rect_gs.as_ref().map_or(D3D12_SHADER_BYTECODE::default(), |gs| {
                D3D12_SHADER_BYTECODE {
                    pShaderBytecode: gs.as_ptr().cast(),
                    BytecodeLength: gs.len(),
                }
            }),
            BlendState: host_blend(&g.blend, &g.targets),
            SampleMask: sample_mask,
            RasterizerState: g.rasterizer,
            DepthStencilState: g.depth,
            InputLayout: D3D12_INPUT_LAYOUT_DESC {
                pInputElementDescs: g.inputs.as_ptr(),
                NumElements: g.inputs.len() as u32,
            },
            IBStripCutValue: g.strip_cut,
            // The console's rectangle and quad types draw as triangles on
            // the host (see `draw`).
            PrimitiveTopologyType: match g.topology.0 {
                RECTANGLES | QUADS => D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
                _ => g.topology,
            },
            NumRenderTargets: g.targets.NumRenderTargets,
            RTVFormats: g.targets.RTFormats,
            DSVFormat: g.depth_format,
            SampleDesc: g.samples,
            ..Default::default()
        };
        // A pipeline with the geometry stage has a name of its own on
        // disk; the others keep theirs.
        let name = |gs: Option<&Vec<u8>>| match gs {
            Some(gs) => super::blobs::name(
                "graphics rectangles",
                &root_blob,
                &[&code_bytes(&code(0)), &code_bytes(&code(1)), &gs[..]],
                &state,
            ),
            None => super::blobs::name(
                "graphics",
                &root_blob,
                &[&code_bytes(&code(0)), &code_bytes(&code(1))],
                &state,
            ),
        };
        let make = |desc: &D3D12_GRAPHICS_PIPELINE_STATE_DESC, name: &str| {
            if depth_bounds {
                return graphics_depth_bounds_pipeline(device, &root, desc, g.depth1(), name);
            }
            super::blobs::pipeline(
                device,
                name,
                "graphics",
                // SAFETY: the description points at live data; the cached
                // blob outlives the call.
                |cached| unsafe {
                    device.CreateGraphicsPipelineState(&*with_cached(desc, cached, |d, c| d.CachedPSO = c))
                },
            )
        };
        // Before the host compiles it: a crash in the driver's compiler
        // leaves this line without the "made" line after it.
        tracing::trace!(?shaders, "host pipeline: creating");
        let mut made = make(&desc, &name(rect_gs.as_ref()));
        if made.is_err() && super::blobs::passed_over() {
            // Its blob is on disk: not made now (`super::blobs::unless_on_disk`).
            return Err(BuildOutcome::PassedOver);
        }
        // SAFETY: query only. A removed device cannot retry without the GS.
        if let Err(ref e) = made
            && rect_gs.is_some()
            && !super::blobs::device_lost(e.code())
            && unsafe { device.GetDeviceRemovedReason() }.is_ok()
        {
            // The host refused the geometry stage: once more without it.
            tracing::warn!(?shaders, "host pipeline: refused with the rectangle geometry stage, made again without it");
            log_messages();
            super::manifest::fallback();
            desc.GS = D3D12_SHADER_BYTECODE::default();
            rect_gs = None;
            made = make(&desc, &name(None));
            if made.is_err() && super::blobs::passed_over() {
                return Err(BuildOutcome::PassedOver);
            }
        }
        let pso = match made {
            Ok(pso) => pso,
            Err(e) => {
                tracing::warn!(error = %e, ?shaders, "host pipeline: refused");
                log_messages();
                return Err(BuildOutcome::Refused);
            }
        };
        tracing::trace!(?shaders, "host pipeline: made");
        crate::host::name(&pso, || format!("{shaders:?}"));
        tracing::trace!(
            ?shaders,
            depth = ?g.depth,
            depth_bounds,
            dsv = g.depth_format.0,
            targets = ?&g.targets.RTFormats[..g.targets.NumRenderTargets.min(8) as usize],
            blend = ?g.blend.RenderTarget[0],
            cull = g.rasterizer.CullMode.0,
            "host pipeline: graphics state"
        );
        Ok(HostPipeline {
            compute: false,
            mesh: false,
            pso,
            second: None,
            rr_bypass: None,
            alt: None,
            is_alt: false,
            root,
            stages: bound,
            name: format!("{shaders:?}"),
            slots: g.slots(),
            inputs: g.elements(),
            rects: rect_gs.is_some(),
            samples: g.samples.Count.max(1),
            sample_mask: g.sample_mask,
            quad_stage: has_quad_stage,
            card_name: Default::default(),
            state: {
                let (d, r, b) = (&g.depth, &g.rasterizer, &g.blend.RenderTarget[0]);
                let face = |f: &D3D12_DEPTH_STENCILOP_DESC| {
                    format!(
                        "fail {} depth-fail {} pass {} func {}",
                        f.StencilFailOp.0, f.StencilDepthFailOp.0, f.StencilPassOp.0, f.StencilFunc.0
                    )
                };
                let bounds = if depth_bounds { " bounds true" } else { "" };
                format!(
                    "depth {} write {} func {}{bounds}; stencil {} read {:#x} write {:#x} front [{}] back [{}]; cull {} front-ccw {}; blend {} src {} dst {} op {} mask {:#x}",
                    d.DepthEnable.as_bool(),
                    d.DepthWriteMask.0,
                    d.DepthFunc.0,
                    d.StencilEnable.as_bool(),
                    d.StencilReadMask,
                    d.StencilWriteMask,
                    face(&d.FrontFace),
                    face(&d.BackFace),
                    r.CullMode.0,
                    r.FrontCounterClockwise.as_bool(),
                    b.BlendEnable.as_bool(),
                    b.SrcBlend.0,
                    b.DestBlend.0,
                    b.BlendOp.0,
                    b.RenderTargetWriteMask
                )
            },
        })
    }
}

/// Formats the selected stages with their bytecode origin (`replaced`,
/// `translated`, or `retry`) and variant flags for pipeline diagnostics and
/// crash reports.
fn describe_bound_stages(stages: &[Stage]) -> String {
    use std::fmt::Write;
    let mut out = String::from("[");
    for (i, stage) in stages.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        let origin = match stage.source {
            StageSource::Retry => "retry",
            StageSource::MeshOnlyExcluded => "translated",
            StageSource::Selected => {
                if stage.translated().replaced {
                    "replaced"
                } else {
                    "translated"
                }
            }
        };
        let _ = write!(out, "{} {} ({origin}", stage.shader.stage, stage.shader.hash);
        if stage.constant {
            out.push_str(",cb");
        }
        if stage.quad {
            out.push_str(",quad");
        }
        if stage.pruned.is_some() {
            out.push_str(",pruned");
        }
        out.push(')');
    }
    out.push(']');
    out
}

/// The host's cached pipeline in `cached` (none: an empty one), as a
/// description or a stream gives it at creation (`pipeline::blobs`).
fn cached_pso(cached: Option<&[u8]>) -> D3D12_CACHED_PIPELINE_STATE {
    cached.map_or(D3D12_CACHED_PIPELINE_STATE::default(), |bytes| D3D12_CACHED_PIPELINE_STATE {
        pCachedBlob: bytes.as_ptr().cast(),
        CachedBlobSizeInBytes: bytes.len(),
    })
}

/// A copy of `desc` with `cached` set in it by `set` (`pipeline::blobs`).
/// Bit for bit, and never dropped: the description's root signature is a
/// borrowed pointer that neither copy releases.
fn with_cached<D>(
    desc: &D,
    cached: Option<&[u8]>,
    set: impl FnOnce(&mut D, D3D12_CACHED_PIPELINE_STATE),
) -> std::mem::ManuallyDrop<D> {
    // SAFETY: a plain description; the copy is never dropped (above).
    let mut copy = std::mem::ManuallyDrop::new(unsafe { std::ptr::read(desc) });
    set(&mut copy, cached_pso(cached));
    copy
}

/// A stream subobject: its type, then its description, pointer-aligned.
#[repr(C, align(8))]
struct Sub<T>(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE, T);

fn stream_pipeline<S>(
    device: &ID3D12Device,
    stream: &mut S,
    name: &str,
    kind: &str,
) -> windows::core::Result<ID3D12PipelineState> {
    use windows::core::Interface;
    /// The stream with a cached pipeline after its subobjects
    /// (`pipeline::blobs`).
    #[repr(C)]
    struct Cached<S> {
        stream: std::mem::ManuallyDrop<S>,
        cached: Sub<D3D12_CACHED_PIPELINE_STATE>,
    }
    let desc = D3D12_PIPELINE_STATE_STREAM_DESC {
        SizeInBytes: size_of::<S>(),
        pPipelineStateSubobjectStream: std::ptr::from_mut(stream).cast(),
    };
    let device2 = device.cast::<ID3D12Device2>()?;
    super::blobs::pipeline(
        device,
        name,
        kind,
        |cached| match cached {
            // SAFETY: the stream holds whole subobjects pointing at live data.
            None => unsafe { device2.CreatePipelineState(&desc) },
            Some(_) => {
                let mut with = Cached {
                    // SAFETY: subobjects of plain data and borrowed
                    // pointers, copied bit for bit and never dropped.
                    stream: std::mem::ManuallyDrop::new(unsafe { std::ptr::read(&*stream) }),
                    cached: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_CACHED_PSO, cached_pso(cached)),
                };
                let desc = D3D12_PIPELINE_STATE_STREAM_DESC {
                    SizeInBytes: size_of::<Cached<S>>(),
                    pPipelineStateSubobjectStream: std::ptr::from_mut(&mut with).cast(),
                };
                // SAFETY: as above; the cached blob outlives the call.
                unsafe { device2.CreatePipelineState(&desc) }
            }
        },
    )
}

/// A graphics pipeline enabling the depth bounds test: `D3D12_GRAPHICS_PIPELINE_STATE_DESC`
/// has no field for `DepthBoundsTestEnable`, so it is created and loaded as a
/// pipeline-state stream with `DEPTH_STENCIL1`.
fn graphics_depth_bounds_pipeline(
    device: &ID3D12Device,
    root: &ID3D12RootSignature,
    d: &D3D12_GRAPHICS_PIPELINE_STATE_DESC,
    depth: D3D12_DEPTH_STENCIL_DESC1,
    name: &str,
) -> windows::core::Result<ID3D12PipelineState> {
    use windows::core::Interface;
    #[repr(C)]
    struct Stream {
        root: Sub<*mut std::ffi::c_void>,
        vs: Sub<D3D12_SHADER_BYTECODE>,
        ps: Sub<D3D12_SHADER_BYTECODE>,
        blend: Sub<D3D12_BLEND_DESC>,
        mask: Sub<u32>,
        raster: Sub<D3D12_RASTERIZER_DESC>,
        depth: Sub<D3D12_DEPTH_STENCIL_DESC1>,
        input: Sub<D3D12_INPUT_LAYOUT_DESC>,
        strip_cut: Sub<D3D12_INDEX_BUFFER_STRIP_CUT_VALUE>,
        topology: Sub<D3D12_PRIMITIVE_TOPOLOGY_TYPE>,
        targets: Sub<D3D12_RT_FORMAT_ARRAY>,
        dsv: Sub<DXGI_FORMAT>,
        samples: Sub<DXGI_SAMPLE_DESC>,
    }
    #[repr(C)]
    struct StreamGs {
        base: Stream,
        gs: Sub<D3D12_SHADER_BYTECODE>,
    }
    let targets = D3D12_RT_FORMAT_ARRAY {
        RTFormats: d.RTVFormats,
        NumRenderTargets: d.NumRenderTargets,
    };
    let base = Stream {
        root: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE, root.as_raw()),
        vs: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_VS, d.VS),
        ps: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PS, d.PS),
        blend: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_BLEND, d.BlendState),
        mask: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_MASK, d.SampleMask),
        raster: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RASTERIZER, d.RasterizerState),
        depth: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL1, depth),
        input: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_INPUT_LAYOUT, d.InputLayout),
        strip_cut: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_IB_STRIP_CUT_VALUE, d.IBStripCutValue),
        topology: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PRIMITIVE_TOPOLOGY, d.PrimitiveTopologyType),
        targets: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RENDER_TARGET_FORMATS, targets),
        dsv: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL_FORMAT, d.DSVFormat),
        samples: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_DESC, d.SampleDesc),
    };
    if d.GS.pShaderBytecode.is_null() {
        let mut stream = base;
        stream_pipeline(device, &mut stream, name, "graphics")
    } else {
        let mut stream = StreamGs {
            base,
            gs: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_GS, d.GS),
        };
        stream_pipeline(device, &mut stream, name, "graphics")
    }
}

/// A mesh pipeline from the title's graphics state: the pipeline-state
/// stream form (no input layout).
///
/// The stream names a triangle topology, which D3D12 does not need for a
/// mesh shader but the debug layer wants to agree with the shader (1323).
/// The translation makes triangle mesh shaders only (`mesh_prologue`
/// refuses others).
fn mesh_pipeline(
    device: &ID3D12Device,
    root: &ID3D12RootSignature,
    ms: D3D12_SHADER_BYTECODE,
    ps: D3D12_SHADER_BYTECODE,
    g: &GraphicsState,
    sample_mask: u32,
    depth_bounds: bool,
    name: &str,
) -> windows::core::Result<ID3D12PipelineState> {
    use windows::core::Interface;
    #[repr(C)]
    struct Stream<D> {
        root: Sub<*mut std::ffi::c_void>,
        ms: Sub<D3D12_SHADER_BYTECODE>,
        ps: Sub<D3D12_SHADER_BYTECODE>,
        blend: Sub<D3D12_BLEND_DESC>,
        mask: Sub<u32>,
        raster: Sub<D3D12_RASTERIZER_DESC>,
        depth: Sub<D>,
        targets: Sub<D3D12_RT_FORMAT_ARRAY>,
        dsv: Sub<DXGI_FORMAT>,
        samples: Sub<DXGI_SAMPLE_DESC>,
        topology: Sub<D3D12_PRIMITIVE_TOPOLOGY_TYPE>,
    }
    let build = |depth: Sub<_>| {
        let mut stream = Stream {
            root: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE, root.as_raw()),
            ms: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_MS, ms),
            ps: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PS, ps),
            blend: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_BLEND, host_blend(&g.blend, &g.targets)),
            mask: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_MASK, sample_mask),
            raster: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RASTERIZER, g.rasterizer),
            depth,
            targets: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RENDER_TARGET_FORMATS, g.targets),
            dsv: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL_FORMAT, g.depth_format),
            samples: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_DESC, g.samples),
            topology: Sub(
                D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PRIMITIVE_TOPOLOGY,
                D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
            ),
        };
        stream_pipeline(device, &mut stream, name, "mesh")
    };
    if depth_bounds {
        let mut stream = Stream {
            root: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE, root.as_raw()),
            ms: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_MS, ms),
            ps: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PS, ps),
            blend: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_BLEND, host_blend(&g.blend, &g.targets)),
            mask: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_MASK, sample_mask),
            raster: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RASTERIZER, g.rasterizer),
            depth: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL1, g.depth1()),
            targets: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RENDER_TARGET_FORMATS, g.targets),
            dsv: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL_FORMAT, g.depth_format),
            samples: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_DESC, g.samples),
            topology: Sub(
                D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PRIMITIVE_TOPOLOGY,
                D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
            ),
        };
        stream_pipeline(device, &mut stream, name, "mesh")
    } else {
        build(Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL, g.depth))
    }
}

/// The bytes of shader code (none for an absent stage).
fn code_bytes(code: &D3D12_SHADER_BYTECODE) -> Vec<u8> {
    if code.pShaderBytecode.is_null() {
        return Vec::new();
    }
    // SAFETY: a translation's own bytes, alive while its shader is.
    unsafe { std::slice::from_raw_parts(code.pShaderBytecode.cast::<u8>(), code.BytecodeLength) }.to_vec()
}

pub(super) fn serialize_root_signature(
    params: &[D3D12_ROOT_PARAMETER1],
    samplers: &[D3D12_STATIC_SAMPLER_DESC],
    compute: bool,
) -> windows::core::Result<Vec<u8>> {
    let input = if compute {
        D3D12_ROOT_SIGNATURE_FLAG_NONE
    } else {
        D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT
    };
    let desc = D3D12_VERSIONED_ROOT_SIGNATURE_DESC {
        Version: windows::Win32::Graphics::Direct3D12::D3D_ROOT_SIGNATURE_VERSION_1_1,
        Anonymous: D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 {
            Desc_1_1: D3D12_ROOT_SIGNATURE_DESC1 {
                NumParameters: params.len() as u32,
                pParameters: params.as_ptr(),
                NumStaticSamplers: samplers.len() as u32,
                pStaticSamplers: samplers.as_ptr(),
                Flags: input
                    | D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED
                    | D3D12_ROOT_SIGNATURE_FLAG_SAMPLER_HEAP_DIRECTLY_INDEXED,
            },
        },
    };
    // SAFETY: the description points at live arrays; the blob is read in
    // full before it is released.
    unsafe {
        let mut blob: Option<ID3DBlob> = None;
        let mut error: Option<ID3DBlob> = None;
        if let Err(e) = D3D12SerializeVersionedRootSignature(&desc, &mut blob, Some(&mut error)) {
            if let Some(error) = error {
                let text = std::slice::from_raw_parts(
                    error.GetBufferPointer().cast::<u8>(),
                    error.GetBufferSize(),
                );
                tracing::warn!("host root signature: not serialized: {}", String::from_utf8_lossy(text));
            }
            return Err(e);
        }
        let blob = blob.ok_or_else(windows::core::Error::empty)?;
        let bytes =
            std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize());
        Ok(bytes.to_vec())
    }
}

fn root_signature(
    device: &ID3D12Device,
    params: &[D3D12_ROOT_PARAMETER1],
    samplers: &[D3D12_STATIC_SAMPLER_DESC],
    compute: bool,
) -> windows::core::Result<(ID3D12RootSignature, Vec<u8>)> {
    let bytes = serialize_root_signature(params, samplers, compute)?;
    let key = (windows::core::Interface::as_raw(device) as usize, bytes);
    let roots = ROOTS.get_or_init(|| Roots(std::sync::Mutex::new(std::collections::HashMap::new())));
    // Made under the map's lock, so each is made once: a few hundred
    // in a run, against a lookup for every pipeline.
    let mut map = roots.0.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(root) = map.get(&key) {
        return Ok((root.clone(), key.1));
    }
    // SAFETY: the serialized signature stays alive through creation.
    let root: ID3D12RootSignature = unsafe { device.CreateRootSignature(0, &key.1)? };
    map.insert(key.clone(), root.clone());
    Ok((root, key.1))
}

/// The host root signatures made, by device and serialized bytes: the
/// title's tens of thousands of pipelines have a few hundred distinct ones,
/// and each is made once instead of once per pipeline. Equal bytes are an
/// equal layout, so pipelines that share one bind the same parameters (the
/// draws' argument cache compares values, not root signatures). Entries are
/// never removed: the map holds a reference to each signature for the
/// process's life, a pipeline holds its own, and a signature holds its
/// device, so no device address in a key can be reused by another device.
struct Roots(std::sync::Mutex<std::collections::HashMap<(usize, Vec<u8>), ID3D12RootSignature>>);
// SAFETY: D3D12 objects are free-threaded; the map is behind its lock.
unsafe impl Send for Roots {}
// SAFETY: as above.
unsafe impl Sync for Roots {}
static ROOTS: std::sync::OnceLock<Roots> = std::sync::OnceLock::new();

#[cfg(test)]
mod replacement_fallback_tests {
    use super::*;
    use larp_shader::{HwStage, emit::{HostShader, UserData}};
    use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
    use windows::core::s;

    fn host_shader(stage: HwStage, dxil: Vec<u8>, user_data_count: u32) -> HostShader {
        HostShader {
            stage,
            dxil,
            user_data: (0..user_data_count)
                .map(|i| UserData {
                    index: i,
                    root: larp_shader::RootType::Table,
                    slot: 0,
                    dword: i,
                })
                .collect(),
            samplers: Vec::new(),
            static_samplers: Vec::new(),
            root_cbvs: Vec::new(),
            root_srvs: Vec::new(),
            root_uavs: Vec::new(),
            root_indexed_views: Vec::new(),
            half_views: Vec::new(),
            half_accesses: 0,
            lds_meetings: [0; 2],
            table_cbvs: Vec::new(),
            constant_reads: Vec::new(),
            slot_views: Vec::new(),
        }
    }

    fn translated(stage: HwStage, dxil: Vec<u8>, user_data_count: u32, replaced: bool) -> Translated {
        Translated {
            host: host_shader(stage, Vec::new(), user_data_count),
            dxil: std::sync::Mutex::new(super::super::DxilSlot::Pinned(dxil.into())),
            used: Vec::new(),
            stores: false,
            stores_by_address: false,
            stores_images: false,
            threads: None,
            replaced,
            mesh_only: false,
        }
    }

    #[test]
    fn repacked_pixel_uses_original_only_for_vertex_pipelines() {
        let mut moved = translated(HwStage::Ps, vec![1], 0, true);
        moved.mesh_only = true;
        let ps = Shader::for_test("pixel", "01", moved, Some(translated(HwStage::Ps, vec![2], 1, false)));
        let vertex = StageSource::select(&ps, false, false);
        assert!(vertex.uses_original());
        assert_ne!(vertex, StageSource::Retry, "offline warming must count this as a successful first attempt");
        assert!(!linked_translation(&ps, false, false, false).unwrap().replaced);
        assert!(linked_translation(&ps, false, false, true).unwrap().replaced);
        let same = Shader::for_test("pixel", "02", translated(HwStage::Ps, vec![3], 0, true), None);
        assert_eq!(StageSource::select(&same, false, false), StageSource::Selected);
        assert_eq!(StageSource::select(&same, false, true), StageSource::Retry);
    }

    #[test]
    fn mesh_link_replans_on_replacement_retry_and_keys_the_selected_bytes() {
        use crate::shader_replace::tests::{make_dxbc, make_sig_part};
        use larp_shader::FourCC;
        let packed = ("LARP_PACKED", 3, 0, 1, 3, 0x0f);
        let first = ("TEXCOORD", 0, 0, 3, 1, 0x03);
        let second = ("TEXCOORD", 1, 0, 3, 2, 0x03);
        let ms = make_dxbc(&[(FourCC::OSG1, &make_sig_part(&[first, second, packed]))]);
        let requested = make_dxbc(&[(FourCC::ISG1, &make_sig_part(&[first, packed]))]);
        let original = make_dxbc(&[(FourCC::ISG1, &make_sig_part(&[second, packed]))]);
        let mesh = Shader::for_test("mesh", "01", translated(HwStage::Ms, ms, 0, false), None);
        let pixel = Shader::for_test(
            "pixel", "02", translated(HwStage::Ps, requested, 0, true),
            Some(translated(HwStage::Ps, original, 0, false)),
        );
        let link = |fallbacks| MeshLink::new(&mesh, Some((&pixel, false)), false, fallbacks).unwrap();
        let mut a = link(None);
        let b = link(Some(&[false, true]));
        let digest = |l: &MeshLink| {
            let mut h = blake3::Hasher::new();
            l.hash_into(&mut h);
            h.finalize()
        };
        assert_ne!(a.plan.as_ref().unwrap().live.digest, b.plan.as_ref().unwrap().live.digest);
        assert_eq!(a.plan.as_ref().unwrap().dropped, 1);
        assert_eq!(b.plan.as_ref().unwrap().dropped, 1);
        let before = digest(&a);
        assert_ne!(before, digest(&b));
        a.bytes[1] = b.bytes[1].clone();
        assert_ne!(before, digest(&a), "same live set, different linked bytecode");
        assert_ne!(digest(&a), digest(&b), "same bytecode, different live set");
        let depth = MeshLink::new(&mesh, None, false, None).unwrap();
        assert_eq!(depth.plan.unwrap().dropped, 3);
        let invalid = Shader::for_test("pixel", "03", translated(HwStage::Ps, vec![], 0, false), None);
        assert!(MeshLink::new(&mesh, Some((&invalid, false)), false, None).unwrap().plan.is_none());
    }

    #[test]
    fn quad_mask_without_pixel_uses_fallback_vertex_translation() {
        let replaced_dxil = vec![1, 2, 3];
        let fallback_dxil = vec![4, 5, 6];
        let vertex = Shader::for_test(
            "vertex",
            "0000000000000001",
            translated(HwStage::Vs, replaced_dxil.clone(), 0, true),
            Some(translated(HwStage::Vs, fallback_dxil.clone(), 0, false)),
        );
        assert_eq!(
            super::super::quad_mask_source(&vertex, false).unwrap().as_ref(),
            replaced_dxil
        );
        assert_eq!(
            super::super::quad_mask_source(&vertex, true).unwrap().as_ref(),
            fallback_dxil
        );
        assert!(!should_retry_without_replacement(false, true));
        assert!(!should_retry_without_replacement(true, false));
        assert!(should_retry_without_replacement(true, true));
    }

    #[test]
    fn refused_replacement_falls_back_to_translated_stage_on_healthy_device() {
        let mut device: Option<ID3D12Device> = None;
        // SAFETY: plain device creation on the default adapter.
        if unsafe { D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut device) }.is_err() {
            eprintln!("no D3D12 device: skipped");
            return;
        }
        let device = device.expect("device");
        let vs_code = crate::host::compile(
            "struct Out { float4 pos : SV_Position; float2 uv : TEXCOORD0; };
             Out main(uint id : SV_VertexID) {
                 Out o; o.pos = float4(0, 0, 0, 1); o.uv = float2(0, 0); return o;
             }",
            s!("main"),
            s!("vs_5_1"),
        )
        .expect("vs");
        let ps_original = crate::host::compile(
            "float4 main(float4 pos : SV_Position, float2 uv : TEXCOORD0) : SV_Target {
                 return float4(uv, 0, 1);
             }",
            s!("main"),
            s!("ps_5_1"),
        )
        .expect("ps_original");
        let ps_mismatched = crate::host::compile(
            "float4 main(float4 pos : SV_Position, float2 uv : TEXCOORD1) : SV_Target {
                 return float4(uv, 0, 1);
             }",
            s!("main"),
            s!("ps_5_1"),
        )
        .expect("ps_mismatched");

        let vs = Shader::for_test("vertex", "0000000000000001", translated(HwStage::Vs, vs_code.clone(), 0, false), None);
        let ps = Shader::for_test(
            "pixel",
            "0000000000000002",
            translated(HwStage::Ps, ps_mismatched.clone(), 0, true),
            Some(translated(HwStage::Ps, ps_original.clone(), 1, false)),
        );

        let mut g = GraphicsState::default();
        g.topology = D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE;
        g.depth.DepthEnable = false.into();
        g.depth.DepthWriteMask = D3D12_DEPTH_WRITE_MASK_ZERO;
        g.targets.NumRenderTargets = 1;
        g.targets.RTFormats[0] = DXGI_FORMAT_R8G8B8A8_UNORM;

        let fallback_pso = HostPipeline::make_on(
            &device,
            false,
            false,
            || {},
            &[vs.clone(), ps.clone()],
            Some(&g),
            false,
            false,
        )
        .expect("healthy device should fall back to translated PS after replacement is refused");
        let fallback_blob = super::super::blobs::take_last_name().expect("fallback blob name");

        assert_eq!(fallback_pso.stages[1].source, StageSource::Retry);
        assert!(!fallback_pso.stages[1].translated().replaced);
        assert_eq!(fallback_pso.stages[1].dxil_bytes().unwrap().as_ref(), ps_original);
        assert_eq!(fallback_pso.stages[1].user_data, Some((0, 4)));
        assert!(!fallback_pso.stages[1].heap_structures);
        let cached_fallback = ps.translate_unreplaced(false).expect("fallback translation cached on Shader");
        assert!(std::ptr::eq(fallback_pso.stages[1].translated(), cached_fallback));

        let original_sample_mask = g.sample_mask;
        g.sample_mask ^= 1;
        let repeated_pso = HostPipeline::make_on(
            &device,
            false,
            false,
            || {},
            &[vs.clone(), ps.clone()],
            Some(&g),
            false,
            false,
        )
        .expect("second PSO should reuse the cached fallback translation");
        assert!(std::ptr::eq(cached_fallback, repeated_pso.stages[1].translated()));
        g.sample_mask = original_sample_mask;

        let direct_ps = Shader::for_test(
            "pixel",
            "0000000000000002",
            translated(HwStage::Ps, ps_original.clone(), 1, false),
            None,
        );
        let _direct_pso = HostPipeline::make_on(
            &device,
            false,
            false,
            || {},
            &[vs, direct_ps],
            Some(&g),
            false,
            false,
        )
        .expect("direct unreplaced PS builds");
        let direct_blob = super::super::blobs::take_last_name().expect("direct blob name");
        assert_eq!(fallback_blob, direct_blob, "fallback must use the translated stage's blob identity");

        let unreplaced_ps = Shader::for_test(
            "pixel",
            "0000000000000003",
            translated(HwStage::Ps, ps_mismatched, 0, false),
            None,
        );
        let refused = HostPipeline::make_on(
            &device,
            false,
            false,
            || {},
            &[
                Shader::for_test("vertex", "0000000000000001", translated(HwStage::Vs, vs_code, 0, false), None),
                unreplaced_ps.clone(),
            ],
            Some(&g),
            false,
            false,
        );
        assert!(refused.is_none());
        assert!(unreplaced_ps.unreplaced.get().is_none(), "unreplaced mismatch must not attempt a fallback translation");
    }
}
