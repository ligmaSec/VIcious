//! Optional graphics-queue drain for the fed heap. Use structured root
//! descriptors like CARD_COMPARE_WIDE, with no title descriptor heap.

mod plan;

use super::*;
use crate::heapfeed::Queued;
use crate::staging::Staging;
use plan::{ScatterMode, Tile};

fn mode() -> ScatterMode {
    static MODE: OnceLock<ScatterMode> = OnceLock::new();
    *MODE.get_or_init(|| ScatterMode::parse(std::env::var("LARP_HEAP_SCATTER").ok().as_deref()))
}

pub(crate) fn heap_on_graphics() -> bool {
    mode() != ScatterMode::Off
}

const SOURCE: &str = r#"
cbuffer Constants : register(b0) { uint tile_base; };
StructuredBuffer<uint> src : register(t0);
StructuredBuffer<uint4> tiles : register(t1);
RWStructuredBuffer<uint> dst : register(u0);

[numthreads(64, 1, 1)]
void main(uint3 group : SV_GroupID, uint lane : SV_GroupIndex) {
    uint4 tile = tiles[tile_base + group.x];
    [unroll]
    for (uint j = 0; j < 4; ++j) {
        uint i = lane + 64 * j;
        if (i < tile.z)
            dst[tile.y + i] = src[tile.x + i];
    }
}
"#;

pub(super) struct Pipeline {
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
    staging: Mutex<Staging>,
}

pub(super) fn init(device: &ID3D12Device) -> Option<Pipeline> {
    let requested = mode();
    let pipeline = match requested {
        ScatterMode::Off | ScatterMode::Copy => None,
        _ => match Pipeline::new(device) {
            Ok(pipeline) => Some(pipeline),
            Err(e) => {
                tracing::warn!(error = %e, "fed heap scatter unavailable, using graphics copies");
                None
            }
        },
    };
    let active = requested.active(pipeline.is_some());
    tracing::info!(target: "larp_gpu::host", "fed heap uploads (LARP_HEAP_SCATTER={active:?})");
    pipeline
}

impl Pipeline {
    fn new(device: &ID3D12Device) -> windows::core::Result<Self> {
        let code = compile(
            SOURCE,
            windows::core::s!("main"),
            windows::core::s!("cs_5_1"),
        )?;
        let root = root_signature_from_params(
            device,
            &[
                root_param_constants(0, 1),
                root_param_descriptor(D3D12_ROOT_PARAMETER_TYPE_SRV, 0),
                root_param_descriptor(D3D12_ROOT_PARAMETER_TYPE_SRV, 1),
                root_param_descriptor(D3D12_ROOT_PARAMETER_TYPE_UAV, 0),
            ],
        )?;
        // SAFETY: the root signature and bytecode live through PSO creation.
        let pso = unsafe {
            device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                CS: D3D12_SHADER_BYTECODE {
                    pShaderBytecode: code.as_ptr().cast(),
                    BytecodeLength: code.len(),
                },
                ..Default::default()
            })?
        };
        Ok(Self {
            root,
            pso,
            staging: Mutex::new(Staging::new("fed heap scatter tiles", |_, _| {})),
        })
    }

    fn upload(&self, tiles: &[Tile], number: u64) -> Option<u64> {
        let bytes = size_of_val(tiles) as u64;
        if bytes > u32::MAX as u64 {
            return None;
        }
        let lock = || self.staging.lock().unwrap_or_else(|e| e.into_inner());
        let mut staging = lock();
        let piece = match staging.cut(bytes) {
            Ok(piece) => piece,
            Err(want) => {
                drop(staging);
                let made = want.make()?;
                staging = lock();
                staging.cut_with(bytes, made).ok()?
            }
        };
        staging.taken(piece.arena, number);
        let gone = staging.trim(1);
        drop(staging);
        drop(gone);
        // SAFETY: the entire piece is ours through this submission. The
        // submission lock excludes another drain while it is being filled.
        let address = unsafe {
            std::ptr::copy_nonoverlapping(tiles.as_ptr().cast::<u8>(), piece.data, bytes as usize);
            piece.buffer.GetGPUVirtualAddress() + piece.offset
        };
        if piece.arena.is_none() {
            retire(piece.buffer);
        }
        Some(address)
    }
}

impl Host {
    pub(crate) fn graphics_heap_send(&self, number: u64, queued: &[Queued], heap: &ID3D12Resource) {
        let get = |i: usize| {
            let q = &queued[i];
            (q.buffer.as_raw() as usize, q.offset, q.at, q.len)
        };
        let pipeline = self.heap_scatter.as_ref();
        let active = mode().active(pipeline.is_some());
        let (mut runs, tiles) = plan::plan(active, queued.len(), get);
        let scatter = pipeline
            .filter(|_| !tiles.is_empty())
            .and_then(|p| p.upload(&tiles, number).map(|address| (p, address)));
        if !tiles.is_empty() && scatter.is_none() {
            tracing::warn!(
                "fed heap scatter metadata unavailable, using graphics copies for this submission"
            );
            (runs, _) = plan::plan(ScatterMode::Copy, queued.len(), get);
        }

        // The regular sends_signal after this drain orders compute behind
        // this list too. Keep its ExecuteCommandLists boundary for aliases.
        self.graphics_send(crate::queues::SEND_COPIES, |_| false);
        let Some((lease, list)) = self.small_list() else {
            fail(format_args!("no graphics list for fed heap uploads"));
        };
        crate::cardzones::layer(&list, true, "layer: fed heap uploads");
        let (mut copies, mut bytes) = (0, 0);
        // SAFETY: the feed keeps the heap for the run, take_for_send marks
        // staging arenas taken by number, and send retires standalone sources.
        let sent = unsafe {
            crate::submitzones::host(|| -> windows::core::Result<()> {
                if let Some((p, address)) = scatter {
                    list.SetComputeRootSignature(&p.root);
                    list.SetPipelineState(&p.pso);
                    list.SetComputeRootShaderResourceView(2, address);
                    list.SetComputeRootUnorderedAccessView(3, heap.GetGPUVirtualAddress());
                }
                for run in runs {
                    // Prior readers before the first run, then WAW across
                    // runs. Only disjoint tiles execute without a barrier.
                    crate::barriers::sync_on(&list)?;
                    for group in &run.groups {
                        list.SetComputeRootShaderResourceView(
                            1,
                            queued[group.first].buffer.GetGPUVirtualAddress(),
                        );
                        for (base, count) in group.dispatches() {
                            list.SetComputeRoot32BitConstant(0, base, 0);
                            list.Dispatch(count, 1, 1);
                        }
                    }
                    if !run.groups.is_empty() && !run.copies.is_empty() {
                        crate::barriers::sync_on(&list)?;
                    }
                    for (i, len) in run.copies {
                        let q = &queued[i];
                        list.CopyBufferRegion(heap, q.at, &q.buffer, q.offset, len);
                        copies += 1;
                        bytes += len;
                    }
                }
                crate::barriers::sync_on(&list)?;
                crate::cardzones::layer_close(&list);
                list.Close()?;
                self.queues[crate::queues::GRAPHICS].ExecuteCommandLists(&[Some(list.cast()?)]);
                Ok(())
            })
        };
        if let Err(e) = sent {
            fail(format_args!(
                "fed heap uploads could not be sent on the graphics queue ({e})"
            ));
        }
        if copies != 0 {
            crate::transfer_stats::internal_copy(copies, bytes);
        }
        self.card_sent(crate::queues::GRAPHICS);
        keep_small(number, (lease, list), Vec::new());
    }
}
