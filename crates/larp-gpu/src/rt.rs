//! Host ray-tracing structures, the only ones the title's structures are made as.
//!
//! The title builds its structures through `XboxBvhBuilder.dll` ([`crate::bvh`] hooks the
//! calls). The DLL's prebuild, build, rehydrate and copy are not called: the prebuild is
//! answered with the host device's, and each other call is recorded on the host list of the
//! title's list as host D3D12 work in its place:
//!
//! - **prebuild** ([`prebuild`]): the host's sizes of the same inputs, translated as the build
//!   translates them ([`header`], [`describe_from_bytes`]: levels, counts, formats, flags, which buffers
//!   are present; no buffer is read, as D3D12's prebuild reads none). Every size the title has
//!   for a structure and its scratch comes from this call, so its arena, budget and caps count
//!   the host's bytes. Inputs the layer does not build by their description (procedural, a
//!   format or layout it does not take) are answered 0, the title's own word for no
//!   structure: it allocates and builds nothing for them;
//! - **build**: a bottom level from the call's geometry descriptions (vertex and index
//!   buffers from their host copies, each geometry's 3x4 transform as the title's bytes at the
//!   call ([`Job::transforms`]); the console's packed index format 53, as 16-bit indices, and
//!   its quantised vertex format 16 decoded by passes of ours first), a top level from its
//!   instance descriptions with every prebuilt bottom level's title address replaced by its
//!   host structure's (a pass of ours; an instance naming no host structure gets mask 0 and no
//!   structure, and is counted). An update needs the structure it updates; without one it is
//!   a full build, counted. Its scratch is the range of the title's scratch buffer the call
//!   names ([`title_scratch`]);
//! - **rehydrate**: a full build from the call's geometry descriptions (the build does not
//!   read the dehydrated bytes; diagnostics builds count their leaves' opaque bits), with
//!   scratch of the layer's own (the title gives a rehydrate none);
//! - **copy**: a clone of the source's host structure, or a compaction of it (below).
//!
//! **The title's structure memory is the layer's buffers.** Every block of it the title asks
//! for (`xmem_alloc_wc_256_or_break`: its arena's block, each top level's, the cube's and the
//! quad's) is a host buffer in the structures' state (reserved, below), and the title is
//! given its card address ([`block`]); the title's own allocator hands out ranges of the
//! arena's block as offsets from that address. So a structure the title allocates is named
//! by its card address: a build's or a copy's destination is used as it is, inside the block
//! it lies in, and an update is in place. A build or copy is refused, and counted, when the host's size is
//! larger than the range the title gave it (the arena's size entry for a range it handed out,
//! the block's size for a block) or when the address is in no such range ([`range_at`]). The
//! title's free (`xmem_free_bvh`, [`freed`]) of an arena range ends the layer's record of the
//! structure there and lets the arena have it back; of a block, releases the buffer once the
//! submissions in flight have run, and every record in it ends. The title's order (the fills
//! it waits before a free, its barriers) keeps a range from being written while a list that
//! reads what was there may run, as on the console.
//!
//! **Prebuilt structures** (a rehydrate's: the console builder's output inside a drawable's
//! streamed resource) are the one kind named by a title address, an address of streamed
//! memory. Each lies in a range on 256 bytes of a buffer of the layer's that several share
//! ([`Slab`], [`Lease`]); each rehydrate takes a fresh range so an active top level or in-flight
//! trace list never sees a bottom level overwritten in place. One ends when the streamed memory its address lies
//! in is taken back ([`released`]), as on the console, where it is bytes of that memory; its
//! range is free again once no top level built while it was alive can name it ([`Lease`]).
//! No buffer of the layer's that holds structures has a card range that meets streamed
//! memory's address range ([`structure_buffer`]), so a name is one kind or the other.
//!
//! The layer's record of a structure ([`Structure`], [`MAP`], by its name) says what it built
//! there: its level and flags (an update and a compaction need them), where the card writes
//! its compacted size, its copy of positions, and the buffer it lies in (held by the lists that
//! use it). Lifetime: a buffer is released only when the title frees it (a block) or its last
//! range goes (a slab), and no top level built from it and no list that used it (until that
//! list is reset) holds it. A top level holds the buffers its bottom levels lie in ([`Holds`]):
//! the arena's block and the slabs.
//!
//! Translated programs that query a structure view (`larp_shader::emit::sites`) are bound
//! the host top level of the view's address ([`structure`]), or an empty top level of ours
//! when none was built there.
//!
//! The title's compacted-size asks are answered from the host structure's own post-build
//! information (emitted into a layer buffer at the build, copied into the title's destination
//! on the same list, which the layer puts back into title memory after the submission), and a
//! compaction copy compacts the host structure to the size in that layer buffer. On NVIDIA under
//! Wine a structure built with `ALLOW_UPDATE` is kept whole instead ([`kept_whole`]): its
//! compacted size is its full size, written by the CPU, and its compaction copy is a clone.
//! Without host ray tracing ([`ready`]: no hooks, or a device below tier 1.1) the calls make
//! nothing, the prebuild is the console library's own and the title's memory functions run as
//! they were ([`crate::bvh`]).
//!
//! Each host bottom level also has a copy of its triangles' positions in one pool buffer
//! ([`Range`]), written by a pass of ours ([`TRIANGLES`]) from the inputs its build reads, and
//! each host top level an array of one dword an instance: the pool offset of the copy of the
//! bottom level the instance names, or [`NONE`]. A replacement shader that declares them
//! (`shader_replace`, `positions` in its `.views`) reads both through root UAVs
//! ([`SLOT_POOL`], [`SLOT_INSTANCES`]).
//!
//! **Memory where it is used.** The blocks of the title's structure memory and the positions'
//! pool are named by addresses that must not change, and are used in a small part of their
//! size: each is a reserved buffer whose memory is mapped chunk by chunk where it is used
//! (`crate::sparse`), made whole where that cannot be. What names bytes of one holds the span
//! of those bytes for as long as it does, so a chunk is not unmapped under it: a structure's
//! record ([`Structure`]), the top levels built over it ([`Holds`]), every list that builds into
//! it, copies from or into it, or binds a top level (the list's holds, until its reset), and a
//! view-heap slot that shows a top level ([`Shown`]); a range of the pool, which its holders
//! hold ([`Range`]). A list recorded before a fill's builds and run behind them traces
//! structures it holds no span of ([`structure`] binds the record of the build before): such a
//! list is of the frame of that fill, and the title gives a structure's memory back two fills
//! after its last request at the earliest,
//! so by then it has been submitted, and an unmapping goes behind everything
//! submitted. A chunk mapped again holds anything: every taker writes its bytes before anything
//! reads them (a build, a structure copy, the passes that write a copy of positions or an
//! instance array).

#[cfg(feature = "diagnostics")]
use std::collections::HashMap;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::ID3DBlob;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::{Interface, PCSTR, s};

use crate::askwhy::{Ask, Who};
use crate::host::{HostList, host, transition};
use crate::sparse::{Class, Span, Sparse};

/// The pool's size, `LARP_RT_POSITIONS_MB` (MiB, 1 to 4095: a pool offset is a dword),
/// default [`POOL_MB`]. The triangles alive are not known before a run counts them; the report
/// says the pool's most used.
fn pool_bytes() -> u64 {
    let mb = std::env::var("LARP_RT_POSITIONS_MB")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&mb| (1..4096).contains(&mb))
        .unwrap_or(POOL_MB);
    mb << 20
}

/// `LARP_RT_COPY_SRV=1`: the pass that copies a range of the pool reads it through a root SRV of
/// the pool ([`COPY_SRV`]) rather than through the UAV it writes ([`COPY`]). Reported to fix ray
/// tracing on RDNA2 cards under RADV, where the copies come out wrong; why the read through the
/// UAV fails there is not known. Off by default: a buffer has one state and the pool stays in the
/// unordered-access state, so reading it through an SRV in the same dispatch that writes it
/// through a UAV is outside D3D12's resource-state rules, and no transition can make it valid
/// (vkd3d-proton does not track buffer states).
fn copy_srv() -> bool {
    std::env::var("LARP_RT_COPY_SRV").is_ok_and(|v| v.trim() == "1")
}

/// [`pool_bytes`] by default. Under [`Sparse::new`] this is only a virtual reservation
/// (0 bytes committed until ranges are mapped), giving `bvh_quality = ultra+` headroom
/// without raising idle VRAM.
const POOL_MB: u64 = 1024;

/// The pool's chunk where it is a reserved buffer ([`Sparse`]): its ranges are taken first fit
/// ([`Runs`]), so what is in use lies low, and a chunk of several tiles is mapped in one go.
const POOL_CHUNK: u64 = 1 << 20;

/// A chunk of a block of the title's structure memory where it is a reserved buffer: one tile
/// (where the title's allocators put a structure in a block was not read).
const BLOCK_CHUNK: u64 = 64 << 10;

/// The root UAV `u<SLOT_POOL> space1` of a replacement that declares positions: the pool
/// ([`Range`]), read only.
pub(crate) const SLOT_POOL: u8 = 254;
/// The root UAV `u<SLOT_INSTANCES + k> space1`: the instance array of the top level bound at
/// `t<SLOT_RTAS + k>` (in the pool, read only), beside the structure view `k`.
pub(crate) const SLOT_INSTANCES: u8 = larp_shader::emit::sites::SLOT_RTAS;

/// The structure view whose instance array root UAV `slot` is.
pub(crate) fn instances_view(slot: u8) -> Option<usize> {
    let k = slot.checked_sub(SLOT_INSTANCES)?;
    (k < larp_shader::emit::sites::RTAS_VIEWS).then_some(usize::from(k))
}

/// Whether root UAV `slot` is one of the positions' ([`SLOT_POOL`], [`SLOT_INSTANCES`]).
pub(crate) fn is_positions_slot(slot: u8) -> bool {
    slot == SLOT_POOL || instances_view(slot).is_some()
}

/// An instance array's dword for an instance whose bottom level has no copy.
const NONE: u32 = u32::MAX;

/// What the host side needs, made once: the device's ray-tracing interface, our passes,
/// the empty top level and the counters' buffer.
struct Ready {
    device: ID3D12Device5,
    decode: Pass,
    positions: Pass,
    /// The empty top level (built and run before anything could bind it). "Empty" for the
    /// title: no ray hits it ([`make_empty`]).
    empty: ID3D12Resource,
    /// The bottom level its one instance names, held for the process's life; `None` with
    /// `LARP_RT_EMPTY_TOP=0` (a top level of no instances).
    _empty_bottom: Option<ID3D12Resource>,
    /// The sites' counters (`larp_shader::emit::sites::RT_COUNTS` dwords), then the
    /// instance misses: written by shaders, read here.
    counts: ID3D12Resource,
    #[cfg(feature = "diagnostics")]
    counts_data: usize,
    copies: Copies,
}

/// The positions' pool and passes.
struct Copies {
    /// The pool, held for the process's life (the passes and binds use `gpu`): a reserved
    /// buffer mapped where its ranges lie ([`Range`]), or one made whole.
    _pool: ID3D12Resource,
    gpu: u64,
    /// Our pass that writes a bottom level's copy ([`TRIANGLES`]).
    triangles: Pass,
    /// Our pass that copies a range of the pool to another ([`COPY`], or [`COPY_SRV`] with
    /// `copy_srv`).
    copy: Pass,
    /// [`copy_srv`] when the passes were made: `copy` takes the pool as an SRV too.
    copy_srv: bool,
    /// [`INSTANCES`], which also writes the instance array.
    instances: Pass,
}

// SAFETY: D3D12 objects are free-threaded; `counts_data` is a persistent mapping only read.
unsafe impl Send for Ready {}
// SAFETY: as above.
unsafe impl Sync for Ready {}

static READY: OnceLock<Option<Ready>> = OnceLock::new();

/// [`Ready`], made at the first ask (from a builder hook, the prebuild's or the structure
/// memory's detour: no lock of the layer is held there, and making it runs a list of ours);
/// `None` without the builder's hooks or below ray-tracing tier 1.1.
fn ready() -> Option<&'static Ready> {
    if !crate::bvh::hooked() {
        return None;
    }
    READY
        .get_or_init(|| {
            let r = make_ready();
            if r.is_none() {
                tracing::warn!(
                    "host ray tracing: off, the title's build, rehydrate and copy calls make no structures, and the \
                     dispatches of the programs translated with host queries are dropped"
                );
            }
            r
        })
        .as_ref()
}

/// [`Ready`] if it is made, without making it.
fn made() -> Option<&'static Ready> {
    READY.get().and_then(Option::as_ref)
}

fn make_ready() -> Option<Ready> {
    let _zone = larp_tracy::zone!("ray tracing: set-up");
    let host = host()?;
    let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS5::default();
    // SAFETY: a plain query into a struct of its size.
    let asked = unsafe {
        host.device.CheckFeatureSupport(
            D3D12_FEATURE_D3D12_OPTIONS5,
            (&raw mut options).cast(),
            size_of_val(&options) as u32,
        )
    };
    let tier = if asked.is_ok() { options.RaytracingTier.0 } else { 0 };
    TIER.store(tier as u64, Ordering::Relaxed);
    tracing::info!(tier = format_args!("{}.{}", tier / 10, tier % 10), "host ray tracing: the device's ray-tracing tier");
    if tier < D3D12_RAYTRACING_TIER_1_1.0 {
        tracing::warn!("host ray tracing: needs tier 1.1 (inline ray queries, the tier-1.1 vertex formats)");
        return None;
    }
    let device = host.device.cast::<ID3D12Device5>().ok()?;
    let decode = pass(&host.device, "packed indices", DECODE, &DECODE_ROOT)?;
    let positions = pass(&host.device, "quantised positions", POSITIONS, &POSITIONS_ROOT)?;
    let size = pool_bytes();
    let Some(copies) = make_copies(&host.device, size) else {
        tracing::warn!(
            mb = size >> 20,
            "host ray tracing: the positions' pool or passes could not be made (its size: LARP_RT_POSITIONS_MB)"
        );
        return None;
    };
    tracing::info!(mb = size >> 20, "host ray tracing: on, the triangles' positions are copied into a pool");
    if copies.copy_srv {
        tracing::info!("host ray tracing: copies within the pool read it through an SRV (LARP_RT_COPY_SRV=1)");
    }
    let dwords = COUNTS_DWORDS;
    let (counts, data) = host.shared_buffer(crate::hostmem::Pool::RayTracing, u64::from(dwords) * 4)?;
    crate::host::name(&counts, || "host ray tracing counts".into());
    // SAFETY: the mapping of a buffer of that many bytes.
    unsafe { std::ptr::write_bytes(data, 0, dwords as usize * 4) };
    let (empty, _empty_bottom) = make_empty(host, &device)?;
    Some(Ready {
        device,
        decode,
        positions,
        empty,
        _empty_bottom,
        counts,
        #[cfg(feature = "diagnostics")]
        counts_data: data as usize,
        copies,
    })
}

/// The pool (in unordered access for good: it is written on some lists and read on others,
/// on both queues, and no list knows at its recording what state another left it in; a buffer
/// is promoted to it from the common state at its first use in a list) and its passes. The
/// pool is a reserved buffer ([`Sparse`], chunks of [`POOL_CHUNK`]): a run uses what its
/// triangles need of it, and its offsets stay where they are. Where one cannot be made it is
/// made whole.
fn make_copies(device: &ID3D12Device, size: u64) -> Option<Copies> {
    let triangles = pass(device, "triangle positions", TRIANGLES, &TRIANGLES_ROOT)?;
    let copy_srv = copy_srv();
    let copy = if copy_srv {
        pass(device, "copies of positions", COPY_SRV, &COPY_SRV_ROOT)?
    } else {
        pass(device, "copies of positions", COPY, &COPY_ROOT)?
    };
    let instances = pass(device, "instances with their copies", INSTANCES, &INSTANCES_ROOT)?;
    const WHAT: &str = "ray tracing positions' pool";
    let sparse = Sparse::new(size, POOL_CHUNK, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, Class::Positions);
    let pool = match &sparse {
        Some(s) => {
            crate::host::note_buffer(WHAT, s.resource(), size);
            s.resource().clone()
        }
        None => {
            crate::sparse::whole(Class::Positions);
            buffer(size, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, WHAT)?
        }
    };
    crate::host::name(&pool, || "host ray tracing: the positions' pool".into());
    // SAFETY: a live buffer.
    let gpu = unsafe { pool.GetGPUVirtualAddress() };
    *ranges() = Some(Pool::new(size, sparse));
    Some(Copies { _pool: pool, gpu, triangles, copy, copy_srv, instances })
}

/// The first dwords of the counts buffer: the sites' counters, the instance misses, then the
/// samples of the committed hits (`larp_shader::emit::sites::SAMPLES_AT`).
const COUNT_DWORDS: u32 = larp_shader::emit::sites::SAMPLES_AT + larp_shader::emit::sites::SAMPLES;

/// The counts buffer has [`POSITION_COUNTS`] dwords from here: what a
/// replacement that reads positions counts (`shaders/replace/README.md`, "Ray tracing"): per
/// block b (0 to 3) at 3b lanes at the block's position test, lanes with positions, normals of
/// length 0; at 12 lanes at the facing test, lanes passing it. The replacement writes them at
/// byte 4 x this (34000), which its sources state (`RT_COUNTS_AT`); the dwords between
/// [`COUNT_DWORDS`] and it are unused.
pub(crate) const POSITION_COUNTS_AT: u32 = 34000 / 4;
const POSITION_COUNTS: u32 = 16;
const _: () = assert!(COUNT_DWORDS <= POSITION_COUNTS_AT);

/// Dwords of the counts buffer.
const COUNTS_DWORDS: u32 = POSITION_COUNTS_AT + POSITION_COUNTS;

// ---- the pool ----

/// A range of the pool: a bottom level's copy of its triangles' positions, or a top level's
/// instance array. Its bytes go back to the pool when the last holder lets it go: the host
/// structure it belongs to, the top levels built while it was alive, and each list that wrote
/// or bound it (until that list is reset), as for a structure's buffer. Those are every list
/// that names its bytes (a pass that writes it, a copy from or into it, a bind of the top level
/// whose array it is or whose instances' copies it holds), so the range holds the span of its
/// bytes in a reserved pool ([`Span`]): they are mapped while it lives. A pass writes a copy or
/// an array before anything reads it, so a chunk mapped anew holds nothing that is read.
///
/// A copy: dword 0 the geometries G, dwords 1 to G the first triangle of each geometry, dword
/// G + 1 the triangles; from byte 4 (G + 2) 36 bytes a triangle, its three vertices' float3 in
/// the order of its indices, after the geometry's Transform3x4 (the bottom level's space). An
/// array: one dword an instance, in the top level's instance order: the pool offset of the
/// copy of the bottom level the instance names, or [`NONE`].
/// Frames a freed positions-pool [`Range`] or prebuilt-BLAS [`Lease`] waits
/// before its byte range can be handed out again, matching `crate::slotfree`:
/// covers ray-tracing command lists recorded before the frame's in-place TLAS
/// build (module comment) as well as lists still in flight on the GPU.
const REUSE_FRAMES: u64 = 3;

pub(crate) struct Range {
    at: u64,
    len: u64,
    /// A copy's triangles; 0 for an array.
    triangles: u64,
    array: bool,
    /// Its bytes' memory in a reserved pool ([`allocate`]); `None` in a whole one.
    span: Option<Span>,
    /// Set once handed out by [`allocate`]; a failed allocation before `Arc::new`
    /// returns its bytes immediately without waiting.
    live: bool,
}

impl Drop for Range {
    fn drop(&mut self) {
        let span = self.span.take();
        if let Some(p) = ranges().as_mut() {
            if self.live {
                p.defer(self, span);
            } else {
                p.give_raw(self.at, self.len, self.triangles, self.array);
            }
        }
    }
}

/// A dropped [`Range`] waiting for pre-recorded lists and GPU submissions to
/// finish before its bytes return to [`Pool::free`] and its sparse span drops.
struct PendingRange {
    ready_frame: u64,
    stamp: u64,
    at: u64,
    len: u64,
    triangles: u64,
    array: bool,
    span: Option<Span>,
}

/// Free runs of a range of bytes, taken first fit: offset to length, none touching another. The
/// positions' pool ([`Pool`]) and each buffer of the prebuilt structures ([`Slab`]) are one.
struct Runs(BTreeMap<u64, u64>);

impl Runs {
    /// `len` bytes, all free.
    fn new(len: u64) -> Runs {
        Runs(BTreeMap::from([(0, len)]))
    }

    /// The first free run of `len` bytes.
    fn take(&mut self, len: u64) -> Option<u64> {
        let (&at, &free) = self.0.iter().find(|e| *e.1 >= len)?;
        self.0.remove(&at);
        if free > len {
            self.0.insert(at + len, free - len);
        }
        Some(at)
    }

    /// `len` bytes at `at` free again, joined with the free runs beside them.
    fn give(&mut self, at: u64, len: u64) {
        let (mut from, mut n) = (at, len);
        if let Some((&before, &l)) = self.0.range(..at).next_back()
            && before + l == at
        {
            self.0.remove(&before);
            from = before;
            n += l;
        }
        if let Some(l) = self.0.remove(&(at + len)) {
            n += l;
        }
        self.0.insert(from, n);
    }
}

/// The pool's ranges: free ones by offset, and what is in use (for the report).
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
struct Pool {
    size: u64,
    /// The pool's buffer where it is reserved.
    sparse: Option<Arc<Sparse>>,
    free: Runs,
    pending: VecDeque<PendingRange>,
    used: u64,
    most: u64,
    copies: u64,
    copy_bytes: u64,
    triangles: u64,
    arrays: u64,
    array_bytes: u64,
}

impl Pool {
    fn new(size: u64, sparse: Option<Arc<Sparse>>) -> Pool {
        Pool {
            size,
            sparse,
            free: Runs::new(size),
            pending: VecDeque::new(),
            used: 0,
            most: 0,
            copies: 0,
            copy_bytes: 0,
            triangles: 0,
            arrays: 0,
            array_bytes: 0,
        }
    }

    /// The first free range of `len` bytes (a multiple of 16).
    fn take(&mut self, len: u64, triangles: u64, array: bool) -> Option<Range> {
        let at = self.free.take(len)?;
        self.used += len;
        self.most = self.most.max(self.used);
        if array {
            self.arrays += 1;
            self.array_bytes += len;
        } else {
            self.copies += 1;
            self.copy_bytes += len;
            self.triangles += triangles;
        }
        Some(Range { at, len, triangles, array, span: None, live: false })
    }

    /// Returns a range's bytes to [`Self::free`] and updates accounting.
    fn give_raw(&mut self, at: u64, len: u64, triangles: u64, array: bool) {
        self.free.give(at, len);
        self.used -= len;
        if array {
            self.arrays -= 1;
            self.array_bytes -= len;
        } else {
            self.copies -= 1;
            self.copy_bytes -= len;
            self.triangles -= triangles;
        }
    }

    /// Holds a dropped live range until [`REUSE_FRAMES`] frames have begun and
    /// every submission started by then has finished.
    fn defer(&mut self, r: &Range, span: Option<Span>) {
        let ready_frame = crate::frame::current().saturating_add(REUSE_FRAMES);
        self.pending.push_back(PendingRange {
            ready_frame,
            stamp: 0,
            at: r.at,
            len: r.len,
            triangles: r.triangles,
            array: r.array,
            span,
        });
    }

    /// Reclaims deferred ranges whose frame and GPU submission waits are over;
    /// returns their sparse spans to be dropped outside [`POOL`]'s lock.
    fn reclaim(&mut self) -> Vec<Option<Span>> {
        if self.pending.is_empty() {
            return Vec::new();
        }
        let frame = crate::frame::current();
        let (started, finished) = (crate::host::started(), crate::host::finished());
        for p in &mut self.pending {
            if p.stamp != 0 {
                continue;
            }
            if frame < p.ready_frame {
                break;
            }
            p.stamp = started.max(1);
        }
        let mut spans = Vec::new();
        while let Some(front) = self.pending.front() {
            if front.stamp == 0 || finished < front.stamp {
                break;
            }
            let p = self.pending.pop_front().unwrap();
            self.give_raw(p.at, p.len, p.triangles, p.array);
            if p.span.is_some() {
                spans.push(p.span);
            }
        }
        spans
    }
}

static POOL: Mutex<Option<Pool>> = Mutex::new(None);

/// The pool's ranges (taken inside [`map`]'s lock where both are held, never the reverse; the
/// reserved pool's lock, `crate::sparse`, is taken after this one, never before).
fn ranges() -> std::sync::MutexGuard<'static, Option<Pool>> {
    POOL.lock().unwrap_or_else(|e| e.into_inner())
}

/// A range of `len` bytes (on 16), or `None` when the pool has no room. In a reserved pool the
/// range takes the span of its bytes now (memory for its chunks that have none): where no heap
/// memory can be had it is refused as with no room.
fn allocate(len: u64, triangles: u64, array: bool) -> Option<Arc<Range>> {
    let len = len.max(16).next_multiple_of(16);
    let (taken, sparse, spans) = {
        let mut p = ranges();
        let p = p.as_mut()?;
        let spans = p.reclaim();
        (p.take(len, triangles, array), p.sparse.clone(), spans)
    };
    drop(spans);
    // (a range refused here drops with `live: false`, outside the pool's lock, and gives its bytes back)
    let r = taken.and_then(|mut r| {
        if let Some(s) = &sparse {
            r.span = Some(s.span(r.at, r.len)?);
        }
        r.live = true;
        Some(Arc::new(r))
    });
    if r.is_none() {
        POS[if array { X_ARRAYS_REFUSED } else { X_REFUSED }].fetch_add(1, Ordering::Relaxed);
    }
    r
}

/// The triangles of a geometry as the host builds it (D3D12's primitive indices run below it).
fn triangles_of(d: &D3D12_RAYTRACING_GEOMETRY_DESC) -> u32 {
    // SAFETY: triangle descriptions (`geometry` makes only those).
    let t = unsafe { d.Anonymous.Triangles };
    if t.VertexCount == 0 || t.VertexBuffer.StartAddress == 0 {
        0
    } else if t.IndexFormat == DXGI_FORMAT_UNKNOWN {
        t.VertexCount / 3
    } else {
        t.IndexCount / 3
    }
}

/// The bytes of a copy of `geometries`, with their triangles.
fn copy_len(geometries: &[D3D12_RAYTRACING_GEOMETRY_DESC]) -> (u64, u64) {
    let triangles: u64 = geometries.iter().map(|g| u64::from(triangles_of(g))).sum();
    (4 * (geometries.len() as u64 + 2) + 36 * triangles, triangles)
}

/// Positions' counts ([`POS`]): copies written (and of them in their own range again), their
/// triangles, copies refused (no room), copies of a copy, instance arrays written, arrays
/// refused (no room: the top level gets no host structure), and (diagnostics builds, counted
/// on the CPU from the instance descriptions the call read) instances whose bottom level has a
/// copy and instances whose bottom level has a host structure without one.
const X_WRITTEN: usize = 0;
const X_IN_PLACE: usize = 1;
const X_TRIANGLES: usize = 2;
const X_REFUSED: usize = 3;
const X_COPIED: usize = 4;
const X_ARRAYS: usize = 5;
const X_ARRAYS_REFUSED: usize = 6;
#[cfg(feature = "diagnostics")]
const X_WITH: usize = 7;
#[cfg(feature = "diagnostics")]
const X_WITHOUT: usize = 8;
/// Instance arrays made anew at another place for a top level that had one ([`instance_array`]).
const X_ARRAYS_MOVED: usize = 9;
static POS: [AtomicU64; 10] = [const { AtomicU64::new(0) }; 10];

/// `LARP_RT_EMPTY_TOP=0`: the empty top level has no instances ([`make_empty`]).
fn empty_top_bare() -> bool {
    std::env::var("LARP_RT_EMPTY_TOP").is_ok_and(|v| v.trim() == "0")
}

/// The empty top level, built on a list of ours and run now; and the bottom level it names.
///
/// "Empty" for the title, not for the card: one instance (mask 0xFF) of a bottom level of one
/// triangle of 1 m, 17 000 km from the origin, far past any t max the title gives (the
/// furthest known is CS_GatherAlphaVBuffer_WithFar's 10 km), so no ray hits it. A top level
/// of no instances hung an RX 6650 XT (RDNA 2, `DXGI_ERROR_DEVICE_HUNG` ~2.6 s into the world
/// in a build where every query traced it): the driver's walk of a structure with no root. A
/// view shows it where the title's structure is not built yet ([`show`], [`structure`]).
/// `LARP_RT_EMPTY_TOP=0` builds the top level of no instances, as before.
fn make_empty(
    host: &'static crate::host::Host,
    device: &ID3D12Device5,
) -> Option<(ID3D12Resource, Option<ID3D12Resource>)> {
    let bare = empty_top_bare();
    // The inputs, in memory of ours the card reads: the triangle's 3 vertices (36 bytes),
    // then at 64 the instance (64 bytes, on 16).
    let inputs_buffer = if bare { None } else { Some(host.shared_buffer(crate::hostmem::Pool::RayTracing, 128)?) };
    // SAFETY: a live buffer.
    let inputs_gpu = inputs_buffer.as_ref().map_or(0, |(b, _)| unsafe { b.GetGPUVirtualAddress() });
    // Read by the bottom level's prebuild and build (through `bottom_inputs`) only.
    let geometry = D3D12_RAYTRACING_GEOMETRY_DESC {
        Type: D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES,
        Flags: D3D12_RAYTRACING_GEOMETRY_FLAG_OPAQUE,
        Anonymous: D3D12_RAYTRACING_GEOMETRY_DESC_0 {
            Triangles: D3D12_RAYTRACING_GEOMETRY_TRIANGLES_DESC {
                Transform3x4: 0,
                IndexFormat: DXGI_FORMAT_UNKNOWN,
                VertexFormat: DXGI_FORMAT_R32G32B32_FLOAT,
                IndexCount: 0,
                VertexCount: 3,
                IndexBuffer: 0,
                VertexBuffer: D3D12_GPU_VIRTUAL_ADDRESS_AND_STRIDE { StartAddress: inputs_gpu, StrideInBytes: 12 },
            },
        },
    };
    let bottom_inputs = (!bare).then(|| D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
        Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_BOTTOM_LEVEL,
        NumDescs: 1,
        DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
        Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 { pGeometryDescs: &geometry },
        ..Default::default()
    });
    let inputs = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
        Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_TOP_LEVEL,
        NumDescs: u32::from(!bare),
        DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
        Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 {
            InstanceDescs: if bare { 0 } else { inputs_gpu + 64 },
        },
        ..Default::default()
    };
    let mut info = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default();
    // SAFETY: plain inputs; the instance's address is only read by the build.
    unsafe { device.GetRaytracingAccelerationStructurePrebuildInfo(&inputs, &mut info) };
    let mut scratch_size = info.ScratchDataSizeInBytes;
    let bottom = match &bottom_inputs {
        Some(b) => {
            let mut bottom_info = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default();
            // SAFETY: inputs naming one geometry description that lives through the call.
            unsafe { device.GetRaytracingAccelerationStructurePrebuildInfo(b, &mut bottom_info) };
            scratch_size = scratch_size.max(bottom_info.ScratchDataSizeInBytes);
            let made = buffer_in(
                crate::heaps::Kind::CardSmall,
                bottom_info.ResultDataMaxSizeInBytes,
                D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE,
                "ray tracing structure",
            )?;
            crate::host::name(&made, || "host ray tracing: the empty top level's bottom level".into());
            Some(made)
        }
        None => None,
    };
    let structure = buffer_in(
        crate::heaps::Kind::CardSmall,
        info.ResultDataMaxSizeInBytes,
        D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE,
        "ray tracing structure",
    )?;
    let scratch = scratch_buffer(scratch_size.max(256), D3D12_RESOURCE_STATE_UNORDERED_ACCESS, "ray tracing scratch")?;
    crate::host::name(&structure, || "host ray tracing: the empty top level".into());
    if let (Some(bottom), Some(&(_, data))) = (&bottom, inputs_buffer.as_ref()) {
        const FAR: f32 = 1.0e7;
        let vertices: [f32; 9] = [FAR, -FAR, FAR, FAR + 1.0, -FAR, FAR, FAR, -FAR, FAR + 1.0];
        let instance = D3D12_RAYTRACING_INSTANCE_DESC {
            Transform: [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0],
            // Instance id 0, mask 0xFF.
            _bitfield1: 0xFF << 24,
            // Hit group 0, no flags.
            _bitfield2: 0,
            // SAFETY: a live buffer.
            AccelerationStructure: unsafe { bottom.GetGPUVirtualAddress() },
        };
        const _: () = assert!(size_of::<D3D12_RAYTRACING_INSTANCE_DESC>() == 64);
        // SAFETY: the mapping of a buffer of 128 bytes: 36 bytes at its start, 64 at 64.
        unsafe {
            std::ptr::copy_nonoverlapping(vertices.as_ptr().cast::<u8>(), data, 36);
            std::ptr::write_unaligned(data.add(64).cast::<D3D12_RAYTRACING_INSTANCE_DESC>(), instance);
        }
    }
    let list = host.new_list().ok()?;
    let l4 = list.list.cast::<ID3D12GraphicsCommandList4>().ok()?;
    // SAFETY: an open list of ours and live buffers.
    unsafe {
        if let (Some(b), Some(bi)) = (&bottom, &bottom_inputs) {
            let desc = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC {
                DestAccelerationStructureData: b.GetGPUVirtualAddress(),
                Inputs: *bi,
                SourceAccelerationStructureData: 0,
                ScratchAccelerationStructureData: scratch.GetGPUVirtualAddress(),
            };
            l4.BuildRaytracingAccelerationStructure(&desc, None);
            // The top level reads the bottom one and reuses the scratch.
            l4.ResourceBarrier(&[uav_barrier()]);
        }
        let desc = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC {
            DestAccelerationStructureData: structure.GetGPUVirtualAddress(),
            Inputs: inputs,
            SourceAccelerationStructureData: 0,
            ScratchAccelerationStructureData: scratch.GetGPUVirtualAddress(),
        };
        l4.BuildRaytracingAccelerationStructure(&desc, None);
    }
    list.keep(&scratch);
    if let Some((b, _)) = &inputs_buffer {
        list.keep(b);
    }
    list.close();
    host.execute(&[&list]);
    if bare {
        tracing::info!("host ray tracing: the empty top level has no instances (LARP_RT_EMPTY_TOP=0)");
    } else {
        tracing::info!("host ray tracing: the empty top level holds one instance that no ray reaches");
    }
    Some((structure, bottom))
}

/// A long-lived device-local buffer that shaders may write, starting in `state`;
/// `what` it is for, as `crate::host::note_buffer` logs it. Counted as ray
/// tracing's (`crate::hostmem`): every caller is.
#[track_caller]
fn buffer(size: u64, state: D3D12_RESOURCE_STATES, what: &'static str) -> Option<ID3D12Resource> {
    let kind = if size <= 256 << 10 {
        crate::heaps::Kind::CardSmall
    } else if size <= 2 << 20 {
        crate::heaps::Kind::CardMedium
    } else {
        crate::heaps::Kind::Card
    };
    buffer_in(kind, size, state, what)
}

/// A transient per-frame device-local buffer (scratch, decoded inputs, instance
/// arrays), placed in [`crate::heaps::Kind::CardScratch`] so transient spikes do
/// not interleave with long-lived structures or sparse chunks.
#[track_caller]
fn scratch_buffer(size: u64, state: D3D12_RESOURCE_STATES, what: &'static str) -> Option<ID3D12Resource> {
    buffer_in(crate::heaps::Kind::CardScratch, size, state, what)
}

#[track_caller]
fn buffer_in(kind: crate::heaps::Kind, size: u64, state: D3D12_RESOURCE_STATES, what: &'static str) -> Option<ID3D12Resource> {
    let host = host()?;
    // A piece of a heap of ours (`crate::heaps`): a build writes its
    // structure and uses its scratch as it likes, and the decoded inputs and
    // instance arrays are written before the build reads them.
    if let Some(made) = crate::heaps::buffer(
        &host.device,
        kind,
        crate::hostmem::Pool::RayTracing,
        size.max(256).next_multiple_of(256),
        state,
        D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
    ) {
        crate::host::note_buffer(what, &made, size);
        return Some(made);
    }
    crate::made::at(what, size);
    let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size.max(256).next_multiple_of(256),
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        ..Default::default()
    };
    let mut made: Option<ID3D12Resource> = None;
    // SAFETY: plain creation of a buffer.
    let r = unsafe {
        host.device
            .CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, state, None, &mut made)
    };
    match r {
        Ok(()) => made.inspect(|b| {
            crate::hostmem::committed(crate::hostmem::Pool::RayTracing, &heap, b);
            crate::host::note_buffer(what, b, size);
        }),
        Err(e) => {
            C[C_NO_MEMORY].fetch_add(1, Ordering::Relaxed);
            tracing::warn!(error = %e, size, "host ray tracing: no buffer");
            None
        }
    }
}

// ---- counts ----

static TIER: AtomicU64 = AtomicU64::new(0);

const C_BUILDS: usize = 0;
const C_UPDATES: usize = 1;
const C_REHYDRATES: usize = 2;
const C_COPIES: usize = 3;
const C_UPDATE_WITHOUT: usize = 4;
const C_TOPS: usize = 5;
const C_FREED: usize = 6;
const C_FREED_OTHER: usize = 7;
const C_COPY_WITHOUT: usize = 8;
const C_NO_MEMORY: usize = 9;
const C_NO_LIST: usize = 10;
#[allow(dead_code)]
const C_IN_PLACE: usize = 11;
/// Geometries whose packed indices were decoded, or reused from a retained buffer on an update.
const C_DECODED: usize = 12;
const C_DECODED_REUSED: usize = 54;
/// Geometries of vertex format 16 decoded, and their vertices.
const C_POSITIONS: usize = 13;
const C_POSITION_VERTICES: usize = 14;
/// The title's build, rehydrate and copy calls.
const C_CALL_BUILDS: usize = 15;
const C_CALL_REHYDRATES: usize = 16;
const C_CALL_COPIES: usize = 17;
/// Copies in the compacting mode made as host compactions, and their bytes before
/// and after; such copies made as clones because the source was built without
/// ALLOW_COMPACTION, or because its compacted size was not read back yet; copies of a mode
/// other than clone and compact (made as clones).
const C_COMPACTED: usize = 18;
const C_COMPACTED_FROM: usize = 19;
const C_COMPACTED_TO: usize = 20;
const C_COMPACT_UNFLAGGED: usize = 21;
const C_COMPACT_UNREAD: usize = 22;
const C_COPY_OTHER_MODE: usize = 23;
/// The title's post-build asks for a compacted size, the ones given (copied into
/// its destination), the ones of a structure built without ALLOW_COMPACTION, the ones whose
/// destination has no copy the title reads back (none, the GPU's own memory, a buffer
/// object's upload); asks of another info type.
const C_POST_ASKED: usize = 24;
const C_POST_GIVEN: usize = 25;
const C_POST_UNFLAGGED: usize = 26;
const C_POST_NO_COPY: usize = 27;
const C_POST_OTHER_TYPE: usize = 28;
/// Compacted-size asks of a structure built with ALLOW_COMPACTION whose call's
/// post-build buffer could not be made.
const C_POST_NO_BUFFER: usize = 29;
/// Geometry transforms put in lists' upload memory at the title's call ([`place_transforms`]).
const C_TRANSFORMS: usize = 30;
/// The title's prebuilds answered with the host's sizes, of a bottom level and of a top level;
/// answered by the console library (no host ray tracing); given a stream description.
const C_PREBUILD_BOTTOM: usize = 31;
const C_PREBUILD_TOP: usize = 32;
const C_PREBUILD_CONSOLE: usize = 33;
const C_PREBUILD_STREAM: usize = 34;
/// Structures ended with the streamed memory their title address lies in ([`released`]), and
/// of them those that lay in no [`Slab`] (made by no rehydrate: none is expected there);
/// rehydrates at an address where a structure stands ([`rehydrated`]); instances of a top-level
/// build naming a structure ended with its memory (diagnostics builds, [`count_instances`]);
/// [`Slab`]s made and released.
const C_ENDED_WITH_MEMORY: usize = 35;
const C_ENDED_UNLEASED: usize = 36;
const C_REHYDRATE_OVER: usize = 37;
#[cfg(feature = "diagnostics")]
const C_NAMED_ENDED: usize = 38;
const C_SLABS_MADE: usize = 39;
const C_SLABS_RELEASED: usize = 40;
/// The title's structure memory ([`block`], [`freed`]): blocks made as host buffers,
/// released at the title's free, made by the title's own function (no buffer could be made);
/// builds and copies refused because the host's size is larger than the range the title gave
/// them, and because their address is in no range the title handed out of a block of ours;
/// frees of an address that is neither a range the arena handed out nor a block; buffers kept
/// aside for meeting streamed memory's range.
const C_BLOCKS_MADE: usize = 41;
const C_BLOCKS_RELEASED: usize = 42;
const C_BLOCKS_TITLE: usize = 43;
const C_LARGER: usize = 44;
const C_UNPLACED: usize = 45;
const C_FREED_NEITHER: usize = 46;
const C_ASIDE: usize = 47;
/// Builds refused for their scratch ([`title_scratch`]): the description names none, the
/// address is in no memory the card owns, the range is smaller than the host's need, the host
/// address is not on 256 bytes.
const C_SCRATCH_NONE: usize = 48;
const C_SCRATCH_NOT_OWNED: usize = 49;
const C_SCRATCH_SHORT: usize = 50;
const C_SCRATCH_UNALIGNED: usize = 51;
/// Updates of a structure whose update before left another compacted size than its full
/// build's ([`Structure::resized`]).
const C_UPDATE_RESIZED: usize = 52;
/// Copies in the compacting mode made as clones because the source is kept whole
/// ([`kept_whole`]).
const C_COMPACT_WHOLE: usize = 53;
/// Refusals of a build by [`Refusal`], from here; then prebuilds answered 0, by [`Refusal`],
/// from [`C_PREBUILD_ZERO`].
const C_REFUSED: usize = 55;
/// Structure buffers made before streamed memory's range was reserved that meet it
/// ([`window_opened`]; a total, not a count since the last report).
static MET_AT_OPEN: AtomicU64 = AtomicU64::new(0);
const C_PREBUILD_ZERO: usize = C_REFUSED + Refusal::ALL.len();
static C: [AtomicU64; C_PREBUILD_ZERO + Refusal::ALL.len()] = [const { AtomicU64::new(0) }; C_PREBUILD_ZERO + Refusal::ALL.len()];

/// Per program of the site table (`larp_shader::emit::sites::program`): its structure
/// views bound to a host top level, to the empty one, its dispatches dropped before the host
/// side was ready, and its dispatches bound with its walks.
const P_BOUND_HOST: usize = 0;
const P_BOUND_EMPTY: usize = 1;
const P_DROPPED: usize = 2;
const P_WALKS_BOUND: usize = 3;
static P: [[AtomicU64; 4]; larp_shader::emit::sites::PROGRAMS] =
    [const { [const { AtomicU64::new(0) }; 4] }; larp_shader::emit::sites::PROGRAMS];

/// The same counts (the first three) for each program outside the table whose structure
/// views its replacement declares (`shader_replace`, `<hash>.<stage>.views`), by hash, since
/// the last report.
#[cfg(feature = "diagnostics")]
static DECLARED: Mutex<Vec<(String, [u64; 3])>> = Mutex::new(Vec::new());

/// Counts `what` for the program with this hash (as logs name it): in [`P`] if it is in the
/// table, else (diagnostics builds) in [`DECLARED`]: a structure slot outside the table is
/// one a replacement declares.
fn count(hash: &str, what: usize) {
    if let Some(k) = u64::from_str_radix(hash, 16).ok().and_then(larp_shader::emit::sites::program) {
        P[k][what].fetch_add(1, Ordering::Relaxed);
        return;
    }
    #[cfg(feature = "diagnostics")]
    if what < 3 {
        let mut d = DECLARED.lock().unwrap_or_else(|e| e.into_inner());
        match d.iter_mut().find(|e| e.0 == hash) {
            Some(e) => e.1[what] += 1,
            None => {
                let mut n = [0; 3];
                n[what] = 1;
                d.push((hash.to_owned(), n));
            }
        }
    }
}
/// Bytes of the layer's own scratch (a rehydrate call's builds) of one call, the most.
static SCRATCH_MOST: AtomicU64 = AtomicU64::new(0);

/// Why a structure gets no host structure. Those [`header`] and [`describe_from_bytes`] find (a format, a
/// stride, procedural, the layout, a description that cannot be read) are of the description
/// alone, and the prebuild answers 0 for them; the others only a build's buffers show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refusal {
    VertexFormat,
    IndexFormat,
    /// A stride that is not a multiple of the vertex format's component (the description), or
    /// a buffer's host address that is not on its element's size (the build).
    Alignment,
    /// A vertex, index or instance buffer with no host copy.
    NoCopy,
    Procedural,
    /// Descriptions through an array of pointers.
    Layout,
    /// A description that cannot be read.
    Unreadable,
    /// Vertex format 16 whose header (the 32 bytes before the vertex buffer) is not readable
    /// title memory.
    Header,
}

impl Refusal {
    const ALL: [Refusal; 8] = [
        Refusal::VertexFormat,
        Refusal::IndexFormat,
        Refusal::Alignment,
        Refusal::NoCopy,
        Refusal::Procedural,
        Refusal::Layout,
        Refusal::Unreadable,
        Refusal::Header,
    ];

    #[cfg(feature = "diagnostics")]
    fn name(self) -> &'static str {
        match self {
            Refusal::VertexFormat => "vertex format",
            Refusal::IndexFormat => "index format",
            Refusal::Alignment => "alignment",
            Refusal::NoCopy => "no host copy",
            Refusal::Procedural => "procedural",
            Refusal::Layout => "array of pointers",
            Refusal::Unreadable => "unreadable",
            Refusal::Header => "format 16 header",
        }
    }

    fn index(self) -> usize {
        Refusal::ALL.iter().position(|r| *r == self).unwrap_or(0)
    }

    /// A build refused.
    fn count(self) {
        C[C_REFUSED + self.index()].fetch_add(1, Ordering::Relaxed);
    }

    /// A prebuild answered 0.
    fn zero(self) {
        C[C_PREBUILD_ZERO + self.index()].fetch_add(1, Ordering::Relaxed);
    }
}

// ---- the map ----

/// The layer's record of a host structure, by its name in [`MAP`].
struct Structure {
    /// The buffer it lies in: the [`Block`] of the title's structure memory its name lies in, or
    /// its [`Slab`]'s ([`lease`](Structure::lease)).
    resource: ID3D12Resource,
    /// Its card address: its name for one the title allocates, its range's for a prebuilt one.
    gpu: u64,
    /// The host's size of it.
    size: u64,
    /// Its range of a [`Slab`]: a prebuilt structure's (made by a rehydrate). `None`: one the
    /// title allocates.
    lease: Option<Arc<Lease>>,
    /// One the title allocates in a reserved [`Block`]: the span of its bytes ([`placed`]), held
    /// by the record, the top levels built over it ([`Holds`]) and every list and heap slot that
    /// names it. `None` in a slab or a block made whole.
    span: Option<Arc<Span>>,
    top: bool,
    /// Built with `ALLOW_UPDATE`.
    updatable: bool,
    /// A top level: the bottom levels alive when it was built (what its instances may name).
    holds: Option<Arc<Holds>>,
    /// A bottom level's copy of its positions, a top level's instance
    /// array (none for a bottom level whose copy was refused, or with no triangles).
    range: Option<Arc<Range>>,
    /// A top level: the copies of the bottom levels alive when it was built.
    ranges: Option<Arc<Vec<Arc<Range>>>>,
    /// Built with `ALLOW_COMPACTION` (a clone keeps the flag; a compacted structure is not
    /// compacted again).
    compactable: bool,
    /// Where the card (the CPU for one kept whole, [`kept_whole`]) writes the compacted size of
    /// the full build it stands on (a [`PostBuild`] and its qword), kept through its updates:
    /// the size the title is given (only a full build asks) and sizes a compaction copy's
    /// destination from.
    compacted: Option<(Arc<PostBuild>, u32)>,
    /// An updated structure: where the card (or the CPU) writes its newest update's compacted
    /// size.
    updated: Option<(Arc<PostBuild>, u32)>,
    /// Retained decoded `R16_UINT` index buffers for an updatable bottom-level structure:
    /// created once on full build (or mismatched update) and reused read-only on subsequent
    /// in-place updates, since D3D12/Vulkan forbid topology/index changes during BLAS updates.
    decoded_indices: Option<Arc<DecodedIndices>>,
    /// Immutable DXR input signature (`top`, non-`PERFORM_UPDATE` build flags, desc count, and
    /// per-geometry type/flags/formats/counts/transform presence) verified before accepting any
    /// subsequent `PERFORM_UPDATE`.
    update_sig: UpdateSig,
    /// Monotonic generation assigned by [`put`] so stale updates never mistake a newer
    /// concurrent replacement (even one sharing the same `decoded_indices` `Arc`) for the
    /// entry they matched.
    entry_gen: u64,
}

/// Per-geometry DXR input fields that must stay invariant across `PERFORM_UPDATE` builds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct GeometrySig {
    kind: i32,
    flags: i32,
    index_format: i32,
    vertex_format: i32,
    index_count: u32,
    vertex_count: u32,
    has_transform: bool,
}

/// Acceleration-structure input signature verified before accepting a `PERFORM_UPDATE`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct UpdateSig {
    top: bool,
    immutable_flags: u32,
    count: u32,
    geometries: Vec<GeometrySig>,
}

impl UpdateSig {
    fn from_inputs(
        top: bool,
        flags: u32,
        count: u32,
        geometries: &[D3D12_RAYTRACING_GEOMETRY_DESC],
        transforms: &[(usize, u64, [u32; 12])],
    ) -> Self {
        let geometries = if top {
            Vec::new()
        } else {
            geometries
                .iter()
                .enumerate()
                .map(|(idx, g)| {
                    // SAFETY: `geometry` produces only triangle descriptions.
                    let t = unsafe { g.Anonymous.Triangles };
                    GeometrySig {
                        kind: g.Type.0,
                        flags: g.Flags.0,
                        index_format: t.IndexFormat.0,
                        vertex_format: t.VertexFormat.0,
                        index_count: t.IndexCount,
                        vertex_count: t.VertexCount,
                        has_transform: t.Transform3x4 != 0 || transforms.iter().any(|x| x.0 == idx),
                    }
                })
                .collect()
        };
        Self {
            top,
            immutable_flags: flags & !PERFORM_UPDATE,
            count: if top { count } else { geometries.len() as u32 },
            geometries,
        }
    }
}

/// Whether `flags` and `incoming` form a legal DXR `PERFORM_UPDATE` against a standing source
/// structure with `source_updatable` and `source_sig`.
#[inline]
fn can_update(flags: u32, incoming: &UpdateSig, source_updatable: bool, source_sig: &UpdateSig) -> bool {
    flags & PERFORM_UPDATE != 0
        && flags & ALLOW_UPDATE != 0
        && source_updatable
        && incoming == source_sig
}

/// Effective source address in [`MAP`] for an update job: `+0x20` when non-zero (out-of-place),
/// else `dest` (in-place).
#[inline]
fn update_source_addr(dest: u64, source: u64) -> u64 {
    if source != 0 { source } else { dest }
}

/// D3D12 requires acceleration-structure GPU virtual addresses to be 256-byte aligned.
#[inline]
fn is_as_aligned(addr: u64) -> bool {
    addr.is_multiple_of(256)
}

/// Masks title-only build flag bits above D3D12's flags and resolves mutually exclusive
/// `PREFER_FAST_TRACE | PREFER_FAST_BUILD` (preferring fast trace).
#[inline]
fn sanitize_build_flags(flags: u32) -> u32 {
    let mut f = flags & 0x3F;
    if f & (PREFER_FAST_TRACE | PREFER_FAST_BUILD) == (PREFER_FAST_TRACE | PREFER_FAST_BUILD) {
        f &= !PREFER_FAST_BUILD;
    }
    f
}

/// Clamps prebuild scratch sizes to D3D12's 256-byte alignment whenever a structure is buildable
/// (`result > 0`), including `UpdateScratchDataSizeInBytes` for updatable structures so a 0-byte
/// driver answer never causes the title to omit scratch (`C_SCRATCH_NONE`).
#[inline]
fn clamp_prebuild_sizes(info: [u64; 3], allow_update: bool) -> [u64; 3] {
    let [result, scratch, update] = info;
    if result == 0 {
        return info;
    }
    let scratch = scratch.max(256);
    let update = if allow_update || update > 0 { update.max(256) } else { 0 };
    [result, scratch, update]
}

/// Key identifying one packed-index geometry decode input (`Job::decodes`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DecodedKey {
    geometry: usize,
    source_gpu: u64,
    bias: u64,
    triangles: u32,
    swap: bool,
    bytes: u32,
    vertices: u32,
}

/// Retained read-only `R16_UINT` decoded index buffer shared across updates (and clones)
/// of an updatable bottom-level structure. Adapted from `larpcity/larp#6364` (GPL-3.0-or-later).
///
/// `ready` becomes `true` strictly via `HostList::on_complete` after the producer list's
/// decode dispatches and `UNORDERED_ACCESS -> NON_PIXEL_SHADER_RESOURCE` transition have
/// completed on the GPU (never for discarded or still-in-flight lists).
struct DecodedIndices {
    resource: ID3D12Resource,
    entries: Vec<(DecodedKey, u64)>,
    ready: AtomicBool,
}

// SAFETY: D3D12 resources are free-threaded; `entries` is immutable after creation and
// `ready` is synchronized with Acquire/Release atomics.
unsafe impl Send for DecodedIndices {}
// SAFETY: as above.
unsafe impl Sync for DecodedIndices {}

fn decoded_keys_match(stored: &[(DecodedKey, u64)], wanted: &[DecodedKey]) -> bool {
    stored.len() == wanted.len() && stored.iter().zip(wanted).all(|((k, _), w)| k == w)
}

/// Minimum 256-byte aligned slice reserved for one decoded-index geometry so even a
/// trailing 0-triangle packed geometry binds a valid in-buffer GPU address (never one-past-end).
fn decoded_slice_bytes(triangles: u32) -> u64 {
    decoded_indices(triangles).max(256)
}

fn needs_post_slot(compactable: bool, has_posts: bool, whole: bool) -> bool {
    compactable && (!whole || has_posts)
}

/// The bytes a build writes at its destination: an update, the standing structure's size
/// (`standing`; a full build's when none is mapped there); a full build, `full`.
#[inline]
fn build_writes(updating: bool, standing: Option<u64>, full: u64) -> u64 {
    if updating {
        standing.unwrap_or(full)
    } else {
        full
    }
}

/// The most bytes a build may write at its destination: the span taken for it in a reserved
/// block (`span`) and the range the title gave the destination (`range`, a build into a block),
/// whichever is smaller. Neither (a rehydrate's): not limited here, its lease's size is.
#[inline]
fn build_room(span: Option<u64>, range: Option<u64>) -> u64 {
    span.unwrap_or(u64::MAX).min(range.unwrap_or(u64::MAX))
}

impl Structure {
    /// The qword of `slot` as the card wrote it; 0 until then (volatile: written behind the
    /// CPU's back).
    fn qword(slot: &(Arc<PostBuild>, u32)) -> u64 {
        // SAFETY: the mapping of a buffer of at least `slot + 1` qwords, alive while `post` is;
        // the card writes it whole.
        unsafe { std::ptr::read_volatile(slot.0.data.cast::<u64>().add(slot.1 as usize)) }
    }

    /// The size a compaction copy recorded now compacts it to, if the card has written it: not
    /// 0 and no more than the structure. The copy reads the structure as its newest update left
    /// it: that update's compacted size once the card has run the update, else its full
    /// build's. The title compacts two fills after the build and updates the structure every
    /// fill in between, so the copy is recorded before the card has run the last update; the
    /// build's size is written whenever the title has read it (its readback is that qword, put
    /// into title memory after the list that wrote it has run, [`size_copied`]). D3D12 keeps an
    /// update's bytes ("the memory requirement for the output acceleration structure is the
    /// same as in the input") and does not say an update keeps the compacted size; the title
    /// takes it to, sizing the copy's destination from the build's. An update's size, written,
    /// that is larger than that range refuses the copy, counted ([`placed`]); one the card
    /// writes after the copy's recording is not seen here, and the card's copy takes that size:
    /// whether updates change it at all is counted ([`Structure::resized`]).
    fn compacted_size(&self) -> Option<u64> {
        let n = [&self.updated, &self.compacted].into_iter().flatten().map(Self::qword).find(|&n| n != 0)?;
        (n <= self.size).then_some(n)
    }

    /// Its newest update's compacted size, written, is not its full build's.
    fn resized(&self) -> bool {
        let written = |slot: &Option<(Arc<PostBuild>, u32)>| slot.as_ref().map(Self::qword).filter(|&n| n != 0);
        matches!((written(&self.updated), written(&self.compacted)), (Some(update), Some(build)) if update != build)
    }
}

/// A layer buffer the host builds of one call write their compacted sizes into
/// (D3D12 post-build information), a qword a structure built with `ALLOW_COMPACTION`: mapped,
/// zero until the card has written it (or the CPU, for one kept whole: [`kept_whole`]). Held
/// by the structures whose sizes it has (read at a compaction copy) and by the list that
/// writes it.
struct PostBuild {
    resource: ID3D12Resource,
    data: *mut u8,
}

// SAFETY: D3D12 objects are free-threaded; `data` is a persistent mapping, read, and written
// only by the recording that owns a qword before its structure is published ([`record_jobs`]).
unsafe impl Send for PostBuild {}
// SAFETY: as above.
unsafe impl Sync for PostBuild {}

// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Structure {}

/// The host structures by name, in address order: a card address in a [`Block`] for one the
/// title allocates, a title address of streamed memory for a prebuilt one (the two never meet:
/// [`structure_buffer`]). A range of streamed memory taken back finds the prebuilt structures
/// named in it ([`released`]); a block released, the structures in it ([`freed`]).
static MAP: Mutex<Option<BTreeMap<u64, Structure>>> = Mutex::new(None);

/// The last answer of each post-build slot of the title's staging buffer (its
/// address): the layer buffer holding the compacted size, where in its mapping,
/// and the frame it was recorded on (pruned in [`sweep`]).
static SLOTS: Mutex<BTreeMap<u64, (Arc<PostBuild>, usize, u64)>> = Mutex::new(BTreeMap::new());

/// The title copies `len` bytes from `from` to `to` on `l` (its `CopyBufferRegion`). True if
/// `from` is a post-build slot the host answered ([`give_sizes`]): the title's copy of a
/// compacted size into the entry's readback buffer, which its CPU reads through `Map`
/// (`tex_readback_first_qword_q`). The host's size is stored at `to` when this list has run, in
/// place of the copy (the slot's bytes in title memory are not the answer when the copy is
/// recorded).
pub(crate) fn size_copied(l: &HostList, to: usize, from: usize, len: u64) -> bool {
    if len != 8 {
        return false;
    }
    let Some((post, at, _)) = SLOTS.lock().unwrap_or_else(|e| e.into_inner()).get(&(from as u64)).cloned() else {
        return false;
    };
    l.defer_write(to as *mut u8, crate::queue::Written::Mapped(at), 8);
    l.hold(Box::new(post));
    C[C_POST_GIVEN].fetch_add(1, Ordering::Relaxed);
    true
}

fn map() -> std::sync::MutexGuard<'static, Option<BTreeMap<u64, Structure>>> {
    MAP.lock().unwrap_or_else(|e| e.into_inner())
}

/// Changes of what a top level's instance pass reads of the bottom levels in [`MAP`] (their
/// name, card address, buffer and copy), counted under the map's lock: [`live`] makes its
/// table again only after one.
static BOTTOMS: AtomicU64 = AtomicU64::new(1);

/// What the instance pass reads of a bottom level, with the chunks of its span (what a top
/// level built over it holds of its memory); `None` for a top level.
#[allow(clippy::type_complexity)]
fn bottom(s: &Structure) -> Option<(u64, usize, usize, Option<(u64, u32, u32)>)> {
    use windows::core::Interface;
    (!s.top).then(|| {
        (
            s.gpu,
            s.resource.as_raw() as usize,
            s.range.as_ref().map_or(0, |r| Arc::as_ptr(r) as usize),
            s.span.as_ref().map(|p| p.chunks()),
        )
    })
}

/// Monotonic entry generation assigned to every [`Structure`] inserted via [`put`].
static NEXT_ENTRY_GEN: AtomicU64 = AtomicU64::new(1);

/// Maps `s` at `at`.
fn put(m: &mut BTreeMap<u64, Structure>, at: u64, mut s: Structure) {
    s.entry_gen = NEXT_ENTRY_GEN.fetch_add(1, Ordering::Relaxed);
    let new = bottom(&s);
    #[cfg(feature = "diagnostics")]
    with(&ENDED, |e| e.remove(&at));
    let old = m.insert(at, s);
    if new != old.as_ref().and_then(bottom) {
        BOTTOMS.fetch_add(1, Ordering::Relaxed);
    }
}

/// Takes the structure mapped at `at` out.
fn gone(m: &mut BTreeMap<u64, Structure>, at: u64) -> Option<Structure> {
    let old = m.remove(&at);
    if old.as_ref().is_some_and(|s| !s.top) {
        BOTTOMS.fetch_add(1, Ordering::Relaxed);
    }
    old
}

/// Appends bottom-level entries and their optional holds. The table and offsets have one
/// item per bottom level; `buffers` deduplicates by `buffer_key` before cloning so shared
/// slab/arena resources are cloned once instead of once per BLAS; the other hold lists and
/// ranges contain only present values.
fn live_parts<'a, I, B, L, S, R>(
    items: I,
    count: usize,
    mut buffer_key: impl FnMut(&B) -> usize,
) -> (Vec<u64>, Vec<u32>, Vec<B>, Vec<L>, Vec<S>, Vec<R>)
where
    I: IntoIterator<
        Item = (
            bool,
            u64,
            u64,
            u32,
            &'a B,
            Option<&'a L>,
            Option<&'a S>,
            Option<&'a R>,
        ),
    >,
    B: Clone + 'a,
    L: Clone + 'a,
    S: Clone + 'a,
    R: Clone + 'a,
{
    let mut table = Vec::with_capacity(count * 2);
    let mut offsets = Vec::with_capacity(count);
    let mut seen_buffers = std::collections::HashSet::with_capacity(count.min(32));
    let mut buffers = Vec::with_capacity(count.min(32));
    let mut leases = Vec::with_capacity(count);
    let mut spans = Vec::with_capacity(count);
    let mut ranges = Vec::with_capacity(count);
    for (top, address, gpu, offset, buffer, lease, span, range) in items {
        if top {
            continue;
        }
        table.extend_from_slice(&[address, gpu]);
        offsets.push(offset);
        if seen_buffers.insert(buffer_key(buffer)) {
            buffers.push(buffer.clone());
        }
        if let Some(lease) = lease {
            leases.push(lease.clone());
        }
        if let Some(span) = span {
            spans.push(span.clone());
        }
        if let Some(range) = range {
            ranges.push(range.clone());
        }
    }
    (table, offsets, buffers, leases, spans, ranges)
}

/// The bottom levels alive, as a top level's instance pass reads them: the table of (name,
/// card address) in the order of the names (the two equal for a structure the title
/// allocates; the pass puts a prebuilt one's card address in place of its title address),
/// beside each entry the pool offset of its copy, what a top level built from the table holds
/// ([`Holds`]), and the copies' ranges.
struct Live {
    table: Vec<u64>,
    offsets: Vec<u32>,
    holds: Arc<Holds>,
    ranges: Arc<Vec<Arc<Range>>>,
}
// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Live {}
// SAFETY: as above.
unsafe impl Sync for Live {}

/// [`Live`]s made, for the report.
static TABLES: AtomicU64 = AtomicU64::new(0);

/// The last [`Live`] made and the count of [`BOTTOMS`] it was made at.
static LIVE: Mutex<Option<(u64, Arc<Live>)>> = Mutex::new(None);

/// The bottom levels alive now ([`Live`]): the one made last while no bottom level changed
/// since, else made here (the map is locked for the reading of its entries only).
fn live() -> Arc<Live> {
    let mut kept = LIVE.lock().unwrap_or_else(|e| e.into_inner());
    let (at, table, offsets, buffers, leases, spans, ranges) = {
        let m = map();
        let at = BOTTOMS.load(Ordering::Relaxed);
        if let Some((made_at, live)) = kept.as_ref()
            && *made_at == at
        {
            return live.clone();
        }
        // Build the persistent arrays directly from the map, deduplicating
        // slab/arena resources by raw COM pointer before cloning.
        let count = m.as_ref().map_or(0, |m| m.values().filter(|s| !s.top).count());
        let items = m
            .as_ref()
            .into_iter()
            .flat_map(|m| m.iter())
            .map(|(&address, s)| {
                (
                    s.top,
                    address,
                    s.gpu,
                    s.range.as_ref().map_or(NONE, |r| r.at as u32),
                    &s.resource,
                    s.lease.as_ref(),
                    s.span.as_ref(),
                    s.range.as_ref(),
                )
            });
        let (table, offsets, buffers, leases, spans, ranges) = live_parts(items, count, |r| r.as_raw() as usize);
        (at, table, offsets, buffers, leases, spans, ranges)
    };
    let live = Arc::new(Live {
        table,
        offsets,
        ranges: Arc::new(ranges),
        holds: Arc::new(Holds { buffers, leases, spans }),
    });
    TABLES.fetch_add(1, Ordering::Relaxed);
    *kept = Some((at, live.clone()));
    live
}

/// What a top level holds of the bottom levels alive when it was built ([`Live`]): the buffers
/// they lie in, each once (the arena's [`Block`], the [`Slab`]s), the prebuilt ones'
/// ranges ([`Lease`]) and the spans of the others' bytes in a reserved block ([`Span`]), so
/// that no buffer a top level's instances may name is released, no slab range is another
/// structure's, and no chunk of a bottom level's memory is unmapped, while the top level stands
/// or a list that built or used it is not reset (a top-level build may read its bottom levels).
/// (A range of the arena is the title's to hand out again, by its own order.)
struct Holds {
    #[allow(dead_code)]
    buffers: Vec<ID3D12Resource>,
    #[allow(dead_code)]
    leases: Vec<Arc<Lease>>,
    #[allow(dead_code)]
    spans: Vec<Arc<Span>>,
}
// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Holds {}
// SAFETY: as above.
unsafe impl Sync for Holds {}

/// What a top level holds, held by a list as one thing.
struct Held(#[allow(dead_code)] Arc<Holds>);
// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Held {}

/// `list` keeps what a top level holds until it is reset: the set once, whatever its
/// length.
fn keep_holds(list: &HostList, holds: &Arc<Holds>) {
    if list.first(Arc::as_ptr(holds) as usize) {
        list.hold(Box::new(Held(holds.clone())));
    }
}

/// `list` keeps the span of a structure's bytes (if it has one) until it is reset: once.
fn keep_span(list: &HostList, span: &Option<Arc<Span>>) {
    if let Some(span) = span
        && list.first(Arc::as_ptr(span) as usize)
    {
        list.hold(Box::new(span.clone()));
    }
}

/// The record at `at` ends, as the title gives the memory there back (counted: a structure
/// was there, or none was).
fn end_at(at: u64) {
    let gone = map().as_mut().and_then(|m| gone(m, at));
    C[if gone.is_some() { C_FREED } else { C_FREED_OTHER }].fetch_add(1, Ordering::Relaxed);
    ended(at, gone);
}

/// The structure at `at`, taken out of the map, ends: `s.built` drops it so
/// no new view binds it, and any live heap slots still showing it are queued
/// in `pending_ended` so their shader-visible descriptors and `Shown` backings
/// stay coupled until `REUSE_FRAMES` + GPU fence pass ([`reclaim_ended`]).
/// Dropped here, with no lock of this module held: its buffer, and its range
/// of a [`Slab`], live on while a top level or a list holds them.
fn ended(at: u64, gone: Option<Structure>) {
    let old_built = if let Some(s) = heap_slots().as_mut() {
        let old = s.built.remove(&at);
        let ready_frame = crate::frame::current().saturating_add(REUSE_FRAMES);
        let ended_slots: Vec<(SlotKey, u64)> = s
            .by_handle
            .iter()
            .filter_map(|(&handle, (title, now, serial))| {
                (*title == at).then(|| now.as_ref().map(|n| (SlotKey { handle, serial: *serial }, n.gpu))).flatten()
            })
            .collect();
        for (key, gpu) in ended_slots {
            s.pending_ended.push_back(PendingEnded { key, title: at, gpu, ready_frame, stamp: 0 });
        }
        PENDING_ENDED_COUNT.store(s.pending_ended.len(), Ordering::Release);
        old
    } else {
        None
    };
    if let Some(old) = old_built {
        crate::host::retire(old);
    }
    #[cfg(feature = "diagnostics")]
    {
        with(&MADE, |m| m.remove(&at));
        with(&TOPS, |m| m.remove(&at));
    }
    drop(gone);
}

/// The streaming allocator takes back `[at, at + len)` of its arena (`crate::pager`, a block or
/// a small page's slots, beside `crate::pieces::released`): the structures named in it end, as
/// [`freed`] ends one. On the console a prebuilt structure is bytes of its resource's memory
/// and goes with it; the title frees none. A structure the title
/// allocates is named by a card address, which never lies in streamed memory's range
/// ([`structure_buffer`]), so only prebuilt ones are found here (any other is counted).
///
/// Called under the title's pager lock and the allocator's, from a title thread: this module's
/// locks are taken one at a time here ([`MAP`], then [`HEAP_SLOTS`], the diagnostics' maps, and
/// [`SLABS`] and the positions' pool as the structures drop), and no lock of this module is held
/// where the pager's are taken.
pub(crate) fn released(at: usize, len: usize) {
    if made().is_none() || len == 0 {
        return;
    }
    let (from, to) = (at as u64, at as u64 + len as u64);
    let ended_here: Vec<(u64, Structure)> = {
        let mut m = map();
        let Some(m) = m.as_mut() else { return };
        let names: Vec<u64> = m.range(from..to).map(|(&a, _)| a).collect();
        names.into_iter().filter_map(|a| gone(m, a).map(|s| (a, s))).collect()
    };
    for (name, s) in ended_here {
        C[C_ENDED_WITH_MEMORY].fetch_add(1, Ordering::Relaxed);
        if s.lease.is_none() {
            C[C_ENDED_UNLEASED].fetch_add(1, Ordering::Relaxed);
        }
        #[cfg(feature = "diagnostics")]
        with(&ENDED, |e| e.insert(name, ()));
        ended(name, Some(s));
    }
}

/// The host GPU address of the top level a structure view names, for a translated query
/// (`draw.rs`): the host structure mapped at `title`, else our empty one; kept alive with
/// what it holds until `list` is reset. `None` before [`Ready`] is made: the dispatch is
/// dropped. Counted for the program `hash` (as logs name it), whose structure view `view`
/// (its slot: `sites::view_slot` for a program of the table, the `k` a replacement's
/// declaration gives otherwise) this is.
///
/// Beside it, from the same look-up, the address of that top level's instance array
/// ([`SLOT_INSTANCES`]): for the empty top level, or one with no instances, the pool's start
/// (a top level with no instances has no hit, so it is not read).
pub(crate) fn structure(list: &HostList, title: Option<u64>, hash: &str, view: u32) -> Option<(u64, u64)> {
    #[cfg(feature = "diagnostics")]
    if let (Some(t), Some(k)) = (title, u64::from_str_radix(hash, 16).ok().and_then(larp_shader::emit::sites::program)) {
        with(&BOUND_TOPS, |m| m.insert((k, view), t));
    }
    #[cfg(not(feature = "diagnostics"))]
    let _ = view;
    let ready = made();
    let Some(ready) = ready else {
        count(hash, P_DROPPED);
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            tracing::warn!(
                "host ray tracing: a program translated with ray queries is dispatched before the host side is ready \
                 (no builder call yet, the builder not hooked, or the tier refused): its dispatches are dropped until it is"
            );
        });
        return None;
    };
    let pool = ready.copies.gpu;
    if let Some(title) = title
        && let Some(s) = map().as_ref().and_then(|m| m.get(&title)).filter(|s| s.top)
    {
        list.keep(&s.resource);
        keep_span(list, &s.span);
        if let Some(holds) = &s.holds {
            keep_holds(list, holds);
        }
        if let Some(r) = &s.ranges {
            list.hold(Box::new(r.clone()));
        }
        let array = match &s.range {
            Some(r) => {
                list.hold(Box::new(r.clone()));
                pool + r.at
            }
            None => pool,
        };
        count(hash, P_BOUND_HOST);
        list.note_rt_read();
        return Some((s.gpu, array));
    }
    list.keep(&ready.empty);
    list.note_rt_read();
    count(hash, P_BOUND_EMPTY);
    // SAFETY: a live buffer.
    Some((unsafe { ready.empty.GetGPUVirtualAddress() }, pool))
}

// ---- the prebuilt structures' buffers ----

/// The size of a [`Slab`]. Structures are ranges of it on 256 bytes, so a structure costs its
/// own bytes and not the 64 KiB a buffer of its own is placed on; one slab is one piece of a heap of
/// `crate::heaps` (made and released without the kernel's allocation). Not measured: the sizes
/// of the prebuilt structures alive (the report gives their bytes against the slabs').
const SLAB: u64 = 4 << 20;

/// A structure over this many bytes has a slab of its own, of its size: one over half a slab
/// would leave the rest of it to smaller ones only (as `crate::pieces` gives a piece over half
/// a large buffer a buffer of its own).
const SLAB_OWN: u64 = SLAB / 2;

/// A buffer of the layer's in the structures' state that prebuilt structures lie in, several to
/// it, each in a range on 256 bytes (D3D12's alignment of a structure's address) ([`Lease`]).
struct Slab {
    resource: ID3D12Resource,
    gpu: u64,
    len: u64,
    free: Runs,
    /// Bytes leased.
    used: u64,
}

/// A dropped [`Lease`] waiting for pre-recorded lists and GPU submissions to
/// finish before its byte range returns to [`Slab::free`].
struct PendingLease {
    ready_frame: u64,
    stamp: u64,
    slab: u64,
    at: u64,
    len: u64,
    #[allow(dead_code)]
    resource: ID3D12Resource,
}

/// The slabs by the order they were made in, which is the order a range is looked for in: the
/// oldest fill first, and the newest are the first to empty and go.
struct Slabs {
    by_id: BTreeMap<u64, Slab>,
    pending: VecDeque<PendingLease>,
    next: u64,
    /// Leases alive and their bytes, for the report.
    #[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
    leases: u64,
    #[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
    leased: u64,
}

// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Slabs {}

static SLABS: Mutex<Slabs> =
    Mutex::new(Slabs { by_id: BTreeMap::new(), pending: VecDeque::new(), next: 0, leases: 0, leased: 0 });

fn slabs() -> std::sync::MutexGuard<'static, Slabs> {
    SLABS.lock().unwrap_or_else(|e| e.into_inner())
}

impl Slabs {
    /// Reclaims deferred leases whose frame and GPU submission waits are over;
    /// returns buffers of emptied slabs to retire outside [`SLABS`]'s lock.
    fn reclaim(&mut self) -> Vec<ID3D12Resource> {
        if self.pending.is_empty() {
            return Vec::new();
        }
        let frame = crate::frame::current();
        let (started, finished) = (crate::host::started(), crate::host::finished());
        for p in &mut self.pending {
            if p.stamp != 0 {
                continue;
            }
            if frame < p.ready_frame {
                break;
            }
            p.stamp = started.max(1);
        }
        let mut emptied = Vec::new();
        while let Some(front) = self.pending.front() {
            if front.stamp == 0 || finished < front.stamp {
                break;
            }
            let p = self.pending.pop_front().unwrap();
            self.leases -= 1;
            self.leased -= p.len;
            if let Some(b) = self.by_id.get_mut(&p.slab) {
                b.free.give(p.at, p.len);
                b.used -= p.len;
                if b.used == 0
                    && let Some(removed) = self.by_id.remove(&p.slab)
                {
                    emptied.push(removed.resource);
                }
            }
        }
        emptied
    }
}

/// A structure's range of a [`Slab`]: its bytes are free again when its last holder drops it
/// and [`REUSE_FRAMES`] frames plus in-flight GPU submissions have finished.
/// The holders are the structure and every top level built while the structure was alive
/// ([`Holds`]), with the lists that built or bound such a top level until their reset. So a
/// range is another structure's only once no top level that could name the first stands or is
/// in a list not yet run: when the title takes a resource's memory back relative to the last
/// top level that named its structure was not read in the title, so the layer does not rest on
/// it (the positions' copies are held the same way, [`Range`]).
///
/// A slab whose last range is given back leaves [`SLABS`] and its buffer is let go once the
/// submissions in flight have run (`crate::host::retire`).
struct Lease {
    slab: u64,
    at: u64,
    len: u64,
    resource: ID3D12Resource,
    /// The range's card address.
    gpu: u64,
}

// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Lease {}

impl Lease {
    /// A range for a structure of `size` bytes: in the first slab with room, else in a new one;
    /// over [`SLAB_OWN`] bytes, a slab of its own. `None` when no buffer could be made (counted).
    fn take(size: u64) -> Option<Lease> {
        let len = size.max(1).next_multiple_of(256);
        let (lease, emptied) = {
            let mut s = slabs();
            let emptied = s.reclaim();
            let found = if len > SLAB_OWN {
                None
            } else {
                s.by_id.iter_mut().find_map(|(&id, b)| b.free.take(len).map(|at| (id, at)))
            };
            let lease = (|| {
                let (id, at) = match found {
                    Some(f) => f,
                    None => {
                        let whole = if len > SLAB_OWN { len } else { SLAB };
                        let (resource, _) = structure_buffer(whole, "ray tracing prebuilt structures", false)?;
                        crate::host::name(&resource, || "host ray tracing: prebuilt structures".into());
                        // SAFETY: a live buffer.
                        let gpu = unsafe { resource.GetGPUVirtualAddress() };
                        let mut free = Runs::new(whole);
                        let at = free.take(len)?;
                        let id = s.next;
                        s.next += 1;
                        s.by_id.insert(id, Slab { resource, gpu, len: whole, free, used: 0 });
                        C[C_SLABS_MADE].fetch_add(1, Ordering::Relaxed);
                        (id, at)
                    }
                };
                let b = s.by_id.get_mut(&id)?;
                b.used += len;
                let (resource, gpu) = (b.resource.clone(), b.gpu + at);
                s.leases += 1;
                s.leased += len;
                Some(Lease { slab: id, at, len, resource, gpu })
            })();
            (lease, emptied)
        };
        for resource in emptied {
            C[C_SLABS_RELEASED].fetch_add(1, Ordering::Relaxed);
            crate::host::retire(resource);
        }
        lease
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let ready_frame = crate::frame::current().saturating_add(REUSE_FRAMES);
        let mut s = slabs();
        s.pending.push_back(PendingLease {
            ready_frame,
            stamp: 0,
            slab: self.slab,
            at: self.at,
            len: self.len,
            resource: self.resource.clone(),
        });
    }
}

/// The slabs now: (leases, their bytes, slabs, their bytes, slabs of one structure each).
#[cfg(feature = "diagnostics")]
fn slab_counts() -> (u64, u64, usize, u64, usize) {
    let s = slabs();
    let own = s.by_id.values().filter(|b| b.len != SLAB).count();
    (s.leases, s.leased, s.by_id.len(), s.by_id.values().map(|b| b.len).sum(), own)
}

// ---- the title's structure memory ----
//
// Lock order: the title's arena lock (taken inside its size and owns entries, `crate::bvh`)
// is never taken while a lock of this module is held; [`BLOCKS`] is taken alone, or before
// [`MAP`]'s ([`range_at`] lets it go first; [`freed`] takes them one after the other); the
// slabs' lock ([`SLABS`]) is held while a structure buffer is made, which takes no other lock
// of this module. A structure dropped under [`MAP`]'s lock gives its range back ([`SLABS`], the
// positions' pool): those are taken after [`MAP`]'s there and never before it. The reserved
// buffers' lock (`crate::sparse`) comes after every lock of this module: a span is taken or
// dropped under any of them or none (a record, a range, what a top level holds or a heap slot
// shows dropped under its lock; [`placed`] takes one with [`BLOCKS`] let go), and that module
// takes none of this one's.

/// A block of structure memory the title asked for (`xmem_alloc_wc_256_or_break`): a host
/// buffer in the structures' state, named by its card address ([`BLOCKS`]). It is a reserved
/// buffer ([`Sparse`], chunks of [`BLOCK_CHUNK`]) mapped where structures lie ([`placed`]):
/// the title sizes the arena's block for all it may hold and a top level's for its capacity,
/// not its instance count, and a structure in it is named by its address there. Where a
/// reserved buffer cannot be made the block is made whole.
struct Block {
    resource: ID3D12Resource,
    /// The reserved buffer it is; `None` for a block made whole.
    sparse: Option<Arc<Sparse>>,
    /// The size the title asked for.
    len: u64,
    /// The buffer's bytes (the size on D3D12's or a heap piece's step, or on a reserved
    /// buffer's chunk).
    width: u64,
    /// The title's arena lies over it (seen when a build or copy was given a range of it).
    #[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
    arena: bool,
}

/// The blocks alive by card address, and the addresses of blocks the title's own function made
/// where no buffer could be made (title memory: no structure is built there, and their free is
/// the title's).
struct Blocks {
    by_gpu: BTreeMap<u64, Block>,
    title: BTreeSet<u64>,
}

// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Blocks {}

static BLOCKS: Mutex<Blocks> = Mutex::new(Blocks { by_gpu: BTreeMap::new(), title: BTreeSet::new() });

fn blocks() -> std::sync::MutexGuard<'static, Blocks> {
    BLOCKS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Buffers made one after another that met streamed memory's range, at most, before the
/// making is given up (a block or slab then has no buffer).
const ASIDE_MOST: usize = 16;

/// A device-local buffer of `size` bytes in the structures' state (`what` it is for, as
/// [`buffer`] logs it) whose card range does not meet the address range of streamed memory
/// (`crate::pager::meets_window`): one that does is kept aside until another is made, then
/// released (never named by anything, it goes at once), so that the next is not the same
/// range again. A structure in such a buffer is named by its card address, a prebuilt one by
/// its address in streamed memory: so no name is both, and the title's window test on a top
/// level's view address (`xmem_bvh_tlas_srv_init_q`, which rebases an address inside window
/// A) is never true. With `reserved`, a reserved buffer ([`Sparse`], chunks of
/// [`BLOCK_CHUNK`]; its card range is its whole size, and one set aside costs no memory) where
/// one can be made, else a whole one. `None` when no buffer could be made, or every one tried
/// met the range.
fn structure_buffer(size: u64, what: &'static str, reserved: bool) -> Option<(ID3D12Resource, Option<Arc<Sparse>>)> {
    const STATE: D3D12_RESOURCE_STATES = D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE;
    let mut aside = Vec::new();
    loop {
        let sparse = if reserved { Sparse::new(size, BLOCK_CHUNK, STATE, Class::Structures) } else { None };
        let made = match sparse {
            Some(s) => {
                crate::host::note_buffer(what, s.resource(), size);
                (s.resource().clone(), Some(s))
            }
            None => {
                if reserved {
                    crate::sparse::whole(Class::Structures);
                }
                (buffer(size, STATE, what)?, None)
            }
        };
        // SAFETY: a live buffer.
        let (gpu, width) = unsafe { (made.0.GetGPUVirtualAddress(), made.0.GetDesc().Width) };
        if !crate::pager::meets_window(gpu, width) {
            return Some(made);
        }
        C[C_ASIDE].fetch_add(1, Ordering::Relaxed);
        if aside.len() >= ASIDE_MOST {
            tracing::warn!(
                tries = ASIDE_MOST + 1,
                size,
                "host ray tracing: every structure buffer made met streamed memory's address range; none is made"
            );
            return None;
        }
        aside.push(made);
    }
}

/// In place of `xmem_alloc_wc_256_or_break(size)`: a host buffer of `size` bytes in the
/// structures' state ([`structure_buffer`]), and its card address, the name the title uses for
/// the block from now on. The title's own function (`title`) makes it without host ray tracing
/// ([`ready`]), and where no buffer could be made: rather than a null the title breaks on,
/// title memory, in which every build is then refused as in no block of ours (counted, said
/// once), and whose free is the title's.
pub(crate) fn block(size: u64, title: impl FnOnce(u64) -> u64) -> u64 {
    if ready().is_none() {
        return title(size);
    }
    let Some((resource, sparse)) = structure_buffer(size, "ray tracing structure memory", true) else {
        C[C_BLOCKS_TITLE].fetch_add(1, Ordering::Relaxed);
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| {
            tracing::warn!(
                size,
                "host ray tracing: no buffer for a block of the title's structure memory; the title's function makes it \
                 in title memory, and no structure is built in it"
            );
        });
        let at = title(size);
        if at != 0 {
            blocks().title.insert(at);
        }
        return at;
    };
    crate::host::name(&resource, || format!("host ray tracing: structure memory, {size} bytes"));
    // SAFETY: a live buffer.
    let (gpu, width) = unsafe { (resource.GetGPUVirtualAddress(), resource.GetDesc().Width) };
    blocks().by_gpu.insert(gpu, Block { resource, sparse, len: size, width, arena: false });
    C[C_BLOCKS_MADE].fetch_add(1, Ordering::Relaxed);
    tracing::trace!(at = format_args!("{gpu:#x}"), size, "host ray tracing: a block of the title's structure memory made");
    gpu
}

/// In place of `xmem_free_bvh(at)`: what the title gives back. True: the title's own function
/// runs after (it gives the address to the arena or the write-combined heap).
///
/// - A range the title's arena handed out (its owns entry, then its size entry not 0): the
///   record there ends, and the arena has the range back by the title's own free.
/// - A block of ours: the records in it end and its buffer is released once the submissions in
///   flight have run (`crate::host::retire`; a list or top level holding it keeps it until
///   then). The arena's block has the address of the first range the arena can hand out: the
///   arena's size entry tells them apart, 0 for its base when nothing is handed out there,
///   which is so whenever the title frees the block (at a re-creation after everything was
///   evicted, while the old arena is current; at the device's end, with the arena gone).
/// - A block the title's function made (no buffer): the title's.
/// - Anything else (no caller was found to pass one: a prebuilt entry's +0x20 is freed only
///   when the write-combined heap owns it, `xmem_bvh_deferred_free_list_flush_q`): counted,
///   its record (if any) ends, and the title's function does what it does with it.
///
/// Without host ray tracing nothing here was made, and the title's function runs.
pub(crate) fn freed(at: u64) -> bool {
    if at == 0 || made().is_none() {
        return true;
    }
    // The title's arena first: its entries take a lock of the title's.
    if crate::bvh::in_arena(at) && crate::bvh::handed_out(at) != 0 {
        end_at(at);
        arrays_end(at, 1);
        return true;
    }
    let (block, title) = {
        let mut b = blocks();
        match b.by_gpu.remove(&at) {
            Some(block) => (Some(block), false),
            None => (None, b.title.remove(&at)),
        }
    };
    if let Some(block) = block {
        let ended_here: Vec<(u64, Structure)> = {
            let mut m = map();
            m.as_mut().map_or_else(Vec::new, |m| {
                let names: Vec<u64> = m.range(at..at + block.len).map(|(&a, _)| a).collect();
                names.into_iter().filter_map(|a| gone(m, a).map(|s| (a, s))).collect()
            })
        };
        for (name, s) in ended_here {
            ended(name, Some(s));
        }
        arrays_end(at, block.len);
        C[C_BLOCKS_RELEASED].fetch_add(1, Ordering::Relaxed);
        // (a reserved block's memory goes once no span of it is left either)
        crate::host::retire((block.resource, block.sparse));
        return false;
    }
    if !title {
        C[C_FREED_NEITHER].fetch_add(1, Ordering::Relaxed);
        static SAID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        if SAID.fetch_add(1, Ordering::Relaxed) < 8 {
            tracing::warn!(
                at = format_args!("{at:#x}"),
                "host ray tracing: the title frees structure memory at an address that is neither a range its arena \
                 handed out nor a block; the title's function frees it (the first 8 are said)"
            );
        }
        end_at(at);
        arrays_end(at, 1);
    }
    true
}

/// The block a structure the title allocated at `dest` lies in, and the size of the range the
/// title gave it: the arena's size entry for an address in the arena's block (0 for one it did
/// not hand out), the block's size for a block's own address, else 0; with the block's
/// reserved buffer and `dest`'s offset in it. `None`: in no block of ours. Calls the arena's
/// entries, which take a lock of the title's: with no lock of the layer held.
#[allow(clippy::type_complexity)]
fn range_at(dest: u64) -> Option<(ID3D12Resource, u64, Option<(Arc<Sparse>, u64)>)> {
    let in_arena = crate::bvh::in_arena(dest);
    let handed = if in_arena { crate::bvh::handed_out(dest) } else { 0 };
    let mut b = blocks();
    let (&base, block) = b.by_gpu.range_mut(..=dest).next_back()?;
    if dest >= base + block.len {
        return None;
    }
    let range = if in_arena {
        block.arena = true;
        handed
    } else if dest == base {
        block.len
    } else {
        0
    };
    Some((block.resource.clone(), range, block.sparse.clone().map(|s| (s, dest - base))))
}

/// Where a build or copy of the title's at `dest` goes: its block's buffer, when the host's
/// size `need` fits the range the title gave it ([`range_at`]), with the span of its `need`
/// bytes in a reserved block: taken here, so that they are mapped before the list that writes
/// them runs (a chunk is mapped before the first build into it: mapping a tile into an
/// acceleration structure invalidates its contents). Else refused, counted, and the record at
/// `dest` ends (the title's structure there is not built); refused too where no heap memory can
/// be had for the span (counted by `crate::sparse`). `what`: the kind of call, for the line.
/// With the block and the span, the range itself: a build is checked against it again where it
/// is recorded ([`build_room`]), with no lock of the title's taken there.
fn placed(
    dest: u64,
    need: u64,
    what: &'static str,
) -> Option<(ID3D12Resource, Option<Arc<Span>>, u64)> {
    let refuse = |why: Option<usize>| {
        if let Some(why) = why {
            C[why].fetch_add(1, Ordering::Relaxed);
        }
        map().as_mut().and_then(|m| gone(m, dest));
        None
    };
    if !is_as_aligned(dest) {
        Refusal::Alignment.count();
        return refuse(None);
    }
    match range_at(dest) {
        None | Some((_, 0, _)) => refuse(Some(C_UNPLACED)),
        Some((_, range, _)) if need > range => {
            static SAID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            if SAID.fetch_add(1, Ordering::Relaxed) < 8 {
                tracing::warn!(
                    at = format_args!("{dest:#x}"),
                    host = need,
                    range,
                    what,
                    "host ray tracing: a structure's host size is larger than the range the title gave it; refused \
                     (the first 8 are said)"
                );
            }
            refuse(Some(C_LARGER))
        }
        Some((block, range, None)) => Some((block, None, range)),
        Some((block, range, Some((sparse, at)))) => match sparse.span(at, need) {
            Some(span) => Some((block, Some(Arc::new(span)), range)),
            None => refuse(None),
        },
    }
}

/// Streamed memory's range `[base, base + len)` was reserved (`crate::pager::open`): a
/// structure buffer made before it, whose card range meets it, is counted and said (none is
/// expected: the title makes its structure memory after its pager's).
pub(crate) fn window_opened(base: u64, len: u64) {
    let meets = |gpu: u64, width: u64| gpu < base + len && base < gpu + width;
    let blocks = blocks().by_gpu.iter().filter(|(g, b)| meets(**g, b.width)).count();
    let slabs = slabs().by_id.values().filter(|b| meets(b.gpu, b.len)).count();
    let n = (blocks + slabs) as u64;
    if n > 0 {
        MET_AT_OPEN.fetch_add(n, Ordering::Relaxed);
        tracing::warn!(
            n,
            "host ray tracing: structure buffers made before streamed memory's range was reserved meet it"
        );
    }
}

/// The blocks alive: (the arena's: blocks, bytes; the others': blocks, bytes).
#[cfg(feature = "diagnostics")]
fn block_counts() -> (u64, u64, u64, u64) {
    let b = blocks();
    let (arena, other): (Vec<&Block>, Vec<&Block>) = b.by_gpu.values().partition(|b| b.arena);
    let bytes = |v: &[&Block]| v.iter().map(|b| b.width).sum::<u64>();
    (arena.len() as u64, bytes(&arena), other.len() as u64, bytes(&other))
}

// ---- heap slots ----
//
// Title view-heap slots that hold a structure view show, at the same host index, the host top
// level at that view's address: for programs that pick their structure from the heap by an
// index they read from memory. A top level's name is its card address and never changes, so
// a slot shows our empty top level until the first build there has run ([`Remake`], once per
// top level), and that address from then on; a build afterwards is in place and changes only
// what the slot keeps ([`shown_built`]). (Before the first build the address holds no
// structure D3D12 may trace; the title's window test leaves the view's address as it is.)

/// A top level, as a heap slot shows it and keeps it: its buffer, the span of its bytes in a
/// reserved block, and the bottom levels it holds.
#[derive(Clone)]
struct Shown {
    resource: ID3D12Resource,
    gpu: u64,
    span: Option<Arc<Span>>,
    holds: Option<Arc<Holds>>,
}

/// A heap slot whose top-level structure ended (`ended`): its live GPU
/// descriptor and `Shown` backing stay coupled in `Slots::by_handle` until
/// `ready_frame` + GPU submission fence pass so neither in-flight nor
/// pre-recorded dispatches read a torn or freed TLAS descriptor.
struct PendingEnded {
    key: SlotKey,
    title: u64,
    gpu: u64,
    ready_frame: u64,
    stamp: u64,
}

/// The slots, by the title slot's handle: the title address of the top level its view names,
/// and what it shows (`None`: a null view, made before [`Ready`]).
#[derive(Default)]
struct Slots {
    by_handle: crate::host::FastMap<u64, (u64, Option<Shown>, u64)>,
    // A handle, title address and GPU address can all be reused.
    serial: u64,
    /// By title address, the newest top level whose build has finished: what a slot shows.
    built: crate::host::FastMap<u64, Shown>,
    /// Slots whose top level ended and are waiting for `REUSE_FRAMES` + GPU
    /// fence before their host descriptor is remade to `empty` (or nulled)
    /// and their `Shown` retired.
    pending_ended: VecDeque<PendingEnded>,
}

// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Slots {}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct SlotKey {
    handle: u64,
    serial: u64,
}

impl Slots {
    fn replace(&mut self, handle: u64, title: u64, now: Option<Shown>) -> Option<Shown> {
        HEAP_SLOTS_GEN.fetch_add(1, Ordering::AcqRel);
        self.serial = self.serial.wrapping_add(1);
        self.by_handle.insert(handle, (title, now, self.serial)).and_then(|(_, old, _)| old)
    }

    fn remove(&mut self, handle: u64, expected: Option<u64>) -> Option<Shown> {
        if let std::collections::hash_map::Entry::Occupied(slot) = self.by_handle.entry(handle)
            && expected.is_none_or(|serial| serial == slot.get().2)
        {
            // Removing an unmade slot changes the snapshot but returns None.
            HEAP_SLOTS_GEN.fetch_add(1, Ordering::AcqRel);
            return slot.remove().1;
        }
        None
    }
}

static HEAP_SLOTS: Mutex<Option<Slots>> = Mutex::new(None);
/// Whole snapshot epoch, distinct from the serial identifying one slot.
/// Writers bump it under HEAP_SLOTS before publishing a descriptor or
/// changing its backing. An overlapping re-walk takes that same lock.
static HEAP_SLOTS_GEN: AtomicU64 = AtomicU64::new(0);
/// Current number of entries in `Slots::pending_ended` (O(1) fast-path check).
static PENDING_ENDED_COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn heap_slots() -> std::sync::MutexGuard<'static, Option<Slots>> {
    HEAP_SLOTS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Counts: remakes retired (at a build's submission), remakes run (when it finished), slots made
/// while the host side was not ready, dispatches of programs that read heap structures, those
/// dispatched while no slot showed a structure.
const H_RETIRED: usize = 0;
const H_RUN: usize = 1;
const H_UNREADY: usize = 2;
const H_DISPATCHES: usize = 3;
const H_NONE_SHOWN: usize = 4;
static H: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];
/// Current number of entries in `HEAP_SLOTS.by_handle`, so [`unshow`] avoids
/// locking on ordinary non-RT descriptor updates.
static HEAP_SLOTS_COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Title slot `handle` no longer holds a structure view: removes it from
/// `HEAP_SLOTS.by_handle` and retires any `Shown` (and its `Arc<Holds>`) it kept.
pub(crate) fn unshow(handle: u64) {
    unshow_if(handle, None);
}

// Remaking the descriptor may call show or unshow. Never hold HEAP_SLOTS
// across it. If the heap is gone, retire only the exact slot we inspected.
fn remake_stale(key: SlotKey) {
    if !crate::slotfree::waits(key.handle)
        && !crate::descriptor::remake(key.handle, crate::descriptor::host::By::Write)
    {
        unshow_if(key.handle, Some(key.serial));
    }
}

fn unshow_if(handle: u64, expected: Option<u64>) {
    if HEAP_SLOTS_COUNT.load(Ordering::Relaxed) == 0 {
        return;
    }
    let old = {
        let mut s = heap_slots();
        let Some(s) = s.as_mut() else { return };
        let old = s.remove(handle, expected);
        HEAP_SLOTS_COUNT.store(s.by_handle.len(), Ordering::Relaxed);
        old
    };
    if let Some(old) = old {
        crate::host::retire(old);
    }
}

/// Drains `Slots::pending_ended` entries whose `REUSE_FRAMES` + GPU fence
/// wait has completed, revalidating each slot before remaking its host
/// descriptor (to `ready.empty` or a newer view) and retiring its old `Shown`.
/// Only rewrites descriptors at a GPU-idle point (`started == finished`) so no
/// in-flight dispatch can concurrently fetch a slot being updated.
pub(crate) fn reclaim_ended() {
    if PENDING_ENDED_COUNT.load(Ordering::Acquire) == 0 {
        return;
    }
    let frame = crate::frame::current();
    let (started, finished) = crate::host::submissions();
    let to_remake: Vec<SlotKey> = {
        let mut s = heap_slots();
        let Some(s) = s.as_mut() else {
            PENDING_ENDED_COUNT.store(0, Ordering::Release);
            return;
        };
        for p in s.pending_ended.iter_mut() {
            if p.stamp == 0 && frame >= p.ready_frame {
                p.stamp = started.max(1);
            }
        }
        if started != finished {
            return;
        }
        let mut ready = Vec::new();
        while let Some(front) = s.pending_ended.front() {
            if front.stamp == 0 || finished < front.stamp {
                break;
            }
            let p = s.pending_ended.pop_front().unwrap();
            if let Some((title, Some(now), serial)) = s.by_handle.get(&p.key.handle)
                && *serial == p.key.serial
                && *title == p.title
                && now.gpu == p.gpu
                && s.built.get(&p.title).is_none_or(|b| b.gpu != p.gpu)
            {
                ready.push(p.key);
            }
        }
        PENDING_ENDED_COUNT.store(s.pending_ended.len(), Ordering::Release);
        ready
    };
    for key in to_remake {
        remake_stale(key);
    }
}

/// Periodic cleanup (called once a second from `crate::host::sweep`):
/// - drops a stale cached [`LIVE`] table whose bottom levels have changed;
/// - drains ended RTAS heap slots whose frame+fence wait has elapsed;
/// - sweeps stale `HEAP_SLOTS.by_handle` entries even when no shader uses
///   `heap_structures`;
/// - prunes old post-build staging entries in [`SLOTS`].
pub(crate) fn sweep() {
    {
        let mut kept = LIVE.lock().unwrap_or_else(|e| e.into_inner());
        if kept.as_ref().is_some_and(|(made_at, _)| *made_at != BOTTOMS.load(Ordering::Relaxed)) {
            *kept = None;
        }
    }
    // Prune `HEAP_SLOTS.built` entries whose top-level structure is no longer
    // in `MAP`, or is at another GPU address (e.g. removed by a build/copy
    // refusal path that bypassed `ended`).
    // Any live heap slots still showing those dead top levels are queued on
    // `pending_ended` (matching `ended()`) so their descriptors and `Shown`
    // backings stay coupled until `reclaim_ended()` remakes them at a GPU-idle
    // point.
    let retired_built: Vec<Shown> = {
        let m = map();
        let mut s = heap_slots();
        let mut retired = Vec::new();
        if let Some(s) = s.as_mut() {
            // Dead, or a top level made again at the address at another GPU
            // address (as `Remake::drop` tells them apart).
            let dead: Vec<u64> = s
                .built
                .iter()
                .filter(|(k, b)| m.as_ref().and_then(|m| m.get(k)).is_none_or(|st| !st.top || st.gpu != b.gpu))
                .map(|(&k, _)| k)
                .collect();
            let ready_frame = crate::frame::current().saturating_add(REUSE_FRAMES);
            let dead: crate::host::FastSet<u64> =
                dead.into_iter().filter(|k| s.built.remove(k).map(|old| retired.push(old)).is_some()).collect();
            if !dead.is_empty() {
                // One pass over the shown slots and one over what waits, not
                // one per dead top level.
                let waiting: crate::host::FastSet<SlotKey> =
                    s.pending_ended.iter().filter(|p| dead.contains(&p.title)).map(|p| p.key).collect();
                let ended_slots: Vec<(SlotKey, u64, u64)> = s
                    .by_handle
                    .iter()
                    .filter_map(|(&handle, (title, now, serial))| {
                        let key = SlotKey { handle, serial: *serial };
                        (dead.contains(title) && !waiting.contains(&key)).then_some((key, *title, now.as_ref()?.gpu))
                    })
                    .collect();
                for (key, title, gpu) in ended_slots {
                    s.pending_ended.push_back(PendingEnded { key, title, gpu, ready_frame, stamp: 0 });
                }
            }
            PENDING_ENDED_COUNT.store(s.pending_ended.len(), Ordering::Release);
        }
        retired
    };
    for old in retired_built {
        crate::host::retire(old);
    }
    reclaim_ended();
    if HEAP_SLOTS_COUNT.load(Ordering::Relaxed) != 0 {
        let entries: Vec<(SlotKey, u64)> = heap_slots()
            .as_ref()
            .map(|s| s.by_handle.iter().map(|(&handle, &(title, _, serial))| (SlotKey { handle, serial }, title)).collect())
            .unwrap_or_default();
        for (key, title) in entries {
            if !crate::slotfree::waits(key.handle) && crate::descriptor::structure_view_at(key.handle) != Some(title) {
                remake_stale(key);
            }
        }
    }
    let spans = ranges().as_mut().map(Pool::reclaim).unwrap_or_default();
    drop(spans);
    let emptied = slabs().reclaim();
    for resource in emptied {
        C[C_SLABS_RELEASED].fetch_add(1, Ordering::Relaxed);
        crate::host::retire(resource);
    }
    let now = crate::frame::current();
    SLOTS.lock().unwrap_or_else(|e| e.into_inner()).retain(|_, (_, _, frame)| now.saturating_sub(*frame) < 600);
}

/// Makes the host slot at `at` for the title slot `handle`, which holds a structure view of the
/// top level at `title`: a structure view of the newest top level built there, else of our empty
/// one. What the slot keeps; `None` before [`Ready`] is made (the slot is made null, and made
/// again at the first bind of a program that reads it).
pub(crate) fn show(handle: u64, title: u64, at: D3D12_CPU_DESCRIPTOR_HANDLE) -> Option<ID3D12Resource> {
    let mut s = heap_slots();
    let s = s.get_or_insert_with(Slots::default);
    let shown = s.built.get(&title).cloned().or_else(|| {
        made().map(|r| Shown {
            resource: r.empty.clone(),
            // SAFETY: a live buffer.
            gpu: unsafe { r.empty.GetGPUVirtualAddress() },
            span: None,
            holds: None,
        })
    });
    let Some(shown) = shown else {
        H[H_UNREADY].fetch_add(1, Ordering::Relaxed);
        if let Some(old) = s.replace(handle, title, None) {
            crate::host::retire(old);
        }
        HEAP_SLOTS_COUNT.store(s.by_handle.len(), Ordering::Relaxed);
        return None;
    };
    let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: DXGI_FORMAT_UNKNOWN,
        ViewDimension: D3D12_SRV_DIMENSION_RAYTRACING_ACCELERATION_STRUCTURE,
        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
            RaytracingAccelerationStructure: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_SRV { Location: shown.gpu },
        },
    };
    let host = host()?;
    let resource = shown.resource.clone();
    let old = s.replace(handle, title, Some(shown));
    // SAFETY: a slot of our heap; a structure view names no resource.
    unsafe { host.device.CreateShaderResourceView(None::<&ID3D12Resource>, Some(&desc), at) };
    crate::shows::wrote(at, None, "as a structure's view");
    // What it showed before goes once the submissions running now have finished.
    if let Some(old) = old {
        crate::host::retire(old);
    }
    HEAP_SLOTS_COUNT.store(s.by_handle.len(), Ordering::Relaxed);
    Some(resource)
}

/// The top level at `dest` was built on `l` into `gpu` (its name), its bytes' span `span`: if
/// the slots of `dest` do not show it yet (its first build), they show it once `l`'s
/// submission has finished ([`Remake`]), the empty top level until then; else they keep what
/// it holds now.
fn shown_built(
    l: &HostList,
    dest: u64,
    resource: &ID3D12Resource,
    gpu: u64,
    span: &Option<Arc<Span>>,
    holds: &Option<Arc<Holds>>,
) {
    {
        let mut s = heap_slots();
        if let Some(s) = s.as_mut()
            && s.built.get(&dest).is_some_and(|b| b.gpu == gpu)
        {
            // Built in place: the slots show this buffer already, and keep what it holds now
            // (the bottom levels of before go once the submissions running now have finished;
            // a list that binds the slots keeps them too, `heap_structures`).
            HEAP_SLOTS_GEN.fetch_add(1, Ordering::AcqRel);
            let shown = s.built.get_mut(&dest).into_iter().chain(
                s.by_handle.values_mut().filter(|(t, _, _)| *t == dest).filter_map(|(_, now, _)| now.as_mut()),
            );
            for now in shown.filter(|n| n.gpu == gpu) {
                if let Some(old) = std::mem::replace(&mut now.holds, holds.clone()) {
                    crate::host::retire(old);
                }
                if let Some(old) = std::mem::replace(&mut now.span, span.clone()) {
                    crate::host::retire(old);
                }
            }
            return;
        }
    }
    let shown = Shown { resource: resource.clone(), gpu, span: span.clone(), holds: holds.clone() };
    l.defer_host(move || {
        H[H_RETIRED].fetch_add(1, Ordering::Relaxed);
        crate::host::retire(Remake { dest, shown: Some(shown.clone()) });
    });
}

/// Dropped when the submission that builds a top level has finished: the slots of `dest` show it.
struct Remake {
    dest: u64,
    shown: Option<Shown>,
}

impl Drop for Remake {
    fn drop(&mut self) {
        let Some(shown) = self.shown.take() else { return };
        H[H_RUN].fetch_add(1, Ordering::Relaxed);
        let handles: Vec<SlotKey> = {
            // Lock order matches `released` (`MAP`, then `HEAP_SLOTS`): do not
            // resurrect a top level in `s.built` if `ended` already removed it
            // while this build submission was in flight.
            let m = map();
            let alive = m.as_ref().and_then(|m| m.get(&self.dest)).is_some_and(|s| s.top && s.gpu == shown.gpu);
            if !alive {
                drop(m);
                crate::host::retire(shown);
                return;
            }
            let mut s = heap_slots();
            let s = s.get_or_insert_with(Slots::default);
            let gpu = shown.gpu;
            if let Some(old) = s.built.insert(self.dest, shown) {
                crate::host::retire(old);
            }
            s.by_handle
                .iter()
                .filter(|(_, (title, now, _))| *title == self.dest && now.as_ref().is_none_or(|n| n.gpu != gpu))
                .map(|(&handle, &(_, _, serial))| SlotKey { handle, serial })
                .collect()
        };
        // Only a slot that still holds a view of this top level is remade to
        // it; a slot held back by `slotfree` keeps its descriptor and `Shown`
        // intact until `slotfree::send()` releases it; any other stale slot is
        // remade/nulled before its `Shown` is retired.
        let mut now = Vec::new();
        let mut stale = Vec::new();
        for key in handles {
            if crate::slotfree::waits(key.handle) {
                continue;
            }
            if crate::descriptor::structure_view_at(key.handle) == Some(self.dest) {
                now.push(key.handle);
            } else {
                stale.push(key);
            }
        }
        for key in stale {
            remake_stale(key);
        }
        for handle in now {
            crate::descriptor::remake(handle, crate::descriptor::host::By::Write);
        }
    }
}

/// Classifies snapshotted `(slot key, title, is_unmade)` heap slots into
/// `stale` (descriptor no longer names `title` and not held by `slotfree`)
/// and `unmade` (needs initial host descriptor creation; excludes handles
/// already classified as `stale` so they are not remade twice).
fn classify_heap_slots(
    entries: &[(SlotKey, u64, bool)],
    mut waits: impl FnMut(u64) -> bool,
    mut view_at: impl FnMut(u64) -> Option<u64>,
) -> (Vec<SlotKey>, Vec<u64>) {
    let mut stale = Vec::new();
    let mut unmade = Vec::new();
    for &(key, t, is_unmade) in entries {
        if waits(key.handle) {
            continue;
        }
        if view_at(key.handle) != Some(t) {
            stale.push(key);
        } else if is_unmade {
            unmade.push(key.handle);
        }
    }
    (stale, unmade)
}

/// At a bind of a program that picks structures from the view heap (`shader_replace`, a
/// `.views` file's `heap` line) on `list`: the slots made before the host side was ready are
/// made, and the list keeps what every slot shows and the structure at its title address now
/// (an in-place rebuild changes what a top level holds). False before [`Ready`] is made: the
/// dispatch is dropped (counted for `hash`).
pub(crate) fn heap_structures(list: &HostList, hash: &str) -> bool {
    if made().is_none() {
        count(hash, P_DROPPED);
        return false;
    }
    list.note_rt_read();
    H[H_DISPATCHES].fetch_add(1, Ordering::Relaxed);
    // Single `HEAP_SLOTS` lock on the common path (no stale or unmade slots):
    // keep every shown slot now and snapshot `(slot key, title, is_unmade)` for
    // outside-the-lock validation against title descriptor memory and `slotfree`.
    let mut entries: Vec<(SlotKey, u64, bool)> = Vec::new();
    let mut titles: BTreeSet<u64> = BTreeSet::new();
    let mut shown = 0usize;
    let snapshot;
    {
        let s = heap_slots();
        snapshot = HEAP_SLOTS_GEN.load(Ordering::Acquire);
        if let Some(s) = s.as_ref() {
            entries.reserve(s.by_handle.len());
            for (&handle, (title, now, serial)) in &s.by_handle {
                entries.push((SlotKey { handle, serial: *serial }, *title, now.is_none()));
                if let Some(now) = now {
                    shown += 1;
                    list.keep(&now.resource);
                    keep_span(list, &now.span);
                    if let Some(holds) = &now.holds {
                        keep_holds(list, holds);
                    }
                }
                titles.insert(*title);
            }
        }
    }
    // A slot the title wrote with another view since is remade/nulled here,
    // except slots held back by `slotfree` (whose descriptor and `Shown` stay
    // coupled until `slotfree::send()` releases them).
    let (stale, unmade) =
        classify_heap_slots(&entries, crate::slotfree::waits, crate::descriptor::structure_view_at);
    // Keep both generations on the list. A concurrent replacement can
    // validate against the same title without producing any stale keys.
    if !stale.is_empty() || !unmade.is_empty() || HEAP_SLOTS_GEN.load(Ordering::Acquire) != snapshot {
        for key in stale {
            remake_stale(key);
        }
        for handle in unmade {
            crate::descriptor::remake(handle, crate::descriptor::host::By::Write);
        }
        titles.clear();
        shown = 0;
        if let Some(s) = heap_slots().as_ref() {
            for (title, now, _) in s.by_handle.values() {
                if let Some(now) = now {
                    shown += 1;
                    list.keep(&now.resource);
                    keep_span(list, &now.span);
                    if let Some(holds) = &now.holds {
                        keep_holds(list, holds);
                    }
                }
                titles.insert(*title);
            }
        }
    }
    if !titles.is_empty()
        && let Some(m) = map().as_ref()
    {
        for title in &titles {
            if let Some(s) = m.get(title).filter(|s| s.top) {
                list.keep(&s.resource);
                keep_span(list, &s.span);
                if let Some(holds) = &s.holds {
                    keep_holds(list, holds);
                }
            }
        }
    }
    if shown == 0 {
        H[H_NONE_SHOWN].fetch_add(1, Ordering::Relaxed);
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            tracing::warn!(
                hash,
                "host ray tracing: a program that picks structures from the view heap is dispatched while no heap slot \
                 shows a structure: a slot its records name holds no structure view of the layer's"
            );
        });
    }
    true
}

/// The slots showing a host top level and the empty one, and the [`H`] counts.
#[cfg(feature = "diagnostics")]
fn heap_counts() -> [u64; 7] {
    let (mut host, mut empty) = (0u64, 0u64);
    let empty_gpu = made().map(|r| {
        // SAFETY: a live buffer.
        unsafe { r.empty.GetGPUVirtualAddress() }
    });
    if let Some(s) = heap_slots().as_ref() {
        for (_, now, _) in s.by_handle.values() {
            match now {
                Some(n) if Some(n.gpu) == empty_gpu => empty += 1,
                Some(_) => host += 1,
                None => {}
            }
        }
    }
    let h = |i: usize| H[i].load(Ordering::Relaxed);
    [host, empty, h(H_RETIRED), h(H_RUN), h(H_UNREADY), h(H_DISPATCHES), h(H_NONE_SHOWN)]
}

/// The pool's address ([`SLOT_POOL`]); `None` before [`Ready`] is made.
pub(crate) fn pool() -> Option<u64> {
    Some(made()?.copies.gpu)
}

/// The host address of the sites' counters (`larp_shader::emit::sites::SLOT_RT_COUNTS`).
pub(crate) fn counters() -> Option<u64> {
    // SAFETY: a live buffer.
    made().map(|r| unsafe { r.counts.GetGPUVirtualAddress() })
}

/// A listed program bound with its walks (its translation without queries).
pub(crate) fn walks_bound(hash: &str) {
    count(hash, P_WALKS_BOUND);
    static SAID: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
    if !said.iter().any(|h| h == hash) {
        said.push(hash.to_owned());
        tracing::warn!(hash, "host ray tracing: a program with query sites runs with its walks (its translation says why)");
    }
}

/// A program that reads title memory by address and traces no host structure is bound for a
/// dispatch: one of the title's programs with a node test that is neither in the site table
/// nor replaced, whose walks read title memory where nothing
/// builds a structure. The first of each program is said once; diagnostics builds count the
/// dispatches by program for the report.
pub(crate) fn walks_unbuilt(hash: &str) {
    {
        static SAID: Mutex<Vec<String>> = Mutex::new(Vec::new());
        let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
        if !said.iter().any(|h| h == hash) {
            said.push(hash.to_owned());
            tracing::warn!(
                hash,
                "host ray tracing: a program runs with its walks of the console's structures, which nothing builds"
            );
        }
    }
    #[cfg(feature = "diagnostics")]
    {
        let mut u = UNBUILT.lock().unwrap_or_else(|e| e.into_inner());
        match u.iter_mut().find(|e| e.0 == hash) {
            Some(e) => e.1 += 1,
            None => u.push((hash.to_owned(), 1)),
        }
    }
}

/// [`walks_unbuilt`]'s dispatches since the last report: program, count.
#[cfg(feature = "diagnostics")]
static UNBUILT: Mutex<Vec<(String, u64)>> = Mutex::new(Vec::new());

// ---- the hooks ----

/// Reads a `T` of title memory (`None` if null, unreadable, or the range
/// overflows `u64`).
fn read<T: Copy + Default>(at: u64) -> Option<T> {
    if at == 0 || at.checked_add(size_of::<T>() as u64).is_none() {
        return None;
    }
    let mut v = T::default();
    // SAFETY: `v` is plain data of that many bytes.
    let bytes = unsafe { std::slice::from_raw_parts_mut((&raw mut v).cast::<u8>(), size_of::<T>()) };
    crate::host::read_into(at as *const u8, bytes).then_some(v)
}

/// Reads `N` raw bytes of title memory at `at` through `host::read_into`
/// (`None` if null, unreadable, or `[at, at + N)` overflows `u64`).
fn read_array<const N: usize>(at: u64) -> Option<[u8; N]> {
    if at == 0 || at.checked_add(N as u64).is_none() {
        return None;
    }
    let mut bytes = [0u8; N];
    crate::host::read_into(at as *const u8, &mut bytes).then_some(bytes)
}

/// Preserves refusal ordering when a 56-byte geometry read fails: if the
/// leading 4-byte geometry type is readable and nonzero, classify it as
/// `Refusal::Procedural` rather than `Refusal::Unreadable`.
fn unreadable_geometry(addr: Option<u64>) -> Refusal {
    if addr.and_then(read::<u32>).is_some_and(|kind| kind != 0) {
        Refusal::Procedural
    } else {
        Refusal::Unreadable
    }
}

#[inline]
fn le_u32(raw: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([raw[off], raw[off + 1], raw[off + 2], raw[off + 3]])
}

#[inline]
fn le_u64(raw: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([
        raw[off],
        raw[off + 1],
        raw[off + 2],
        raw[off + 3],
        raw[off + 4],
        raw[off + 5],
        raw[off + 6],
        raw[off + 7],
    ])
}

/// Visits each `N`-byte descriptor in `[base, base + count * N)` through
/// `host::read_into` in stack-allocated chunks of `CHUNK` descriptors, falling
/// back element-by-element on a partial chunk failure so earlier valid entries
/// and exact refusal ordering are preserved without bypassing `safecopy::read`
/// or `vmcalls` diagnostics.
fn for_each_desc<const N: usize, const CHUNK: usize, E>(
    base: u64,
    count: u64,
    mut f: impl FnMut(u64, Option<u64>, Option<&[u8; N]>) -> Result<(), E>,
) -> Result<(), E> {
    let mut buf = [[0u8; N]; CHUNK];
    let mut i = 0u64;
    while i < count {
        let take = (count - i).min(CHUNK as u64) as usize;
        let chunk_addr = i.checked_mul(N as u64).and_then(|off| base.checked_add(off));
        let chunk_ok = chunk_addr.is_some_and(|at| {
            at != 0
                && at.checked_add((take * N) as u64).is_some()
                && crate::host::read_into(at as *const u8, buf[..take].as_flattened_mut())
        });
        if chunk_ok {
            let start = chunk_addr.unwrap();
            for (k, raw) in buf[..take].iter().enumerate() {
                f(i + k as u64, Some(start + (k * N) as u64), Some(raw))?;
            }
        } else {
            for k in 0..take {
                let idx = i + k as u64;
                let addr = idx.checked_mul(N as u64).and_then(|off| base.checked_add(off));
                let single = addr.and_then(read_array::<N>);
                f(idx, addr, single.as_ref())?;
            }
        }
        i += take as u64;
    }
    Ok(())
}

/// One structure of a call, as the host builds it.
struct Job {
    dest: u64,
    /// Optional out-of-place `PERFORM_UPDATE` source acceleration structure (`+0x20` in the
    /// 80-byte batched descriptor); 0 means in-place (`dest`).
    source: u64,
    top: bool,
    flags: u32,
    count: u32,
    /// Immutable DXR signature verified against the standing source structure on `PERFORM_UPDATE`.
    update_sig: UpdateSig,
    /// Bottom level: the geometry descriptions (host addresses).
    geometries: Vec<D3D12_RAYTRACING_GEOMETRY_DESC>,
    /// Bottom level: packed index buffers to decode (geometry, source, triangles, corner swap, source bytes).
    decodes: Vec<(usize, (u64, u64), u32, bool, u32)>,
    /// Bottom level: quantised positions (vertex format 16) to decode (geometry, source of the
    /// header and vertices, vertices, stride).
    positions: Vec<(usize, (u64, u64), u32, u32)>,
    /// Bottom level: each geometry's 3x4 transform (geometry, title address, its 48 bytes as
    /// read at the call), put in the list's upload memory where the build reads it
    /// ([`place_transforms`]). The title writes a transform only where it makes the record
    /// that holds it (`rt_MakeBvhRecord_Prebuild`, `rt_make_blob_bvh_record`,
    /// `rt_bvh_record_copy`), before it hands the record to the call, in memory of the
    /// coherent heap no object holds; nothing on the GPU but the builder reads it.
    transforms: Vec<(usize, u64, [u32; 12])>,
    /// Top level: the title's instance array (host address, its bias from 16 bytes).
    instances: Option<(u64, u32)>,
    /// Top level: its instance array's range ([`instance_array`]).
    array: Option<Arc<Range>>,
    /// The host's sizes of the structure, built in full ([`size_job`]).
    info: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO,
    /// A build's: the [`Block`] its destination lies in ([`placed`]). `None` for a rehydrate's
    /// (a prebuilt structure, in a [`Slab`]).
    block: Option<ID3D12Resource>,
    /// A build's in a reserved block: the span of its destination's bytes, and the bytes it was
    /// taken for ([`placed`]).
    span: Option<(Arc<Span>, u64)>,
    /// A build's: the range the title gave its destination, read at the call with the span
    /// ([`placed`]). 0 for a rehydrate's (it has no block).
    range: u64,
    /// A build's: its range of the title's scratch buffer, the host address and the bytes
    /// ([`title_scratch`]). `None` for a rehydrate's: the title gives a rehydrate no scratch,
    /// and the layer's own is used.
    scratch: Option<(u64, u64, ID3D12Resource)>,
    /// Where the title asks for the structure's compacted size (its post-build
    /// descriptions' destinations).
    posts: Vec<u64>,
    /// Top level: the title's instance descriptions as read at the call, for the report.
    #[cfg(feature = "diagnostics")]
    described: Vec<[u32; 16]>,
    /// Bottom level: where each geometry's triangles are in title memory, for the report.
    #[cfg(feature = "diagnostics")]
    sources: Vec<Source>,
}

/// In place of the DLL's `BuildRaytracingAccelerationStructureBatched2X(list, count, descs)`:
/// the title's asks for compacted sizes (the descriptions' post-build information) are
/// answered from the host structures.
///
/// Each structure is built at its destination, in the block of the title's structure memory
/// it lies in, when its host size fits the range the title gave it ([`placed`], decided here,
/// where no lock of the layer is held: the arena's entries take a lock of the title's), with
/// the scratch the title gave it ([`title_scratch`]).
pub(crate) fn built(list: usize, count: u32, descs: *const u8) {
    let Some(ready) = ready() else { return };
    C[C_CALL_BUILDS].fetch_add(1, Ordering::Relaxed);
    let count = u64::from(count.min(4096));
    // Read the 80-byte build descriptions in batches via `host::read_into` so
    // `dest`, `inputs`, `scratch`, and post-build ask headers share one read
    // per chunk instead of nine separate calls per build.
    let mut raw_descs: Vec<(Option<u64>, Option<[u8; 64]>)> = Vec::with_capacity(count as usize);
    let mut scratches: Vec<u64> = Vec::with_capacity(count as usize);
    let _ = for_each_desc::<80, 32, ()>(descs as u64, count, |_, addr, raw| {
        if let Some(raw) = raw {
            let mut head = [0u8; 64];
            head.copy_from_slice(&raw[..64]);
            scratches.push(le_u64(&head, 0x28));
            raw_descs.push((addr, Some(head)));
        } else {
            let scratch = addr.and_then(|d| d.checked_add(0x28)).and_then(read::<u64>).unwrap_or(0);
            scratches.push(scratch);
            raw_descs.push((addr, None));
        }
        Ok(())
    });
    let mut jobs = Vec::new();
    for (i, (addr, head)) in raw_descs.into_iter().enumerate() {
        let (dest, source, posts, built_job) = if let Some(head) = head {
            let dest = le_u64(&head, 0);
            if dest == 0 {
                continue;
            }
            if !is_as_aligned(dest) {
                Refusal::Alignment.count();
                map().as_mut().and_then(|m| gone(m, dest));
                continue;
            }
            let source = le_u64(&head, 0x20);
            let posts = post_asks_from(le_u32(&head, 0x30), le_u64(&head, 0x38));
            let inputs: &[u8; 24] = head[8..32].try_into().unwrap();
            (dest, source, posts, job_from_header(dest, header_from_bytes(inputs)))
        } else {
            let Some(d) = addr else { continue };
            let Some(dest) = read::<u64>(d).filter(|&a| a != 0) else { continue };
            if !is_as_aligned(dest) {
                Refusal::Alignment.count();
                map().as_mut().and_then(|m| gone(m, dest));
                continue;
            }
            let source = d.checked_add(0x20).and_then(read::<u64>).unwrap_or(0);
            let posts = post_asks(d);
            let inputs = d.checked_add(8).map_or(Err(Refusal::Unreadable), header);
            (dest, source, posts, job_from_header(dest, inputs))
        };
        if let Some(mut job) = built_job {
            job.source = source;
            job.posts = posts;
            size_job(ready, &mut job);
            // An update writes the source's bytes (D3D12: "the memory requirement for the output
            // acceleration structure is the same as in the input"), not a full build's: the title
            // updates a compacted structure in the range it allocated at the compacted size. An
            // update whose source is missing, misaligned, non-updatable, or signature-mismatched
            // is made a full build ([`record_jobs_phase`]) and needs a full build's bytes.
            let src_addr = update_source_addr(dest, job.source);
            let standing = (job.flags & PERFORM_UPDATE != 0 && is_as_aligned(src_addr))
                .then(|| {
                    map().as_ref().and_then(|m| m.get(&src_addr)).and_then(|s| {
                        (is_as_aligned(s.gpu) && can_update(job.flags, &job.update_sig, s.updatable, &s.update_sig))
                            .then_some(s.size)
                    })
                })
                .flatten();
            let (need, what) = match standing {
                Some(size) => (size, "an update"),
                None if job.flags & PERFORM_UPDATE != 0 => {
                    (job.info.ResultDataMaxSizeInBytes, "an update with no structure, a full build")
                }
                None => (job.info.ResultDataMaxSizeInBytes, "a build"),
            };
            let Some((block, span, range)) = placed(dest, need, what) else { continue };
            let Some(scratch) = title_scratch(dest, scratches[i], &scratches) else { continue };
            job.block = Some(block);
            job.span = span.map(|s| (s, need));
            job.range = range;
            job.scratch = Some(scratch);
            jobs.push(job);
        }
    }
    record(list, jobs, false);
}

/// The scratch the title gave the build of the structure at `dest`: its address `at` in the
/// title's scratch buffer (`rt_BuildBvhBatch_dup` hands each build of a batch the next range
/// of it, on 256 bytes, of the size its prebuild returned, the host's), as the host address
/// of the buffer's copy, and the bytes to the next build's range in the same call (`all`, the
/// call's scratch addresses) or to the buffer's end. The title's buffer is memory the card
/// owns (`gbuf_new_rw_transient`: the alias pool or the write-combined heap), whose copy is a
/// buffer in the card's memory with unordered access that nothing copies in or out
/// (`crate::shadow`, `owned_copy`), kept by the list it is used on; between batches that
/// reuse the buffer the title puts an unordered access barrier, as on the console. Refused,
/// counted (the record at `dest` ends), when the description names no scratch, the address
/// is in no memory the card owns, or its host address is not on 256 bytes.
fn title_scratch(dest: u64, at: u64, all: &[u64]) -> Option<(u64, u64, ID3D12Resource)> {
    let refuse = |why: usize| {
        C[why].fetch_add(1, Ordering::Relaxed);
        map().as_mut().and_then(|m| gone(m, dest));
        None
    };
    if at == 0 {
        return refuse(C_SCRATCH_NONE);
    }
    let Some(copy) = crate::shadow::find(at, 1).filter(|c| c.owned()) else {
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| {
            tracing::warn!(
                at = format_args!("{at:#x}"),
                "host ray tracing: a build's scratch is not in memory the card owns; refused"
            );
        });
        return refuse(C_SCRATCH_NOT_OWNED);
    };
    let left = copy.left(at);
    let range = all.iter().filter(|&&s| s > at).min().map_or(left, |&next| (next - at).min(left));
    let gpu = copy.gpu(at);
    // D3D12 wants a build's scratch on 256 bytes; the title's are (its cursor steps by 256 from
    // its buffer's start), so the host's are when the copy begins where the title's buffer does.
    if !gpu.is_multiple_of(256) {
        return refuse(C_SCRATCH_UNALIGNED);
    }
    // Acceleration-structure builds write scratch directly without `gpu_writes`:
    // permanently disable same-bytes upload skipping for this copy.
    copy.disable_same_upload();
    let buffer = copy.buffer.clone();
    COPIES.with(|c| c.borrow_mut().push((copy, at, range)));
    Some((gpu, range, buffer))
}

/// The compacted-size asks of the 80-byte build description at `d`: its post-build
/// descriptions (count at +0x30, pointer at +0x38; each D3D12's 16 bytes, the destination
/// then the info type). Asks of another type are counted and not answered (the first of each
/// type said once).
fn post_asks(d: u64) -> Vec<u64> {
    let (Some(n), Some(at)) = (
        d.checked_add(0x30).and_then(read::<u32>),
        d.checked_add(0x38).and_then(read::<u64>),
    ) else {
        return Vec::new();
    };
    post_asks_from(n, at)
}

fn post_asks_from(n: u32, at: u64) -> Vec<u64> {
    let n = u64::from(n.min(16));
    if n == 0 || at == 0 {
        return Vec::new();
    }
    let mut asks = Vec::new();
    let _ = for_each_desc::<16, 16, ()>(at, n, |_, addr, raw| {
        let (dest, kind) = if let Some(raw) = raw {
            (le_u64(raw, 0), le_u32(raw, 8))
        } else {
            // Tail padding bytes (+12..+16) are unused; fall back to reading
            // just the 12 live bytes before giving up on this entry.
            let Some(head) = addr.and_then(read_array::<12>) else { return Ok(()) };
            (le_u64(&head, 0), le_u32(&head, 8))
        };
        if dest == 0 {
            return Ok(());
        }
        if kind == D3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_COMPACTED_SIZE.0 as u32 {
            C[C_POST_ASKED].fetch_add(1, Ordering::Relaxed);
            asks.push(dest);
            return Ok(());
        }
        C[C_POST_OTHER_TYPE].fetch_add(1, Ordering::Relaxed);
        static SAID: Mutex<Vec<u32>> = Mutex::new(Vec::new());
        let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
        if !said.contains(&kind) {
            said.push(kind);
            tracing::warn!(
                kind,
                dest = format_args!("{dest:#x}"),
                "host ray tracing: the title asks for post-build information of a type other \
                 than the compacted size; not answered"
            );
        }
        Ok(())
    });
    asks
}

/// In place of the DLL's `RehydrateRaytracingAccelerationStructureBatched2X(list, count, descs,
/// cpu)`: full builds from the descriptions' inputs. Diagnostics builds also count the opaque
/// bits of the dehydrated leaves against the geometries' flags ([`leaf_flags`]).
pub(crate) fn rehydrated(list: usize, count: u32, descs: *const u8, cpu: *const u64) {
    let Some(ready) = ready() else { return };
    C[C_CALL_REHYDRATES].fetch_add(1, Ordering::Relaxed);
    #[cfg(not(feature = "diagnostics"))]
    let _ = cpu;
    let mut jobs = Vec::new();
    // (the description's index, its address, its destination, optional cached inputs)
    let mut dests: Vec<(u64, u64, u64, Option<[u8; 24]>)> = Vec::new();
    let _ = for_each_desc::<48, 32, ()>(descs as u64, u64::from(count.min(4096)), |i, addr, raw| {
        let Some(d) = addr else { return Ok(()) };
        if let Some(raw) = raw {
            let dest = le_u64(raw, 0);
            if dest != 0 {
                let inputs: [u8; 24] = raw[8..32].try_into().unwrap();
                dests.push((i, d, dest, Some(inputs)));
            }
        } else if let Some(dest) = read::<u64>(d).filter(|&a| a != 0) {
            dests.push((i, d, dest, None));
        }
        Ok(())
    });
    // A rehydrate where a structure stands: the title rehydrates a blob again while its
    // resource is loaded (or names one where its memory was not seen taken back).
    let over = map().as_ref().map_or(0, |m| dests.iter().filter(|e| m.contains_key(&e.2)).count());
    C[C_REHYDRATE_OVER].fetch_add(over as u64, Ordering::Relaxed);
    for (i, d, dest, inputs) in dests {
        #[cfg(not(feature = "diagnostics"))]
        let _ = i;
        let parsed = match inputs {
            Some(raw) => header_from_bytes(&raw),
            None => d.checked_add(8).map_or(Err(Refusal::Unreadable), header),
        };
        if let Some(mut job) = job_from_header(dest, parsed) {
            job.flags &= !PERFORM_UPDATE;
            size_job(ready, &mut job);
            #[cfg(feature = "diagnostics")]
            leaf_flags(&job, d, cpu as u64, i);
            jobs.push(job);
        }
    }
    record(list, jobs, true);
}

// CopyRaytracingAccelerationStructure requires disjoint source and destination.
// Compare differences so an address near u64::MAX cannot wrap the end.
fn copy_overlaps(dest: u64, size: u64, source: u64, source_size: u64) -> bool {
    if dest <= source { source - dest < size } else { dest - source < source_size }
}

/// In place of the DLL's `CopyRaytracingAccelerationStructure(list, dest, source, mode)`: a
/// copy in the compacting mode (D3D12's, 1) of a source built with `ALLOW_COMPACTION`, not kept
/// whole ([`kept_whole`]), whose compacted size the card has written compacts the host
/// structure to that size; any other copy is a clone, counted by why. The copy is made at its
/// destination, in its block, when its size fits the range the title gave it ([`placed`]).
pub(crate) fn copied(list: usize, dest: u64, source: u64, mode: u32) {
    let Some(ready) = ready() else { return };
    const COMPACT: u32 = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE_COMPACT.0 as u32;
    C[C_CALL_COPIES].fetch_add(1, Ordering::Relaxed);
    // Even placement failure would retire the source on a self-copy.
    if dest == source {
        return;
    }
    if !is_as_aligned(dest) || !is_as_aligned(source) {
        Refusal::Alignment.count();
        map().as_mut().and_then(|m| gone(m, dest));
        return;
    }
    if mode != COMPACT && mode != D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE_CLONE.0 as u32 {
        C[C_COPY_OTHER_MODE].fetch_add(1, Ordering::Relaxed);
        static SAID: Mutex<Vec<u32>> = Mutex::new(Vec::new());
        let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
        if !said.contains(&mode) {
            said.push(mode);
            tracing::warn!(
                mode,
                "host ray tracing: a structure copy of a mode other than clone and compact; made as a clone"
            );
        }
    }
    // The compacted size when this copy compacts, rechecked before recording, and the
    // bytes the copy needs: the map is not held over the title's arena entries ([`placed`]).
    let sized = map().as_ref().and_then(|m| m.get(&source)).map(|from| {
        let compact = (mode == COMPACT)
            .then(|| {
                if !from.compactable {
                    C[C_COMPACT_UNFLAGGED].fetch_add(1, Ordering::Relaxed);
                    return None;
                }
                // (its compacted size was answered as its full size)
                if keeps_whole(from.updatable) {
                    C[C_COMPACT_WHOLE].fetch_add(1, Ordering::Relaxed);
                    return None;
                }
                let n = from.compacted_size();
                if n.is_none() {
                    C[C_COMPACT_UNREAD].fetch_add(1, Ordering::Relaxed);
                }
                n
            })
            .flatten();
        (compact, compact.unwrap_or(from.size))
    });
    let Some((compact, size)) = sized else {
        C[C_COPY_WITHOUT].fetch_add(1, Ordering::Relaxed);
        map().as_mut().and_then(|m| gone(m, dest));
        return;
    };
    // At the destination, in its block, when it fits the range the title gave it.
    let Some((block, span, _)) = placed(dest, size, if compact.is_some() { "a compaction copy" } else { "a copy" }) else {
        return;
    };
    let done = crate::list::with_recording(list as crate::object::This, |l, state| {
        let mut guard = map();
        let m = guard.get_or_insert_with(BTreeMap::new);
        let Some(from) = m.get(&source) else {
            C[C_COPY_WITHOUT].fetch_add(1, Ordering::Relaxed);
            gone(m, dest);
            return;
        };
        // The source may have been replaced while placing the destination.
        // Never submit an overlapping copy, misaligned source, or compact into an undersized span.
        if !is_as_aligned(from.gpu) {
            Refusal::Alignment.count();
            gone(m, dest);
            return;
        }
        if copy_overlaps(dest, size, from.gpu, from.size) {
            gone(m, dest);
            return;
        }
        if compact.is_some()
            && (!from.compactable || keeps_whole(from.updatable) || from.compacted_size().is_none_or(|n| n > size))
        {
            gone(m, dest);
            return;
        }
        // (rebuilt larger since its size was read: the destination was placed for the size
        // before, which a clone of it would overrun)
        if compact.is_none() && from.size > size {
            C[C_LARGER].fetch_add(1, Ordering::Relaxed);
            gone(m, dest);
            return;
        }
        let (from_gpu, top, holds) = (from.gpu, from.top, from.holds.clone());
        let decoded_indices = from.decoded_indices.clone();
        let update_sig = from.update_sig.clone();
        // A compacted structure takes updates as its source did (D3D12 keeps in it what an
        // update needs while ALLOW_UPDATE is set, and an update's output needs its input's
        // bytes: the title updates it in place, in the range of the compacted size) and is not
        // compacted again; a clone keeps the source's flags and compacted size.
        let (updatable, compactable, compacted, updated) = match compact {
            Some(_) => (from.updatable, false, None, None),
            None => (from.updatable, from.compactable, from.compacted.clone(), from.updated.clone()),
        };
        if let Some(n) = compact {
            C[C_COMPACTED].fetch_add(1, Ordering::Relaxed);
            C[C_COMPACTED_FROM].fetch_add(from.size, Ordering::Relaxed);
            C[C_COMPACTED_TO].fetch_add(n, Ordering::Relaxed);
        }
        let (from_resource, from_span, from_lease) = (from.resource.clone(), from.span.clone(), from.lease.clone());
        let (from_range, ranges) = (from.range.clone(), from.ranges.clone());
        let Ok(l4) = l.list.cast::<ID3D12GraphicsCommandList4>() else {
            gone(m, dest);
            return;
        };
        let (resource, gpu) = (block, dest);
        // The copy's positions: the destination's own range again where it holds them, else a
        // new one.
        let fits = |s: &Structure| s.range.as_ref().zip(from_range.as_ref()).is_some_and(|(d, f)| d.len >= f.len);
        let range = from_range.as_ref().and_then(|f| {
            let own = m.get(&dest).filter(|s| s.top == top && fits(s)).and_then(|s| s.range.clone());
            own.or_else(|| allocate(f.len, f.triangles, f.array))
        });
        if top && from_range.is_some() && range.is_none() {
            // No room for the instance array: no host structure.
            gone(m, dest);
            return;
        }
        let how = if compact.is_some() {
            D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE_COMPACT
        } else {
            D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE_CLONE
        };
        // Scoped UAV barriers for `CopyRaytracingAccelerationStructure` and the
        // optional positions-pool copy so unrelated graphics/compute UAVs are
        // not serialized across the GPU: always `from`, `dest` when distinct
        // from `from` (ordering against prior reads/writes to a reused
        // destination buffer on the same list), and `pool` when the positions
        // copy dispatch runs (RAW/WAR on `ready.copies._pool`).
        let copy_positions = from_range.is_some() && range.is_some();
        let pool = copy_positions.then_some(&ready.copies._pool);
        let (pre_targets, pre_len) = pre_copy_uav_targets(&from_resource, &resource, pool);
        let pre_barriers = pre_targets.map(resource_uav_barrier);
        // Under Wine/vkd3d-proton, legacy UAV barriers do not synchronize
        // Vulkan's `ACCELERATION_STRUCTURE_COPY_BIT_KHR` stage; emit explicit
        // RTAS copy-stage Enhanced Barriers around the AS copy
        // (`larpcity/larp#5996`, GPL-3.0-or-later).
        let wine_rtas_copy_sync = crate::host::on_wine();
        let split_rt_copy_after = split_copy_after_rtas(
            wine_rtas_copy_sync,
            copy_positions,
            wine_rtas_copy_sync && copy_positions && barrier_after_copies(true),
        );
        l.used_pipeline("[layer: host ray-tracing copies]");
        // SAFETY: an open list; both structures (and the process-lifetime
        // positions pool) live while the list holds them.
        unsafe {
            crate::barriers::resource_barrier_host(l, &pre_barriers[..pre_len]);
            if wine_rtas_copy_sync {
                crate::barriers::wait(l, crate::barriers::Wait::RtCopyBefore);
            }
            l4.CopyRaytracingAccelerationStructure(gpu, from_gpu, how);
        }
        if split_rt_copy_after {
            crate::barriers::wait(l, crate::barriers::Wait::RtCopyAfter);
        }
        if let (Some(f), Some(r)) = (&from_range, &range) {
            let copies = &ready.copies;
            copies.copy.bind(l);
            let quads = (f.len / 16) as u32;
            let groups = quads.div_ceil(64).clamp(1, MOST_GROUPS);
            // SAFETY: an open list; the pool lives as long as the process, both ranges while
            // the list holds them.
            unsafe {
                let constants = [f.at as u32, r.at as u32, quads, groups * 64];
                l.list.SetComputeRoot32BitConstants(0, 4, constants.as_ptr().cast(), 0);
                if copies.copy_srv {
                    l.list.SetComputeRootShaderResourceView(1, copies.gpu);
                    l.list.SetComputeRootUnorderedAccessView(2, copies.gpu);
                } else {
                    l.list.SetComputeRootUnorderedAccessView(1, copies.gpu);
                }
                l.list.Dispatch(groups, 1, 1);
            }
            l.hold(Box::new([f.clone(), r.clone()]));
            state.host_compute_lost();
            POS[X_COPIED].fetch_add(1, Ordering::Relaxed);
        }
        let (post_targets, post_len) = post_copy_uav_targets(&resource, pool);
        let post_barriers = post_targets.map(resource_uav_barrier);
        // SAFETY: an open list; destination AS (and positions pool if copied)
        // finish before later reads.
        unsafe { crate::barriers::resource_barrier_host(l, &post_barriers[..post_len]) };
        if wine_rtas_copy_sync && !split_rt_copy_after {
            crate::barriers::wait(l, crate::barriers::Wait::RtCopyAfter);
        }
        l.keep(&from_resource);
        l.keep(&resource);
        l.note_rt_read();
        l.note_rt_write();
        keep_span(l, &from_span);
        keep_span(l, &span);
        if let Some(lease) = from_lease {
            l.hold(Box::new(lease));
        }
        if let Some(h) = &holds {
            keep_holds(l, h);
        }
        let copied_top = top.then(|| (resource.clone(), gpu, span.clone(), holds.clone()));
        put(
            m,
            dest,
            Structure {
                resource,
                gpu,
                size,
                lease: None,
                span,
                top,
                updatable,
                holds,
                range,
                ranges,
                compactable,
                compacted,
                updated,
                decoded_indices: updatable.then_some(decoded_indices).flatten(),
                update_sig,
                entry_gen: 0,
            },
        );
        drop(guard);
        if let Some((res, top_gpu, top_span, top_holds)) = copied_top {
            shown_built(l, dest, &res, top_gpu, &top_span, &top_holds);
        }
        C[C_COPIES].fetch_add(1, Ordering::Relaxed);
        #[cfg(feature = "diagnostics")]
        if top {
            with(&TOPS, |m| {
                if let Some(d) = m.get(&source).cloned() {
                    m.insert(dest, d);
                }
            });
        } else {
            with(&MADE, |m| {
                let geometries = m.get(&source).map(|f| f.geometries.clone()).unwrap_or_default();
                m.insert(dest, Made { how: format!("copied from {source:#x}"), geometries });
            });
        }
    });
    if done.is_none() {
        C[C_NO_LIST].fetch_add(1, Ordering::Relaxed);
    }
}

/// The host form of a parsed [`Header`] for a structure at `dest`; `None` (the
/// structure loses any host structure it had) when refused.
fn job_from_header(dest: u64, parsed: Result<Header, Refusal>) -> Option<Job> {
    let refuse = |r: Refusal| -> Option<Job> {
        r.count();
        map().as_mut().and_then(|m| gone(m, dest));
        None
    };
    let Header { top, flags, count, descs: at } = match parsed {
        Ok(h) => h,
        Err(r) => return refuse(r),
    };
    let mut job = Job {
        dest,
        source: 0,
        top,
        flags,
        count,
        update_sig: UpdateSig {
            top,
            immutable_flags: flags & !PERFORM_UPDATE,
            count: if top { count } else { 0 },
            geometries: Vec::new(),
        },
        geometries: Vec::new(),
        decodes: Vec::new(),
        positions: Vec::new(),
        transforms: Vec::new(),
        instances: None,
        array: None,
        info: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default(),
        block: None,
        span: None,
        range: 0,
        scratch: None,
        posts: Vec::new(),
        #[cfg(feature = "diagnostics")]
        described: Vec::new(),
        #[cfg(feature = "diagnostics")]
        sources: Vec::new(),
    };
    if count == 0 {
        return Some(job);
    }
    if top {
        // 64-byte instance descriptions in title memory.
        let len = u64::from(count) * 64;
        let Some(copy) = crate::shadow::find(at, len).filter(|c| c.left(at) >= len) else {
            return refuse(Refusal::NoCopy);
        };
        let gpu = copy.gpu(at);
        if gpu % 4 != 0 {
            return refuse(Refusal::Alignment);
        }
        job.instances = Some((gpu, (gpu & 15) as u32));
        #[cfg(feature = "diagnostics")]
        {
            let mut d = vec![[0u32; 16]; count.min(1 << 16) as usize];
            // SAFETY: plain data of that many bytes.
            let bytes = unsafe { std::slice::from_raw_parts_mut(d.as_mut_ptr().cast::<u8>(), d.len() * 64) };
            // Title memory holds the descriptions as the CPU wrote them, which is
            // what the build reads, also when the ring member is a buffer the GPU
            // owns (its shader writes come after the build): not a stale read.
            if crate::host::read_title(at as *const u8, bytes) {
                job.described = d;
            }
        }
        COPIES.with(|c| c.borrow_mut().push((copy, at, len)));
        return Some(job);
    }
    let mut copies = Vec::new();
    let geom_count = u64::from(count.min(MOST_GEOMETRIES));
    let built_geoms = for_each_desc::<56, 64, Refusal>(at, geom_count, |_, addr, raw| {
        let raw = raw.ok_or_else(|| unreadable_geometry(addr))?;
        let (g, decode, positions, transform, seen) = geometry(raw, &mut copies)?;
        if let Some((source, triangles, swap, bytes)) = decode {
            job.decodes.push((job.geometries.len(), source, triangles, swap, bytes));
        }
        if let Some((source, stride)) = positions {
            // SAFETY: triangle descriptions (`geometry` makes only those).
            let vertices = unsafe { g.Anonymous.Triangles.VertexCount };
            job.positions.push((job.geometries.len(), source, vertices, stride));
        }
        if let Some((at, bytes)) = transform {
            job.transforms.push((job.geometries.len(), at, bytes));
        }
        job.geometries.push(g);
        #[cfg(feature = "diagnostics")]
        job.sources.push(seen);
        #[cfg(not(feature = "diagnostics"))]
        let () = seen;
        Ok(())
    });
    if let Err(r) = built_geoms {
        return refuse(r);
    }
    job.update_sig = UpdateSig::from_inputs(false, flags, count, &job.geometries, &job.transforms);
    COPIES.with(|c| c.borrow_mut().extend(copies));
    Some(job)
}

/// The host's sizes of `job` built in full (an update's scratch beside them), into
/// [`Job::info`]: the prebuild of the inputs the build will take, with the addresses the
/// build sets later (transforms, decoded indices and positions, the instances) present.
fn size_job(ready: &Ready, job: &mut Job) {
    // SAFETY: a live buffer of ours; its address is only compared with null by the prebuild.
    let stand_in = unsafe { ready.empty.GetGPUVirtualAddress() };
    let mut geometries = job.geometries.clone();
    for g in job.transforms.iter().map(|t| t.0) {
        geometries[g].Anonymous.Triangles.Transform3x4 = stand_in;
    }
    for g in job.decodes.iter().map(|d| d.0) {
        geometries[g].Anonymous.Triangles.IndexBuffer = stand_in;
    }
    for g in job.positions.iter().map(|p| p.0) {
        geometries[g].Anonymous.Triangles.VertexBuffer.StartAddress = stand_in;
    }
    let instances = if job.top && job.count > 0 { stand_in } else { 0 };
    let inputs = host_inputs(job.top, job.flags & !PERFORM_UPDATE, job.count, &geometries, instances);
    // SAFETY: inputs whose descriptions live through the call; D3D12 reads no address.
    unsafe { ready.device.GetRaytracingAccelerationStructurePrebuildInfo(&inputs, &mut job.info) };
}

thread_local! {
    /// Host copies the jobs being made read, with the title range: brought up to date on the
    /// list the jobs are recorded on.
    static COPIES: std::cell::RefCell<Vec<(Arc<crate::shadow::Shadow>, u64, u64)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// The component bytes of a vertex format the host builds from (tier 1.1), `None` for
/// others.
fn component(format: u32) -> Option<u64> {
    match format {
        6 | 16 | 24 => Some(4),
        10 | 34 | 13 | 37 | 11 | 35 => Some(2),
        28 | 31 | 49 | 51 => Some(1),
        _ => None,
    }
}

/// The bytes of one vertex of a format [`component`] takes.
fn vertex_bytes(format: u32) -> u64 {
    match format {
        6 => 12,
        16 | 10 | 13 | 11 => 8,
        34 | 37 | 35 | 24 | 28 | 31 => 4,
        _ => 2,
    }
}

/// What [`geometry`] says of the title's side of a geometry: its [`Source`] in diagnostics
/// builds, nothing in others.
#[cfg(feature = "diagnostics")]
type Seen = Source;
#[cfg(not(feature = "diagnostics"))]
type Seen = ();

/// Geometries of one bottom level the host builds and sizes at most (the rest of a longer
/// list are not built).
const MOST_GEOMETRIES: u32 = 1 << 16;

/// The 24-byte D3D12 inputs at `at` (type, flags, count, layout, pointer) as the host takes
/// them: the level, the D3D12 build flags (the title's bits above them dropped), the count, the
/// title address of the instance or geometry descriptions. A layout other than an array is
/// refused (with descriptions to read).
struct Header {
    top: bool,
    flags: u32,
    count: u32,
    descs: u64,
}

fn header_from_bytes(raw: &[u8; 24]) -> Result<Header, Refusal> {
    let kind = le_u32(raw, 0);
    let flags = le_u32(raw, 4);
    let count = le_u32(raw, 8);
    let layout = le_u32(raw, 12);
    let descs = le_u64(raw, 16);
    if count > 0 && layout != 0 {
        return Err(Refusal::Layout);
    }
    Ok(Header { top: kind == 0, flags: sanitize_build_flags(flags), count, descs })
}

fn header(at: u64) -> Result<Header, Refusal> {
    let raw = read_array::<24>(at).ok_or(Refusal::Unreadable)?;
    header_from_bytes(&raw)
}

/// A geometry description as the host builds it, from its 56 bytes alone ([`describe_from_bytes`]), and
/// the title's side of it that the build reads buffers by.
struct Described {
    desc: D3D12_RAYTRACING_GEOMETRY_DESC,
    /// The title's index and vertex formats, the description's transform field (an address, or
    /// at a prebuild a marker: 0 none, else one), index and vertex counts, index and vertex
    /// buffers (title addresses), stride (the low 15 bits), corner swap (stride bit 15).
    index_format: u32,
    vertex_format: u32,
    transform: u64,
    indices: u32,
    vertices: u32,
    ib: u64,
    vb: u64,
    stride: u64,
    swap: bool,
}

/// The geometry description (56 bytes: type, flags, transform, index format, vertex format,
/// index count, vertex count, index buffer, vertex buffer, stride) at `g` in host form, reading
/// no buffer: what the build takes ([`geometry`] sets its addresses) and the prebuild sizes
/// ([`prebuild`]), so that the title is told the sizes of what the host builds. The host's
/// formats: format 16 (quantised positions) decoded to R32G32B32_FLOAT with a stride of 12,
/// the packed index format 53 decoded to R16_UINT, three indices a triangle (what the title
/// tells its prebuilds: 57 and that count). D3D12's prebuild may look at whether an address is
/// null and at nothing behind it: each address the build will have (a transform where the
/// field is not 0, an index buffer where there is an index format, a vertex buffer where there
/// are vertices) is `stand_in` here, the others 0.
fn describe_from_bytes(raw: &[u8; 56], stand_in: u64) -> Result<Described, Refusal> {
    if le_u32(raw, 0) != 0 {
        return Err(Refusal::Procedural);
    }
    let flags = le_u32(raw, 4);
    let transform = le_u64(raw, 8);
    let (index_format, vertex_format) = (le_u32(raw, 16), le_u32(raw, 20));
    let (indices, vertices) = (le_u32(raw, 24), le_u32(raw, 28));
    let (ib, vb) = (le_u64(raw, 32), le_u64(raw, 40));
    let stride_word = le_u64(raw, 48);
    // The console's stride is the low 15 bits; bit 15 swaps corners 0 and 2 of a packed
    // index buffer's triangles.
    let stride = stride_word & 0x7FFF;
    let swap = stride_word & 0x8000 != 0;
    let comp = component(vertex_format).ok_or(Refusal::VertexFormat)?;
    if vertices > 0 && stride % comp != 0 {
        return Err(Refusal::Alignment);
    }
    // What the build reads: the decoded positions of format 16, else the title's vertices.
    let (vertex_host, stride_host) =
        if vertex_format == 16 { (DXGI_FORMAT_R32G32B32_FLOAT, 12) } else { (DXGI_FORMAT(vertex_format as i32), stride) };
    let (index_host, count_host, vertices_host) = match index_format {
        0 => (DXGI_FORMAT_UNKNOWN, 0, vertices / 3 * 3),
        57 | 42 => (DXGI_FORMAT(index_format as i32), indices / 3 * 3, vertices),
        53 => (DXGI_FORMAT_R16_UINT, indices / 3 * 3, vertices),
        _ => return Err(Refusal::IndexFormat),
    };
    let present = |yes: bool| if yes { stand_in } else { 0 };
    let desc = D3D12_RAYTRACING_GEOMETRY_DESC {
        Type: D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES,
        Flags: D3D12_RAYTRACING_GEOMETRY_FLAGS(flags as i32 & 3),
        Anonymous: D3D12_RAYTRACING_GEOMETRY_DESC_0 {
            Triangles: D3D12_RAYTRACING_GEOMETRY_TRIANGLES_DESC {
                Transform3x4: present(transform != 0),
                IndexFormat: index_host,
                VertexFormat: vertex_host,
                IndexCount: count_host,
                VertexCount: vertices_host,
                IndexBuffer: present(index_format != 0),
                VertexBuffer: D3D12_GPU_VIRTUAL_ADDRESS_AND_STRIDE {
                    StartAddress: present(vertices_host > 0),
                    StrideInBytes: stride_host,
                },
            },
        },
    };
    Ok(Described {
        desc,
        index_format,
        vertex_format,
        transform,
        indices: count_host,
        vertices: vertices_host,
        ib,
        vb,
        stride,
        swap,
    })
}

/// D3D12 inputs of a structure: `count` instances at `instances` for a top level, `geometries`
/// for a bottom level. The prebuild and the build make theirs here.
fn host_inputs(
    top: bool,
    flags: u32,
    count: u32,
    geometries: &[D3D12_RAYTRACING_GEOMETRY_DESC],
    instances: u64,
) -> D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
    D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
        Type: if top {
            D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_TOP_LEVEL
        } else {
            D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_BOTTOM_LEVEL
        },
        Flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAGS(flags as i32),
        NumDescs: if top { count } else { geometries.len() as u32 },
        DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
        Anonymous: if top {
            D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 { InstanceDescs: instances }
        } else {
            D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 { pGeometryDescs: geometries.as_ptr() }
        },
    }
}

/// In place of the DLL's `GetRaytracingAccelerationStructurePrebuildInfo(inputs, stream,
/// info)`: the sizes (result, scratch, update scratch) the title is told for a structure of the
/// 24-byte D3D12 inputs at `inputs` (descriptions as the build's, [`header`] and [`describe_from_bytes`]),
/// the host device's prebuild of them; 0 for inputs the layer does not build by their
/// description (counted by why), which the title takes as no structure. `None` without host
/// ray tracing ([`ready`]): the console library answers ([`crate::bvh`]). The stream
/// description (the console's, of a dehydrated structure) is null at every call the title
/// makes; one that is not is said once, counted and not read.
pub(crate) fn prebuild(inputs: u64, stream: u64) -> Option<[u64; 3]> {
    let Some(ready) = ready() else {
        C[C_PREBUILD_CONSOLE].fetch_add(1, Ordering::Relaxed);
        return None;
    };
    if stream != 0 {
        C[C_PREBUILD_STREAM].fetch_add(1, Ordering::Relaxed);
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| {
            tracing::warn!(
                stream = format_args!("{stream:#x}"),
                "host ray tracing: a prebuild with a stream description; answered with the host's sizes of its \
                 inputs, the description not read"
            );
        });
    }
    // SAFETY: a live buffer of ours; its address is only compared with null by the prebuild.
    let stand_in = unsafe { ready.empty.GetGPUVirtualAddress() };
    let sized = header(inputs).and_then(|h| {
        let mut geometries = Vec::new();
        if !h.top {
            let geom_count = u64::from(h.count.min(MOST_GEOMETRIES));
            geometries.reserve(geom_count as usize);
            for_each_desc::<56, 64, Refusal>(h.descs, geom_count, |_, addr, raw| {
                let raw = raw.ok_or_else(|| unreadable_geometry(addr))?;
                geometries.push(describe_from_bytes(raw, stand_in)?.desc);
                Ok(())
            })?;
        }
        let instances = if h.top && h.count > 0 { stand_in } else { 0 };
        let inputs = host_inputs(h.top, h.flags & !PERFORM_UPDATE, h.count, &geometries, instances);
        let mut info = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default();
        // SAFETY: inputs whose descriptions live through the call; D3D12 reads no address.
        unsafe { ready.device.GetRaytracingAccelerationStructurePrebuildInfo(&inputs, &mut info) };
        Ok((h.top, h.top.then_some(h.count), h.flags & ALLOW_UPDATE != 0, info))
    });
    match sized {
        Ok((top, top_count, allow_update, info)) => {
            C[if top { C_PREBUILD_TOP } else { C_PREBUILD_BOTTOM }].fetch_add(1, Ordering::Relaxed);
            if let Some(count) = top_count.filter(|_| info.ResultDataMaxSizeInBytes > 0) {
                let mut asked = top_asks();
                let most = asked.entry(info.ResultDataMaxSizeInBytes).or_insert(0);
                *most = (*most).max(count);
            }
            // A scratch of 0 is the title's word for no structure as much as a result of 0;
            // D3D12 may need none for a structure it builds: the title is told 256 bytes (the
            // scratch's alignment) for it (and likewise for update scratch when updatable).
            Some(clamp_prebuild_sizes(
                [info.ResultDataMaxSizeInBytes, info.ScratchDataSizeInBytes, info.UpdateScratchDataSizeInBytes],
                allow_update,
            ))
        }
        Err(r) => {
            r.zero();
            Some([0; 3])
        }
    }
}

/// A geometry description (56 bytes) in `raw` in host form ([`describe_from_bytes`], with the build's
/// addresses), the packed index buffer to decode for it: (host address and bias, triangles,
/// corner swap), the quantised positions to decode for it: (host address and bias of the
/// header, stride), its transform (title address, the 48 bytes there now; the description's
/// `Transform3x4` is set by [`place_transforms`]), and its title side.
#[allow(clippy::type_complexity)]
fn geometry(
    raw: &[u8; 56],
    copies: &mut Vec<(Arc<crate::shadow::Shadow>, u64, u64)>,
) -> Result<
    (
        D3D12_RAYTRACING_GEOMETRY_DESC,
        Option<((u64, u64), u32, bool, u32)>,
        Option<((u64, u64), u32)>,
        Option<(u64, [u32; 12])>,
        Seen,
    ),
    Refusal,
> {
    let Described { mut desc, index_format, vertex_format, transform, indices, vertices, ib, vb, stride, swap } =
        describe_from_bytes(raw, 0)?;
    let comp = component(vertex_format).ok_or(Refusal::VertexFormat)?;
    let mut copy_of = |at: u64, len: u64| -> Result<u64, Refusal> {
        let c = crate::shadow::find(at, len).ok_or(Refusal::NoCopy)?;
        if c.left(at) < len {
            return Err(Refusal::NoCopy);
        }
        let gpu = c.gpu(at);
        copies.push((c, at, len));
        Ok(gpu)
    };
    // The title's bytes now: it wrote them before the call and does not again while the
    // record is in use ([`Job::transforms`]).
    let transform_bytes = if transform != 0 {
        Some((transform, read::<[u32; 12]>(transform).ok_or(Refusal::Unreadable)?))
    } else {
        None
    };
    // Vertex format 16, the console's quantised position ([`POSITIONS`]): its header, before
    // the vertex buffer, is read with the vertices from the same host copy.
    let quantised = vertex_format == 16;
    let mut positions = None;
    let vertex_gpu = if vertices > 0 {
        let len = u64::from(vertices - 1) * stride + vertex_bytes(vertex_format);
        let gpu = if quantised {
            let header = vb.checked_sub(HEADER).ok_or(Refusal::Header)?;
            // Readable title memory: a page that is not reads as zeros in a
            // copy. A piece's address is not memory: its system copy is
            // read (`crate::pieces`), and a header outside the vertex
            // buffer's piece is counted.
            crate::pieces::header(header, vb);
            read::<[u32; 8]>(crate::pieces::readable(header, HEADER, crate::pieces::Reader::Header)).ok_or(Refusal::Header)?;
            copy_of(header, HEADER + len)? + HEADER
        } else {
            copy_of(vb, len)?
        };
        if gpu % comp != 0 {
            return Err(Refusal::Alignment);
        }
        if quantised {
            let header = gpu - HEADER;
            // (the decoded buffer's address is set when it is made)
            positions = Some(((header & !15, header & 15), stride as u32));
            0
        } else {
            gpu
        }
    } else {
        0
    };
    let (index_gpu, decode) = match index_format {
        0 => (0, None),
        57 | 42 => {
            let size = if index_format == 57 { 2 } else { 4 };
            let gpu = copy_of(ib, u64::from(indices) * size)?;
            if gpu % size != 0 {
                return Err(Refusal::Alignment);
            }
            (gpu, None)
        }
        // 53 ([`describe_from_bytes`] takes no other)
        _ => {
            let len = crate::bvh::packed_indices(ib);
            if len == 0 {
                return Err(Refusal::Unreadable);
            }
            let gpu = copy_of(ib, len)?;
            if gpu % 4 != 0 {
                return Err(Refusal::Alignment);
            }
            // (the decoded buffer's address is set when it is made; cap `bytes`
            // below `u32::MAX` headroom so `DECODE` offset arithmetic cannot wrap)
            (0, Some(((gpu & !15, gpu & 15), indices / 3, swap, len.min(u64::from(u32::MAX - 512_000)) as u32)))
        }
    };
    // SAFETY: triangle descriptions (`describe` makes only those).
    unsafe {
        let t = &mut desc.Anonymous.Triangles;
        t.Transform3x4 = 0;
        t.IndexBuffer = index_gpu;
        t.VertexBuffer.StartAddress = vertex_gpu;
    }
    #[cfg(feature = "diagnostics")]
    let seen = Source {
        vertices_at: vb,
        indices_at: ib,
        transform_at: transform,
        stride,
        vertex_format,
        index_format,
        swap,
        vertices,
        indices,
    };
    #[cfg(not(feature = "diagnostics"))]
    let seen = ();
    Ok((desc, decode, positions, transform_bytes, seen))
}

/// Puts the jobs' transforms ([`Job::transforms`]) in `l`'s upload memory, 48 bytes each (on
/// 16 bytes, as D3D12 asks), and points their geometries' `Transform3x4` there. Without
/// upload memory the jobs that have transforms are taken out (counted: no buffer) and their
/// structures lose any host structure. In diagnostics builds the title's bytes are read again when the list is submitted, where the mirror read
/// them before, and compared ([`transforms_checked`]).
fn place_transforms(l: &HostList, jobs: &mut Vec<Job>) {
    let n: usize = jobs.iter().map(|j| j.transforms.len()).sum();
    if n == 0 {
        return;
    }
    let Some((gpu, data)) = l.scratch(48 * n as u64) else {
        C[C_NO_MEMORY].fetch_add(1, Ordering::Relaxed);
        let mut m = map();
        jobs.retain(|j| {
            if j.transforms.is_empty() {
                return true;
            }
            m.as_mut().and_then(|m| gone(m, j.dest));
            false
        });
        return;
    };
    let mut at = 0u64;
    for job in jobs.iter_mut() {
        for &(g, _, bytes) in &job.transforms {
            // SAFETY: `data` maps `48 * n` bytes of upload memory the list holds until it is
            // reset; `at` stays below that.
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr().cast::<u8>(), data.add(at as usize), 48) };
            job.geometries[g].Anonymous.Triangles.Transform3x4 = gpu + at;
            at += 48;
        }
    }
    C[C_TRANSFORMS].fetch_add(n as u64, Ordering::Relaxed);
    #[cfg(feature = "diagnostics")]
    {
        let kept: Vec<(u64, [u32; 12])> =
            jobs.iter().flat_map(|j| j.transforms.iter().map(|&(_, at, bytes)| (at, bytes))).collect();
        l.defer_host(move || transforms_checked(&kept));
    }
}

/// The transforms' check (diagnostics builds), at the
/// submission of the list a call's builds were recorded on: the title's 48 bytes at each
/// transform's address against those read at the call ([`TRANSFORM_CHECK`]).
#[cfg(feature = "diagnostics")]
fn transforms_checked(kept: &[(u64, [u32; 12])]) {
    for &(at, bytes) in kept {
        let mut now = [0u32; 12];
        // SAFETY: plain data of 48 bytes.
        let to = unsafe { std::slice::from_raw_parts_mut(now.as_mut_ptr().cast::<u8>(), 48) };
        let i = if !crate::host::read_title(at as *const u8, to) {
            T_UNREADABLE
        } else if now != bytes {
            static SAID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            if SAID.fetch_add(1, Ordering::Relaxed) < 8 {
                tracing::warn!(
                    at = format_args!("{at:#x}"),
                    "host ray tracing: a geometry transform changed in title memory between the title's build call and \
                     the submission of its list, the build used the bytes at the call (the first 8 are said)"
                );
            }
            T_CHANGED
        } else {
            T_SAME
        };
        TRANSFORM_CHECK[i].fetch_add(1, Ordering::Relaxed);
    }
}

/// The transforms' check since the last report: the same at the submission, changed, not
/// readable.
#[cfg(feature = "diagnostics")]
static TRANSFORM_CHECK: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
#[cfg(feature = "diagnostics")]
const T_SAME: usize = 0;
#[cfg(feature = "diagnostics")]
const T_CHANGED: usize = 1;
#[cfg(feature = "diagnostics")]
const T_UNREADABLE: usize = 2;

/// Records `jobs` on the host list of the title's list `list`: the decodes and instance
/// passes, then the builds and the compacted sizes.
fn record(list: usize, jobs: Vec<Job>, rehydrate: bool) {
    let copies = COPIES.with(|c| std::mem::take(&mut *c.borrow_mut()));
    if jobs.is_empty() {
        return;
    }
    let Some(ready) = made() else { return };
    let done = crate::list::with_recording(list as crate::object::This, |l, state| {
        for (copy, at, len) in &copies {
            copy.refresh(l, *at, *len, Ask::sized(Who::RtRange, *len));
        }
        let passes = record_jobs(ready, l, jobs, rehydrate);
        if passes {
            // Our passes set the compute root signature and pipeline.
            state.host_compute_lost();
        }
    });
    if done.is_none() {
        C[C_NO_LIST].fetch_add(1, Ordering::Relaxed);
    }
}

/// Stable partition separating bottom-level builds ahead of top-level builds while preserving
/// relative order within each level.
fn partition_by_level<T>(items: Vec<T>, is_top: impl Fn(&T) -> bool) -> (Vec<T>, Vec<T>) {
    let mut bottom = Vec::new();
    let mut top = Vec::new();
    for item in items {
        if is_top(&item) {
            top.push(item);
        } else {
            bottom.push(item);
        }
    }
    (bottom, top)
}

/// [`record`] on the host list `l`; whether a pass of ours ran.
///
/// Mixed batches execute all bottom-level builds (with their `MAP` updates and post-build UAV
/// barriers) before top-level `INSTANCES` and builds so same-batch TLASes always observe newly
/// built/updated BLASes on both CPU (`live()`) and GPU (`BVH-04`).
fn record_jobs(ready: &Ready, l: &HostList, jobs: Vec<Job>, rehydrate: bool) -> bool {
    let _zone = larp_tracy::zone!("ray tracing: host structure builds recorded");
    let Ok(l4) = l.list.cast::<ID3D12GraphicsCommandList4>() else { return false };
    let has_top = jobs.iter().any(|j| j.top);
    let has_bottom = jobs.iter().any(|j| !j.top);
    let mut pre_synced = false;
    if has_bottom && has_top {
        let (bottom, top) = partition_by_level(jobs, |j| j.top);
        let p1 = record_jobs_phase(ready, l, &l4, bottom, rehydrate, &mut pre_synced);
        let p2 = record_jobs_phase(ready, l, &l4, top, rehydrate, &mut pre_synced);
        p1 || p2
    } else {
        record_jobs_phase(ready, l, &l4, jobs, rehydrate, &mut pre_synced)
    }
}

/// Records one level-ordered phase of [`record_jobs`] on `l`; whether a pass of ours ran.
fn record_jobs_phase(
    ready: &Ready,
    l: &HostList,
    l4: &ID3D12GraphicsCommandList4,
    mut jobs: Vec<Job>,
    rehydrate: bool,
    pre_synced: &mut bool,
) -> bool {
    place_transforms(l, &mut jobs);
    if jobs.is_empty() {
        return false;
    }
    // For updatable BLAS updates, reuse previously decoded `R16_UINT` index buffers when
    // every packed-index geometry matches (`larpcity/larp#6364`). Updatable full builds (or
    // mismatched updates) decode into their own long-lived buffer so future updates reuse it;
    // static BLAS and position decodes keep using the shared transient scratch buffer.
    let mut reused_indices: Vec<Option<(Arc<DecodedIndices>, u64, u64)>> = vec![None; jobs.len()];
    let mut built_indices: Vec<Option<Arc<DecodedIndices>>> = vec![None; jobs.len()];
    let mut retained_decodes: Vec<Option<(ID3D12Resource, Vec<DecodedKey>)>> = vec![None; jobs.len()];
    {
        let mut seen_dests = crate::host::FastSet::default();
        for (k, job) in jobs.iter_mut().enumerate() {
            // Track every destination written earlier in this phase so a later BLAS update
            // (in-place or out-of-place) cannot reuse a cache from a structure overwritten
            // earlier in this batch.
            let src_addr = update_source_addr(job.dest, job.source);
            let src_untouched = !seen_dests.contains(&src_addr);
            seen_dests.insert(job.dest);
            if job.top || job.decodes.is_empty() {
                continue;
            }
            let keys: Vec<DecodedKey> = job
                .decodes
                .iter()
                .map(|&(g, (source_gpu, bias), triangles, swap, bytes)| {
                    // SAFETY: triangle geometry descriptions (`geometry` produces only those).
                    let vertices = unsafe { job.geometries[g].Anonymous.Triangles.VertexCount };
                    DecodedKey { geometry: g, source_gpu, bias, triangles, swap, bytes, vertices }
                })
                .collect();
            if src_untouched
                && job.flags & PERFORM_UPDATE != 0
                && job.flags & ALLOW_UPDATE != 0
                && is_as_aligned(src_addr)
            {
                let cached = map().as_ref().and_then(|m| {
                    let s = m.get(&src_addr)?;
                    if !is_as_aligned(s.gpu)
                        || !can_update(job.flags, &job.update_sig, s.updatable, &s.update_sig)
                    {
                        return None;
                    }
                    let d = s.decoded_indices.as_ref()?;
                    (d.ready.load(Ordering::Acquire) && decoded_keys_match(&d.entries, &keys))
                        .then(|| (d.clone(), s.entry_gen))
                });
                if let Some((cached, matched_gen)) = cached {
                    for &(key, gpu) in &cached.entries {
                        job.geometries[key.geometry].Anonymous.Triangles.IndexBuffer = gpu;
                    }
                    l.keep(&cached.resource);
                    C[C_DECODED_REUSED].fetch_add(cached.entries.len() as u64, Ordering::Relaxed);
                    reused_indices[k] = Some((cached, matched_gen, src_addr));
                    continue;
                }
            }
            if job.flags & ALLOW_UPDATE != 0 {
                let job_bytes: u64 = job.decodes.iter().map(|d| decoded_slice_bytes(d.2)).sum();
                if let Some(res) =
                    buffer(job_bytes, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, "ray tracing retained decoded indices")
                {
                    retained_decodes[k] = Some((res, keys));
                }
            }
        }
    }

    // Transient decoded indices (static BLAS or retained-alloc fallback) and positions
    // (12 bytes a vertex): one scratch buffer for the call.
    let transient_decoded: u64 = jobs
        .iter()
        .enumerate()
        .flat_map(|(k, j)| {
            let needs_transient_idx = reused_indices[k].is_none() && retained_decodes[k].is_none();
            let indices = if needs_transient_idx { j.decodes.as_slice() } else { &[] }
                .iter()
                .map(|d| decoded_slice_bytes(d.2));
            indices.chain(j.positions.iter().map(|p| (u64::from(p.2) * 12).next_multiple_of(256)))
        })
        .sum();
    let has_retained_decodes = retained_decodes.iter().any(Option::is_some);
    let mut passes = false;
    let mut written: Vec<ID3D12Resource> = Vec::new();
    let transient_out = if transient_decoded > 0 {
        scratch_buffer(transient_decoded, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, "ray tracing decoded inputs")
    } else {
        None
    };
    let transient_failed = transient_decoded > 0 && transient_out.is_none();
    if has_retained_decodes || transient_out.is_some() {
        if !*pre_synced {
            // SAFETY: an open list; ensure any prior UAV writes to vertex/index
            // inputs are visible before DECODE / POSITIONS compute dispatches.
            unsafe { crate::barriers::resource_barrier_host(l, &[uav_barrier()]) };
            *pre_synced = true;
        }
        let any_decode = has_retained_decodes
            || (transient_out.is_some()
                && jobs
                    .iter()
                    .enumerate()
                    .any(|(k, j)| !j.decodes.is_empty() && reused_indices[k].is_none() && retained_decodes[k].is_none()));
        if any_decode {
            ready.decode.bind(l);
        }
        // SAFETY: a live buffer when present.
        let transient_base = transient_out.as_ref().map_or(0, |out| unsafe { out.GetGPUVirtualAddress() });
        let mut transient_at = 0u64;
        for (k, job) in jobs.iter_mut().enumerate() {
            if reused_indices[k].is_some() || job.decodes.is_empty() {
                continue;
            }
            if let Some((res, keys)) = retained_decodes[k].take() {
                // SAFETY: a live buffer.
                let base = unsafe { res.GetGPUVirtualAddress() };
                let mut at = 0u64;
                let mut entries = Vec::with_capacity(keys.len());
                for (&(g, (source, bias), triangles, swap, bytes), key) in job.decodes.iter().zip(keys) {
                    // SAFETY: an open list, live buffers (the copy is held by the list).
                    unsafe {
                        let constants = [triangles, u32::from(swap), bias as u32, bytes, key.vertices];
                        l.list.SetComputeRoot32BitConstants(0, 5, constants.as_ptr().cast(), 0);
                        l.list.SetComputeRootShaderResourceView(1, source);
                        l.list.SetComputeRootUnorderedAccessView(2, base + at);
                        l.list.Dispatch(triangles.div_ceil(2).div_ceil(64).max(1), 1, 1);
                        job.geometries[g].Anonymous.Triangles.IndexBuffer = base + at;
                    }
                    entries.push((key, base + at));
                    at += decoded_slice_bytes(triangles);
                    C[C_DECODED].fetch_add(1, Ordering::Relaxed);
                }
                written.push(res.clone());
                let retained = Arc::new(DecodedIndices { resource: res, entries, ready: AtomicBool::new(false) });
                let ready_mark = retained.clone();
                l.on_complete(move || ready_mark.ready.store(true, Ordering::Release));
                built_indices[k] = Some(retained);
            } else if transient_out.is_some() {
                for &(g, (source, bias), triangles, swap, bytes) in &job.decodes {
                    // SAFETY: an open list, live buffers (the copy is held by the list).
                    unsafe {
                        let vertices = job.geometries[g].Anonymous.Triangles.VertexCount;
                        let constants = [triangles, u32::from(swap), bias as u32, bytes, vertices];
                        l.list.SetComputeRoot32BitConstants(0, 5, constants.as_ptr().cast(), 0);
                        l.list.SetComputeRootShaderResourceView(1, source);
                        l.list.SetComputeRootUnorderedAccessView(2, transient_base + transient_at);
                        l.list.Dispatch(triangles.div_ceil(2).div_ceil(64).max(1), 1, 1);
                        job.geometries[g].Anonymous.Triangles.IndexBuffer = transient_base + transient_at;
                    }
                    transient_at += decoded_slice_bytes(triangles);
                    C[C_DECODED].fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        if transient_out.is_some() && jobs.iter().any(|j| !j.positions.is_empty()) {
            ready.positions.bind(l);
            for job in &mut jobs {
                for &(g, (source, bias), vertices, stride) in &job.positions {
                    // SAFETY: an open list, live buffers (the copy is held by the list).
                    unsafe {
                        let constants = [vertices, stride, bias as u32, 0];
                        l.list.SetComputeRoot32BitConstants(0, 4, constants.as_ptr().cast(), 0);
                        l.list.SetComputeRootShaderResourceView(1, source);
                        l.list.SetComputeRootUnorderedAccessView(2, transient_base + transient_at);
                        l.list.Dispatch(vertices.div_ceil(64).max(1), 1, 1);
                        job.geometries[g].Anonymous.Triangles.VertexBuffer.StartAddress = transient_base + transient_at;
                    }
                    transient_at += (u64::from(vertices) * 12).next_multiple_of(256);
                    C[C_POSITIONS].fetch_add(1, Ordering::Relaxed);
                    C[C_POSITION_VERTICES].fetch_add(u64::from(vertices), Ordering::Relaxed);
                }
            }
        }
        passes = true;
        if let Some(out) = transient_out {
            written.push(out);
        }
    }
    if transient_failed {
        // No transient scratch buffer: drop only jobs that needed it (retaining parallel index vectors).
        let mut keep_idx = 0usize;
        let mut new_reused = Vec::with_capacity(jobs.len());
        let mut new_built = Vec::with_capacity(jobs.len());
        jobs.retain(|j| {
            let k = keep_idx;
            keep_idx += 1;
            let needed_transient =
                !j.positions.is_empty() || (!j.decodes.is_empty() && reused_indices[k].is_none() && built_indices[k].is_none());
            if !needed_transient {
                new_reused.push(reused_indices[k].take());
                new_built.push(built_indices[k].take());
                return true;
            }
            if let Some((cached, matched_gen, src_addr)) = reused_indices[k].as_ref() {
                if *src_addr == j.dest {
                    // Only remove the mapped entry if it is still the exact generation we matched,
                    // so a concurrent replacement (even sharing `cached`) at `j.dest` is never lost.
                    if let Some(m) = map().as_mut()
                        && m.get(&j.dest).is_some_and(|s| {
                            s.entry_gen == *matched_gen
                                && s.top == j.top
                                && s.updatable
                                && s.decoded_indices.as_ref().is_some_and(|d| Arc::ptr_eq(d, cached))
                        })
                    {
                        gone(m, j.dest);
                    }
                } else {
                    map().as_mut().and_then(|m| gone(m, j.dest));
                }
            } else {
                map().as_mut().and_then(|m| gone(m, j.dest));
            }
            false
        });
        reused_indices = new_reused;
        built_indices = new_built;
    }
    // Top levels: the instances with host addresses, and each instance's copy in the top
    // level's instance array. Hoist `live()` + table/offsets upload once per multi-TLAS phase
    // (`BVH-06`) since no bottom-level structure changes within this phase.
    let mut tables: Vec<(usize, ID3D12Resource, Arc<Holds>, Arc<Vec<Arc<Range>>>)> = Vec::new();
    let mut live_batch: Option<(Arc<Live>, u64, u64)> = None;
    let mut instances_bound = false;
    let mut seen_arrays: Vec<u64> = Vec::new();
    for (k, job) in jobs.iter_mut().enumerate() {
        // (an empty top level has its array too: a list recorded while it was empty binds it, and
        // may run after a build with instances)
        if job.top {
            job.array = instance_array(job);
        }
        let Some((source, bias)) = job.instances else { continue };
        let Some(array) = job.array.clone() else {
            // No room for its instance array: the top level gets no host structure.
            continue;
        };
        let Some(out) = scratch_buffer(u64::from(job.count) * 64, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, "ray tracing instances")
        else {
            continue;
        };
        let (live, table_gpu, offsets_gpu) = match &live_batch {
            Some((lv, tg, og)) => (lv, *tg, *og),
            None => {
                let lv = live();
                let bytes = (lv.table.len() as u64 * 8).max(16);
                let Some((tg, data)) = l.scratch(bytes) else { continue };
                // SAFETY: `bytes` of upload memory the list holds; the table fits.
                unsafe { std::ptr::copy_nonoverlapping(lv.table.as_ptr().cast::<u8>(), data, lv.table.len() * 8) };
                let bytes = (lv.offsets.len() as u64 * 4).max(16);
                let Some((og, data)) = l.scratch(bytes) else { continue };
                // SAFETY: `bytes` of upload memory the list holds; the offsets fit.
                unsafe { std::ptr::copy_nonoverlapping(lv.offsets.as_ptr().cast::<u8>(), data, lv.offsets.len() * 4) };
                let (lv, tg, og) = live_batch.insert((lv, tg, og));
                (&*lv, *tg, *og)
            }
        };
        let (table, holds, ranges) = (&live.table, live.holds.clone(), live.ranges.clone());
        if !instances_bound {
            ready.copies.instances.bind(l);
            l.note_rt_write();
            instances_bound = true;
        }
        l.hold(Box::new(array.clone()));
        #[cfg(feature = "diagnostics")]
        count_instances(&job.described, table, &live.offsets);
        let array_gpu = ready.copies.gpu + array.at;
        // Hoist the pre-INSTANCES barrier out of the loop: each TLAS writes its
        // own fresh `out` scratch buffer and atomic `ready.counts`, and DECODE /
        // POSITIONS write only their own fresh `decoded` buffer. Emit once before
        // the first dispatch (unless already synced before DECODE / earlier phase),
        // or again if a batch builds two TLASes targeting the same `array.at`.
        if !*pre_synced {
            // SAFETY: an open list; ensure prior title UAV writes to the instance
            // input buffer and any prior reads of the pool are complete.
            unsafe { crate::barriers::resource_barrier_host(l, &[uav_barrier()]) };
            *pre_synced = true;
        } else if seen_arrays.contains(&array.at) {
            // SAFETY: an open list; `ready.copies._pool` and `ready.counts` live
            // for the layer's lifetime and are the only shared UAVs written by
            // prior INSTANCES dispatches in this batch.
            let scoped = [resource_uav_barrier(&ready.copies._pool), resource_uav_barrier(&ready.counts)];
            unsafe { crate::barriers::resource_barrier_host(l, &scoped) };
        }
        seen_arrays.push(array.at);
        // SAFETY: an open list, live buffers.
        unsafe {
            let constants = [job.count, (table.len() / 2) as u32, bias, 0];
            l.list.SetComputeRoot32BitConstants(0, 4, constants.as_ptr().cast(), 0);
            l.list.SetComputeRootShaderResourceView(1, source - u64::from(bias));
            l.list.SetComputeRootShaderResourceView(2, table_gpu);
            l.list.SetComputeRootShaderResourceView(3, offsets_gpu);
            l.list.SetComputeRootUnorderedAccessView(4, out.GetGPUVirtualAddress());
            l.list.SetComputeRootUnorderedAccessView(
                5,
                ready.counts.GetGPUVirtualAddress() + u64::from(larp_shader::emit::sites::RT_COUNTS) * 4,
            );
            l.list.SetComputeRootUnorderedAccessView(6, array_gpu);
            l.list.Dispatch(job.count.div_ceil(64), 1, 1);
        }
        l.keep(&ready.counts);
        POS[X_ARRAYS].fetch_add(1, Ordering::Relaxed);
        passes = true;
        tables.push((k, out.clone(), holds, ranges));
        written.push(out);
    }
    let mut synced_for_builds = false;
    if !written.is_empty() {
        let mut barriers = Vec::with_capacity(written.len() + if tables.is_empty() { 0 } else { 2 });
        if !tables.is_empty() {
            barriers.push(resource_uav_barrier(&ready.copies._pool));
            barriers.push(resource_uav_barrier(&ready.counts));
        }
        barriers.extend(written.iter().map(|w| {
            transition(w, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE)
        }));
        // SAFETY: an open list, live buffers in unordered access; `pre_synced` is
        // already true here so prior title UAV writes were ordered before DECODE /
        // INSTANCES, and the only UAVs written since are `written`, `copies._pool`,
        // and `ready.counts`.
        unsafe { crate::barriers::resource_barrier_host(l, &barriers) };
        for w in &written {
            l.keep(w);
        }
        synced_for_builds = true;
    }
    // The builds.
    let mut descs: Vec<(D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC, usize, Option<u32>, Option<ID3D12Resource>)> =
        Vec::new();
    let mut built_uavs: Vec<ID3D12Resource> = Vec::new();
    // Beside each of `descs`: its compacted size was written by the CPU, no query is attached.
    let mut sized_here: Vec<bool> = Vec::new();
    // Each build's scratch: the title's (a host address) or a range of the layer's buffer (an
    // offset in it, for a rehydrate).
    let mut scratch_at: Vec<Result<u64, u64>> = Vec::new();
    let mut scratch_len = 0u64;
    // The bottom levels' copies to write (job, range).
    let mut writes: Vec<(usize, Arc<Range>)> = Vec::new();
    // A qword of the call's post-build buffer for each compactable structure that actually
    // needs one (upper bound: updates of already-compacted structures skip slots inside the loop;
    // on NVIDIA under Wine, updatable structures kept whole need no slot unless the title
    // explicitly asked for compacted-size readback in `job.posts`).
    let post = {
        let compactable = jobs
            .iter()
            .filter(|j| {
                needs_post_slot(
                    j.flags & ALLOW_COMPACTION != 0,
                    !j.posts.is_empty(),
                    keeps_whole(j.flags & ALLOW_UPDATE != 0),
                )
            })
            .count() as u64;
        (compactable > 0).then(|| post_build(compactable)).flatten()
    };
    let mut slots = 0u32;
    // The top levels built (dest, buffer, address, span, holds): the heap slots that show them
    // ([`shown_built`]), once the builds are recorded.
    #[allow(clippy::type_complexity)]
    let mut tops: Vec<(u64, ID3D12Resource, u64, Option<Arc<Span>>, Option<Arc<Holds>>)> = Vec::new();
    {
        for (k, job) in jobs.iter_mut().enumerate() {
            let instances = tables.iter().find(|t| t.0 == k);
            if job.top && job.count > 0 && job.array.is_none() {
                // No room for its instance array (counted).
                map().as_mut().and_then(|m| gone(m, job.dest));
                continue;
            }
            if job.top && job.count > 0 && instances.is_none() {
                Refusal::NoCopy.count();
                map().as_mut().and_then(|m| gone(m, job.dest));
                continue;
            }
            let src_addr = update_source_addr(job.dest, job.source);
            let mut flags = job.flags;
            let update_req = flags & PERFORM_UPDATE != 0;
            // Peek before `Lease::take` (which acquires the slab lock, never held under `MAP`);
            // re-validated authoritatively under `MAP` below so there is no TOCTOU window.
            if update_req {
                let valid = is_as_aligned(src_addr)
                    && map().as_ref().and_then(|m| m.get(&src_addr)).is_some_and(|s| {
                        is_as_aligned(s.gpu) && can_update(flags, &job.update_sig, s.updatable, &s.update_sig)
                    });
                if !valid {
                    C[C_UPDATE_WITHOUT].fetch_add(1, Ordering::Relaxed);
                    if reused_indices[k].is_some() {
                        // Do not downgrade to a full build while holding cached index bindings
                        // from a structure that was replaced or removed; leave any newer entry intact.
                        continue;
                    }
                    flags &= !PERFORM_UPDATE;
                }
            }
            // SAFETY: a live buffer.
            let instance_descs = instances.map_or(0, |t| unsafe { t.1.GetGPUVirtualAddress() });
            let info = job.info;
            // (buffer, address, the structure's range of a slab) it is built into. One the
            // title allocated: at its destination, in its block ([`placed`]), the console's
            // structure the same bytes; an update is in place or out of place from `+0x20`. A
            // rehydrate's (a prebuilt structure, [`Lease`]): always takes a fresh slab range so
            // any active top level or in-flight trace list never sees a live bottom level
            // overwritten in place, and the old lease goes back safely via `Lease::drop` once
            // replaced in `MAP`.
            let placed = match &job.block {
                Some(block) => Some((block.clone(), job.dest, None)),
                // Always allocate a fresh slab lease for rehydrates: an existing
                // lease at `job.dest` may still be referenced by an active TLAS
                // or in-flight trace list; replacing it in `MAP` defers reuse of
                // the old lease safely via `Lease::drop`.
                None => Lease::take(info.ResultDataMaxSizeInBytes)
                    .map(|l| (l.resource.clone(), l.gpu, Some(Arc::new(l)))),
            };
            let mut m = map();
            let m = m.get_or_insert_with(BTreeMap::new);
            if let Some((cached, matched_gen, reused_src)) = reused_indices[k].as_ref()
                && !m.get(reused_src).is_some_and(|s| {
                    s.entry_gen == *matched_gen
                        && is_as_aligned(s.gpu)
                        && can_update(flags, &job.update_sig, s.updatable, &s.update_sig)
                        && s.decoded_indices.as_ref().is_some_and(|d| Arc::ptr_eq(d, cached))
                })
            {
                continue;
            }
            let Some((resource, gpu, lease)) = placed else {
                gone(m, job.dest);
                continue;
            };
            let src_info = if flags & PERFORM_UPDATE != 0 && is_as_aligned(src_addr) {
                m.get(&src_addr)
                    .filter(|s| {
                        is_as_aligned(s.gpu) && can_update(flags, &job.update_sig, s.updatable, &s.update_sig)
                    })
                    .map(|s| {
                        (
                            s.gpu,
                            s.size,
                            s.compactable,
                            s.compacted.clone(),
                            s.resized(),
                            s.resource.clone(),
                            s.span.clone(),
                            s.lease.clone(),
                        )
                    })
            } else {
                None
            };
            if flags & PERFORM_UPDATE != 0 && src_info.is_none() {
                C[C_UPDATE_WITHOUT].fetch_add(1, Ordering::Relaxed);
                if reused_indices[k].is_some() {
                    continue;
                }
                flags &= !PERFORM_UPDATE;
            }
            let updating = flags & PERFORM_UPDATE != 0;
            if let Some((src_gpu, src_size, ..)) = &src_info
                && updating
                && *src_gpu != gpu
                && copy_overlaps(gpu, *src_size, *src_gpu, *src_size)
            {
                // D3D12 allows only exact in-place (`src == dest`) or completely disjoint ranges.
                gone(m, job.dest);
                continue;
            }
            let inputs = host_inputs(job.top, flags, job.count, &job.geometries, instance_descs);
            // The bytes a build writes must fit the range the title gave its destination, with or
            // without a span, and in a reserved block the span taken at the call as well
            // ([`build_writes`], [`build_room`]). An update the source structure no longer takes
            // is a full build here and may be larger than the range of a compacted structure.
            {
                let writes = build_writes(
                    updating,
                    src_info.as_ref().map(|s| s.1),
                    info.ResultDataMaxSizeInBytes,
                );
                let room = build_room(
                    job.span.as_ref().map(|s| s.1),
                    job.block.as_ref().map(|_| job.range),
                );
                if writes > room {
                    C[C_LARGER].fetch_add(1, Ordering::Relaxed);
                    static SAID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
                    if SAID.fetch_add(1, Ordering::Relaxed) < 16 {
                        tracing::warn!(
                            at = format_args!("{:#x}", job.dest),
                            writes,
                            room,
                            updating,
                            "host ray tracing: a build writes more than the destination's range or span; \
                             refused (the first 16 are said)"
                        );
                    }
                    gone(m, job.dest);
                    continue;
                }
            }
            let need = if updating { info.UpdateScratchDataSizeInBytes } else { info.ScratchDataSizeInBytes };
            match &job.scratch {
                // (an update the layer makes a full build needs the full build's scratch, more
                // than the title gave it)
                Some((_, range, _)) if need > *range => {
                    C[C_SCRATCH_SHORT].fetch_add(1, Ordering::Relaxed);
                    gone(m, job.dest);
                    continue;
                }
                Some((at, _, buf)) => {
                    scratch_at.push(Ok(*at));
                    push_unique_resource(&mut built_uavs, buf);
                }
                None => {
                    scratch_at.push(Err(scratch_len));
                    scratch_len += need.max(1).next_multiple_of(256);
                }
            }
            // (a range of a slab keeps its size; an update keeps its source structure's size)
            let size = match &lease {
                Some(l) => l.len,
                None if updating => src_info.as_ref().map_or(info.ResultDataMaxSizeInBytes, |s| s.1),
                None => info.ResultDataMaxSizeInBytes,
            };
            l.keep(&resource);
            push_unique_resource(&mut built_uavs, &resource);
            let span = job.span.as_ref().map(|s| s.0.clone());
            keep_span(l, &span);
            // (a prebuilt structure's range: not handed out again before this list has run,
            // should its memory be taken back first)
            if let Some(lease) = &lease {
                l.hold(Box::new(lease.clone()));
            }
            // Keep an out-of-place (or in-place) update source's backing resource, span, and
            // slab lease alive until this command list finishes executing on the GPU.
            if updating && let Some((_, _, _, _, _, src_res, src_span, src_lease)) = &src_info {
                l.keep(src_res);
                keep_span(l, src_span);
                if let Some(sl) = src_lease {
                    l.hold(Box::new(sl.clone()));
                }
                l.note_rt_read();
            }
            let holds = instances.map(|t| t.2.clone());
            if let Some(h) = &holds {
                keep_holds(l, h);
            }
            let ranges = instances.map(|t| t.3.clone());
            if let Some(r) = &ranges {
                l.hold(Box::new(r.clone()));
            }
            // A bottom level's copy: in its own range again where its structure is built in
            // place and the range is large enough, else in a new one. A top level built before
            // keeps the range it was built with, so a structure built in place whose copy moved
            // is read through its old copy until the next top-level build: positions of before,
            // bounded by that copy's own counts.
            let range = if job.top {
                job.array.clone()
            } else {
                let (len, triangles) = copy_len(&job.geometries);
                let own = m
                    .get(&job.dest)
                    .filter(|s| s.gpu == gpu)
                    .and_then(|s| s.range.clone())
                    .filter(|r| r.len >= len);
                let range = if triangles == 0 {
                    None
                } else if let Some(own) = own {
                    POS[X_IN_PLACE].fetch_add(1, Ordering::Relaxed);
                    Some(own)
                } else {
                    allocate(len, triangles, false)
                };
                if let Some(r) = &range {
                    writes.push((k, r.clone()));
                }
                range
            };
            // Preserve `compactable == false` when updating an already-compacted structure so we
            // never re-attach `COMPACTED_SIZE` or mark a compacted AS compactable again (`BVH-02`).
            let compactable = if updating {
                src_info.as_ref().is_some_and(|s| s.2)
            } else {
                flags & ALLOW_COMPACTION != 0
            };
            let whole = compactable && keeps_whole(flags & ALLOW_UPDATE != 0);
            let want_post = needs_post_slot(compactable, !job.posts.is_empty(), whole);
            let slot = post.as_ref().filter(|_| want_post).map(|p| {
                slots += 1;
                (p.clone(), slots - 1)
            });
            let at = slot.as_ref().map(|s| s.1);
            // One kept whole ([`kept_whole`]), built in full or updated: its compacted size is
            // its full size (the structure's own: a slab range's rounded length, or for an
            // update the size it keeps), written here and not asked of the card, so the title
            // sizes its compaction copy's destination to that and the copy, a clone of that
            // size, fits it ([`placed`]).
            if let (true, Some((p, s))) = (whole, &slot) {
                // SAFETY: the mapping of the call's post-build buffer, a qword a compactable
                // build; no query writes this one, and the structure is not in the map (where
                // a compaction copy reads it) before `put` below.
                unsafe {
                    std::ptr::write_volatile(p.data.cast::<u64>().add(*s as usize), size)
                };
            }
            sized_here.push(whole);
            if job.top {
                tops.push((job.dest, resource.clone(), gpu, span.clone(), holds.clone()));
            }
            // (an update keeps the full build's qword of the structure it updates, and its own
            // is its newest update's, [`Structure::compacted_size`])
            if updating && src_info.as_ref().is_some_and(|s| s.4) {
                C[C_UPDATE_RESIZED].fetch_add(1, Ordering::Relaxed);
            }
            // (one kept whole or already compacted holds none: no compaction copy reads its size,
            // and the call's buffer is not held past the call by a structure that lives on)
            let (compacted, updated) = if whole || !compactable {
                (None, None)
            } else if updating {
                (src_info.as_ref().and_then(|s| s.3.clone()), slot)
            } else {
                (slot, None)
            };
            let decoded_indices = if flags & ALLOW_UPDATE != 0 {
                built_indices[k]
                    .take()
                    .or_else(|| if updating { reused_indices[k].take().map(|(d, _, _)| d) } else { None })
            } else {
                None
            };
            let src_gpu = if updating { src_info.as_ref().map_or(0, |s| s.0) } else { 0 };
            let src_barrier_res = if updating { src_info.map(|s| s.5) } else { None };
            put(
                m,
                job.dest,
                Structure {
                    resource,
                    gpu,
                    size,
                    lease,
                    span,
                    top: job.top,
                    updatable: flags & ALLOW_UPDATE != 0,
                    holds,
                    range,
                    ranges,
                    compactable,
                    compacted,
                    updated,
                    decoded_indices,
                    update_sig: job.update_sig.clone(),
                    entry_gen: 0,
                },
            );
            descs.push((
                D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC {
                    DestAccelerationStructureData: gpu,
                    Inputs: inputs,
                    SourceAccelerationStructureData: src_gpu,
                    ScratchAccelerationStructureData: 0,
                },
                k,
                at,
                src_barrier_res,
            ));
            let counter = match (rehydrate, job.top, updating) {
                (true, ..) => C_REHYDRATES,
                (_, true, _) => C_TOPS,
                (_, _, true) => C_UPDATES,
                _ => C_BUILDS,
            };
            C[counter].fetch_add(1, Ordering::Relaxed);
            #[cfg(feature = "diagnostics")]
            if job.top {
                let described = Arc::new(std::mem::take(&mut job.described));
                with(&TOPS, |m| {
                    let builds = m.entry(job.dest).or_default();
                    builds.push_front(described);
                    builds.truncate(KEPT_BUILDS);
                });
            } else {
                let how = match (rehydrate, updating, job.flags & PERFORM_UPDATE != 0) {
                    (true, ..) => "rehydrated",
                    (_, true, _) => "updated",
                    (_, false, true) => "built (an update without a structure)",
                    _ => "built",
                };
                let geometries = job
                    .geometries
                    .iter()
                    .enumerate()
                    .map(|(g, d)| {
                        // SAFETY: triangle descriptions (`geometry` makes only those).
                        let t = unsafe { d.Anonymous.Triangles };
                        Geometry {
                            vertex_format: t.VertexFormat.0 as u32,
                            stride: t.VertexBuffer.StrideInBytes,
                            vertices: t.VertexCount,
                            index_format: t.IndexFormat.0 as u32,
                            indices: t.IndexCount,
                            transform: t.Transform3x4 != 0,
                            packed: job.decodes.iter().any(|x| x.0 == g),
                            quantised: job.positions.iter().any(|x| x.0 == g),
                            opaque: d.Flags.0 & 1 != 0,
                            source: job.sources[g],
                        }
                    })
                    .collect();
                with(&MADE, |m| m.insert(job.dest, Made { how: how.to_owned(), geometries }));
            }
        }
    }
    if descs.is_empty() {
        return passes;
    }
    l.note_rt_write();
    // The layer's scratch, for a rehydrate call's builds.
    SCRATCH_MOST.fetch_max(scratch_len, Ordering::Relaxed);
    let scratch = if scratch_len == 0 {
        None
    } else {
        let Some(scratch) = scratch_buffer(scratch_len, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, "ray tracing scratch") else {
            // The structures stay mapped but unbuilt this time: they are taken out.
            let mut m = map();
            for (_, k, _, _) in &descs {
                m.as_mut().and_then(|m| gone(m, jobs[*k].dest));
            }
            return passes;
        };
        Some(scratch)
    };
    // SAFETY: a live buffer.
    let base = scratch.as_ref().map_or(0, |s| unsafe { s.GetGPUVirtualAddress() });
    // One barrier for the builds and the copies of the positions: both read what shaders
    // wrote earlier on this list (skinned vertices), and a copy written again in place may
    // have been read by a dispatch before it. If DECODE/INSTANCES (or an earlier BLAS phase)
    // ran, its global pre-barrier already ordered all prior title writes. The transitions
    // and pool/count barriers above order the intervening dispatches.
    let need_pre_uav = !synced_for_builds && !*pre_synced;
    let mut before = Vec::with_capacity(usize::from(need_pre_uav) + usize::from(post.is_some()));
    if need_pre_uav {
        before.push(uav_barrier());
        *pre_synced = true;
    }
    if let Some(p) = &post {
        before.push(transition(&p.resource, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_UNORDERED_ACCESS));
    }
    if !before.is_empty() {
        // SAFETY: an open list; the post-build buffer is new, in the common state.
        unsafe { crate::barriers::resource_barrier_host(l, &before) };
    }
    l.used_pipeline("[layer: host ray-tracing builds]");
    // The copies of the positions, from what the builds read.
    if !writes.is_empty() {
        write_copies(&ready.copies, l, &jobs, &writes);
        passes = true;
    }
    let copies_synced = barrier_after_copies(!writes.is_empty());
    if copies_synced {
        // SAFETY: an open list.
        unsafe { crate::barriers::resource_barrier_host(l, &[uav_barrier()]) };
    }
    crate::cardzones::own(l, "layer: ray-tracing structure builds");
    // SAFETY: an open list; the structures, scratch and inputs live while the list holds
    // them; the geometry descriptions live through the calls.
    unsafe {
        // (the post-build buffer's GPU address: a live buffer)
        let post_gpu = post.as_ref().map_or(0, |p| p.resource.GetGPUVirtualAddress());
        // Rehydrate leases and layer scratch are disjoint. Title builds can update a destination
        // in place, read a same-batch build via out-of-place `PERFORM_UPDATE`, overwrite an
        // earlier out-of-place source, or reuse a scratch address within this phase before the
        // final scoped barriers run.
        let mut destinations = crate::host::FastSet::default();
        let mut sources = crate::host::FastSet::default();
        let mut scratches = crate::host::FastSet::default();
        for (((desc, k, slot, src_res), at), &here) in descs.iter_mut().zip(&scratch_at).zip(&sized_here) {
            let src_gpu = desc.SourceAccelerationStructureData;
            let dst_gpu = desc.DestAccelerationStructureData;
            if src_gpu != 0
                && src_gpu != dst_gpu
                && destinations.contains(&src_gpu)
                && let Some(res) = src_res.as_ref()
            {
                crate::barriers::resource_barrier_host(l, &[resource_uav_barrier(res)]);
            }
            if let Some(block) = &jobs[*k].block
                && (destinations.contains(&dst_gpu) || sources.contains(&dst_gpu))
            {
                crate::barriers::resource_barrier_host(l, &[resource_uav_barrier(block)]);
            }
            destinations.insert(dst_gpu);
            if src_gpu != 0 {
                sources.insert(src_gpu);
            }
            if let Some((gpu, _, buffer)) = &jobs[*k].scratch
                && !scratches.insert(*gpu)
            {
                crate::barriers::resource_barrier_host(l, &[resource_uav_barrier(buffer)]);
            }
            desc.ScratchAccelerationStructureData = match *at {
                Ok(title) => title,
                Err(offset) => base + offset,
            };
            let info = slot.filter(|_| !here).map(|s| D3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_DESC {
                DestBuffer: post_gpu + 8 * u64::from(s),
                InfoType: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_COMPACTED_SIZE,
            });
            l4.BuildRaytracingAccelerationStructure(desc, info.as_ref().map(std::slice::from_ref));
        }
        if let Some(s) = &scratch {
            push_unique_resource(&mut built_uavs, s);
        }
        if !writes.is_empty() && !copies_synced {
            push_unique_resource(&mut built_uavs, &ready.copies._pool);
        }
        let post_barriers: Vec<D3D12_RESOURCE_BARRIER> =
            built_uavs.iter().map(resource_uav_barrier).collect();
        crate::barriers::resource_barrier_host(l, &post_barriers);
    }
    for (dest, resource, gpu, span, holds) in &tops {
        shown_built(l, *dest, resource, *gpu, span, holds);
    }
    give_sizes(l, post.as_ref(), &jobs, &descs);
    if let Some(scratch) = &scratch {
        l.keep(scratch);
    }
    drop(jobs);
    passes
}

/// D3D12's (and the title's build descriptions') `ALLOW_COMPACTION` build flag.
const ALLOW_COMPACTION: u32 = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_ALLOW_COMPACTION.0 as u32;

/// D3D12's (and the title's build descriptions') `ALLOW_UPDATE` build flag.
const ALLOW_UPDATE: u32 = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_ALLOW_UPDATE.0 as u32;

/// D3D12's `PREFER_FAST_TRACE` build flag.
const PREFER_FAST_TRACE: u32 = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE.0 as u32;

/// D3D12's `PREFER_FAST_BUILD` build flag.
const PREFER_FAST_BUILD: u32 = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_BUILD.0 as u32;

/// D3D12's `PERFORM_UPDATE` build flag.
const PERFORM_UPDATE: u32 = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PERFORM_UPDATE.0 as u32;

/// NVIDIA's PCI vendor id (DXGI's `VendorId`).
const NVIDIA_VENDOR: u32 = 0x10de;

/// Whether a structure is kept whole: on an NVIDIA card under Wine, one built with
/// `ALLOW_UPDATE`. Its compacted size is answered as its full size (written by the CPU, no
/// post-build query, for its full build and its updates alike) and a compaction copy of it is
/// a clone, so no compacted structure is ever updated in place. D3D12 allows such updates, but
/// on NVIDIA under vkd3d-proton they fault (Xid 13 / 109 with reads of never-bound addresses,
/// #2426) once the title updates its compacted skinned structures every frame; other vendors
/// keep the memory compaction saves until the fault is shown there.
fn kept_whole(updatable: bool, wine: bool, nvidia: bool) -> bool {
    updatable && wine && nvidia
}

/// [`kept_whole`] on this host; said once. `LARP_RT_KEEP_WHOLE=0` turns it off (structures
/// that take updates are compacted as on other hosts), for an A/B.
fn keeps_whole(updatable: bool) -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    static SAID: AtomicBool = AtomicBool::new(false);
    let on = *ON.get_or_init(|| wine_nvidia() && !switched_off("LARP_RT_KEEP_WHOLE"));
    let whole = kept_whole(updatable, on, on);
    if whole && !SAID.swap(true, Ordering::Relaxed) {
        tracing::info!("host ray tracing: NVIDIA under Wine, structures that take updates are not compacted (#2426)");
    }
    whole
}

/// An NVIDIA adapter under Wine (vkd3d-proton): where the workarounds for its ray-tracing
/// hangs apply ([`keeps_whole`], [`barrier_after_copies`]).
fn wine_nvidia() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        if !crate::host::on_wine() {
            return false;
        }
        let Some(adapter) = host().and_then(|h| h.adapter_info()) else {
            tracing::warn!(
                "host ray tracing: the host adapter is not known; the NVIDIA-under-Wine workarounds \
                 (LARP_RT_KEEP_WHOLE, LARP_RT_COPY_BARRIER) are off"
            );
            return false;
        };
        adapter.vendor_id == NVIDIA_VENDOR
    })
}

/// Whether the workaround switch `name` is set to `0` (said once, when it is).
fn switched_off(name: &str) -> bool {
    let off = std::env::var(name).is_ok_and(|v| v.trim() == "0");
    if off {
        tracing::info!("host ray tracing: {name}=0, its NVIDIA-under-Wine workaround is off");
    }
    off
}

/// Whether a UAV barrier goes between the copies of the positions and the first build of a
/// call: on an NVIDIA adapter under Wine, unless `LARP_RT_COPY_BARRIER=0`. D3D12 asks for none
/// (the copies write only the positions' pool, which no build reads or writes), but there an
/// acceleration-structure build that starts while those dispatches still run hung the card
/// (Xid 109 CTX SWITCH TIMEOUT) and one barrier between them stopped it.
fn barrier_after_copies(copied: bool) -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    let on = *ON.get_or_init(|| {
        let on = copy_barrier(wine_nvidia(), || switched_off("LARP_RT_COPY_BARRIER"));
        if on {
            tracing::info!("host ray tracing: NVIDIA under Wine, a barrier between the positions copies and the builds");
        }
        on
    });
    copied && on
}

/// [`barrier_after_copies`]'s switch: on an NVIDIA adapter under Wine, unless switched off
/// (`off` is asked only there).
fn copy_barrier(wine_nvidia: bool, off: impl FnOnce() -> bool) -> bool {
    wine_nvidia && !off()
}

/// Whether `Wait::RtCopyAfter` runs immediately after
/// `CopyRaytracingAccelerationStructure` and before `copies.copy` rather than
/// after `post_barriers`: on NVIDIA under Wine (unless `LARP_RT_COPY_BARRIER=0`),
/// running the RTAS copy concurrently with the positions-pool compute dispatch
/// hits the same Xid 109 context-switch timeout as [`barrier_after_copies`].
fn split_copy_after_rtas(wine_rtas_copy_sync: bool, copy_positions: bool, copy_barrier: bool) -> bool {
    wine_rtas_copy_sync && copy_positions && copy_barrier
}

/// A [`PostBuild`] of `qwords` qwords, zeroed; `None` (counted: no buffer) when it cannot be
/// made, and then the call's structures have no compacted size.
fn post_build(qwords: u64) -> Option<Arc<PostBuild>> {
    let (resource, data) = host()?.shared_scratch(crate::hostmem::Pool::RayTracing, qwords * 8).or_else(|| {
        C[C_NO_MEMORY].fetch_add(1, Ordering::Relaxed);
        None
    })?;
    crate::host::name(&resource, || "host ray tracing: compacted sizes".into());
    // SAFETY: the mapping of a buffer of that many bytes.
    unsafe { std::ptr::write_bytes(data, 0, qwords as usize * 8) };
    Some(Arc::new(PostBuild { resource, data }))
}

/// Each compacted size writes eight bytes. A global copy barrier orders
/// all earlier writes, so only remember destinations since the last one.
fn post_copy_waw(writes: &mut BTreeSet<(usize, u64)>, buffer: usize, offset: u64) -> bool {
    let starts = (buffer, offset.saturating_sub(7))..=(buffer, offset.saturating_add(7));
    let overlap = writes.range(starts).next().is_some();
    if overlap {
        writes.clear();
    }
    writes.insert((buffer, offset));
    overlap
}

#[test]
fn post_copy_orders_overlapping_qwords_in_the_same_buffer() {
    let mut writes = BTreeSet::new();
    assert!(!post_copy_waw(&mut writes, 1, 0));
    assert!(!post_copy_waw(&mut writes, 1, 8));
    assert!(!post_copy_waw(&mut writes, 2, 8));
    assert!(post_copy_waw(&mut writes, 1, 8));
    assert!(!post_copy_waw(&mut writes, 1, 0));
    assert!(post_copy_waw(&mut writes, 1, 15));
    assert!(post_copy_waw(&mut writes, 1, 8));
}

/// After the builds of [`record_jobs`] on `l` (their post-build information
/// written into `post`, in unordered access), each title ask for a compacted size of a
/// structure built here is answered: the qword copied from `post` into the host copy of the
/// title's destination, declared written, so that the layer puts it back into title memory
/// after the submission, where the title reads it (`gbuf_readback_size_qword_then_alloc_q`,
/// two BVH frames later). As a title copy into that memory is (`list.rs` `copy_owned`): a
/// buffer object there leaves its class first; a destination whose copy is the GPU's own
/// memory, or that has no copy, is not answered (counted).
fn give_sizes(
    l: &HostList,
    post: Option<&Arc<PostBuild>>,
    jobs: &[Job],
    descs: &[(D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC, usize, Option<u32>, Option<ID3D12Resource>)],
) {
    if let Some(post) = post {
        // SAFETY: an open list; the buffer was written by this list's builds,
        // and transitioning UNORDERED_ACCESS -> COPY_SOURCE orders those UAV writes.
        unsafe {
            crate::barriers::resource_barrier_host(
                l,
                &[transition(&post.resource, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE)],
            );
        }
        l.keep(&post.resource);
    }
    let mut writes = BTreeSet::new();
    for (_, k, slot, _) in descs {
        let job = &jobs[*k];
        if job.posts.is_empty() {
            continue;
        }
        let (Some(post), Some(slot)) = (post, slot) else {
            // Built without ALLOW_COMPACTION (or updating an already-compacted AS), or the call's
            // post-build buffer could not be made.
            let why = if post.is_none() && job.flags & ALLOW_COMPACTION != 0 {
                C_POST_NO_BUFFER
            } else {
                C_POST_UNFLAGGED
            };
            C[why].fetch_add(job.posts.len() as u64, Ordering::Relaxed);
            continue;
        };
        for &dest in &job.posts {
            // At a piece's address (`crate::pieces`): not memory; refused.
            if crate::pieces::holds(dest, 8) {
                crate::pieces::refused(crate::pieces::Refused::PostBuild, dest, 8);
                continue;
            }
            crate::bufobj::destination(dest as usize, 8);
            // The destination is a slot of the title's staging buffer, memory the GPU owns
            // (the write-combined heap): the size is stored there when the list has run, and
            // the slot remembers its answer for the title's own copy of it into the entry's
            // readback buffer ([`size_copied`]), which is what its CPU reads.
            if crate::regions::owned(dest as usize, 8) {
                let from = post.data as usize + 8 * *slot as usize;
                l.defer_write(dest as *mut u8, crate::queue::Written::Mapped(from), 8);
                SLOTS
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(dest, (post.clone(), from, crate::frame::current()));
                continue;
            }
            let Some(copy) = crate::shadow::find(dest, 8).filter(|c| c.left(dest) >= 8 && !c.owned() && !c.uploaded())
            else {
                C[C_POST_NO_COPY].fetch_add(1, Ordering::Relaxed);
                continue;
            };
            copy.refresh(l, dest, 8, Ask::sized(Who::RtRange, 8));
            copy.gpu_writes(l, dest, 8);
            if writes.is_empty() {
                crate::barriers::wait(l, crate::barriers::Wait::CopyBefore);
            }
            let offset = copy.offset(dest);
            if post_copy_waw(&mut writes, copy.buffer.as_raw() as usize, offset) {
                crate::barriers::copy_waw_on(&l.list);
            }
            // SAFETY: an open list; both buffers live while the list holds them (the copy is
            // kept by its refresh).
            unsafe { l.list.CopyBufferRegion(&copy.buffer, offset, &post.resource, 8 * u64::from(*slot), 8) };
            C[C_POST_GIVEN].fetch_add(1, Ordering::Relaxed);
        }
    }
    if !writes.is_empty() {
        // Orders the post-build `CopyBufferRegion` writes above (matching
        // `list.rs::copy_owned`'s `CopyBefore` / `CopyAfter` contract).
        // Skipped when no copy ran.
        crate::barriers::wait(l, crate::barriers::Wait::CopyAfter);
    }
}

/// Thread groups a pass of ours dispatches at most in x; its threads step by the threads
/// dispatched (D3D12's limit is 65535).
const MOST_GROUPS: u32 = 65535;

/// The instance counts the title asked top-level sizes for ([`prebuild`]): the host's size to
/// the largest count answered with it. The title sizes a top level's memory once, by a
/// prebuild of its capacity (`xmem_bvh_tlas_prebuild`), and builds any count up to that there.
static TOP_ASKS: Mutex<BTreeMap<u64, u32>> = Mutex::new(BTreeMap::new());

fn top_asks() -> std::sync::MutexGuard<'static, BTreeMap<u64, u32>> {
    TOP_ASKS.lock().unwrap_or_else(|e| e.into_inner())
}

/// The top levels' instance arrays by the structure's name, from its first build until the
/// title gives the memory at that name back ([`arrays_end`]). Taken with no other lock of this
/// module held but the pool's inside it.
static ARRAYS: Mutex<BTreeMap<u64, Arc<Range>>> = Mutex::new(BTreeMap::new());

fn arrays() -> std::sync::MutexGuard<'static, BTreeMap<u64, Arc<Range>>> {
    ARRAYS.lock().unwrap_or_else(|e| e.into_inner())
}

/// The title gives `len` bytes of structure memory at `at` back: the instance arrays of the
/// top levels named there go (a list or record that holds one keeps it until it is reset or
/// replaced).
fn arrays_end(at: u64, len: u64) {
    let ended: Vec<Arc<Range>> = {
        let mut a = arrays();
        let names: Vec<u64> = a.range(at..at + len.max(1)).map(|(&n, _)| n).collect();
        names.into_iter().filter_map(|n| a.remove(&n)).collect()
    };
    drop(ended);
}

/// The range of top-level `job`'s instance array: one for the structure's name, at one place
/// from its first build on. The structure is built in place at its name, so a list recorded
/// before a build and run after it traces the new structure: the array it bound when it was
/// recorded ([`structure`]) must be the one that build writes, in the same list order. So the
/// array is made for every count the title can build there: the largest count it asked a
/// top-level size for that fits the range it gave the structure ([`TOP_ASKS`]: its capacity),
/// and no less than this build's. A build of more instances than the array holds gets a new
/// one at another place (counted: must be 0; a list recorded before then reads the old one,
/// which is short of the new structure's instances). `None` when the pool has no room
/// (counted): the top level gets no host structure.
fn instance_array(job: &Job) -> Option<Arc<Range>> {
    let len = u64::from(job.count) * 4;
    if let Some(r) = arrays().get(&job.dest).filter(|r| r.len >= len) {
        return Some(r.clone());
    }
    // (the title's arena entries take a lock of its own: with none of ours held)
    let given = range_at(job.dest).map_or(0, |r| r.1);
    let most = top_asks().range(..=given).map(|(_, &count)| count).max().unwrap_or(0);
    let made = allocate(u64::from(most.max(job.count)) * 4, 0, true);
    match &made {
        Some(r) => {
            if arrays().insert(job.dest, r.clone()).is_some() {
                POS[X_ARRAYS_MOVED].fetch_add(1, Ordering::Relaxed);
            }
        }
        None => {
            map().as_mut().and_then(|m| gone(m, job.dest));
        }
    }
    made
}

/// Records [`TRIANGLES`] for each bottom level of `writes` (its job in `jobs`, its range):
/// one dispatch a geometry, from the geometry descriptions as the build takes them (the
/// decoded indices and positions in place of the console's formats).
fn write_copies(copies: &Copies, l: &HostList, jobs: &[Job], writes: &[(usize, Arc<Range>)]) {
    l.used_pipeline("[layer: position copies]");
    crate::cardzones::own(l, "layer: position copies for the builds");
    copies.triangles.bind(l);
    let align = |a: u64| (a & !15, (a & 15) as u32);
    let mut written = crate::host::FastSet::default();
    for (k, range) in writes {
        if !written.insert(range.at) {
            // SAFETY: the process-lifetime pool is being overwritten in place.
            unsafe { crate::barriers::resource_barrier_host(l, &[resource_uav_barrier(&copies._pool)]) };
        }
        let job = &jobs[*k];
        let geometries = job.geometries.len() as u32;
        let mut first = 0u32;
        for (g, d) in job.geometries.iter().enumerate() {
            let triangles = triangles_of(d);
            // SAFETY: triangle descriptions (`geometry` makes only those).
            let t = unsafe { d.Anonymous.Triangles };
            let index_size = match t.IndexFormat {
                DXGI_FORMAT_R16_UINT => 2,
                DXGI_FORMAT_R32_UINT => 4,
                _ => 0,
            };
            // (a view nothing reads, where a geometry has no such buffer: the vertices', or the
            // pool's)
            let any = if t.VertexBuffer.StartAddress != 0 { t.VertexBuffer.StartAddress } else { copies.gpu };
            let (vb, vbias) = align(any);
            let (ib, ibias) = align(if index_size != 0 && t.IndexBuffer != 0 { t.IndexBuffer } else { any });
            let (tf, tbias) = align(if t.Transform3x4 != 0 { t.Transform3x4 } else { any });
            let groups = triangles.div_ceil(64).clamp(1, MOST_GROUPS);
            let constants = [
                triangles,
                first,
                g as u32,
                geometries,
                t.VertexFormat.0 as u32,
                t.VertexBuffer.StrideInBytes as u32,
                t.VertexCount,
                vbias,
                index_size,
                ibias,
                u32::from(t.Transform3x4 != 0),
                tbias,
                groups * 64,
                0,
                0,
                0,
            ];
            // SAFETY: an open list; the inputs live while the list holds them (their copies, the
            // call's decode buffer), the pool as long as the process.
            unsafe {
                l.list.SetComputeRoot32BitConstants(0, constants.len() as u32, constants.as_ptr().cast(), 0);
                l.list.SetComputeRootShaderResourceView(1, vb);
                l.list.SetComputeRootShaderResourceView(2, ib);
                l.list.SetComputeRootShaderResourceView(3, tf);
                l.list.SetComputeRootUnorderedAccessView(4, copies.gpu + range.at);
                l.list.Dispatch(groups, 1, 1);
            }
            first += triangles;
        }
        l.hold(Box::new(range.clone()));
        POS[X_WRITTEN].fetch_add(1, Ordering::Relaxed);
        POS[X_TRIANGLES].fetch_add(u64::from(first), Ordering::Relaxed);
    }
}

/// Counts (diagnostics) the instances of a top-level build (`described`, as the call read them)
/// whose bottom level has a copy, and those whose bottom level has a host structure without
/// one, by the instance pass's table of (title, host) pairs and the copies' offsets beside it;
/// and those that name no host structure at an address whose structure ended with its memory
/// ([`ENDED`]).
#[cfg(feature = "diagnostics")]
fn count_instances(described: &[[u32; 16]], table: &[u64], offsets: &[u32]) {
    let (mut with, mut without) = (0u64, 0u64);
    let mut unnamed: Vec<u64> = Vec::new();
    for d in described {
        let bottom = u64::from(d[14]) | u64::from(d[15]) << 32;
        if bottom == 0 {
            continue;
        }
        // (the table's title addresses are sorted, as the pass searches them)
        let (mut lo, mut hi) = (0, offsets.len());
        while lo < hi {
            let mid = (lo + hi) / 2;
            if table[2 * mid] < bottom {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        if lo < offsets.len() && table[2 * lo] == bottom {
            if offsets[lo] != NONE {
                with += 1;
            } else {
                without += 1;
            }
        } else {
            unnamed.push(bottom);
        }
    }
    POS[X_WITH].fetch_add(with, Ordering::Relaxed);
    POS[X_WITHOUT].fetch_add(without, Ordering::Relaxed);
    if !unnamed.is_empty() {
        let n = self::with(&ENDED, |e| unnamed.iter().filter(|a| e.contains_key(a)).count());
        C[C_NAMED_ENDED].fetch_add(n as u64, Ordering::Relaxed);
    }
}

fn uav_barrier() -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER { pResource: std::mem::ManuallyDrop::new(None) }),
        },
    }
}

/// Resource-scoped UAV barrier borrowing `resource` without refcount traffic.
fn resource_uav_barrier(resource: &ID3D12Resource) -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                // SAFETY: a borrowed COM pointer; `ManuallyDrop` never calls
                // `Release`, and the caller keeps `resource` alive past `ResourceBarrier`.
                pResource: unsafe { std::mem::transmute_copy(resource) },
            }),
        },
    }
}

/// Deduplicated resources that need a UAV barrier ahead of
/// `CopyRaytracingAccelerationStructure` and its optional positions-pool copy
/// dispatch in [`copied`] (adapted from `larpcity/larp` `#5484` /
/// `skuza-oss/vodka` `05788f5`, GPL-3.0-or-later).
fn pre_copy_uav_targets<T: Copy + Eq>(from: T, dest: T, pool: Option<T>) -> ([T; 3], usize) {
    let mut out = [from; 3];
    let mut len = 1;
    if dest != from {
        out[len] = dest;
        len += 1;
    }
    if let Some(p) = pool
        && !out[..len].contains(&p)
    {
        out[len] = p;
        len += 1;
    }
    (out, len)
}

/// Deduplicated resources written by [`copied`] that need a post-copy UAV
/// barrier (`dest`, plus `pool` when the positions-pool copy dispatch ran).
fn post_copy_uav_targets<T: Copy + Eq>(dest: T, pool: Option<T>) -> ([T; 2], usize) {
    let mut out = [dest; 2];
    let mut len = 1;
    if let Some(p) = pool
        && p != dest
    {
        out[len] = p;
        len += 1;
    }
    (out, len)
}

#[cfg(test)]
mod copy_uav_targets_tests {
    use super::{post_copy_uav_targets, pre_copy_uav_targets};

    #[test]
    fn pre_and_post_copy_uav_targets_deduplicate_without_omissions() {
        let (targets, len) = pre_copy_uav_targets(1u32, 2, Some(3));
        assert_eq!(&targets[..len], &[1, 2, 3]);

        let (targets, len) = pre_copy_uav_targets(1u32, 2, None);
        assert_eq!(&targets[..len], &[1, 2]);

        let (targets, len) = pre_copy_uav_targets(1u32, 1, Some(3));
        assert_eq!(&targets[..len], &[1, 3]);

        let (targets, len) = pre_copy_uav_targets(1u32, 1, None);
        assert_eq!(&targets[..len], &[1]);

        let (targets, len) = pre_copy_uav_targets(1u32, 2, Some(2));
        assert_eq!(&targets[..len], &[1, 2]);

        let (post, len) = post_copy_uav_targets(2u32, Some(3));
        assert_eq!(&post[..len], &[2, 3]);

        let (post, len) = post_copy_uav_targets(2u32, None);
        assert_eq!(&post[..len], &[2]);

        let (post, len) = post_copy_uav_targets(2u32, Some(2));
        assert_eq!(&post[..len], &[2]);
    }
}

/// Appends `item` to `out` only if its key is not already present, preserving insertion order.
fn push_unique_by<T: Clone, K: Eq>(out: &mut Vec<T>, item: &T, key: impl Fn(&T) -> K) {
    let k = key(item);
    if !out.iter().any(|existing| key(existing) == k) {
        out.push(item.clone());
    }
}

/// Appends `resource` to `out` only if its underlying COM pointer is not already present.
fn push_unique_resource(out: &mut Vec<ID3D12Resource>, resource: &ID3D12Resource) {
    push_unique_by(out, resource, windows::core::Interface::as_raw);
}

#[cfg(test)]
mod build_uav_targets_tests {
    use super::push_unique_by;

    #[test]
    fn push_unique_by_deduplicates_and_preserves_order() {
        let mut out = Vec::new();
        for v in [10u64, 20, 10, 30, 20, 40, 10] {
            push_unique_by(&mut out, &v, |x| *x);
        }
        assert_eq!(out, vec![10, 20, 30, 40]);
    }
}

// ---- our passes ----

/// A compute pass of ours.
struct Pass {
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
}

impl Pass {
    fn bind(&self, l: &HostList) {
        // SAFETY: an open list; the objects live as long as the process.
        unsafe {
            l.list.SetComputeRootSignature(&self.root);
            l.list.SetPipelineState(&self.pso);
        }
    }
}

/// Root parameters: `constants` constants at b0, then root SRVs and UAVs from register 0 each.
struct RootShape {
    constants: u32,
    srvs: u32,
    uavs: u32,
}

const DECODE_ROOT: RootShape = RootShape { constants: 5, srvs: 1, uavs: 1 };
const POSITIONS_ROOT: RootShape = RootShape { constants: 4, srvs: 1, uavs: 1 };
/// [`INSTANCES`]: the copies' offsets beside the table (t2), the instance array (u2).
const INSTANCES_ROOT: RootShape = RootShape { constants: 4, srvs: 3, uavs: 3 };
const TRIANGLES_ROOT: RootShape = RootShape { constants: 16, srvs: 3, uavs: 1 };
const COPY_ROOT: RootShape = RootShape { constants: 4, srvs: 0, uavs: 1 };
const COPY_SRV_ROOT: RootShape = RootShape { constants: 4, srvs: 1, uavs: 1 };

/// One of our passes, `source` compiled for a root signature of `shape`.
fn pass(device: &ID3D12Device, what: &str, source: &str, shape: &RootShape) -> Option<Pass> {
    let mut code: Option<ID3DBlob> = None;
    let mut errors: Option<ID3DBlob> = None;
    // SAFETY: the source and names live through the call; out pointers ours.
    let compiled = unsafe {
        D3DCompile(
            source.as_ptr().cast(),
            source.len(),
            PCSTR::null(),
            None,
            None,
            s!("main"),
            s!("cs_5_1"),
            0,
            0,
            &mut code,
            Some(&mut errors),
        )
    };
    if compiled.is_err() {
        let text = errors.map(|e| {
            // SAFETY: the blob's own bytes.
            let b = unsafe { std::slice::from_raw_parts(e.GetBufferPointer().cast::<u8>(), e.GetBufferSize()) };
            String::from_utf8_lossy(b).into_owned()
        });
        tracing::warn!(what, errors = text.unwrap_or_default(), "host ray tracing: a pass of ours does not compile");
        return None;
    }
    let code = code?;
    let mut params = vec![crate::host::root_param_constants(0, shape.constants)];
    params.extend((0..shape.srvs).map(|r| crate::host::root_param_descriptor(D3D12_ROOT_PARAMETER_TYPE_SRV, r)));
    params.extend((0..shape.uavs).map(|r| crate::host::root_param_descriptor(D3D12_ROOT_PARAMETER_TYPE_UAV, r)));
    let root = crate::host::root_signature_from_params(device, &params).ok()?;
    // SAFETY: the blob's own bytes; the root signature outlives the call.
    let pso = unsafe {
        let bytes = std::slice::from_raw_parts(code.GetBufferPointer().cast::<u8>(), code.GetBufferSize());
        device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::transmute_copy(&root),
            CS: D3D12_SHADER_BYTECODE { pShaderBytecode: bytes.as_ptr().cast(), BytecodeLength: bytes.len() },
            ..Default::default()
        })
    };
    match pso {
        Ok(pso) => Some(Pass { root, pso }),
        Err(e) => {
            tracing::warn!(what, error = %e, "host ray tracing: a pass of ours has no pipeline");
            None
        }
    }
}

/// The bytes [`DECODE`] writes for `triangles` triangles, on 256 bytes: 12 a pair.
fn decoded_indices(triangles: u32) -> u64 {
    (u64::from(triangles.div_ceil(2)) * 12).next_multiple_of(256)
}

/// The console's packed index buffer (DXGI format 53) as 16-bit
/// indices (R16_UINT, what the title's prebuilds are told; an index is one of the buffer's
/// 16-bit values), in triangle order, one pair of triangles a thread: the pair's six indices are
/// three whole dwords at 12 bytes a pair, so no two threads write one dword (a store to a
/// `RWByteAddressBuffer` is of dwords). The last pair of an odd count has a second triangle of
/// 0 0 0, past the build's index count. At `bias` bytes into t0: a 12-byte header (dword 0 bits
/// 16:0 the block records, dword 1 the triangle dwords), the 16-byte block records, a dword per
/// triangle (corners in bits 6:0, 13:7, 20:14, block in 31:21), then the 16-bit indices; a
/// block's base in indices is its record's dword 0 bit 14 << 16 | dword 1 bits 15:0. A triangle
/// past the triangle dwords is 0 0 0, and so is one with a corner past the buffer's `bytes` or
/// an index past the geometry's `vertices` (the build would read past its vertex buffer): no
/// ray hits a triangle of one vertex. `swap`: corners 0 and 2 change places (the geometry's
/// stride bit 15).
const DECODE: &str = r"
cbuffer C : register(b0) { uint triangles; uint swap; uint bias; uint bytes; uint vertices; };
ByteAddressBuffer ib : register(t0);
RWByteAddressBuffer outb : register(u0);
uint u16at(uint o) {
    uint aligned_o = o & ~3u;
    if (aligned_o >= bytes || bytes - aligned_o < 4u) return 0u;
    uint a = bias + o;
    uint w = ib.Load(bias + aligned_o);
    return (w >> ((a & 2u) * 8u)) & 0xFFFFu;
}
uint3 corners(uint t, uint blocks, uint first, uint words) {
    if (t >= triangles || t >= words) return uint3(0u, 0u, 0u);
    if (first > bytes || t >= (bytes - first) / 4u) return uint3(0u, 0u, 0u);
    uint tri = ib.Load(bias + first + 4u * t);
    uint blk = tri >> 21;
    if (blk >= blocks) return uint3(0u, 0u, 0u);
    uint2 rec = ib.Load2(bias + 12u + 16u * blk);
    uint base = (((rec.x >> 14) & 1u) << 16) | (rec.y & 0xFFFFu);
    if (words > (bytes - first) / 4u) return uint3(0u, 0u, 0u);
    uint at = first + 4u * words;
    uint c0 = tri & 0x7Fu;
    uint c1 = (tri >> 7) & 0x7Fu;
    uint c2 = (tri >> 14) & 0x7Fu;
    if (swap != 0u) { uint c = c0; c0 = c2; c2 = c; }
    uint3 o = at + 2u * (base + uint3(c0, c1, c2));
    uint last = max(o.x, max(o.y, o.z)) & ~3u;
    if (last >= bytes || bytes - last < 4u) return uint3(0u, 0u, 0u);
    uint3 v = uint3(u16at(o.x), u16at(o.y), u16at(o.z));
    if (any(v >= vertices)) return uint3(0u, 0u, 0u);
    return v;
}
[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    uint p = id.x;
    if (2u * p >= triangles) return;
    if (bytes < 12u) {
        outb.Store3(12u * p, uint3(0u, 0u, 0u));
        return;
    }
    uint blocks = ib.Load(bias) & 0x1FFFFu;
    uint words = ib.Load(bias + 4u);
    uint first = 12u + 16u * blocks;
    if (first > bytes) {
        outb.Store3(12u * p, uint3(0u, 0u, 0u));
        return;
    }
    uint3 a = corners(2u * p, blocks, first, words);
    uint3 b = corners(2u * p + 1u, blocks, first, words);
    outb.Store3(12u * p, uint3(a.x | (a.y << 16), a.z | (b.x << 16), b.y | (b.z << 16)));
}
";

/// Bytes of vertex format 16's header before the vertex buffer ([`POSITIONS`]).
const HEADER: u64 = 32;

/// [`POSITIONS`] on the CPU, for the report: one vertex (dwords `d0`, `d1`) with its geometry's
/// header (8 dwords).
#[cfg(feature = "diagnostics")]
fn quantised(header: &[u32; 8], d0: u32, d1: u32) -> [f64; 3] {
    let q = [d0 >> 8, ((d1 & 0xFFFF) << 8) | (d0 & 0xFF), d1 >> 16];
    let p: [f32; 3] = std::array::from_fn(|i| q[i] as f32 * f32::from_bits(header[4 + i]) + f32::from_bits(header[i]));
    let p = p.map(f64::from);
    match header[3] {
        0 => [p[2], p[1], p[0]],
        1 => [p[1], p[2], p[0]],
        _ => p,
    }
}

/// The console's vertex format 16, a quantised position of 8 bytes, as the console's builder
/// decodes it (`LeafRehydration` block 404), written as R32G32B32_FLOAT
/// for every vertex of a geometry, one vertex a thread. [`HEADER`] bytes before the vertex
/// buffer (at `bias` bytes into t0): the offset (3 floats) and a mode dword, then the scale (3
/// floats) at -16. A vertex is two dwords d0, d1 at the stride's step: a = d0 bits 31:8, b = d1
/// bits 15:0 << 8 | d0 bits 7:0, c = d1 bits 31:16, as unsigned integers;
/// p = (a, b, c) * scale + offset per component. The mode orders p's components as x, y, z:
/// 0 (p2, p1, p0), 1 (p1, p2, p0), any other (p0, p1, p2). A position with a component that is
/// not finite (a header of NaN or infinite floats, or one whose product overflows) is written
/// as three NaNs: every triangle that uses it is inactive in the host's build (a vertex whose
/// x is NaN), as on the console no ray hits one: its node test misses a triangle with a NaN
/// coordinate and gives one with an infinite coordinate no finite distance. The build would
/// otherwise take the infinities into its boxes.
const POSITIONS: &str = r"
cbuffer C : register(b0) { uint vertices; uint stride; uint bias; uint unused; };
ByteAddressBuffer vb : register(t0);
RWByteAddressBuffer outb : register(u0);
[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    uint v = id.x;
    if (v >= vertices) return;
    uint4 head = vb.Load4(bias);
    float3 offset = asfloat(head.xyz);
    float3 scale = asfloat(vb.Load3(bias + 16u));
    uint2 d = vb.Load2(bias + 32u + stride * v);
    float3 q = float3(float(d.x >> 8), float(((d.y & 0xFFFFu) << 8) | (d.x & 0xFFu)), float(d.y >> 16));
    float3 p = q * scale + offset;
    float3 o = head.w == 0u ? p.zyx : (head.w == 1u ? p.yzx : p);
    uint3 u = asuint(o);
    if (any((u & 0x7FFFFFFFu) >= 0x7F800000u)) u = uint3(0x7FC00000u, 0x7FC00000u, 0x7FC00000u);
    outb.Store3(12u * v, u);
}
";

/// The title's instance descriptions (64 bytes, the bottom level's title address at +56) with
/// that address replaced by its host structure's, found in the table of (title, host) pairs
/// sorted by title address, and with the flags byte (+55) cut to the four D3D12 instance flags
/// (the title's `rt_instance_flags_to_d3d12` can set 0xC0 there, which is no D3D12 flag). An instance whose structure is not there gets mask 0 and no
/// structure (it stays in its place, so instance indices do not move), and is counted.
///
/// Beside the table, a dword an entry (t2), the pool
/// offset of the entry's copy or [`NONE`]; instance i's goes to dword i of the instance array
/// (u2), [`NONE`] for an instance that names no bottom level or one with no host structure.
const INSTANCES: &str = r"
cbuffer C : register(b0) { uint count; uint entries; uint bias; uint unused; };
ByteAddressBuffer src : register(t0);
ByteAddressBuffer table : register(t1);
RWByteAddressBuffer outb : register(u0);
RWByteAddressBuffer misses : register(u1);
ByteAddressBuffer copies : register(t2);
RWByteAddressBuffer arrayb : register(u2);
groupshared uint gs_misses;
bool before(uint2 a, uint2 b) { return a.y < b.y || (a.y == b.y && a.x < b.x); }
[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID, uint gi : SV_GroupIndex) {
    if (gi == 0u) gs_misses = 0u;
    GroupMemoryBarrierWithGroupSync();
    uint i = id.x;
    if (i < count) {
        uint at = bias + 64u * i;
        uint4 d0 = src.Load4(at);
        uint4 d1 = src.Load4(at + 16u);
        uint4 d2 = src.Load4(at + 32u);
        uint4 d3 = src.Load4(at + 48u);
        // Of the flags byte only the four D3D12 instance flags: the title's can hold 0xC0.
        d3.y &= 0x0FFFFFFFu;
        uint2 blas = d3.zw;
        uint copy = 4294967295u;
        if (blas.x != 0u || blas.y != 0u) {
            uint lo = 0u;
            uint hi = entries;
            while (lo < hi) {
                uint mid = (lo + hi) / 2u;
                if (before(table.Load2(16u * mid), blas)) lo = mid + 1u; else hi = mid;
            }
            bool found = false;
            if (lo < entries) {
                uint2 k = table.Load2(16u * lo);
                found = k.x == blas.x && k.y == blas.y;
            }
            if (found) {
                d3.zw = table.Load2(16u * lo + 8u);
                copy = copies.Load(4u * lo);
            } else {
                d3.x &= 0x00FFFFFFu;
                d3.zw = uint2(0u, 0u);
                uint was;
                InterlockedAdd(gs_misses, 1u, was);
            }
        }
        outb.Store4(64u * i, d0);
        outb.Store4(64u * i + 16u, d1);
        outb.Store4(64u * i + 32u, d2);
        outb.Store4(64u * i + 48u, d3);
        arrayb.Store(4u * i, copy);
    }
    GroupMemoryBarrierWithGroupSync();
    if (gi == 0u && gs_misses != 0u) {
        uint was;
        misses.InterlockedAdd(0, gs_misses, was);
    }
}
";

/// A bottom level's copy of its triangles' positions ([`Range`]), one geometry a dispatch,
/// from the inputs its build reads: vertices at `vbias` bytes into t0 (stride, count, the DXGI
/// format the build takes: the decoded format 16 is R32G32B32_FLOAT), indices at `ibias` into
/// t1 (2 or 4 bytes; 0: none, the vertices in threes), the Transform3x4 at `tbias` into t2
/// (when `transform`), into u0 from the range's start. A vertex is decoded as D3D12 reads it:
/// UNORM n / (2^b - 1), SNORM max(n / (2^(b-1) - 1), -1), a two-component format's z 0, a
/// fourth component not read. An index past the vertices reads the last vertex (a root view
/// has no bounds). Thread 0 writes the geometry's dword of the header (and the first
/// geometry's the count, the last's the total); the threads step by `threads`.
const TRIANGLES: &str = r"
cbuffer C : register(b0) {
    uint triangles; uint first; uint geometry; uint geometries;
    uint format; uint stride; uint vertices; uint vbias;
    uint index_size; uint ibias; uint transform; uint tbias;
    uint threads; uint unused0; uint unused1; uint unused2;
};
ByteAddressBuffer vb : register(t0);
ByteAddressBuffer ib : register(t1);
ByteAddressBuffer tf : register(t2);
RWByteAddressBuffer outb : register(u0);
uint byte_at(uint a) { return (vb.Load(a & ~3u) >> ((a & 3u) * 8u)) & 0xFFu; }
uint half_at(uint a) { return (vb.Load(a & ~3u) >> ((a & 2u) * 8u)) & 0xFFFFu; }
float unorm16(uint h) { return float(h) / 65535.0; }
float snorm16(uint h) { return max(float(asint(h << 16u) >> 16) / 32767.0, -1.0); }
float unorm8(uint b) { return float(b) / 255.0; }
float snorm8(uint b) { return max(float(asint(b << 24u) >> 24) / 127.0, -1.0); }
float3 vertex(uint v) {
    uint a = vbias + stride * min(v, vertices - 1u);
    if (format == 6u) return asfloat(vb.Load3(a));
    if (format == 10u) return f16tof32(uint3(half_at(a), half_at(a + 2u), half_at(a + 4u)));
    if (format == 34u) return float3(f16tof32(uint2(half_at(a), half_at(a + 2u))), 0.0);
    if (format == 13u) return float3(snorm16(half_at(a)), snorm16(half_at(a + 2u)), snorm16(half_at(a + 4u)));
    if (format == 37u) return float3(snorm16(half_at(a)), snorm16(half_at(a + 2u)), 0.0);
    if (format == 11u) return float3(unorm16(half_at(a)), unorm16(half_at(a + 2u)), unorm16(half_at(a + 4u)));
    if (format == 35u) return float3(unorm16(half_at(a)), unorm16(half_at(a + 2u)), 0.0);
    if (format == 24u) {
        uint w = vb.Load(a);
        return float3(float(w & 0x3FFu), float((w >> 10) & 0x3FFu), float((w >> 20) & 0x3FFu)) / 1023.0;
    }
    if (format == 28u) return float3(unorm8(byte_at(a)), unorm8(byte_at(a + 1u)), unorm8(byte_at(a + 2u)));
    if (format == 31u) return float3(snorm8(byte_at(a)), snorm8(byte_at(a + 1u)), snorm8(byte_at(a + 2u)));
    if (format == 49u) return float3(unorm8(byte_at(a)), unorm8(byte_at(a + 1u)), 0.0);
    if (format == 51u) return float3(snorm8(byte_at(a)), snorm8(byte_at(a + 1u)), 0.0);
    return float3(0.0, 0.0, 0.0);
}
uint index_of(uint k) {
    if (index_size == 0u) return k;
    if (index_size == 2u) {
        uint a = ibias + 2u * k;
        return (ib.Load(a & ~3u) >> ((a & 2u) * 8u)) & 0xFFFFu;
    }
    return ib.Load(ibias + 4u * k);
}
float3 placed(float3 p) {
    if (transform == 0u) return p;
    float4 r0 = asfloat(tf.Load4(tbias));
    float4 r1 = asfloat(tf.Load4(tbias + 16u));
    float4 r2 = asfloat(tf.Load4(tbias + 32u));
    return float3(dot(r0.xyz, p) + r0.w, dot(r1.xyz, p) + r1.w, dot(r2.xyz, p) + r2.w);
}
[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    if (id.x == 0u) {
        if (geometry == 0u) outb.Store(0u, geometries);
        outb.Store(4u + 4u * geometry, first);
        if (geometry + 1u == geometries) outb.Store(8u + 4u * geometry, first + triangles);
    }
    uint area = 4u * (geometries + 2u);
    for (uint t = id.x; t < triangles; t += threads) {
        float3 p0 = placed(vertex(index_of(3u * t)));
        float3 p1 = placed(vertex(index_of(3u * t + 1u)));
        float3 p2 = placed(vertex(index_of(3u * t + 2u)));
        uint at = area + 36u * (first + t);
        outb.Store3(at, asuint(p0));
        outb.Store3(at + 12u, asuint(p1));
        outb.Store3(at + 24u, asuint(p2));
    }
}
";

/// A range of the pool copied to another: `quads` 16-byte units from byte `source` to byte
/// `dest` of u0, the threads stepping by `threads`.
const COPY: &str = r"
cbuffer C : register(b0) { uint source; uint dest; uint quads; uint threads; };
RWByteAddressBuffer pool : register(u0);
[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    for (uint q = id.x; q < quads; q += threads) {
        pool.Store4(dest + 16u * q, pool.Load4(source + 16u * q));
    }
}
";

/// [`COPY`] reading the pool through t0, an SRV of the same buffer ([`copy_srv`]).
const COPY_SRV: &str = r"
cbuffer C : register(b0) { uint source; uint dest; uint quads; uint threads; };
ByteAddressBuffer src : register(t0);
RWByteAddressBuffer pool : register(u0);
[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    for (uint q = id.x; q < quads; q += threads) {
        pool.Store4(dest + 16u * q, src.Load4(source + 16u * q));
    }
}
";

// ---- what the report says of the structures the committed hits' samples name ----

/// A bottom level's geometry as the host built it.
#[cfg(feature = "diagnostics")]
#[derive(Clone)]
struct Geometry {
    vertex_format: u32,
    stride: u64,
    vertices: u32,
    /// The host's (a packed buffer: R16 after the decode).
    index_format: u32,
    indices: u32,
    transform: bool,
    /// From the title's packed format 53, decoded.
    packed: bool,
    /// From the title's quantised vertex format 16, decoded.
    quantised: bool,
    opaque: bool,
    source: Source,
}

/// Where a geometry's triangles are in title memory, as its build named them: what the report
/// needs to read one triangle again.
#[cfg(feature = "diagnostics")]
#[derive(Clone, Copy)]
struct Source {
    vertices_at: u64,
    indices_at: u64,
    /// 0: none.
    transform_at: u64,
    /// The low 15 bits, as the build masks it (bit 15 is `swap`).
    stride: u64,
    vertex_format: u32,
    /// The title's: 0 none, 57 R16, 42 R32, 53 packed.
    index_format: u32,
    /// Packed indices: corners 0 and 2 change places.
    swap: bool,
    vertices: u32,
    indices: u32,
}

/// How a bottom level's host structure was last made, and its geometries.
#[cfg(feature = "diagnostics")]
struct Made {
    how: String,
    geometries: Vec<Geometry>,
}

#[cfg(feature = "diagnostics")]
static MADE: Mutex<Option<HashMap<u64, Made>>> = Mutex::new(None);
/// Title addresses whose structure ended with its memory ([`released`]) and where none was
/// made since ([`put`]): an instance that names one ([`count_instances`]) is the title naming a
/// prebuilt structure after its resource's memory was taken back.
#[cfg(feature = "diagnostics")]
static ENDED: Mutex<Option<HashMap<u64, ()>>> = Mutex::new(None);
/// Top levels by title address: the instance descriptions as each of their last
/// [`KEPT_BUILDS`] builds read them, the last first. A top level is built every frame from
/// another instance list, so a sample's instance is looked for by its ID among these. The
/// samples are the first lanes after the report before cleared them, so their build is a
/// whole report interval back: about 65 frames in one run (a report every 5 s at 13 frames a
/// second), one build of a top level a frame.
#[cfg(feature = "diagnostics")]
static TOPS: Mutex<Option<HashMap<u64, std::collections::VecDeque<Arc<Vec<[u32; 16]>>>>>> = Mutex::new(None);
#[cfg(feature = "diagnostics")]
const KEPT_BUILDS: usize = 192;
/// The top level last bound to each (program, structure view).
#[cfg(feature = "diagnostics")]
static BOUND_TOPS: Mutex<Option<HashMap<(usize, u32), u64>>> = Mutex::new(None);

/// Opaque bits of rehydrated leaves, by [`leaf_flags`]:
/// structures read, their leaves, leaves whose opaque bit is set, leaves opaque whose geometry
/// is not, leaves not opaque whose geometry is, leaves naming a geometry past the call's,
/// structures not readable, structures whose leaf arrays lie in a buffer the card owns.
#[cfg(feature = "diagnostics")]
const L_STRUCTURES: usize = 0;
#[cfg(feature = "diagnostics")]
const L_LEAVES: usize = 1;
#[cfg(feature = "diagnostics")]
const L_OPAQUE: usize = 2;
#[cfg(feature = "diagnostics")]
const L_LEAF_ONLY: usize = 3;
#[cfg(feature = "diagnostics")]
const L_GEOMETRY_ONLY: usize = 4;
#[cfg(feature = "diagnostics")]
const L_NO_GEOMETRY: usize = 5;
#[cfg(feature = "diagnostics")]
const L_UNREADABLE: usize = 6;
#[cfg(feature = "diagnostics")]
const L_TAKEN: usize = 7;
/// [`L_STRUCTURES`].. since the last report (the report takes them) and since the start.
#[cfg(feature = "diagnostics")]
static LEAVES: [[AtomicU64; 8]; 2] = [const { [const { AtomicU64::new(0) }; 8] }; 2];
/// One line for each of the first [`MISMATCHED_KEPT`] structures with a leaf whose opaque bit
/// differs from its geometry's flag, and how many of them the report has said.
#[cfg(feature = "diagnostics")]
static MISMATCHED: Mutex<(Vec<String>, usize)> = Mutex::new((Vec::new(), 0));
#[cfg(feature = "diagnostics")]
const MISMATCHED_KEPT: usize = 8;
/// A leaf count above this is taken as a header misread.
#[cfg(feature = "diagnostics")]
const MOST_LEAVES: u32 = 1 << 22;

/// Counts the opaque bits of the leaves of the dehydrated source of the rehydrate description
/// at `desc` (the `i`th of its call; `cpu` the call's array of header CPU addresses, or 0)
/// against `job`'s geometries' flags as the host build takes them (`D3D12_RAYTRACING_GEOMETRY_
/// FLAG_OPAQUE`, [`geometry`]). The console's `LeafRehydration` stores each leaf's flags byte
/// as its node's flags, and its bit 0 is the node's opaque bit.
/// Where the DLL's Rehydrate takes them: the header at
/// `cpu[i]`, else at the source (desc +0x20); its +0xC the leaf count, its +0x34 the offset of
/// the leaf arrays from the source. Leaves in groups of 2048: group g's arrays at source +
/// [+0x34] + g * 0x20000, for n leaves: the geometry index (24 bits) of leaf l at 3l, its
/// flags byte at 3n + l. Read with [`peek`]'s reader: the report's reads, not the layer's.
#[cfg(feature = "diagnostics")]
fn leaf_flags(job: &Job, desc: u64, cpu: u64, i: u64) {
    let add = |k: usize, v: u64| {
        for c in &LEAVES {
            c[k].fetch_add(v, Ordering::Relaxed);
        }
    };
    let taken = |at: u64, len: usize| crate::regions::touches_taken(at as usize, len);
    let geometry_opaque: Vec<bool> = job.geometries.iter().map(|g| g.Flags.0 & 1 != 0).collect();
    let source = desc.checked_add(0x20).and_then(peek::<u64>).unwrap_or(0);
    let header = if cpu != 0 { cpu.checked_add(8 * i).and_then(peek::<u64>).unwrap_or(0) } else { source };
    if header != 0 && taken(header, 0x38) {
        add(L_TAKEN, 1);
        return;
    }
    let Some(h) = peek::<[u32; 14]>(header) else {
        add(L_UNREADABLE, 1);
        return;
    };
    let (leaves, base) = (h[3], h[13]);
    if source == 0 || leaves > MOST_LEAVES {
        add(L_UNREADABLE, 1);
        return;
    }
    let mut bytes = Vec::new();
    let (mut opaque, mut leaf_only, mut geometry_only, mut none) = (0u64, 0u64, 0u64, 0u64);
    for g in 0..leaves.div_ceil(2048) {
        let n = (leaves - g * 2048).min(2048) as usize;
        let Some(at) = source.checked_add(u64::from(base) + u64::from(g) * 0x20000)
            .filter(|at| at.checked_add((4 * n) as u64).is_some())
        else {
            add(L_UNREADABLE, 1);
            return;
        };
        if taken(at, 4 * n) {
            add(L_TAKEN, 1);
            return;
        }
        bytes.resize(4 * n, 0);
        if !crate::host::read_title(at as *const u8, &mut bytes) {
            add(L_UNREADABLE, 1);
            return;
        }
        for l in 0..n {
            let geometry = u32::from_le_bytes([bytes[3 * l], bytes[3 * l + 1], bytes[3 * l + 2], 0]);
            let leaf = bytes[3 * n + l] & 1 != 0;
            opaque += u64::from(leaf);
            match geometry_opaque.get(geometry as usize) {
                None => none += 1,
                Some(&g) if g != leaf => {
                    if leaf {
                        leaf_only += 1;
                    } else {
                        geometry_only += 1;
                    }
                }
                Some(_) => {}
            }
        }
    }
    add(L_STRUCTURES, 1);
    add(L_LEAVES, u64::from(leaves));
    add(L_OPAQUE, opaque);
    add(L_LEAF_ONLY, leaf_only);
    add(L_GEOMETRY_ONLY, geometry_only);
    add(L_NO_GEOMETRY, none);
    if leaf_only + geometry_only > 0 {
        let mut m = MISMATCHED.lock().unwrap_or_else(|e| e.into_inner());
        if m.0.len() < MISMATCHED_KEPT {
            m.0.push(format!(
                "    structure {:#x}: {} geometries ({} opaque), {leaves} leaves ({opaque} opaque), {} differ from their \
                 geometry's flag: {leaf_only} leaf opaque and geometry not, {geometry_only} geometry opaque and leaf \
                 not; {none} name no geometry",
                job.dest,
                geometry_opaque.len(),
                geometry_opaque.iter().filter(|&&o| o).count(),
                leaf_only + geometry_only,
            ));
        }
    }
}

/// `f` on one of the maps above (taken after [`map`]'s lock where both are held).
#[cfg(feature = "diagnostics")]
fn with<K, V, R>(m: &Mutex<Option<HashMap<K, V>>>, f: impl FnOnce(&mut HashMap<K, V>) -> R) -> R {
    f(m.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashMap::new))
}

/// The samples of the committed hits of site `n` (ordinal, a site with a candidate body; `k`
/// its view's place in program `program`, `label` its name in the report) as report lines,
/// from the counts buffer's mapping `counts` (whose sample count it clears). Under each hit:
/// the instance it names, found by its ID among the kept top-level builds ([`find`]), and its
/// triangle checked against title memory ([`check`]); then what the layer knows of each
/// instance found.
#[cfg(feature = "diagnostics")]
fn samples(counts: *mut u32, program: usize, hash: u64, n: usize, k: usize, label: &str) -> Vec<String> {
    use larp_shader::emit::sites::{SAMPLE_DWORDS, SAMPLE_SITES, SAMPLES_AT, SAMPLES_KEPT, SITE_SAMPLES};
    if n as u32 >= SAMPLE_SITES {
        return Vec::new();
    }
    let area = (SAMPLES_AT + n as u32 * SITE_SAMPLES) as usize;
    // SAFETY: the mapping holds COUNT_DWORDS dwords, the site's area among them.
    let dword = |i: usize| unsafe { counts.add(i).read_volatile() };
    let f = |w: u32| f32::from_bits(w);
    let bound = with(&BOUND_TOPS, |m| m.get(&(program, k as u32)).copied());
    let mut lines = Vec::new();
    // The instances found, with the geometry the sample names.
    let mut named: Vec<(Found, u32)> = Vec::new();
    let first = area + 1;
    let seen = dword(area);
    let records = seen.min(SAMPLES_KEPT) as usize;
    if seen > 0 {
        lines.push(format!("    {hash:016x} {label}, committed hit: {seen} lanes, the first {records}:"));
    }
    for r in 0..records {
        let w: Vec<u32> = (0..SAMPLE_DWORDS as usize).map(|i| dword(first + r * SAMPLE_DWORDS as usize + i)).collect();
        lines.push(format!(
            "      origin ({}, {}, {}) direction ({}, {}, {}) t min {} t max {}; query: t {} instance index {} ID {} \
             geometry {} primitive {} {} face",
            f(w[0]),
            f(w[1]),
            f(w[2]),
            f(w[3]),
            f(w[4]),
            f(w[5]),
            f(w[6]),
            f(w[7]),
            f(w[8]),
            w[9],
            w[10],
            w[11],
            w[12],
            if w[13] != 0 { "front" } else { "back" }
        ));
        let (index, id, geometry) = (w[9], w[10], w[11]);
        let Some(found) = find(bound, index, id) else {
            lines.push(format!("        instance index {index} ID {id}: no kept build of a top level has that ID at that index"));
            continue;
        };
        lines.push(format!("        instance index {index} ID {id}: {}; {}", found.at(), check(&found, &w)));
        if !named.iter().any(|(n, g)| n.top == found.top && n.back == found.back && n.index == index && *g == geometry) {
            named.push((found, geometry));
        }
    }
    // (a count of 0 again: the next lanes are kept)
    // SAFETY: as above.
    unsafe { counts.add(area).write_volatile(0) };
    if named.is_empty() {
        return lines;
    }
    lines.push(match bound {
        Some(top) => format!("      top level last bound to this view: {top:#x}"),
        None => "      (no top level bound to this site's view is known)".to_owned(),
    });
    for (found, geometry) in named {
        let d = found.d;
        let bottom = u64::from(d[14]) | u64::from(d[15]) << 32;
        let rows: Vec<String> = (0..3)
            .map(|r| format!("({}, {}, {}, {})", f(d[4 * r]), f(d[4 * r + 1]), f(d[4 * r + 2]), f(d[4 * r + 3])))
            .collect();
        lines.push(format!(
            "      instance {} ({}): transform {}; ID {} mask {:#x} contribution {} flags {:#x}; bottom level {bottom:#x}",
            found.index,
            found.at(),
            rows.join(" "),
            d[12] & 0xFF_FFFF,
            d[12] >> 24,
            d[13] & 0xFF_FFFF,
            d[13] >> 24,
        ));
        let Some(m) = with(&MADE, |m| m.get(&bottom).map(|m| (m.how.clone(), m.geometries.clone()))) else {
            lines.push("        bottom level: no host structure is known at that address".to_owned());
            continue;
        };
        let m = Made { how: m.0, geometries: m.1 };
        let g = match m.geometries.get(geometry as usize) {
            Some(g) => format!(
                "geometry {geometry}: vertex format {}{} stride {} vertices {}, index format {}{} indices {}, {}, {}; in \
                 title memory: vertices at {:#x}, indices at {:#x} (format {}{}), transform {}",
                g.vertex_format,
                if g.quantised { " (decoded from the quantised format 16)" } else { "" },
                g.stride,
                g.vertices,
                g.index_format,
                if g.packed { " (decoded from the packed format)" } else { "" },
                g.indices,
                if g.transform { "a Transform3x4" } else { "no transform" },
                if g.opaque { "opaque" } else { "not opaque" },
                g.source.vertices_at,
                g.source.indices_at,
                g.source.index_format,
                if g.source.swap { ", corners 0 and 2 swapped" } else { "" },
                if g.source.transform_at != 0 { format!("at {:#x}", g.source.transform_at) } else { "none".to_owned() },
            ),
            None => format!("geometry {geometry}: not among them"),
        };
        lines.push(format!("        bottom level: {}, {} geometries; {g}", m.how, m.geometries.len()));
    }
    lines
}

/// A sample's instance as a kept top-level build describes it.
#[cfg(feature = "diagnostics")]
struct Found {
    top: u64,
    /// Builds before the top level's last (0: the last).
    back: usize,
    /// Of the top level's kept builds, those with the sample's ID at that index.
    with_id: usize,
    /// Those all describe the instance alike, so which of them the sample saw does not matter.
    alike: bool,
    kept: usize,
    index: u32,
    /// The top level is the one last bound to the sample's view.
    bound: bool,
    /// The instance's description as that build read it.
    d: [u32; 16],
}

#[cfg(feature = "diagnostics")]
impl Found {
    /// Which build it is, for the report.
    fn at(&self) -> String {
        format!(
            "{} of top level {:#x}{} ({} of its {} kept builds have that ID there{})",
            if self.back == 0 { "the last build".to_owned() } else { format!("{} builds before the last", self.back) },
            self.top,
            if self.bound { "" } else { ", not the one last bound to this view" },
            self.with_id,
            self.kept,
            if self.with_id < 2 {
                ""
            } else if self.alike {
                ", all with the same description"
            } else {
                ", not all with the same description"
            },
        )
    }
}

/// The latest kept build with instance ID `id` at instance index `index`: among the builds of
/// the top level last bound to the view (`bound`) first, then among the other top levels'.
#[cfg(feature = "diagnostics")]
fn find(bound: Option<u64>, index: u32, id: u32) -> Option<Found> {
    with(&TOPS, |m| {
        let mut others: Vec<u64> = m.keys().copied().filter(|&t| Some(t) != bound).collect();
        others.sort_unstable();
        bound.into_iter().chain(others).find_map(|top| {
            let builds = m.get(&top)?;
            let at = |b: &Arc<Vec<[u32; 16]>>| b.get(index as usize).filter(|d| d[12] & 0xFF_FFFF == id).copied();
            let (back, d) = builds.iter().enumerate().find_map(|(i, b)| at(b).map(|d| (i, d)))?;
            Some(Found {
                top,
                back,
                with_id: builds.iter().filter(|b| at(*b).is_some()).count(),
                alike: builds.iter().filter_map(at).all(|other| other == d),
                kept: builds.len(),
                index,
                bound: Some(top) == bound,
                d,
            })
        })
    })
}

/// A query hit's triangle (sample record `w`) read from title memory, placed by its geometry's
/// Transform3x4 and by the found instance's transform, and the sample's ray intersected with
/// it on the CPU in double precision, beside the query's t and face. Title memory now is not
/// necessarily what the build read (a structure may have been rebuilt since, or its buffers
/// reused); the bottom level's geometries are those of its last build.
#[cfg(feature = "diagnostics")]
fn check(found: &Found, w: &[u32]) -> String {
    let f = |i: usize| f64::from(f32::from_bits(w[i]));
    let (geometry, primitive) = (w[11], w[12]);
    let bottom = u64::from(found.d[14]) | u64::from(found.d[15]) << 32;
    let source = with(&MADE, |m| m.get(&bottom).map(|m| m.geometries.get(geometry as usize).map(|g| g.source)));
    let source = match source {
        None => return format!("triangle: no host structure is known at the bottom level's address {bottom:#x}"),
        Some(None) => return format!("triangle: geometry {geometry} is not among the bottom level's"),
        Some(Some(s)) => s,
    };
    let (indices, v) = match triangle(&source, primitive) {
        Ok(t) => t,
        Err(e) => return format!("triangle (geometry {geometry} primitive {primitive}): {e}"),
    };
    let instance: [f64; 12] = std::array::from_fn(|i| f64::from(f32::from_bits(found.d[i])));
    let world = v.map(|p| apply(&instance, p));
    let (o, d, t_min, t_max) = ([f(0), f(1), f(2)], [f(3), f(4), f(5)], f(6), f(7));
    let cpu = match intersect(o, d, world) {
        None => "no intersection".to_owned(),
        Some((t, b1, b2, clockwise)) => {
            // D3D12 decides the face in object space: an instance transform that mirrors does
            // not turn it round; the instance flag TRIANGLE_FRONT_COUNTERCLOCKWISE (0x2) does.
            let front = clockwise ^ (det3(&instance) < 0.0) ^ (found.d[13] >> 24 & 2 != 0);
            format!(
                "t {t:.6}{} (barycentrics {b1:.4}, {b2:.4}) {} face",
                if t < t_min || t > t_max { ", outside t min..t max" } else { "" },
                if front { "front" } else { "back" }
            )
        }
    };
    let p = |p: [f64; 3]| format!("({:.4}, {:.4}, {:.4})", p[0], p[1], p[2]);
    format!(
        "triangle (geometry {geometry} primitive {primitive}, indices {} {} {}; world-space vertices from title memory \
         as it holds them now) {} {} {}; CPU: {cpu}; query: t {} {} face",
        indices[0],
        indices[1],
        indices[2],
        p(world[0]),
        p(world[1]),
        p(world[2]),
        f32::from_bits(w[8]),
        if w[13] != 0 { "front" } else { "back" },
    )
}

/// Reads a `T` of title memory for the report, with no count of a read inside a buffer the
/// card owns: the count is of the layer's reads, and this one is the report's.
#[cfg(feature = "diagnostics")]
fn peek<T: Copy + Default>(at: u64) -> Option<T> {
    if at == 0 || at.checked_add(size_of::<T>() as u64).is_none() {
        return None;
    }
    let mut v = T::default();
    // SAFETY: `v` is plain data of that many bytes.
    let bytes = unsafe { std::slice::from_raw_parts_mut((&raw mut v).cast::<u8>(), size_of::<T>()) };
    crate::host::read_title(at as *const u8, bytes).then_some(v)
}

/// Triangle `p` of a geometry from title memory: its three indices and its vertices in the
/// bottom level's space (the geometry's Transform3x4 applied), or what failed.
#[cfg(feature = "diagnostics")]
fn triangle(s: &Source, p: u32) -> Result<([u32; 3], [[f64; 3]; 3]), String> {
    let triangles = if s.index_format == 0 { s.vertices / 3 } else { s.indices / 3 };
    if p >= triangles {
        return Err(format!("primitive {p} is past the geometry's {triangles} triangles"));
    }
    let unreadable = |at: u64| format!("indices at {at:#x} not readable");
    let i: [u32; 3] = match s.index_format {
        0 => [3 * p, 3 * p + 1, 3 * p + 2],
        57 => {
            let at = s.indices_at + 6 * u64::from(p);
            peek::<[u16; 3]>(at).ok_or_else(|| unreadable(at))?.map(u32::from)
        }
        42 => {
            let at = s.indices_at + 12 * u64::from(p);
            peek::<[u32; 3]>(at).ok_or_else(|| unreadable(at))?
        }
        53 => packed(s, p)?,
        other => return Err(format!("index format {other} not decoded")),
    };
    if component(s.vertex_format).is_none() {
        return Err(format!("vertex format {} not decoded", s.vertex_format));
    }
    // Format 16: its header, before the vertices ([`POSITIONS`]).
    let header = if s.vertex_format == 16 {
        let at = s.vertices_at.saturating_sub(HEADER);
        Some(peek::<[u32; 8]>(at).ok_or_else(|| format!("the format 16 header at {at:#x} not readable"))?)
    } else {
        None
    };
    let mut v = [[0.0; 3]; 3];
    for (c, &x) in i.iter().enumerate() {
        if x >= s.vertices {
            return Err(format!("indices {i:?}: {x} is past the geometry's {} vertices", s.vertices));
        }
        let at = s.vertices_at + s.stride * u64::from(x);
        let mut b = [0u8; 12];
        if at == 0 || !crate::host::read_title(at as *const u8, &mut b[..vertex_bytes(s.vertex_format) as usize]) {
            return Err(format!("indices {i:?}: vertex {x} at {at:#x} not readable"));
        }
        v[c] = match &header {
            Some(h) => {
                let d = |k: usize| u32::from_le_bytes([b[4 * k], b[4 * k + 1], b[4 * k + 2], b[4 * k + 3]]);
                quantised(h, d(0), d(1))
            }
            None => position(s.vertex_format, &b)
                .ok_or_else(|| format!("vertex format {} not decoded", s.vertex_format))?,
        };
    }
    if s.transform_at != 0 {
        let t = peek::<[f32; 12]>(s.transform_at)
            .ok_or_else(|| format!("the Transform3x4 at {:#x} not readable", s.transform_at))?;
        let m = t.map(f64::from);
        v = v.map(|x| apply(&m, x));
    }
    Ok((i, v))
}

/// Triangle `p` of a packed index buffer (format 53) from title memory, decoded as [`DECODE`]
/// decodes it, with the corner swap.
#[cfg(feature = "diagnostics")]
fn packed(s: &Source, p: u32) -> Result<[u32; 3], String> {
    let ib = s.indices_at;
    let unreadable = |at: u64| format!("packed indices: {at:#x} not readable");
    let [head, words] = peek::<[u32; 2]>(ib).ok_or_else(|| unreadable(ib))?;
    if p >= words {
        return Err(format!(
            "primitive {p} is past the packed buffer's {words} triangle dwords (decoded as 0 0 0, an inactive triangle)"
        ));
    }
    let blocks = head & 0x1_FFFF;
    let first = ib + 12 + 16 * u64::from(blocks);
    let tri_at = first + 4 * u64::from(p);
    let tri = peek::<u32>(tri_at).ok_or_else(|| unreadable(tri_at))?;
    let blk = tri >> 21;
    if blk >= blocks {
        return Err(format!("primitive {p}: block {blk} is past the packed buffer's {blocks} block records"));
    }
    let record_at = ib + 12 + 16 * u64::from(blk);
    let record = peek::<[u32; 2]>(record_at).ok_or_else(|| unreadable(record_at))?;
    let base = u64::from((((record[0] >> 14) & 1) << 16) | (record[1] & 0xFFFF));
    let at = first + 4 * u64::from(words);
    let mut c = [tri & 0x7F, (tri >> 7) & 0x7F, (tri >> 14) & 0x7F];
    if s.swap {
        c.swap(0, 2);
    }
    let mut i = [0u32; 3];
    for (k, corner) in c.into_iter().enumerate() {
        let a = at + 2 * (base + u64::from(corner));
        i[k] = u32::from(peek::<u16>(a).ok_or_else(|| unreadable(a))?);
    }
    Ok(i)
}

/// A vertex position of a format [`component`] takes but 16 ([`quantised`]), from its bytes: x,
/// y, z, with D3D12's third component 0 for a two-component format (a fourth is not read).
#[cfg(feature = "diagnostics")]
fn position(format: u32, b: &[u8; 12]) -> Option<[f64; 3]> {
    let u16at = |i: usize| u16::from_le_bytes([b[2 * i], b[2 * i + 1]]);
    let float = |i: usize| f64::from(f32::from_le_bytes([b[4 * i], b[4 * i + 1], b[4 * i + 2], b[4 * i + 3]]));
    let float16 = |i: usize| half(u16at(i));
    let unorm16 = |i: usize| f64::from(u16at(i)) / 65535.0;
    let snorm16 = |i: usize| (f64::from(u16at(i) as i16) / 32767.0).max(-1.0);
    let unorm8 = |i: usize| f64::from(b[i]) / 255.0;
    let snorm8 = |i: usize| (f64::from(b[i] as i8) / 127.0).max(-1.0);
    let (n, c): (usize, &dyn Fn(usize) -> f64) = match format {
        6 => (3, &float),
        10 => (3, &float16),
        34 => (2, &float16),
        13 => (3, &snorm16),
        37 => (2, &snorm16),
        11 => (3, &unorm16),
        35 => (2, &unorm16),
        28 => (3, &unorm8),
        49 => (2, &unorm8),
        31 => (3, &snorm8),
        51 => (2, &snorm8),
        24 => {
            let w = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
            return Some([0, 10, 20].map(|s| f64::from((w >> s) & 0x3FF) / 1023.0));
        }
        _ => return None,
    };
    Some(std::array::from_fn(|i| if i < n { c(i) } else { 0.0 }))
}

/// An IEEE half.
#[cfg(feature = "diagnostics")]
fn half(h: u16) -> f64 {
    let sign = if h & 0x8000 != 0 { -1.0 } else { 1.0 };
    let exponent = i32::from((h >> 10) & 0x1F);
    let mantissa = f64::from(h & 0x3FF);
    sign * match exponent {
        0 => mantissa * 2f64.powi(-24),
        31 if mantissa == 0.0 => f64::INFINITY,
        31 => f64::NAN,
        e => (1.0 + mantissa / 1024.0) * 2f64.powi(e - 15),
    }
}

/// A 3x4 row-major affine transform applied to `p`.
#[cfg(feature = "diagnostics")]
fn apply(m: &[f64; 12], p: [f64; 3]) -> [f64; 3] {
    std::array::from_fn(|r| m[4 * r] * p[0] + m[4 * r + 1] * p[1] + m[4 * r + 2] * p[2] + m[4 * r + 3])
}

/// The determinant of a 3x4 transform's 3x3 part.
#[cfg(feature = "diagnostics")]
fn det3(m: &[f64; 12]) -> f64 {
    dot([m[0], m[1], m[2]], cross([m[4], m[5], m[6]], [m[8], m[9], m[10]]))
}

#[cfg(feature = "diagnostics")]
fn sub(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

#[cfg(feature = "diagnostics")]
fn dot(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

#[cfg(feature = "diagnostics")]
fn cross(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]]
}

/// The ray `o + t d` against triangle `v` (Moller-Trumbore): t, the barycentrics of vertices
/// 1 and 2, and whether the corners run clockwise seen along the ray (D3D12's front face, in
/// its left-handed space, before the instance's flags); `None` where the ray's line passes
/// outside the triangle or along its plane.
#[cfg(feature = "diagnostics")]
fn intersect(o: [f64; 3], d: [f64; 3], v: [[f64; 3]; 3]) -> Option<(f64, f64, f64, bool)> {
    let (e1, e2) = (sub(v[1], v[0]), sub(v[2], v[0]));
    let p = cross(d, e2);
    let det = dot(e1, p);
    if det == 0.0 {
        return None;
    }
    let s = sub(o, v[0]);
    let b1 = dot(s, p) / det;
    let q = cross(s, e1);
    let b2 = dot(d, q) / det;
    if !(0.0..=1.0).contains(&b1) || b2 < 0.0 || b1 + b2 > 1.0 {
        return None;
    }
    // det = -d . (e1 x e2): positive when the corners run clockwise seen along d.
    Some((dot(e2, q) / det, b1, b2, det > 0.0))
}

// ---- the report ----

/// The positions' line of the report: the pool, the copies and arrays in
/// it, what was written, and what a replacement that reads positions counted
/// ([`POSITION_COUNTS_AT`], `delta` the counts buffer's dwords since the last report).
#[cfg(feature = "diagnostics")]
fn positions_report(frames: f64, delta: &[u32]) {
    let x: Vec<u64> = POS.iter().map(|v| v.swap(0, Ordering::Relaxed)).collect();
    let per = |i: usize| x[i] as f64 / frames;
    let mb = |b: u64| b as f64 / (1 << 20) as f64;
    let Some((size, used, most, copies, copy_bytes, triangles, arrays, array_bytes)) = ranges()
        .as_ref()
        .map(|p| (p.size, p.used, p.most, p.copies, p.copy_bytes, p.triangles, p.arrays, p.array_bytes))
    else {
        return;
    };
    let d = |i: u32| delta.get((POSITION_COUNTS_AT + i) as usize).copied().unwrap_or(0);
    let blocks: Vec<String> = ["site 1", "sites 2 and 5", "site 3", "sites 4 and 6"]
        .iter()
        .enumerate()
        .map(|(b, name)| {
            let b = 3 * b as u32;
            format!(
                "{name}: lanes {:.0}, with positions {:.0}, normals of length 0 {:.0}",
                f64::from(d(b)) / frames,
                f64::from(d(b + 1)) / frames,
                f64::from(d(b + 2)) / frames
            )
        })
        .collect();
    tracing::debug!(
        "  host ray tracing, vertex positions: pool {:.0} MB, {:.1} MB in use, at most {:.1} \
         MB; copies alive {copies} ({:.1} MB, {triangles} triangles), instance arrays alive {arrays} ({:.2} MB); per \
         frame: copies written {:.2} (in their own range again {:.2}) with {:.0} triangles, copies of a copy {:.2}, \
         copies refused (no room) {:.2}, instance arrays written {:.2}, arrays refused (no room: no host top level) \
         {:.2}, arrays made anew at another place for a top level that had one {:.2} (must be 0); instances whose bottom level has a copy {:.1}, whose bottom level has a host structure without one \
         {:.1}; read by replacements, lanes per frame: {}; at the facing test {:.0}, passing it {:.0}",
        mb(size),
        mb(used),
        mb(most),
        mb(copy_bytes),
        mb(array_bytes),
        per(X_WRITTEN),
        per(X_IN_PLACE),
        per(X_TRIANGLES),
        per(X_COPIED),
        per(X_REFUSED),
        per(X_ARRAYS),
        per(X_ARRAYS_REFUSED),
        per(X_ARRAYS_MOVED),
        per(X_WITH),
        per(X_WITHOUT),
        blocks.join("; "),
        f64::from(d(12)) / frames,
        f64::from(d(13)) / frames,
    );
}

/// Counter values at the last report: the sites' cells, instance misses.
#[cfg(feature = "diagnostics")]
static LAST: Mutex<Vec<u32>> = Mutex::new(Vec::new());

/// The title's failed allocations of structure memory at the last report.
#[cfg(feature = "diagnostics")]
static FAILURES_SEEN: AtomicU64 = AtomicU64::new(0);

/// The report's lines (diagnostics): what the hooks built, refused and bound, and the counts
/// of the sites with a candidate body.
#[cfg(feature = "diagnostics")]
pub(crate) fn report(frames: f64) {
    let c: Vec<u64> = C.iter().map(|v| v.swap(0, Ordering::Relaxed)).collect();
    let pc: Vec<Vec<u64>> = P.iter().map(|p| p.iter().map(|v| v.swap(0, Ordering::Relaxed)).collect()).collect();
    let declared = std::mem::take(&mut *DECLARED.lock().unwrap_or_else(|e| e.into_inner()));
    let per = |i: usize| c[i] as f64 / frames;
    let tier = TIER.load(Ordering::Relaxed);
    let Some(ready) = made() else {
        tracing::debug!(
            "  host ray tracing: not running (builder hooked {}, tier {}.{}); prebuilds answered by the console \
             library per frame {:.2}",
            crate::bvh::hooked(),
            tier / 10,
            tier % 10,
            per(C_PREBUILD_CONSOLE),
        );
        return;
    };
    let (alive, bytes, tops) = map().as_ref().map_or((0, 0, 0), |m| {
        (m.len(), m.values().map(|s| s.size).sum::<u64>(), m.values().filter(|s| s.top).count())
    });
    let refused: Vec<String> = Refusal::ALL
        .iter()
        .enumerate()
        .filter(|(i, _)| c[C_REFUSED + i] > 0)
        .map(|(i, r)| format!("{} {:.2}", r.name(), per(C_REFUSED + i)))
        .collect();
    // SAFETY: the counts buffer's mapping, COUNTS_DWORDS dwords; shaders add to it while it
    // is read (a count may be one behind).
    let now: Vec<u32> = unsafe {
        std::slice::from_raw_parts(ready.counts_data as *const u32, COUNTS_DWORDS as usize).to_vec()
    };
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if last.len() != now.len() {
        *last = vec![0; now.len()];
    }
    let delta: Vec<u32> = now.iter().zip(last.iter()).map(|(n, l)| n.wrapping_sub(*l)).collect();
    *last = now;
    let misses = delta[larp_shader::emit::sites::RT_COUNTS as usize];
    let leaves: Vec<u64> = LEAVES[0].iter().map(|v| v.swap(0, Ordering::Relaxed)).collect();
    let all: Vec<u64> = LEAVES[1].iter().map(|v| v.load(Ordering::Relaxed)).collect();
    let lp = |k: usize| format!("{:.1} ({})", leaves[k] as f64 / frames, all[k]);
    tracing::debug!(
        "  host ray tracing (tier {}.{}), per frame: builds {:.2}, updates {:.2}, top-level builds \
         {:.2} (the table of the bottom levels made again {:.2} times), rehydrates {:.2}, copies {:.2}, rehydrates in the range of the structure they replace {:.2}, packed index buffers decoded {:.2} (reused {:.2}), quantised \
         (format 16) geometries decoded {:.2} with {:.0} vertices; updates without a structure (full builds) {:.2}, \
         copies without a source {:.2}; refused: {}; instances naming no host structure {:.1}; structures alive \
         {alive} ({tops} top levels), {:.1} MB; the layer's scratch (rehydrates) at most {:.1} MB a call; frees {:.2} of a structure, {:.2} \
         of other memory; no buffer {:.2}, not one of our lists {:.2}; rehydrated leaves' opaque bit against \
         their geometry's flag, per frame (since the start): structures read {}, leaves {}, opaque {}, differing \
         {} of which leaf opaque and geometry not {} and geometry opaque and leaf not {}, naming no geometry {}; \
         structures not read: unreadable {}, in a buffer the card owns {}",
        tier / 10,
        tier % 10,
        per(C_BUILDS),
        per(C_UPDATES),
        per(C_TOPS),
        TABLES.swap(0, Ordering::Relaxed) as f64 / frames,
        per(C_REHYDRATES),
        per(C_COPIES),
        per(C_IN_PLACE),
        per(C_DECODED),
        per(C_DECODED_REUSED),
        per(C_POSITIONS),
        per(C_POSITION_VERTICES),
        per(C_UPDATE_WITHOUT),
        per(C_COPY_WITHOUT),
        if refused.is_empty() { "none".to_owned() } else { refused.join(", ") },
        f64::from(misses) / frames,
        bytes as f64 / (1 << 20) as f64,
        SCRATCH_MOST.load(Ordering::Relaxed) as f64 / (1 << 20) as f64,
        per(C_FREED),
        per(C_FREED_OTHER),
        per(C_NO_MEMORY),
        per(C_NO_LIST),
        lp(L_STRUCTURES),
        lp(L_LEAVES),
        lp(L_OPAQUE),
        format!(
            "{:.1} ({})",
            (leaves[L_LEAF_ONLY] + leaves[L_GEOMETRY_ONLY]) as f64 / frames,
            all[L_LEAF_ONLY] + all[L_GEOMETRY_ONLY]
        ),
        lp(L_LEAF_ONLY),
        lp(L_GEOMETRY_ONLY),
        lp(L_NO_GEOMETRY),
        lp(L_UNREADABLE),
        lp(L_TAKEN),
    );
    {
        let (leases, leased, slabs, slab_bytes, own) = slab_counts();
        let mb = |b: u64| b as f64 / (1 << 20) as f64;
        tracing::debug!(
            "  host ray tracing, prebuilt structures (rehydrated, ended with their memory): ranges held {leases} ({:.1} MB) \
             in {slabs} buffers of the layer's ({:.1} MB; of them {own} of one structure); per frame: buffers made \
             {:.2}, released {:.2}; structures ended with their memory {:.2} (of them in no such buffer {:.2}); \
             rehydrates at an address where a structure stands {:.2}; instances of top-level builds naming a \
             structure ended with its memory {:.2} (must be 0)",
            mb(leased),
            mb(slab_bytes),
            per(C_SLABS_MADE),
            per(C_SLABS_RELEASED),
            per(C_ENDED_WITH_MEMORY),
            per(C_ENDED_UNLEASED),
            per(C_REHYDRATE_OVER),
            per(C_NAMED_ENDED),
        );
    }
    {
        let t: [u64; 3] = std::array::from_fn(|i| TRANSFORM_CHECK[i].swap(0, Ordering::Relaxed));
        let check = format!(
            "checked at the list's submission: the same as at the call {:.1}, changed since the call {:.1} (must be \
             0), not readable {:.1}",
            t[T_SAME] as f64 / frames,
            t[T_CHANGED] as f64 / frames,
            t[T_UNREADABLE] as f64 / frames
        );
        tracing::debug!(
            "  host ray tracing, geometry transforms per frame: {:.1} put in the lists' upload memory as the title's \
             bytes at its build and rehydrate calls ({:.1} KB); {check}",
            per(C_TRANSFORMS),
            per(C_TRANSFORMS) * 48.0 / 1024.0,
        );
    }
    let [host_slots, empty_slots, retired, run, unready, dispatches, none_shown] = heap_counts();
    tracing::debug!(
        "  host ray tracing: structures in view-heap slots (since the start): slots showing a host top level \
         {host_slots}, the empty one {empty_slots}; made while the host side was not ready {unready}; remakes after \
         a build retired {retired}, run {run}; dispatches of programs that pick structures from the heap \
         {dispatches}, with no slot showing one {none_shown}"
    );
    {
        let mut unbuilt = std::mem::take(&mut *UNBUILT.lock().unwrap_or_else(|e| e.into_inner()));
        unbuilt.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let walks = {
            let text: Vec<String> = unbuilt.iter().map(|u| format!("{} {:.2}", u.0, u.1 as f64 / frames)).collect();
            if text.is_empty() { "none".to_owned() } else { text.join(", ") }
        };
        let mb = |i: usize| c[i] as f64 / (1 << 20) as f64;
        tracing::debug!(
            "  host ray tracing, the title's calls per frame: builds {:.2}, rehydrates {:.2}, copies {:.2}; \
             compaction copies {:.2} \
             ({:.2} MB compacted to {:.2} MB over these frames), compaction copies made as clones: source without \
             ALLOW_COMPACTION {:.2}, its compacted size not read back yet {:.2}, source kept whole (NVIDIA, Wine) \
             {:.2}; updates of a structure whose update before left another compacted size than its build's {:.2} \
             (taken to be 0); copies of another mode {:.2}; the \
             title's asks for a compacted size {:.2}, given (copied into its readback) {:.2}, not given: structure \
             without ALLOW_COMPACTION {:.2}, no post-build buffer {:.2}, destination with no copy the title reads \
             {:.2}, the rest (no host structure built) {:.2}; asks of another type {:.2}; dispatches of programs \
             that walk the console's structures, which nothing builds: {}",
            per(C_CALL_BUILDS),
            per(C_CALL_REHYDRATES),
            per(C_CALL_COPIES),
            per(C_COMPACTED),
            mb(C_COMPACTED_FROM),
            mb(C_COMPACTED_TO),
            per(C_COMPACT_UNFLAGGED),
            per(C_COMPACT_UNREAD),
            per(C_COMPACT_WHOLE),
            per(C_UPDATE_RESIZED),
            per(C_COPY_OTHER_MODE),
            per(C_POST_ASKED),
            per(C_POST_GIVEN),
            per(C_POST_UNFLAGGED),
            per(C_POST_NO_BUFFER),
            per(C_POST_NO_COPY),
            c[C_POST_ASKED]
                .saturating_sub(c[C_POST_GIVEN] + c[C_POST_UNFLAGGED] + c[C_POST_NO_BUFFER] + c[C_POST_NO_COPY])
                as f64
                / frames,
            per(C_POST_OTHER_TYPE),
            walks,
        );
    }
    {
        let zero: Vec<String> = Refusal::ALL
            .iter()
            .enumerate()
            .filter(|(i, _)| c[C_PREBUILD_ZERO + i] > 0)
            .map(|(i, r)| format!("{} {:.2}", r.name(), per(C_PREBUILD_ZERO + i)))
            .collect();
        tracing::debug!(
            "  host ray tracing, the title's prebuilds per frame: answered with the host's sizes, bottom levels \
             {:.2}, top levels {:.2}; answered 0 (the title allocates and builds nothing): {}; by the console \
             library {:.2}; with a stream description {:.2}",
            per(C_PREBUILD_BOTTOM),
            per(C_PREBUILD_TOP),
            if zero.is_empty() { "none".to_owned() } else { zero.join(", ") },
            per(C_PREBUILD_CONSOLE),
            per(C_PREBUILD_STREAM),
        );
    }
    {
        let (arena, arena_bytes, other, other_bytes) = block_counts();
        let mb = |b: u64| b as f64 / (1 << 20) as f64;
        let failed = crate::bvh::alloc_failures();
        let failed_delta = failed.map(|n| n.saturating_sub(FAILURES_SEEN.swap(n, Ordering::Relaxed)));
        tracing::debug!(
            "  host ray tracing, the title's structure memory (host buffers named by their card address): blocks \
             alive, the arena's {arena} ({:.1} MB), the others' (top levels, cube, quad) {other} ({:.1} MB); per \
             frame: blocks made {:.2}, released {:.2}, made by the title's function for want of a buffer {:.2}; \
             builds and copies refused: the host's size larger than the range the title gave {:.2} (must be 0), at an \
             address in no range the title handed out {:.2}; frees of an address neither a range of the arena nor \
             a block {:.2}; structure buffers kept aside for meeting streamed memory's range {:.2}, met it when it \
             was reserved {} (must be 0); the title's failed allocations {}; builds refused for their scratch in \
             the title's buffer: none named {:.2}, not memory the card owns {:.2}, smaller than the host's need \
             {:.2}, a host address not on 256 bytes {:.2} (all must be 0)",
            mb(arena_bytes),
            mb(other_bytes),
            per(C_BLOCKS_MADE),
            per(C_BLOCKS_RELEASED),
            per(C_BLOCKS_TITLE),
            per(C_LARGER),
            per(C_UNPLACED),
            per(C_FREED_NEITHER),
            per(C_ASIDE),
            MET_AT_OPEN.load(Ordering::Relaxed),
            match (failed, failed_delta) {
                (Some(n), Some(d)) => format!("{:.2} per frame ({n} since the start)", d as f64 / frames),
                _ => "not known for this build".to_owned(),
            },
            per(C_SCRATCH_NONE),
            per(C_SCRATCH_NOT_OWNED),
            per(C_SCRATCH_SHORT),
            per(C_SCRATCH_UNALIGNED),
        );
    }
    for (class, what) in [(Class::Positions, "the positions' pool"), (Class::Structures, "blocks of the title's structure memory")] {
        let n = crate::sparse::counts(class);
        let mb = |b: u64| b as f64 / (1 << 20) as f64;
        tracing::debug!(
            "  host ray tracing, {what} as reserved buffers mapped where they are used (tiled resources tier {}): \
             reserved buffers alive {} ({:.1} MB reserved, {:.1} MB with memory, {} chunks mapped); per frame: \
             chunks mapped {:.2}, unmapped {:.2}; since the start: spans refused for want of heap memory {} (must \
             be 0), buffers made whole in place of reserved ones {}",
            n.tier,
            n.buffers,
            mb(n.reserved),
            mb(n.held),
            n.mapped,
            n.maps as f64 / frames,
            n.unmaps as f64 / frames,
            n.refused,
            n.whole,
        );
    }
    positions_report(frames, &delta);
    {
        let mut m = MISMATCHED.lock().unwrap_or_else(|e| e.into_inner());
        let said = m.1;
        if m.0.len() > said {
            tracing::debug!(
                "  host ray tracing, rehydrated structures whose leaves' opaque bit differs from their geometry's \
                 flag (the first {MISMATCHED_KEPT}):\n{}",
                m.0[said..].join("\n")
            );
            m.1 = m.0.len();
        }
    }
    // Per program: its bindings, then each site's agreement.
    let mut programs = Vec::new();
    let mut examples: Vec<String> = Vec::new();
    for (k, n) in pc.iter().enumerate() {
        let Some(hash) = larp_shader::emit::sites::program_hash(k) else { break };
        let mut sites = Vec::new();
        for s in 0..larp_shader::emit::sites::sites_listed() {
            let Some((h, site, of, entry)) = larp_shader::emit::sites::counter_site(s) else { break };
            if h != hash {
                continue;
            }
            // Numbered from 1, as the design numbers them, with the entry offset.
            let label = format!("site {} of {of} (E {entry:#x})", site + 1);
            let cell = |i: usize| delta.get(4 * s + i).copied().unwrap_or(0);
            // (a site without a candidate body counts nothing)
            if !larp_shader::emit::sites::has_body(s) {
                continue;
            }
            // The structure slot the site's view is bound at (`structure` keys by it).
            let view = larp_shader::emit::sites::view_slot(s as u32).unwrap_or(0) as usize;
            // (lanes traced, candidates, commits, committed hits)
            let lanes = cell(0);
            if lanes == 0 {
                continue;
            }
            let per = |i: usize| f64::from(cell(i)) / f64::from(lanes);
            sites.push(format!(
                "{label} (candidate body): {lanes} lanes traced, {} candidates ({:.2} per lane), {} commits ({:.2} per lane), committed hits {:.2}%",
                cell(1),
                per(1),
                cell(2),
                per(2),
                100.0 * per(3)
            ));
            examples.extend(samples(ready.counts_data as *mut u32, k, hash, s, view, &label));
        }
        if n.iter().all(|&v| v == 0) && sites.is_empty() {
            continue;
        }
        let per = |i: usize| n[i] as f64 / frames;
        programs.push(format!(
            "{hash:016x}: structure views bound to a host top level {:.2}, to the empty one {:.2}, dispatches \
             dropped before the host side was ready {:.2}, bound with its walks {:.2}; sites with a candidate \
             body (lanes over these frames): {}",
            per(P_BOUND_HOST),
            per(P_BOUND_EMPTY),
            per(P_DROPPED),
            per(P_WALKS_BOUND),
            if sites.is_empty() { "none".to_owned() } else { sites.join("; ") }
        ));
    }
    for (hash, n) in &declared {
        let per = |i: usize| n[i] as f64 / frames;
        programs.push(format!(
            "{hash}: (a replacement with declared structure views) structure views bound to a host top level \
             {:.2}, to the empty one {:.2}, dispatches dropped before the host side was ready {:.2}",
            per(P_BOUND_HOST),
            per(P_BOUND_EMPTY),
            per(P_DROPPED),
        ));
    }
    tracing::debug!(
        "  host ray tracing, query programs per frame: {}",
        if programs.is_empty() { "none".to_owned() } else { programs.join(" | ") }
    );
    if !examples.is_empty() {
        tracing::debug!("  host ray tracing, committed hits' samples (lanes since the last report):\n{}", examples.join("\n"));
    }
}

/// [`DECODE`] and [`POSITIONS`] on the host GPU: packed indices out of the buffer's bytes or the
/// geometry's vertices give triangles of 0 0 0; positions that are not finite, three NaNs. (After
/// the GitHub larp project's PR #2004.)
#[cfg(test)]
mod decode_tests {
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;

    use super::{DECODE, DECODE_ROOT, POSITIONS, POSITIONS_ROOT, Pass, pass};

    /// Runs `p` once (one group) on `device` with `input` at t0 and `constants`; the first
    /// `out_len` bytes of u0, which starts as 0xEE bytes.
    fn run(device: &ID3D12Device, p: &Pass, input: &[u8], constants: &[u32], out_len: usize) -> Vec<u8> {
        let buffer = |heap: D3D12_HEAP_TYPE, size: u64, flags: D3D12_RESOURCE_FLAGS, state: D3D12_RESOURCE_STATES| {
            let props = D3D12_HEAP_PROPERTIES { Type: heap, ..Default::default() };
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Width: size,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                Flags: flags,
                ..Default::default()
            };
            let mut r: Option<ID3D12Resource> = None;
            // SAFETY: valid descriptions and out pointer.
            unsafe { device.CreateCommittedResource(&props, D3D12_HEAP_FLAG_NONE, &desc, state, None, &mut r) }
                .expect("CreateCommittedResource");
            r.expect("a buffer")
        };
        let (in_size, out_size) = (input.len().max(256) as u64, out_len.max(256) as u64);
        let upload = buffer(D3D12_HEAP_TYPE_UPLOAD, in_size, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_GENERIC_READ);
        let poison = buffer(D3D12_HEAP_TYPE_UPLOAD, out_size, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_GENERIC_READ);
        let output = buffer(
            D3D12_HEAP_TYPE_DEFAULT,
            out_size,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_COPY_DEST,
        );
        let back = buffer(D3D12_HEAP_TYPE_READBACK, out_size, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST);
        // SAFETY: D3D12 calls on live objects; the mappings are of buffers of those sizes; the
        // list's execution is waited for before the readback is read.
        unsafe {
            let mut at = std::ptr::null_mut();
            upload.Map(0, None, Some(&mut at)).expect("map");
            std::ptr::write_bytes(at.cast::<u8>(), 0, in_size as usize);
            std::ptr::copy_nonoverlapping(input.as_ptr(), at.cast::<u8>(), input.len());
            upload.Unmap(0, None);
            poison.Map(0, None, Some(&mut at)).expect("map");
            std::ptr::write_bytes(at.cast::<u8>(), 0xEE, out_size as usize);
            poison.Unmap(0, None);
            let queue: ID3D12CommandQueue = device
                .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() })
                .expect("a queue");
            let alloc: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).expect("an allocator");
            let list: ID3D12GraphicsCommandList =
                device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, Some(&p.pso)).expect("a list");
            list.CopyBufferRegion(&output, 0, &poison, 0, out_size);
            list.ResourceBarrier(&[crate::host::transition(
                &output,
                D3D12_RESOURCE_STATE_COPY_DEST,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            )]);
            list.SetComputeRootSignature(&p.root);
            list.SetComputeRoot32BitConstants(0, constants.len() as u32, constants.as_ptr().cast(), 0);
            list.SetComputeRootShaderResourceView(1, upload.GetGPUVirtualAddress());
            list.SetComputeRootUnorderedAccessView(2, output.GetGPUVirtualAddress());
            list.Dispatch(1, 1, 1);
            list.ResourceBarrier(&[crate::host::transition(
                &output,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            )]);
            list.CopyBufferRegion(&back, 0, &output, 0, out_size);
            list.Close().expect("the list closes");
            queue.ExecuteCommandLists(&[Some(windows::core::Interface::cast(&list).expect("a command list"))]);
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).expect("a fence");
            queue.Signal(&fence, 1).expect("a signal");
            let start = std::time::Instant::now();
            while fence.GetCompletedValue() < 1 {
                assert!(device.GetDeviceRemovedReason().is_ok(), "device removed");
                assert!(start.elapsed().as_secs() <= 60, "the dispatch did not complete");
                std::thread::yield_now();
            }
            back.Map(0, None, Some(&mut at)).expect("map");
            let out = std::slice::from_raw_parts(at.cast::<u8>(), out_len).to_vec();
            back.Unmap(0, None);
            out
        }
    }

    /// A packed index buffer after `bias` bytes: the header, one block record with base `base`,
    /// the triangle dwords `triangles`, the 16-bit `indices`; then 64 indices of 1 to 64 past
    /// its bytes, which a read past them would decode. With its bytes (from `bias`).
    fn packed(bias: usize, blocks: u32, words: u32, base: u32, triangles: &[u32], indices: &[u16]) -> (Vec<u8>, u32) {
        let mut b = vec![0u8; bias];
        for d in [blocks, words, 0, ((base >> 16) & 1) << 14, base & 0xFFFF, 0, 0] {
            b.extend_from_slice(&d.to_le_bytes());
        }
        triangles.iter().for_each(|t| b.extend_from_slice(&t.to_le_bytes()));
        indices.iter().for_each(|i| b.extend_from_slice(&i.to_le_bytes()));
        while b.len() % 4 != 0 {
            b.push(0);
        }
        let bytes = (b.len() - bias) as u32;
        (1u16..=64).for_each(|s| b.extend_from_slice(&s.to_le_bytes()));
        (b, bytes)
    }

    /// A triangle dword: block, corners.
    fn tri(block: u32, c0: u32, c1: u32, c2: u32) -> u32 {
        (block << 21) | (c2 << 14) | (c1 << 7) | c0
    }

    #[test]
    #[ignore = "requires a D3D12 device and a native d3dcompiler_47.dll"]
    fn decode_and_positions_keep_to_their_inputs_on_the_gpu() {
        let host = larp_shader::emit::host::Host::new().expect("a D3D12 device");
        let device = &host.device;
        let decode = pass(device, "test decode", DECODE, &DECODE_ROOT).expect("the DECODE pipeline");
        let positions = pass(device, "test positions", POSITIONS, &POSITIONS_ROOT).expect("the POSITIONS pipeline");
        // Two triangles: [triangles, swap, bias, bytes, vertices].
        let decoded = |input: &[u8], constants: [u32; 5]| -> Vec<u16> {
            run(device, &decode, input, &constants, 12).chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect()
        };
        let two = [tri(0, 0, 1, 2), tri(0, 1, 2, 3)];
        let (good, bytes) = packed(4, 1, 2, 0, &two, &[10, 20, 30, 40]);
        assert_eq!(decoded(&good, [2, 0, 4, bytes, 50]), [10, 20, 30, 20, 30, 40]);
        assert_eq!(decoded(&good, [2, 1, 4, bytes, 50]), [30, 20, 10, 40, 30, 20], "swapped");
        let (b, n) = packed(0, 1000, 2, 0, &two, &[10, 20, 30, 40]);
        assert_eq!(decoded(&b, [2, 0, 0, n, 50]), [0; 6], "block records past the bytes");
        let (b, n) = packed(0, 1, u32::MAX, 0, &two, &[10, 20, 30, 40]);
        assert_eq!(decoded(&b, [2, 0, 0, n, 50]), [0; 6], "triangle dwords past 2^32");
        let (b, n) = packed(0, 1, 64, 0, &two, &[10, 20, 30, 40]);
        assert_eq!(decoded(&b, [2, 0, 0, n, 50]), [0; 6], "triangle dwords past the bytes");
        let (b, n) = packed(0, 1, 2, 16, &two, &[10, 20, 30, 40]);
        assert_eq!(decoded(&b, [2, 0, 0, n, 50]), [0; 6], "a block base past the bytes");
        let (b, n) = packed(0, 1, 2, 0, &[tri(0, 0, 1, 2), tri(0, 1, 2, 4)], &[10, 20, 30, 40]);
        assert_eq!(decoded(&b, [2, 0, 0, n, 50]), [10, 20, 30, 0, 0, 0], "one corner past the bytes");
        let (b, n) = packed(0, 1, 2, 0, &[tri(1, 0, 1, 2), tri(0, 1, 2, 3)], &[10, 20, 30, 40]);
        assert_eq!(decoded(&b, [2, 0, 0, n, 50]), [0, 0, 0, 20, 30, 40], "a block past the records");
        assert_eq!(decoded(&good, [2, 0, 4, bytes, 35]), [10, 20, 30, 0, 0, 0], "an index past the vertices");
        assert_eq!(decoded(&good, [2, 0, 4, bytes, 0]), [0; 6], "no vertices");
        assert_eq!(decoded(&good, [2, 0, 4, 8, 50]), [0; 6], "less than a header");

        // One vertex (1, 1, 1) after a header of `offset`, mode 2 (x y z) and `scale`.
        let position = |offset: [f32; 3], scale: [f32; 3]| -> [u32; 3] {
            let mut b = Vec::new();
            offset.iter().for_each(|f| b.extend_from_slice(&f.to_le_bytes()));
            b.extend_from_slice(&2u32.to_le_bytes());
            scale.iter().for_each(|f| b.extend_from_slice(&f.to_le_bytes()));
            b.extend_from_slice(&0u32.to_le_bytes());
            b.extend_from_slice(&((1u32 << 8) | 1).to_le_bytes());
            b.extend_from_slice(&(1u32 << 16).to_le_bytes());
            let out = run(device, &positions, &b, &[1, 8, 0, 0], 12);
            std::array::from_fn(|i| u32::from_le_bytes(out[4 * i..4 * i + 4].try_into().unwrap()))
        };
        assert_eq!(position([1.0, 2.0, 3.0], [0.5; 3]), [1.5f32, 2.5, 3.5].map(f32::to_bits));
        assert_eq!(position([0.0, 0.0, -2.0e10], [1.0; 3]), [1.0f32, 1.0, -2.0e10 + 1.0].map(f32::to_bits), "far but finite");
        for (offset, scale) in [
            ([f32::NAN, 0.0, 0.0], [1.0; 3]),
            ([0.0, f32::INFINITY, 0.0], [1.0; 3]),
            ([0.0, 0.0, f32::NEG_INFINITY], [1.0; 3]),
            ([0.0, f32::MAX, 0.0], [1.0, f32::MAX, 1.0]),
        ] {
            assert_eq!(position(offset, scale), [0x7FC0_0000; 3], "offset {offset:?}, scale {scale:?}");
        }
    }
}

#[cfg(test)]
mod live_parts_tests {
    use super::live_parts;

    #[test]
    fn live_parts_keeps_entry_arrays_aligned_and_filters_optional_holds() {
        let buffers = [1u8, 2, 3, 4];
        let leases = [10u8];
        let spans = [20u8];
        let ranges = [30u8, 40];
        let items = [
            (
                true,
                0x01,
                0x101,
                99,
                &buffers[0],
                Some(&leases[0]),
                Some(&spans[0]),
                Some(&ranges[0]),
            ),
            (false, 0x10, 0x110, 1, &buffers[1], None, None, None),
            (
                false,
                0x20,
                0x220,
                2,
                &buffers[2],
                Some(&leases[0]),
                None,
                Some(&ranges[0]),
            ),
            (
                false,
                0x30,
                0x330,
                3,
                &buffers[3],
                None,
                Some(&spans[0]),
                Some(&ranges[1]),
            ),
        ];
        let (table, offsets, buffers, leases, spans, ranges) = live_parts(items, 3, |&b| usize::from(b));
        assert_eq!(table, [0x10, 0x110, 0x20, 0x220, 0x30, 0x330]);
        assert_eq!(offsets, [1, 2, 3]);
        assert_eq!(buffers, [2, 3, 4]);
        assert_eq!(leases, [10]);
        assert_eq!(spans, [20]);
        assert_eq!(ranges, [30, 40]);
    }

    #[test]
    fn live_parts_deduplicates_shared_buffers_before_cloning() {
        use std::cell::Cell;

        struct CountedBuf<'a> {
            id: usize,
            clones: &'a Cell<usize>,
        }
        impl Clone for CountedBuf<'_> {
            fn clone(&self) -> Self {
                self.clones.set(self.clones.get() + 1);
                Self { id: self.id, clones: self.clones }
            }
        }

        let clones = Cell::new(0);
        let slab_a = CountedBuf { id: 0xA000, clones: &clones };
        let slab_b = CountedBuf { id: 0xB000, clones: &clones };
        let top_buf = CountedBuf { id: 0xC000, clones: &clones };
        let items = [
            (true, 0x01, 0x101, 0, &top_buf, None::<&u8>, None::<&u8>, None::<&u8>),
            (false, 0x10, 0x110, 1, &slab_a, None, None, None),
            (false, 0x20, 0x220, 2, &slab_a, None, None, None),
            (false, 0x30, 0x330, 3, &slab_b, None, None, None),
            (false, 0x40, 0x440, 4, &slab_a, None, None, None),
            (false, 0x50, 0x550, 5, &slab_b, None, None, None),
        ];
        let (table, offsets, buffers, _, _, _) = live_parts(items, 5, |b| b.id);
        assert_eq!(table.len(), 10);
        assert_eq!(offsets, [1, 2, 3, 4, 5]);
        assert_eq!(buffers.iter().map(|b| b.id).collect::<Vec<_>>(), [0xA000, 0xB000]);
        assert_eq!(clones.get(), 2, "each unique slab buffer must be cloned exactly once");
    }

    #[test]
    fn stale_cleanup_cannot_remove_a_replacement_at_the_same_handle_and_address() {
        let mut slots = super::Slots::default();
        slots.replace(1, 42, None);
        let before = slots.serial;
        let epoch = || super::HEAP_SLOTS_GEN.load(std::sync::atomic::Ordering::Acquire);
        let first = epoch();
        slots.replace(1, 42, None);
        assert_ne!(first, epoch());
        slots.remove(1, Some(before));
        assert!(slots.by_handle.contains_key(&1));
        let replaced = epoch();
        assert!(slots.remove(1, Some(slots.serial)).is_none());
        assert_ne!(replaced, epoch());
        assert!(slots.by_handle.is_empty());
    }

    #[test]
    fn classify_heap_slots_detects_stale_unmade_and_slotfree_holds() {
        let key = |handle| super::SlotKey { handle, serial: 1 };
        let entries = [
            // Steady-state matching slot.
            (key(0x100), 0xA000, false),
            // Title overwrote descriptor memory to another view (not held by slotfree).
            (key(0x120), 0xA000, false),
            // Freed slot still held back by slotfree: must stay coupled (not stale).
            (key(0x140), 0xB000, false),
            // Unmade slot still naming its top level: needs initial remake.
            (key(0x160), 0xC000, true),
            // Unmade slot overwritten by title before remake: stale only (not double-remade).
            (key(0x180), 0xD000, true),
        ];
        let mut waiting = true;
        let view_at = |h| match h {
            0x100 => Some(0xA000),
            0x120 => Some(0x9999),
            0x140 => None,
            0x160 => Some(0xC000),
            0x180 => None,
            _ => None,
        };
        let (stale, unmade) = super::classify_heap_slots(&entries, |h| h == 0x140 && waiting, view_at);
        assert_eq!(stale, [key(0x120), key(0x180)]);
        assert_eq!(unmade, [0x160]);

        // Once `slotfree::send()` releases 0x140, the next validation detects it as stale.
        waiting = false;
        let (stale, unmade) = super::classify_heap_slots(&entries, |h| h == 0x140 && waiting, view_at);
        assert_eq!(stale, [key(0x120), key(0x140), key(0x180)]);
        assert_eq!(unmade, [0x160]);
    }

    #[test]
    fn header_and_geometry_byte_parsers_match_d3d12_layout() {
        use super::{Refusal, describe_from_bytes, header_from_bytes};

        let mut hdr = [0u8; 24];
        hdr[0..4].copy_from_slice(&1u32.to_le_bytes()); // bottom-level
        hdr[4..8].copy_from_slice(&0xFFu32.to_le_bytes()); // masked to 0x3F, drops conflicting FAST_BUILD (0x08) -> 0x37
        hdr[8..12].copy_from_slice(&3u32.to_le_bytes()); // count
        hdr[12..16].copy_from_slice(&0u32.to_le_bytes()); // array layout
        hdr[16..24].copy_from_slice(&0x1234_5678u64.to_le_bytes());
        let parsed = header_from_bytes(&hdr).expect("valid bottom-level header");
        assert!(!parsed.top);
        assert_eq!(parsed.flags, 0x37);
        assert_eq!(parsed.count, 3);
        assert_eq!(parsed.descs, 0x1234_5678);

        // Non-array layout refused when count > 0, accepted when count == 0.
        hdr[12..16].copy_from_slice(&1u32.to_le_bytes());
        assert!(matches!(header_from_bytes(&hdr), Err(Refusal::Layout)));
        hdr[8..12].copy_from_slice(&0u32.to_le_bytes());
        assert!(header_from_bytes(&hdr).is_ok());

        // Valid triangle geometry with stride + swap bit 15.
        let mut geom = [0u8; 56];
        geom[0..4].copy_from_slice(&0u32.to_le_bytes()); // triangles
        geom[4..8].copy_from_slice(&1u32.to_le_bytes()); // opaque flag
        geom[8..16].copy_from_slice(&0x1000u64.to_le_bytes()); // transform
        geom[16..20].copy_from_slice(&57u32.to_le_bytes()); // R16_UINT
        geom[20..24].copy_from_slice(&6u32.to_le_bytes()); // R32G32B32_FLOAT
        geom[24..28].copy_from_slice(&9u32.to_le_bytes()); // indices
        geom[28..32].copy_from_slice(&3u32.to_le_bytes()); // vertices
        geom[32..40].copy_from_slice(&0x2000u64.to_le_bytes()); // ib
        geom[40..48].copy_from_slice(&0x3000u64.to_le_bytes()); // vb
        geom[48..56].copy_from_slice(&(12u64 | 0x8000).to_le_bytes()); // stride=12, swap=true
        let d = describe_from_bytes(&geom, 0xDEAD_BEEF).expect("valid triangle geometry");
        assert_eq!(d.transform, 0x1000);
        assert_eq!(d.indices, 9);
        assert_eq!(d.vertices, 3);
        assert_eq!(d.ib, 0x2000);
        assert_eq!(d.vb, 0x3000);
        assert_eq!(d.stride, 12);
        assert!(d.swap);
        // SAFETY: triangle geometry description.
        let tri = unsafe { d.desc.Anonymous.Triangles };
        assert_eq!(tri.Transform3x4, 0xDEAD_BEEF);
        assert_eq!(tri.IndexBuffer, 0xDEAD_BEEF);
        assert_eq!(tri.VertexBuffer.StartAddress, 0xDEAD_BEEF);

        // Procedural geometry refused.
        geom[0..4].copy_from_slice(&1u32.to_le_bytes());
        assert!(matches!(describe_from_bytes(&geom, 0), Err(Refusal::Procedural)));
    }
}

#[cfg(test)]
mod kept_whole_tests {
    use super::kept_whole;

    #[test]
    fn copies_need_disjoint_ranges() {
        use super::copy_overlaps;
        assert!(copy_overlaps(100, 1, 100, 2));
        assert!(copy_overlaps(100, 20, 119, 30));
        assert!(copy_overlaps(119, 20, 100, 30));
        assert!(!copy_overlaps(100, 20, 120, 30));
        assert!(!copy_overlaps(130, 20, 100, 30));
        assert!(copy_overlaps(u64::MAX - 2, 2, u64::MAX - 1, 1));
    }

    #[test]
    fn on_nvidia_under_wine_a_structure_that_takes_updates_is_kept_whole() {
        assert!(kept_whole(true, true, true));
    }

    #[test]
    fn the_copy_barrier_is_on_only_for_nvidia_under_wine_unless_switched_off() {
        use super::copy_barrier;
        assert!(copy_barrier(true, || false));
        assert!(!copy_barrier(true, || true));
        assert!(!copy_barrier(false, || false));
        // (the switch is not read off NVIDIA under Wine)
        assert!(!copy_barrier(false, || panic!("asked")));
    }

    #[test]
    fn rt_copy_after_splits_before_positions_copy_only_on_wine_with_copy_barrier() {
        use super::split_copy_after_rtas;
        // NVIDIA under Wine with positions copy and copy barrier active: split Wait::RtCopyAfter before dispatch.
        assert!(split_copy_after_rtas(true, true, true));
        // Native Windows, no positions copy, or LARP_RT_COPY_BARRIER=0 / non-NVIDIA: keep Wait::RtCopyAfter after post_barriers (or off).
        assert!(!split_copy_after_rtas(false, true, true));
        assert!(!split_copy_after_rtas(true, false, true));
        assert!(!split_copy_after_rtas(true, true, false));
        assert!(!split_copy_after_rtas(false, false, false));
    }

    #[test]
    fn static_structures_native_windows_and_other_vendors_keep_compaction() {
        assert!(!kept_whole(false, true, true));
        assert!(!kept_whole(true, false, true));
        assert!(!kept_whole(true, true, false));
        assert!(!kept_whole(false, false, false));
    }

    #[test]
    fn decoded_keys_match_requires_exact_geometry_and_source_parity() {
        use super::{DecodedKey, decoded_keys_match};
        let k0 = DecodedKey { geometry: 0, source_gpu: 0x1000, bias: 0, triangles: 64, swap: false, bytes: 192, vertices: 120 };
        let k1 = DecodedKey { geometry: 2, source_gpu: 0x2000, bias: 4, triangles: 32, swap: true, bytes: 96, vertices: 80 };
        let stored = vec![(k0, 0xA000), (k1, 0xA200)];
        assert!(decoded_keys_match(&stored, &[k0, k1]));
        assert!(!decoded_keys_match(&stored, &[k0]));
        assert!(!decoded_keys_match(&stored, &[k1, k0]));
        assert!(!decoded_keys_match(&stored, &[DecodedKey { source_gpu: 0x1004, ..k0 }, k1]));
        assert!(!decoded_keys_match(&stored, &[DecodedKey { triangles: 65, ..k0 }, k1]));
        assert!(!decoded_keys_match(&stored, &[DecodedKey { swap: true, ..k0 }, k1]));
        assert!(!decoded_keys_match(&stored, &[DecodedKey { vertices: 121, ..k0 }, k1]));
    }

    #[test]
    fn decoded_slice_bytes_reserves_nonzero_aligned_slice_for_empty_geometry() {
        use super::decoded_slice_bytes;
        assert_eq!(decoded_slice_bytes(0), 256);
        assert_eq!(decoded_slice_bytes(1), 256);
        assert_eq!(decoded_slice_bytes(100), 768);
        assert_eq!(decoded_slice_bytes(100) % 256, 0);
    }

    #[test]
    fn post_build_slot_skipped_for_whole_structures_without_title_post_asks() {
        use super::needs_post_slot;
        assert!(!needs_post_slot(false, true, false));
        assert!(!needs_post_slot(false, false, false));
        assert!(needs_post_slot(true, false, false));
        assert!(!needs_post_slot(true, false, true));
        assert!(needs_post_slot(true, true, true));
    }

    #[test]
    fn bvh_legality_flags_alignment_triangles_and_prebuild_clamp() {
        use super::{
            ALLOW_COMPACTION, ALLOW_UPDATE, PERFORM_UPDATE, PREFER_FAST_BUILD, PREFER_FAST_TRACE,
            clamp_prebuild_sizes, describe_from_bytes, is_as_aligned, sanitize_build_flags,
            update_source_addr,
        };

        // Mutually exclusive PREFER_FAST_TRACE | PREFER_FAST_BUILD resolves to PREFER_FAST_TRACE.
        assert_eq!(sanitize_build_flags(PREFER_FAST_TRACE | PREFER_FAST_BUILD), PREFER_FAST_TRACE);
        assert_eq!(sanitize_build_flags(PREFER_FAST_BUILD), PREFER_FAST_BUILD);
        assert_eq!(sanitize_build_flags(ALLOW_UPDATE | ALLOW_COMPACTION | PERFORM_UPDATE), 0x23);

        // 256-byte AS alignment check and out-of-place source resolution.
        assert!(is_as_aligned(0));
        assert!(is_as_aligned(0x1000));
        assert!(!is_as_aligned(0x1004));
        assert!(!is_as_aligned(0x1080));
        assert_eq!(update_source_addr(0x2000, 0), 0x2000);
        assert_eq!(update_source_addr(0x2000, 0x3000), 0x3000);

        // IndexFormat == UNKNOWN forces IndexCount = 0 and rounds VertexCount down to multiple of 3.
        let mut geom = [0u8; 56];
        geom[20..24].copy_from_slice(&6u32.to_le_bytes()); // R32G32B32_FLOAT
        geom[24..28].copy_from_slice(&11u32.to_le_bytes()); // stale non-zero IndexCount
        geom[28..32].copy_from_slice(&8u32.to_le_bytes()); // non-multiple-of-3 VertexCount
        geom[48..56].copy_from_slice(&12u64.to_le_bytes()); // stride
        let d = describe_from_bytes(&geom, 0xDEAD_BEEF).expect("non-indexed triangles");
        // SAFETY: triangle geometry description.
        let tri = unsafe { d.desc.Anonymous.Triangles };
        assert_eq!(tri.IndexCount, 0);
        assert_eq!(tri.IndexBuffer, 0);
        assert_eq!(tri.VertexCount, 6);
        assert_eq!(tri.VertexBuffer.StartAddress, 0xDEAD_BEEF);

        // Non-indexed with < 3 vertices rounds down to 0 and clears VertexBuffer.
        geom[28..32].copy_from_slice(&2u32.to_le_bytes());
        let d_empty = describe_from_bytes(&geom, 0xDEAD_BEEF).expect("sub-triangle non-indexed");
        // SAFETY: triangle geometry description.
        let tri_empty = unsafe { d_empty.desc.Anonymous.Triangles };
        assert_eq!(tri_empty.VertexCount, 0);
        assert_eq!(tri_empty.VertexBuffer.StartAddress, 0);

        // Indexed R16_UINT rounds IndexCount down to a multiple of 3 without touching VertexCount.
        geom[16..20].copy_from_slice(&57u32.to_le_bytes());
        geom[24..28].copy_from_slice(&11u32.to_le_bytes());
        geom[28..32].copy_from_slice(&5u32.to_le_bytes());
        let d_idx = describe_from_bytes(&geom, 0xDEAD_BEEF).expect("indexed triangles");
        // SAFETY: triangle geometry description.
        let tri_idx = unsafe { d_idx.desc.Anonymous.Triangles };
        assert_eq!(tri_idx.IndexCount, 9);
        assert_eq!(tri_idx.VertexCount, 5);
        assert_eq!(d_idx.indices, 9);

        // Prebuild scratch clamping: both Scratch and UpdateScratch clamp to >= 256 when buildable.
        assert_eq!(clamp_prebuild_sizes([0, 0, 0], true), [0, 0, 0]);
        assert_eq!(clamp_prebuild_sizes([512, 0, 0], true), [512, 256, 256]);
        assert_eq!(clamp_prebuild_sizes([512, 64, 128], false), [512, 256, 256]);
        assert_eq!(clamp_prebuild_sizes([512, 64, 0], false), [512, 256, 0]);
        assert_eq!(clamp_prebuild_sizes([512, 1024, 512], true), [512, 1024, 512]);
    }

    #[test]
    fn update_sig_and_level_partition_enforce_dxr_update_and_ordering_rules() {
        use super::{
            ALLOW_COMPACTION, ALLOW_UPDATE, GeometrySig, PERFORM_UPDATE, UpdateSig, can_update,
            partition_by_level,
        };

        let g0 = GeometrySig {
            kind: 0,
            flags: 1,
            index_format: 57,
            vertex_format: 6,
            index_count: 9,
            vertex_count: 6,
            has_transform: false,
        };
        let base_sig = UpdateSig {
            top: false,
            immutable_flags: ALLOW_UPDATE | ALLOW_COMPACTION,
            count: 1,
            geometries: vec![g0],
        };
        let upd_flags = ALLOW_UPDATE | ALLOW_COMPACTION | PERFORM_UPDATE;

        // Exact match with ALLOW_UPDATE + PERFORM_UPDATE is legal.
        assert!(can_update(upd_flags, &base_sig, true, &base_sig));
        // Missing ALLOW_UPDATE in incoming flags is refused even when source is updatable.
        assert!(!can_update(PERFORM_UPDATE | ALLOW_COMPACTION, &base_sig, true, &base_sig));
        // Non-updatable source is refused.
        assert!(!can_update(upd_flags, &base_sig, false, &base_sig));
        // Geometry mutation (transform presence, index/vertex count, format, flags) is refused.
        let mut diff_tf = base_sig.clone();
        diff_tf.geometries[0].has_transform = true;
        assert!(!can_update(upd_flags, &diff_tf, true, &base_sig));
        let mut diff_cnt = base_sig.clone();
        diff_cnt.geometries[0].index_count = 12;
        assert!(!can_update(upd_flags, &diff_cnt, true, &base_sig));
        let mut diff_flags = base_sig.clone();
        diff_flags.immutable_flags = ALLOW_UPDATE;
        assert!(!can_update(ALLOW_UPDATE | PERFORM_UPDATE, &diff_flags, true, &base_sig));
        // Level mismatch (TLAS vs BLAS) is refused.
        let tlas_sig = UpdateSig { top: true, immutable_flags: ALLOW_UPDATE, count: 4, geometries: Vec::new() };
        assert!(!can_update(ALLOW_UPDATE | PERFORM_UPDATE, &tlas_sig, true, &base_sig));

        // Stable mixed-batch partition places all BLAS before all TLAS while preserving intra-level order.
        let batch = vec![(true, 10), (false, 1), (true, 20), (false, 2), (false, 3)];
        let (bottom, top) = partition_by_level(batch, |&(is_top, _)| is_top);
        assert_eq!(bottom, vec![(false, 1), (false, 2), (false, 3)]);
        assert_eq!(top, vec![(true, 10), (true, 20)]);
    }

    #[test]
    fn a_build_never_writes_past_the_range_the_title_gave_it() {
        use super::{build_room, build_writes};

        const KIB4: u64 = 4096;
        const KIB8: u64 = 8192;
        const COMPACTED: u64 = 42_112;
        const REBUILD: u64 = 64_896;

        // No span, 4 KiB range, 4 KiB standing structure, 8 KiB full build: update fits exactly.
        assert!(build_writes(true, Some(KIB4), KIB8) <= build_room(None, Some(KIB4)));
        // Downgraded to a full build (8 KiB into 4 KiB range): refused even with no span.
        assert!(build_writes(false, Some(KIB4), KIB8) > build_room(None, Some(KIB4)));
        // A smaller span wins over the title's range.
        assert_eq!(build_room(Some(2048), Some(KIB4)), 2048);
        assert!(build_writes(true, Some(KIB4), KIB8) > build_room(Some(2048), Some(KIB4)));
        // No block and no span (a rehydrate): not limited by this check.
        assert_eq!(build_room(None, None), u64::MAX);
        assert!(build_writes(false, Some(KIB4), KIB8) <= build_room(None, None));
        // Reported NVIDIA/Wine case: 64,896-byte full rebuild into 42,112-byte compacted range
        // refused with no span (`LARP_WINE_NO_SPARSE`) and with a larger 65,536-byte span.
        assert!(build_writes(false, Some(COMPACTED), REBUILD) > build_room(None, Some(COMPACTED)));
        assert!(build_writes(false, Some(COMPACTED), REBUILD) > build_room(Some(65_536), Some(COMPACTED)));
        // Compatible update writes the standing compacted size and fits.
        assert!(build_writes(true, Some(COMPACTED), REBUILD) <= build_room(None, Some(COMPACTED)));
        assert!(build_writes(true, Some(COMPACTED), REBUILD) <= build_room(Some(65_536), Some(COMPACTED)));
        // Update with nothing standing there uses the full build's size.
        assert_eq!(build_writes(true, None, REBUILD), REBUILD);
        // Zero range admits no non-empty build.
        assert!(build_writes(false, None, REBUILD) > build_room(None, Some(0)));
    }
}
