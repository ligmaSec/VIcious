//! Optional graphics or dedicated compute drain for the fed heap. Use structured root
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
    mode().on_graphics()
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
    asynchronous: Option<UploadQueue>,
}

pub(super) fn init(device: &ID3D12Device) -> Option<Pipeline> {
    let requested = mode();
    let pipeline = match requested {
        ScatterMode::Off | ScatterMode::Copy => None,
        _ => match Pipeline::new(device) {
            Ok(pipeline) => Some(pipeline),
            Err(e) => {
                tracing::warn!(error = %e, "fed heap scatter unavailable, falling back to copies");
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
            asynchronous: mode()
                .on_compute()
                .then(|| UploadQueue::new(device))
                .transpose()?,
        })
    }

    fn upload(&self, tiles: &[Tile], number: u64) -> Option<(u64, Option<ID3D12Resource>)> {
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
        // An early send has no STARTED submission to retire against.
        Some((address, piece.arena.is_none().then_some(piece.buffer)))
    }
}

/// The title's two queues both run DIRECT lists. Neither is the upload queue.
struct UploadQueue {
    queue: ID3D12CommandQueue,
    fence: ID3D12Fence,
    state: Mutex<UploadState>,
}

#[derive(Default)]
struct UploadState {
    sent: u64,
    // Last fence values waited on in each direction, per title queue.
    readers: [u64; 2],
    waited: [u64; 2],
    in_flight: std::collections::VecDeque<Upload>,
    free: Vec<(ID3D12CommandAllocator, ID3D12GraphicsCommandList7)>,
}

struct Upload {
    at: u64,
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList7,
    // Only standalone sources and tile tables need explicit retention.
    held: Vec<ID3D12Resource>,
}

impl UploadQueue {
    fn new(device: &ID3D12Device) -> windows::core::Result<Self> {
        // SAFETY: plain creation on the host device.
        unsafe {
            let queue = device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_COMPUTE,
                ..Default::default()
            })?;
            let fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
            Ok(Self {
                queue,
                fence,
                state: Mutex::default(),
            })
        }
    }

    fn completed(&self) -> u64 {
        // SAFETY: query only, with the upload fence alive.
        let done = unsafe { self.fence.GetCompletedValue() };
        if done == u64::MAX {
            fail(format_args!("device removed during fed heap upload"));
        }
        done
    }

    /// Only the upload fence governs standalone resources and list reuse.
    /// Never acquire the submission lock or release COM objects under state.
    fn reap(&self) {
        const MAX_FREE: usize = 32;
        let done = self.completed();
        let mut held = Vec::new();
        let mut excess = Vec::new();
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while state.in_flight.front().is_some_and(|u| u.at <= done) {
            let upload = state.in_flight.pop_front().unwrap();
            if !upload.held.is_empty() {
                held.push(upload.held);
            }
            let pair = (upload.allocator, upload.list);
            if state.free.len() < MAX_FREE {
                state.free.push(pair);
            } else {
                excess.push(pair);
            }
        }
        drop(state);
        drop(held);
        drop(excess);
    }

    /// Called only under Host::submitted, even for early drains. Like COPY,
    /// async and async-all overlap prior title work. This relies on the title
    /// separating frame-heap lifetimes and the feed excluding cards_own ranges.
    /// Only async-sync waits for prior readers, using already queued signals.
    /// Both title queues still wait for our uploads before consuming them.
    fn send(
        &self,
        host: &Host,
        number: u64,
        queued: &[Queued],
        heap: &ID3D12Resource,
    ) -> windows::core::Result<()> {
        self.reap();
        let free = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .free
            .pop();
        let (allocator, list) = if let Some((allocator, list)) = free {
            // SAFETY: the last use of this pair is complete.
            unsafe {
                allocator.Reset()?;
                list.Reset(&allocator, None)?;
            }
            (allocator, list)
        } else {
            let kind = D3D12_COMMAND_LIST_TYPE_COMPUTE;
            // SAFETY: fresh allocator and matching list type.
            unsafe {
                let allocator: ID3D12CommandAllocator = host.device.CreateCommandAllocator(kind)?;
                let list = host.device.CreateCommandList(0, kind, &allocator, None)?;
                (allocator, list)
            }
        };
        let table = host.record_heap(number, queued, heap, &list)?;
        let mut held = Vec::new();
        held.extend(table);
        held.extend(
            queued
                .iter()
                .filter(|q| q.arena.is_none())
                .map(|q| q.buffer.clone()),
        );
        // SAFETY: the feed holds the heap for the run. Both staging arenas
        // are pinned by number (the NEXT submission for early drains).
        // Neither can recycle until that submission waits for us and lands.
        unsafe {
            list.Close()?;
            let lists = [Some(list.cast()?)];
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if host.async_heap_sync_enabled() {
                for (i, reader) in state.readers.iter_mut().enumerate() {
                    let prior = host.signalled[i].load(Ordering::Acquire);
                    if prior > *reader {
                        self.queue.Wait(&host.fences[i], prior)?;
                        *reader = prior;
                    }
                }
            }
            self.queue.ExecuteCommandLists(&lists);
            state.sent += 1;
            let at = state.sent;
            state.in_flight.push_back(Upload {
                at,
                allocator,
                list,
                held,
            });
            self.queue.Signal(&self.fence, at)?;
        }
        Ok(())
    }
}

impl Host {
    fn heap_queue(&self) -> Option<&UploadQueue> {
        self.heap_scatter.as_ref()?.asynchronous.as_ref()
    }

    pub(super) fn async_heap_sync_enabled(&self) -> bool {
        mode().active(self.heap_scatter.is_some()) == ScatterMode::AsyncSync
    }

    pub(super) fn reap_heap_uploads(&self) {
        if let Some(queue) = self.heap_queue() {
            queue.reap();
        }
    }

    /// Non-blocking snapshot of the async heap upload queue's fence progress
    /// for 10 s card-wait stall diagnostics (`try_lock` so it cannot deadlock).
    #[cfg(not(feature = "diagnostics"))]
    pub(super) fn heap_upload_wait_snapshot(&self) -> Option<(u64, Option<(u64, [u64; 2], [u64; 2], usize)>)> {
        let upload = self.heap_queue()?;
        // SAFETY: plain fence completion query; never panics on device removal.
        let done = unsafe { upload.fence.GetCompletedValue() };
        let state = upload
            .state
            .try_lock()
            .ok()
            .map(|s| (s.sent, s.readers, s.waited, s.in_flight.len()));
        Some((done, state))
    }

    pub(crate) fn heap_upload_mode(&self) -> &'static str {
        match mode().active(self.heap_scatter.is_some()) {
            ScatterMode::Off => "copy queue",
            ScatterMode::Copy => "graphics queue (copies)",
            ScatterMode::Hybrid => "graphics queue (hybrid scatter)",
            ScatterMode::All => "graphics queue (all eligible spans scattered)",
            ScatterMode::Async => "dedicated compute queue (hybrid scatter)",
            ScatterMode::AsyncAll => "dedicated compute queue (all eligible spans scattered)",
            ScatterMode::AsyncSync => "dedicated compute queue (serialized hybrid scatter)",
        }
    }

    pub(crate) fn async_heap_send(
        &self,
        number: u64,
        queued: &[Queued],
        heap: &ID3D12Resource,
    ) -> bool {
        let Some(queue) = self.heap_queue() else {
            return false;
        };
        if let Err(e) = crate::submitzones::host(|| queue.send(self, number, queued, heap)) {
            fail(format_args!("fed heap compute upload failed ({e})"));
        }
        true
    }

    /// The queue fence and separate ExecuteCommandLists scopes cover all
    /// views, including placed aliases. No DIRECT barrier/list is needed.
    pub(super) fn behind_heap(&self, queue: usize) {
        let Some(upload) = self.heap_queue() else {
            return;
        };
        let mut state = upload.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.sent <= state.waited[queue] {
            return;
        }
        if upload.completed() < state.sent {
            // SAFETY: the upload signal is already on its queue.
            if let Err(e) = unsafe { self.queues[queue].Wait(&upload.fence, state.sent) } {
                fail(format_args!(
                    "a host queue could not wait for fed heap uploads ({e})"
                ));
            }
        }
        state.waited[queue] = state.sent;
    }

    pub(crate) fn graphics_heap_send(&self, number: u64, queued: &[Queued], heap: &ID3D12Resource) {
        self.graphics_send(crate::queues::SEND_COPIES, |_| false);
        let Some((lease, list)) = self.small_list() else {
            fail(format_args!("no graphics list for fed heap uploads"));
        };
        crate::cardzones::layer(&list, true, "layer: fed heap uploads");
        let sent = crate::submitzones::host(|| -> windows::core::Result<()> {
            if let Some(table) = self.record_heap(number, queued, heap, &list.cast()?)? {
                retire(table);
            }
            crate::cardzones::layer_close(&list);
            // SAFETY: the regular sends_signal orders the other title
            // queue behind this list. Keep the Execute boundary for aliases.
            unsafe {
                list.Close()?;
                self.queues[crate::queues::GRAPHICS].ExecuteCommandLists(&[Some(list.cast()?)]);
            }
            Ok(())
        });
        if let Err(e) = sent {
            fail(format_args!("fed heap graphics upload failed ({e})"));
        }
        self.card_sent(crate::queues::GRAPHICS);
        keep_small(number, (lease, list), Vec::new());
    }

    fn record_heap(
        &self,
        number: u64,
        queued: &[Queued],
        heap: &ID3D12Resource,
        list: &ID3D12GraphicsCommandList7,
    ) -> windows::core::Result<Option<ID3D12Resource>> {
        let get = |i: usize| {
            let q = &queued[i];
            (q.buffer.as_raw() as usize, q.offset, q.at, q.len)
        };
        let pipeline = self.heap_scatter.as_ref();
        let active = mode().active(pipeline.is_some());
        let (mut runs, tiles) = plan::plan(active, queued.len(), get);
        let scatter = pipeline
            .filter(|_| !tiles.is_empty())
            .and_then(|p| p.upload(&tiles, number).map(|upload| (p, upload)));
        if !tiles.is_empty() && scatter.is_none() {
            tracing::warn!(
                "fed heap scatter metadata unavailable, using copies for this submission"
            );
            (runs, _) = plan::plan(ScatterMode::Copy, queued.len(), get);
        }

        // Initial buffer access in a new Execute scope needs no barrier.
        // Each subsequent phase depends on the preceding one, even UAV
        // to UAV or copy to copy across conflicting runs. Release the last
        // writer before Signal. Keep the graphics control's full barriers.
        let mut previous = None;
        let mut phase = |next| -> windows::core::Result<()> {
            if active.on_compute() {
                if let Some(before) = previous {
                    buffer_barrier(list, heap, before, next);
                }
                previous = Some(next);
            } else {
                crate::barriers::sync_on(list)?;
            }
            Ok(())
        };
        let (mut copies, mut bytes) = (0, 0);
        let mut table = None;
        // SAFETY: the caller keeps the source buffers and returned tile
        // table alive. All bindings are compute root descriptors/constants.
        unsafe {
            if let Some((p, (address, held))) = scatter {
                table = held;
                list.SetComputeRootSignature(&p.root);
                list.SetPipelineState(&p.pso);
                list.SetComputeRootShaderResourceView(2, address);
                list.SetComputeRootUnorderedAccessView(3, heap.GetGPUVirtualAddress());
            }
            for run in runs {
                if !run.groups.is_empty() {
                    phase((
                        D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                        D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                    ))?;
                }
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
                if !run.copies.is_empty() {
                    phase((D3D12_BARRIER_SYNC_COPY, D3D12_BARRIER_ACCESS_COPY_DEST))?;
                }
                for (i, len) in run.copies {
                    let q = &queued[i];
                    list.CopyBufferRegion(heap, q.at, &q.buffer, q.offset, len);
                    copies += 1;
                    bytes += len;
                }
            }
            phase((D3D12_BARRIER_SYNC_NONE, D3D12_BARRIER_ACCESS_NO_ACCESS))?;
        }
        if copies != 0 {
            crate::transfer_stats::internal_copy(copies, bytes);
        }
        Ok(table)
    }
}

type Access = (D3D12_BARRIER_SYNC, D3D12_BARRIER_ACCESS);

fn buffer_barrier(
    list: &ID3D12GraphicsCommandList7,
    heap: &ID3D12Resource,
    before: Access,
    after: Access,
) {
    // SAFETY: the buffer reference is borrowed through Barrier, which
    // consumes the group and barrier synchronously. Host requires list7.
    unsafe {
        let barrier = D3D12_BUFFER_BARRIER {
            SyncBefore: before.0,
            SyncAfter: after.0,
            AccessBefore: before.1,
            AccessAfter: after.1,
            pResource: std::mem::transmute_copy(heap),
            Offset: 0,
            Size: u64::MAX,
        };
        list.Barrier(&[D3D12_BARRIER_GROUP {
            Type: D3D12_BARRIER_TYPE_BUFFER,
            NumBarriers: 1,
            Anonymous: D3D12_BARRIER_GROUP_0 {
                pBufferBarriers: &barrier,
            },
        }]);
    }
}
