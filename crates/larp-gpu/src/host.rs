//! The host GPU: one D3D12 device, two queues (`crate::queues`: the title's
//! graphics queue and the layer's own work on one, the title's compute
//! queues on the other), and a window to present on.
//!
//! Submissions are sent ahead and land on a thread of their own ([`late`]);
//! in the timing run every submission is waited for, so CPU and GPU never
//! overlap there.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{Interface, PCWSTR, w};

use crate::askwhy::{Ask, Who};
use crate::hostmem::Pool;

mod scatter;
pub(crate) use scatter::heap_on_graphics;

/// Resource states without the console's own bits (compression hints from
/// bit 25 up), which the host rejects.
pub(crate) fn pc_state(state: u32) -> u32 {
    state & 0x01ff_ffff
}

/// A console state as a host texture state: PC bits only, and none of the
/// buffer-only ones the console allows on textures (vertex, constant and
/// index buffer, stream out, indirect arguments, as in "generic read").
pub(crate) fn texture_state(state: u32) -> u32 {
    const BUFFER_ONLY: u32 = 0x1 | 0x2 | 0x100 | 0x200;
    pc_state(state) & !BUFFER_ONLY
}

/// The render target slots of a thread's own view heap ([`Host::rtv`]):
/// as many as a list binds at once.
const TARGET_SLOTS: u32 = D3D12_SIMULTANEOUS_RENDER_TARGET_COUNT;

/// A thread's own host target views ([`Host::rtv`], [`Host::dsv`]):
/// [`TARGET_SLOTS`] render target slots and one depth slot, in heaps made
/// at the thread's first view. A view lives only until the command that
/// names it is recorded (`OMSetRenderTargets` or a `Clear*View`: D3D12
/// copies the descriptors at that call), and only the thread that owns a
/// slot writes it, so no other thread's view can take its place between
/// the making and the recording. Every caller records before it makes
/// another view at the same slot: the targets of a draw take one slot each,
/// by their place; a clear and a layer pass make one view and record it at
/// once. The heaps are released when the thread ends; the host device,
/// static, outlives them.
struct TargetViews {
    rtvs: ID3D12DescriptorHeap,
    dsvs: ID3D12DescriptorHeap,
}

thread_local! {
    static TARGET_VIEWS: std::cell::OnceCell<TargetViews> = const { std::cell::OnceCell::new() };
}

pub(crate) struct Host {
    _sampler_pins: Vec<crate::pipeline::sampler_pin::Pin>,
    pub(crate) device: ID3D12Device,
    /// The host queues, by `crate::queues::GRAPHICS` and `COMPUTE`.
    queues: [ID3D12CommandQueue; 2],
    /// Each queue's fence, signalled behind what goes to it.
    fences: [ID3D12Fence; 2],
    /// The last value signalled on each queue's fence, behind the
    /// submission lock.
    submitted: Mutex<[u64; 2]>,
    /// The same values once their signals are on the queues, for threads
    /// that do not hold the submission lock (the relay's fetch).
    signalled: [std::sync::atomic::AtomicU64; 2],
    /// Per queue, the value of the other queue's fence it was told to wait
    /// for last ([`Host::order`]); held while a wait is put on a queue, so
    /// that what any thread sends after it is behind it.
    waited: Mutex<[u64; 2]>,
    /// Per host queue, the other queue's fence value the title's waits put
    /// its work behind, the highest so far ([`Host::title_ordered`]).
    ordered: [std::sync::atomic::AtomicU64; 2],
    /// A send of the layer's went to the graphics queue in the submission
    /// being prepared ([`Host::graphics_send`], [`Host::sends_signal`]).
    sends_made: std::sync::atomic::AtomicBool,
    /// The graphics queue's fence value signalled behind the layer's last
    /// sends ([`Host::sends_signal`]).
    sends_at: std::sync::atomic::AtomicU64,
    heap_scatter: Option<scatter::Pipeline>,
    /// The copy queue: copies from upload memory into buffers in the
    /// card's memory, run beside the host queues ([`Host::copy_send`]); its
    /// fence, signalled behind each send.
    copy_queue: ID3D12CommandQueue,
    copy_fence: ID3D12Fence,
    /// The last value signalled on `copy_fence` (sent under the submission
    /// lock).
    copy_sent: std::sync::atomic::AtomicU64,
    /// Per host queue, the value of `copy_fence` it was told to wait for
    /// last, or found reached ([`Host::behind_copies`]).
    copy_waited: Mutex<[u64; 2]>,
    /// Signalled on the graphics queue behind each send that maps chunks
    /// of the pieces' buffers ([`Host::geometry_tiles_sent`]): the last
    /// value signalled, and the value the copy queue was told to wait for
    /// last ([`Host::copies_behind_tiles`]). Both under the submission lock.
    tiles_fence: ID3D12Fence,
    tiles_sent: std::sync::atomic::AtomicU64,
    tiles_waited: std::sync::atomic::AtomicU64,
    /// Order new reserved-buffer tile mappings behind pending copy-queue writes
    /// on the graphics queue (default `true` on AMD, `false` elsewhere;
    /// `LARP_NEW_TILES_AFTER_COPIES`).
    new_tiles_after_copies: bool,
    /// Waited on under the submission lock, for `fences[GRAPHICS]`.
    event: HANDLE,
    /// The size of a render target descriptor, for the slots of the
    /// threads' own view heaps ([`TargetViews`]; the depth heap has one).
    rtv_size: u32,
    /// With `LARP_D3D12_DEBUG` set: the debug layer's messages.
    messages: Option<ID3D12InfoQueue>,
    presenter: Mutex<Option<Presenter>>,
    /// The adapter the device is on, for its memory budget
    /// ([`Host::video_memory`]); `None` if the system does not name it.
    adapter: Option<IDXGIAdapter3>,
    /// Static adapter name, VRAM, vendor/device ID, and UMD version cached once at init.
    adapter_info: Option<AdapterInfo>,
    /// Pre-allocated 2-slot CPU RTV heap for boot canvas/black clears
    /// (slot 0 = Host presenter, slot 1 = FG presenter; avoids lazy thread-local
    /// RTV/DSV heap creation during Present).
    boot_clear_rtv: Option<ID3D12DescriptorHeap>,
    /// Pre-started off-Present UI preparation coordinators (zero thread spawns,
    /// allocations, or COM drops on Present / Presenter creation / resize).
    pub(crate) ui_prep_host: Arc<crate::overlay::batch::PrepCoordinator>,
    pub(crate) ui_prep_fg: Arc<crate::overlay::batch::PrepCoordinator>,
}

/// Static information about the host D3D12 adapter for the performance overlay.
#[derive(Debug, Clone)]
pub(crate) struct AdapterInfo {
    pub(crate) name: String,
    pub(crate) dedicated_vram: u64,
    pub(crate) vendor_id: u32,
    pub(crate) device_id: u32,
    pub(crate) umd_version: Option<i64>,
}

// SAFETY: D3D12 devices, queues, fences and descriptor heaps are
// free-threaded; the event handle is only waited on under `submitted`.
unsafe impl Send for Host {}
// SAFETY: as above.
unsafe impl Sync for Host {}

/// Host objects the title let go of while a submission may still use them
/// (a texture its descriptors name, a descriptor slot's old resource), by
/// the submission count they wait for. The title's descriptor writes and
/// releases reach the host at once, from its own threads, while the host
/// runs a submission: freeing there is a GPU page fault on the freed
/// texture (a device hang).
struct RetiredQueue {
    /// True while `Host::submit` is between acquiring `self.submitted` and
    /// publishing `STARTED.fetch_add(1)`. Serialized with [`retire`] under
    /// [`RETIRED`]'s lock so an external thread cannot drop an object while a
    /// submission is starting.
    preparing: bool,
    items: Vec<(u64, Retired)>,
}

static RETIRED: Mutex<RetiredQueue> = Mutex::new(RetiredQueue {
    preparing: false,
    items: Vec::new(),
});

thread_local! {
    /// True on the submitting thread while [`sweep`] runs with no submissions
    /// in flight, allowing its own [`retire`] calls to drop immediately.
    static IN_SWEEP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

struct SweepGuard;

impl SweepGuard {
    fn enter() -> Self {
        IN_SWEEP.with(|s| s.set(true));
        Self
    }
}

impl Drop for SweepGuard {
    fn drop(&mut self) {
        IN_SWEEP.with(|s| s.set(false));
    }
}

struct PrepareGuard {
    active: bool,
}

impl PrepareGuard {
    fn enter() -> Self {
        RETIRED.lock().unwrap_or_else(|e| e.into_inner()).preparing = true;
        Self { active: true }
    }

    fn publish(mut self) -> u64 {
        let mut q = RETIRED.lock().unwrap_or_else(|e| e.into_inner());
        let n = STARTED.fetch_add(1, Ordering::AcqRel) + 1;
        q.preparing = false;
        self.active = false;
        n
    }
}

impl Drop for PrepareGuard {
    fn drop(&mut self) {
        if self.active {
            RETIRED.lock().unwrap_or_else(|e| e.into_inner()).preparing = false;
        }
    }
}
/// Submissions started and finished (waited for).
static STARTED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static FINISHED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Host submissions started so far, and the number up to which they have
/// finished: what is noted at the first is read by no list the card may
/// still run once the second has reached it.
pub(crate) fn submissions() -> (u64, u64) {
    (STARTED.load(Ordering::Acquire), FINISHED.load(Ordering::Acquire))
}

/// A list of ours sent ahead of a submission, open, and the lease of the
/// allocator it records from (`crate::allocators`).
type Small = (crate::allocators::Lease, ID3D12GraphicsCommandList);

/// The graphics queue's lists of the layer's sends ([`Host::small_list`]:
/// readback objects' bytes up to their copies, [`Host::small_send`]; the
/// texture events' uploads; title lists' waits
/// recorded anew), each with the submission it went in, the lease of the
/// allocator it was recorded from and the copies it names, held until that
/// submission has finished ([`FINISHED`]); then the lease goes back and the
/// list is used again.
type SmallList = (
    u64,
    Option<crate::allocators::Lease>,
    ID3D12GraphicsCommandList,
    Vec<std::sync::Arc<crate::shadow::Shadow>>,
);
static SMALL_LISTS: Mutex<Vec<SmallList>> = Mutex::new(Vec::new());

/// The copy queue's lists ([`Host::copy_send`]), each with the submission
/// it went ahead of and the lease of the allocator it was recorded from:
/// given back, and the list used again, once that submission has finished
/// ([`FINISHED`]), which its queue ran behind the list's copies.
type CopyList = (u64, Option<crate::allocators::Lease>, ID3D12GraphicsCommandList);
static COPY_LISTS: Mutex<Vec<CopyList>> = Mutex::new(Vec::new());

/// Keeps `small`, closed and sent ahead of submission `number`, with the
/// copies it names ([`SMALL_LISTS`]).
fn keep_small(number: u64, (lease, list): Small, held: Vec<std::sync::Arc<crate::shadow::Shadow>>) {
    lease.closed();
    SMALL_LISTS.lock().unwrap_or_else(|e| e.into_inner()).push((number, Some(lease), list, held));
}

/// Monotonic queue for newly created placed render targets
/// (`LARP_COMMITTED_RT_PLACED=1`) requiring GPU metadata initialization
/// (`UNDEFINED -> RENDER_TARGET` with `DISCARD` + `DiscardResource` +
/// transition to initial layout) on the graphics queue before any title or
/// host command list touches them.
///
/// Tracks `queued` vs `submitted` sequence numbers separately so callers
/// outside `Host::submitted` (notably `Host::present` / `Host::run_own`)
/// still observe pending work while a batch has been popped from `state` but
/// has not yet returned from `ExecuteCommandLists`.
struct PlacedRtInitState<T> {
    items: Vec<T>,
    queued_seq: u64,
}

struct PlacedRtInitQueue<T> {
    state: Mutex<PlacedRtInitState<T>>,
    queued: std::sync::atomic::AtomicU64,
    submitted: std::sync::atomic::AtomicU64,
}

impl<T> PlacedRtInitQueue<T> {
    const fn new() -> Self {
        Self {
            state: Mutex::new(PlacedRtInitState { items: Vec::new(), queued_seq: 0 }),
            queued: std::sync::atomic::AtomicU64::new(0),
            submitted: std::sync::atomic::AtomicU64::new(0),
        }
    }

    fn push(&self, item: T) {
        let mut q = self.state.lock().unwrap_or_else(|e| e.into_inner());
        q.items.push(item);
        q.queued_seq += 1;
        self.queued.store(q.queued_seq, Ordering::Release);
    }

    fn any_queued(&self) -> bool {
        self.queued.load(Ordering::Acquire) != 0
    }

    fn has_unsubmitted(&self) -> bool {
        // Load `queued` first so any item published before this check is
        // visible; `submitted` only advances past its sequence strictly AFTER
        // `ExecuteCommandLists` returns on the graphics queue.
        let queued = self.queued.load(Ordering::Acquire);
        self.submitted.load(Ordering::Acquire) < queued
    }

    fn take(&self) -> Option<(Vec<T>, u64)> {
        let mut q = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if q.items.is_empty() {
            return None;
        }
        Some((std::mem::take(&mut q.items), q.queued_seq))
    }

    fn mark_submitted(&self, seq: u64) {
        self.submitted.fetch_max(seq, Ordering::Release);
    }
}

static PENDING_PLACED_RT_INITS: PlacedRtInitQueue<(ID3D12Resource, u32)> = PlacedRtInitQueue::new();

/// Queues `texture` (created in `D3D12_BARRIER_LAYOUT_UNDEFINED`) for GPU
/// initialization into `target_layout` ahead of the next submission.
pub(crate) fn queue_placed_rt_init(texture: ID3D12Resource, target_layout: u32) {
    PENDING_PLACED_RT_INITS.push((texture, target_layout));
}

/// Keeps `copy`, closed and sent ahead of submission `number` on the copy
/// queue ([`COPY_LISTS`]).
fn keep_copy(number: u64, (lease, list): Small) {
    lease.closed();
    COPY_LISTS.lock().unwrap_or_else(|e| e.into_inner()).push((number, Some(lease), list));
}

/// Copies were sent to the copy queue ([`Host::copy_send`]) that its fence
/// is not yet signalled behind: signalled where the next host submission's
/// queue goes behind them ([`Host::behind_copies`]).
static COPIES_UNSIGNALLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Since the last frame line: host submissions whose queue was to go behind
/// copies of the copy queue it was not behind yet ([`Host::behind_copies`]),
/// and of them those for which the copy queue had not reached them (a wait
/// was put on the queue).
static COPY_WAITS: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Since the last frame line: per [`CopyClass`], the copies the copy queue
/// was sent and their bytes; then its lists (each an `ExecuteCommandLists`
/// call of its own) and its fence signals.
static COPY_COUNTS: [std::sync::atomic::AtomicU64; 2 * COPY_CLASSES + 2] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 2 * COPY_CLASSES + 2];
const COPY_LIST_COUNT: usize = 2 * COPY_CLASSES;
const COPY_SIGNAL_COUNT: usize = 2 * COPY_CLASSES + 1;

/// What a copy on the copy queue carries (for the counts only).
#[derive(Clone, Copy)]
#[repr(usize)]
pub(crate) enum CopyClass {
    /// The fed graphics heap (`crate::heapfeed`).
    Heap = 0,
    /// A buffer object's bytes (`crate::bufobj`, `crate::shadow::owned_sends`).
    Object = 1,
    /// A taken buffer's bytes (`crate::wcheap`, `crate::shadow::owned_sends`).
    Taken = 2,
    /// Pieces' bytes (`crate::pieces`, [`Host::pieces_send`]).
    Pieces = 3,
}

/// How many [`CopyClass`]es there are.
const COPY_CLASSES: usize = 4;

/// A copy the copy queue makes ([`Host::copy_send`]): `len` bytes from
/// `offset` of upload buffer `from` to offset `at` of buffer `to` in the
/// card's memory.
pub(crate) struct CopyUp {
    pub(crate) class: CopyClass,
    pub(crate) to: ID3D12Resource,
    pub(crate) from: ID3D12Resource,
    pub(crate) offset: u64,
    pub(crate) at: u64,
    pub(crate) len: u64,
}

/// Disjoint ranges `[from, to)` of one buffer by their start, those that
/// touch joined.
#[derive(Default)]
struct Spans(std::collections::BTreeMap<u64, u64>);

impl Spans {
    /// Add `[from, to)` only if later writes do not already cover all of it.
    /// Reuses the predecessor found by the coverage check so a touching range
    /// on the left grows in place.
    fn add_if_uncovered(&mut self, from: u64, mut to: u64, scratch: &mut Vec<u64>) -> bool {
        use std::ops::Bound::{Excluded, Included};

        let mut extended = None;
        if let Some((&left, end)) = self.0.range_mut(..=from).next_back() {
            if *end >= to {
                return false;
            }
            if *end >= from {
                *end = to;
                extended = Some(left);
            }
        }
        // The predecessor already accounts for a key at `from`. Existing
        // spans never touch, so absorbing a successor cannot reach another.
        // Skip the successor scan for empty (`from == to`) spans.
        scratch.clear();
        if from < to {
            scratch.extend(self.0.range((Excluded(from), Included(to))).map(|(&a, _)| a));
        }
        if extended.is_some() && scratch.is_empty() {
            return true;
        }
        for &a in scratch.iter() {
            to = to.max(self.0.remove(&a).unwrap());
        }
        self.0.insert(extended.unwrap_or(from), to);
        true
    }

    /// A conflicting write starts a new run. Leaves this run untouched on
    /// failure. Otherwise only the two immediate neighbours can touch.
    fn try_add_disjoint(&mut self, from: u64, mut to: u64) -> bool {
        let start = match self.0.range(..to).next_back() {
            Some((_, &end)) if end > from => return false,
            Some((&left, &end)) if end == from => left,
            _ => from,
        };
        if let Some(right) = self.0.remove(&to) {
            to = right;
        }
        self.0.insert(start, to);
        true
    }
}

// Keep the straightforward, independent operations for the reference planner.
#[cfg(test)]
impl Spans {
    /// Whether one range holds all of `[from, to)`.
    fn covers(&self, from: u64, to: u64) -> bool {
        self.0.range(..=from).next_back().is_some_and(|(_, &end)| end >= to)
    }

    /// Whether a range shares a byte with `[from, to)`.
    fn meets(&self, from: u64, to: u64) -> bool {
        self.0.range(..to).next_back().is_some_and(|(_, &end)| end > from)
    }

    fn add(&mut self, mut from: u64, mut to: u64, scratch: &mut Vec<u64>) {
        if let Some((&a, &b)) = self.0.range(..=from).next_back()
            && b >= from
        {
            from = a;
            to = to.max(b);
        }
        scratch.clear();
        scratch.extend(self.0.range(from..=to).map(|(&a, _)| a));
        for &a in scratch.iter() {
            if let Some(b) = self.0.remove(&a) {
                to = to.max(b);
            }
        }
        self.0.insert(from, to);
    }
}

/// The copies `copies` in the order they were taken, as the copy
/// queue's runs: indices into `copies`, in order. The same bytes are the
/// same offsets of the same buffer (the destinations are buffers of their
/// own: no two alias). A copy all of whose bytes later copies write is left
/// out (those hold later bytes); a copy that writes a byte an earlier copy
/// of the run writes begins the next run, which the queue runs after it.
fn copy_runs(copies: &[CopyUp]) -> Vec<Vec<usize>> {
    copy_runs_core(copies.len(), |i| {
        let c = &copies[i];
        (c.to.as_raw() as usize, c.at, c.len)
    })
}

#[derive(Default)]
struct GenSpans {
    gen_id: u32,
    spans: Spans,
}

// Adapted from upstream larpcity/larp (72dadfb / ee00106). Prove that each
// destination is written in ascending, disjoint spans. Different buffers may
// be interleaved. Bound the scan's per-item work and keep the existing planner
// for all other cases, including empty and overflowing spans.
fn ordered_copies(items: &[(usize, u64, u64, u32)]) -> bool {
    let mut ends = [(0usize, 0u64); 8];
    let mut used = 0;
    for &(id, at, end, _) in items {
        if end <= at || end == u64::MAX {
            return false;
        }
        if let Some((_, last)) = ends[..used].iter_mut().find(|(key, _)| *key == id) {
            if at < *last {
                return false;
            }
            *last = end;
        } else {
            if used == ends.len() {
                return false;
            }
            ends[used] = (id, end);
            used += 1;
        }
    }
    true
}

fn copy_runs_core(n: usize, get: impl Fn(usize) -> (usize, u64, u64)) -> Vec<Vec<usize>> {
    if n == 0 {
        return Vec::new();
    }
    if n == 1 {
        return vec![vec![0]];
    }
    thread_local! {
        static COPY_RUNS_SCRATCH: std::cell::RefCell<(
            Vec<(usize, u64, u64, u32)>,
            Vec<u8>,
            Spans,
            FastMap<usize, GenSpans>,
            Vec<u64>,
            u32,
        )> = std::cell::RefCell::new((
            Vec::new(),
            Vec::new(),
            Spans::default(),
            FastMap::default(),
            Vec::new(),
            0,
        ));
    }
    COPY_RUNS_SCRATCH.with(|cell| {
        let (items, state, cluster_spans, run_map, scratch, gen_ctr) = &mut *cell.borrow_mut();
        items.clear();
        items.reserve(n);
        let mut any_zero = false;
        for i in 0..n {
            let (to, at, len) = get(i);
            let end = at.saturating_add(len);
            if end == at {
                any_zero = true;
            }
            items.push((to, at, end, i as u32));
        }
        if n >= 16 && ordered_copies(items) {
            return vec![(0..n).collect()];
        }
        // Sort by (buffer, start offset) so overlapping intervals on the same
        // buffer are contiguous connected components.
        items.sort_unstable_by_key(|&(to, at, _, _)| (to, at));

        // 0 = dropped (covered by later copies), 1 = kept & disjoint, 2 = kept & clustered.
        state.clear();
        state.resize(n, 1);
        let mut any_clustered = false;
        let mut kept_count = n;

        let mut start = 0usize;
        while start < n {
            let to = items[start].0;
            let mut max_end = items[start].2;
            let mut end = start + 1;
            while end < n && items[end].0 == to {
                let cur_at = items[end].1;
                if cur_at < max_end || (any_zero && cur_at <= max_end) {
                    if items[end].2 > max_end {
                        max_end = items[end].2;
                    }
                    end += 1;
                } else {
                    break;
                }
            }
            let clen = end - start;
            if clen == 1 {
                // Singleton: cannot be covered by or conflict with any other copy.
            } else if clen == 2 && !any_zero {
                let mut a = items[start];
                let mut b = items[start + 1];
                if a.3 > b.3 {
                    std::mem::swap(&mut a, &mut b);
                }
                // `a` is earlier than `b`.
                if b.1 <= a.1 && b.2 >= a.2 {
                    state[a.3 as usize] = 0;
                    kept_count -= 1;
                    // `b` is now alone in this component; stays `1` (disjoint).
                } else {
                    state[a.3 as usize] = 2;
                    state[b.3 as usize] = 2;
                    any_clustered = true;
                }
            } else if !any_zero
                && items[start].1 == items[end - 1].1
                && max_end != u64::MAX
                && items[start..end].iter().all(|item| item.2 == max_end)
            {
                // Sorted starts agree at both ends, and every write ends at
                // max_end. Only the last input write survives. The sort is
                // unstable, so take the greatest original index explicitly.
                let mut last = 0;
                for &(_, _, _, idx) in &items[start..end] {
                    state[idx as usize] = 0;
                    last = last.max(idx as usize);
                }
                state[last] = 1;
                kept_count -= clen - 1;
            } else {
                let cluster = &mut items[start..end];
                cluster.sort_unstable_by(|a, b| b.3.cmp(&a.3));
                cluster_spans.0.clear();
                let mut survivors = 0usize;
                let mut last_survivor = 0usize;
                for &(_, at, end_at, idx) in cluster.iter() {
                    if cluster_spans.add_if_uncovered(at, end_at, scratch) {
                        survivors += 1;
                        last_survivor = idx as usize;
                    } else {
                        state[idx as usize] = 0;
                        kept_count -= 1;
                    }
                }
                if survivors >= 2 {
                    for &(_, _, _, idx) in cluster.iter() {
                        if state[idx as usize] != 0 {
                            state[idx as usize] = 2;
                        }
                    }
                    any_clustered = true;
                } else if survivors == 1 {
                    // Only one copy survived in this component: disjoint in pass 2.
                    state[last_survivor] = 1;
                }
            }
            start = end;
        }

        if kept_count == 0 {
            return Vec::new();
        }
        if !any_clustered {
            let mut only = Vec::with_capacity(kept_count);
            for (i, &st) in state.iter().enumerate() {
                if st != 0 {
                    only.push(i);
                }
            }
            return vec![only];
        }

        // General pass 2: only clustered copies (`state == 2`) touch `run_map`.
        // Generation tagging avoids freeing `BTreeMap`s on every run split.
        *gen_ctr = gen_ctr.wrapping_add(1);
        if *gen_ctr == 0 {
            run_map.clear();
            *gen_ctr = 1;
        }
        // At least one copy survived pass 1.
        let mut runs = vec![Vec::new()];
        for i in 0..n {
            let st = state[i];
            if st == 0 {
                continue;
            }
            if st == 2 {
                let (to, at, len) = get(i);
                let end_at = at.saturating_add(len);
                let entry = run_map.entry(to).or_default();
                if entry.gen_id != *gen_ctr {
                    entry.spans.0.clear();
                    entry.gen_id = *gen_ctr;
                }
                if !entry.spans.try_add_disjoint(at, end_at) {
                    runs.push(Vec::new());
                    *gen_ctr = gen_ctr.wrapping_add(1);
                    if *gen_ctr == 0 {
                        run_map.clear();
                        *gen_ctr = 1;
                    }
                    let first = run_map.entry(to).or_default();
                    first.gen_id = *gen_ctr;
                    first.spans.0.clear();
                    first.spans.0.insert(at, end_at);
                }
            }
            runs.last_mut().unwrap().push(i);
        }
        if run_map.capacity().saturating_mul(std::mem::size_of::<(usize, GenSpans)>()) > KEEP_BYTES {
            run_map.clear();
            run_map.shrink_to_fit();
        }
        runs
    })
}

#[cfg(test)]
mod copy_runs_tests {
    use super::*;

    fn copy_runs_ref(copies: &[(usize, u64, u64)]) -> Vec<Vec<usize>> {
        if copies.is_empty() {
            return Vec::new();
        }
        if copies.len() == 1 {
            return vec![vec![0]];
        }
        let mut later: std::collections::HashMap<usize, Spans> = std::collections::HashMap::new();
        let mut kept = vec![false; copies.len()];
        let mut scratch = Vec::new();
        for (i, &(to, at, len)) in copies.iter().enumerate().rev() {
            let end = at.saturating_add(len);
            let later = later.entry(to).or_default();
            if !later.covers(at, end) {
                kept[i] = true;
                later.add(at, end, &mut scratch);
            }
        }
        let mut runs: Vec<Vec<usize>> = Vec::new();
        let mut run: std::collections::HashMap<usize, Spans> = std::collections::HashMap::new();
        for (i, &(to, at, len)) in copies.iter().enumerate().filter(|(i, _)| kept[*i]) {
            let end = at.saturating_add(len);
            if runs.is_empty() || run.get(&to).is_some_and(|s| s.meets(at, end)) {
                runs.push(Vec::new());
                run.clear();
            }
            run.entry(to).or_default().add(at, end, &mut scratch);
            if let Some(last) = runs.last_mut() {
                last.push(i);
            }
        }
        runs
    }

    /// Shapes the short fuzz does not reach: many copies, mostly disjoint
    /// ranges, block-aligned (touching) ranges, few and many buffers, and
    /// exact repeats.
    #[test]
    fn copy_runs_matches_reference_wide_fuzz() {
        let mut seed: u64 = 0xDEAD_BEEF_0BAD_F00D;
        let mut next = || -> u64 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for round in 0..30_000u32 {
            let n = match round % 4 { 0 => next() % 6, 1 => next() % 40, 2 => next() % 200, _ => next() % 12 } as usize;
            let bufs = 1 + (next() % [1, 2, 5, 64][(next() % 4) as usize]) as usize;
            let max_off = 1 + (next() % [8, 64, 4096, 1 << 20][(next() % 4) as usize]);
            let align = [1u64, 1, 4, 16][(next() % 4) as usize];
            let zero_every = [0u64, 0, 20, 3][(next() % 4) as usize];
            let mut case: Vec<(usize, u64, u64)> = Vec::with_capacity(n);
            for _ in 0..n {
                if !case.is_empty() && next() % 9 == 0 {
                    let again = case[(next() as usize) % case.len()];
                    case.push(again);
                    continue;
                }
                let to = 1 + (next() as usize % bufs);
                let at = (next() % max_off) / align * align;
                let len = if zero_every != 0 && next() % zero_every == 0 { 0 } else { (1 + next() % 48).div_ceil(align) * align };
                case.push((to, at, len));
            }
            let expected = copy_runs_ref(&case);
            let actual = copy_runs_core(case.len(), |i| case[i]);
            assert_eq!(actual, expected, "wide fuzz case failed: {case:?}");
        }
    }

    #[test]
    fn copy_runs_matches_reference_fuzz() {
        let mut seed: u64 = 0x1234_5678_9ABC_DEF0;
        let mut next = || -> u64 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let fixed: Vec<Vec<(usize, u64, u64)>> = vec![
            vec![],
            vec![(1, 0, 16)],
            vec![(1, 0, 20), (1, 0, 10), (1, 10, 10)],
            vec![(1, 5, 10), (1, 0, 10), (1, 10, 10)],
            vec![(1, 0, 10), (1, 10, 10), (1, 5, 10)],
            vec![(1, 5, 0), (1, 0, 5), (1, 5, 10)],
            vec![(1, 0, 5), (1, 5, 0), (1, 5, 10)],
            vec![(1, 0, 10), (2, 0, 10), (1, 0, 10), (3, 0, 10)],
        ];
        for case in &fixed {
            let expected = copy_runs_ref(case);
            let actual = copy_runs_core(case.len(), |i| case[i]);
            assert_eq!(actual, expected, "fixed case failed: {case:?}");
        }
        for _ in 0..2000 {
            let n = (next() % 40) as usize;
            let bufs = 1 + (next() % 5) as usize;
            let max_off = 1 + (next() % 64);
            let mut case = Vec::with_capacity(n);
            for _ in 0..n {
                let to = 1 + (next() as usize % bufs);
                let at = next() % max_off;
                let len = if next() % 20 == 0 { 0 } else { 1 + (next() % 16) };
                case.push((to, at, len));
            }
            let expected = copy_runs_ref(&case);
            let actual = copy_runs_core(case.len(), |i| case[i]);
            assert_eq!(actual, expected, "fuzz case failed: {case:?}");
        }
    }

    #[test]
    fn copy_runs_edge_cases_match_reference() {
        let cases: Vec<Vec<(usize, u64, u64)>> = vec![
            // Repeated and mixed zero-length copies (exercises add_if_uncovered with from == to).
            vec![(1, 10, 0), (1, 10, 0)],
            vec![(1, 10, 0), (1, 10, 0), (1, 10, 0)],
            vec![(1, 10, 0), (1, 10, 10)],
            vec![(1, 10, 10), (1, 10, 0)],
            vec![(1, 0, 10), (1, 10, 0), (1, 10, 0), (1, 10, 5)],
            // Identical-interval cluster >= 3.
            vec![(1, 16, 32), (1, 16, 32), (1, 16, 32), (1, 16, 32)],
            // Ordered interleaved fast path (n >= 16, <= 8 buffers).
            (0..24u64).map(|i| ((i % 4) as usize + 1, (i / 4) * 64, 64)).collect(),
            // Ordered interleaved (> 8 buffers, falls back cleanly).
            (0..24u64).map(|i| ((i % 10) as usize + 1, (i / 10) * 64, 64)).collect(),
        ];
        for case in &cases {
            assert_eq!(copy_runs_core(case.len(), |i| case[i]), copy_runs_ref(case), "case: {case:?}");
        }
        // Saturating u64::MAX ends (including saturated empty spans at u64::MAX)
        // must match the saturated reference planner exactly.
        let sat_empty = vec![(1, u64::MAX, 1), (1, u64::MAX, 1)];
        assert_eq!(copy_runs_core(sat_empty.len(), |i| sat_empty[i]), copy_runs_ref(&sat_empty));
        let sat: Vec<(usize, u64, u64)> = (0..18).map(|i| (1, u64::MAX - 4, if i % 2 == 0 { 8 } else { 4 })).collect();
        assert_eq!(copy_runs_core(sat.len(), |i| sat[i]), copy_runs_ref(&sat));
    }
}

/// The report's line of the copy queue, per frame: copies and
/// megabytes by [`CopyClass`], lists and fence signals, and the host
/// submissions put behind it ([`Host::behind_copies`]) with those it had
/// not reached. Returns the total copy-queue megabytes per frame (for the
/// performance overlay's live PCIe upload throughput).
pub(crate) fn copy_line(frames: f64) -> f64 {
    let c: [u64; 2 * COPY_CLASSES + 2] = std::array::from_fn(|i| COPY_COUNTS[i].swap(0, Ordering::Relaxed));
    let waits = COPY_WAITS.each_ref().map(|c| c.swap(0, Ordering::Relaxed));
    let skips = take_early_skips();
    if c.iter().all(|&v| v == 0) && waits == [0, 0] && skips == [0, 0] {
        return 0.0;
    }
    let n = |v: u64| v as f64 / frames;
    let mb = |v: u64| v as f64 / 1e6 / frames;
    let class = |k: CopyClass| (n(c[2 * k as usize]), mb(c[2 * k as usize + 1]));
    let [h, o, t, w] = [CopyClass::Heap, CopyClass::Object, CopyClass::Taken, CopyClass::Pieces].map(class);
    tracing::debug!(
        "the copy queue per frame: copies sent (MB) of the fed graphics heap {:.1} ({:.2}), of buffer objects {:.1} \
         ({:.2}), of taken buffers {:.1} ({:.2}), of pieces {:.1} ({:.2}); {:.1} lists, {:.1} fence \
         signals; host submissions put behind it {:.1}, of them {:.1} it had not reached; early feed skipped: \
         busy {:.2}, live {:.2}",
        h.0,
        h.1,
        o.0,
        o.1,
        t.0,
        t.1,
        w.0,
        w.1,
        n(c[COPY_LIST_COUNT]),
        n(c[COPY_SIGNAL_COUNT]),
        n(waits[0]),
        n(waits[1]),
        n(skips[0]),
        n(skips[1]),
    );
    h.1 + o.1 + t.1 + w.1
}

/// One `CopyBufferRegion` to record for a disjoint run of [`CopyUp`]s:
/// `copies[first]`'s class, destination, source, and start offsets, extended
/// to `len` bytes across any touching copies fused onto it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CoalescedCopy {
    first: usize,
    len: u64,
}

#[derive(Clone, Copy)]
struct CopyRunItem {
    to: usize,
    zero: bool,
    at: u64,
    pos: usize,
    idx: usize,
    class: usize,
    from: usize,
    offset: u64,
    len: u64,
}

/// Coalesces touching copies within one disjoint run from [`copy_runs`].
///
/// Every copy in `run` writes destination bytes disjoint from every other copy
/// in `run`, and upload sources (`from`) are read-only buffers distinct from
/// destinations (`to`). Sorting by destination buffer and offset and fusing
/// adjacent non-empty spans with the same `(class, to, from)` whose
/// destination and source byte ranges touch preserves every destination byte
/// and per-class byte total while reducing `CopyBufferRegion` commands.
fn coalesce_copy_run(
    copies: &[CopyUp],
    run: &[usize],
    scratch: &mut Vec<CopyRunItem>,
    out: &mut Vec<CoalescedCopy>,
) {
    coalesce_copy_run_core(run, scratch, out, |i| {
        let c = &copies[i];
        (c.class as usize, c.to.as_raw() as usize, c.from.as_raw() as usize, c.offset, c.at, c.len)
    });
}

fn coalesce_copy_run_core(
    run: &[usize],
    scratch: &mut Vec<CopyRunItem>,
    out: &mut Vec<CoalescedCopy>,
    get: impl Fn(usize) -> (usize, usize, usize, u64, u64, u64),
) {
    out.clear();
    if run.is_empty() {
        return;
    }
    if run.len() == 1 {
        let idx = run[0];
        out.push(CoalescedCopy { first: idx, len: get(idx).5 });
        return;
    }
    // Two non-empty copies can only touch (`prev.at + prev.len == cur.at`)
    // if at least one copy has `at > 0`. Whole-buffer `small_send` batches
    // all start at `at == 0` and skip sorting completely.
    if !run.iter().any(|&idx| get(idx).4 != 0) {
        out.reserve(run.len());
        for &idx in run {
            out.push(CoalescedCopy { first: idx, len: get(idx).5 });
        }
        return;
    }
    scratch.clear();
    scratch.reserve(run.len());
    for (pos, &idx) in run.iter().enumerate() {
        let (class, to, from, offset, at, len) = get(idx);
        scratch.push(CopyRunItem { to, zero: len == 0, at, pos, idx, class, from, offset, len });
    }
    // Order non-empty copies before zero-length copies per destination buffer
    // so a zero-length copy at a boundary cannot split two touching non-empty
    // copies.
    scratch.sort_unstable_by_key(|it| (it.to, it.zero, it.at, it.pos));

    let mut cur = scratch[0];
    for &next in &scratch[1..] {
        let can_merge = !cur.zero
            && !next.zero
            && cur.class == next.class
            && cur.to == next.to
            && cur.from == next.from
            && cur.at.checked_add(cur.len) == Some(next.at)
            && cur.offset.checked_add(cur.len) == Some(next.offset)
            && next.at.checked_add(next.len).is_some()
            && next.offset.checked_add(next.len).is_some()
            && cur.len.checked_add(next.len).is_some();
        if can_merge {
            cur.len += next.len;
        } else {
            out.push(CoalescedCopy { first: cur.idx, len: cur.len });
            cur = next;
        }
    }
    out.push(CoalescedCopy { first: cur.idx, len: cur.len });
}

#[cfg(test)]
mod coalesce_copy_run_tests {
    use super::*;

    fn run_coalesce(copies: &[(usize, usize, usize, u64, u64, u64)], run: &[usize]) -> Vec<CoalescedCopy> {
        let mut scratch = Vec::new();
        let mut out = Vec::new();
        coalesce_copy_run_core(run, &mut scratch, &mut out, |i| copies[i]);
        out
    }

    #[test]
    fn coalesce_copy_run_merges_touching_and_preserves_boundaries() {
        // Out-of-order 3-piece chain on buffer 1, plus a second buffer 2.
        let copies = vec![
            (0, 1, 10, 32, 32, 16), // 0: middle
            (0, 2, 10, 100, 0, 16), // 1: other dst
            (0, 1, 10, 48, 48, 32), // 2: tail
            (0, 1, 10, 0, 0, 32),   // 3: head
            (0, 2, 10, 116, 16, 8), // 4: touches 1
        ];
        let merged = run_coalesce(&copies, &[0, 1, 2, 3, 4]);
        assert_eq!(
            merged,
            vec![CoalescedCopy { first: 3, len: 80 }, CoalescedCopy { first: 1, len: 24 }]
        );

        // Zero-length copy at a boundary must not block touching non-empty copies.
        let with_zero = vec![
            (0, 1, 10, 0, 0, 16),
            (0, 1, 20, 99, 16, 0),
            (0, 1, 10, 16, 16, 16),
        ];
        let merged_zero = run_coalesce(&with_zero, &[0, 1, 2]);
        assert_eq!(
            merged_zero,
            vec![CoalescedCopy { first: 0, len: 32 }, CoalescedCopy { first: 1, len: 0 }]
        );

        // Mismatched class, from, source offset, destination gap, or overflow must not merge.
        let non_merging = vec![
            (0, 1, 10, 0, 0, 16),               // 0
            (1, 1, 10, 16, 16, 16),             // 1: different class
            (1, 1, 11, 32, 32, 16),             // 2: different from
            (1, 1, 11, 64, 48, 16),             // 3: source gap
            (1, 1, 11, 80, 65, 16),             // 4: destination gap
            (0, 3, 10, u64::MAX - 8, 0, 8),     // 5: offset reaches u64::MAX
            (0, 3, 10, u64::MAX, 8, 4),         // 6: next.offset + next.len overflows
        ];
        let merged_none = run_coalesce(&non_merging, &[0, 1, 2, 3, 4, 5, 6]);
        assert_eq!(merged_none.len(), non_merging.len());

        // Whole-buffer `at == 0` fast path preserves order without merging.
        let all_zero_at = vec![(1, 1, 10, 0, 0, 16), (2, 2, 10, 16, 0, 16)];
        assert_eq!(
            run_coalesce(&all_zero_at, &[0, 1]),
            vec![CoalescedCopy { first: 0, len: 16 }, CoalescedCopy { first: 1, len: 16 }]
        );
    }

    #[test]
    fn coalesce_copy_run_byte_exact_fuzz_with_copy_runs() {
        let mut seed: u64 = 0xC0A1_E5CE_5EED_1234;
        let mut next = || -> u64 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        const SRC_COUNT: usize = 3;
        const DST_COUNT: usize = 4;
        const BUF_LEN: usize = 256;
        let srcs: Vec<Vec<u8>> = (0..SRC_COUNT)
            .map(|s| (0..BUF_LEN).map(|b| ((s * 73 + b * 29 + 17) & 0xFF) as u8).collect())
            .collect();

        let mut scratch = Vec::new();
        let mut merged = Vec::new();
        let mut total_merged_away = 0usize;

        for _ in 0..2_000 {
            let n = (next() % 48) as usize;
            let mut copies: Vec<(usize, usize, usize, u64, u64, u64)> = Vec::with_capacity(n);
            let mut cursor_at = 0u64;
            let mut cursor_off = 0u64;
            for _ in 0..n {
                let class = (next() % COPY_CLASSES as u64) as usize;
                let to = (next() % DST_COUNT as u64) as usize;
                let from = (next() % SRC_COUNT as u64) as usize;
                let (to, from, off, at, len) = if !copies.is_empty() && next() % 3 == 0 {
                    // Bias toward touching continuation in both src and dst.
                    let prev = copies[copies.len() - 1];
                    let len = (next() % 24).min(BUF_LEN as u64 - cursor_at).min(BUF_LEN as u64 - cursor_off);
                    let at = cursor_at;
                    let off = cursor_off;
                    cursor_at = (cursor_at + len) % BUF_LEN as u64;
                    cursor_off = (cursor_off + len) % BUF_LEN as u64;
                    (prev.1, prev.2, off, at, len)
                } else {
                    let at = next() % BUF_LEN as u64;
                    let off = next() % BUF_LEN as u64;
                    let max_len = (BUF_LEN as u64 - at).min(BUF_LEN as u64 - off).min(32);
                    let len = if max_len == 0 || next() % 16 == 0 { 0 } else { 1 + (next() % max_len) };
                    cursor_at = (at + len) % BUF_LEN as u64;
                    cursor_off = (off + len) % BUF_LEN as u64;
                    (to, from, off, at, len)
                };
                copies.push((class, to, from, off, at, len));
            }

            let runs = copy_runs_core(copies.len(), |i| (copies[i].1, copies[i].4, copies[i].5));

            let mut ref_dst = vec![vec![0xAAu8; BUF_LEN]; DST_COUNT];
            let mut act_dst = vec![vec![0xAAu8; BUF_LEN]; DST_COUNT];
            let mut ref_bytes = [0u64; COPY_CLASSES];
            let mut act_bytes = [0u64; COPY_CLASSES];

            for run in &runs {
                for &i in run {
                    let (class, to, from, off, at, len) = copies[i];
                    let (at, off, len) = (at as usize, off as usize, len as usize);
                    ref_dst[to][at..at + len].copy_from_slice(&srcs[from][off..off + len]);
                    ref_bytes[class] += len as u64;
                }
                coalesce_copy_run_core(run, &mut scratch, &mut merged, |i| copies[i]);
                assert!(merged.len() <= run.len());
                total_merged_away += run.len() - merged.len();
                for &entry in &merged {
                    let (class, to, from, off, at, _) = copies[entry.first];
                    let (at, off, len) = (at as usize, off as usize, entry.len as usize);
                    act_dst[to][at..at + len].copy_from_slice(&srcs[from][off..off + len]);
                    act_bytes[class] += entry.len;
                }
            }

            assert_eq!(act_dst, ref_dst, "coalesced copy output diverged: {copies:?}");
            assert_eq!(act_bytes, ref_bytes, "per-class bytes diverged: {copies:?}");
        }
        assert!(total_merged_away > 0, "fuzz suite did not exercise any coalescing");
    }
}

/// A retired object, dropped on whatever thread finishes the submission.
struct Retired(#[allow(dead_code)] Box<dyn std::any::Any>);
// SAFETY: what is retired is D3D12 objects (free-threaded) and the
// reference-counted wrappers holding them, dropped once.
unsafe impl Send for Retired {}

/// Milliseconds since the first call.
pub(crate) fn now_ms() -> u64 {
    static EPOCH: OnceLock<std::time::Instant> = OnceLock::new();
    EPOCH.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64
}

/// [`now_ms`] as it was last moved ([`tick`]): at every submission, at
/// every frame begun and every 100 ms by the thread that watches for stalls
/// (`crate::stall`). 0: not moved yet. A host object is noted as used at
/// every bind that names it (a run's profile: the clock was 4% of the
/// recording threads' samples), for an idle time of seconds.
static COARSE_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Moves [`COARSE_MS`] to the clock (never back, whichever thread moves it
/// last).
pub(crate) fn tick() {
    COARSE_MS.fetch_max(now_ms(), Ordering::Relaxed);
}

/// This moment, for telling later how long ago it was ([`long_ago`]): the
/// frames begun so far (high half, `crate::frame::current`) and tenths of a
/// second since the start, by [`COARSE_MS`] (the clock itself until that is
/// first moved). Host copies of title memory and host textures note when
/// they were last used with it.
pub(crate) fn moment() -> u64 {
    let ms = match COARSE_MS.load(Ordering::Relaxed) {
        0 => now_ms(),
        ms => ms,
    };
    (crate::frame::current() << 32) | ((ms / 100) & 0xffff_ffff)
}

/// A number no earlier call gave, never 0: what a container of the bind
/// path's takes each time it is emptied (a host list's [`HostList::id`] at
/// its reset), so that a note of the number says "this container, with
/// nothing emptied since", whichever list or state is pooled and used again.
pub(crate) fn fresh_id() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Notes in `used` that it was used at this [`moment`]: stored only where
/// that changes, so that threads binding the same object within a tenth of
/// a second read its line and leave it shared.
pub(crate) fn note_used(used: &std::sync::atomic::AtomicU64) {
    let now = moment();
    if used.load(Ordering::Relaxed) != now {
        used.store(now, Ordering::Relaxed);
    }
}

/// Whether `moment` lies at least `ms` milliseconds and `frames` frames
/// back. Both: at seconds per frame, what every frame uses is not touched
/// for seconds, and at many frames per second not for many frames. (A title
/// that never waits for frames has no frame count: nothing is then idle.)
pub(crate) fn long_ago(moment: u64, ms: u64, frames: u64) -> bool {
    let now = self::moment();
    let tenths = (now & 0xffff_ffff).saturating_sub(moment & 0xffff_ffff);
    (now >> 32).saturating_sub(moment >> 32) >= frames && tenths * 100 >= ms
}

/// Available physical RAM on the host in bytes, from `GlobalMemoryStatusEx`.
pub(crate) fn available_physical_ram() -> Option<u64> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    // SAFETY: plain data the call fills in.
    let mut m: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    m.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    // SAFETY: a sized structure.
    let ok = unsafe { GlobalMemoryStatusEx(&mut m) } != 0;
    ok.then_some(m.ullAvailPhys)
}

/// Effective idle timeout (in milliseconds) for system-RAM caches (loose
/// shadows), scaled down
/// when free physical RAM is low. Never returns less than 2,000 ms.
pub(crate) fn ram_idle_ms(avail_phys: Option<u64>) -> u64 {
    const GIB: u64 = 1024 * 1024 * 1024;
    const NORMAL_MS: u64 = 10_000;
    const MODERATE_MS: u64 = 5_000;
    const HIGH_MS: u64 = 2_000;
    let Some(avail) = avail_phys else {
        return NORMAL_MS;
    };
    if avail < 2 * GIB {
        HIGH_MS
    } else if avail < 4 * GIB {
        MODERATE_MS
    } else {
        NORMAL_MS
    }
}

/// How many references are held on a host object (its COM count): ours
/// all, since the host's views and commands hold none. A buffer or texture
/// with one is held by its owner alone: no descriptor slot keeps it
/// (`HostHeap::kept`) and no list (`HostList::keep`).
pub(crate) fn references(object: &impl Interface) -> u32 {
    type Method = unsafe extern "system" fn(*mut std::ffi::c_void) -> u32;
    let raw = object.as_raw();
    // SAFETY: a live COM object, whose first three methods are those of
    // `IUnknown` (query, add a reference, release one); the pair leaves the
    // count as it was, and the release returns it. The first is not called.
    unsafe {
        let methods = *raw.cast::<*const [Method; 3]>();
        ((*methods)[1])(raw);
        ((*methods)[2])(raw)
    }
}

/// Releases finished allocator leases and held shadows from [`SMALL_LISTS`] and
/// [`COPY_LISTS`], and drops excess idle command lists beyond a steady-state cap.
fn sweep_lists() {
    const KEEP_SMALL: usize = 16;
    const KEEP_COPY: usize = 8;
    let finished = FINISHED.load(Ordering::Acquire);
    // What is let go is dropped after the pool's lock (a lease's drop
    // takes the allocators' lock).
    let mut leases: Vec<crate::allocators::Lease> = Vec::new();
    let mut held = Vec::new();
    let dropped_small: Vec<SmallList> = {
        let mut pool = SMALL_LISTS.lock().unwrap_or_else(|e| e.into_inner());
        let mut kept = 0usize;
        let mut dropped = Vec::new();
        let mut i = 0;
        while i < pool.len() {
            if pool[i].0 <= finished {
                leases.extend(pool[i].1.take());
                held.push(std::mem::take(&mut pool[i].3));
                if kept < KEEP_SMALL {
                    kept += 1;
                    i += 1;
                } else {
                    dropped.push(pool.swap_remove(i));
                }
            } else {
                i += 1;
            }
        }
        dropped
    };
    drop(dropped_small);
    let dropped_copy: Vec<CopyList> = {
        let mut pool = COPY_LISTS.lock().unwrap_or_else(|e| e.into_inner());
        let mut kept = 0usize;
        let mut dropped = Vec::new();
        let mut i = 0;
        while i < pool.len() {
            if pool[i].0 <= finished {
                leases.extend(pool[i].1.take());
                if kept < KEEP_COPY {
                    kept += 1;
                    i += 1;
                } else {
                    dropped.push(pool.swap_remove(i));
                }
            } else {
                i += 1;
            }
        }
        dropped
    };
    drop(dropped_copy);
    drop(held);
    drop(leases);
    // Both full and incremental sweeps reach here, even if heap uploads
    // stop. Their own fence is sufficient while title work is still live.
    if let Some(host) = host_if_initialized() {
        host.reap_heap_uploads();
    }
}

/// Once a second, before a submission starts: lets go of what nothing
/// names any more (copies of windows of title memory).
fn sweep() {
    tick();
    // Staged views, every few frames (`crate::descriptor::stage`).
    crate::descriptor::stage::sweep();
    static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let now = now_ms();
    let last = LAST.load(Ordering::Relaxed);
    if now < last + 1000
        || LAST
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
    {
        return;
    }
    let start = crate::hitch::enabled().then(std::time::Instant::now);
    crate::pipeline::save_lists_soon();
    sweep_lists();
    crate::descriptor::sweep();
    crate::memory::sweep();
    crate::shadow::let_go_idle();
    crate::shadow::trim_staging();
    crate::heapfeed::trim_staging();
    if let Some(h) = host_if_initialized() {
        release_early(h);
    }
    crate::dlssfg::reap();
    crate::rt::sweep();
    crate::resource::reclaim_placed();
    if crate::cardmem::figures().is_some_and(|f| f.used > f.target()) {
        crate::heaps::trim_empty_card();
        trim_spare_scratch();
    }
    if let Some(start) = start {
        crate::hitch::sweep(start.elapsed().as_micros() as u64, None);
    }
}

/// The number of the last submission finished (waited for, or landed).
pub(crate) fn finished() -> u64 {
    FINISHED.load(Ordering::Acquire)
}

/// The number of the last submission started.
pub(crate) fn started() -> u64 {
    STARTED.load(Ordering::Acquire)
}

/// `LARP_NOTE_BUFFERS=1`: whether host objects of 1 MiB or more are
/// logged as they are made and as they go ([`note_buffer`], [`note_texture`]).
fn notes_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("LARP_NOTE_BUFFERS").is_some_and(|v| v == "1"))
}

/// `LARP_NOTE_BUFFERS=1`: a log line for each host buffer of 1 MiB or
/// more as it is made (what it is for, its size, its address on the card),
/// and one as the host destroys it ([`Gone`]), to name the objects whose
/// memory a fault report's address lay in: the report lists every range
/// that ever held the address, with the times it was bound and unbound.
pub(crate) fn note_buffer(what: &'static str, buffer: &ID3D12Resource, size: u64) {
    if size < (1 << 20) || !notes_on() {
        return;
    }
    // SAFETY: a plain query of a buffer.
    let at = unsafe { buffer.GetGPUVirtualAddress() };
    tracing::debug!(what, size, at = format_args!("{at:#x}"), "noted host objects: a buffer made");
    Gone::attach(buffer, what, format!("size={size} at={at:#x}"));
}

/// `LARP_NOTE_BUFFERS=1`: as [`note_buffer`], for a host texture of 1 MiB
/// or more (by the host's allocation size). D3D12 gives a texture no address
/// on the card: the fault report names its range by the image's size, levels
/// and format, so its line gives those.
pub(crate) fn note_texture(what: &'static str, texture: &ID3D12Resource) {
    if !notes_on() {
        return;
    }
    let Some(host) = host() else { return };
    // SAFETY: plain queries of a live texture and the device.
    let (desc, size) = unsafe {
        let desc = texture.GetDesc();
        (desc, host.device.GetResourceAllocationInfo(0, &[desc]).SizeInBytes)
    };
    if size < (1 << 20) {
        return;
    }
    let shape = format!(
        "size={size} {}x{}x{} levels={} format={} flags={:#x}",
        desc.Width, desc.Height, desc.DepthOrArraySize, desc.MipLevels, desc.Format.0, desc.Flags.0
    );
    tracing::debug!(what, "noted host objects: a texture made, {shape}");
    Gone::attach(texture, what, shape);
}

/// What a noted host object was, logged when the host destroys the object:
/// kept as private data of the object, which the host releases when it
/// destroys it, after it gave back the object's memory (vkd3d-proton
/// `d3d12_resource_destroy`, as D3D12 does). A minimal COM object: its first
/// field is the table of `IUnknown`'s three methods.
#[repr(C)]
struct Gone {
    methods: &'static GoneMethods,
    refs: AtomicU32,
    what: &'static str,
    shape: String,
    /// The object, as [`LET_GO`] has it.
    #[cfg(feature = "diagnostics")]
    object: usize,
}

#[repr(C)]
struct GoneMethods {
    query: unsafe extern "system" fn(*mut std::ffi::c_void, *const windows::core::GUID, *mut *mut std::ffi::c_void) -> windows::core::HRESULT,
    add_ref: unsafe extern "system" fn(*mut std::ffi::c_void) -> u32,
    release: unsafe extern "system" fn(*mut std::ffi::c_void) -> u32,
}

/// The key of [`Gone`] in an object's private data.
const GONE_KEY: windows::core::GUID = windows::core::GUID::from_u128(0x5d1c_7a3e_9b42_4f0e_8c61_2a7d_e3b9_0f14);

static GONE_METHODS: GoneMethods = GoneMethods { query: Gone::query, add_ref: Gone::add_ref, release: Gone::release };

impl Gone {
    /// Gives `object` a [`Gone`] that logs `what` and `shape` when the host
    /// destroys it.
    fn attach(object: &ID3D12Resource, what: &'static str, shape: String) {
        Gone::attach_as(object, &GONE_KEY, what, shape);
    }

    /// [`Gone::attach`] under `key`: an object has one `Gone` for each key.
    fn attach_as(object: &ID3D12Resource, key: &windows::core::GUID, what: &'static str, shape: String) {
        let gone = Box::into_raw(Box::new(Gone {
            methods: &GONE_METHODS,
            refs: AtomicU32::new(1),
            what,
            shape,
            #[cfg(feature = "diagnostics")]
            object: object.as_raw() as usize,
        }));
        // SAFETY: a COM object of ours, its first field its method table;
        // the `IUnknown` made here owns the reference it was made with.
        let unknown = unsafe { windows::core::IUnknown::from_raw(gone.cast()) };
        // SAFETY: a plain call on a live object; the host takes a reference
        // of its own.
        if let Err(e) = unsafe { object.SetPrivateDataInterface(key, &unknown) } {
            tracing::warn!(error = %e, what, "noted host objects: one takes no private data; its end is not said");
        }
    }

    unsafe extern "system" fn query(
        this: *mut std::ffi::c_void,
        iid: *const windows::core::GUID,
        out: *mut *mut std::ffi::c_void,
    ) -> windows::core::HRESULT {
        if out.is_null() {
            return windows::Win32::Foundation::E_POINTER;
        }
        // SAFETY: the caller passes an interface id and a place for the answer.
        unsafe {
            if !iid.is_null() && *iid == windows::core::IUnknown::IID {
                Gone::add_ref(this);
                *out = this;
                return windows::Win32::Foundation::S_OK;
            }
            *out = std::ptr::null_mut();
        }
        windows::Win32::Foundation::E_NOINTERFACE
    }

    unsafe extern "system" fn add_ref(this: *mut std::ffi::c_void) -> u32 {
        // SAFETY: a live `Gone`.
        unsafe { &*this.cast::<Gone>() }.refs.fetch_add(1, Ordering::Relaxed) + 1
    }

    unsafe extern "system" fn release(this: *mut std::ffi::c_void) -> u32 {
        // SAFETY: a live `Gone`.
        let left = unsafe { &*this.cast::<Gone>() }.refs.fetch_sub(1, Ordering::AcqRel) - 1;
        if left == 0 {
            // SAFETY: the last reference: made by `Box::into_raw` in `attach`.
            let gone = unsafe { Box::from_raw(this.cast::<Gone>()) };
            #[cfg(feature = "diagnostics")]
            if gone.what == crate::shows::WHAT {
                crate::shows::gone(gone.object, &gone.shape);
                return left;
            }
            tracing::debug!(what = gone.what, "noted host objects: one gone, {}", gone.shape);
            #[cfg(feature = "diagnostics")]
            if gone.what == LET_GO_WHAT {
                let mut let_go = LET_GO.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(map) = let_go.as_mut() {
                    map.remove(&gone.object);
                    LET_GO_N.store(map.len(), Ordering::Relaxed);
                }
            }
        }
        left
    }
}

/// The key of `crate::shows`'s [`Gone`] in an object's private data.
#[cfg(feature = "diagnostics")]
const SHOWN_KEY: windows::core::GUID = windows::core::GUID::from_u128(0x5d1c_7a3e_9b42_4f0e_8c61_2a7d_e3b9_0f16);

/// Diagnostics (`crate::shows`): `object`, written into a descriptor for
/// the first time, tells that record its end, with `shape`.
#[cfg(feature = "diagnostics")]
pub(crate) fn watch_shown(object: &ID3D12Resource, shape: String) {
    Gone::attach_as(object, &SHOWN_KEY, crate::shows::WHAT, shape);
}

/// Diagnostics: the host textures a freed slot's host slot showed when it
/// was made null with the slot still held back from the title's pool
/// (`crate::descriptor::host`, `HostHeap::make_from`; `crate::slotfree`),
/// by the object's address with what was said of it, from that null until
/// the host destroys the texture ([`Gone`] under [`LET_GO_KEY`]). A card
/// fault's dump has named destroyed textures of the sizes such nulls let
/// go, read by a program half a minute after: the lines say whether the
/// null is what ends the texture (who else holds it then), when the host
/// destroys it, and whether a slot is made of it again in between
/// ([`shown_after_let_go`]); named objects carry the null in their name,
/// so a dump says whether its texture is one of these.
#[cfg(feature = "diagnostics")]
static LET_GO: Mutex<Option<FastMap<usize, String>>> = Mutex::new(None);
#[cfg(feature = "diagnostics")]
static LET_GO_N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
#[cfg(feature = "diagnostics")]
const LET_GO_WHAT: &str = "a texture let go at a held slot's null";
/// The key of [`LET_GO`]'s [`Gone`] in a texture's private data.
#[cfg(feature = "diagnostics")]
const LET_GO_KEY: windows::core::GUID = windows::core::GUID::from_u128(0x5d1c_7a3e_9b42_4f0e_8c61_2a7d_e3b9_0f15);

/// Diagnostics ([`LET_GO`]): the host slot `slot` of the title slot at
/// `handle` is made null while the title's pool has not the slot back, and
/// lets go of `texture`, which it showed (the caller holds `texture` by a
/// reference of its own beside the slot's). `others`: the other slots of
/// the heap that keep the texture, how many and the first of them; asked
/// only when something beside the slot holds it, and at most
/// [`LET_GO_LOOKS`] times a frame (it walks the heap's slots).
#[cfg(feature = "diagnostics")]
pub(crate) fn let_go_at_null(texture: &ID3D12Resource, slot: u32, handle: u64, showed: &str, others: impl FnOnce() -> (usize, Vec<u32>)) {
    /// The walks of the heap a frame, and the lines since the start.
    const LET_GO_LOOKS: u64 = 8;
    const LET_GO_SAID: u64 = 4000;
    static LOOKS: Mutex<(u64, u64)> = Mutex::new((u64::MAX, 0));
    static SAID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let raw = texture.as_raw() as usize;
    let frame = crate::frame::current();
    // (The slot's reference and the caller's.)
    let beside = references(texture).saturating_sub(2);
    // SAFETY: a plain query of a live texture.
    let d = unsafe { texture.GetDesc() };
    let shape = format!(
        "{}x{}x{} levels={} format={} flags={:#x}",
        d.Width, d.Height, d.DepthOrArraySize, d.MipLevels, d.Format.0, d.Flags.0
    );
    let slots = if beside == 0 {
        "none looked for".to_string()
    } else {
        let look = {
            let mut looks = LOOKS.lock().unwrap_or_else(|e| e.into_inner());
            if looks.0 != frame {
                *looks = (frame, 0);
            }
            looks.1 += 1;
            looks.1 <= LET_GO_LOOKS
        };
        if look {
            let (n, first) = others();
            format!("{n} {first:?}")
        } else {
            "not looked for (the frame's walks are spent)".to_string()
        }
    };
    let said = format!(
        "slot {slot} at {handle:#x}, frame {frame}, {shape}, object {raw:#x}; it showed {showed}; references beside the slot's {beside} (other slots of the heap, lists, staged views, the texture's owner); other slots that keep it: {slots}"
    );
    let first = {
        let mut let_go = LET_GO.lock().unwrap_or_else(|e| e.into_inner());
        let map = let_go.get_or_insert_with(Default::default);
        let first = map.insert(raw, said.clone()).is_none();
        LET_GO_N.store(map.len(), Ordering::Relaxed);
        first
    };
    if SAID.fetch_add(1, Ordering::Relaxed) < LET_GO_SAID {
        tracing::trace!("freed view slots: a held slot's null lets go of a host texture{}: {said}", if first { "" } else { " (let go by another such null before)" });
    }
    if first {
        name(texture, || format!("let go at null: slot {slot} frame {frame} {shape}"));
        Gone::attach_as(texture, &LET_GO_KEY, LET_GO_WHAT, said);
    }
}

/// Diagnostics ([`LET_GO`]): host slot `slot` is made of `texture`; said
/// if a held slot's null let go of that texture and the host has not
/// destroyed it since.
#[cfg(feature = "diagnostics")]
pub(crate) fn shown_after_let_go(texture: &ID3D12Resource, slot: u32, by: &str) {
    if LET_GO_N.load(Ordering::Relaxed) == 0 {
        return;
    }
    static SAID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let let_go = LET_GO.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(said) = let_go.as_ref().and_then(|map| map.get(&(texture.as_raw() as usize)))
        && SAID.fetch_add(1, Ordering::Relaxed) < 400
    {
        tracing::debug!(
            "freed view slots: slot {slot} is made ({by}) of a host texture a held slot's null let go of (frame {}): {said}",
            crate::frame::current()
        );
    }
}

/// Drops `object` once every submission running now (or currently being
/// prepared on another thread) has finished: at once if none is.
pub(crate) fn retire<T: 'static>(object: T) {
    let mut q = RETIRED.lock().unwrap_or_else(|e| e.into_inner());
    let started = STARTED.load(Ordering::Acquire);
    let finished = FINISHED.load(Ordering::Acquire);
    // Check `preparing` before `started > finished`: in `late` mode submission
    // N can still be in flight while submission N+1 is preparing, so an
    // external retirement must wait for N+1 rather than N.
    if q.preparing && !IN_SWEEP.with(|s| s.get()) {
        RETIREMENTS[1].fetch_add(1, Ordering::Relaxed);
        q.items.push((started + 1, Retired(Box::new(object))));
        return;
    }
    if started > finished {
        RETIREMENTS[1].fetch_add(1, Ordering::Relaxed);
        q.items.push((started, Retired(Box::new(object))));
        return;
    }
    drop(q);
    RETIREMENTS[0].fetch_add(1, Ordering::Relaxed);
    drop(object);
}

/// Drops what waited for submissions up to `finished`.
fn bury(finished: u64) {
    let done: Vec<(u64, Retired)> = {
        let mut q = RETIRED.lock().unwrap_or_else(|e| e.into_inner());
        if q.items.is_empty() {
            return;
        }
        let (done, keep) = std::mem::take(&mut q.items)
            .into_iter()
            .partition(|(at, _)| *at <= finished);
        q.items = keep;
        done
    };
    drop(done);
}

/// Objects [`retire`] dropped at once (no submission was running) and
/// kept until a running submission finished, since the start.
static RETIREMENTS: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// What the layer did to the host's objects lately, newest last (sweeps
/// that let host copies go, pipeline creations and trims): said
/// once when the host device is removed ([`log_removal_context`]), with
/// what the submitting thread and the pipeline workers were doing at that
/// moment. A device the driver removes "internally" names no command, and
/// the pass that happens to notice first names only the view it was at:
/// the three such losses, in three runs, each came within 5 ms of a
/// pipeline creation that no line of the log tied to them.
static TRAIL: Mutex<std::collections::VecDeque<(u64, u32, String)>> = Mutex::new(std::collections::VecDeque::new());
/// The entries kept.
const TRAIL_MOST: usize = 96;

/// Microseconds since the first call.
pub(crate) fn now_us() -> u64 {
    static EPOCH: OnceLock<std::time::Instant> = OnceLock::new();
    EPOCH.get_or_init(std::time::Instant::now).elapsed().as_micros() as u64
}

/// The calling thread, as the log's other lines name threads.
pub(crate) fn thread_id() -> u32 {
    // SAFETY: a plain query.
    unsafe { windows::Win32::System::Threading::GetCurrentThreadId() }
}

/// Notes something done to the host's objects ([`TRAIL`]).
pub(crate) fn trail(what: impl FnOnce() -> String) {
    let entry = (now_us(), thread_id(), what());
    let mut trail = TRAIL.lock().unwrap_or_else(|e| e.into_inner());
    if trail.len() >= TRAIL_MOST {
        trail.pop_front();
    }
    trail.push_back(entry);
}

/// What the submitting thread is doing (0 nothing: between submissions,
/// 1 preparing one, 2 waiting for the card to run it, 3 copying back what
/// it wrote), the lists of that submission, and since when ([`now_us`]).
static SUBMITTING: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];

fn submitting(phase: u64, lists: usize) {
    SUBMITTING[1].store(lists as u64, Ordering::Relaxed);
    SUBMITTING[2].store(now_us(), Ordering::Relaxed);
    SUBMITTING[0].store(phase, Ordering::Release);
}

/// What the submitting thread is doing now and for how long (the stall
/// observer's report, `crate::stall::say`).
pub(crate) fn submitting_now() -> String {
    let phase = match SUBMITTING[0].load(Ordering::Relaxed) {
        0 => "between submissions",
        1 => "preparing a submission",
        2 => "waiting for the card to run a submission",
        _ => "copying back what a submission wrote",
    };
    format!(
        "the submitting thread is {phase} (of {} lists) for {:.1} ms",
        SUBMITTING[1].load(Ordering::Relaxed),
        now_us().saturating_sub(SUBMITTING[2].load(Ordering::Relaxed)) as f64 / 1000.0
    )
}

/// What was going on when the host device went: whether a submission was
/// on the card, the pipeline creations running,
/// and the trail.
pub(crate) fn removal_context() -> String {
    use std::fmt::Write;
    let now = now_us();
    let ms = |at: u64| now.saturating_sub(at) as f64 / 1000.0;
    let phase = SUBMITTING[0].load(Ordering::Relaxed);
    // Submissions sent ahead ([`late`]) run on the card whatever the
    // submitting thread is doing.
    let open = STARTED.load(Ordering::Relaxed).saturating_sub(FINISHED.load(Ordering::Relaxed));
    let card = match (phase, open) {
        (2, _) => String::new(),
        (_, 0) => " (nothing of ours was running on the card)".to_owned(),
        (_, n) => format!(" ({n} submissions started and not finished)"),
    };
    let phase = match phase {
        0 => "between submissions",
        1 => "preparing a submission",
        2 => "waiting for the card to run a submission",
        _ => "copying back what a submission wrote",
    };
    let mut text = format!(
        "the submitting thread was {phase}{card}, of {} lists, for {:.1} ms; {}; objects let go at once {} and after a running submission {}; submissions started {} finished {}",
        SUBMITTING[1].load(Ordering::Relaxed),
        ms(SUBMITTING[2].load(Ordering::Relaxed)),
        crate::pipeline::removal_note(),
        RETIREMENTS[0].load(Ordering::Relaxed),
        RETIREMENTS[1].load(Ordering::Relaxed),
        STARTED.load(Ordering::Relaxed),
        FINISHED.load(Ordering::Relaxed),
    );
    let trail = TRAIL.lock().unwrap_or_else(|e| e.into_inner());
    let _ = write!(text, "; the last {} things done, newest last:", trail.len());
    for (at, thread, what) in trail.iter() {
        let _ = write!(text, "\n  {:.1} ms before, thread {thread}: {what}", ms(*at));
    }
    text
}

/// Whether the host device has been removed (its `GetDeviceRemovedReason`
/// fails); false while there is no device. Makes no device.
pub fn device_removed() -> bool {
    // SAFETY: a plain query.
    host_if_initialized()
        .is_some_and(|host| unsafe { host.device.GetDeviceRemovedReason() }.is_err())
}

/// Says [`removal_context`] in the log, once: called by whoever finds the
/// host device removed. Then the flights still in the line, with their
/// lists' pipelines (those the relay took out of it to land are said
/// where it finds the removal, [`Host::relay_land`]); not waited for if
/// another thread holds the line.
pub fn log_removal_context() {
    static SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if SAID.swap(true, Ordering::Relaxed) {
        return;
    }
    tracing::error!("device removal: {}", removal_context());
    let line = match LINE.try_lock() {
        Ok(line) => line,
        Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => {
            tracing::error!("device removal: the line of flights sent ahead was held by another thread; its flights are not said");
            return;
        }
    };
    let flights = flights_of(&line);
    if !flights.is_empty() {
        say_flights(&flights, "in the line at the removal", 0, true);
    }
}

/// Time spent in submissions since the last frame-rate line, in
/// microseconds: preparing them on the CPU (title memory copies, texture
/// detiling), then waiting for the GPU.
static SUBMISSION_US: [std::sync::atomic::AtomicU64; 2] =
    [std::sync::atomic::AtomicU64::new(0), std::sync::atomic::AtomicU64::new(0)];

/// After submissions: shader-written ranges compared and copied back into
/// title memory (microseconds, bytes that differed), since the last
/// frame-rate line.
static COPY_BACK: [std::sync::atomic::AtomicU64; 2] =
    [std::sync::atomic::AtomicU64::new(0), std::sync::atomic::AtomicU64::new(0)];

/// The card's clock, for the frame line of every run, in microseconds since
/// the last one: how long the card had nothing of ours queued on either
/// host queue; how much of that while the thread that holds the submission
/// lock was working (the card idle behind us: preparing and copying back
/// are done with the card standing); how long that thread stood waiting for
/// the card; how long both host queues had something of ours to run with
/// neither standing at a wait for the other (the card could run both); and
/// per queue how long it stood at a wait for the other ([`card_clock_held`]).
///
/// Every send of lists to a queue is followed by a signal on a fence of the
/// clock's own for that queue ([`Host::card_sent`]). A thread of the clock
/// per queue waits for the newest signal on it and notes the moment the
/// card reached it with nothing newer sent; the next send to that queue
/// ends that queue's idle stretch.
static CARD_CLOCK_US: [std::sync::atomic::AtomicU64; 6] = [const { std::sync::atomic::AtomicU64::new(0) }; 6];

/// Submissions recorded by [`Host::card_sent`] since the last [`card_clock_line`]
/// and whether the clock was active at the previous send (so re-enabling the F9
/// overlay after an inactive gap discards stale `state.none` idle stretches).
static CARD_CLOCK_SAMPLES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static CARD_CLOCK_WAS_ON: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether the card's clock has any consumer (`debug` logging only; the F9 HUD
/// no longer triggers extra GPU queue signals/fences on the presentation path).
fn card_clock_active() -> bool {
    tracing::enabled!(tracing::Level::DEBUG)
}

/// Whether cross-queue wait timing (`CARD_CLOCK_US[3..6]`) has a consumer:
/// shown only in `tracing::debug!`, never in the F9 overlay.
fn card_clock_held_active() -> bool {
    tracing::enabled!(tracing::Level::DEBUG)
}

/// Of the thread that holds the submission lock: the microseconds it has
/// worked so far (preparing, copying back; not its waits for the card), and
/// since when it works now ([`now_us`] plus one; 0: it does not).
static WORKING: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// The thread that holds the submission lock starts (`on`) or stops
/// working; whether it worked until now.
fn working(on: bool) -> bool {
    let now = now_us() + 1;
    let since = WORKING[1].swap(if on { now } else { 0 }, Ordering::SeqCst);
    if since != 0 {
        WORKING[0].fetch_add(now.saturating_sub(since), Ordering::Relaxed);
    }
    if !on {
        crate::frame_thread_idle();
    }
    since != 0
}

/// Whether the submitting thread is currently working (not waiting for the card).
pub(crate) fn submit_working() -> bool {
    WORKING[1].load(Ordering::SeqCst) != 0
}

/// [`WORKING`] as of now: microseconds worked so far.
fn worked() -> u64 {
    let since = WORKING[1].load(Ordering::Relaxed);
    let now = if since != 0 { (now_us() + 1).saturating_sub(since) } else { 0 };
    WORKING[0].load(Ordering::Relaxed) + now
}

/// The thread that holds the submission lock stood waiting for the card
/// from `since` until now ([`CARD_CLOCK_US`]).
fn stood(since: std::time::Instant) {
    CARD_CLOCK_US[2].fetch_add(since.elapsed().as_micros() as u64, Ordering::Relaxed);
}

/// What [`CARD_CLOCK_US`] is measured with.
struct CardClock {
    /// A fence per host queue.
    fences: [ID3D12Fence; 2],
    /// The host's own fence per host queue ([`Host::fences`]), which a
    /// queue's wait for the other names.
    host: [ID3D12Fence; 2],
    state: Mutex<ClockState>,
    /// Per queue: a signal was sent.
    sent: [std::sync::Condvar; 2],
    /// Per queue: a wait for the other queue was put on it.
    waits: [std::sync::Condvar; 2],
}

/// [`CardClock`]'s state.
struct ClockState {
    /// Signals sent so far on each queue's fence.
    sent: [u64; 2],
    /// Per queue, since when the card has reached its last signal (`None`
    /// while something sent to it is not run).
    idle: [Option<std::time::Instant>; 2],
    /// While both are idle: since when, and what [`worked`] said then.
    none: Option<(std::time::Instant, u64)>,
    /// Per queue, the waits for the other queue put on it and not yet
    /// watched, oldest first: the signals sent on its fence before the
    /// wait, and the value of the other queue's host fence it waits for.
    waits: [std::collections::VecDeque<(u64, u64)>; 2],
    /// Per queue: true once its `card_clock_held` consumer is unavailable or
    /// has exited, preventing unbounded growth of `waits[queue]`.
    waits_stopped: [bool; 2],
    /// Per queue, while it stands at a wait for the other queue (what was
    /// sent to it before the wait has run, the other has not reached the
    /// wait's value): since when.
    held: [Option<std::time::Instant>; 2],
    /// While both have something sent and not run and neither stands at a
    /// wait for the other: since when.
    both: Option<std::time::Instant>,
}

impl ClockState {
    fn push_wait(&mut self, queue: usize, before: u64, value: u64) -> bool {
        if self.waits_stopped[queue] {
            return false;
        }
        self.waits[queue].push_back((before, value));
        true
    }

    fn stop_waits(&mut self, queue: usize) {
        self.waits_stopped[queue] = true;
        self.waits[queue].clear();
    }
}

/// After a change of a queue's idle or held time: starts or ends the
/// stretch in which both queues run something ([`ClockState::both`]).
fn clock_both(state: &mut ClockState) {
    let on = (0..2).all(|q| state.idle[q].is_none() && state.held[q].is_none());
    if on {
        state.both.get_or_insert_with(std::time::Instant::now);
    } else if let Some(since) = state.both.take() {
        CARD_CLOCK_US[3].fetch_add(since.elapsed().as_micros() as u64, Ordering::Relaxed);
    }
}

/// Waits for `fence` to reach `value` on this clock thread's auto-reset `event`
/// in 1 s slices, returning `false` if the host GPU device is removed or the
/// wait fails so background `CardClock` threads exit cleanly rather than
/// hanging forever on a removed device.
fn wait_clock_event(event: HANDLE, fence: &ID3D12Fence, value: u64) -> bool {
    // SAFETY: a D3D12 fence is free-threaded.
    let completed = unsafe { fence.GetCompletedValue() };
    if completed == u64::MAX {
        return false;
    }
    if completed >= value {
        return true;
    }
    // SAFETY: the fence and this thread's auto-reset event.
    if unsafe { fence.SetEventOnCompletion(value, event) }.is_err() {
        return false;
    }
    loop {
        // SAFETY: an event owned by this thread.
        match WaitSlice::from_win32(unsafe { WaitForSingleObject(event, 1_000) }) {
            WaitSlice::Signaled => {
                // Removal can also signal an outstanding registration.
                // SAFETY: a plain query of this thread's fence.
                let done = unsafe { fence.GetCompletedValue() };
                return done != u64::MAX && done >= value;
            }
            WaitSlice::TimedOut => {
                // SAFETY: plain queries; do not return `true` while the event
                // may still become signaled, which would leave it set for the
                // next wait.
                if unsafe { fence.GetCompletedValue() } == u64::MAX || device_removed() {
                    return false;
                }
            }
            WaitSlice::Failed(_) => return false,
        }
    }
}

/// The clock's second thread for host queue `queue`: for each wait for the
/// other queue put on it, in order, notes from when the queue stands at
/// the wait (what was sent before it has run) until the other queue has
/// reached the wait's value.
fn card_clock_held(clock: &'static CardClock, queue: usize) {
    // SAFETY: a plain event of our own; intentionally kept open for process
    // lifetime so an outstanding `SetEventOnCompletion` registration can never
    // signal a recycled handle value if this thread exits on removal/error.
    let Ok(event) = (unsafe { CreateEventW(None, false, false, None) }) else {
        clock.state.lock().unwrap_or_else(|e| e.into_inner()).stop_waits(queue);
        return;
    };
    let other = crate::queues::other(queue);
    loop {
        let (before, value) = {
            let mut state = clock.state.lock().unwrap_or_else(|e| e.into_inner());
            let _noted = crate::stall::doing(crate::stall::Doing::Idle, 0);
            loop {
                if let Some(wait) = state.waits[queue].pop_front() {
                    break wait;
                }
                state = clock.waits[queue].wait(state).unwrap_or_else(|e| e.into_inner());
            }
        };
        if !wait_clock_event(event, &clock.fences[queue], before) {
            break;
        }
        // SAFETY: a plain query.
        let other_done = unsafe { clock.host[other].GetCompletedValue() };
        if other_done == u64::MAX {
            break;
        }
        if other_done >= value {
            continue;
        }
        {
            let mut state = clock.state.lock().unwrap_or_else(|e| e.into_inner());
            state.held[queue] = Some(std::time::Instant::now());
            clock_both(&mut state);
        }
        let ok = wait_clock_event(event, &clock.host[other], value);
        let mut state = clock.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(since) = state.held[queue].take() {
            CARD_CLOCK_US[4 + queue].fetch_add(since.elapsed().as_micros() as u64, Ordering::Relaxed);
        }
        clock_both(&mut state);
        if !ok {
            break;
        }
    }
    clock.state.lock().unwrap_or_else(|e| e.into_inner()).stop_waits(queue);
}

// SAFETY: fences (free-threaded) behind a lock.
unsafe impl Send for CardClock {}
// SAFETY: as above.
unsafe impl Sync for CardClock {}

/// The clock's thread for host queue `queue`: waits for the newest signal
/// sent to it and notes when the card got there with nothing newer behind
/// it.
fn card_clock_watch(clock: &'static CardClock, queue: usize) {
    // SAFETY: a plain event of our own; intentionally kept open for process
    // lifetime so an outstanding `SetEventOnCompletion` registration can never
    // signal a recycled handle value if this thread exits on removal/error.
    let Ok(event) = (unsafe { CreateEventW(None, false, false, None) }) else {
        return;
    };
    let other = crate::queues::other(queue);
    let mut seen = 0;
    loop {
        let target = {
            let mut state = clock.state.lock().unwrap_or_else(|e| e.into_inner());
            let _noted = crate::stall::doing(crate::stall::Doing::Idle, 0);
            while state.sent[queue] == seen {
                state = clock.sent[queue].wait(state).unwrap_or_else(|e| e.into_inner());
            }
            state.sent[queue]
        };
        if !wait_clock_event(event, &clock.fences[queue], target) {
            break;
        }
        seen = target;
        let mut state = clock.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.sent[queue] == target && state.idle[queue].is_none() {
            let now = std::time::Instant::now();
            state.idle[queue] = Some(now);
            clock_both(&mut state);
            if state.idle[other].is_some() {
                state.none = Some((now, worked()));
            }
        }
    }
}

/// Presents sent ahead ([`late`]), since the last frame-rate line: how many
/// earlier ones the card had not finished at each, how long the swap
/// chain's `Present` took, and how long after that call the present's own
/// flight landed (the card had copied the frame to the back buffer). For
/// the question of how far the title's frames run ahead of the picture.
#[derive(Default)]
struct PresentsAhead {
    /// Presents in the air by the submission they flew as, and when their
    /// `Present` returned.
    flying: std::collections::VecDeque<(u64, std::time::Instant)>,
    presents: u64,
    /// Earlier presents in the air at a present: summed, the most.
    air: (u64, u64),
    /// `Present` calls, microseconds: summed, the longest.
    call: (u64, u64),
    /// From `Present` returning to the flight landing, microseconds:
    /// landings, summed, the longest.
    land: (u64, u64, u64),
}

static PRESENTS_AHEAD: Mutex<Option<PresentsAhead>> = Mutex::new(None);

fn presents_ahead() -> std::sync::MutexGuard<'static, Option<PresentsAhead>> {
    PRESENTS_AHEAD.lock().unwrap_or_else(|e| e.into_inner())
}

/// A present sent ahead as submission `flown`, with `air` earlier ones not
/// finished, whose `Present` took `call`.
fn present_ahead(flown: u64, air: u64, call: std::time::Duration) {
    let mut p = presents_ahead();
    let p = p.get_or_insert_with(PresentsAhead::default);
    let us = call.as_micros() as u64;
    p.presents += 1;
    p.air = (p.air.0 + air, p.air.1.max(air));
    p.call = (p.call.0 + us, p.call.1.max(us));
    p.flying.push_back((flown, std::time::Instant::now()));
}

/// Submissions up to `last` have landed: the presents among them.
fn presents_landed(last: u64) {
    let mut p = presents_ahead();
    let Some(p) = p.as_mut() else { return };
    while let Some(&(flown, since)) = p.flying.front() {
        if flown > last {
            break;
        }
        p.flying.pop_front();
        let us = since.elapsed().as_micros() as u64;
        p.land = (p.land.0 + 1, p.land.1 + us, p.land.2.max(us));
    }
}

/// For the frame-rate line: [`PresentsAhead`].
fn presents_ahead_line() {
    let mut p = presents_ahead();
    let Some(p) = p.as_mut() else { return };
    if p.presents == 0 {
        return;
    }
    let n = p.presents as f64;
    tracing::debug!(
        "presents sent ahead: {} since the last line; earlier presents the card had not finished at each: {:.2} on \
         average, {} at most; the swap chain's Present call {:.2} ms on average, {:.1} ms the longest; from that call \
         to the present's flight landing {:.1} ms on average, {:.1} ms the longest ({} landed)",
        p.presents,
        p.air.0 as f64 / n,
        p.air.1,
        p.call.0 as f64 / n / 1000.0,
        p.call.1 as f64 / 1000.0,
        if p.land.0 == 0 { 0.0 } else { p.land.1 as f64 / p.land.0 as f64 / 1000.0 },
        p.land.2 as f64 / 1000.0,
        p.land.0,
    );
    (p.presents, p.air, p.call, p.land) = (0, (0, 0), (0, 0), (0, 0, 0));
}

/// For the frame-rate line: [`CARD_CLOCK_US`] per frame, `ms` being the
/// frame's time. Returns the card's busy share by this count, in percent, or
/// `NaN` when the clock is gated off or has not yet sampled a submission.
fn card_clock_line(frames: f64, ms: f64) -> f64 {
    if !card_clock_active() {
        CARD_CLOCK_WAS_ON.store(false, Ordering::Relaxed);
        CARD_CLOCK_SAMPLES.store(0, Ordering::Relaxed);
        for c in &CARD_CLOCK_US {
            c.store(0, Ordering::Relaxed);
        }
        return f64::NAN;
    }
    let samples = CARD_CLOCK_SAMPLES.swap(0, Ordering::Relaxed);
    let [idle, behind, stood, both, graphics, compute] =
        CARD_CLOCK_US.each_ref().map(|c| c.swap(0, Ordering::Relaxed) as f64 / 1000.0 / frames);
    if samples == 0 {
        return f64::NAN;
    }
    let busy = if ms > 0.0 { (100.0 * (1.0 - idle / ms)).clamp(0.0, 100.0) } else { 0.0 };
    tracing::debug!(
        "the card's clock per frame: nothing of ours queued {idle:.1} ms (the card about {:.0}% busy by this count), \
         {behind:.1} ms of that while the submitting thread was working (the card idle behind us), the rest while the title \
         had not submitted; the submitting thread stood waiting for the card {stood:.1} ms; both host queues had \
         something of ours to run, neither standing at a wait for the other, {both:.1} ms; standing at a wait for \
         the other queue: the graphics queue {graphics:.1} ms, the compute queue {compute:.1} ms",
        busy
    );
    busy
}

/// Of the preparing: title memory copies (microseconds, bytes), since the
/// last frame-rate line.
pub(crate) static PREPARING: [std::sync::atomic::AtomicU64; 2] = [
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
];

/// Host buffers made since the start, as (count, bytes): in the upload heap
/// (staging, list scratch), shared with the processor (host copies of title
/// memory) and the graphics card's own (indirect arguments, twins' copies).
/// For the memory line: against what is alive, they show what was let go.
pub(crate) static MADE: [std::sync::atomic::AtomicU64; 6] = [const { std::sync::atomic::AtomicU64::new(0) }; 6];

/// What of that is alive now, for the memory line (`MADE` counts what was
/// ever made: 42,607 upload buffers, 77.9 GB, in five minutes of one run,
/// and nothing said how many were alive): host lists; the lists' scratch
/// chunks and their bytes; of those, the chunks no list holds (kept for the
/// next list, [`Spare`]) and their bytes; chunks taken from those kept
/// instead of made, since the start; and the lists' other upload buffers
/// (texture data copied from buffers, scratch too big for a chunk) and
/// their bytes.
pub(crate) static ALIVE: [std::sync::atomic::AtomicU64; 8] = [const { std::sync::atomic::AtomicU64::new(0) }; 8];

/// About host lists, for the memory line: lists made by the host since the
/// start; preludes made (a list's second list, for its prelude or its list
/// behind, made when it first needs one, [`HostList::prelude`]); and, in
/// diagnostics builds, the bytes the process's private memory grew by while
/// lists were being made
/// (what a list costs: host objects with the driver's command memory; 631
/// lists were alive in one run, each with a prelude it may never use).
/// Then the lists alive that were never reset since they were made: the
/// host sides of title lists the title made and has not used (a host list
/// cost 0.68 MB of private memory in one run: 431 MB for the 632 the title
/// makes at its start).
pub(crate) static LISTS: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// The process's private bytes (around the making of lists).
#[cfg(feature = "diagnostics")]
pub(crate) fn private_bytes() -> u64 {
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut c = PROCESS_MEMORY_COUNTERS {
        cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..Default::default()
    };
    // SAFETY: our own process and a sized structure.
    unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) };
    c.PagefileUsage as u64
}

impl Host {
    /// Static info about the host adapter (cached once at device creation).
    pub(crate) fn adapter_info(&self) -> Option<&AdapterInfo> {
        self.adapter_info.as_ref()
    }
}

/// Total installed physical RAM in bytes (`GlobalMemoryStatusEx`), or 0 on failure.
pub(crate) fn total_memory() -> u64 {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut mem = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: plain query with initialized dwLength.
    if unsafe { GlobalMemoryStatusEx(&raw mut mem) } != 0 {
        mem.ullTotalPhys
    } else {
        0
    }
}

/// Host Windows `(major, minor, build)` version from `ntdll!RtlGetVersion`.
pub(crate) fn windows_version() -> Option<(u32, u32, u32)> {
    use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
    #[repr(C)]
    struct OsVersionInfoW {
        size: u32,
        major: u32,
        minor: u32,
        build: u32,
        platform_id: u32,
        csd: [u16; 128],
    }
    type RtlGetVersionFn = unsafe extern "system" fn(*mut OsVersionInfoW) -> i32;
    // SAFETY: ntdll is always loaded; plain query into zeroed struct.
    unsafe {
        let ntdll = GetModuleHandleA(c"ntdll.dll".as_ptr().cast());
        if ntdll.is_null() {
            return None;
        }
        let proc = GetProcAddress(ntdll, c"RtlGetVersion".as_ptr().cast())?;
        let rtl: RtlGetVersionFn = std::mem::transmute(proc);
        let mut info: OsVersionInfoW = std::mem::zeroed();
        info.size = size_of::<OsVersionInfoW>() as u32;
        if rtl(&raw mut info) == 0 && info.major > 0 {
            Some((info.major, info.minor, info.build))
        } else {
            None
        }
    }
}

/// System-wide CPU utilization percent since the previous call (`GetSystemTimes`).
/// Zero-overhead (~5 us), intended to be called once per second.
pub(crate) fn cpu_usage_percent() -> Option<f32> {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::GetSystemTimes;
    static PREV: Mutex<Option<(u64, u64)>> = Mutex::new(None);
    let to_u64 = |ft: FILETIME| (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime);
    let (mut idle, mut kernel, mut user) = (
        FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 },
        FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 },
        FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 },
    );
    // SAFETY: plain OS query into stack FILETIMEs.
    if unsafe { GetSystemTimes(&raw mut idle, &raw mut kernel, &raw mut user) } == 0 {
        return None;
    }
    let idle_now = to_u64(idle);
    let total_now = to_u64(kernel).saturating_add(to_u64(user));
    let mut prev = PREV.lock().unwrap_or_else(|e| e.into_inner());
    let out = prev.and_then(|(idle_prev, total_prev)| {
        let dt = total_now.saturating_sub(total_prev);
        if dt == 0 {
            return None;
        }
        let di = idle_now.saturating_sub(idle_prev);
        let busy = dt.saturating_sub(di) as f64 / dt as f64 * 100.0;
        Some(busy.clamp(0.0, 100.0) as f32)
    });
    *prev = Some((idle_now, total_now));
    out
}

/// Reads system RAM type + configured MT/s from SMBIOS Type 17 via
/// `GetSystemFirmwareTable('RSMB', 0, ...)` (works on native Windows without admin).
pub(crate) fn smbios_ram_speed() -> Option<String> {
    use windows_sys::Win32::System::SystemInformation::GetSystemFirmwareTable;
    const RSMB: u32 = u32::from_be_bytes(*b"RSMB");
    // SAFETY: two-call buffer size query then read into exact-sized Vec.
    let size = unsafe { GetSystemFirmwareTable(RSMB, 0, std::ptr::null_mut(), 0) };
    if size < 16 || size > 4 * 1024 * 1024 {
        return None;
    }
    let mut buf = vec![0u8; size as usize];
    // SAFETY: `buf` has `size` writable bytes.
    let got = unsafe { GetSystemFirmwareTable(RSMB, 0, buf.as_mut_ptr().cast(), size) };
    if got < 16 {
        return None;
    }
    // RawSMBIOSData header is 8 bytes, followed by SMBIOS structures.
    let data = &buf[8..got as usize];
    let mut i = 0usize;
    let mut best_type: Option<&'static str> = None;
    let mut best_speed: u32 = 0;
    while i + 4 <= data.len() {
        let kind = data[i];
        let len = usize::from(data[i + 1]);
        if len < 4 || i + len > data.len() {
            break;
        }
        if kind == 17 && len >= 0x17 {
            let mem_size = u16::from_le_bytes([data[i + 0x0C], data[i + 0x0D]]);
            if mem_size != 0 && mem_size != 0xFFFF {
                let mem_type = match data[i + 0x12] {
                    0x18 => Some("DDR3"),
                    0x1A => Some("DDR4"),
                    0x1E => Some("LPDDR4"),
                    0x22 => Some("DDR5"),
                    0x23 => Some("LPDDR5"),
                    _ => None,
                };
                let speed = if len >= 0x22 {
                    let cfg = u16::from_le_bytes([data[i + 0x20], data[i + 0x21]]);
                    if cfg != 0 && cfg != 0xFFFF {
                        u32::from(cfg)
                    } else {
                        u32::from(u16::from_le_bytes([data[i + 0x15], data[i + 0x16]]))
                    }
                } else {
                    u32::from(u16::from_le_bytes([data[i + 0x15], data[i + 0x16]]))
                };
                if speed > best_speed && speed <= 20_000 {
                    best_speed = speed;
                    best_type = mem_type.or(best_type);
                } else if best_type.is_none() {
                    best_type = mem_type;
                }
            }
        }
        // Skip string-set terminator (double NUL).
        let mut next = i + len;
        while next + 1 < data.len() && !(data[next] == 0 && data[next + 1] == 0) {
            next += 1;
        }
        i = next + 2;
        if kind == 127 {
            break;
        }
    }
    match (best_type, best_speed) {
        (Some(t), s) if s > 0 => Some(format!("{t}-{s}")),
        (None, s) if s > 0 => Some(format!("DDR-{s}")),
        (Some(t), 0) => Some(t.to_owned()),
        _ => None,
    }
}

/// What the process's private memory uses in the host's RAM now, bytes:
/// the private working set where the system gives it
/// (`PROCESS_MEMORY_COUNTERS_EX2`, Windows 10 22H2 on); a system that
/// fills only the short form leaves the field 0, or refuses the longer
/// one, and the private bytes stand in: an older Windows, and Wine, whose
/// private bytes are the anonymous memory resident or swapped out, so the
/// same thing already.
pub(crate) fn private_resident() -> u64 {
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    /// `PROCESS_MEMORY_COUNTERS_EX2`: `cb`, the page faults, six sizes
    /// (the working set's and the quotas'), `PagefileUsage`, its peak and
    /// `PrivateUsage`, `PrivateWorkingSetSize`, `SharedCommitUsage`.
    #[repr(C)]
    #[derive(Default)]
    struct Counters {
        cb: u32,
        _page_faults: u32,
        _before: [usize; 6],
        pagefile: usize,
        _between: [usize; 2],
        private_working_set: usize,
        _shared_commit: u64,
    }
    let mut c = Counters { cb: size_of::<Counters>() as u32, ..Default::default() };
    // SAFETY: our own process; the structure begins as the short form does
    // and `cb` says its whole size, which is what the call may fill.
    let filled = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), (&raw mut c).cast(), c.cb) } != 0;
    if filled && c.private_working_set != 0 {
        return c.private_working_set as u64;
    }
    // The short form, which every system fills.
    c = Counters { cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32, ..Default::default() };
    // SAFETY: as above; the short form is the structure's beginning, up
    // to the peak of `PagefileUsage`.
    unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), (&raw mut c).cast(), c.cb) };
    c.pagefile as u64
}

/// What the runtime does when the host GPU fails for good: report it like a
/// crash and end the run. The console has no such state, and carrying on
/// draws nothing at seconds per frame.
static ON_FAILURE: OnceLock<fn(&str) -> !> = OnceLock::new();

/// Sets what a host GPU failure does (the runtime's crash report).
pub fn on_failure(report: fn(&str) -> !) {
    let _ = ON_FAILURE.set(report);
}

/// What the runtime prints with the diagnostics report, after the GPU side's
/// lines (`larp-hle`: the storage module's counts, the settings
/// manager's update), in the order they were added.
static ON_REPORT: Mutex<Vec<fn()>> = Mutex::new(Vec::new());

/// Adds to what the runtime prints with each diagnostics report.
pub fn on_report(report: fn()) {
    ON_REPORT.lock().unwrap_or_else(|e| e.into_inner()).push(report);
}

/// What the runtime prints with each report in every build, release too
/// (`larp-hle` gameinput's line).
static ON_EVERY_REPORT: OnceLock<fn()> = OnceLock::new();

/// Sets what the runtime prints with each report, in every build.
pub fn on_every_report(report: fn()) {
    let _ = ON_EVERY_REPORT.set(report);
}

/// What each of the layer's threads that does a frame's work beside the
/// title's threads calls first (`larp-hle`'s placement: binds it where
/// the title's threads run).
static ON_FRAME_THREAD: OnceLock<fn()> = OnceLock::new();

/// Sets what each of the layer's frame threads calls first.
pub fn on_frame_thread(start: fn()) {
    let _ = ON_FRAME_THREAD.set(start);
}

/// Called first by each of the layer's frame threads: the relay, its
/// helper and the lander, the memory value watcher, the shadow refresh
/// workers, the first texture thread, the frame pacer. The layer's other
/// threads (pipeline compiles, writers, watchers, the window) do not call
/// it.
pub(crate) fn frame_thread() {
    if let Some(start) = ON_FRAME_THREAD.get() {
        start();
    }
}

/// What each of the layer's heavy background worker threads (pipeline
/// compiles, cache writers, cache GC) calls first (`larp-hle`'s placement:
/// offloads it to the secondary CCD / efficiency cores when present).
static ON_BACKGROUND_THREAD: OnceLock<fn()> = OnceLock::new();

/// Sets what each of the layer's heavy background worker threads calls first.
pub fn on_background_thread(start: fn()) {
    let _ = ON_BACKGROUND_THREAD.set(start);
}

/// Called first by each heavy background worker thread of `larp-gpu`.
pub(crate) fn background_thread() {
    if let Some(start) = ON_BACKGROUND_THREAD.get() {
        start();
    }
}

/// Hooks called around host D3D12 device and command-queue creation so Linux/Proton
/// `vkd3d-proton` / Vulkan driver threads do not inherit a CCD0-only thread affinity
/// from a bound title thread.
static ON_DRIVER_INIT: OnceLock<(fn() -> usize, fn(usize))> = OnceLock::new();

/// Registers the enter/exit affinity scope callbacks around host D3D12 device and
/// queue creation.
pub fn on_driver_init(enter: fn() -> usize, exit: fn(usize)) {
    let _ = ON_DRIVER_INIT.set((enter, exit));
}

struct DriverInitGuard {
    prev: usize,
}

impl DriverInitGuard {
    fn enter() -> Self {
        let prev = ON_DRIVER_INIT.get().map_or(0, |(enter, _)| enter());
        Self { prev }
    }
}

impl Drop for DriverInitGuard {
    fn drop(&mut self) {
        if self.prev != 0
            && let Some((_, exit)) = ON_DRIVER_INIT.get()
        {
            exit(self.prev);
        }
    }
}

/// A thread has claimed the run's failure report ([`claim_failure`]).
static FAILING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Claims the run's one failure report; false if another thread has it
/// (and is ending the run: it may wait for vkd3d-proton's fault report
/// first, [`fail_claimed`]).
fn claim_failure() -> bool {
    FAILING.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_ok()
}

/// Claim before collecting DRED or logging flights, even on submission
/// paths that already have the lists at hand. A second failure can hold a
/// lock the reporter needs. Allow its 6 s fault dump, then end the process
/// without trying to acquire the same locks or issuing a second report.
fn claim_or_wait() {
    if !claim_failure() {
        std::thread::sleep(std::time::Duration::from_secs(10));
        std::process::abort();
    }
}

/// Ends the run on a host GPU failure, matching DRED to the active
/// synchronous submission or the flights in LINE.
pub(crate) fn fail(what: std::fmt::Arguments) -> ! {
    claim_or_wait();
    fail_claimed(what, if dred_on() { DredSource::active() } else { DredSource::Skip })
}

/// Only the command list's identity and its recording are needed to
/// match breadcrumbs. The stall thread never borrows a submitting thread's
/// HostList or dereferences the command list address.
struct DredRun {
    list: usize,
    pipelines: Arc<Mutex<std::collections::BTreeSet<String>>>,
    notes: Arc<Mutex<Vec<Note>>>,
}

impl HostList {
    fn dred_run(&self) -> DredRun {
        DredRun {
            list: self.list.as_raw() as usize,
            pipelines: self.pipelines.clone(),
            notes: self.notes.clone(),
        }
    }
}

/// One synchronous submission at a time under Host::submitted. Publish
/// all groups before sending any of them and clear before lists can be
/// recycled. The watcher need not acquire the submission lock or LINE.
static SYNC_RUNS: Mutex<Vec<DredRun>> = Mutex::new(Vec::new());

struct SyncRuns;

impl SyncRuns {
    fn publish(runs: &[&HostList]) -> Self {
        let mut active = SYNC_RUNS.lock().unwrap_or_else(|e| e.into_inner());
        active.extend(runs.iter().map(|r| r.dred_run()));
        Self
    }
}

impl Drop for SyncRuns {
    fn drop(&mut self) {
        SYNC_RUNS.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }
}

/// Flights sent ahead were settled before the synchronous submission.
/// Keep all its lists for DRED, even when timing one at a time: removal
/// can signal an earlier group's fence and only surface in the next group.
fn fail_sync(runs: &[&HostList], what: std::fmt::Arguments) -> ! {
    claim_or_wait();
    fail_claimed(what, DredSource::Synchronous(runs.iter().map(|r| r.dred_run()).collect()))
}

enum DredSource {
    Line,
    Synchronous(Vec<DredRun>),
    Skip,
}

impl DredSource {
    /// Called only by the winning reporter. Take the recording and
    /// release the lock before querying DRED or logging any flights.
    fn active() -> Self {
        let runs = std::mem::take(&mut *SYNC_RUNS.lock().unwrap_or_else(|e| e.into_inner()));
        if runs.is_empty() { Self::Line } else { Self::Synchronous(runs) }
    }
}

/// [`fail`], by the thread that claimed the report ([`claim_failure`]).
fn fail_claimed(what: std::fmt::Arguments, dred: DredSource) -> ! {
    let mut text = what.to_string();
    let mut removed = false;
    if let Some(host) = host_if_initialized() {
        // SAFETY: a plain query.
        if let Err(e) = unsafe { host.device.GetDeviceRemovedReason() } {
            removed = true;
            text.push_str(&format!("; device removed: {e}"));
            match dred {
                DredSource::Synchronous(runs) => {
                    for (n, run) in runs.iter().enumerate() {
                        let pipelines = run.pipelines.lock().unwrap_or_else(|e| e.into_inner()).clone();
                        tracing::error!("the submission at the removal, list {n} of {}: pipelines {pipelines:?}", runs.len());
                    }
                    text.push_str(&host.removal_data(&runs));
                    text.push_str(&last_notes(&runs));
                }
                DredSource::Line => text.push_str(&host.removal_data_in_line()),
                DredSource::Skip => {}
            }
            log_removal_context();
        }
        match host.log_messages() {
            Some(first) => text.push_str(&format!("; debug layer: {first}")),
            None if host.messages.is_none() => text.push_str(
                "; no debug layer messages (LARP_D3D12_DEBUG=1, where the D3D12 has the layer; \
                 vkd3d-proton has none, and reports a fault in its own log with VKD3D_CONFIG=fault and \
                 VKD3D_DEBUG=err)",
            ),
            None => {}
        }
    }
    tracing::error!("{text}");
    // The card driver's dump of the fault, if Aftermath is on: written by
    // a thread of the driver's, which the end of the process would cut off.
    #[cfg(feature = "aftermath")]
    if removed {
        crate::aftermath::wait_dump();
    }
    // vkd3d-proton marks the device removed before it writes its fault
    // report (up to 5 s to see the loss, 1 s for the driver's report: its
    // `device.c`, `d3d12_device_report_fault`); ending the process at once
    // would cut the report off.
    if removed && let Some(config) = vkd3d_reports_faults() {
        tracing::error!("device removal: the process ends in 6 s, after vkd3d-proton's fault report (VKD3D_CONFIG={config})");
        std::thread::sleep(std::time::Duration::from_secs(6));
    }
    match ON_FAILURE.get() {
        Some(report) => report(&text),
        None => std::process::abort(),
    }
}

/// `VKD3D_CONFIG`, if it asks vkd3d-proton for its fault report or its
/// breadcrumbs (`fault`, `breadcrumbs`, `breadcrumbs_sync`,
/// `breadcrumbs_trace`: whole names between commas or semicolons, as it
/// reads them).
fn vkd3d_reports_faults() -> Option<String> {
    let config = std::env::var("VKD3D_CONFIG").ok()?;
    config
        .split([',', ';'])
        .any(|o| o == "fault" || o == "breadcrumbs" || o == "breadcrumbs_sync" || o == "breadcrumbs_trace")
        .then_some(config)
}

/// Why `device` was removed; `None` while it works.
fn removal_reason(device: &ID3D12Device) -> Option<windows::core::Error> {
    // SAFETY: a plain query; a D3D12 device is free-threaded.
    unsafe { device.GetDeviceRemovedReason() }.err()
}

/// Ends the run if the host device is gone, as the stall watcher looks
/// while no frame begins ([`crate::stall`]); never makes the device. A GPU
/// reset (a TDR) while nothing of ours is in flight (the line empty, the
/// submitting thread between submissions) is found by no submission and
/// no landing: the title then waits on a fence that never moves, and its
/// own 30 s watchdog ends the run with a write to address 0 and nothing
/// said. Here the removal is said with its reason, the line's flights and
/// the device-removed data.
pub(crate) fn end_if_removed(stalled: std::time::Duration) {
    let Some(host) = host_if_initialized() else { return };
    if FAILING.load(Ordering::Acquire) || removal_reason(&host.device).is_none() {
        return;
    }
    // Claimed before the report is gathered: a submission or landing that
    // finds the removal meanwhile waits in `fail` instead of reporting too.
    if !claim_failure() {
        return;
    }
    fail_claimed(
        format_args!("host GPU device removed while no frame began for {:.1} s", stalled.as_secs_f64()),
        DredSource::active(),
    );
}

#[cfg(test)]
mod removal_tests {
    use super::*;

    /// A device of its own on WARP (none shared with the run's host), so
    /// removing it leaves every other test's device alone.
    fn warp_device() -> ID3D12Device {
        // SAFETY: plain creation calls; the out pointer is a local.
        unsafe {
            let factory: IDXGIFactory4 = CreateDXGIFactory1().expect("DXGI factory");
            let adapter: IDXGIAdapter = factory.EnumWarpAdapter().expect("WARP adapter");
            let mut device: Option<ID3D12Device> = None;
            D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut device).expect("WARP device");
            device.expect("WARP device")
        }
    }

    /// Ignored by default: Wine's D3D12 has no WARP adapter to make the
    /// device on (`cargo test -- --ignored` on Windows runs it).
    #[test]
    #[ignore = "needs a D3D12 WARP device"]
    fn a_removed_device_is_seen_and_a_working_one_is_not() {
        let device = warp_device();
        assert!(removal_reason(&device).is_none(), "a fresh device reads as removed");
        // SAFETY: the device is this test's own; removing it is the point.
        unsafe { device.cast::<ID3D12Device5>().expect("ID3D12Device5").RemoveDevice() };
        let reason = removal_reason(&device).expect("a removed device reads as working");
        assert_eq!(reason.code(), DXGI_ERROR_DEVICE_REMOVED);
    }
}

/// The host GPU, created on first use by [`host`]; `None` without one (a
/// run then behaves as before: nothing executes).
static HOST: OnceLock<Option<Host>> = OnceLock::new();

/// The host GPU if [`host`] has made it (or found none); never makes it.
pub(crate) fn host_if_initialized() -> Option<&'static Host> {
    HOST.get().and_then(Option::as_ref)
}

// Dedicated uploads are normally retired against a started submission. Early
// fed-heap copies have no started submission yet, so both endpoints are held
// until the copy fence passes the value signalled behind them (adapted from
// `larpcity/larp` `#6200`, GPL-3.0-or-later).
type EarlyBuffers = (u64, Vec<ID3D12Resource>);
static EARLY_BUFFERS: Mutex<Vec<EarlyBuffers>> = Mutex::new(Vec::new());

fn release_early(host: &Host) {
    // SAFETY: query only, with the host fence alive. Entries are appended in
    // strictly non-decreasing `copy_sent` order under `host.submitted`.
    let completed = unsafe { host.copy_fence.GetCompletedValue() };
    if completed == u64::MAX {
        fail(format_args!("the host device was removed while querying the copy fence"));
    }
    let expired: Vec<_> = {
        let mut held = EARLY_BUFFERS.lock().unwrap_or_else(|e| e.into_inner());
        let ready = held.partition_point(|(at, _)| *at <= completed);
        held.drain(..ready).collect()
    };
    drop(expired);
}

#[derive(Default)]
struct EarlySkips {
    busy: std::sync::atomic::AtomicU64,
    live: std::sync::atomic::AtomicU64,
}

static EARLY_SKIPS: Mutex<Vec<std::sync::Arc<EarlySkips>>> = Mutex::new(Vec::new());

thread_local! {
    static EARLY_FEED_SKIPS: std::sync::Arc<EarlySkips> = {
        let counts = std::sync::Arc::new(EarlySkips::default());
        EARLY_SKIPS.lock().unwrap_or_else(|e| e.into_inner()).push(counts.clone());
        counts
    };
}

fn take_early_skips() -> [u64; 2] {
    let mut total = [0; 2];
    EARLY_SKIPS.lock().unwrap_or_else(|e| e.into_inner()).retain(|counts| {
        let active = std::sync::Arc::strong_count(counts) > 1;
        total[0] += counts.busy.swap(0, Ordering::Relaxed);
        total[1] += counts.live.swap(0, Ordering::Relaxed);
        active
    });
    total
}

/// Sends queued fed-heap uploads early when the submission lock is free.
/// Only async-sync can order an early send behind live title submissions.
pub(crate) fn heap_early(minimum: u64) {
    if let Some(host) = host_if_initialized() {
        host.try_feed_early(|number| crate::heapfeed::take_for_send(number, minimum));
    }
}

impl Host {
    fn try_feed_early(
        &self,
        take: impl FnOnce(u64) -> Option<(Vec<crate::heapfeed::Queued>, ID3D12Resource)>,
    ) {
        let Ok(_lock) = self.submitted.try_lock() else {
            EARLY_FEED_SKIPS.with(|c| c.busy.fetch_add(1, Ordering::Relaxed));
            return;
        };
        // COPY, async and async-all defer to the normal overlapping drain
        // while older submissions are live. Only the serialized control
        // waits on both title queues, so it can safely send early here.
        let prior = started();
        if prior > finished() && !self.async_heap_sync_enabled() {
            EARLY_FEED_SKIPS.with(|c| c.live.fetch_add(1, Ordering::Relaxed));
            return;
        }
        let number = prior + 1;
        let Some((queued, buffer)) = take(number) else { return };
        if self.async_heap_send(number, &queued, &buffer) {
            return;
        }
        let copies: Vec<CopyUp> = queued
            .iter()
            .map(|q| CopyUp {
                class: CopyClass::Heap,
                to: buffer.clone(),
                from: q.buffer.clone(),
                offset: q.offset,
                at: q.at,
                len: q.len,
            })
            .collect();
        self.copy_send(number, &copies);
        self.signal_copies();
        let value = self.copy_sent.load(Ordering::Acquire);
        let mut held = vec![buffer];
        held.extend(queued.into_iter().filter(|q| q.arena.is_none()).map(|q| q.buffer));
        EARLY_BUFFERS.lock().unwrap_or_else(|e| e.into_inner()).push((value, held));
        drop(_lock);
        release_early(self);
    }
}

/// The host GPU, created on first use; `None` without one (a run then
/// behaves as before: nothing executes).
pub(crate) fn host() -> Option<&'static Host> {
    HOST.get_or_init(|| match create() {
        Ok(host) => Some(host),
        Err(e) => {
            tracing::error!(error = %e, "host device: no D3D12 device; command lists will not run");
            None
        }
    })
    .as_ref()
}

fn create() -> windows::core::Result<Host> {
    // Before the device: vkd3d-proton reads its options when it is made.
    crate::pipeline::prepare_host();
    // And PIX's capture libraries hook its making.
    crate::pix::load();
    // And NVIDIA's Aftermath takes no device made before it was enabled.
    #[cfg(feature = "aftermath")]
    crate::aftermath::enable();
    // And NVIDIA's driver applies this program's profile to the process,
    // which has the shader heap setting from here on.
    crate::nvprofile::apply();
    // SAFETY: plain D3D12 object creation with valid descriptions.
    unsafe {
        // The debug layer under its switch, in every build: a fault that
        // shows only at a release build's frame times is looked for there.
        let debug = std::env::var_os("LARP_D3D12_DEBUG").is_some();
        if debug {
            let mut layer: Option<ID3D12Debug> = None;
            match D3D12GetDebugInterface(&mut layer) {
                Ok(()) => layer.iter().for_each(|l| l.EnableDebugLayer()),
                Err(e) => tracing::warn!(error = %e, "D3D12 debug layer: not available (LARP_D3D12_DEBUG)"),
            }
            // GPU-based validation (`LARP_D3D12_GBV`): out-of-range
            // descriptor heap indices and the like become messages naming
            // the command instead of page faults. Without state tracking
            // (directly indexed textures are not transitioned).
            if std::env::var_os("LARP_D3D12_GBV").is_some()
                && let Some(l) = &layer
            {
                if let Ok(d1) = l.cast::<ID3D12Debug1>() {
                    d1.SetEnableGPUBasedValidation(true);
                }
                if let Ok(d2) = l.cast::<ID3D12Debug2>() {
                    d2.SetGPUBasedValidationFlags(
                        D3D12_GPU_BASED_VALIDATION_FLAGS_DISABLE_STATE_TRACKING,
                    );
                }
                tracing::debug!("D3D12 debug layer: GPU-based validation on (LARP_D3D12_GBV)");
            }
        }
        // Device-removed data (the command that faulted, the faulting
        // address), read when the device is removed.
        if dred_on() {
            let mut dred: Option<ID3D12DeviceRemovedExtendedDataSettings> = None;
            if D3D12GetDebugInterface(&mut dred).is_ok()
                && let Some(dred) = dred
            {
                dred.SetAutoBreadcrumbsEnablement(D3D12_DRED_ENABLEMENT_FORCED_ON);
                dred.SetPageFaultEnablement(D3D12_DRED_ENABLEMENT_FORCED_ON);
            }
        }
        // Under Proton/Linux, vkd3d-proton and Vulkan driver worker threads
        // created inside `D3D12CreateDevice`, Streamline init,
        // `CreateCommandQueue`, and `scatter::init` inherit the calling
        // thread's Linux affinity. Temporarily widen to the process's full
        // mask for the duration of `Host::new` so driver threads are not
        // pinned onto the primary V-Cache CCD, restoring the caller's mask
        // automatically via RAII even on early error return.
        let _driver_init_guard = DriverInitGuard::enter();
        let mut device: Option<ID3D12Device> = None;
        D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut device)?;
        let device = device.ok_or_else(windows::core::Error::empty)?;
        let adapter = CreateDXGIFactory2::<IDXGIFactory4>(DXGI_CREATE_FACTORY_FLAGS(0))
            .and_then(|factory| factory.EnumAdapterByLuid::<IDXGIAdapter3>(device.GetAdapterLuid()))
            .ok();
        let adapter_desc = adapter.as_ref().and_then(|a| a.GetDesc1().ok());
        if let Some(desc) = &adapter_desc {
            crate::vendor::set_host(desc.VendorId);
        }
        // Before any swap chain is made. Not in a run that starts with XeSS
        // frame generation, whose swap chain is its own (`crate::xefg`), and
        // skipped on non-NVIDIA GPUs so Radeon/Intel runs never load Streamline.
        if crate::dlssfg::xess_asked() {
            crate::streamline::left_out(
                "XeSS frame generation was the frame generator at the start: its swap chain is its own; restart \
                 with another frame generator for DLSS frame generation"
                    .to_owned(),
            );
        } else if !crate::vendor::nvidia_features() {
            crate::streamline::left_out("host GPU is not NVIDIA".to_owned());
        } else {
            crate::streamline::init(&device);
        }
        #[cfg(feature = "aftermath")]
        crate::aftermath::initialize(&device);
        enhanced_barriers(&device)?;
        // The runtime's background work (the driver compiling shaders again
        // on the "D3D Background Thread"s, for minutes after pipelines were
        // made or loaded) is left as it is: while those threads ran, the
        // same shot took 1,000-1,200 ms a frame, and 830-950 ms from the
        // moment they stopped (one run), but whether
        // the card is slower with the shaders it then keeps is not known.
        // the widest wave the GPU runs: 32 (NVIDIA) gets console wave64 compute programs whose
        // cross-lane code stays in 32-lane halves translated for waves of 32
        let mut o1 = D3D12_FEATURE_DATA_D3D12_OPTIONS1::default();
        let have_options1 = device
            .CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS1, (&raw mut o1).cast(), size_of_val(&o1) as u32)
            .is_ok();
        crate::shader_replace::set_wave_support(
            have_options1 && o1.WaveOps.as_bool(),
            if have_options1 { o1.WaveLaneCountMin } else { 0 },
            if have_options1 { o1.WaveLaneCountMax } else { 0 },
        );
        if have_options1 {
            tracing::info!(min = o1.WaveLaneCountMin, max = o1.WaveLaneCountMax, "host device: wave lanes");
            // `LARP_HOST_MAX_WAVE` (32 or 64) picks another width the card runs: 32 on a card
            // of 32 and 64 lanes (AMD RDNA) translates with the forms for 32-lane waves, as
            // NVIDIA does, without capping the device's own value (vkd3d-proton's
            // VKD3D_FORCE_WAVE32). The shader cache keys translations on the result
            // (`host_uses_wave32`), so the switch itself needs no key.
            let wanted = std::env::var("LARP_HOST_MAX_WAVE").ok();
            let lanes = wanted.as_deref().and_then(|v| v.trim().parse::<u32>().ok()).filter(|&n| {
                matches!(n, 32 | 64) && (o1.WaveLaneCountMin..=o1.WaveLaneCountMax).contains(&n)
            });
            if let (Some(v), None) = (&wanted, lanes) {
                tracing::warn!(value = %v, "LARP_HOST_MAX_WAVE: not 32 or 64 within the card's wave lanes; ignored");
            }
            let lanes = lanes.unwrap_or(o1.WaveLaneCountMax);
            if lanes != o1.WaveLaneCountMax {
                tracing::info!(lanes, "host device: shaders translated for waves of this many lanes (LARP_HOST_MAX_WAVE)");
            }
            larp_shader::emit::set_host_max_wave(lanes);
        }
        // Native 16-bit shader operations: `LARP_NATIVE_F16` needs them (the translator
        // leaves it off without).
        let mut o4 = D3D12_FEATURE_DATA_D3D12_OPTIONS4::default();
        let native16 = device
            .CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS4, (&raw mut o4).cast(), size_of_val(&o4) as u32)
            .is_ok()
            && o4.Native16BitShaderOpsSupported.as_bool();
        larp_shader::emit::set_host_native16(native16);
        crate::shader_replace::set_native_16bit_ops(native16);
        tracing::info!(native16, "host device: native 16-bit shader ops");
        if std::env::var("LARP_NATIVE_F16").is_ok_and(|v| v.trim() == "1") && !native16 {
            tracing::warn!("LARP_NATIVE_F16: the host has no native 16-bit shader operations; ignored");
        }
        // Barycentrics: `LARP_PACKED_HALVES` needs them (the translator leaves it off
        // without).
        let mut o3 = D3D12_FEATURE_DATA_D3D12_OPTIONS3::default();
        let barycentrics = device
            .CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS3, (&raw mut o3).cast(), size_of_val(&o3) as u32)
            .is_ok()
            && o3.BarycentricsSupported.as_bool();
        larp_shader::emit::set_host_barycentrics(barycentrics);
        if !barycentrics {
            tracing::info!("host device: no barycentrics, LARP_PACKED_HALVES is off");
        }
        let messages = debug
            .then(|| device.cast::<ID3D12InfoQueue>().ok())
            .flatten();
        let queue: ID3D12CommandQueue = device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
            Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
            ..Default::default()
        })?;
        let compute: ID3D12CommandQueue = device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
            Type: crate::queues::COMPUTE_TYPE,
            ..Default::default()
        })?;
        let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
        let compute_fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
        let copy_queue: ID3D12CommandQueue = device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
            Type: D3D12_COMMAND_LIST_TYPE_COPY,
            ..Default::default()
        })?;
        let copy_fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
        let tiles_fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
        let event = CreateEventW(None, false, false, None)?;
        let rtv_size = device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV);
        let is_amd = adapter_desc.is_some_and(|d| d.VendorId == 0x1002);
        larp_shader::emit::set_host_amd(is_amd);
        larp_shader::emit::set_host_nvidia(adapter_desc.is_some_and(|d| d.VendorId == 0x10DE));
        // AMD RDNA 2 (GFX10.3): matched by PCI device ID (covers Linux/RADV where
        // vkd3d-proton reports byte offset views via descriptor buffers) or by lacking
        // `D3D12_OPTIONS22.CreateByteOffsetViewsSupported` (Windows RDNA 2 drivers).
        let device_id = adapter_desc.map_or(0, |d| d.DeviceId);
        let no_byte_offset_views = is_amd && {
            let mut options = [0i32; 4];
            device
                .CheckFeatureSupport(
                    D3D12_FEATURE(65),
                    options.as_mut_ptr().cast(),
                    size_of_val(&options) as u32,
                )
                .is_err()
                || options[1] == 0
        };
        let rdna2 = is_amd && (is_rdna2_device_id(device_id) || no_byte_offset_views);
        larp_shader::emit::set_host_rdna2(rdna2);
        let new_tiles_after_copies = new_tiles_after_copies_enabled(
            is_amd,
            std::env::var("LARP_NEW_TILES_AFTER_COPIES").ok().as_deref(),
        );
        if is_amd {
            tracing::info!(
                device_id = format_args!("{device_id:#06x}"),
                rdna2,
                no_byte_offset_views,
                new_tiles_after_copies,
                heap_first_lane = larp_shader::emit::heap_first_lane(),
                heap_nonuniform = ?larp_shader::emit::heap_nonuniform_programs()
                    .iter()
                    .map(|h| format!("{h:016x}"))
                    .collect::<Vec<_>>(),
                "host device: AMD GPU detected (AMD/RDNA 2 workarounds: LARP_HEAP_FIRST_LANE, LARP_HEAP_NONUNIFORM, LARP_NEW_TILES_AFTER_COPIES)"
            );
        } else if new_tiles_after_copies {
            tracing::info!(
                "sparse tiles: ordering new tile mappings behind pending copy-queue writes (LARP_NEW_TILES_AFTER_COPIES=1)"
            );
        }
        if crate::barriers::pfp_sync() {
            tracing::info!(
                rdna2,
                "barriers: RDNA2 Mesa 26.3+ PFP_SYNC_ME workaround active (LARP_BARRIER_PFP_SYNC=1)"
            );
        }
        let adapter_info = adapter_desc.map(|d| {
            let end = d.Description.iter().position(|&c| c == 0).unwrap_or(d.Description.len());
            let name = String::from_utf16_lossy(&d.Description[..end]).trim().to_owned();
            let umd_version = adapter
                .as_ref()
                .and_then(|a| a.CheckInterfaceSupport(&IDXGIDevice::IID).ok());
            AdapterInfo {
                name,
                dedicated_vram: d.DedicatedVideoMemory as u64,
                vendor_id: d.VendorId,
                device_id: d.DeviceId,
                umd_version,
            }
        });
        // Pre-allocate 2-slot CPU RTV heap and pre-start off-Present UI workers
        // during D3D12 device init (long before the first Present).
        let boot_clear_rtv = device
            .CreateDescriptorHeap::<ID3D12DescriptorHeap>(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
                NumDescriptors: 2,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_NONE,
                NodeMask: 0,
            })
            .ok();
        crate::overlay::batch::prestart_retire_worker();
        let ui_prep_host = crate::overlay::batch::PrepCoordinator::prestart(true);
        let ui_prep_fg = crate::overlay::batch::PrepCoordinator::prestart(false);
        if crate::overlay::boot::enabled() {
            crate::overlay::boot::ensure_worker();
        }
        crate::overlay::perf::ensure_worker_if_active();
        tracing::info!("host device: D3D12 device made");
        Ok(Host {
            // Complete the ordered pass before host() publishes the device to any worker.
            _sampler_pins: crate::pipeline::sampler_pin::init(&device),
            heap_scatter: scatter::init(&device),
            device,
            queues: [queue, compute],
            fences: [fence, compute_fence],
            submitted: Mutex::new([0; 2]),
            signalled: [const { std::sync::atomic::AtomicU64::new(0) }; 2],
            waited: Mutex::new([0; 2]),
            ordered: [const { std::sync::atomic::AtomicU64::new(0) }; 2],
            sends_made: std::sync::atomic::AtomicBool::new(false),
            sends_at: std::sync::atomic::AtomicU64::new(0),
            copy_queue,
            copy_fence,
            copy_sent: std::sync::atomic::AtomicU64::new(0),
            copy_waited: Mutex::new([0; 2]),
            tiles_fence,
            tiles_sent: std::sync::atomic::AtomicU64::new(0),
            tiles_waited: std::sync::atomic::AtomicU64::new(0),
            new_tiles_after_copies,
            event,
            rtv_size,
            messages,
            presenter: Mutex::new(None),
            adapter,
            adapter_info,
            boot_clear_rtv,
            ui_prep_host,
            ui_prep_fg,
        })
    }
}

/// Whether new reserved-buffer tile mappings (`tiles_send(false, ...)`) wait
/// behind pending copy-queue writes on the graphics queue.
///
/// Defaults `true` on AMD (`0x1002`), where asynchronous copy-queue writes and
/// graphics-queue `UpdateTileMappings` can race on reserved buffers/heaps
/// (adapted from `VGLALALA/vodka-rdna` / `iceboerg00/larp-amd`), and `false`
/// on other vendors. Overridable via `LARP_NEW_TILES_AFTER_COPIES=1|0`.
fn new_tiles_after_copies_enabled(is_amd: bool, env: Option<&str>) -> bool {
    match env.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
        Some("1" | "on" | "true" | "yes") => true,
        Some("0" | "off" | "false" | "no") => false,
        _ => is_amd,
    }
}

/// What the host device must have for the layer's barriers: D3D12 enhanced
/// barriers (`D3D12_OPTIONS12.EnhancedBarriersSupported`), and its lists as
/// `ID3D12GraphicsCommandList7`, whose `Barrier` records them. The title's
/// barrier groups and the layer's own waits go to the host as enhanced
/// barriers (`crate::barriers`), and a title texture's host texture is
/// made in the layout the title names, which `ID3D12Device10` takes. The
/// error names the missing one; a device without it is no host device.
fn enhanced_barriers(device: &ID3D12Device) -> windows::core::Result<()> {
    let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS12::default();
    // SAFETY: writes `options` of the given size.
    let ok = unsafe {
        device
            .CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS12, (&raw mut options).cast(), size_of_val(&options) as u32)
            .is_ok()
    };
    if !ok || !options.EnhancedBarriersSupported.as_bool() {
        return Err(windows::core::Error::new(
            DXGI_ERROR_UNSUPPORTED,
            "the host device has no D3D12 enhanced barriers (D3D12_OPTIONS12.EnhancedBarriersSupported), which \
             the layer requires",
        ));
    }
    device.cast::<ID3D12Device10>().map_err(|e| {
        windows::core::Error::new(
            e.code(),
            "the host device is no ID3D12Device10 (D3D12 enhanced barriers: a texture made in a layout), which the \
             layer requires",
        )
    })?;
    crate::allocators::closed_list(crate::allocators::DIRECT, device)?
        .cast::<ID3D12GraphicsCommandList7>()
        .map(drop)
        .map_err(|e| {
            windows::core::Error::new(
                e.code(),
                "the host device's command lists are no ID3D12GraphicsCommandList7 (D3D12 enhanced barriers), \
                 which the layer requires",
            )
        })
}

/// Places of a list's `held_lately`.
const HELD_LATELY: usize = 8;

type LayoutEntry = (std::sync::Arc<crate::resource::HostTexture>, [u32; 6], Option<u32>);

#[derive(Default)]
struct RecordedLayouts {
    /// Earlier parts of this recording cut at split ENDs. Only consulted
    /// while recording, never applied a second time at submission.
    earlier: Vec<LayoutEntry>,
    here: Vec<LayoutEntry>,
    ends_split: bool,
}

/// A host command list, recorded from allocators of the threads that open
/// it (`crate::allocators`).
pub(crate) struct HostList {
    pub(crate) list: ID3D12GraphicsCommandList,
    /// The same list as `ID3D12GraphicsCommandList7`, for its `Barrier`
    /// (`crate::barriers`): cast once when the list is made.
    pub(crate) list7: ID3D12GraphicsCommandList7,
    /// Cached `list7.GetType() == D3D12_COMMAND_LIST_TYPE_DIRECT` (immutable
    /// for the list's lifetime; avoids per-barrier COM vcalls under
    /// `LARP_BARRIER_PFP_SYNC=1`).
    pub(crate) is_direct: bool,
    /// Work for submission time, in recorded order.
    deferred: Mutex<Deferred>,
    /// Copies the list holds (`Deferred::copies_held`), each at the place
    /// its address falls on, 0 for none: [`HostList::hold_copy`] of one of
    /// them returns with no lock. Written with `deferred` locked, and
    /// emptied with it ([`HostList::clear`]), so a copy found here is held.
    held_lately: [std::sync::atomic::AtomicUsize; HELD_LATELY],
    /// Upload memory for data the list's draws make (expanded vertices),
    /// reused after a reset.
    scratch: Mutex<Scratch>,
    /// The title textures the list names, by host copy: by a use of a
    /// command of the title's ([`HostList::uses`]) or by a barrier of the
    /// title's ([`HostList::stated_batch`]). The list moves none of them itself
    /// (`crate::barriers`): what it reads and writes is for the order
    /// between the host queues ([`Touch`]). Holding the copies keeps every
    /// texture the list names alive until it is reset, even if the title
    /// releases the resource first.
    named: Mutex<FastMap<usize, Named>>,
    /// The layouts the list's title barriers leave their textures in, in
    /// recorded order: host copy, subresource range, host layout (None
    /// between the halves of a split transition). Applied
    /// to the textures when the list is submitted
    /// ([`HostList::layouts_submitted`]).
    entries: Mutex<RecordedLayouts>,
    /// The textures of the layer's own that the list has out of their
    /// resting state now, each with the state it is in
    /// ([`HostList::own_use`]): back there before the list closes.
    away: Mutex<Vec<(std::sync::Arc<crate::resource::HostTexture>, u32)>>,
    /// The twins of depth textures the list's commands name
    /// ([`HostList::holds_twin`]), by twin.
    twins: Mutex<FastMap<usize, std::sync::Arc<crate::resource::Twin>>>,
    /// The pass that draws a depth plane's twin into the plane was
    /// recorded and left the list with its own heap, graphics root
    /// signature, pipeline, target, viewport, scissor and topology
    /// ([`HostList::pass_state_left`]).
    pass_state: std::sync::atomic::AtomicBool,
    /// A barrier was recorded into it since it was opened
    /// ([`HostList::noted_barrier`]): work [`HostList::untouched`] does not
    /// count (a global barrier, a buffer's), which keeps the list in its
    /// submission ([`HostList::idle`]).
    barrier: std::sync::atomic::AtomicBool,
    /// The host side of a title list (`crate::list`, [`HostList::mark_title`]):
    /// only such a list is left out of a submission when it holds nothing
    /// ([`HostList::idle`]). The layer's own lists (the present's, the
    /// copies behind a submission, captures) record straight into theirs.
    title: bool,
    /// How often the last use of a texture the list names changed
    /// ([`HostList::uses_key`]), and how often to one that writes it
    /// ([`HostList::texture_writes`]).
    uses_changed: std::sync::atomic::AtomicU64,
    texture_writes: std::sync::atomic::AtomicU64,
    /// The list that runs just before this one with the fills done on the
    /// card ([`fill_late`]), made when the list first has such fills:
    /// most lists never have one.
    prelude: OnceLock<Option<ID3D12GraphicsCommandList>>,
    /// For `crate::copyback`: the list that runs behind the submission
    /// this list ends, copying the textures read through readback buffers
    /// that it wrote, made when it is first needed.
    behind: OnceLock<Option<ID3D12GraphicsCommandList>>,
    /// The leases of the allocators the list, its prelude and its list
    /// behind were last recorded from ([`LEASE_LIST`], [`LEASE_PRELUDE`],
    /// [`LEASE_BEHIND`]), held until that recording is done with: the list
    /// is opened again, given back ([`HostList::release`]) or dropped. The
    /// list's is `None` once given back: it holds nothing to run then.
    leases: Mutex<[Option<crate::allocators::Lease>; 3]>,
    /// The pipelines the list binds, for reports of slow submissions.
    pipelines: Arc<Mutex<std::collections::BTreeSet<String>>>,
    /// The work its indirect executions may still do (`indirect`): a
    /// shader-writable word, zeroed when the list is submitted, and after
    /// it what the clamp notes about mesh records. In memory the CPU maps.
    budget: OnceLock<Option<(ID3D12Resource, usize)>>,
    /// The same words in the card's own memory ([`card_budget`]), which the
    /// clamp uses instead when there is one: zeroed in the list before its
    /// first clamp, its notes copied to `budget` when the list closes.
    card_budget: OnceLock<Option<ID3D12Resource>>,
    /// Device-local scratch buffer for clamped indirect arguments (`indirect`),
    /// grown to the largest indirect execution recorded on the list.
    indirect_args: Mutex<Option<(ID3D12Resource, u64)>>,
    /// A device-local buffer constant buffer views of the list read, filled by copies on the card ([`HostList::card_constants`]):
    /// the buffer, the bytes used, and whether it is in the constant buffer
    /// state (it decays to the common state when a submission has run).
    card_constants: Mutex<Option<(ID3D12Resource, u64, bool)>>,
    /// What those copies read: the host copy (its pointer) and the title
    /// addresses (from, to), for the order between the host queues
    /// ([`Touch`]).
    card_reads: Mutex<Vec<(usize, usize, usize)>>,
    /// What the title's list holds that this host list does not show, as
    /// [`Repeat`] bits; set when a submission takes it ([`HostList::mark`]).
    repeat: std::sync::atomic::AtomicU8,
    /// With [`fill_late`]: fills of this submission done on the card, in its
    /// prelude: the scratch chunk and the offset in it, the host copy and
    /// the offset in its buffer, the bytes.
    card_fills: Mutex<Vec<(ID3D12Resource, u64, std::sync::Arc<crate::shadow::Shadow>, u64, u64)>>,
    /// With [`copy_late`]: the ranges of host copies this submission's
    /// card copies write (copy, address, bytes), declared as shaders'
    /// writes are (`Step::GpuWrite`) so that the flight's landing puts
    /// them into title memory. Set anew at each submission of the list.
    card_declared: Mutex<Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)>>,
    /// With [`refresh_late`]: the ranges of host copies this submission's
    /// card copies write from another copy (copy, address, bytes, the
    /// other copy), kept closed until the flight lands ([`Closed`]). Set
    /// anew at each submission of the list.
    card_closed: Mutex<Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize, std::sync::Arc<crate::shadow::Shadow>)>>,
    /// The list's number ([`fresh_id`]), taken anew at every reset: two
    /// equal ones are the same list with no reset between.
    id: std::sync::atomic::AtomicU64,
    /// Moved wherever `Deferred::refreshed` is emptied while the list
    /// records: with [`HostList::id`], [`HostList::refresh_key`].
    refresh_epoch: std::sync::atomic::AtomicU64,
    /// Counts the list in [`ALIVE`] while it lives.
    _alive: Counted,
    /// The title's occlusion queries recorded into it (`crate::query`).
    queries: crate::query::OnList,
    /// Its timestamps of the card's clock, for the profiler's zones
    /// (`crate::cardzones`).
    pub(crate) zones: crate::cardzones::OnList,
    /// The texts of the markers `note_op` and `note_program` set, in order
    /// (for device-removed data without marker texts), with the host GPU
    /// range a copy reads.
    notes: Arc<Mutex<Vec<Note>>>,
    /// With `LARP_GPU_TIMING`: a GPU timestamp before each noted command
    /// and at the end, and where they are read back.
    #[cfg(feature = "diagnostics")]
    stamps: OnceLock<Option<(ID3D12QueryHeap, ID3D12Resource)>>,
    /// What `crate::barriers` keeps of the list's draws and barrier calls
    /// (`crate::barriers::Marks`).
    #[cfg(feature = "diagnostics")]
    barrier_marks: Mutex<crate::barriers::Marks>,
}

/// An allocator and a closed list of their own (the card copies' lists,
/// [`Host::own_pair`]).
type Prelude = (ID3D12CommandAllocator, ID3D12GraphicsCommandList);

/// The places in [`HostList::leases`].
const LEASE_LIST: usize = 0;
const LEASE_PRELUDE: usize = 1;
const LEASE_BEHIND: usize = 2;

/// Timestamps per list (diagnostics); commands past them are not timed.
#[cfg(feature = "diagnostics")]
pub(crate) const STAMPS: u32 = 4096;

/// A marker's text and the host range its command reads.
type Note = (String, Option<(u64, u64)>);

/// What a title list submitted holds beside its host list
/// (`crate::list`'s `taking`).
#[derive(Clone, Copy, Default)]
pub(crate) struct Repeat {
    /// The title recorded a wait for earlier work (pipeline sync 0x420)
    /// into it: the title's setup lists, run before a list that reuses a
    /// transient page another queue, or this one earlier in the frame,
    /// released. Its submission goes behind everything submitted before it
    /// on both host queues.
    pub(crate) syncs: bool,
    /// It is submitted again with no reset since its last submission: its
    /// host list is one given back, which is not run, and the wait is
    /// recorded anew.
    pub(crate) again: bool,
    /// And its first submission did work besides its syncs, which is not
    /// run again.
    pub(crate) worked: bool,
}

/// What a list does with a title texture ([`HostList::named`]).
struct Named {
    /// Held until the list is reset.
    _copy: std::sync::Arc<crate::resource::HostTexture>,
    /// The list's last use of it ([`HostList::uses`]): the legacy state
    /// of a use that writes it, [`TEXTURE_READ`] for any that reads it, 0
    /// with none yet; and the states of the uses since that last changed,
    /// together.
    last: u32,
    seen: u32,
    /// A command of the list writes it, or a barrier of the title's in the
    /// list takes it to a layout the title writes it in.
    write: bool,
    /// Monotonic per-list write generation incremented on every write use
    /// (`uses`) or injected clear (`note_injected_write`) so alias copies
    /// never skip a refresh after an intervening direct shader read.
    write_gen: u64,
}

impl Named {
    fn of(copy: &std::sync::Arc<crate::resource::HostTexture>) -> Named {
        Named { _copy: copy.clone(), last: 0, seen: 0, write: false, write_gen: 0 }
    }
}

/// The host states in which a texture is written (target, unordered
/// access, depth write, stream out, copy and resolve destination, video
/// writes, ray-tracing structure): a list whose uses of a texture have
/// none of them only reads it.
const WRITE_STATES: u32 = 0x4 | 0x8 | 0x10 | 0x100 | 0x400 | 0x1000 | 0x2_0000 | 0x8_0000 | 0x40_0000 | 0x80_0000;

/// The pass that draws the twin of a depth plane into the plane: one
/// triangle over each mip of each slice, its pixel shader writing the
/// twin's texel as the depth, with the depth test "always" and no stencil
/// (the stencil plane is copied through a buffer and not touched here).
///
/// A 16-bit twin holds whole steps of 1/65535, and the depth written is
/// the step times the float nearest 1/65535 (0x37800080). That is how
/// The title's tiled lighting computes the depth of the
/// rectangles it then draws with the test "equal", one class of materials
/// a draw (all six of its vertex shaders multiply the class number by that
/// constant), so the pass and the draw give the host the same float, and
/// the host turns the same float into the same 24 bits. The step divided
/// by 65535 is another float for 512 of the 65,536 steps (none under 257),
/// and lands in another 24-bit step for 127 of them (none under 385).
pub(crate) const PLANE_CORNERS: &str = r#"
float4 corner(uint i : SV_VertexID) : SV_Position {
    return float4(float(i & 1) * 4.0 - 1.0, float(i >> 1) * 4.0 - 1.0, 0.0, 1.0);
}
"#;
pub(crate) const PLANE_STEPS: &str = r#"
Texture2DArray<uint> twin : register(t0);
float plane(float4 p : SV_Position) : SV_Depth {
    return float(twin.Load(int4(int2(p.xy), 0, 0))) * asfloat(0x37800080);
}
"#;
pub(crate) const PLANE_FLOATS: &str = r#"
Texture2DArray<float> twin : register(t0);
float plane(float4 p : SV_Position) : SV_Depth {
    return twin.Load(int4(int2(p.xy), 0, 0));
}
"#;

/// Views of twins the pass reads, in a heap of ours used as a ring.
/// shortcut: a view must last until its list has run; with a pass for
/// each command that writes a twin of a depth plane (a handful a frame)
/// the ring is far from coming round.
const PLANE_VIEWS: u32 = 256;

/// What the pass draws with: the heap of its views of twins, and per kind
/// of twin (16-bit steps or floats) and depth format the root signature
/// and pipeline, made when first needed (`None`: the host refused).
struct PlanePass {
    views: ID3D12DescriptorHeap,
    cpu: usize,
    gpu: u64,
    step: u32,
    next: AtomicU32,
    made: Mutex<Vec<(bool, i32, Option<PlanePipeline>)>>,
}

/// The pass's root signature and pipeline for one kind of twin and one
/// depth format.
type PlanePipeline = (ID3D12RootSignature, ID3D12PipelineState);

// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for PlanePass {}
// SAFETY: as above.
unsafe impl Sync for PlanePass {}

fn plane_pass() -> Option<&'static PlanePass> {
    static PASS: OnceLock<Option<PlanePass>> = OnceLock::new();
    PASS.get_or_init(|| {
        let host = host()?;
        let kind = D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV;
        // SAFETY: plain heap creation and queries.
        unsafe {
            let views: ID3D12DescriptorHeap = host
                .device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: kind,
                    NumDescriptors: PLANE_VIEWS,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                    NodeMask: 0,
                })
                .ok()?;
            Some(PlanePass {
                cpu: views.GetCPUDescriptorHandleForHeapStart().ptr,
                gpu: views.GetGPUDescriptorHandleForHeapStart().ptr,
                step: host.device.GetDescriptorHandleIncrementSize(kind),
                views,
                next: AtomicU32::new(0),
                made: Mutex::default(),
            })
        }
    })
    .as_ref()
}

/// Compiles function `entry` of `source` for `target` with the system's
/// compiler, as the indirect-argument clamp is (`crate::indirect`).
pub(crate) fn compile(
    source: &str,
    entry: windows::core::PCSTR,
    target: windows::core::PCSTR,
) -> windows::core::Result<Vec<u8>> {
    use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
    use windows::Win32::Graphics::Direct3D::ID3DBlob;
    let mut code: Option<ID3DBlob> = None;
    let mut errors: Option<ID3DBlob> = None;
    // SAFETY: the source and names live through the call; out pointers ours.
    let compiled = unsafe {
        D3DCompile(
            source.as_ptr().cast(),
            source.len(),
            windows::core::s!("larp"),
            None,
            None,
            entry,
            target,
            0,
            0,
            &mut code,
            Some(&mut errors),
        )
    };
    if let Err(e) = compiled {
        if let Some(errors) = errors {
            // SAFETY: the blob's own bytes.
            let text = unsafe {
                std::slice::from_raw_parts(
                    errors.GetBufferPointer().cast::<u8>(),
                    errors.GetBufferSize(),
                )
            };
            tracing::warn!("shaders of ours: one did not compile: {}", String::from_utf8_lossy(text));
        }
        return Err(e);
    }
    let code = code.ok_or_else(windows::core::Error::empty)?;
    // SAFETY: the blob's own bytes.
    let bytes = unsafe {
        std::slice::from_raw_parts(code.GetBufferPointer().cast::<u8>(), code.GetBufferSize())
    };
    Ok(bytes.to_vec())
}

impl PlanePass {
    /// The root signature and pipeline for a twin of 16-bit steps (`steps`)
    /// or of floats and the depth format `format`.
    fn pipeline(&self, steps: bool, format: DXGI_FORMAT) -> Option<PlanePipeline> {
        let mut made = self.made.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, _, pipeline)) = made.iter().find(|m| (m.0, m.1) == (steps, format.0)) {
            return pipeline.clone();
        }
        let pipeline = match Self::make(steps, format) {
            Ok(pipeline) => Some(pipeline),
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    steps,
                    format = format.0,
                    "depth planes: no pipeline to draw one from its twin; such planes stay as they are"
                );
                None
            }
        };
        made.push((steps, format.0, pipeline.clone()));
        pipeline
    }

    fn make(steps: bool, format: DXGI_FORMAT) -> windows::core::Result<PlanePipeline> {
        use windows::core::s;
        let device = &host().ok_or_else(windows::core::Error::empty)?.device;
        let vs = compile(PLANE_CORNERS, s!("corner"), s!("vs_5_1"))?;
        let source = if steps { PLANE_STEPS } else { PLANE_FLOATS };
        let ps = compile(source, s!("plane"), s!("ps_5_1"))?;
        let code = |bytes: &[u8]| D3D12_SHADER_BYTECODE {
            pShaderBytecode: bytes.as_ptr().cast(),
            BytecodeLength: bytes.len(),
        };
        // SAFETY: `range` lives through serialization inside
        // `root_signature_from_params`; the PSO points at live data.
        unsafe {
            let range = D3D12_DESCRIPTOR_RANGE {
                RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
                NumDescriptors: 1,
                BaseShaderRegister: 0,
                RegisterSpace: 0,
                OffsetInDescriptorsFromTableStart: D3D12_DESCRIPTOR_RANGE_OFFSET_APPEND,
            };
            let param = D3D12_ROOT_PARAMETER {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
                Anonymous: D3D12_ROOT_PARAMETER_0 {
                    DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE {
                        NumDescriptorRanges: 1,
                        pDescriptorRanges: &range,
                    },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
            };
            let root = root_signature_from_params(device, &[param])?;
            let desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                VS: code(&vs[..]),
                PS: code(&ps[..]),
                SampleMask: u32::MAX,
                RasterizerState: D3D12_RASTERIZER_DESC {
                    FillMode: D3D12_FILL_MODE_SOLID,
                    CullMode: D3D12_CULL_MODE_NONE,
                    DepthClipEnable: true.into(),
                    ..Default::default()
                },
                // Every texel is written; stencil stays off.
                DepthStencilState: D3D12_DEPTH_STENCIL_DESC {
                    DepthEnable: true.into(),
                    DepthWriteMask: D3D12_DEPTH_WRITE_MASK_ALL,
                    DepthFunc: D3D12_COMPARISON_FUNC_ALWAYS,
                    ..Default::default()
                },
                PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
                DSVFormat: format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                ..Default::default()
            };
            let pipeline: ID3D12PipelineState = device.CreateGraphicsPipelineState(&desc)?;
            Ok((root, pipeline))
        }
    }
}

/// Records into `list` the pass that draws `plane`, the twin of the depth
/// plane of `depth`, into that plane: `depth` in the depth-write state,
/// `plane` readable by pixel shaders. The pass sets the list's descriptor
/// heap, graphics root signature, pipeline, depth target, viewport,
/// scissor and topology and puts none of them back: the list records
/// nothing of the title's after it, or has the title's state set again
/// (`HostList::pass_state_left`).
fn record_plane_pass(
    list: &ID3D12GraphicsCommandList,
    depth: &ID3D12Resource,
    plane: &ID3D12Resource,
) {
    let (Some(host), Some(pass)) = (host(), plane_pass()) else {
        return;
    };
    // SAFETY: live resources.
    let (of, twin) = unsafe { (depth.GetDesc(), plane.GetDesc()) };
    // An R16 typeless twin (53) holds steps, read as R16_UINT (57); an R32
    // typeless one floats, read as R32_FLOAT (41). The depth view names
    // the depth-stencil format of the texture's family (44: 45, 19: 20).
    let steps = twin.Format.0 == 53;
    let format = DXGI_FORMAT(match of.Format.0 {
        44 => 45,
        19 => 20,
        typed => typed,
    });
    let Some((root, pipeline)) = pass.pipeline(steps, format) else {
        return;
    };
    for slice in 0..u32::from(of.DepthOrArraySize) {
        for mip in 0..u32::from(of.MipLevels) {
            let slot = pass.next.fetch_add(1, Ordering::Relaxed) % PLANE_VIEWS;
            let view = D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT(if steps { 57 } else { 41 }),
                ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2DARRAY,
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    Texture2DArray: D3D12_TEX2D_ARRAY_SRV {
                        MostDetailedMip: mip,
                        MipLevels: 1,
                        FirstArraySlice: slice,
                        ArraySize: 1,
                        ..Default::default()
                    },
                },
            };
            let target = D3D12_DEPTH_STENCIL_VIEW_DESC {
                Format: format,
                ViewDimension: D3D12_DSV_DIMENSION_TEXTURE2DARRAY,
                Anonymous: D3D12_DEPTH_STENCIL_VIEW_DESC_0 {
                    Texture2DArray: D3D12_TEX2D_ARRAY_DSV {
                        MipSlice: mip,
                        FirstArraySlice: slice,
                        ArraySize: 1,
                    },
                },
                ..Default::default()
            };
            let target = host.dsv(depth, Some(&target));
            let (width, height) = ((of.Width >> mip).max(1) as u32, (of.Height >> mip).max(1));
            let cpu = D3D12_CPU_DESCRIPTOR_HANDLE {
                ptr: pass.cpu + (slot * pass.step) as usize,
            };
            let gpu = D3D12_GPU_DESCRIPTOR_HANDLE {
                ptr: pass.gpu + u64::from(slot * pass.step),
            };
            // SAFETY: an open list; a slot of our heap; live resources and
            // objects (the pass's own live as long as the process).
            unsafe {
                host.device
                    .CreateShaderResourceView(plane, Some(&view), cpu);
                crate::shows::wrote(cpu, Some(plane), "as a pass's view of a plane");
                list.SetDescriptorHeaps(&[Some(pass.views.clone())]);
                list.SetGraphicsRootSignature(&root);
                list.SetPipelineState(&pipeline);
                list.SetGraphicsRootDescriptorTable(0, gpu);
                list.OMSetRenderTargets(0, None, false, Some(&target));
                list.RSSetViewports(&[D3D12_VIEWPORT {
                    TopLeftX: 0.0,
                    TopLeftY: 0.0,
                    Width: width as f32,
                    Height: height as f32,
                    MinDepth: 0.0,
                    MaxDepth: 1.0,
                }]);
                list.RSSetScissorRects(&[RECT {
                    left: 0,
                    top: 0,
                    right: width as i32,
                    bottom: height as i32,
                }]);
                list.IASetPrimitiveTopology(
                    windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY(4),
                );
                list.DrawInstanced(3, 1, 0, 0);
            }
            crate::resource::PLANES[0].fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Records into `list` the copy of the subresources `sub` (a barrier's
/// range) of depth texture `depth` into its colour twin (`colour`) or of
/// the twin's into the depth texture, each side where a copy may read or
/// write it: textures of one size in one format family, which the host
/// copies as they are; or, for the twin of a stencil plane, that plane
/// alone and whole, through the twin's buffer.
fn record_twin_copy(
    list: &ID3D12GraphicsCommandList,
    depth: &crate::resource::HostTexture,
    twin: &crate::resource::Twin,
    sub: [u32; 6],
    colour: bool,
) {
    let whole = sub == crate::barriers::WHOLE;
    let [mips, slices, _] = depth.shape();
    let depth = &depth.texture;
    let (from, to) = if colour {
        (depth, &twin.colour.texture)
    } else {
        (&twin.colour.texture, depth)
    };
    crate::resource::TWINS[2 + usize::from(colour)].fetch_add(1, Ordering::Relaxed);
    // shortcut: the depth plane's twin is not given the plane (that is a
    // pass the other way: the plane read by a shader, the twin as its
    // target). The twin then lacks what draws and clears wrote to the
    // plane since shaders last wrote the twin. In the title
    // nothing writes that plane but the twin's pass (its 192 draws against
    // it only test), so the twin lacks nothing. Counted.
    if colour && twin.plane.is_some() {
        crate::resource::PLANES[1].fetch_add(1, Ordering::Relaxed);
    }
    let subresource = |texture: &ID3D12Resource, index: u32| D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: a borrowed pointer the location never releases.
        pResource: unsafe { std::mem::transmute_copy(texture) },
        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            SubresourceIndex: index,
        },
    };
    let Some(through) = &twin.through else {
        // SAFETY: an open list and two live textures of one shape.
        unsafe {
            if whole {
                list.CopyResource(to, from);
            } else if sub[1] == 0 {
                list.CopyTextureRegion(&subresource(to, sub[0]), 0, 0, 0, &subresource(from, sub[0]), None);
            } else {
                for slice in sub[2]..(sub[2] + sub[3]).min(slices) {
                    for mip in sub[0]..(sub[0] + sub[1]).min(mips) {
                        let index = mip + slice * mips;
                        list.CopyTextureRegion(&subresource(to, index), 0, 0, 0, &subresource(from, index), None);
                    }
                }
            }
        }
        return;
    };
    // A stencil plane and its twin: each mip and slice of the plane goes
    // into the buffer, laid out as the host lays the plane out for copies,
    // and from the buffer into the other texture, whole subresources both
    // times. In the depth texture the stencil plane's subresources follow
    // the depth plane's; the twin has the one plane.
    let Some(host) = host() else { return };
    // SAFETY: a live texture.
    let of = unsafe { depth.GetDesc() };
    let planes = u32::from(of.MipLevels) * u32::from(of.DepthOrArraySize);
    let mut rows = vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); planes as usize];
    // SAFETY: a plain query writing `planes` footprints.
    unsafe {
        host.device.GetCopyableFootprints(
            &of,
            planes,
            planes,
            0,
            Some(rows.as_mut_ptr()),
            None,
            None,
            None,
        );
    }
    let (first_from, first_to) = if colour { (planes, 0) } else { (0, planes) };
    let placed = |row: &D3D12_PLACED_SUBRESOURCE_FOOTPRINT| D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: as above.
        pResource: unsafe { std::mem::transmute_copy(through) },
        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            PlacedFootprint: *row,
        },
    };
    let (common, source, dest) = (
        D3D12_RESOURCE_STATE_COMMON,
        D3D12_RESOURCE_STATE_COPY_SOURCE,
        D3D12_RESOURCE_STATE_COPY_DEST,
    );
    // SAFETY: an open list and live resources; the buffer was made as big
    // as these footprints, and rests in the common state between copies.
    unsafe {
        crate::barriers::resource_barrier(list, &[transition(through, common, dest)]);
        for (i, row) in rows.iter().enumerate() {
            let index = first_from + i as u32;
            list.CopyTextureRegion(&placed(row), 0, 0, 0, &subresource(from, index), None);
        }
        crate::barriers::resource_barrier(list, &[transition(through, dest, source)]);
        for (i, row) in rows.iter().enumerate() {
            let index = first_to + i as u32;
            list.CopyTextureRegion(&subresource(to, index), 0, 0, 0, &placed(row), None);
        }
        crate::barriers::resource_barrier(list, &[transition(through, source, common)]);
    }
}

/// Whether device-removed data is on (`LARP_D3D12_DRED`, in every
/// build): the runtime keeps each list's commands by kind and how far the
/// card came in it, and names what a faulting address lies in. A diagnostics
/// build notes every command for it ([`HostList::note_op`]); a build
/// without, the program of each of the title's draws and dispatches
/// ([`HostList::note_program`]), so the report of either names the programs
/// the card stood in.
pub(crate) fn dred_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("LARP_D3D12_DRED").is_some())
}

/// Indirect mesh dispatches since the last frame line: the largest group
/// count a record asked for, and the groups asked in all (from the lists'
/// budget buffers, a run late).
static MESH_GROUPS: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// The indirect budget the lists spent since the last frame line (a run
/// late, as [`MESH_GROUPS`]): the most one list's run spent, and the runs
/// that spent all of it (their later records ran empty).
static BUDGET_SPENT: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// What the clamp noted about the records it bounded (budget words 5 and
/// 6, taken as [`MESH_GROUPS`] is): those whose counts it changed, and
/// all.
static CLAMP_NOTES: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Whether each list of a submission runs and is timed on its own, slow
/// ones logged with their commands (`LARP_GPU_TIMING`, diagnostics
/// builds; the commands are noted with `LARP_D3D12_DRED` on).
#[cfg(feature = "diagnostics")]
fn timing() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("LARP_GPU_TIMING").is_some())
}

/// Whether each host list is timed on its own ([`timing`]): every list of
/// a submission then stays in it, its timestamps read once it has run.
fn timed_lists() -> bool {
    #[cfg(feature = "diagnostics")]
    return timing();
    #[cfg(not(feature = "diagnostics"))]
    false
}

/// `LARP_OPT_SKIP_UNTOUCHED_LISTS` (default on; `0` or `off` turns it
/// off): a submission leaves out the host side of a title list into which
/// nothing that runs was recorded ([`HostList::idle`]), as it leaves out one
/// given back ([`HostList::released`]). Such a list is the part after a
/// title list's last bottom-of-pipe write (`crate::list` `end_at_write`), or
/// one with only state set; sent, each was one more command list for the
/// host's `ExecuteCommandLists`.
fn skip_idle_lists() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("LARP_OPT_SKIP_UNTOUCHED_LISTS")
            .map_or(true, |v| !matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off"));
        tracing::info!(
            on,
            "host lists: title lists into which nothing that runs was recorded are left out of their submissions \
             (LARP_OPT_SKIP_UNTOUCHED_LISTS)"
        );
        on
    })
}

/// [`timing`] for the other modules.
#[cfg(feature = "diagnostics")]
pub(crate) fn timing_run() -> bool {
    timing()
}

/// The heap a host resource was made in, as the device says
/// (diagnostics): its type, and for a custom heap its memory pool (L0 the
/// PC's memory, L1 the card's) and CPU page property.
#[cfg(feature = "diagnostics")]
pub(crate) fn heap_kind(resource: &ID3D12Resource) -> String {
    let mut heap = D3D12_HEAP_PROPERTIES::default();
    // SAFETY: a plain query of a live resource.
    if unsafe { resource.GetHeapProperties(Some(&mut heap), None) }.is_err() {
        return "heap unknown (reserved?)".into();
    }
    match heap.Type.0 {
        1 => "default".into(),
        2 => "upload (PC memory)".into(),
        3 => "readback (PC memory)".into(),
        5 => "gpu-upload (card memory)".into(),
        4 => format!(
            "custom {} cpu-page {}",
            match heap.MemoryPoolPreference.0 {
                1 => "L0 (PC memory)",
                2 => "L1 (card memory)",
                _ => "pool unknown",
            },
            match heap.CPUPageProperty.0 {
                1 => "not-available",
                2 => "write-combine",
                3 => "write-back",
                _ => "unknown",
            }
        ),
        t => format!("type {t}"),
    }
}

/// Whether host objects are named: with device-removed data on, whose
/// report names the allocations a page fault hit; with NVIDIA's Aftermath
/// on (`crate::aftermath`, a build with the `aftermath` feature), whose dump names the resource a faulting
/// address lay in, alive or destroyed; or with `LARP_NAME_OBJECTS` set
/// (in every build), for a report taken outside the program: the same dump
/// through Nsight's crash-dump monitor (under vkd3d-proton the names reach
/// the driver only with `debug_utils` in `VKD3D_CONFIG`).
/// `crate::aftermath::wanted`, in a build with the `aftermath` feature.
fn aftermath_wanted() -> bool {
    #[cfg(feature = "aftermath")]
    return crate::aftermath::wanted();
    #[cfg(not(feature = "aftermath"))]
    false
}

pub(crate) fn names_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        dred_on() || aftermath_wanted() || std::env::var_os("LARP_NAME_OBJECTS").is_some()
    })
}

/// Names a host object for such a report ([`names_on`]).
pub(crate) fn name(object: &impl Interface, text: impl FnOnce() -> String) {
    if names_on()
        && let Ok(object) = object.cast::<ID3D12Object>()
    {
        // SAFETY: a plain call on a live object.
        let _ = unsafe { object.SetName(&windows::core::HSTRING::from(text())) };
    }
}

/// One in [`ALIVE`]`[0]` while it lives (a host list), and one in
/// [`LISTS`]`[3]` until it is first reset.
struct Counted {
    /// Not reset since it was made.
    fresh: std::sync::atomic::AtomicBool,
}

impl Counted {
    fn new() -> Counted {
        ALIVE[0].fetch_add(1, Ordering::Relaxed);
        LISTS[3].fetch_add(1, Ordering::Relaxed);
        Counted {
            fresh: std::sync::atomic::AtomicBool::new(true),
        }
    }

    /// The list is reset: it is in use.
    fn used(&self) {
        if self.fresh.swap(false, Ordering::Relaxed) {
            LISTS[3].fetch_sub(1, Ordering::Relaxed);
        }
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        ALIVE[0].fetch_sub(1, Ordering::Relaxed);
        self.used();
    }
}

/// A chunk of upload memory for lists' scratch data: the buffer, its
/// mapping and its host GPU address.
struct Chunk {
    buffer: ID3D12Resource,
    data: usize,
    gpu: u64,
    /// In a GPU upload heap ([`SCRATCH_ON_CARD`]): the card may copy into it
    /// ([`fill_late`]); an upload heap's buffer may only be read.
    card: bool,
}

// SAFETY: a D3D12 resource (free-threaded) and its persistent mapping,
// written only by the list that holds the chunk.
unsafe impl Send for Chunk {}

/// Upload chunks handed out front to back: the chunks (each with its
/// bytes), the one in use and the bytes used in it.
#[derive(Default)]
struct Scratch {
    chunks: Vec<(Chunk, u64)>,
    current: usize,
    used: u64,
}

// SAFETY: the chunk pointers are persistent mappings of upload buffers.
unsafe impl Send for Scratch {}

impl Drop for Scratch {
    fn drop(&mut self) {
        give_chunks(std::mem::take(&mut self.chunks));
    }
}

const SCRATCH_CHUNK: u64 = 4 << 20;
/// A list's first chunk: most
/// lists put a few constants or a rectangle's corners there, and every
/// list that did took 4 MiB of the PC's memory for it.
const SCRATCH_FIRST: u64 = 256 << 10;
const SCRATCH_MIDDLE: u64 = 1 << 20;

/// A list can grow through one intermediate chunk before taking full-sized
/// chunks. The caller handles requests larger than `SCRATCH_CHUNK` separately.
fn scratch_chunk_size(previous: Option<u64>, len: u64) -> u64 {
    if previous.is_none() && len <= SCRATCH_FIRST {
        SCRATCH_FIRST
    } else if previous.unwrap_or(0) < SCRATCH_MIDDLE && len <= SCRATCH_MIDDLE {
        SCRATCH_MIDDLE
    } else {
        SCRATCH_CHUNK
    }
}

#[cfg(test)]
#[test]
fn scratch_chunks_grow_without_undersizing_a_request() {
    assert_eq!(scratch_chunk_size(None, SCRATCH_FIRST), SCRATCH_FIRST);
    assert_eq!(scratch_chunk_size(None, SCRATCH_FIRST + 256), SCRATCH_MIDDLE);
    assert_eq!(
        scratch_chunk_size(Some(SCRATCH_FIRST), SCRATCH_MIDDLE),
        SCRATCH_MIDDLE,
    );
    assert_eq!(scratch_chunk_size(Some(SCRATCH_MIDDLE), 256), SCRATCH_CHUNK);
    assert_eq!(scratch_chunk_size(None, SCRATCH_MIDDLE + 256), SCRATCH_CHUNK);
    assert_eq!(
        scratch_chunk_size(Some(SCRATCH_FIRST), SCRATCH_MIDDLE + 1),
        SCRATCH_CHUNK,
    );
    assert_eq!(scratch_chunk_size(Some(SCRATCH_CHUNK), 256), SCRATCH_CHUNK);
}

#[cfg(test)]
#[test]
fn scratch_middle_tier_tradeoff_is_visible_for_escalating_lists() {
    // One 256 KiB request, then two 1 MiB requests. The second 1 MiB
    // request forces a 4 MiB chunk after the intermediate chunk fills.
    let first = scratch_chunk_size(None, SCRATCH_FIRST);
    let middle = scratch_chunk_size(Some(first), SCRATCH_MIDDLE);
    let last = scratch_chunk_size(Some(middle), SCRATCH_MIDDLE);
    assert_eq!(
        [first, middle, last],
        [SCRATCH_FIRST, SCRATCH_MIDDLE, SCRATCH_CHUNK],
    );

    // If the list stops after this growth, the 1 MiB tier retains 3 MiB
    // less than the previous 4 MiB allocation.
    let one_growth_with_middle = first + middle;
    let one_growth_without_middle = SCRATCH_FIRST + SCRATCH_CHUNK;
    assert_eq!(one_growth_with_middle, 5 * (1 << 18));
    assert_eq!(
        one_growth_without_middle - one_growth_with_middle,
        3 * (1 << 20),
    );

    let with_middle = first + middle + last;
    // Before the intermediate tier, both 1 MiB requests shared one 4 MiB
    // chunk. This documents the 1 MiB worst-case increase for this pattern.
    let without_middle = SCRATCH_FIRST + SCRATCH_CHUNK;
    assert_eq!(with_middle, 5 * (1 << 20) + (1 << 18));
    assert_eq!(without_middle, 4 * (1 << 20) + (1 << 18));
    assert_eq!(with_middle - without_middle, SCRATCH_MIDDLE);
}
/// The most bytes of chunks kept while no list holds them.
const SPARE_MOST: u64 = 128 << 20;

// Lists share their scratch chunks: a list takes a chunk when it first
// needs one, a small one first, and gives all of them back when it is
// reset or dropped, for the next list ([`SPARE`]). A list that kept every
// chunk it ever took (4 MiB each) for as long as it lived, used or not,
// and the host lists of held submissions, which live for one submission,
// each making theirs anew: some 57 upload buffers of 4 MiB made, zeroed
// and freed per frame of gameplay.

/// The lists' scratch memory (what draws read of constant buffer views
/// filled at submission, root views not on a 256-byte line, made
/// rectangles, replay tables) is in the card's memory, mapped for the CPU
/// to write, where the host has such heaps.
///
/// Upload memory is where vkd3d-proton chooses: in the card's memory
/// through the large BAR, within a budget of a sixteenth of the card, as
/// long as nothing was ever made in a GPU upload heap; from the first such
/// buffer on (the walks' page directory, `crate::memory`, or windows with
/// [`crate::shadow`]'s mapped windows) every upload buffer made is in the
/// PC's memory ("UPLOAD_HEAP memory will not use ReBar memory because the
/// game has allocated memory from the GPU_UPLOAD_HEAP in the past",
/// `libs/vkd3d/memory.c`), and every draw's constants are read over the
/// bus. A buffer asked for in a GPU upload heap is in the card's memory
/// whatever was made before. The CPU only writes scratch memory (fills at
/// submission, tables when recording); nothing reads it back.
///
/// Scratch chunks made in the card's memory, and their bytes.
pub(crate) static SCRATCH_ON_CARD: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// A buffer of `size` bytes for scratch memory: in the card's memory
/// ([`SCRATCH_ON_CARD`]) if the host supports GPU upload heaps and the card's
/// budget allows (`cardmem::try_place`), else upload memory. The placement
/// budget is only committed once the card-mapped allocation succeeds.
#[track_caller]
fn scratch_buffer(host: &Host, size: u64) -> Option<(ID3D12Resource, *mut u8)> {
    if host.card_mapped_supported()
        && let Some(reservation) = crate::cardmem::try_place(size, "a scratch chunk")
        && let Some(made) = host.card_mapped_buffer(Pool::Bind, size)
    {
        reservation.commit();
        crate::made::at("card-mapped buffer", size);
        SCRATCH_ON_CARD[0].fetch_add(1, Ordering::Relaxed);
        SCRATCH_ON_CARD[1].fetch_add(size, Ordering::Relaxed);
        return Some(made);
    }
    host.upload_buffer(Pool::Bind, size)
}

/// Things of some sizes that nothing holds now, kept for whoever next asks
/// for one of the same size.
struct Spare<T> {
    kept: Vec<(T, u64)>,
    bytes: u64,
}

impl<T> Spare<T> {
    const fn new() -> Self {
        Spare { kept: Vec::new(), bytes: 0 }
    }

    /// A kept thing of `size` bytes, the one given last.
    fn take(&mut self, size: u64) -> Option<T> {
        let at = self.kept.iter().rposition(|(_, s)| *s == size)?;
        self.bytes -= size;
        Some(self.kept.remove(at).0)
    }

    /// Keeps `thing` (`size` bytes) unless that takes the kept bytes past
    /// `most`: then it comes back.
    fn give(&mut self, thing: T, size: u64, most: u64) -> Option<T> {
        if self.bytes + size > most {
            return Some(thing);
        }
        self.bytes += size;
        self.kept.push((thing, size));
        None
    }

    /// Removes every kept entry matching `pred`, updating `bytes` and
    /// returning the removed entries to be dropped outside the lock.
    fn drain_where(&mut self, mut pred: impl FnMut(&T) -> bool) -> Vec<(T, u64)> {
        let mut removed = Vec::new();
        let mut i = 0;
        while i < self.kept.len() {
            if pred(&self.kept[i].0) {
                let (thing, size) = self.kept.swap_remove(i);
                self.bytes -= size;
                removed.push((thing, size));
            } else {
                i += 1;
            }
        }
        removed
    }
}

/// Scratch chunks no list holds.
static SPARE: Mutex<Spare<Chunk>> = Mutex::new(Spare::new());

/// A scratch chunk of `size` bytes: one kept ([`SPARE`]) or a new one.
fn take_chunk(host: &Host, size: u64) -> Option<Chunk> {
    if let Some(chunk) = SPARE.lock().unwrap_or_else(|e| e.into_inner()).take(size)
    {
        ALIVE[3].fetch_sub(1, Ordering::Relaxed);
        ALIVE[4].fetch_sub(size, Ordering::Relaxed);
        ALIVE[5].fetch_add(1, Ordering::Relaxed);
        return Some(chunk);
    }
    let (buffer, data) = scratch_buffer(host, size)?;
    name(&buffer, || "list scratch".into());
    // SAFETY: a live buffer.
    let gpu = unsafe { buffer.GetGPUVirtualAddress() };
    // SAFETY: as above; a plain query.
    let card = unsafe {
        let mut heap = D3D12_HEAP_PROPERTIES::default();
        buffer.GetHeapProperties(Some(&mut heap), None).is_ok() && heap.Type.0 == 5 // GPU_UPLOAD
    };
    ALIVE[1].fetch_add(1, Ordering::Relaxed);
    ALIVE[2].fetch_add(size, Ordering::Relaxed);
    Some(Chunk {
        buffer,
        data: data as usize,
        gpu,
        card,
    })
}

/// A list is done with `chunks` (it was reset after its submissions ran,
/// or dropped): kept for the next list, or freed past [`SPARE_MOST`] and
/// without the pool.
fn give_chunks(chunks: Vec<(Chunk, u64)>) {
    if chunks.is_empty() {
        return;
    }
    let mut freed = Vec::new();
    {
        let mut spare = SPARE.lock().unwrap_or_else(|e| e.into_inner());
        for (chunk, size) in chunks {
            match spare.give(chunk, size, SPARE_MOST) {
                None => {
                    ALIVE[3].fetch_add(1, Ordering::Relaxed);
                    ALIVE[4].fetch_add(size, Ordering::Relaxed);
                }
                Some(chunk) => {
                    ALIVE[1].fetch_sub(1, Ordering::Relaxed);
                    ALIVE[2].fetch_sub(size, Ordering::Relaxed);
                    freed.push(chunk);
                }
            }
        }
    }
    // Freed outside the lock.
    drop(freed);
}

/// Drops idle card-mapped scratch chunks from [`SPARE`] outside the lock when
/// VRAM usage is over target so low-VRAM / ReBAR cards do not keep up to
/// [`SPARE_MOST`] of idle `GPU_UPLOAD` scratch pinned in VRAM.
fn trim_spare_scratch() {
    let freed = {
        let mut spare = SPARE.lock().unwrap_or_else(|e| e.into_inner());
        let removed = spare.drain_where(|c| c.card);
        for &(_, size) in &removed {
            ALIVE[3].fetch_sub(1, Ordering::Relaxed);
            ALIVE[4].fetch_sub(size, Ordering::Relaxed);
            ALIVE[1].fetch_sub(1, Ordering::Relaxed);
            ALIVE[2].fetch_sub(size, Ordering::Relaxed);
        }
        removed
    };
    // Freed outside the lock.
    drop(freed);
}

/// What the host keeps for copies in the card's own memory
/// ([`crate::shadow::cards`]): three lists of ours and the compare.
struct CardWork {
    /// Before a submission's lists: what changed on the copies' CPU side
    /// goes to their card side. Those not in use: a plan takes one and
    /// gives it back when its submission has run (`Host::card_done`), so
    /// that submissions sent ahead ([`late`]) each have their own.
    sync: Vec<Prelude>,
    /// After them, in the same submission: the compare of the declared
    /// ranges with their bytes from before. As `sync`.
    check: Vec<Prelude>,
    /// After it ran: the pieces that differ come down.
    fetch: Prelude,
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
    /// One dword per piece compared, set where the piece differs: PC
    /// memory, mapped (buffer, mapping, bytes).
    differs: (ID3D12Resource, usize, u64),
    /// Where the pieces that differ are fetched to: PC memory, mapped.
    fetched: Option<(ID3D12Resource, usize, u64)>,
    /// The dwords of `differs` taken by plans whose results were not read
    /// yet.
    taken: u32,
    /// Plans made and not done with (`Host::card_done`).
    out: u32,
    /// The fetch inside flights ([`inflight_fetch`]), if it is on and was
    /// made.
    inflight: Option<CardInflight>,
}

/// What the fetch inside flights needs ([`inflight_fetch`], [`CARD_FETCH`]).
struct CardInflight {
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
    /// PC memory, mapped (buffer, mapping, bytes): one dword per dword of
    /// `CardWork::differs`, the ticket entry of that piece (or [`INFLIGHT_NONE`]).
    table: (ID3D12Resource, usize, u64),
    /// Device-local (`DEFAULT` VRAM) 32-bit monotonic ticket counter for
    /// `InterlockedAdd` in [`CARD_FETCH`], avoiding serialized PCIe atomics
    /// against system-RAM `table`.
    counter: ID3D12Resource,
    /// 256-byte mapped upload buffer with dword 0 zeroed; copied into
    /// `counter[0]` once on the GPU before the first [`CARD_FETCH`].
    counter_zero: ID3D12Resource,
    /// Whether `counter[0]` has been explicitly zeroed on the GPU.
    counter_zeroed: bool,
    /// PC memory, mapped (buffer, mapping, slots of [`INFLIGHT_SLOT`]
    /// bytes): where the pieces come down.
    fetched: (ID3D12Resource, usize, u32),
    /// Every ticket below it belongs to a landed flight: its slot may be
    /// written over. Raised by the thread that lands flights; read when a
    /// compare's list is recorded (an older value only gives fewer slots).
    landed: u32,
    /// What fetches the old way brought (copy, offsets, and the highest
    /// send whose lists were surely on the queue ahead of the fetch: its
    /// order of the queue less one). A flight sent at or before that ran
    /// ahead of the fetch, so the CPU's side holds those bytes as the card
    /// had them after the flight, or newer: the flight's own slot is older
    /// there and is not merged there. Dropped once every flight sent up to
    /// it has landed.
    brought: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize, u64)>,
}

// SAFETY: D3D12 objects (free-threaded) and persistent mappings, used only
// under the submission lock.
unsafe impl Send for CardWork {}

static CARD_WORK: Mutex<Option<CardWork>> = Mutex::new(None);

pub(crate) fn root_param_constants(
    shader_register: u32,
    num_32bit_values: u32,
) -> D3D12_ROOT_PARAMETER {
    D3D12_ROOT_PARAMETER {
        ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
        Anonymous: D3D12_ROOT_PARAMETER_0 {
            Constants: D3D12_ROOT_CONSTANTS {
                ShaderRegister: shader_register,
                RegisterSpace: 0,
                Num32BitValues: num_32bit_values,
            },
        },
        ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
    }
}

pub(crate) fn root_param_descriptor(
    parameter_type: D3D12_ROOT_PARAMETER_TYPE,
    shader_register: u32,
) -> D3D12_ROOT_PARAMETER {
    D3D12_ROOT_PARAMETER {
        ParameterType: parameter_type,
        Anonymous: D3D12_ROOT_PARAMETER_0 {
            Descriptor: D3D12_ROOT_DESCRIPTOR {
                ShaderRegister: shader_register,
                RegisterSpace: 0,
            },
        },
        ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
    }
}

/// Serializes and creates a root signature from `params` without relying on
/// HLSL `[RootSignature(...)]`, which Wine's `vkd3d-shader` drops.
pub(crate) fn root_signature_from_params(
    device: &ID3D12Device,
    params: &[D3D12_ROOT_PARAMETER],
) -> windows::core::Result<ID3D12RootSignature> {
    let desc = D3D12_ROOT_SIGNATURE_DESC {
        NumParameters: params.len() as u32,
        pParameters: params.as_ptr(),
        NumStaticSamplers: 0,
        pStaticSamplers: std::ptr::null(),
        Flags: D3D12_ROOT_SIGNATURE_FLAG_NONE,
    };
    // SAFETY: `desc` points at the live `params` slice and the serialized
    // blob bytes are consumed completely before `blob` is dropped.
    unsafe {
        let mut blob: Option<windows::Win32::Graphics::Direct3D::ID3DBlob> = None;
        D3D12SerializeRootSignature(&desc, D3D_ROOT_SIGNATURE_VERSION_1, &mut blob, None)?;
        let blob = blob.ok_or_else(windows::core::Error::empty)?;
        let bytes =
            std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize());
        device.CreateRootSignature(0, bytes)
    }
}

pub(crate) fn card_compare_root_signature(
    device: &ID3D12Device,
) -> windows::core::Result<ID3D12RootSignature> {
    root_signature_from_params(
        device,
        &[
            root_param_constants(0, 6),
            root_param_descriptor(D3D12_ROOT_PARAMETER_TYPE_SRV, 0),
            root_param_descriptor(D3D12_ROOT_PARAMETER_TYPE_UAV, 0),
            root_param_descriptor(D3D12_ROOT_PARAMETER_TYPE_UAV, 1),
        ],
    )
}

/// [`CARD_FETCH`]'s root signature: 8 constants, the copy (`t0`), the
/// compare's results (`u0`), the tickets' table (`u1`), the slots (`u2`),
/// and the VRAM ticket counter (`u3`).
pub(crate) fn card_fetch_root_signature(device: &ID3D12Device) -> windows::core::Result<ID3D12RootSignature> {
    root_signature_from_params(
        device,
        &[
            root_param_constants(0, 8),
            root_param_descriptor(D3D12_ROOT_PARAMETER_TYPE_SRV, 0),
            root_param_descriptor(D3D12_ROOT_PARAMETER_TYPE_UAV, 0),
            root_param_descriptor(D3D12_ROOT_PARAMETER_TYPE_UAV, 1),
            root_param_descriptor(D3D12_ROOT_PARAMETER_TYPE_UAV, 2),
            root_param_descriptor(D3D12_ROOT_PARAMETER_TYPE_UAV, 3),
        ],
    )
}

/// The compare of a declared range of a copy in the card's memory with
/// its bytes from before, a group of 64 threads per 64 KiB piece (cut at
/// multiples of 64 KiB of title memory, as `Shadow::card_piece` cuts
/// them): `differs` gets a dword per piece, 1 where a byte differs. The
/// constants: the first piece, where the copy starts in its piece 0, the
/// copy's buffer in bytes (a multiple of 64 KiB), the pieces, the first
/// piece's dword in `differs` in bytes, and 0 (the hashes are stored) or
/// else compared with those stored (2: and then stored). `hashes` holds
/// 16 bytes per piece: the hash of its bytes when they were last sent up
/// (or hashed whole, the first time). The offsets are widened to 16 bytes;
/// buffers are multiples of 64 KiB, and a piece flagged for a byte just
/// outside the range costs a fetch that finds nothing.
///
/// The threads take the piece's 16-byte steps in turn, 64 each, and their
/// hashes are summed. One thread per piece made 4,096 loads one after the
/// other, so a pass took milliseconds however few its pieces, and a wide
/// one left the card's load units waiting. A change in the steps of one
/// thread always changes that thread's hash; the last mixing keeps changes
/// in several threads from cancelling out in the sum.
/// Written with structured buffers of dwords, the root signature
/// [`card_compare_root_signature`]'s, a group's hashes summed by its first
/// thread from shared memory, no atomics there: the author's
/// `ByteAddressBuffer`/`Load4` form and embedded root signature are not
/// taken by Wine's own compiler (vkd3d-shader, `D3DCOMPILER_DLL=`); under Wine
/// Microsoft's is loaded. Whether Wine's takes the shared memory and
/// the group barrier is not checked. A compile failure turns copies in the
/// card's memory off (`make_card_work`).
/// shortcut: the final mixing is not one-to-one, so a change in one thread's
/// steps changes its hash before that mixing, not certainly after it.

pub(crate) const CARD_COMPARE_WIDE: &str = r#"
cbuffer Span : register(b0) {
    uint first;
    uint skew;
    uint size;
    uint pieces;
    uint out_at;
    uint compare;
};
StructuredBuffer<uint4> now : register(t0);
RWStructuredBuffer<uint4> hashes : register(u0);
RWStructuredBuffer<uint> differs : register(u1);
groupshared uint4 part[64];
[numthreads(64, 1, 1)]
void main(uint3 group : SV_GroupID, uint t : SV_GroupIndex) {
    uint piece = first + group.x;
    uint lo = piece * 65536u;
    lo = lo > skew ? lo - skew : 0u;
    uint hi = min((piece + 1u) * 65536u - skew, size);
    lo = lo & ~15u;
    hi = (hi + 15u) & ~15u;
    uint4 h = uint4(0x9E3779B9u, 0x85EBCA6Bu, 0xC2B2AE35u, 0x27D4EB2Fu) ^ ((t + 1u) * 0x9E3779B1u);
    [loop]
    for (uint at = lo + t * 16u; at < hi; at += 1024u) {
        uint4 v = now[at >> 4u];
        h = (h ^ v) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
    }
    // Two rounds in which every word goes into every other.
    h = (h ^ (h >> 16)) * 0x85EBCA6Bu;
    h += h.yzwx;
    h = (h ^ (h >> 13)) * 0xC2B2AE35u;
    h += h.zwxy;
    h ^= h >> 16;
    part[t] = h;
    GroupMemoryBarrierWithGroupSync();
    [unroll]
    for (uint s = 32u; s > 0u; s >>= 1u) {
        if (t < s) {
            part[t] += part[t + s];
        }
        GroupMemoryBarrierWithGroupSync();
    }
    if (t != 0u || group.x >= pieces) return;
    uint4 all = part[0];
    if (compare != 0u) {
        uint4 old = hashes[piece];
        differs[(out_at / 4u) + group.x] = any(all != old) ? 1u : 0u;
        if (compare == 2u) {
            hashes[piece] = all;
        }
    } else {
        hashes[piece] = all;
    }
}
"#;

/// Whether the pieces a flight's compare flags come down to the PC inside
/// the flight itself: with [`late`].
///
/// With the relay the thread that lands flights fetched the flagged pieces
/// with a list of its own on the host's queue, the one the submitting
/// thread keeps filling: the fetch ran behind every flight sent meanwhile.
/// Measured on an RTX 3070 Laptop: 140.9 ms a frame of that thread waiting
/// for fetches, for 63 pieces (3.2 MB) in about five fetches, some 28 ms a
/// fetch spent queued behind newer flights; and the submitting thread
/// waited 81.7 ms a frame in "title memory read" settles for that thread.
///
/// So the compare's list does the fetch: right behind the
/// compare, [`CARD_FETCH`] copies each piece it flagged into a slot of a
/// buffer in the PC's memory ([`CardInflight`]), so when the flight's fence
/// is reached its bytes are there, and the landing merges them
/// (`Shadow::card_merge_relay`) with no list, signal or wait of its own.
/// The merge's "fetched after" is the flight's own send number
/// (`CardPlan::sent_as`): see [`Host::relay_card_back`] for why that is
/// exact and when a landing falls back to the old fetch.
///
/// One run (RTX 5090, fetching inside flights): 1,446 pieces (89 MB) a frame merged with no
/// fetch of their own, none fetched the old way, none overflowing the
/// slots; the relay's waits for fetches went from 78.8 ms a frame (in an earlier run) to
/// 0, the settles for title memory read from 77 to 44 ms a frame, the frame
/// from 255-310 ms to 210-232 ms, the picture right. What it costs where
/// nothing is flagged: one dispatch of one group per compared piece, behind
/// the compare in the same list, that writes the piece's table entry.
fn inflight_fetch() -> bool {
    late()
}

/// The bytes of the PC's memory pieces fetched inside flights go to
/// ([`inflight_fetch`]): 64 MiB, 1,024 slots ([`inflight_slots`]). A
/// flight whose flagged pieces find no free slot lands the old way.
const INFLIGHT_FETCH_BYTES: u64 = 64 << 20;

/// A slot of [`CARD_FETCH`]: a 64 KiB piece as the compare cuts it, widened
/// to 16 bytes at both ends (one more 16-byte step where the copy does not
/// start at a multiple of 16 in its piece).
pub(crate) const INFLIGHT_SLOT: u64 = (64 << 10) + 16;
const _: () = assert!(INFLIGHT_SLOT == 4097 * 16);

/// The slots for `bytes` asked of [`INFLIGHT_FETCH_BYTES`]: one per 64 KiB,
/// rounded down to a power of two (at least 1, at most 2^15: the shader's
/// byte offsets into the slots are 32-bit), so that
/// `ticket % slots` runs on without a jump when the 32-bit ticket wraps
/// (2^32 is a multiple of it; with 1,023 slots it would jump by 4 and two
/// tickets in the air could share a slot). The buffer is `slots` times
/// [`INFLIGHT_SLOT`], a little over `bytes`.
pub(crate) fn inflight_slots(bytes: u64) -> u32 {
    let wanted = (bytes >> 16).clamp(1, 1 << 15);
    1u32 << (63 - wanted.leading_zeros())
}

/// [`CARD_FETCH`]'s table entry for a piece the compare did not flag.
pub(crate) const INFLIGHT_NONE: u32 = 0xffff_ffff;

/// Where piece `i` of `span` starts in its [`CARD_FETCH`] slot, as an
/// offset of the copy: the compare's lower bound of the piece, widened down
/// to 16 bytes ([`CARD_COMPARE_WIDE`], before clamping to the declared range).
/// What `Shadow::card_piece` gives for the piece lies at or above it, and
/// within [`INFLIGHT_SLOT`] of it.
pub(crate) fn inflight_piece_from(span: &crate::shadow::CardSpan, i: u32) -> usize {
    let lo = (span.first + i) as usize * 65536;
    let lo = lo.saturating_sub(span.skew as usize);
    lo & !15
}

/// Whether the ticket `k` of [`CARD_FETCH`]'s counter gets a slot, with
/// every ticket below `floor` landed and `slots` slots: the slot is
/// `k % slots`. The tickets of flights still in the air are at or above
/// `floor` (they are taken in the order the compares run, which is the
/// line's: two compares on different host queues are ordered by a wait,
/// [`meet`]; and flights land in the line's order), so two that get a
/// slot are fewer than `slots` apart and never share one. The arithmetic
/// of the shader.
pub(crate) fn inflight_gets_slot(k: u32, floor: u32, slots: u32) -> bool {
    k.wrapping_sub(floor) < slots
}

/// The fetch inside a flight ([`inflight_fetch`]), run in the compare's list
/// right behind the compare of a declared range (a compute UAV barrier between):
/// one group per piece (looping where a range has more than 65,535); where
/// `differs` flags the piece, its first thread takes a ticket from the VRAM
/// `counter` (`u3`, avoiding PCIe atomics) and, if [`inflight_gets_slot`], the
/// group copies the piece as 128-bit `uint4` elements, cut and widened as the
/// compare hashes it, into slot `ticket % slots` of `fetched`. Every piece's
/// entry in `table` (dword `out_at / 4 + i`) is written: the ticket, also one
/// that got no slot (the landing repeats the test with the plan's `landed`), or
/// [`INFLIGHT_NONE`].
pub(crate) const CARD_FETCH: &str = r#"
#define SLOT_Q 4097u
#define NONE 0xffffffffu
cbuffer Span : register(b0) {
    uint first;    // the first piece
    uint skew;     // where the copy starts in its piece 0
    uint size;     // the copy's buffer, in bytes (a multiple of 64 KiB)
    uint pieces;
    uint out_at;   // the first piece's dword in `differs`, in bytes
    uint landed;   // every ticket below it is landed
    uint slots;    // slots of `fetched`
    uint groups;   // groups dispatched
};
StructuredBuffer<uint4> now : register(t0);
RWStructuredBuffer<uint> differs : register(u0);
RWStructuredBuffer<uint> table : register(u1);
RWStructuredBuffer<uint4> fetched : register(u2);
RWStructuredBuffer<uint> counter : register(u3);
groupshared uint ticket;
[numthreads(64, 1, 1)]
void main(uint3 group : SV_GroupID, uint t : SV_GroupIndex) {
    [loop]
    for (uint i = group.x; i < pieces; i += groups) {
        if (t == 0u) {
            uint entry = NONE;
            if (differs[(out_at / 4u) + i] != 0u) {
                uint k;
                InterlockedAdd(counter[0], 1u, k);
                entry = k;
            }
            table[(out_at / 4u) + i] = entry;
            ticket = entry;
        }
        GroupMemoryBarrierWithGroupSync();
        uint k = ticket;
        GroupMemoryBarrierWithGroupSync();
        if (k != NONE && (k - landed) < slots) {
            uint piece = first + i;
            uint lo = piece * 65536u;
            lo = lo > skew ? lo - skew : 0u;
            uint hi = min((piece + 1u) * 65536u - skew, size);
            lo = lo & ~15u;
            hi = (hi + 15u) & ~15u;
            uint into = (k % slots) * SLOT_Q;
            [loop]
            for (uint at = lo + t * 16u; at < hi; at += 1024u) {
                uint q = at >> 4u;
                uint dq = into + ((at - lo) >> 4u);
                fetched[dq] = now[q];
            }
        }
    }
}
"#;

/// Narrow enhanced global barrier between [`CARD_COMPARE_WIDE`] and
/// [`CARD_FETCH`]: compute-only UAV dependency for `differs`.
const CARD_FETCH_BEFORE_BARRIER: crate::barriers::Global = crate::barriers::Global {
    sync: [crate::barriers::SYNC_COMPUTE_SHADING, crate::barriers::SYNC_COMPUTE_SHADING],
    access: [crate::barriers::ACCESS_UNORDERED_ACCESS, crate::barriers::ACCESS_UNORDERED_ACCESS],
};

/// Since the last frame-rate line, of our own passes over copies in the
/// card's memory: hash passes after ranges were sent up, the pieces they
/// hashed, and compare passes after the lists.
static CARD_PASSES: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// One declared range of a copy in the card's memory, in a submission.
struct CardRange {
    shadow: std::sync::Arc<crate::shadow::Shadow>,
    /// As declared (title addresses), for the statistics.
    declared: (usize, usize),
    span: crate::shadow::CardSpan,
    /// Its first piece's dword in the compare's results.
    at: u32,
    /// Whether the card compares it; else every piece is fetched.
    compared: bool,
}

/// What a submission does for copies in the card's memory.
struct CardPlan {
    ranges: Vec<CardRange>,
    /// The compare, run after the submission's lists.
    check: Option<ID3D12CommandList>,
    /// The copies whose card side was brought up to date, alive until the
    /// submission has run.
    _synced: Vec<std::sync::Arc<crate::shadow::Shadow>>,
    /// The lists of ours the plan recorded (whether the compare, the
    /// list), given back by `Host::card_done`.
    lists: Vec<(bool, Prelude)>,
    /// With [`late`], the number of this plan's send of changed ranges
    /// (`QUEUE_ORDER`); else 0.
    sent_as: u64,
    /// Whether the compare's list fetches the flagged pieces itself
    /// ([`inflight_fetch`]): every compared range has its [`CARD_FETCH`].
    inflight: bool,
    /// The `CardInflight::landed` its [`CARD_FETCH`] was told: which of its
    /// tickets got a slot ([`inflight_gets_slot`]).
    inflight_landed: u32,
}

/// What made a copy or fill step (`Step::Copy`, `Step::Fill`), for the
/// steps' counts (`crate::safecopy::steps_line`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum StepFrom {
    /// The title's buffer-region copy (`list.rs`, `copy_buffer_region`).
    CopyRegion,
    /// The title's copy of a whole buffer (`list.rs`, `copy_resource`).
    CopyResource,
    /// A constant buffer view in a descriptor table (`draw.rs`).
    FillTable,
    /// A root constant buffer view not on 256 bytes (`draw.rs`,
    /// `root_view`).
    FillRoot,
    /// A block the list handed out to the title (`draw.rs`,
    /// `upload_view`).
    FillUpload,
    /// A texture copy's source footprint in a buffer (`list.rs`).
    FillFootprint,
}

impl StepFrom {
    #[cfg(feature = "diagnostics")]
    pub(crate) const N: usize = 6;
    #[cfg(feature = "diagnostics")]
    pub(crate) const ALL: [StepFrom; Self::N] =
        [Self::CopyRegion, Self::CopyResource, Self::FillTable, Self::FillRoot, Self::FillUpload, Self::FillFootprint];

    #[cfg(feature = "diagnostics")]
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::CopyRegion => "title buffer-region copies",
            Self::CopyResource => "title whole-buffer copies",
            Self::FillTable => "fills for table constant views",
            Self::FillRoot => "fills for root constant views not on 256 bytes",
            Self::FillUpload => "fills of upload blocks",
            Self::FillFootprint => "fills of texture copy footprints",
        }
    }
}

/// One piece of submission-time work, in recorded order.
enum Step {
    /// A copy into title memory (destination, source, bytes, what made
    /// it): the title's buffer copies, which later refreshes must see.
    Copy(usize, usize, usize, StepFrom),
    /// A copy of title memory into the list's own upload memory
    /// (destination, source, bytes, what made it).
    Fill(usize, usize, usize, StepFrom),
    /// Brings a range (address, bytes) of a buffer's host copy up to date:
    /// once per submission, whichever lists ask, until a `Copy` or `Run`
    /// intervenes. With who asked (diagnostics, `crate::askwhy`).
    Refresh(std::sync::Arc<crate::shadow::Shadow>, usize, usize, Ask),
    /// Work that may write title memory.
    Run(Box<dyn Fn() + Send>),
    /// Work that writes host memory only.
    Host(Box<dyn Fn() + Send>),
    /// Work that writes host memory only, reading title memory `(address, bytes)`.
    HostRead(usize, usize, Box<dyn Fn() + Send>),
    /// Shaders write a range (address, bytes) of a buffer's host copy.
    GpuWrite(std::sync::Arc<crate::shadow::Shadow>, usize, usize),
    /// Brings exactly a range (address, bytes) of a buffer's host copy up
    /// to date, copied whole from title memory with nothing asked of the
    /// guards: a root view read by the engine's size (`crate::rootsize`).
    /// The checks of submissions sent ahead ([`late`]) take it as a read of
    /// title memory, as they take a `Refresh`; it is never done on the card
    /// behind the flights ([`plan_card_order`]).
    Exact(std::sync::Arc<crate::shadow::Shadow>, usize, usize, Ask),
}

/// What a list does on the CPU when it is submitted: copies between host
/// memory regions (title buffers, upload buffers and buffer copies), and
/// the upload buffers its GPU commands read, kept until the list is reset.
#[derive(Default)]
struct Deferred {
    /// Destination, source, bytes.
    copies: Vec<Step>,
    uploads: Vec<ID3D12Resource>,
    /// The bytes of `uploads` (counted in [`ALIVE`] while they are held).
    upload_bytes: u64,
    /// Host objects the list's commands name (pipelines, root signatures,
    /// resources): the title may release its objects before it submits the
    /// list.
    kept: Vec<windows::core::IUnknown>,
    /// Host state objects (such as bound descriptor heaps) kept alive until
    /// the list is reset without counting as executable GPU work in
    /// [`HostList::untouched`] or [`HostList::idle`].
    kept_state: Vec<windows::core::IUnknown>,
    /// The objects of `kept` and `kept_state`, by interface pointer: each is
    /// kept once however often the list's commands name it.
    kept_ids: FastSet<usize>,
    /// Host copies whose card buffer is the layer's that the list's commands
    /// read or write, each once, by pointer ([`HostList::hold_copy`]).
    copies_held: FastMap<usize, std::sync::Arc<crate::shadow::Shadow>>,
    /// What else the list's commands need alive until it has run: a DLSS
    /// feature it evaluated (`crate::dlss`).
    held: Vec<Box<dyn std::any::Any + Send>>,
    /// Buffer ranges refreshed since the last title copy (host copy,
    /// address, bytes): refreshing them again would find the same bytes.
    refreshed: FastSet<(usize, usize, usize)>,
    /// Textures the list has used ([`HostList::first_use`]).
    textures: FastSet<usize>,
    /// Last copied source `write_gen` per `(placed_alias, source_copy_ptr, subresource)`
    /// on this list ([`HostList::alias_subresource_stale`]).
    alias_gen: FastMap<(usize, usize, u32), u64>,
    /// Bottom-of-pipe writes, done once the list has run: address, what,
    /// bytes.
    writes: Vec<(usize, crate::queue::Written, usize)>,
    /// Textures read back (texture to buffer copies), done once the list
    /// has run: the host buffer the list copies the texels into, the title
    /// memory they go to, the bytes of a row, the rows, the title's row
    /// pitch.
    backs: Vec<(ID3D12Resource, usize, [usize; 3])>,
    /// For `crate::copyback`: the textures the list moved into a write
    /// state, by resource, with their host copies.
    wrote: FastMap<usize, std::sync::Arc<crate::resource::HostTexture>>,
    /// For `crate::copyback`: the copies into textures' readback buffers
    /// recorded behind the list's submission, counted once it has run.
    texture_backs: Vec<crate::copyback::Back>,
    /// For `crate::copyback`: the ranges of readback objects the list
    /// declared written, grouped by the copy for each generation.
    readbacks: Vec<crate::copyback::readbacks::Writes>,
    /// For `crate::copyback`: the copies of readback objects recorded
    /// behind the list's submission, landed once it has run.
    readback_backs: Vec<crate::copyback::readbacks::Back>,
    /// Host callbacks run once after this list's GPU work completes (`read_backs`),
    /// and dropped without running if the list is reset or discarded unsubmitted.
    on_complete: Vec<Box<dyn FnOnce() + Send>>,
    /// Whether the indirect-work budget is zeroed for this recording (a
    /// step on the CPU, or in the list for the card's copy).
    budget_zeroed: bool,
    /// The bytes of the indirect scratch buffer the clamps of this
    /// recording wrote, from its start ([`HostList::indirect_slot`]).
    indirect_used: u64,
    /// Buffer objects (`crate::bufobj`) the list used while a write lock
    /// on them was open, each once: their bytes go up at its submission.
    open_uses: Vec<std::sync::Arc<crate::bufobj::Object>>,
    /// Fills of table constant views done at the list's close instead of
    /// as steps (`crate::fillclose`).
    at_close: crate::fillclose::AtClose,
    /// Diagnostics: the constants the list reads in the heap view, and
    /// their bytes at its submission (`crate::constcheck`).
    #[cfg(feature = "diagnostics")]
    heap_constants: crate::constcheck::Held,
    /// Diagnostics, with the fed heap's check: the ranges of the fed heap
    /// the list's binds read, compared at its submission with what went up
    /// (`crate::heapfeed::Reads`).
    #[cfg(feature = "diagnostics")]
    fed_reads: crate::heapfeed::Reads,
    /// Whether this list reads or writes host ray-tracing acceleration structures,
    /// instance arrays, or the positions pool (`crate::rt`; `larpcity/larp#5507`).
    rt_read: bool,
    rt_write: bool,
    /// The list ends at a bottom-of-pipe value write that a queue may wait
    /// for (`crate::list`'s cut at such a write): its submission signals
    /// the host queue's fence right behind it ([`Host::submit`]).
    ends_at_write: bool,
}

impl Deferred {
    /// Holds `buffer` (`size` bytes of upload memory) until the list is
    /// reset.
    fn hold_upload(&mut self, buffer: ID3D12Resource, size: u64) {
        ALIVE[6].fetch_add(1, Ordering::Relaxed);
        ALIVE[7].fetch_add(size, Ordering::Relaxed);
        self.upload_bytes += size;
        self.uploads.push(buffer);
    }
}

impl Deferred {
    /// What dropping it and taking a new one did, keeping the containers'
    /// capacity ([`Reuse`]): the counts of [`Drop`] first, then each field
    /// in the order of its declaration, the order they were dropped in.
    fn clear(&mut self) {
        let Deferred {
            copies,
            uploads,
            upload_bytes,
            kept,
            kept_state,
            kept_ids,
            copies_held,
            held,
            refreshed,
            textures,
            alias_gen,
            writes,
            backs,
            wrote,
            texture_backs,
            readbacks,
            readback_backs,
            on_complete,
            budget_zeroed,
            indirect_used,
            open_uses,
            at_close,
            #[cfg(feature = "diagnostics")]
            heap_constants,
            #[cfg(feature = "diagnostics")]
            fed_reads,
            rt_read,
            rt_write,
            ends_at_write,
        } = self;
        ALIVE[6].fetch_sub(uploads.len() as u64, Ordering::Relaxed);
        ALIVE[7].fetch_sub(*upload_bytes, Ordering::Relaxed);
        copies.reuse();
        uploads.reuse();
        *upload_bytes = 0;
        kept.reuse();
        kept_state.reuse();
        kept_ids.reuse();
        copies_held.reuse();
        held.reuse();
        refreshed.reuse();
        textures.reuse();
        alias_gen.reuse();
        writes.reuse();
        backs.reuse();
        wrote.reuse();
        texture_backs.reuse();
        readbacks.reuse();
        readback_backs.reuse();
        on_complete.reuse();
        *budget_zeroed = false;
        *indirect_used = 0;
        open_uses.reuse();
        at_close.reuse();
        #[cfg(feature = "diagnostics")]
        heap_constants.reuse();
        #[cfg(feature = "diagnostics")]
        fed_reads.reuse();
        *rt_read = false;
        *rt_write = false;
        *ends_at_write = false;
    }
}

/// The most bytes of capacity one container of a list's ([`Deferred`],
/// `crate::draw::State`) keeps across the list's reset; one that grew
/// past it is let go and starts empty, as every one did before. A list's
/// reset dropped every container, and each recording grew them again
/// (a run's profile: heap allocation 6% of the recording threads'
/// samples, with the vectors' and maps' growth among it). The bound keeps
/// one large recording from holding its memory for the run on a host list
/// that later records little (host lists move between the title's lists
/// through `crate::list`'s idle ones; rtoff1 had 887 alive), and bounds
/// what clearing a map costs (it walks the map's whole capacity). Not
/// measured: how large lists' containers grow.
pub(crate) const KEEP_BYTES: usize = 256 << 10;

/// The per-list maps' and sets' hasher: their keys are pointers,
/// addresses and small numbers the layer makes, each mixed once
/// (`crate::descriptor::stage::KeyHasher`) in place of SipHash.
pub(crate) type FastHash = std::hash::BuildHasherDefault<crate::descriptor::stage::KeyHasher>;
pub(crate) type FastMap<K, V> = std::collections::HashMap<K, V, FastHash>;
pub(crate) type FastSet<K> = std::collections::HashSet<K, FastHash>;

/// Emptied for the next use, with its capacity kept up to [`KEEP_BYTES`].
/// The elements are dropped in the same order either way.
pub(crate) trait Reuse {
    fn reuse(&mut self);
}

impl<T> Reuse for Vec<T> {
    fn reuse(&mut self) {
        if self.capacity().saturating_mul(std::mem::size_of::<T>()) > KEEP_BYTES {
            *self = Vec::new();
        } else {
            self.clear();
        }
    }
}

impl<K, V, S: Default> Reuse for std::collections::HashMap<K, V, S> {
    fn reuse(&mut self) {
        if self.capacity().saturating_mul(std::mem::size_of::<(K, V)>()) > KEEP_BYTES {
            *self = Self::default();
        } else {
            self.clear();
        }
    }
}

impl<K, S: Default> Reuse for std::collections::HashSet<K, S> {
    fn reuse(&mut self) {
        if self.capacity().saturating_mul(std::mem::size_of::<K>()) > KEEP_BYTES {
            *self = Self::default();
        } else {
            self.clear();
        }
    }
}

impl Drop for Deferred {
    fn drop(&mut self) {
        ALIVE[6].fetch_sub(self.uploads.len() as u64, Ordering::Relaxed);
        ALIVE[7].fetch_sub(self.upload_bytes, Ordering::Relaxed);
    }
}

/// Whether a queue's submissions go to the card without a wait for each:
/// always but in the timing run (`LARP_GPU_TIMING`, which waits for
/// every list on its own).
///
/// Every submission was prepared, sent, waited for and copied back before
/// the next one was looked at, so the card stood idle while we prepared
/// and we stood idle while it ran: in one run a frame of 446 ms is 134 ms of
/// preparing, 194 ms of waiting and 78 ms of copying back, one after the
/// other, on the one thread that submits.
///
/// So a queue's submission is sent and joins a line of "flights"
/// ([`Flight`]); the thread goes on to the next one while the card runs.
/// A thread of its own ([`relay_worker`]) lands flights as soon as the
/// card has run them, in the order they were sent and without the
/// submission lock: it fetches and merges what their shaders wrote to
/// copies in the card's memory, compares and merges the other copies,
/// frees the flights' ranges, and then does their read-backs, their
/// bottom-of-pipe writes and the fence signals behind them, in the line's
/// order. The submitting thread meanwhile prepares and sends the next
/// submissions. Where the title, or our own preparing, can observe what
/// the flights do, [`Host::settle`] waits until that thread has landed
/// what is in the air. Those points, exactly:
///
/// 1. a synchronous submission of ours ([`Host::execute`]): a read-back or
///    map of a texture, a clear or upload run at once;
/// 2. the next submission reads title memory that a flight's shaders may
///    write: a title buffer copy, a fill of upload memory, a texture's
///    memory, any step that runs code of ours on title memory
///    ([`late_blocked`]); a read that runs no code of ours waits only
///    until the flights that declared that memory have landed, not for
///    everything in the air (the walls of the first room were found drawn
///    in every run with this and in fewer than half without it);
/// 3. the next submission refreshes a range of a host copy that a flight's
///    shaders may write, the title wrote a page of it since it was last
///    copied, and the bytes the title changed cannot be put in beside the
///    flights' writes ([`stale_under_flights`], below);
/// 4. a queue stands at a wait for a memory value that no flight's
///    bottom-of-pipe write is known to satisfy, at an address a flight may
///    write ([`late_met`]);
/// 5. the title blocks on a fence without an event;
/// 6. the flights hold [`LATE_MOST`] host lists: it waits until there are
///    fewer, not until there are none.
///
/// What the title is told (bottom-of-pipe writes, fence values) is told
/// when the card has really run the work, later than before and never
/// earlier; a fence signalled on a queue while flights are in the air is
/// set behind them. A wait for a memory value that a flight's
/// bottom-of-pipe write satisfies counts as met: the waiting part goes to
/// the card behind the fence signal right after the list that ends at the
/// write (the flight's own signal for a write no wait had named when it
/// was recorded), which is the order the wait asks for.
///
/// With every settle done on the thread that holds the submission lock
/// (wait for everything in the air, copy back with the card standing, only
/// then go on preparing) the frame stayed a relay: the card worked about
/// 242 ms of it and one thread prepared, waited and copied back for about
/// 220. What makes landing on another thread safe is in
/// `crate::shadow`'s notes on the relay (ranges counted per flight; a merge that never
/// stores into memory the card may be writing; sends to card copies
/// numbered) and here: flights land in the order of [`LINE`] by one
/// thread, so a later flight's results never reach title memory before an
/// earlier flight's; the compare on the card stores the hash it made, so
/// each flight's compare flags exactly what changed since the compare
/// before it, however late the pieces are fetched; the fetch goes to the
/// queue under [`QUEUE_ORDER`], which says which sends of title bytes the
/// card had received when it ran.
///
/// Where the title wrote a page that lies in a range a flight's shaders
/// may write, the bytes the title changed are found (the page as it is now
/// against what the copy held when the flight was prepared) and put into
/// the copy, and only those: what the flight's shaders write beside them
/// stays (`Shadow::merge_under_writes`). The flights are settled for it
/// only where that cannot be done: memory that is not write-watched, or a
/// copy in the card's memory with more changed runs than a submission
/// should send up one by one. Settling there instead settled the flights
/// five times a frame of twelve in one run, each time with the card's work
/// still to wait for: 172 ms a frame of waiting were left of 200. What
/// differs from settling first: a byte both the title and a flight's
/// shader wrote is the title's if the shader wrote it first, the shader's
/// if it wrote it afterwards; settled first it was always the shader's.
/// The title writing a byte a shader of its own is writing is a race on
/// the console too.
///
/// The present is no point where flights are settled either. The copy to
/// the back buffer is sent as a flight of its own (`Host::execute_own`, a
/// list of its own for each present in the air) and the swap chain is told
/// to present behind it; the queue's call returns, and the card finishes
/// the frame while the title records the next one. What is left out with
/// it: the look whether the presented frame is black (diagnostics; it
/// reads the frame back at once). A frame that is saved or listed is
/// presented the old way. Once every second and a half a submission
/// settles the flights all the same, for the sweep that lets idle host
/// objects go (it needs nothing in the air).
///
/// What it assumes beyond today: memory the title rewrites between two of
/// its submissions, without waiting for the first, may be seen by the
/// first's shaders (as on the console, where the card reads title memory
/// when it runs, not when the list is submitted).
pub(crate) fn late() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("LARP_GPU_TIMING").is_none())
}

/// Told when something joins [`LINE`], for the thread that lands flights
/// ([`late`]); [`LINE_MOVED`] stays the word for the thread that looks at
/// what queues hold.
static RELAY_MOVED: std::sync::Condvar = std::sync::Condvar::new();

/// Told when flights have landed ([`late`]): who waits for that looks
/// again, and the lander ([`lander`]) takes their lists.
static LINE_LANDED: std::sync::Condvar = std::sync::Condvar::new();

/// With [`late`], the order of what we put on the queue: the number of
/// sends of changed ranges to copies in the card's memory so far
/// (`Host::card_before`). Held from the taking of the ranges until their
/// list is on the queue, and while a fetch of pieces goes to the queue: a
/// fetch sent with the count at N ran behind sends 1..N and ahead of every
/// later one.
static QUEUE_ORDER: Mutex<u64> = Mutex::new(0);

/// The relay's last fetch of card copies' pieces on the graphics queue
/// ([`Host::relay_card_back`]): its fence, the value signalled behind it,
/// and the value the compute queue was last told to wait for
/// ([`Host::behind_fetch`]). Set and read with [`QUEUE_ORDER`] held.
struct FetchMark {
    fence: ID3D12Fence,
    value: u64,
    told: u64,
}
// SAFETY: a D3D12 fence (free-threaded).
unsafe impl Send for FetchMark {}
static RELAY_FETCH: Mutex<Option<FetchMark>> = Mutex::new(None);

/// Since the last frame-rate line, of the thread that lands flights
/// ([`late`]): landings, flights landed, microseconds it waited for the
/// card with nothing to land, microseconds it waited for fetches of card
/// copies' pieces, microseconds of landing in all.
static RELAY_STATS: [std::sync::atomic::AtomicU64; 5] = [const { std::sync::atomic::AtomicU64::new(0) }; 5];

/// Since the last frame-rate line, with [`inflight_fetch`]: pieces merged
/// from the slots their flights fetched them to, their bytes, landings that
/// went the old way because a plan's pieces overflowed the slots, and
/// landings that fetched the old way (for any reason, overflow too).
static INFLIGHT_STATS: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// After a fetch the old way taken with the queue's count at `after`, for
/// plans whose highest send is `landed`: up to which send the notes of
/// sends to card copies may go (`crate::shadow::relay_fetched`).
///
/// Without [`inflight_fetch`] every later merge is of a later fetch, whose
/// count is `after` or more: notes up to `after` are of no use, as before.
/// With it, a flight still in the air, sent before the fetch, merges its
/// own slot with "fetched after" its own send, which may be below `after`:
/// it needs the notes of the sends between, or it takes the title's bytes
/// that went up in them for its shaders' writes and puts its older card
/// bytes over them. (Flights 5, 6, 7 in the air; 5 lands the old way with
/// the count at 7; a title byte went up in send 7 into a piece 6's shaders
/// write; 6 lands from its slot, which holds that byte from before send 7.)
/// So the mark goes only to the landed plans' highest send: every flight
/// still to land was sent after it, and every later fetch the old way
/// takes a count at least that high. (`CardInflight::brought` is another
/// matter: the card's bytes the fetch put in the CPU's side, not the
/// title's.)
pub(crate) fn fallback_fetched_mark(inflight: bool, after: u64, landed: Option<u64>) -> u64 {
    match (inflight, landed) {
        (false, _) => after,
        (true, Some(landed)) => landed.min(after),
        (true, None) => 0,
    }
}

/// The landed mark of [`CARD_FETCH`]'s tickets after ticket `k` landed: one
/// past `k` if that is ahead of `landed`, in wrapping order (tickets in the
/// air are always within 2^31 of the mark), else `landed`.
pub(crate) fn inflight_raise(landed: u32, k: u32) -> u32 {
    let next = k.wrapping_add(1);
    if (next.wrapping_sub(landed) as i32) > 0 { next } else { landed }
}

/// With [`inflight_fetch`], after a landing merged (either way): the tickets
/// these plans' fetches took are landed, and their slots may be written
/// over. Plans land in the line's order and tickets are taken in the
/// order the compares run (a UAV barrier opens every compare's list, and
/// two compares on different host queues are ordered by a wait, [`meet`]),
/// which is the line's, so every ticket of a plan in the air is ahead of
/// these.
///
/// The counter is never reset and wraps after 2^32 tickets: the mark is
/// raised in wrapping order ([`inflight_raise`]), and the slots are a power
/// of two, so `k % slots` runs on across the wrap. shortcut: ticket
/// 0xffff_ffff reads as [`INFLIGHT_NONE`]; a flagged piece that draws it
/// copies nothing and its landing goes the old way, once every 2^32.
fn inflight_tickets_landed(plans: &[&CardPlan]) {
    let mut work = CARD_WORK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(work) = work.as_mut() else {
        return;
    };
    let dwords = (work.differs.2 / 4) as usize;
    let Some(inflight) = work.inflight.as_mut() else {
        return;
    };
    // SAFETY: the mapping of the tickets; these plans' fetches have run.
    let table = unsafe { std::slice::from_raw_parts(inflight.table.1 as *const u32, dwords) };
    for plan in plans.iter().filter(|p| p.inflight) {
        for r in plan.ranges.iter().filter(|r| r.compared) {
            for p in 0..r.span.pieces {
                if let Some(&k) = table.get((r.at + p) as usize)
                    && k != INFLIGHT_NONE
                {
                    inflight.landed = inflight_raise(inflight.landed, k);
                }
            }
        }
    }
    // Every flight still to land was sent after these: what fetches the old
    // way brought up to them concerns none of them.
    if let Some(last) = plans.iter().map(|p| p.sent_as).max() {
        inflight.brought.retain(|b| b.3 > last);
    }
}

/// Land everything before the first unfinished flight, including writes
/// and signals behind finished flights. If the front flight is still in
/// progress, return the queue and fence value to wait for.
fn landable(line: &[Late], completed: [u64; 2]) -> Result<usize, (usize, u64)> {
    for (i, item) in line.iter().enumerate() {
        if let Late::Run(flight) = item
            && flight.fence > completed[flight.queue]
        {
            return if i == 0 {
                Err((flight.queue, flight.fence))
            } else {
                Ok(i)
            };
        }
    }
    Ok(line.len())
}

/// For one plan of copies in the card's memory, with [`late`]: `flags`
/// holds, for every piece of every range of the plan, the copy, the
/// piece's number in the copy and whether the compare flagged it there (or
/// did not run). The pieces to fetch, under whichever range: all of them
/// flagged under any. Two ranges of a plan may hold parts of the same
/// 64 KiB piece; the compare hashes the whole piece for each and stores
/// the hash, so the second of them may find it stored already and not
/// flag it.
fn flagged_pieces(flags: &[(usize, u32, bool)]) -> FastSet<(usize, u32)> {
    flags.iter().filter(|f| f.2).map(|f| (f.0, f.1)).collect()
}

/// The most host lists in the air before the submitting thread waits for
/// fewer (128 stopped the submitting thread twice a frame for 92-103 ms in
/// all while the card stood idle 64-113 ms a frame, in three runs;
/// 32 settled the flights three times a
/// frame in one run and 64 still 1.3-1.7 times in another, with 12,919 tables
/// asked and none refused; watch "tables asked, N refused"): their dynamic
/// descriptor slots, upload
/// memory and scratch chunks are held until then, and a frame's lists held
/// all at once ran the slots out before.
const LATE_MOST: usize = 256;

/// Per host copy, the ranges a submission's shaders may write, as declared
/// (address, end).
type Declared = (std::sync::Arc<crate::shadow::Shadow>, Vec<(usize, usize)>);

/// Per host copy, ranges (address, end) a submission's card copies wrote
/// from another host copy ([`refresh_late`]), and that copy: kept closed
/// to the copy's refreshes until the submission lands, with nothing put
/// back into title memory from them (the other copy's own flight puts the
/// same bytes there). Until then they count as that other copy's writes
/// in the air.
type Closed = (std::sync::Arc<crate::shadow::Shadow>, Vec<(usize, usize)>, std::sync::Arc<crate::shadow::Shadow>);

/// A submission's [`Closed`] ranges, from its lists' notes, each once.
fn closed_ranges(runs: &[&HostList]) -> Vec<Closed> {
    let mut out: Vec<Closed> = Vec::new();
    for list in runs {
        for (copy, address, len, from) in list.card_closed.lock().unwrap_or_else(|e| e.into_inner()).iter() {
            let range = (*address, *address + *len);
            match out.iter_mut().find(|(c, _, f)| std::sync::Arc::ptr_eq(c, copy) && std::sync::Arc::ptr_eq(f, from)) {
                Some((_, ranges, _)) => {
                    if !ranges.contains(&range) {
                        ranges.push(range);
                    }
                }
                None => out.push((copy.clone(), vec![range], from.clone())),
            }
        }
    }
    out
}

/// What flights' [`Closed`] ranges add to the line: (address, end) and
/// (owner, address, end), the owner the copy the bytes came from.
fn closed_in_line(closed: &[Closed]) -> impl Iterator<Item = (usize, usize, usize)> + '_ {
    closed
        .iter()
        .flat_map(|(_, ranges, from)| ranges.iter().map(move |&(a, b)| (std::sync::Arc::as_ptr(from) as usize, a, b)))
}

/// Adds ranges not already present, retaining a borrowed slice when no
/// new range is needed. The callback receives each duplicate in input order.
fn merge_release_ranges(
    into: &mut std::borrow::Cow<'_, [(usize, usize)]>,
    ranges: &[(usize, usize)],
    mut duplicate: impl FnMut((usize, usize)),
) {
    for &range in ranges {
        if into.contains(&range) {
            duplicate(range);
        } else {
            into.to_mut().push(range);
        }
    }
}

#[cfg(test)]
mod release_range_tests {
    use super::merge_release_ranges;
    use std::borrow::Cow;

    #[test]
    fn duplicate_ranges_keep_the_borrowed_slice() {
        let back = [(4, 8), (12, 16)];
        let closed = [(4, 8), (12, 16)];
        let mut merged = Cow::Borrowed(&back[..]);
        let mut duplicates = Vec::new();

        merge_release_ranges(&mut merged, &closed, |range| duplicates.push(range));

        assert!(matches!(merged, Cow::Borrowed(_)));
        assert_eq!(&*merged, &back);
        assert_eq!(duplicates, closed);
    }

    #[test]
    fn new_ranges_clone_only_when_the_merge_is_needed() {
        let back = [(4, 8), (12, 16)];
        let closed = [(4, 8), (20, 24)];
        let mut merged = Cow::Borrowed(&back[..]);
        let mut duplicates = Vec::new();

        merge_release_ranges(&mut merged, &closed, |range| duplicates.push(range));

        assert!(matches!(merged, Cow::Owned(_)));
        assert_eq!(&*merged, &[(4, 8), (12, 16), (20, 24)]);
        assert_eq!(duplicates, [(4, 8)]);
    }
}

/// A landed flight's declared ranges released: each declared range of a
/// copy once ([`crate::shadow::Shadow::copy_back_done`]), whether its
/// shaders write it (`back`), its card copies do ([`Closed`]), or both.
///
/// Each submission that declares a range counts once in the copy's
/// flights' counts, however it declares it (`writing` or `closing`, any
/// number of times). The landing released `back` and then each `Closed`
/// group: a range in both (a title buffer copy done on the card,
/// [`copy_late`], whose destination is also a piece of a refresh done on
/// the card, [`refresh_late`]) or in two groups was released twice, and
/// with another flight in the air holding it too, that flight's hold went
/// with it: the range open to refreshes (title bytes over what its
/// shaders write), its bytes taken again for a later snapshot, and with
/// nothing else declared the snapshot given back while that flight was
/// still to be compared with it.
///
/// The pages a flight's card copies wrote from another copy ([`Closed`])
/// keep that copy's bytes, and stay noted current, until the title writes
/// them: where the other copy's bytes were not the title's (bytes of it
/// the write watch did not flag, a merge left with title memory not
/// there), nothing takes the title's again.
///
/// With diagnostics, each range that is no longer held though a flight
/// still in the air declared it is said (`crate::shadow::RACE` 0), and
/// ranges that were released twice are counted (1) either way.
fn release(flight: &Flight) {
    // Borrow ranges in the common case; allocate only when ranges from
    // back and closed need to be merged for the same shadow.
    let mut all: Vec<(
        &std::sync::Arc<crate::shadow::Shadow>,
        std::borrow::Cow<'_, [(usize, usize)]>,
    )> = flight
        .back
        .iter()
        .map(|(shadow, ranges)| {
            (shadow, std::borrow::Cow::Borrowed(ranges.as_slice()))
        })
        .collect();
    for (shadow, ranges, _) in &flight.closed {
        match all.iter_mut().find(|(s, _)| std::sync::Arc::ptr_eq(s, shadow)) {
            Some((_, list)) => {
                let number = flight.number;
                merge_release_ranges(list, ranges, |range| {
                    crate::shadow::race(1, || {
                        format!("flight {number}: {range:x?} both written and closed, or closed twice")
                    });
                });
            }
            None => all.push((shadow, std::borrow::Cow::Borrowed(ranges.as_slice()))),
        }
    }
    for (shadow, ranges) in &all {
        shadow.copy_back_done(ranges);
    }
    #[cfg(feature = "diagnostics")]
    {
        let open: Vec<(&std::sync::Arc<crate::shadow::Shadow>, (usize, usize))> = all
            .iter()
            .flat_map(|(shadow, ranges)| ranges.iter().map(move |&range| (*shadow, range)))
            .filter(|(shadow, range)| !shadow.holds(*range))
            .collect();
        if open.is_empty() {
            return;
        }
        let line = line();
        for (shadow, range) in open {
            let held = line.line.iter().find_map(|item| match item {
                Late::Run(f)
                    if f.back.iter().any(|(s, r)| std::sync::Arc::ptr_eq(s, shadow) && r.contains(&range))
                        || f.closed.iter().any(|(s, r, _)| std::sync::Arc::ptr_eq(s, shadow) && r.contains(&range)) =>
                {
                    Some(f.number)
                }
                _ => None,
            });
            if let Some(later) = held {
                let number = flight.number;
                crate::shadow::race(0, || format!("flight {number} released {range:x?}, which flight {later} in the air declared"));
            }
        }
    }
}

/// What [`Host::submit`] hands back for a submission it sent and did not
/// wait for.
struct Sent {
    /// Its number among the submissions started.
    number: u64,
    /// The host queue its lists went to (`crate::queues`), and the value
    /// signalled on that queue's fence behind them.
    queue: usize,
    fence: u64,
    card: Option<CardPlan>,
    back: Vec<Declared>,
    /// Ranges its card copies wrote from other copies ([`Closed`]).
    closed: Vec<Closed>,
    /// Title memory ranges written by its texture read-backs on landing.
    backs: Vec<(usize, usize)>,
    /// Its bottom-of-pipe writes: address, what, bytes, and the value of
    /// its host queue's fence signalled behind the list that holds the
    /// write (at most `fence`: a list that ends at a write a queue may wait
    /// for ends a group of the submission's lists, [`Host::submit`]).
    writes: Vec<(usize, crate::queue::Written, usize, u64)>,
    /// What its lists touch, for the other host queue's work sent while
    /// it may run.
    touch: Option<Box<Touch>>,
    /// The marks of its lists of the layer's own (`crate::cardzones`).
    layers: Vec<crate::cardzones::Layer>,
    /// How its lists were sent (`crate::cardzones::sent_at`).
    sent_at: crate::cardzones::Sending,
    /// When the submission finished preparing and was queued onto the host.
    submitted_at: std::time::Instant,
}

/// Whether a flight in [`LINE`] came from title command lists or an internal
/// present copy (`Host::execute_own`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FlightKind {
    Title,
    PresentCopy,
}

impl FlightKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Title => "title",
            Self::PresentCopy => "present",
        }
    }
}

/// A submission on the card that has not been waited for ([`late`]): its
/// host lists, taken from the title's (which it may reset meanwhile), and
/// what is to be done once it has run.
struct Flight {
    number: u64,
    kind: FlightKind,
    /// The host queue its lists run on (`crate::queues`), and the value
    /// signalled on that queue's fence behind them.
    queue: usize,
    fence: u64,
    lists: Vec<crate::list::Detached>,
    order: Vec<usize>,
    card: Option<CardPlan>,
    back: Vec<Declared>,
    closed: Vec<Closed>,
    backs: Vec<(usize, usize)>,
    /// As [`Sent`]'s.
    touch: Option<Box<Touch>>,
    /// As [`Sent`]'s, landed with its lists.
    layers: Vec<crate::cardzones::Layer>,
    /// As [`Sent`]'s.
    sent_at: crate::cardzones::Sending,
    /// As [`Sent`]'s.
    submitted_at: std::time::Instant,
}

/// What a submission's own work beside the title's commands did, for the
/// order between the host queues: the title textures its copies of
/// textures read back (`crate::copyback::behind`) took to a copy layout
/// and back (by host copy), and the host copies its fills on the card
/// read.
#[derive(Default)]
struct PreludeNotes {
    object_uploads: bool,
    moves: Vec<usize>,
    read: Vec<usize>,
}

/// A texture as a submission uses it ([`Touch`]).
#[derive(Clone, Copy)]
struct TexUse {
    /// A list writes it ([`Named`]'s); else the lists only read it or
    /// state its layout.
    write: bool,
    /// The layer takes it to a copy layout and back behind the lists, for
    /// the copy of a texture read back (`crate::copyback::behind`): the
    /// one layout change that is not the title's.
    bracket: bool,
}

/// What a submission's lists and the layer's work in them touch, as far as
/// the layer tracks it: the textures they name and those the layer takes
/// to a copy layout, the ranges of host copies they bring up to date
/// and those their shaders and card copies write, what the layer's copies
/// on the card read, the copies of memory the GPU owns they name, the
/// copies their compare in the card's memory reads, the copies their fills
/// on the card read. What shaders read through views they pick from a heap
/// by a computed index is not in it.
#[derive(Default)]
struct Touch {
    /// An upload inserted after a split END runs on this flight's queue.
    object_uploads: bool,
    /// Host ray-tracing acceleration-structure / positions-pool reads and writes
    /// recorded on this flight (`larpcity/larp#5507`).
    rt_read: bool,
    rt_write: bool,
    textures: FastMap<usize, TexUse>,
    /// By host copy (its pointer): title address ranges, sorted and joined.
    reads: FastMap<usize, Vec<(usize, usize)>>,
    writes: FastMap<usize, Vec<(usize, usize)>>,
    /// What the layer's copies on the card read ([`HostList::card_constants`],
    /// the card copies of [`refresh_late`]).
    steps: FastMap<usize, Vec<(usize, usize)>>,
    /// Copies of memory the GPU owns and buffer objects the lists name
    /// (read or written: not told apart).
    held: FastSet<usize>,
    /// The host copies the compare in the card's memory reads.
    card: FastSet<usize>,
    /// The host copies the fills of [`fill_late`] read in the preludes.
    fills: FastSet<usize>,
    /// The value of its host queue's fence signalled last before its
    /// lists: its marks (the signals behind its groups,
    /// [`Host::send_groups`]) and its fence are above it, and no other
    /// signal of that queue lies between them ([`bracketed`]).
    from: u64,
}

impl Touch {
    /// Of the lists `runs` of a submission, with its compare `card` and
    /// what its own work did, `noted`; `from`, its host queue's fence value
    /// signalled last before its lists.
    fn of(runs: &[&HostList], card: Option<&CardPlan>, noted: &PreludeNotes, from: u64) -> Touch {
        use std::sync::Arc;
        let mut t = Touch { from, object_uploads: noted.object_uploads, ..Touch::default() };
        let add = |to: &mut FastMap<usize, Vec<(usize, usize)>>, shadow: usize, from: usize, end: usize| {
            to.entry(shadow).or_default().push((from, end));
        };
        for list in runs {
            for (&key, n) in list.named.lock().unwrap_or_else(|e| e.into_inner()).iter() {
                t.textures.entry(key).or_insert(TexUse { write: false, bracket: false }).write |= n.write;
            }
            {
                let deferred = list.deferred();
                t.rt_read |= deferred.rt_read;
                t.rt_write |= deferred.rt_write;
                for step in &deferred.copies {
                    match step {
                        Step::Refresh(shadow, address, len, _) | Step::Exact(shadow, address, len, _) => {
                            add(&mut t.reads, Arc::as_ptr(shadow) as usize, *address, *address + *len)
                        }
                        Step::GpuWrite(shadow, address, len) => {
                            add(&mut t.writes, Arc::as_ptr(shadow) as usize, *address, *address + *len)
                        }
                        _ => {}
                    }
                }
                for &key in deferred.copies_held.keys() {
                    t.held.insert(key);
                }
            }
            for (shadow, address, len) in list.card_declared.lock().unwrap_or_else(|e| e.into_inner()).iter() {
                add(&mut t.writes, Arc::as_ptr(shadow) as usize, *address, *address + *len);
            }
            for (shadow, address, len, from) in list.card_closed.lock().unwrap_or_else(|e| e.into_inner()).iter() {
                add(&mut t.writes, Arc::as_ptr(shadow) as usize, *address, *address + *len);
                add(&mut t.steps, Arc::as_ptr(from) as usize, *address, *address + *len);
            }
            for &(shadow, from, end) in list.card_reads.lock().unwrap_or_else(|e| e.into_inner()).iter() {
                add(&mut t.steps, shadow, from, end);
            }
        }
        // The layer's own: a texture taken to a copy layout and back.
        for &key in &noted.moves {
            t.textures.entry(key).or_insert(TexUse { write: false, bracket: false }).bracket = true;
        }
        t.fills.extend(noted.read.iter().copied());
        if let Some(plan) = card {
            t.card.extend(plan.ranges.iter().map(|r| Arc::as_ptr(&r.shadow) as usize));
        }
        for ranges in t.reads.values_mut().chain(t.writes.values_mut()).chain(t.steps.values_mut()) {
            *ranges = crate::shadow::joined(std::mem::take(ranges));
        }
        t
    }

    /// Whether the submission names host copy `shadow` at all.
    fn names(&self, shadow: usize) -> bool {
        self.held.contains(&shadow)
            || self.reads.contains_key(&shadow)
            || self.writes.contains_key(&shadow)
            || self.steps.contains_key(&shadow)
            || self.card.contains(&shadow)
            || self.fills.contains(&shadow)
    }
}

/// What a submission and a flight of the other host queue the card may
/// still run share ([`meet`]).
#[derive(Default)]
struct Shared {
    /// The submission's work goes behind the flight.
    order: bool,
    /// Of that, a texture one of the two writes by a title command, and a
    /// range of a host copy one writes and the other touches: the pairs the
    /// title's own fences are to order between its queues.
    textures: bool,
    ranges: bool,
    /// Both name a copy of memory the GPU owns or a buffer object (reads
    /// and writes not told apart).
    held: bool,
}

/// Whether submission `a` must go behind flight `b` of the other host
/// queue, by what both touch as the layer tracks it (the rule is the same
/// either way round):
/// - a texture both name, one of the two writing it, or taking it to a
///   copy layout and back for a copy back (a layout change of the layer's
///   own on one queue may not meet a use on the other). A layout change a
///   barrier of the title's states is no reason: it stands on the host
///   where it stands on the console, and the title orders it against its
///   other queue's uses by its fences as it does there;
/// - a range of a host copy one writes and the other reads or writes;
/// - a host copy one writes that the other's layer copies on the card,
///   compare in the card's memory or fills on the card read;
/// - a fill of one over a copy the other's compare reads;
/// - two compares in the card's memory, whatever copies they read: the
///   fetch behind a compare takes its tickets on the card in the order the
///   lists run, and the landings count on that being the line's order
///   ([`inflight_tickets_landed`]).
///
/// Copies of memory the GPU owns and buffer objects both name are not a
/// reason: in a list the layer neither copies into them nor moves them
/// (its sends to them go ahead of a submission's lists, ordered by
/// [`Host::graphics_send`] and the compute queue's wait for the sends), so
/// what both do there is the title's commands, ordered by its fences as on
/// the console. They are counted.
fn meet(a: &Touch, b: &Touch) -> Shared {
    // As with graphics_send, either queue may read the uploaded texture
    // through an untracked heap index. Order the whole flight both ways.
    let mut s = Shared { order: a.object_uploads || b.object_uploads, ..Shared::default() };
    for (k, u) in &a.textures {
        let Some(v) = b.textures.get(k) else { continue };
        if u.write || v.write {
            s.order = true;
            s.textures = true;
        } else if u.bracket || v.bracket {
            s.order = true;
        }
    }
    for (x, y) in [(a, b), (b, a)] {
        for (k, w) in &x.writes {
            if y.reads.get(k).is_some_and(|r| ranges_meet(r, w)) || y.writes.get(k).is_some_and(|r| ranges_meet(r, w)) {
                s.order = true;
                s.ranges = true;
            }
            if y.steps.get(k).is_some_and(|r| ranges_meet(r, w)) || y.card.contains(k) || y.fills.contains(k) {
                s.order = true;
            }
        }
        if x.fills.iter().any(|k| y.card.contains(k)) {
            s.order = true;
        }
    }
    if !a.card.is_empty() && !b.card.is_empty() {
        s.order = true;
    }
    if (a.rt_write && (b.rt_read || b.rt_write)) || (b.rt_write && a.rt_read) {
        s.order = true;
    }
    s.held = a.held.iter().any(|k| b.names(*k)) || b.held.iter().any(|k| a.names(*k));
    s
}

#[test]
fn inline_upload_orders_even_unnamed_heap_reads_on_the_other_queue() {
    let upload = Touch { object_uploads: true, ..Touch::default() };
    let other = Touch::default();
    assert!(meet(&upload, &other).order);
    assert!(meet(&other, &upload).order);
    assert!(!meet(&other, &other).order);
}

#[test]
fn rt_writes_order_against_cross_queue_rt_reads_and_writes_only() {
    let none = Touch::default();
    let read = Touch { rt_read: true, ..Touch::default() };
    let write = Touch { rt_write: true, ..Touch::default() };
    let both = Touch { rt_read: true, rt_write: true, ..Touch::default() };
    assert!(meet(&write, &read).order);
    assert!(meet(&read, &write).order);
    assert!(meet(&write, &write).order);
    assert!(meet(&both, &read).order);
    assert!(meet(&read, &both).order);
    assert!(!meet(&read, &read).order);
    assert!(!meet(&write, &none).order);
    assert!(!meet(&none, &write).order);
    assert!(!meet(&read, &none).order);
}

/// The textures of submission `t` that the layer takes to a copy layout
/// and back for a copy back and that its lists do not write, which a
/// flight of the other host queue may read through a view picked from a
/// heap (which no [`Touch`] holds): each asks the wait for every flight of
/// the other queue. A texture the submission writes by the title's
/// commands is not asked about: the title orders its writes against every
/// read on its other queues by its fences. Nor is a layout change a
/// barrier of the title's states ([`meet`]). `newest` is the newest flight
/// of the other queue the submission is not behind yet: one that names the
/// texture is behind every flight before it on its queue, and [`meet`]
/// puts the submission behind it.
fn untold(t: &Touch, newest: &Touch) -> u32 {
    t.textures.iter().filter(|(k, u)| u.bracket && !u.write && !newest.textures.contains_key(*k)).count() as u32
}

/// The other way round from [`untold`]: the textures flight `f` of the
/// other host queue takes to a copy layout and back for a copy back that
/// submission `t`, sent after it, does not name, which `t`'s lists may
/// reach through a view picked from a heap: each asks the wait for all of
/// `f`. The copy back follows `f`'s last list, behind every mark of `f`'s
/// (the signals behind its groups, [`Host::send_groups`]), so a value wait
/// of the title's met at a mark of `f`'s puts `t` behind `f`'s lists up to
/// it and not behind the copy back. A texture `f` writes by the title's
/// commands is asked about only where the title's waits put `t` behind a
/// mark of `f`'s (`floor`, the fence value of `f`'s queue they put it
/// behind, [`Host::title_ordered`], above `f`'s `from`): the title orders a
/// use of it on its other queues behind the write by its fences, and a use
/// behind none of `f` would meet the write on the console. One `f` does
/// not write (a first copy into a buffer just asked for) is asked about
/// whatever the title's waits. A texture `t` names is [`meet`]'s.
fn bracketed(t: &Touch, f: &Touch, floor: u64) -> u32 {
    let into = floor > f.from;
    f.textures.iter().filter(|(k, u)| u.bracket && (into || !u.write) && !t.textures.contains_key(*k)).count() as u32
}

/// [`Host::graphics_lists`] and [`Host::compute_lists`]: submission `t` to
/// host queue `queue` against `flights` of the other queue, those above
/// the title's order (oldest first; `waited`: the other queue's fence value
/// `queue` was told to wait for so far; `floor`: the one the title's waits
/// put `t` behind, [`Host::title_ordered`]). The newest flight it shares
/// something with ([`meet`]; 0: none), and where [`untold`] found textures
/// the newest flight does not name or [`bracketed`] textures of a flight
/// `queue` is not behind yet, the newest such flight with what each found.
/// The pairs the title's waits leave unordered are counted.
fn across(
    queue: usize,
    t: &Touch,
    flights: &[(u64, Option<&Touch>)],
    waited: u64,
    floor: u64,
) -> (u64, Option<(u64, [u32; 2])>) {
    let mut shared = 0;
    let mut pairs = [0u64; 3];
    let (mut latest, mut found) = (0, [0u32; 2]);
    for &(fence, other) in flights {
        let Some(other) = other else {
            shared = fence;
            continue;
        };
        let s = meet(t, other);
        if s.order {
            shared = fence;
        }
        for (n, on) in pairs.iter_mut().zip([s.textures, s.ranges, s.held]) {
            *n += u64::from(on);
        }
        if fence > waited {
            let n = bracketed(t, other, floor);
            if n > 0 {
                latest = fence;
                found[1] += n;
            }
        }
    }
    crate::queues::unordered(queue, pairs);
    if let Some(&(fence, Some(newest))) = flights.last()
        && fence > waited
    {
        let n = untold(t, newest);
        if n > 0 {
            latest = fence;
            found[0] = n;
        }
    }
    (shared, (latest > 0).then_some((latest, found)))
}

/// Whether `ranges` (sorted and joined, of one host copy) meet any of
/// `other`'s.
fn ranges_meet(ranges: &[(usize, usize)], other: &[(usize, usize)]) -> bool {
    other.iter().any(|&(from, to)| touches(ranges, from, to))
}

/// One thing in the line of what waits for the card, in order. (A few
/// dozen in the line at most: the flights' size is not worth a box.)
#[allow(clippy::large_enum_variant)]
enum Late {
    Run(Flight),
    /// A bottom-of-pipe write of the flight before it: address, what,
    /// bytes, and the value of the flight's host queue fence from which the
    /// card has run everything before the write ([`Sent`]'s `writes`).
    Write(usize, crate::queue::Written, usize, u64),
    /// A fence signalled behind the flights before it.
    Signal(crate::fence::FenceRef, u64),
}

struct Line {
    line: Vec<Late>,
    /// The title memory the flights' shaders and read-backs may write
    /// (address, end), in order and joined.
    written: Vec<(usize, usize)>,
    /// `written` by owner (`Shadow` pointer, or `0` for read-backs), joined
    /// per owner so an aliased `Shadow` refresh sees writes of other copies.
    by_copy: Vec<(usize, usize, usize)>,
    /// Host lists in the flights.
    lists: usize,
    /// A settle has taken the line and is not done: a signal still goes
    /// behind it.
    settling: bool,
    /// Something was settled away from a queue's own calls: the helper
    /// thread looks at what queues hold.
    poke: bool,
    /// Host lists of landed flights, with when they landed: reset and given
    /// back by the lander ([`lander`]), on no thread a settle or the frame
    /// waits for. Only the relay adds to it, once the card has run them.
    landed: Vec<(std::time::Instant, Vec<crate::list::Detached>, Vec<usize>)>,
    /// With [`late`]: the bottom-of-pipe writes of the flights being
    /// landed (taken out of `line`, not done yet), for [`late_met`].
    in_hand: Vec<(usize, crate::queue::Written, usize)>,
}

// Bottom-of-pipe writes still in flight or being landed (labels, fence
// values: `Late::Write`) do not hold back a submission whose CPU-side
// reads touch them: 18-34 such writes are in the air each frame, and if
// one sits inside a range refreshed every submission (the frame heap,
// say) nearly every submission would wait; where they lie has not been
// looked at in a run.

// SAFETY: D3D12 objects (free-threaded) and host lists nothing records
// into; touched under the lock.
unsafe impl Send for Line {}

impl Line {
    const fn new() -> Self {
        Self {
            line: Vec::new(),
            written: Vec::new(),
            by_copy: Vec::new(),
            lists: 0,
            settling: false,
            poke: false,
            landed: Vec::new(),
            in_hand: Vec::new(),
        }
    }

    fn push_signal(&mut self, fence: crate::object::This, value: u64) -> bool {
        if self.line.is_empty() && !self.settling {
            return false;
        }
        self.line.push(Late::Signal(crate::fence::FenceRef::retain(fence), value));
        true
    }
}

fn settle_late_signal(fence: crate::fence::FenceRef, value: u64) {
    crate::fence::set(fence.as_this(), value);
}

static LINE: Mutex<Line> = Mutex::new(Line::new());
/// Told when a flight joins [`LINE`] or it is poked.
static LINE_MOVED: std::sync::Condvar = std::sync::Condvar::new();

fn line() -> std::sync::MutexGuard<'static, Line> {
    LINE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Why flights were settled ([`LATE_STATS`]' places from 2 on).
const WHY_SYNC: usize = 2;
const WHY_VALUE: usize = 4;
const WHY_STALE: usize = 5;
const WHY_READ: usize = 6;
const WHY_RUN: usize = 7;
const WHY_MOST: usize = 8;
const WHY_RESULTS: usize = 9;
const WHY_FENCE: usize = 10;

/// Since the last frame-rate line: submissions sent without a wait;
/// settles; settles by reason ([`WHY_SYNC`]..; 3 and 11 unused);
/// microseconds settles waited for the card; value waits met by a flight's
/// bottom-of-pipe write; fence signals set behind flights.
/// Then: the settles for title memory read, by what read it (a buffer
/// copy, a fill of upload memory, another host copy).
static LATE_STATS: [std::sync::atomic::AtomicU64; 18] = [const { std::sync::atomic::AtomicU64::new(0) }; 18];

/// Since the last frame-rate line: the microseconds settles waited for the
/// card, by why they settled (the `WHY_` places).
static LATE_WAITED: [std::sync::atomic::AtomicU64; 11] = [const { std::sync::atomic::AtomicU64::new(0) }; 11];

/// Diagnostics, since the last frame-rate line: the settles for title
/// memory read with the relay: settles, flights in the air
/// when each began, flights still in the air when each ended, microseconds
/// waited, microseconds of the relay's waits for fetches of card copies'
/// pieces that ended meanwhile, settles that left nothing in the air (the
/// card had nothing of ours queued when the submission went on preparing).
/// Then the settles made for the sweep ([`SWEEP_SETTLE_MS`]) and their
/// microseconds. Then, of the settling submissions' steps, those before
/// the first that the flights block (which could be done while waiting),
/// and all of them.
#[cfg(feature = "diagnostics")]
static READ_SETTLES: [std::sync::atomic::AtomicU64; 10] = [const { std::sync::atomic::AtomicU64::new(0) }; 10];

/// Diagnostics, since the last frame-rate line: the first step of a
/// settling submission that the flights block, by kind: a fill of upload
/// memory whose bytes only one host copy's shaders may write (so a copy on
/// the card, behind the flights, would read them as the fill does after
/// the settle), another fill, a title buffer copy, a read of ours, a
/// refresh of a copy over bytes another copy's shaders write, a step of
/// ours that may write title memory; then the bytes that step reads, and
/// the bytes of the declared shader writes it meets.
#[cfg(feature = "diagnostics")]
static READ_FIRST: [std::sync::atomic::AtomicU64; 8] = [const { std::sync::atomic::AtomicU64::new(0) }; 8];

/// Diagnostics: [`READ_FIRST`] for `step`, the first that the flights
/// block.
#[cfg(feature = "diagnostics")]
fn read_first(step: &Step, written: &[(usize, usize)], by_copy: &[(usize, usize, usize)]) {
    let (kind, from, len) = match step {
        &Step::Fill(_, src, len, _) => {
            let only = crate::shadow::find(src as u64, len as u64).is_some_and(|c| {
                let owner = std::sync::Arc::as_ptr(&c) as usize;
                by_copy.iter().filter(|&&(_, a, b)| a < src + len && src < b).all(|&(o, _, _)| o == owner)
            });
            (if only { 0 } else { 1 }, src, len)
        }
        &Step::Copy(_, src, len, _) => (2, src, len),
        &Step::HostRead(src, len, _) => (3, src, len),
        &Step::Refresh(_, at, len, _) => (4, at, len),
        &Step::Exact(_, at, len, _) => (4, at, len),
        _ => (5, 0, 0),
    };
    READ_FIRST[kind].fetch_add(1, Ordering::Relaxed);
    READ_FIRST[6].fetch_add(len as u64, Ordering::Relaxed);
    let met: usize = written.iter().filter(|r| r.0 < from + len && from < r.1).map(|r| r.1 - r.0).sum();
    READ_FIRST[7].fetch_add(met as u64, Ordering::Relaxed);
}

/// Diagnostics: a settle for title memory read under way ([`READ_SETTLES`]).
#[cfg(feature = "diagnostics")]
struct ReadSettle {
    started: std::time::Instant,
    fetching: u64,
}

#[cfg(feature = "diagnostics")]
impl ReadSettle {
    fn flying() -> u64 {
        line().line.iter().filter(|l| matches!(l, Late::Run(_))).count() as u64
    }

    fn begin(runs: &[&HostList]) -> Self {
        READ_SETTLES[1].fetch_add(Self::flying(), Ordering::Relaxed);
        let (written, by_copy) = {
            let line = line();
            (line.written.clone(), line.by_copy.clone())
        };
        let (mut before, mut total) = (None, 0u64);
        for list in runs {
            for step in &list.deferred().copies {
                if before.is_none() && blocked_by_steps(&written, &by_copy, std::iter::once(step)).is_some() {
                    before = Some(total);
                    read_first(step, &written, &by_copy);
                }
                total += 1;
            }
        }
        READ_SETTLES[8].fetch_add(before.unwrap_or(total), Ordering::Relaxed);
        READ_SETTLES[9].fetch_add(total, Ordering::Relaxed);
        ReadSettle {
            started: std::time::Instant::now(),
            fetching: RELAY_STATS[3].load(Ordering::Relaxed),
        }
    }

    fn end(self) {
        let left = Self::flying();
        READ_SETTLES[0].fetch_add(1, Ordering::Relaxed);
        READ_SETTLES[2].fetch_add(left, Ordering::Relaxed);
        READ_SETTLES[3].fetch_add(self.started.elapsed().as_micros() as u64, Ordering::Relaxed);
        READ_SETTLES[4].fetch_add(RELAY_STATS[3].load(Ordering::Relaxed).saturating_sub(self.fetching), Ordering::Relaxed);
        READ_SETTLES[5].fetch_add(u64::from(left == 0), Ordering::Relaxed);
    }
}

/// With the present sent ahead ([`late`]): normally at least this many
/// milliseconds between the settles made so that the sweep finds nothing
/// in the air. Each settles every flight, with the card's work and the
/// copy-back still to wait for: one run (3.6 frames a second) made 0.2 a
/// frame, 15 ms a frame of waiting. A longer time keeps idle host objects
/// (copies of windows) that long before they are let go.
const SWEEP_SETTLE_MS: u64 = 5000;
const SWEEP_MAX_MS: u64 = 30_000;
// Accessed under the submission lock. A partial pass changes only the
// next probe time, never the age of the last full sweep.
static LAST_FULL_SWEEP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static SWEEP_RECHECK_AT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

mod cleanup;

/// Look just before a cleanup deadline for a submission where the GPU
/// has already signalled both queues. The relay can still own CPU-side
/// landing work. This is a scheduling hint only, never permission to free.
fn sweep_gap(age: u64, submitted: [u64; 2], completed: impl FnOnce() -> [u64; 2]) -> bool {
    const LOOK_AHEAD_MS: u64 = 500;
    if !(SWEEP_SETTLE_MS - LOOK_AHEAD_MS..=SWEEP_SETTLE_MS).contains(&age)
        && !(SWEEP_MAX_MS - LOOK_AHEAD_MS..SWEEP_MAX_MS).contains(&age)
    {
        return false;
    }
    completed().into_iter().zip(submitted).all(|(done, sent)| done != u64::MAX && done >= sent)
}

fn prefer_sweep_gap() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("LARP_SWEEP_GAP").as_deref() == Ok("1"))
}

#[test]
fn sweep_gap_needs_both_queues_and_a_near_deadline() {
    for age in [0, 4499, 5001, 29499, 30000] {
        assert!(!sweep_gap(age, [1, 2], || panic!("no probe outside the window")));
    }
    for age in [4500, 5000, 29500, 29999] {
        assert!(sweep_gap(age, [3, 0], || [3, 0]));
        assert!(!sweep_gap(age, [3, 2], || [3, 1]));
        assert!(!sweep_gap(age, [3, 2], || [2, 2]));
        assert!(!sweep_gap(age, [3, 2], || [u64::MAX, 2]));
    }
}

/// Only called when busy and the normal five-second deadline has passed.
/// Without reliable headroom, preserve the normal cleanup schedule.
fn defer_sweep(age: u64, trial: bool, headroom: impl FnOnce() -> bool) -> bool {
    trial && age < SWEEP_MAX_MS && headroom()
}

#[test]
fn sweep_deferral_requires_an_explicit_trial_and_headroom() {
    assert!(!defer_sweep(5001, false, || panic!("ordinary cleanup must not query memory")));
    assert!(!defer_sweep(5001, true, || false));
    assert!(defer_sweep(5001, true, || true));
    assert!(defer_sweep(29_999, true, || true));
    assert!(!defer_sweep(30_000, true, || panic!("hard deadline")));
}

/// What the flights in the air may write ([`Line`]'s `written` and
/// `by_copy`) as they were last changed, written under the line's lock
/// ([`in_air_changed`]): the recording threads ask at every constant view,
/// and do not wait for the line or for each other.
#[allow(clippy::type_complexity)]
static IN_AIR: std::sync::RwLock<(Vec<(usize, usize)>, Vec<(usize, usize, usize)>)> =
    std::sync::RwLock::new((Vec::new(), Vec::new()));

/// The line's `written` and `by_copy` are these now.
fn in_air_changed(written: &[(usize, usize)], by_copy: &[(usize, usize, usize)]) {
    let mut now = IN_AIR.write().unwrap_or_else(|e| e.into_inner());
    now.0.clear();
    now.0.extend_from_slice(written);
    now.1.clear();
    now.1.extend_from_slice(by_copy);
}

/// Whether title memory `[from, to)` lies in what flights in the air may
/// write (with [`late`]).
pub(crate) fn flights_write(from: usize, to: usize) -> bool {
    touches(&IN_AIR.read().unwrap_or_else(|e| e.into_inner()).0, from, to)
}

/// Whether what flights in the air may write of title memory `[from, to)`
/// is all written through the host copy `copy` (its shaders write that
/// copy's buffer; a texture read-back, or another copy over the same bytes,
/// lands in title memory only, so `copy`'s card side would not hold it).
pub(crate) fn flights_write_only(copy: &crate::shadow::Shadow, from: usize, to: usize) -> bool {
    let owner = copy as *const crate::shadow::Shadow as usize;
    let now = IN_AIR.read().unwrap_or_else(|e| e.into_inner());
    now.1
        .iter()
        .filter(|&&(_, a, b)| a < to && from < b)
        .all(|&(o, _, _)| o == owner)
}

/// Whether a fill of upload memory (`Step::Fill`: a table's or a root
/// constant buffer view in the list's scratch memory) that reads bytes a
/// flight's shaders write is done on the card instead of settling the
/// submission (with the relay's exact mode).
///
/// When the submission is planned ([`plan_card_order`]): if only one host
/// copy's shaders write those bytes, no bottom-of-pipe write lands in them,
/// the list's scratch is in a GPU upload heap, and no list of the
/// submission before this one declares a write of those bytes, then at its
/// turn the copy's range is refreshed (around what the shaders write) and
/// the card copies the bytes from the copy's buffer into the scratch in the
/// list's prelude, behind the flights (on the same host queue by its
/// order, on the other by a wait, [`meet`]), as
/// [`HostList::card_constants`] does for what it sees at recording. A fill where that cannot be done
/// (or whose copy the title wrote under the flights' writes, found after
/// the submission's write-watch asking: [`recheck_plan`]) is done on the
/// CPU at its turn as before, the flights it meets waited for just before
/// its list's steps: the lists before it are prepared meanwhile, and by
/// then those flights have often landed. (The first form of the switch
/// waited at the fill itself, with its list's steps held, which a landing
/// that needs the same list's steps could not get past.)
///
/// Two runs: 2.0 and 1.0 settles for title memory read a frame began at
/// such a fill. A third (with the first form of the switch, which waited at
/// the fill itself where it could not copy on the card): the fill settles
/// were gone, and the fills' line counted none met at their turn: the
/// only way that line counts nothing is that by then the flights they met
/// at the start of the submission had landed, so the fills were done on
/// the CPU, after the landing, with the right bytes.
/// The line now also counts the fills that met flights' writes when their
/// submission began.
pub(crate) fn fill_late() -> bool {
    late()
}

/// Since the last frame-rate line, with [`fill_late`]: fills done on the
/// card, waits before a list for its fills' flights and their time
/// (microseconds), fills that met a flight's writes when their submission
/// began; the bytes the card copied, and the preludes that did.
static FILL_LATE: [std::sync::atomic::AtomicU64; 6] = [const { std::sync::atomic::AtomicU64::new(0) }; 6];

/// Since the last frame-rate line: tables' constant views in the fed
/// graphics heap read where they are, in the heap view
/// (`crate::draw`'s `table_constants`).
pub(crate) static CONSTANTS_IN_PLACE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Constant views whose bytes are in a buffer on the card
/// (`crate::draw` `table_constants`, `root_view`). Tables' views of what
/// flights write: bound where they are, copied for not lying on 256 bytes,
/// copied for the view's room; the same three of memory the GPU owns; root
/// views of memory the GPU owns not on 256 bytes, copied; of the tables'
/// views not on 256 bytes, those whose title address is on 256 bytes and
/// those inside a piece (`crate::pieces`); of the latter, those filled on
/// the CPU from the piece's system copy (`crate::draw` `piece_constants`;
/// not copied, so in neither count of copies), and those still copied on
/// the card: of a piece a program was declared to write, with no scratch
/// memory.
pub(crate) static CARD_CONSTANTS: [std::sync::atomic::AtomicU64; 12] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 12];

/// Whether a title buffer copy (`Step::Copy`) whose source bytes a
/// flight's shaders write is done on the card in queue order instead of
/// settling the submission (with the relay's exact mode).
///
/// At submission, if the flights' writes the copy's source meets are all
/// one host copy's (the source's own), the destination is a host copy too,
/// no flight writes the destination, and no other step of the submission
/// reads or writes the destination's bytes in title memory (or through
/// another copy): the source copy's range is brought up to date (around
/// what the flights' shaders write, as any refresh), the destination
/// copy's range too, and that range is declared written by this
/// submission, as a shader's write is. In the list's prelude the card then
/// copies the bytes from the source copy into the destination copy, behind
/// the flights (on the same host queue by its order, on the other by a
/// wait, [`meet`]). Title memory at the destination is not
/// written now: the flight's landing puts the bytes there, as for any
/// shader write, before anything that tells the title its work is done.
///
/// What could read the destination's stale title bytes meanwhile: our
/// refreshes of that copy (they leave declared ranges alone), of other
/// copies over those bytes and other steps reading them (they meet this
/// flight's declared write and wait for it, as for any shader write); the
/// title's CPU (the copy is GPU work: only after the fence, which waits for
/// the landing). Anything else keeps the old way: the submission settles
/// before its steps.
///
/// One run: 1.0 settle a frame began at such a copy (0.34 MB read on
/// average), each draining all flights in the air.
pub(crate) fn copy_late() -> bool {
    late()
}

/// Whether a refresh of a host copy over bytes another copy's shaders
/// write in a flight (`Step::Refresh`, the settle "a refresh of a copy over
/// bytes another copy's shaders write") is done without settling
/// (with the relay's exact mode).
///
/// The bytes the other copy's shaders write are closed to this copy's
/// refreshes ([`Closed`]: declared as this submission's, with nothing put
/// back from them when it lands), the refresh is done around them, and
/// ahead of the submission's lists the card copies them from that copy into
/// this one, behind the flights (on the same host queue by its order, on
/// the other by a wait, [`meet`]): on the card this copy
/// holds what the flight wrote, as it would after a settle. Where each such
/// byte is written by one other copy's flights and by none of this copy's
/// (in the air or in this submission), in any host copy but one in title
/// memory itself: one in the card's memory (its CPU side keeps what it had
/// there) or a window the card reads where the CPU writes it (in the PC's
/// memory, or mapped from the card's: in one run every such refresh was of a
/// 4 MiB window over 8-64-byte writes of other copies).
///
/// Exact: the copy's bytes there are the writing flight's, as after the
/// settle. Until this submission lands they stay closed, so no refresh puts
/// title memory's older bytes over them while its lists may read them, and
/// later submissions find them as the other copy's writes in the air (a
/// refresh of this copy over them is planned the same way again, or
/// settles; title memory read there waits for this flight). Nothing is put
/// back into title memory from them: the other copy's own flight landed
/// first and put the same bytes there, and a write of the title's CPU
/// there after that flight's fence is not overwritten. When this flight
/// lands the bytes open, title memory having changed there since the copy
/// took it, and the next refresh takes them.
///
/// Not chosen: refreshing around those bytes with no card copy, letting the
/// landing bring them. This submission's lists would read the copy's old
/// bytes there, not the flight's: inexact wherever they read them.
///
/// One run: 0.8 settle a frame began at such a refresh; another: 1.2, none taken
/// to the card while only copies in the card's memory were.
pub(crate) fn refresh_late() -> bool {
    late()
}

/// A copy between host copies on the card, ahead of a submission's lists:
/// from `src`'s buffer at `from` into `dst`'s at `to`, `len` bytes. Ahead
/// of all the lists, as the title buffer copies done on the CPU and the
/// refreshes are (their bytes go up before the lists).
struct CardCopy {
    src: std::sync::Arc<crate::shadow::Shadow>,
    from: u64,
    dst: std::sync::Arc<crate::shadow::Shadow>,
    to: u64,
    len: u64,
}

/// What a submission does on the card for a step instead of settling
/// ([`copy_late`], [`refresh_late`]), by the step's address.
enum Planned {
    /// A title buffer copy: from this copy into that one; its source
    /// (address, bytes); and other copies that hold destination bytes the
    /// submission refreshes, with the destination bytes each holds
    /// (address, end), copied into from the source too.
    Copy(
        std::sync::Arc<crate::shadow::Shadow>,
        std::sync::Arc<crate::shadow::Shadow>,
        usize,
        usize,
        Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)>,
    ),
    /// A refresh: these ranges (address, end) from these copies after it.
    Refresh(Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)>),
    /// A fill of upload memory ([`fill_late`]): from this copy (at this
    /// offset) into this scratch chunk (at that offset); its list in the
    /// submission and the title bytes it reads (from, to).
    Fill(std::sync::Arc<crate::shadow::Shadow>, ID3D12Resource, u64, u64, usize, usize, usize),
    /// A fill of upload memory ([`fill_late`]) that is done on the CPU as
    /// before, once the flights that write `[from, to)` have landed: they
    /// are waited for before the steps of its list (the list's index in
    /// the submission, from, to), not before the submission's.
    Wait(usize, usize, usize),
}

thread_local! {
    /// The card copies of the submission the thread prepares, sent in a
    /// list of their own right behind the send-up of host copies' changes
    /// and ahead of the submission's lists ([`Host::card_before`]).
    static CARD_COPIES: std::cell::RefCell<Vec<CardCopy>> = const { std::cell::RefCell::new(Vec::new()) };
    /// The submitting thread's plan for the submission it prepares.
    static PLANNED: std::cell::RefCell<FastMap<usize, Planned>> =
        std::cell::RefCell::new(FastMap::default());
}

/// Whether the submission's plan takes `step` to the card.
fn planned(step: &Step) -> bool {
    PLANNED.with(|p| {
        let p = p.borrow();
        !p.is_empty() && p.contains_key(&(step as *const Step as usize))
    })
}

/// Since the last frame-rate line: title buffer copies done on the card
/// ([`copy_late`]), and their bytes; such copies left to the settle;
/// refreshes followed by card copies ([`refresh_late`]), and the bytes;
/// such refreshes left to the settle; steps taken off the plan after the
/// asking ([`recheck_plan`]), and the waits that made (microseconds); card
/// copies of a title buffer copy's bytes into other copies over its
/// destination; refreshes so followed of copies not in the card's memory.
static CARD_ORDER: [std::sync::atomic::AtomicU64; 10] = [const { std::sync::atomic::AtomicU64::new(0) }; 10];

/// Since the last frame-rate line, [`recheck_plan`]: steps taken off the
/// plan by kind (a title buffer copy, a refresh, a fill) and why their
/// source counted as written under the flights' writes (`Shadow::stale_why`:
/// the memory not write-watched, the asking not covering it, a page of it
/// written since the copy took it), at `kind * 3 + why`.
static RECHECK: [std::sync::atomic::AtomicU64; 9] = [const { std::sync::atomic::AtomicU64::new(0) }; 9];

/// Before a submission sent ahead is checked against the flights: which of
/// its steps the card can do in queue order instead ([`copy_late`],
/// [`refresh_late`]); and, with [`fill_late`], counts its fills that meet
/// a flight's writes now.
fn plan_card_order(runs: &[&HostList]) {
    let _zone = larp_tracy::zone!("plan_card_order");
    use std::sync::Arc;
    PLANNED.with(|p| p.borrow_mut().clear());
    CARD_COPIES.with(|c| c.borrow_mut().clear());
    if !(copy_late() || refresh_late() || fill_late()) {
        return;
    }
    // The card copies go in a list of the card's own work.
    let card = CARD_WORK.lock().unwrap_or_else(|e| e.into_inner()).is_some();
    let (written, by_copy, owners) = {
        let line = line();
        if line.written.is_empty() {
            return;
        }
        let mut owners: Vec<(usize, Arc<crate::shadow::Shadow>)> = Vec::new();
        for item in &line.line {
            if let Late::Run(flight) = item {
                // (Closed ranges count as the copy's they came from.)
                for shadow in flight.back.iter().map(|(s, _)| s).chain(flight.closed.iter().map(|(_, _, from)| from)) {
                    let key = Arc::as_ptr(shadow) as usize;
                    if !owners.iter().any(|o| o.0 == key) {
                        owners.push((key, shadow.clone()));
                    }
                }
            }
        }
        (line.written.clone(), line.by_copy.clone(), owners)
    };
    let any_written = |from: usize, to: usize| touches(&written, from, to);
    // The steps, one list after another: (list, step address, kind, the
    // title bytes it touches, the copy it names). Kinds: 0 copy (and its
    // source second), 1 fill, 2 refresh, 3 other reads, 4 shader writes,
    // 5 a step that may write title memory anywhere.
    struct Item {
        list: usize,
        at: usize,
        kind: u8,
        from: usize,
        to: usize,
        src: usize,
        shadow: Option<Arc<crate::shadow::Shadow>>,
    }
    let mut items: Vec<Item> = Vec::new();
    for (i, list) in runs.iter().enumerate() {
        for step in &list.deferred().copies {
            let at = step as *const Step as usize;
            let item = |kind, from, len, src, shadow| Item { list: i, at, kind, from, to: from + len, src, shadow };
            items.push(match step {
                &Step::Copy(dst, src, len, _) => item(0, dst, len, src, None),
                &Step::Fill(dst, src, len, _) => item(1, src, len, dst, None),
                Step::Refresh(shadow, address, len, _) => item(2, *address, *len, 0, Some(shadow.clone())),
                Step::Exact(shadow, address, len, _) => item(3, *address, *len, 0, Some(shadow.clone())),
                &Step::HostRead(src, len, _) => item(3, src, len, 0, None),
                Step::GpuWrite(shadow, address, len) => item(4, *address, *len, 0, Some(shadow.clone())),
                Step::Run(_) => item(5, 0, 0, 0, None),
                Step::Host(_) => continue,
            });
        }
    }
    // The ranges each copy's shaders write in this submission (`GpuWrite`
    // steps), by copy, as (list, from, to): asked for each fill and each
    // refresh below, where a search of all the steps cost 1.9% of the
    // submitting thread (a run's profile, `plan_card_order`'s `any`).
    let mut gpu_writes: FastMap<usize, Vec<(usize, usize, usize)>> = FastMap::default();
    for t in items.iter().filter(|t| t.kind == 4) {
        if let Some(c) = &t.shadow {
            gpu_writes.entry(Arc::as_ptr(c) as usize).or_default().push((t.list, t.from, t.to));
        }
    }
    let shaders_write = |copy: usize, before_list: usize, from: usize, to: usize| {
        gpu_writes.get(&copy).is_some_and(|w| w.iter().any(|&(l, a, b)| l < before_list && a < to && from < b))
    };
    // A step that may write title memory anywhere settles the submission
    // whatever is planned.
    if items.iter().any(|t| t.kind == 5) {
        return;
    }
    if fill_late() {
        let met = items.iter().filter(|t| t.kind == 1 && any_written(t.from, t.to)).count();
        FILL_LATE[3].fetch_add(met as u64, Ordering::Relaxed);
    }
    let one_owner = |from: usize, to: usize| -> Option<usize> {
        let mut owners = by_copy.iter().filter(|&&(_, a, b)| a < to && from < b).map(|&(o, _, _)| o);
        let first = owners.next()?;
        owners.all(|o| o == first).then_some(first)
    };
    // (Not the fed heap: the layer puts no copy of its own into it.)
    let usable = |c: &crate::shadow::Shadow, from: usize, len: usize| {
        !c.writes_stay() && c.offset_in(from as u64).is_some() && c.left(from as u64) >= len as u64
    };
    let key = |c: &Arc<crate::shadow::Shadow>| Arc::as_ptr(c) as usize;
    // Reuse `PLANNED`'s allocation (cleared at the top of `plan_card_order`).
    let mut plan: FastMap<usize, Planned> = PLANNED.with(|p| std::mem::take(&mut *p.borrow_mut()));
    // The buffers the card copies read and write: one list does them all,
    // and a buffer is not both (each stays in one state there).
    let mut reads: Vec<usize> = Vec::new();
    let mut writes: Vec<usize> = Vec::new();
    fn take(reads: &mut Vec<usize>, writes: &mut Vec<usize>, from: &[usize], to: usize) -> bool {
        if from.iter().any(|f| writes.contains(f) || *f == to) || reads.contains(&to) {
            return false;
        }
        reads.extend(from.iter().copied());
        writes.push(to);
        true
    }
    for (n, t) in items.iter().enumerate() {
        match t.kind {
            1 if fill_late() => {
                let (src, len, dst) = (t.from, t.to - t.from, t.src);
                if !any_written(src, src + len) {
                    continue;
                }
                if let Some(owner) = one_owner(src, src + len)
                    && let Some(shadow) = crate::shadow::find(src as u64, len as u64)
                    && key(&shadow) == owner
                    && usable(&shadow, src, len)
                    && let Some(from) = shadow.offset_in(src as u64)
                    && let Some((chunk, at)) = runs[t.list].fill_chunk(dst, len)
                    // The prelude runs after the submission's lists before
                    // this one: none of them may write the bytes (the fill
                    // on the CPU takes them as they were before all lists).
                    && !shaders_write(owner, t.list, src, src + len)
                {
                    plan.insert(t.at, Planned::Fill(shadow, chunk, at, from, t.list, src, src + len));
                } else {
                    plan.insert(t.at, Planned::Wait(t.list, src, src + len));
                }
            }
            0 if copy_late() && card => {
                let (dst, src, len) = (t.from, t.src, t.to - t.from);
                if !any_written(src, src + len) && !any_written(dst, dst + len) {
                    continue;
                }
                let why: Result<Planned, &str> = (|| {
                    if touches(&written, dst, dst + len) {
                        return Err("flights write its destination");
                    }
                    let source = crate::shadow::find(src as u64, len as u64).ok_or("no host copy of its source")?;
                    let dest = crate::shadow::find(dst as u64, len as u64).ok_or("no host copy of its destination")?;
                    if !usable(&source, src, len) || !usable(&dest, dst, len) || key(&source) == key(&dest) {
                        return Err("the fed heap's copy, too short, or the same copy");
                    }
                    if by_copy.iter().any(|&(o, a, b)| a < src + len && src < b && o != key(&source)) {
                        return Err("another copy's shaders write its source");
                    }
                    // The other steps over the destination's bytes. One before
                    // the copy that reads them reads title memory as it was
                    // before the copy, as on the CPU (title memory is not
                    // written now). A refresh after it of another copy that
                    // holds them gets them from the source on the card too
                    // (the copy on the CPU would have put them into title
                    // memory before that refresh read it); anything else
                    // after it that reads them, and anything that writes
                    // them, keeps the settle.
                    let mut extra: Vec<(Arc<crate::shadow::Shadow>, usize, usize)> = Vec::new();
                    for (m, u) in items.iter().enumerate() {
                        if m == n {
                            continue;
                        }
                        if m > n && u.kind == 0 && u.src < dst + len && dst < u.src + (u.to - u.from) {
                            return Err("another title buffer copy after it reads its destination");
                        }
                        if !(u.from < dst + len && dst < u.to) {
                            continue;
                        }
                        match (u.kind, &u.shadow) {
                            (2 | 4, Some(c)) if key(c) == key(&dest) => {}
                            // (Not a fill the plan may take to the card: that
                            // reads a copy's buffer after the card copies.)
                            (1, _) if m < n && !(fill_late() && any_written(u.from, u.to)) => {}
                            (2 | 3, _) if m < n => {}
                            (2, Some(c)) => {
                                if key(c) == key(&source) {
                                    return Err("its source's copy holds its destination's bytes");
                                }
                                if extra.iter().any(|e| key(&e.0) == key(c)) {
                                    continue;
                                }
                                // All the destination's bytes the copy holds.
                                let (start, n) = c.span();
                                let (a, b) = (dst.max(start as usize), (dst + len).min((start + n) as usize));
                                if a >= b || !usable(c, a, b - a) {
                                    return Err("another copy over its destination is the fed heap's, or too short");
                                }
                                extra.push((c.clone(), a, b));
                            }
                            (4, _) => return Err("another copy's shaders write its destination in this submission"),
                            (0, _) => return Err("another title buffer copy writes its destination"),
                            (1, _) => return Err("a fill after it reads its destination"),
                            (3, _) => return Err("a texture, a read on the CPU or an exact refresh after it reads its destination"),
                            _ => return Err("another step of the submission touches its destination"),
                        }
                    }
                    // One list does the card copies: the source is read
                    // there, each destination written, none both.
                    let tos: Vec<usize> = std::iter::once(key(&dest)).chain(extra.iter().map(|e| key(&e.0))).collect();
                    if tos.iter().any(|&to| to == key(&source) || reads.contains(&to)) || writes.contains(&key(&source)) {
                        return Err("its copies meet another card copy of the list");
                    }
                    for &to in &tos {
                        take(&mut reads, &mut writes, &[key(&source)], to);
                    }
                    Ok(Planned::Copy(source, dest, src, len, extra))
                })();
                #[cfg(feature = "diagnostics")]
                say_blocked_copy(runs[t.list], dst, src, len, &by_copy, why.as_ref().err().copied());
                match why {
                    Ok(p) => {
                        plan.insert(t.at, p);
                    }
                    Err(_) => {
                        CARD_ORDER[2].fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            2 if refresh_late() && card => {
                let Some(copy) = &t.shadow else { continue };
                let (from, to) = (t.from, t.to);
                let mine = key(copy);
                if !touches_other(&written, &by_copy, mine, from, to) {
                    continue;
                }
                let why: Result<Planned, &str> = (|| {
                    // Any host copy: in the card's memory (the CPU's side
                    // stays as the refresh leaves it), or one the card reads
                    // where the CPU writes it (a window in the PC's memory or
                    // mapped from the card's): either way the bytes are
                    // closed to its refreshes until this flight lands, so the
                    // CPU writes nothing there that the card copy wrote.
                    let mut pieces = Vec::new();
                    let mut sources = Vec::new();
                    for &(o, a, b) in by_copy.iter().filter(|&&(o, a, b)| o != mine && a < to && from < b) {
                        let (a, b) = (a.max(from), b.min(to));
                        if o == 0 {
                            return Err("a read-back writes those bytes");
                        }
                        if by_copy.iter().any(|&(p, c, d)| p != o && c < b && a < d) {
                            return Err("two copies' shaders write the same bytes");
                        }
                        let source = owners.iter().find(|w| w.0 == o).map(|w| w.1.clone()).ok_or("the writing flight is being landed")?;
                        if !usable(&source, a, b - a) || !usable(copy, a, b - a) {
                            return Err("the fed heap's copy, or too short");
                        }
                        if shaders_write(mine, usize::MAX, a, b) {
                            return Err("its own shaders write those bytes in this submission");
                        }
                        sources.push(o);
                        pieces.push((source, a, b));
                    }
                    if !take(&mut reads, &mut writes, &sources, mine) {
                        return Err("its copies meet another card copy of the list");
                    }
                    Ok(Planned::Refresh(pieces))
                })();
                #[cfg(feature = "diagnostics")]
                say_blocked_refresh(copy, from, to, &by_copy, why.as_ref().err().copied());
                match why {
                    Ok(p) => {
                        plan.insert(t.at, p);
                    }
                    Err(_) => {
                        CARD_ORDER[5].fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            _ => {}
        }
    }
    PLANNED.with(|p| *p.borrow_mut() = plan);
}

/// After the submission's write-watch asking: takes off the plan
/// ([`plan_card_order`]) each step whose source copy the title wrote under
/// the flights' declared writes since the copy took it
/// (`Shadow::stale_why`): on the card that copy holds older bytes
/// there than title memory where the flights' shaders write nothing, and
/// the card would copy those. A fill so taken off is done on the CPU once
/// its flights have landed (`Planned::Wait`); whether a copy or a refresh
/// was taken off (the submission may then be blocked).
fn recheck_plan() -> bool {
    // Whether the source piece `[a, a + n)` of `w` still holds bytes the
    // title changed after the copy took them (`kind`: 0 a copy, 1 a
    // refresh, 2 a fill; counted in `RECHECK`).
    let stale = |w: &crate::shadow::Shadow, a: usize, n: usize, kind: usize| -> bool {
        let Some(why) = w.stale_why(a, n) else {
            return false;
        };
        RECHECK[kind * 3 + why].fetch_add(1, Ordering::Relaxed);
        true
    };
    PLANNED.with(|p| {
        let mut p = p.borrow_mut();
        let before = p.len();
        let mut waits = Vec::new();
        p.retain(|at, planned| match planned {
            Planned::Copy(source, _, src, len, _) => !stale(source, *src, *len, 0),
            &mut Planned::Fill(ref shadow, _, _, _, list, from, to) => {
                if stale(shadow, from, to - from, 2) {
                    // On the CPU after all, once its flights have landed.
                    waits.push((*at, Planned::Wait(list, from, to)));
                    return false;
                }
                true
            }
            // Each piece looked at (and counted), not only up to the first
            // stale one.
            Planned::Refresh(pieces) => !pieces.iter().fold(false, |any, (w, a, b)| stale(w, *a, b - a, 1) || any),
            Planned::Wait(..) => true,
        });
        let dropped = before - p.len();
        CARD_ORDER[6].fetch_add(dropped as u64, Ordering::Relaxed);
        p.extend(waits);
        before > p.len()
    })
}

/// Diagnostics: a title buffer copy whose bytes flights write, said for
/// the first 24 (destination, source, bytes): the copies on both sides,
/// whose writes it meets, the pipelines its list binds, and why it is not
/// done on the card if it is not.
#[cfg(feature = "diagnostics")]
fn say_blocked_copy(list: &HostList, dst: usize, src: usize, len: usize, by_copy: &[(usize, usize, usize)], why: Option<&str>) {
    static SAID: Mutex<Vec<(usize, usize, usize)>> = Mutex::new(Vec::new());
    {
        let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
        if said.len() >= 24 || said.contains(&(dst, src, len)) {
            return;
        }
        said.push((dst, src, len));
    }
    let span = |at: usize| crate::shadow::find(at as u64, len as u64).map(|c| {
        let (a, n) = c.span();
        format!("{a:#x}+{n:#x}{}", if c.carded() { " on the card" } else { "" })
    });
    let met: Vec<String> = by_copy
        .iter()
        .filter(|&&(_, a, b)| a < src + len && src < b || a < dst + len && dst < b)
        .map(|&(o, a, b)| format!("{a:#x}..{b:#x} by {o:#x}"))
        .collect();
    let pipelines: Vec<String> = list.pipelines.lock().unwrap_or_else(|e| e.into_inner()).iter().take(4).cloned().collect();
    tracing::debug!(
        dst = format_args!("{dst:#x}"),
        src = format_args!("{src:#x}"),
        len,
        source = ?span(src),
        destination = ?span(dst),
        met = ?met,
        pipelines = ?pipelines,
        on_card = why.is_none(),
        why_not = why.unwrap_or(""),
        "settles: a title buffer copy reads or writes bytes flights' shaders write (the first 24)"
    );
}

/// Diagnostics: as [`say_blocked_copy`], for a refresh over bytes another
/// copy's shaders write (the first 24 copies and ranges).
#[cfg(feature = "diagnostics")]
fn say_blocked_refresh(copy: &crate::shadow::Shadow, from: usize, to: usize, by_copy: &[(usize, usize, usize)], why: Option<&str>) {
    static SAID: Mutex<Vec<(u64, usize, usize)>> = Mutex::new(Vec::new());
    let (start, n) = copy.span();
    {
        let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
        if said.len() >= 24 || said.contains(&(start, from, to)) {
            return;
        }
        said.push((start, from, to));
    }
    let met: Vec<String> = by_copy
        .iter()
        .filter(|&&(_, a, b)| a < to && from < b)
        .map(|&(o, a, b)| format!("{a:#x}..{b:#x} by {o:#x}"))
        .collect();
    tracing::debug!(
        copy = format_args!("{start:#x}+{n:#x}{}", if copy.carded() { " on the card" } else { "" }),
        id = format_args!("{:#x}", copy as *const _ as usize),
        range = format_args!("{from:#x}..{to:#x}"),
        met = ?met,
        on_card = why.is_none(),
        why_not = why.unwrap_or(""),
        "settles: a refresh meets bytes another copy's shaders write (the first 24)"
    );
}

/// Whether `[from, to)` touches one of `ranges` (in order, joined).
fn touches(ranges: &[(usize, usize)], from: usize, to: usize) -> bool {
    if from >= to {
        return false;
    }
    let at = ranges.partition_point(|r| r.1 <= from);
    ranges.get(at).is_some_and(|r| r.0 < to)
}

/// Whether `[from, to)` of `copy` overlaps an in-flight write belonging to
/// another host copy or to a read-back (`owner == 0`).
fn touches_other(
    written: &[(usize, usize)],
    by_copy: &[(usize, usize, usize)],
    copy: usize,
    from: usize,
    to: usize,
) -> bool {
    touches(written, from, to)
        && by_copy
            .iter()
            .any(|&(owner, a, b)| owner != copy && a < to && b > from)
}

/// `ranges` with `more`, in order, joined where they overlap or touch.
fn join_ranges(ranges: &mut Vec<(usize, usize)>, more: impl IntoIterator<Item = (usize, usize)>) {
    ranges.extend(more.into_iter().filter(|r| r.0 < r.1));
    ranges.sort_unstable();
    let mut out: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for &(from, to) in ranges.iter() {
        match out.last_mut() {
            Some(last) if from <= last.1 => last.1 = last.1.max(to),
            _ => out.push((from, to)),
        }
    }
    *ranges = out;
}

/// `(owner, from, to)` ranges joined per `owner` where they overlap or touch.
fn join_copy_ranges(
    ranges: &mut Vec<(usize, usize, usize)>,
    more: impl IntoIterator<Item = (usize, usize, usize)>,
) {
    ranges.extend(more.into_iter().filter(|r| r.1 < r.2));
    ranges.sort_unstable();
    let mut out: Vec<(usize, usize, usize)> = Vec::with_capacity(ranges.len());
    for &(owner, from, to) in ranges.iter() {
        match out.last_mut() {
            Some(last) if last.0 == owner && from <= last.2 => last.2 = last.2.max(to),
            _ => out.push((owner, from, to)),
        }
    }
    *ranges = out;
}

/// Whether anything is in the air.
fn flying() -> bool {
    if !late() {
        return false;
    }
    let line = line();
    // (With the relay: also while flights are being landed.)
    line.settling || line.line.iter().any(|l| matches!(l, Late::Run(_)))
}

/// With flights in the air ([`late`]): why `runs` cannot be prepared
/// before they are settled, if so. Preparing reads title memory on the
/// CPU (the title's buffer copies, fills of upload memory, textures, or
/// another host copy over the same bytes) and runs steps of ours that may
/// read or write it anywhere; what the flights write is not there yet.
fn late_blocked(runs: &[&HostList]) -> Option<usize> {
    let _zone = larp_tracy::zone!("late_blocked");
    let (written, by_copy) = {
        let line = line();
        if line.written.is_empty() {
            return None;
        }
        (line.written.clone(), line.by_copy.clone())
    };
    blocked_by(&written, &by_copy, runs, true)
}

/// [`blocked_by`] over one slice of steps against `written` (joined) and
/// `by_copy` (per owner): `(reason,
/// read_stat)`, with `WHY_RUN` taking precedence over an earlier `WHY_READ`.
/// Merges #191 (aliased refreshes, read-backs, late writes) and #207
/// (`Step::HostRead`, run-first ordering).
fn blocked_by_steps<'a>(
    written: &[(usize, usize)],
    by_copy: &[(usize, usize, usize)],
    steps: impl IntoIterator<Item = &'a Step>,
) -> Option<(usize, Option<usize>)> {
    if written.is_empty() {
        return None;
    }
    let any_written = |from: usize, to: usize| touches(written, from, to);
    let mut read_stat: Option<Option<usize>> = None;
    for step in steps {
        match step {
            &Step::Copy(dst, src, len, _) => {
                // Done on the card in queue order ([`copy_late`]).
                if planned(step) {
                    continue;
                }
                if read_stat.is_none() && (any_written(src, src + len) || any_written(dst, dst + len)) {
                    read_stat = Some(Some(15));
                }
            }
            &Step::Fill(_, src, len, _) => {
                // Done on the card in the list's prelude ([`fill_late`]).
                if read_stat.is_none() && !planned(step) && any_written(src, src + len) {
                    read_stat = Some(Some(16));
                }
            }
            &Step::HostRead(src, len, _) => {
                if read_stat.is_none() && any_written(src, src + len) {
                    read_stat = Some(Some(16));
                }
            }
            Step::Refresh(shadow, address, len, _) => {
                if read_stat.is_none() && !planned(step) {
                    let (from, to) = (*address, *address + *len);
                    let copy = std::sync::Arc::as_ptr(shadow) as usize;
                    if touches_other(written, by_copy, copy, from, to) {
                        read_stat = Some(Some(17));
                    }
                }
            }
            // A refresh of exactly a range reads title memory as a refresh does.
            Step::Exact(shadow, address, len, _) => {
                if read_stat.is_none() {
                    let (from, to) = (*address, *address + *len);
                    let copy = std::sync::Arc::as_ptr(shadow) as usize;
                    if touches_other(written, by_copy, copy, from, to) {
                        read_stat = Some(Some(17));
                    }
                }
            }
            Step::Run(_) => return Some((WHY_RUN, None)),
            Step::GpuWrite(..) | Step::Host(_) => {}
        }
    }
    read_stat.map(|stat| (WHY_READ, stat))
}

/// [`late_blocked`] against `written` (joined) and `by_copy` (per owner);
/// `count` whether the kind of read is
/// counted for the frame line.
fn blocked_by(
    written: &[(usize, usize)],
    by_copy: &[(usize, usize, usize)],
    runs: &[&HostList],
    count: bool,
) -> Option<usize> {
    if written.is_empty() {
        return None;
    }
    let mut read_stat: Option<Option<usize>> = None;
    for list in runs {
        let deferred = list.deferred();
        if let Some((why, stat)) = blocked_by_steps(written, by_copy, &deferred.copies) {
            if why == WHY_RUN {
                return Some(WHY_RUN);
            }
            if read_stat.is_none() {
                read_stat = Some(stat);
            }
        }
    }
    if let Some(stat) = read_stat {
        if count
            && let Some(slot) = stat
        {
            LATE_STATS[slot].fetch_add(1, Ordering::Relaxed);
        }
        return Some(WHY_READ);
    }
    None
}

/// With flights in the air, after the submission's write-watch asking:
/// whether `runs` refresh a range of a host copy that a flight's shaders
/// may write and that the title wrote since it was last copied. The
/// refresh leaves ranges shaders are writing alone (`Shadow::update`), so
/// the title's bytes there would reach the card a submission late.
fn stale_under_flights(runs: &[&HostList]) -> bool {
    use std::sync::Arc;
    // Per copy, the non-bridging span(s) of what is refreshed (a flush brings
    // those ranges up to date at most, without bridging across GPU-owned taken
    // buffers).
    let mut spans: Vec<(Arc<crate::shadow::Shadow>, (usize, usize), Vec<(usize, usize)>)> = Vec::new();
    for list in runs {
        for step in &list.deferred().copies {
            // A range brought up to date exactly by the engine's size
            // (`Step::Exact`) leaves what shaders may be writing alone just
            // as a plain refresh does.
            let refreshed = match step {
                Step::Refresh(shadow, address, len, _) => Some((shadow, *address, *len)),
                Step::Exact(shadow, address, len, _) => Some((shadow, *address, *len)),
                _ => None,
            };
            if let Some((shadow, address, len)) = refreshed
                && shadow.writes_pending()
            {
                let end = address.saturating_add(len);
                match spans.iter_mut().find(|s| Arc::ptr_eq(&s.0, shadow)) {
                    Some((s, first, extra)) => {
                        let (owned, window) = (s.owned(), s.window());
                        add_refresh_span(first, extra, (address, end), |a, n| {
                            !owned && crate::regions::gap_may_be_taken(a, n, window)
                        });
                    }
                    None => spans.push((shadow.clone(), (address, end), Vec::new())),
                }
            }
        }
    }
    // The title's bytes are put in beside the flights' writes; a settle is
    // still due where that could not be done. At most this many changed
    // runs go up to copies in the card's memory, each a copy of its own
    // there.
    let mut runs_left = 512;
    spans.iter().any(|(shadow, first, extra)| {
        std::iter::once(*first)
            .chain(extra.iter().copied())
            .any(|(from, to)| shadow.merge_under_writes(from, to - from, &mut runs_left))
    })
}

/// A fence signal on a queue ([`late`]): goes behind the flights in the
/// air, if there are any, and is set when they are settled. Whether it
/// did; if not the caller sets the fence now.
pub(crate) fn late_signal(fence: crate::object::This, value: u64) -> bool {
    if !late() {
        return false;
    }
    let mut line = line();
    if !line.push_signal(fence, value) {
        return false;
    }
    LATE_STATS[14].fetch_add(1, Ordering::Relaxed);
    drop(line);
    // A signal alone (behind a settle under way) has no flight to wake
    // the helper thread for it.
    LINE_MOVED.notify_one();
    RELAY_MOVED.notify_one();
    true
}

#[cfg(test)]
mod late_signal_tests {
    use super::{Late, Line, settle_late_signal};
    use crate::object::{self, S_OK, This};

    #[test]
    fn late_signal_retains_fence_until_settled_or_dropped() {
        let make_fence = |initial: u64| -> This {
            let mut out: This = std::ptr::null();
            assert_eq!(
                crate::fence::create(
                    std::ptr::null(),
                    initial,
                    0,
                    &crate::fence::FENCE_IIDS[0],
                    &mut out,
                ),
                S_OK
            );
            out
        };
        let release_com = |obj: This| -> u32 {
            let rel: extern "system" fn(This) -> u32 =
                unsafe { std::mem::transmute(*(*obj).table().add(2)) };
            rel(obj)
        };
        let refs = |obj: This| -> u32 {
            object::add_ref(obj);
            release_com(obj)
        };

        let mut line = Line::new();
        let f1 = make_fence(0);
        let f2 = make_fence(0);
        let f3 = make_fence(0);

        // Idle line does not enqueue or retain.
        assert!(!line.push_signal(f1, 7));
        assert_eq!(refs(f1), 1);

        // While a flight is settling, late signals retain their fence.
        line.settling = true;
        assert!(line.push_signal(f1, 7));
        assert_eq!(refs(f1), 2);
        assert!(line.push_signal(f2, 9));
        assert_eq!(refs(f2), 2);

        // Title releases f1 before settle: the deferred Late::Signal keeps it alive.
        assert_eq!(release_com(f1), 1);
        assert_eq!(crate::fence::value(f1), 0);

        // Settle both signals: f1 is written safely then freed on drop; f2 reaches 9 and drops to 1.
        for item in line.line.drain(..) {
            match item {
                Late::Signal(fence, value) => settle_late_signal(fence, value),
                _ => unreachable!("only Late::Signal items queued"),
            }
        }
        assert_eq!(crate::fence::value(f2), 9);
        assert_eq!(refs(f2), 1);
        assert_eq!(release_com(f2), 0);

        // Dropping an unsettled Late::Signal also releases its fence reference.
        assert!(line.push_signal(f3, 11));
        assert_eq!(refs(f3), 2);
        line.line.clear();
        assert_eq!(refs(f3), 1);
        assert_eq!(release_com(f3), 0);
    }
}

/// A queue stands at `wait`, which memory does not meet now ([`late`]):
/// whether it is met once the flights in the air have run. A flight's
/// bottom-of-pipe write of a value that meets it says yes without a wait
/// for the card: the part behind the wait goes to the card behind the
/// write's mark (the fence signal behind the list that holds the write,
/// [`Sent`]'s `writes`), which is the order the wait asks for; on the
/// flight's own host queue that is the queue's order, on the other a wait
/// for that value of the flight's queue's fence. If the flights may write
/// the value in a way not known here (shaders, a timestamp, another
/// width), they are settled and memory is asked again. If it is met: per
/// host queue (`crate::queues`) the fence value it waits behind (0: none).
pub(crate) fn late_met(wait: &crate::list::ValueWait) -> Option<[u64; 2]> {
    let (address, bytes) = wait.place();
    {
        let line = line();
        if line.line.is_empty() && line.in_hand.is_empty() {
            return None;
        }
        let mut unsure = touches(&line.written, address, address + bytes);
        // (With the relay: first the writes of flights being landed, which
        // the card has run.)
        // A write of a flight in the air counts from its own mark: the value
        // of the flight's host queue fence signalled behind the list that
        // holds it, which is the flight's own fence unless that list ends
        // at the write.
        let mut flight = None;
        let writes = line.in_hand.iter().map(|(at, what, n)| (None, at, what, n)).chain(line.line.iter().filter_map(|item| match item {
            Late::Run(f) => {
                flight = Some((f.queue, f.fence));
                None
            }
            Late::Write(at, what, n, mark) => Some((flight.map(|(q, f)| (q, f, *mark)), at, what, n)),
            Late::Signal(..) => None,
        }));
        for (by, at, what, n) in writes {
            if *at >= address + bytes || address >= *at + *n {
                continue;
            }
            match what {
                crate::queue::Written::Value(v) if *at == address && *n >= bytes => {
                    // Apply the same predicate as for the word in guest memory.
                    if wait.holds_for(*v) {
                        LATE_STATS[13].fetch_add(1, Ordering::Relaxed);
                        let mut after = [0; 2];
                        if let Some((queue, fence, mark)) = by {
                            after[queue] = if mark == 0 { fence } else { mark.min(fence) };
                            crate::queues::met_at(mark != 0 && mark < fence);
                        }
                        return Some(after);
                    }
                }
                _ => unsure = true,
            }
        }
        if !unsure {
            return None;
        }
    }
    settle_now(WHY_VALUE);
    wait.met().then_some([0; 2])
}

/// Settles the flights in the air, if any ([`Host::settle`]), for reason
/// `why` (one of the `WHY_` places). Not from inside a submission.
pub(crate) fn settle_now(why: usize) {
    if !late() {
        return;
    }
    let Some(host) = host_if_initialized() else {
        return;
    };
    let locking = crate::submitzones::within(crate::submitzones::Kind::Lock);
    let mut submitted = host.submitted.lock().unwrap_or_else(|e| e.into_inner());
    drop(locking);
    host.settle(&mut submitted, why);
}

/// [`settle_now`] for a fence the title blocks on.
pub(crate) fn settle_for_fence() {
    settle_now(WHY_FENCE);
}

/// Since the last frame-rate line, with [`late`]: the most host lists
/// waiting in [`Line::landed`] at once, and the longest time in
/// microseconds from a flight's landing to the reset of its lists.
static LAND_STATS: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// The lander ([`late`]): resets the host lists of landed flights and keeps
/// them for reuse, as a queue does for the lists it ran
/// (`crate::list::recycle`: descriptor slots, scratch chunks, allocator
/// leases, each behind a lock of its own). A thread of its own, so that a
/// wait elsewhere (the helper's for the card or for a queue's release)
/// never leaves landed lists piling up with what they hold. It waits only
/// on the line's lock and [`LINE_LANDED`], and takes the whole list at
/// once; it is the only thread that takes from it, so nothing is given
/// back twice. No one waits for the list to drain: the count of lists in
/// the air ([`LATE_MOST`]) leaves landed lists out. It never ends; the
/// process ends it.
fn lander() {
    frame_thread();
    loop {
        let landed = {
            let mut line = line();
            while line.landed.is_empty() {
                let _noted = crate::stall::doing(crate::stall::Doing::Idle, 0);
                line = LINE_LANDED.wait(line).unwrap_or_else(|e| e.into_inner());
            }
            std::mem::take(&mut line.landed)
        };
        let _zones = crate::submitzones::enter(crate::submitzones::Place::Land);
        for (at, lists, order) in landed {
            crate::list::recycle(lists, &order);
            LAND_STATS[1].fetch_max(at.elapsed().as_micros() as u64, Ordering::Relaxed);
        }
    }
}

/// The thread that looks at what queues hold once something was landed
/// away from a queue's own calls ([`late`]; it takes locks a waiter may
/// hold). It never ends; the process ends it.
fn late_helper() {
    frame_thread();
    loop {
        {
            let mut line = line();
            while !line.poke {
                let _noted = crate::stall::doing(crate::stall::Doing::Idle, 0);
                line = LINE_MOVED.wait(line).unwrap_or_else(|e| e.into_inner());
            }
            line.poke = false;
        }
        let _zone = larp_tracy::zone!("queues looked at after a landing");
        crate::queue::release_held(false, crate::queue::Releaser::Helper);
    }
}

/// Starts the threads of [`late`], once: the one that looks at what
/// queues hold, the lander, and the one that lands flights.
fn late_threads() {
    static HELPER: std::sync::Once = std::sync::Once::new();
    HELPER.call_once(|| {
        if let Err(e) = std::thread::Builder::new().name("larp-late-wait".into()).spawn(late_helper) {
            tracing::warn!(error = %e, "submissions: no thread to look at what queues hold once flights land");
        }
        // Without it landed lists would never come back for reuse.
        if let Err(e) = std::thread::Builder::new().name("larp-land".into()).spawn(lander) {
            fail(format_args!("no thread to reset the lists of landed submissions: {e}"));
        }
        tracing::debug!("submissions: sent to the card without a wait for each, landed by a thread of their own");
        // Without it nothing would ever land.
        if let Err(e) = std::thread::Builder::new().name("larp-relay".into()).spawn(relay_worker) {
            fail(format_args!("no thread to land submissions sent ahead: {e}"));
        }
    });
}

/// With [`late`]: waits until `done` says so of the line, looked at each
/// time flights have landed. Counted as a settle for `why`, and its time
/// as waiting for the card. The caller may hold the submission lock: the
/// thread that lands flights never takes it.
fn relay_wait(why: usize, done: impl Fn(&Line) -> bool) {
    let mut line = line();
    if done(&line) {
        return;
    }
    LATE_STATS[1].fetch_add(1, Ordering::Relaxed);
    LATE_STATS[why].fetch_add(1, Ordering::Relaxed);
    if line.line.iter().any(|item| matches!(item, Late::Run(f) if f.queue == crate::queues::COMPUTE)) {
        crate::queues::settled();
    }
    let was_working = working(false);
    let zone = crate::submitzones::within(crate::submitzones::Kind::Landings);
    let waiting = std::time::Instant::now();
    let noted = crate::stall::doing(crate::stall::Doing::LineWait, why as u64);
    while !done(&line) {
        line = LINE_LANDED.wait(line).unwrap_or_else(|e| e.into_inner());
    }
    drop(noted);
    drop(line);
    drop(zone);
    stood(waiting);
    working(was_working);
    let us = waiting.elapsed().as_micros() as u64;
    LATE_STATS[12].fetch_add(us, Ordering::Relaxed);
    LATE_WAITED[why.min(10)].fetch_add(us, Ordering::Relaxed);
    SUBMISSION_US[1].fetch_add(us, Ordering::Relaxed);
}

/// What the thread that lands flights fetches card copies' pieces with
/// ([`late`]): a list, a fence and an event of its own (the host's are
/// behind the submission lock), and the memory the pieces come down to.
struct RelayFetch {
    list: Prelude,
    fence: ID3D12Fence,
    event: HANDLE,
    /// The last value signalled on `fence`.
    sent: u64,
    /// Buffer, mapping, bytes.
    buffer: Option<(ID3D12Resource, usize, u64)>,
}

/// The thread that lands flights ([`late`]): as soon as the card has run
/// the first flights of the line it takes them, with what follows them,
/// and does what they left to do ([`Host::relay_land`]); else it waits for
/// the card, or for a flight. It takes neither the submission lock nor
/// anything a caller of [`Host::settle`] may hold: resetting the landed
/// lists is left to [`lander`], looking at what queues hold to
/// [`late_helper`].
fn relay_worker() {
    frame_thread();
    let Some(host) = host() else {
        return;
    };
    #[cfg(feature = "diagnostics")]
    crate::copystat::own_thread();
    // Its merges spread over threads are counted apart from the submitting
    // thread's refreshes and snapshots.
    crate::shadow::wide_behind();
    // SAFETY: a plain event of our own.
    let Ok(event) = (unsafe { CreateEventW(None, false, false, None) }) else {
        fail(format_args!("no event for the thread that lands submissions sent ahead"));
    };
    let mut events = RelayEventPool::new(event);
    let mut reg_fail = RelayRegFailLog::default();
    let mut fetch: Option<RelayFetch> = None;
    loop {
        let next = {
            let mut line = line();
            loop {
                if line.line.is_empty() {
                    let _noted = crate::stall::doing(crate::stall::Doing::Idle, 0);
                    line = RELAY_MOVED.wait(line).unwrap_or_else(|e| e.into_inner());
                    continue;
                }
                // SAFETY: plain queries.
                let completed = host.fences.each_ref().map(|f| unsafe { f.GetCompletedValue() });
                let n = match landable(&line.line, completed) {
                    Ok(n) => n,
                    Err((queue, target)) => {
                        let ctx = match line.line.first() {
                            Some(Late::Run(f)) => RelayWaitContext {
                                flight: f.number,
                                kind: f.kind,
                                queue: f.queue,
                                target: f.fence,
                                done_at_arm: completed[f.queue],
                                submitted_at: f.submitted_at,
                                list_count: f.order.len(),
                                line_lists: line.lists,
                                line_items: line.line.len(),
                            },
                            _ => RelayWaitContext {
                                flight: 0,
                                kind: FlightKind::Title,
                                queue,
                                target,
                                done_at_arm: completed[queue],
                                submitted_at: std::time::Instant::now(),
                                list_count: 0,
                                line_lists: line.lists,
                                line_items: line.line.len(),
                            },
                        };
                        break Err(ctx);
                    }
                };
                line.settling = true;
                let items: Vec<Late> = line.line.drain(..n).collect();
                line.in_hand = items
                    .iter()
                    .filter_map(|l| match l {
                        Late::Write(at, what, bytes, _) => Some((*at, *what, *bytes)),
                        _ => None,
                    })
                    .collect();
                break Ok(items);
            }
        };
        match next {
            Ok(items) => {
                reg_fail.clear();
                host.relay_land(items, &mut fetch);
            }
            Err(ctx) => {
                let waiting = std::time::Instant::now();
                wait_relay_card(host, ctx, &mut events, &mut reg_fail);
                RELAY_STATS[2].fetch_add(waiting.elapsed().as_micros() as u64, Ordering::Relaxed);
            }
        }
    }
}

/// [`late`]: what shaders wrote to the declared ranges `back` of copies
/// in the PC's memory goes into title memory. As [`hand_back`], each byte
/// once, the pieces that differ found on several threads; but the merge is
/// `Shadow::relay_merge`, which does not write the copy, and the ranges
/// are not done with here (each flight's are, afterwards).
fn relay_hand_back(back: &[Declared]) {
    let _zone = larp_tracy::zone!("relay: hand back what shaders wrote");
    let mut work: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)> = Vec::new();
    for (shadow, declared) in back {
        if shadow.carded() {
            continue;
        }
        let mut spans: Vec<(usize, usize)> = Vec::new();
        join_ranges(&mut spans, declared.iter().copied());
        for &(from, to) in &spans {
            shadow.relay_compared(from, to - from);
        }
        work.extend(spans.into_iter().map(|(from, to)| (shadow.clone(), from, to)));
    }
    if work.is_empty() {
        return;
    }
    #[cfg(feature = "diagnostics")]
    let scanning = std::time::Instant::now();
    // Looked through without a lock: a piece that changes meanwhile (a
    // later flight writing, the title's bytes going in) is found now or by
    // that flight's landing, and the merge looks again under the lock.
    let found = crate::shadow::find_all(&work);
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::BackScanUs, scanning.elapsed().as_micros() as u64);
    let (mut now, mut title) = (Vec::new(), Vec::new());
    for ((shadow, from, to), found) in work.iter().zip(found) {
        let mut written = 0;
        for (at, n) in found {
            written += shadow.relay_merge(at, n, &mut now, &mut title);
        }
        COPY_BACK[1].fetch_add(written as u64, Ordering::Relaxed);
        #[cfg(feature = "diagnostics")]
        crate::copystat::compared(*from, to - from, written);
        let _ = (from, to);
    }
}

/// For the frame-rate line, with [`late`]: what the line of flights did
/// per frame since the last one.
fn late_line(frames: f64) {
    if !late() {
        return;
    }
    let s: Vec<f64> = LATE_STATS.iter().map(|s| s.swap(0, Ordering::Relaxed) as f64 / frames).collect();
    tracing::debug!(
        "submissions sent ahead per frame: {:.1} in {:.1} settles, {:.1} ms waiting for the card in them; \
         settled for: a synchronous submission or present {:.1}, a wait for a memory value {:.1}, \
         title memory changed under shader writes {:.1}, title memory read {:.1} (by a buffer copy {:.1}, a fill of upload memory {:.1}, \
         another copy {:.1}), a step of ours {:.1}, lists in the air {:.1}, compare results low {:.1}, \
         a blocking fence wait {:.1}; \
         {:.1} waits for memory values met by a flight's bottom-of-pipe write, {:.1} fence signals set behind flights",
        s[0],
        s[1],
        s[12] / 1000.0,
        s[WHY_SYNC],
        s[WHY_VALUE],
        s[WHY_STALE],
        s[WHY_READ],
        s[15],
        s[16],
        s[17],
        s[WHY_RUN],
        s[WHY_MOST],
        s[WHY_RESULTS],
        s[WHY_FENCE],
        s[13],
        s[14],
    );
    {
        let most = LAND_STATS[0].swap(0, Ordering::Relaxed);
        let longest = LAND_STATS[1].swap(0, Ordering::Relaxed) as f64 / 1000.0;
        let r = crate::queue::release_waited().map(|us| us as f64 / 1000.0 / frames);
        tracing::debug!(
            "landed lists: at most {most} waiting at once for their reset, {longest:.2} ms the longest from a landing to its reset; \
             waiting to look at what queues hold, per frame: the title's queue calls {:.2} ms, its presents {:.2}, \
             fence signals {:.2}, the thread that looks after a landing {:.2}, the memory value watcher {:.2}",
            r[0],
            r[1],
            r[2],
            r[3],
            r[4],
        );
    }
    {
        let w: Vec<f64> = LATE_WAITED.iter().map(|w| w.swap(0, Ordering::Relaxed) as f64 / 1000.0 / frames).collect();
        tracing::debug!(
            "of the waiting for the card in settles, per frame, by what settled: a synchronous submission or present {:.1} ms, \
             a wait for a memory value {:.1}, title memory changed under shader writes {:.1}, \
             title memory read {:.1}, a step of ours {:.1}, lists in the air {:.1}, compare results low {:.1}, a blocking fence wait {:.1}",
            w[WHY_SYNC],
            w[WHY_VALUE],
            w[WHY_STALE],
            w[WHY_READ],
            w[WHY_RUN],
            w[WHY_MOST],
            w[WHY_RESULTS],
            w[WHY_FENCE],
        );
    }
    #[cfg(feature = "diagnostics")]
    {
        let r: Vec<u64> = READ_SETTLES.iter().map(|r| r.swap(0, Ordering::Relaxed)).collect();
        let n = r[0].max(1) as f64;
        tracing::debug!(
            "settles for title memory read per frame (with the relay): {:.1}, each {:.1} ms; flights in the air when \
             one began {:.1}, still in the air when it ended {:.1} (the card kept busy behind it), {:.1} of them \
             left nothing in the air (the card idle until the next submission is prepared); {:.1} ms of the \
             relay's waits for fetches of card copies' pieces ended inside them (a fetch runs behind every flight \
             sent before it, so pieces come down inside their own flight where they can); \
             of the settling submissions' steps, {:.0} of {:.0} came before the first one the flights block (those \
             could be done while waiting); settles for the sweep (nominal interval {} ms): {:.2} a frame, {:.1} \
             ms a frame",
            r[0] as f64 / frames,
            r[3] as f64 / 1e3 / n,
            r[1] as f64 / n,
            r[2] as f64 / n,
            r[5] as f64 / frames,
            r[4] as f64 / 1e3 / frames,
            r[8] as f64 / n,
            r[9] as f64 / n,
            SWEEP_SETTLE_MS,
            r[6] as f64 / frames,
            r[7] as f64 / 1e3 / frames,
        );
        let l: Vec<u64> = FILL_LATE.iter().map(|r| r.swap(0, Ordering::Relaxed)).collect();
        tracing::debug!(
            "  fills of upload memory that met flights' writes when their submission began, per frame \
             (on: {}): {:.1}; done on the card in their list's prelude {:.1} ({:.3} MB, in {:.1} \
             lists' preludes, each a barrier that waits for the work before it, the copies and a barrier for the \
             scratch); the others on the CPU after the flights they meet: before their list's steps {:.1} waits \
             ({:.1} ms), the rest found those flights landed by then",
            u8::from(fill_late()),
            l[3] as f64 / frames,
            l[0] as f64 / frames,
            l[4] as f64 / 1e6 / frames,
            l[5] as f64 / frames,
            l[1] as f64 / frames,
            l[2] as f64 / 1e3 / frames,
        );
        tracing::debug!(
            "  tables' constant views in the fed graphics heap, read in the heap view with no copy: {:.1} a frame",
            CONSTANTS_IN_PLACE.swap(0, Ordering::Relaxed) as f64 / frames,
        );
        let c: Vec<f64> = CARD_CONSTANTS.iter().map(|c| c.swap(0, Ordering::Relaxed) as f64 / frames).collect();
        tracing::debug!(
            "  constant views of bytes in a buffer on the card, a frame: tables' views of what flights write {:.1} \
             bound where they are, {:.1} copied on the card for not lying on 256 bytes, {:.1} for the view's room; \
             of memory the GPU owns {:.1} bound where they are, {:.1} copied for not lying on 256 bytes, {:.1} for \
             the view's room; root views of memory the GPU owns not on 256 bytes, copied {:.1}; of the tables' \
             views not on 256 bytes of their host buffer, {:.1} at a title address on 256 bytes, {:.1} inside a \
             piece: {:.1} filled on the CPU from its system copy (no copy), and copied on the card {:.1} of a \
             piece a program was declared to write, {:.1} with no scratch memory (a copy on the card is three \
             legacy barrier calls and ends an open render pass)",
            c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7], c[8], c[9], c[10], c[11],
        );
        let w: Vec<f64> = WIDE_REFRESH.iter().map(|r| r.swap(0, Ordering::Relaxed) as f64).collect();
        let lw: Vec<f64> = crate::watch::LOCK_WAITS.iter().map(|r| r.swap(0, Ordering::Relaxed) as f64).collect();
        tracing::debug!(
            "the refreshes spread over threads per frame: {:.1} flushes, {:.1} ms of wall time, \
             {:.0} jobs (a copy each) of {:.1} ms in all (so {:.1} threads at once on average), the longest job of each \
             flush {:.1} ms summed, the submitting thread in jobs itself {:.1} ms (it stood {:.1} ms waiting for the \
             others); waits for the guards' lock {:.1} ms ({:.0} of 0.1 ms or more), for the write-watch journal's {:.1} \
             ms ({:.0}), all threads",
            w[0] / frames,
            w[1] / 1e3 / frames,
            w[2] / frames,
            w[3] / 1e3 / frames,
            w[3] / w[1].max(1.0),
            w[4] / 1e3 / frames,
            w[5] / 1e3 / frames,
            (w[1] - w[5]).max(0.0) / 1e3 / frames,
            lw[0] / 1e3 / frames,
            lw[2] / frames,
            lw[1] / 1e3 / frames,
            lw[3] / frames,
        );
        let p = crate::shadow::wide_stats().map(|v| v as f64);
        let notes = crate::stall::notes();
        tracing::debug!(
            "  the threads kept for work spread over threads, per frame: calls from the submitting side {:.1}, {:.1} ms \
             of wall time, {:.1} ms of it waiting for the kept threads after its own jobs; calls from the thread that \
             lands flights {:.1}, {:.1} ms, {:.1} ms waiting; jobs of another call run by a caller {:.1}; the stall \
             diagnostic's notes {:.0} and lock takers noted {:.0}",
            p[0] / frames,
            p[1] / 1e3 / frames,
            p[2] / 1e3 / frames,
            p[3] / frames,
            p[4] / 1e3 / frames,
            p[5] / 1e3 / frames,
            p[6] / frames,
            notes[0] as f64 / frames,
            notes[1] as f64 / frames,
        );
        let g = crate::shadow::gaps_stats().map(|v| v as f64);
        tracing::debug!(
            "  refreshes around ranges shaders of flights in the air may be writing, per frame: {:.0}, in {:.0} gaps",
            g[0] / frames,
            g[1] / frames,
        );
        let d = crate::shadow::snap_stats().map(|v| v as f64);
        tracing::debug!(
            "  shader-written ranges declared per frame: {:.0} declarations (their time: the phase \
             \"submission: shader-written ranges declared\"; {:.1} ms waiting for the copy's declared ranges' lock, {:.1} for the flights' counts', {:.1} for the snapshot's), each finding {:.1} \
             declared ranges and {:.1} flights' counted ranges in its copy on average; {:.0} found the snapshot's memory \
             without its lock, {:.1} snapshot buffers made ({:.1} ms); {:.1} MB noted for snapshots, taken in {:.1} \
             takings of {:.1} ms",
            d[0] / frames,
            d[2] / 1e3 / frames,
            d[3] / 1e3 / frames,
            d[4] / 1e3 / frames,
            d[1] / d[0].max(1.0),
            d[11] / d[0].max(1.0),
            d[12] / frames,
            d[6] / frames,
            d[7] / 1e3 / frames,
            d[10] / 1e6 / frames,
            d[8] / frames,
            d[9] / 1e3 / frames,
        );
        let k: Vec<[f64; 2]> = crate::safecopy::NOT_IN_PLACE
            .iter()
            .map(|r| [r[0].swap(0, Ordering::Relaxed) as f64 / frames, r[1].swap(0, Ordering::Relaxed) as f64 / 1e6 / frames])
            .collect();
        tracing::debug!(
            "reads of title memory through the kernel per frame, by why not in place: into title memory {:.0} \
             ({:.1} MB), the runtime changing the mapping {:.0} ({:.1} MB), the guards' lock held {:.0} ({:.1} MB), view \
             memory not read-only by us now (open for writing, absent, an alias) {:.0} ({:.1} MB), memory the guards \
             do not keep (write-watched heaps, windows) {:.0} ({:.1} MB)",
            k[0][0], k[0][1], k[2][0], k[2][1], k[3][0], k[3][1], k[4][0], k[4][1], k[5][0], k[5][1],
        );
        let c: Vec<u64> = CARD_ORDER.iter().map(|r| r.swap(0, Ordering::Relaxed)).collect();
        tracing::debug!(
            "  done on the card in queue order instead of settling, per frame: title buffer copies whose bytes \
             flights write (on: {}) {:.1} ({:.3} MB; with {:.1} card copies of their bytes into other \
             copies over the destination that the submission refreshes after the copy), {:.1} left to the settle; \
             refreshes over bytes another copy's shaders write (on: {}) {:.1} followed by card \
             copies ({:.3} MB; {:.1} of them of copies not in the card's memory: windows), {:.1} left to the settle \
             (the first ones of each kind are said once, with why); {:.1} steps taken off the plan after the asking \
             (the title wrote their source under the flights' writes: copies, refreshes and fills), \
             and the waits that made {:.1} ms",
            u8::from(copy_late()),
            c[0] as f64 / frames,
            c[1] as f64 / 1e6 / frames,
            c[8] as f64 / frames,
            c[2] as f64 / frames,
            u8::from(refresh_late()),
            c[3] as f64 / frames,
            c[4] as f64 / 1e6 / frames,
            c[9] as f64 / frames,
            c[5] as f64 / frames,
            c[6] as f64 / frames,
            c[7] as f64 / 1e3 / frames,
        );
        let r: Vec<f64> = RECHECK.iter().map(|r| r.swap(0, Ordering::Relaxed) as f64 / frames).collect();
        tracing::debug!(
            "  steps taken off the plan after the asking, per frame, by why their source counted as written under \
             the flights' writes (not write-watched / the asking did not cover it / a 64 KiB page of it written \
             since the copy took it): title buffer copies {:.1} / {:.1} / {:.1}, refreshes (by piece) {:.1} / {:.1} / \
             {:.1}, fills {:.1} / {:.1} / {:.1}",
            r[0], r[1], r[2], r[3], r[4], r[5], r[6], r[7], r[8],
        );
        let f: Vec<u64> = READ_FIRST.iter().map(|r| r.swap(0, Ordering::Relaxed)).collect();
        tracing::debug!(
            "  the first blocked step of those settles, per frame: a fill of upload memory only one host copy's \
             shaders may write {:.1} (a copy on the card behind the flights could take it without the settle), \
             another fill {:.1}, a title buffer copy {:.1}, a read of ours {:.1}, a refresh of a copy over bytes \
             another copy's shaders write {:.1}, a step that may write title memory {:.1}; it read {:.3} MB on \
             average, and met {:.1} MB of declared shader writes",
            f[0] as f64 / frames,
            f[1] as f64 / frames,
            f[2] as f64 / frames,
            f[3] as f64 / frames,
            f[4] as f64 / frames,
            f[5] as f64 / frames,
            f[6] as f64 / 1e6 / n,
            f[7] as f64 / 1e6 / n,
        );
    }
    {
        let r: Vec<f64> = RELAY_STATS.iter().map(|r| r.swap(0, Ordering::Relaxed) as f64 / frames).collect();
        tracing::debug!(
            "the relay per frame: {:.1} flights landed in {:.1} landings by the thread that copies back, \
             beside the submitting thread; that thread waited {:.1} ms for the card with nothing to land and {:.1} ms for \
             fetches of card copies' pieces, and was {:.1} ms landing in all (the frame line's \"copying back\" is its time; \
             \"settles\" above are waits of other threads for it)",
            r[1],
            r[0],
            r[2] / 1000.0,
            r[3] / 1000.0,
            r[4] / 1000.0,
        );
        if inflight_fetch() {
            let i: Vec<f64> = INFLIGHT_STATS.iter().map(|i| i.swap(0, Ordering::Relaxed) as f64 / frames).collect();
            tracing::debug!(
                "card copies' pieces fetched inside their flights per frame: {:.1} pieces \
                 ({:.2} MB) merged with no fetch of their own; {:.1} landings fetched after their flight (the wait above), {:.1} of \
                 them because a flight's pieces overflowed the slots",
                i[0],
                i[1] / (1 << 20) as f64,
                i[3],
                i[2],
            );
        }
    }
    {
        let [pages, runs, bytes] = crate::shadow::merged_stats().map(|n| n as f64 / frames);
        tracing::debug!(
            "title bytes put in under flights' shader writes per frame: {pages:.0} pages looked at, \
             {runs:.0} changed runs, {:.2} MB",
            bytes / (1 << 20) as f64
        );
    }
}

/// The ranges the shaders of `runs` may write, per host copy, as declared.
/// One list's lock at a time: a submission may name a list twice.
fn declared_writes(runs: &[&HostList]) -> Vec<Declared> {
    let mut back: Vec<Declared> = Vec::new();
    let mut add = |shadow: &std::sync::Arc<crate::shadow::Shadow>, address: usize, len: usize| {
        let range = (address, address + len);
        match back.iter_mut().find(|(s, _)| std::sync::Arc::ptr_eq(s, shadow)) {
            Some((_, ranges)) => {
                if !ranges.contains(&range) {
                    ranges.push(range);
                }
            }
            None => back.push((shadow.clone(), vec![range])),
        }
    };
    for list in runs {
        for step in &list.deferred().copies {
            if let Step::GpuWrite(shadow, address, len) = step {
                add(shadow, *address, *len);
            }
        }
        // What the list's card copies write ([`copy_late`]).
        for (shadow, address, len) in list.card_declared.lock().unwrap_or_else(|e| e.into_inner()).iter() {
            add(shadow, *address, *len);
        }
    }
    back
}

/// After `list` has run: the texels its read-backs copied into host
/// buffers of ours go to the title's memory (`HostList::defer_read_back`).
///
/// A submission that is waited for did this itself. One sent ahead
/// ([`late`]) did not, at any stage: the flights' lists were settled
/// without it, so the title read a buffer nobody wrote, as before read-backs
/// were made (the exposure metering's two small float targets, every frame).
fn read_backs(list: &HostList) {
    // Diagnostics: the constants the list read in the heap view, against
    // what they held at its submission.
    #[cfg(feature = "diagnostics")]
    list.deferred().heap_constants.compare();
    let texture_backs = std::mem::take(&mut list.deferred().texture_backs);
    if !texture_backs.is_empty() {
        crate::copyback::ran(texture_backs);
    }
    let readback_backs = std::mem::take(&mut list.deferred().readback_backs);
    if !readback_backs.is_empty() {
        crate::copyback::readbacks::land(readback_backs);
    }
    let on_complete = std::mem::take(&mut list.deferred().on_complete);
    for work in on_complete {
        work();
    }
    for (buffer, at, [row, rows, pitch]) in &list.deferred().backs {
        let mut data = std::ptr::null_mut();
        // SAFETY: a read-back buffer of ours, written by the list that has
        // run; the title's destination holds every row (checked when the
        // copy was recorded).
        unsafe {
            if buffer.Map(0, None, Some(&mut data)).is_ok() && !data.is_null() {
                let from = data.cast::<u8>().cast_const();
                for line in 0..*rows {
                    std::ptr::copy_nonoverlapping(from.add(line * row.next_multiple_of(256)), (*at as *mut u8).add(line * pitch), *row);
                }
                buffer.Unmap(0, None);
            }
        }
    }
}

/// After the card ran what declared `back`: what shaders wrote there goes
/// into title memory, and the ranges are done with.
fn hand_back(back: &[Declared]) {
    let _zone = larp_tracy::zone!("hand back what shaders wrote");
    // Every range first (the pieces that differ, found on several threads),
    // then the merges, in order. Each byte compared once: the world
    // declares dozens of views of its 174 MB heap that overlap almost
    // entirely, and comparing every one whole was gigabytes a frame
    // (0.3-0.5 s) for the few MB shaders wrote. Only ranges that overlap or
    // touch are joined: what lies between two was not given to shaders
    // (the snapshot does not hold it).
    let mut work: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)> = Vec::new();
    for (shadow, declared) in back {
        if shadow.carded() {
            // Done before (`Host::card_back`).
            continue;
        }
        let mut sorted = declared.clone();
        sorted.sort_unstable();
        let mut spans: Vec<(usize, usize)> = Vec::new();
        for (from, to) in sorted {
            match spans.last_mut() {
                Some(last) if from <= last.1 => last.1 = last.1.max(to),
                _ => spans.push((from, to)),
            }
        }
        work.extend(spans.into_iter().map(|(from, to)| (shadow.clone(), from, to)));
    }
    #[cfg(feature = "diagnostics")]
    let scanning = std::time::Instant::now();
    let found = crate::shadow::find_all(&work);
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::BackScanUs, scanning.elapsed().as_micros() as u64);
    for ((shadow, from, to), found) in work.iter().zip(found) {
        let written = shadow.copy_back_with(*from, to - from, found);
        COPY_BACK[1].fetch_add(written as u64, Ordering::Relaxed);
        #[cfg(feature = "diagnostics")]
        crate::copystat::compared(*from, to - from, written);
    }
    for (shadow, declared) in back {
        shadow.copy_back_done(declared);
    }
}

impl Host {
    /// Whether the host runs mesh shaders at shader model 6.6 (translated
    /// mesh shaders need both); logged once.
    pub(crate) fn mesh_shaders(&self) -> bool {
        static MESH: OnceLock<bool> = OnceLock::new();
        *MESH.get_or_init(|| {
            let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS7::default();
            let mut model = D3D12_FEATURE_DATA_SHADER_MODEL {
                HighestShaderModel: D3D_SHADER_MODEL_6_6,
            };
            // SAFETY: each query writes its own structure of the given size.
            let ok = unsafe {
                self.device
                    .CheckFeatureSupport(
                        D3D12_FEATURE_D3D12_OPTIONS7,
                        (&raw mut options).cast(),
                        size_of_val(&options) as u32,
                    )
                    .is_ok()
                    && self
                        .device
                        .CheckFeatureSupport(
                            D3D12_FEATURE_SHADER_MODEL,
                            (&raw mut model).cast(),
                            size_of_val(&model) as u32,
                        )
                        .is_ok()
            };
            let mesh = ok
                && options.MeshShaderTier != D3D12_MESH_SHADER_TIER_NOT_SUPPORTED
                && model.HighestShaderModel.0 >= D3D_SHADER_MODEL_6_6.0;
            tracing::info!(supported = mesh, "host device: mesh shaders");
            mesh
        })
    }

    /// The host device as `ID3D12Device10` if it reports relaxed format
    /// casting (`D3D12_OPTIONS12.RelaxedFormatCastingSupported`): what makes
    /// a texture castable to formats outside its family
    /// (`crate::formatviews`); with the answer and whether the device has
    /// that interface. Asked once.
    pub(crate) fn format_casting(&self) -> (Option<&'static ID3D12Device10>, bool, bool) {
        static CASTING: OnceLock<(Option<ID3D12Device10>, bool, bool)> = OnceLock::new();
        let (device, relaxed, device10) = CASTING.get_or_init(|| {
            let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS12::default();
            // SAFETY: writes `options` of the given size.
            let ok = unsafe {
                self.device
                    .CheckFeatureSupport(
                        D3D12_FEATURE_D3D12_OPTIONS12,
                        (&raw mut options).cast(),
                        size_of_val(&options) as u32,
                    )
                    .is_ok()
            };
            let relaxed = ok && options.RelaxedFormatCastingSupported.as_bool();
            let device = self.device.cast::<ID3D12Device10>().ok();
            let device10 = device.is_some();
            (device.filter(|_| relaxed), relaxed, device10)
        });
        (device.as_ref(), *relaxed, *device10)
    }

    /// The host device as `ID3D12Device10`, whose creation calls take a
    /// texture's first layout (`crate::resource` `host_texture`).
    pub(crate) fn device10(&self) -> Option<&'static ID3D12Device10> {
        static DEVICE: OnceLock<Option<ID3D12Device10>> = OnceLock::new();
        DEVICE.get_or_init(|| self.device.cast().ok()).as_ref()
    }

    /// Whether the host GPU supports the depth bounds test; logged once.
    pub(crate) fn depth_bounds(&self) -> bool {
        static BOUNDS: OnceLock<bool> = OnceLock::new();
        *BOUNDS.get_or_init(|| {
            let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS2::default();
            // SAFETY: writes `options` of the given size.
            let ok = unsafe {
                self.device
                    .CheckFeatureSupport(
                        D3D12_FEATURE_D3D12_OPTIONS2,
                        (&raw mut options).cast(),
                        size_of_val(&options) as u32,
                    )
                    .is_ok()
            };
            let supported = ok && options.DepthBoundsTestSupported.as_bool();
            tracing::info!(supported, "host device: depth bounds test");
            supported
        })
    }

    /// A new list, open for recording on one of this thread's allocators.
    #[track_caller]
    pub(crate) fn new_list(&self) -> windows::core::Result<HostList> {
        self.counted_list(true)
    }

    /// A new list, closed and on no allocator, as one given back is
    /// ([`HostList::release`]): [`HostList::reset`] opens it.
    #[track_caller]
    pub(crate) fn new_closed_list(&self) -> windows::core::Result<HostList> {
        self.counted_list(false)
    }

    #[track_caller]
    fn counted_list(&self, open: bool) -> windows::core::Result<HostList> {
        crate::made::at("host list", 0);
        #[cfg(feature = "diagnostics")]
        let started = std::time::Instant::now();
        #[cfg(feature = "diagnostics")]
        let before = private_bytes();
        let list = self.make_list(open);
        LISTS[0].fetch_add(1, Ordering::Relaxed);
        // (May shrink while a list is made, on another thread's account:
        // added as it is, the sum is what counts.)
        #[cfg(feature = "diagnostics")]
        LISTS[2].fetch_add(private_bytes().wrapping_sub(before), Ordering::Relaxed);
        #[cfg(feature = "diagnostics")]
        {
            use crate::copystat::{C, add};
            add(C::HostLists, 1);
            add(C::HostListNs, started.elapsed().as_nanos() as u64);
        }
        list
    }

    /// An allocator and a closed list of their own, for the card copies'
    /// lists ([`CardWork`], [`RelayFetch`]): sent and waited for on threads
    /// of their own, they keep their allocators.
    #[track_caller]
    fn own_pair(&self) -> Option<Prelude> {
        crate::made::at("allocator and list", 0);
        // SAFETY: plain object creation.
        let made: windows::core::Result<Prelude> = unsafe {
            (|| {
                let allocator: ID3D12CommandAllocator =
                    self.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
                let list: ID3D12GraphicsCommandList =
                    self.device
                        .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)?;
                list.Close()?;
                Ok((allocator, list))
            })()
        };
        match made {
            Ok(pair) => Some(pair),
            Err(e) => {
                tracing::warn!(error = %e, "copies in the card's memory: no allocator and list");
                None
            }
        }
    }

    /// A closed list of `kind` (`crate::allocators`) on no allocator, for a
    /// list of ours opened on the allocators of the thread that records it
    /// (preludes, lists behind, the sends ahead of a submission).
    #[track_caller]
    fn closed_list(&self, kind: usize) -> Option<ID3D12GraphicsCommandList> {
        crate::made::at(if kind == crate::allocators::COPY { "copy list" } else { "list" }, 0);
        match crate::allocators::closed_list(kind, &self.device) {
            Ok(list) => Some(list),
            Err(e) => {
                tracing::warn!(error = %e, "host lists: no list of our own");
                None
            }
        }
    }

    /// [`Host::closed_list`] for a host list's prelude or list behind,
    /// counted as a prelude ([`LISTS`]).
    #[track_caller]
    fn prelude_list(&self) -> Option<ID3D12GraphicsCommandList> {
        LISTS[1].fetch_add(1, Ordering::Relaxed);
        self.closed_list(crate::allocators::DIRECT)
    }

    /// A host list, open on one of this thread's allocators or closed on
    /// none.
    fn make_list(&self, open: bool) -> windows::core::Result<HostList> {
        let _zone = larp_tracy::zone!("host list made");
        let (lease, list) = if open {
            let (lease, list) = crate::allocators::create(crate::allocators::DIRECT, &self.device)?;
            (Some(lease), list)
        } else {
            (None, crate::allocators::closed_list(crate::allocators::DIRECT, &self.device)?)
        };
        {
            let prelude = OnceLock::new();
            #[cfg(feature = "diagnostics")]
            crate::passes::watch(&list);
            let list7 = list.cast::<ID3D12GraphicsCommandList7>()?;
            // SAFETY: a plain query; a command list's type never changes.
            let is_direct = unsafe { list7.GetType() } == D3D12_COMMAND_LIST_TYPE_DIRECT;
            Ok(HostList {
                list,
                list7,
                is_direct,
                deferred: Mutex::default(),
                held_lately: Default::default(),
                scratch: Mutex::default(),
                named: Mutex::default(),
                entries: Mutex::default(),
                away: Mutex::default(),
                twins: Mutex::default(),
                pass_state: std::sync::atomic::AtomicBool::new(false),
                barrier: std::sync::atomic::AtomicBool::new(false),
                title: false,
                uses_changed: std::sync::atomic::AtomicU64::new(0),
                texture_writes: std::sync::atomic::AtomicU64::new(0),
                prelude,
                behind: OnceLock::new(),
                leases: Mutex::new([lease, None, None]),
                pipelines: Arc::default(),
                budget: OnceLock::new(),
                card_budget: OnceLock::new(),
                indirect_args: Mutex::default(),
                card_constants: Mutex::default(),
                card_reads: Mutex::default(),
                repeat: std::sync::atomic::AtomicU8::new(0),
                card_fills: Mutex::default(),
                card_declared: Mutex::default(),
                card_closed: Mutex::default(),
                id: std::sync::atomic::AtomicU64::new(fresh_id()),
                refresh_epoch: std::sync::atomic::AtomicU64::new(0),
                _alive: Counted::new(),
                queries: crate::query::OnList::default(),
                zones: crate::cardzones::OnList::default(),
                notes: Arc::default(),
                #[cfg(feature = "diagnostics")]
                stamps: OnceLock::new(),
                #[cfg(feature = "diagnostics")]
                barrier_marks: Mutex::default(),
            })
        }
    }

    /// The card's clock ([`CARD_CLOCK_US`]), made lazily when the F9 overlay
    /// or `debug` logging first needs it.
    fn card_clock(&self) -> Option<&'static CardClock> {
        static CLOCK: OnceLock<Option<CardClock>> = OnceLock::new();
        static WATCH: std::sync::Once = std::sync::Once::new();
        static WATCH_HELD: std::sync::Once = std::sync::Once::new();
        let clock = CLOCK
            .get_or_init(|| {
                // SAFETY: plain fences on our device.
                let fence = || unsafe { self.device.CreateFence::<ID3D12Fence>(0, D3D12_FENCE_FLAG_NONE) }.ok();
                let now = std::time::Instant::now();
                Some(CardClock {
                    fences: [fence()?, fence()?],
                    host: self.fences.clone(),
                    state: Mutex::new(ClockState {
                        sent: [0; 2],
                        idle: [Some(now); 2],
                        none: None,
                        waits: Default::default(),
                        waits_stopped: [false; 2],
                        held: [None; 2],
                        both: None,
                    }),
                    sent: [std::sync::Condvar::new(), std::sync::Condvar::new()],
                    waits: [std::sync::Condvar::new(), std::sync::Condvar::new()],
                })
            })
            .as_ref()?;
        WATCH.call_once(|| {
            for queue in [crate::queues::GRAPHICS, crate::queues::COMPUTE] {
                let name = format!("larp-card-clock-{}", crate::queues::name(queue));
                if let Err(e) = std::thread::Builder::new().name(name).spawn(move || card_clock_watch(clock, queue)) {
                    tracing::warn!(error = %e, "card's clock: no thread; its idle times stay 0");
                }
            }
        });
        if card_clock_held_active() {
            WATCH_HELD.call_once(|| {
                for queue in [crate::queues::GRAPHICS, crate::queues::COMPUTE] {
                    let name = format!("larp-card-clock-{}-held", crate::queues::name(queue));
                    if let Err(e) = std::thread::Builder::new().name(name).spawn(move || card_clock_held(clock, queue)) {
                        clock.state.lock().unwrap_or_else(|e| e.into_inner()).stop_waits(queue);
                        tracing::warn!(error = %e, "card's clock: no thread; its held times stay 0");
                    }
                }
            });
        }
        Some(clock)
    }

    /// A list for the sends ahead of a submission ([`Host::small_send`]
    /// and the others), open on one of this thread's allocators: one whose
    /// submission has finished, or a new one. [`keep_small`] keeps it once
    /// it is closed and sent.
    fn small_list(&self) -> Option<Small> {
        let finished = FINISHED.load(Ordering::Acquire);
        let kept = {
            let mut pool = SMALL_LISTS.lock().unwrap_or_else(|e| e.into_inner());
            // Those whose submission has finished give their allocators and
            // held copies back.
            for (_, lease, _, held) in pool.iter_mut().filter(|(n, ..)| *n <= finished) {
                *lease = None;
                held.clear();
            }
            pool.iter().position(|(n, ..)| *n <= finished).map(|i| pool.swap_remove(i).2)
        };
        let list = match kept {
            Some(list) => list,
            None => self.closed_list(crate::allocators::DIRECT)?,
        };
        match crate::submitzones::host(|| crate::allocators::open(crate::allocators::DIRECT, &list)) {
            Ok(lease) => Some((lease, list)),
            Err(e) => {
                tracing::warn!(error = %e, "submissions: a list sent ahead of one did not open");
                None
            }
        }
    }

    /// A list of ours with the title's wait for earlier work as
    /// `crate::barriers::sync_wait` records it, for a title list submitted
    /// again with no reset since ([`Repeat`]): one of the small lists, kept
    /// until submission `number` has finished, so that no list is sent
    /// again while it may be on the card. `None` where no list could be
    /// had, the wait not be recorded or the list not be closed.
    fn sync_list(&self, number: u64) -> Option<ID3D12CommandList> {
        let (lease, list) = self.small_list()?;
        crate::cardzones::layer(&list, false, "layer: title's waits for earlier work, recorded again");
        let recorded = crate::barriers::sync_on(&list).is_ok();
        // (A list not sent is not closed for the card's times: they are
        // not read.)
        if recorded {
            crate::cardzones::layer_close(&list);
        }
        // SAFETY: an open list of ours; closed also where nothing was
        // recorded, as a list kept is.
        let closed = unsafe { list.Close() }.is_ok();
        let out = if recorded && closed { list.cast().ok() } else { None };
        keep_small(number, (lease, list), Vec::new());
        out
    }

    /// Ahead of submission `number`'s lists, and of the card's other copies
    /// ([`Host::card_before`]): the bytes of taken buffers of the
    /// write-combined heap and of buffer objects waiting to go up to their
    /// copies (`crate::shadow::owned_sends`, `crate::wcheap`,
    /// `crate::bufobj`).
    ///
    /// Buffer objects' and taken buffers' go to the copy queue
    /// ([`Host::copy_send`]), in the order they were taken, and order
    /// neither host queue: every host submission from this one on goes
    /// behind them ([`Host::behind_copies`]). Each was taken at the title's
    /// event for its bytes (a write lock's close, initial data, a use under
    /// an open lock), into a buffer of its own in the card's memory. On the
    /// console a CPU write there is seen by all GPU work that has not run, so
    /// the title itself keeps lists still to run from depending on those
    /// bytes as they were: a buffer object no shader writes (it leaves the
    /// class otherwise), and a taken ring member is written by the CPU again
    /// only once the lists of its last use are behind the title's latency
    /// limit, their async work joined to the graphics queue.
    /// Nothing the layer's own work in a list does reads or writes
    /// these copies (their shader writes are not declared, compared or
    /// copied back).
    ///
    /// A readback object's (`crate::copyback`) stays on the graphics queue
    /// behind every compute flight the card may still run: the layer copies
    /// it back behind its writers, and no rule of the title's read so far
    /// orders a CPU write into it against that.
    fn small_send(&self, number: u64) {
        let _zone = larp_tracy::zone!("small_send");
        let owned = if crate::shadow::owned_sends_waiting() { crate::shadow::owned_sends(number) } else { Vec::new() };
        if owned.is_empty() {
            return;
        }
        let (owned, up): (Vec<_>, Vec<_>) = owned.into_iter().partition(|send| send.copy.readback().is_some());
        if !up.is_empty() {
            let copies: Vec<CopyUp> = up
                .iter()
                .map(|send| CopyUp {
                    class: if send.copy.uploaded() { CopyClass::Object } else { CopyClass::Taken },
                    to: send.copy.buffer.clone(),
                    from: send.upload.clone(),
                    offset: send.offset,
                    at: 0,
                    len: send.len,
                })
                .collect();
            self.copy_send(number, &copies);
            // Until this submission has finished (it is counted started),
            // whose queue runs behind the copies: the copies they go into,
            // and the upload buffers of their own (an arena's piece is kept
            // by its arena until then).
            for send in up {
                if send.own_buffer() {
                    retire(send.upload);
                }
                retire(send.copy);
            }
        }
        if owned.is_empty() {
            return;
        }
        self.graphics_send(crate::queues::SEND_READBACK, |t| owned.iter().any(|send| t.names(std::sync::Arc::as_ptr(&send.copy) as usize)));
        let Some((lease, list)) = self.small_list() else {
            fail(format_args!("no host list to send readback objects' bytes up"));
        };
        crate::cardzones::layer(&list, true, "layer: readback objects' bytes up");
        // Drop any earlier upload completely overwritten by a later upload to
        // the exact same destination buffer in this batch (O(N) backward scan).
        let mut max_later: FastMap<usize, u64> = FastMap::default();
        let mut keep = vec![true; owned.len()];
        for (i, send) in owned.iter().enumerate().rev() {
            let ptr = std::sync::Arc::as_ptr(&send.copy) as usize;
            let entry = max_later.entry(ptr).or_insert(0);
            if *entry >= send.len {
                keep[i] = false;
            } else {
                *entry = send.len;
            }
        }
        // SAFETY: the list's last submission finished; live buffers (held
        // with the list until this one has).
        let sent = unsafe {
            (|| -> windows::core::Result<()> {
                // Flush earlier shader/copy reads and writes on the graphics
                // queue before overwriting destination buffers.
                crate::barriers::copy_before_on(&list);
                let mut touched: FastSet<usize> = FastSet::default();
                // In the order they were made: a later one holds later bytes.
                for (send, &emit) in owned.iter().zip(&keep) {
                    if !emit {
                        continue;
                    }
                    let ptr = std::sync::Arc::as_ptr(&send.copy) as usize;
                    if !touched.insert(ptr) {
                        crate::barriers::copy_waw_on(&list);
                        touched.clear();
                        touched.insert(ptr);
                    }
                    list.CopyBufferRegion(&send.copy.buffer, 0, &send.upload, send.offset, send.len);
                }
                // Make copy writes visible to subsequent graphics/copy work
                // submitted on the same queue (including `card_before` and
                // this submission's draws/dispatches).
                crate::barriers::copy_after_on(&list);
                crate::cardzones::layer_close(&list);
                crate::submitzones::host(|| -> windows::core::Result<()> {
                    list.Close()?;
                    self.queues[crate::queues::GRAPHICS].ExecuteCommandLists(&[Some(list.cast()?)]);
                    Ok(())
                })?;
                Ok(())
            })()
        };
        if let Err(e) = sent {
            fail(format_args!("readback objects' bytes could not be sent up ({e})"));
        }
        self.card_sent(crate::queues::GRAPHICS);
        let mut held: Vec<std::sync::Arc<crate::shadow::Shadow>> = Vec::new();
        for send in owned {
            // Until this submission has finished (it is counted started);
            // an arena's piece is kept by its arena until then.
            if send.own_buffer() {
                retire(send.upload);
            }
            held.push(send.copy);
        }
        keep_small(number, (lease, list), held);
    }

    /// A list of the copy queue's for [`Host::copy_send`], open on one of
    /// this thread's copy allocators: one whose submission has finished, or
    /// a new one. [`keep_copy`] keeps it once it is closed and sent.
    fn copy_list(&self) -> Option<Small> {
        let finished = FINISHED.load(Ordering::Acquire);
        let kept = {
            let mut pool = COPY_LISTS.lock().unwrap_or_else(|e| e.into_inner());
            // Those whose submission has finished give their allocators back.
            for (_, lease, _) in pool.iter_mut().filter(|(n, ..)| *n <= finished) {
                *lease = None;
            }
            pool.iter().position(|(n, ..)| *n <= finished).map(|i| pool.swap_remove(i).2)
        };
        let list = match kept {
            Some(list) => list,
            None => self.closed_list(crate::allocators::COPY)?,
        };
        match crate::submitzones::host(|| crate::allocators::open(crate::allocators::COPY, &list)) {
            Ok(lease) => Some((lease, list)),
            Err(e) => {
                tracing::warn!(error = %e, "copy queue: no list");
                None
            }
        }
    }

    /// Ahead of submission `number`'s lists, under the submission lock:
    /// `copies` go to the copy queue in the order given, which is the order
    /// their bytes were taken ([`copy_runs`]: a copy all of whose bytes
    /// later ones write is left out; each run is a list of its own and an
    /// `ExecuteCommandLists` call of its own, in order, its copies writing no
    /// byte another copy of the run writes; within each disjoint run, touching
    /// copies with the same class, destination, and contiguous source upload
    /// bytes are coalesced into one `CopyBufferRegion`; a byte two runs write
    /// is written by the later run last, the calls finishing in order on the
    /// queue).
    /// The copy queue's fence is signalled behind them where the next host
    /// submission's queue goes behind them ([`Host::behind_copies`]), so
    /// that one submission's sends of every class take one signal. The lists
    /// are used again once submission `number` has finished; what they read
    /// and write (the upload buffers and the destinations) is the caller's
    /// to keep until then.
    pub(crate) fn copy_send(&self, number: u64, copies: &[CopyUp]) {
        let _zone = larp_tracy::zone!("copy_send");
        if copies.is_empty() {
            return;
        }
        let mut scratch = Vec::new();
        let mut merged = Vec::new();
        for run in copy_runs(copies) {
            coalesce_copy_run(copies, &run, &mut scratch, &mut merged);
            let Some((lease, list)) = self.copy_list() else {
                fail(format_args!("no list for the copy queue"));
            };
            // SAFETY: the list's last submission finished; live buffers (the
            // caller keeps them until this one has).
            let sent = unsafe {
                crate::submitzones::host(|| -> windows::core::Result<()> {
                    for &entry in &merged {
                        let copy = &copies[entry.first];
                        list.CopyBufferRegion(&copy.to, copy.at, &copy.from, copy.offset, entry.len);
                    }
                    list.Close()?;
                    self.copy_queue.ExecuteCommandLists(&[Some(list.cast()?)]);
                    Ok(())
                })
            };
            if let Err(e) = sent {
                fail(format_args!("copies could not be sent on the copy queue ({e})"));
            }
            crate::transfer_stats::internal_copy(
                merged.len() as u64,
                merged.iter().map(|entry| entry.len).sum(),
            );
            keep_copy(number, (lease, list));
            for &entry in &merged {
                let copy = &copies[entry.first];
                COPY_COUNTS[2 * copy.class as usize].fetch_add(1, Ordering::Relaxed);
                COPY_COUNTS[2 * copy.class as usize + 1].fetch_add(entry.len, Ordering::Relaxed);
            }
            COPY_COUNTS[COPY_LIST_COUNT].fetch_add(1, Ordering::Relaxed);
            COPIES_UNSIGNALLED.store(true, Ordering::Relaxed);
        }
    }

    /// Signals `copy_fence` behind any copies sent since the last signal.
    /// Called under `self.submitted`.
    fn signal_copies(&self) {
        if COPIES_UNSIGNALLED.swap(false, Ordering::Relaxed) {
            let value = self.copy_sent.load(Ordering::Acquire) + 1;
            // SAFETY: our queue and its fence.
            if let Err(e) = unsafe { self.copy_queue.Signal(&self.copy_fence, value) } {
                fail(format_args!("the copy queue's fence could not be signalled ({e})"));
            }
            self.copy_sent.store(value, Ordering::Release);
            COPY_COUNTS[COPY_SIGNAL_COUNT].fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Host queue `queue` runs nothing sent to it from here on before the
    /// copy queue has run everything sent to it so far ([`Host::copy_send`]):
    /// the copy queue's fence signalled behind what it was sent since its
    /// last signal, and a wait on the queue for that value, unless the
    /// queue was told to wait for that much before or the fence has reached
    /// it. Counted ([`COPY_WAITS`]) where the queue was not behind it yet.
    /// Called under the submission lock, as [`Host::copy_send`] is; taken
    /// under the lock of [`Host::copy_waited`], so that whatever any thread
    /// sends to the queue after it returns is behind the copies.
    fn behind_copies(&self, queue: usize) {
        // Independent of copy_sent: an early heap drain can be the only
        // new work, including on an otherwise empty title submission.
        self.behind_heap(queue);
        self.signal_copies();
        let value = self.copy_sent.load(Ordering::Acquire);
        let mut waited = self.copy_waited.lock().unwrap_or_else(|e| e.into_inner());
        if value <= waited[queue] {
            return;
        }
        waited[queue] = value;
        COPY_WAITS[0].fetch_add(1, Ordering::Relaxed);
        // SAFETY: a plain query.
        let completed = unsafe { self.copy_fence.GetCompletedValue() };
        if completed == u64::MAX {
            fail(format_args!("the host device was removed while waiting for the copy fence"));
        }
        if completed >= value {
            return;
        }
        // SAFETY: our queue and the copy queue's fence, at a value whose
        // signal is on the copy queue.
        if let Err(e) = unsafe { self.queues[queue].Wait(&self.copy_fence, value) } {
            fail(format_args!("a host queue could not be told to wait for the copy queue ({e})"));
        }
        COPY_WAITS[1].fetch_add(1, Ordering::Relaxed);
        crate::cardzones::behind(queue, crate::cardzones::WAIT_COPY);
    }

    /// Ahead of submission `number`'s lists and of everything else of it:
    /// the pieces' bytes waiting to go up (`crate::pieces`), on the copy
    /// queue, as the title's pager puts its page mappings on a copy queue of
    /// its own that nothing orders against its other queues. Every host
    /// submission from this one on goes behind them
    /// ([`Host::behind_copies`]).
    ///
    /// A piece's memory is a chunk of a reserved buffer, mapped on the
    /// graphics queue (`crate::sparse`): the mappings of every chunk taken
    /// so far go out first here, which holds those of every copy taken (a
    /// piece takes its chunks before its bytes are queued), and the copy
    /// queue goes behind them ([`Host::copies_behind_tiles`]).
    fn pieces_send(&self, number: u64) {
        let _zone = larp_tracy::zone!("pieces_send");
        let (copies, sparses) = crate::pieces::take();
        if copies.is_empty() {
            return;
        }
        crate::sparse::send(self);
        self.copies_behind_tiles();
        self.copy_send(number, &copies);
        crate::pieces::sent(&copies);
        // Until this submission has finished (it is counted started), whose
        // queue runs behind the copies: the upload memory, the buffer written
        // (a piece's own buffer is let go when its piece's release has
        // settled, which can be before the copy has run), and any reserved
        // `Sparse` backing so its tiles cannot be unmapped before the copy.
        for c in copies {
            retire(c.from);
            retire(c.to);
        }
        for s in sparses {
            retire(s);
        }
    }

    /// Ahead of submission `number`'s lists: what waits in
    /// `crate::texevents`. The slots showing textures whose memory was
    /// released keep them for the lists that may still read them
    /// (`crate::texevents::linger`), and are made null last here, once
    /// those have finished; one list moves the textures filled again to
    /// the copy state, copies every upload, and moves every texture of the
    /// drain to the shader-read state, where they stay; then the slots the
    /// events wrote are made, but those held on what they showed
    /// (`crate::texevents::hold`); then the held slots whose texture's
    /// copy now runs before every list that may read them, or whose texture
    /// left the registry.
    fn texture_send(&self, number: u64) {
        let _zone = larp_tracy::zone!("texture_send");
        // The mip handles' first: a handle's slots are made again after its
        // texture's copies, under the same holds.
        self.mips_send(number);
        if let Some(drained) = crate::texevents::take() {
            self.texture_drain(number, drained);
        }
        let due = crate::texevents::due();
        if !due.is_empty() {
            let began = std::time::Instant::now();
            for handle in due {
                crate::descriptor::mirror_now(handle);
                crate::texevents::tried(handle);
            }
            crate::texevents::flips_took(began.elapsed().as_micros() as u64);
        }
        // Last, so that a slot held on a released texture is flipped
        // first: the slots whose released texture no list reads any more.
        for (handle, hosted) in crate::texevents::lingered(finished()) {
            // (A slot shows only a texture that was made.)
            if let Some(texture) = hosted.made()
                && crate::descriptor::unmake_shown(handle, texture)
            {
                crate::slotfree::nulled(
                    handle,
                    false,
                    || "a released texture of the registry".to_string(),
                    || "by the end of a linger".to_string(),
                );
                crate::texevents::nulled();
            }
        }
    }

    /// [`Host::texture_send`]'s drain of what the events queued.
    fn texture_drain(&self, number: u64, drained: crate::texevents::Drained) {
        // Slots showing a texture whose memory was released keep it for
        // the lists that may still read them (`crate::texevents::linger`).
        for (handle, hosted) in drained.unbind {
            crate::texevents::linger(handle, hosted, number);
        }
        if !drained.uploads.is_empty() {
            // Only wait behind in-flight compute work if at least one destination
            // texture was already drained or handed to a descriptor slot (`Maker::Slot`)
            // and could therefore be sampled by an in-flight compute list. Freshly
            // streamed textures that were pre-allocated by `read_late()` (`Maker::Thread`)
            // have never been bound to any shader slot; still mark `sends_made` so
            // subsequent compute submissions wait for this upload (`freaky-larp 4c321ab`,
            // GPL-3.0-or-later).
            let any_existing = drained.uploads.iter().any(|u| u.hosted.may_be_read());
            if any_existing {
                self.graphics_send(crate::queues::SEND_EVENT_TEXTURES, |_| false);
            } else {
                self.sends_made.store(true, Ordering::Relaxed);
            }
            let read = crate::texevents::shader_read();
            let Some((lease, list)) = self.small_list() else {
                fail(format_args!("no host list for the texture events' uploads"));
            };
            crate::cardzones::layer(&list, true, "layer: texture uploads");
            // Each texture moves once to the copy state and once out of it,
            // however many uploads of it the drain has.
            let mut seen = std::collections::BTreeSet::new();
            // (Each with its texture, made here if neither the texture
            // thread nor a slot needed it yet; one the host had no memory
            // for has no copy and no state.)
            let textures: Vec<(&crate::texevents::Hosted, &ID3D12Resource)> = drained
                .uploads
                .iter()
                .map(|u| &*u.hosted)
                .filter(|h| seen.insert(std::ptr::from_ref(*h) as usize))
                .filter_map(|h| Some((h, h.texture(crate::texevents::Maker::Drain)?)))
                .collect();
            let to_copy: Vec<D3D12_RESOURCE_BARRIER> = textures
                .iter()
                .filter(|(h, _)| h.ready())
                .map(|(_, texture)| transition(texture, read, D3D12_RESOURCE_STATE_COPY_DEST))
                .collect();
            let to_read: Vec<D3D12_RESOURCE_BARRIER> =
                textures.iter().map(|(_, texture)| transition(texture, D3D12_RESOURCE_STATE_COPY_DEST, read)).collect();
            // SAFETY: the list's last submission finished; live textures and
            // upload buffers (retired below, held by the drain until then),
            // footprints inside them.
            let sent = unsafe {
                (|| -> windows::core::Result<()> {
                    if !to_copy.is_empty() {
                        crate::barriers::resource_barrier(&list, &to_copy);
                    }
                    for upload in &drained.uploads {
                        let Some((buffer, copies)) = upload.copies() else { continue };
                        let Some(texture) = upload.hosted.made() else { continue };
                        for (subresource, footprint) in copies {
                            let to = D3D12_TEXTURE_COPY_LOCATION {
                                pResource: std::mem::transmute_copy(texture),
                                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: subresource },
                            };
                            let from = D3D12_TEXTURE_COPY_LOCATION {
                                pResource: std::mem::transmute_copy(buffer),
                                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: footprint },
                            };
                            list.CopyTextureRegion(&to, 0, 0, 0, &from, None);
                        }
                    }
                    if !to_read.is_empty() {
                        crate::barriers::resource_barrier(&list, &to_read);
                    }
                    crate::cardzones::layer_close(&list);
                    crate::submitzones::host(|| -> windows::core::Result<()> {
                        list.Close()?;
                        self.queues[crate::queues::GRAPHICS].ExecuteCommandLists(&[Some(list.cast()?)]);
                        Ok(())
                    })?;
                    Ok(())
                })()
            };
            if let Err(e) = sent {
                fail(format_args!("the texture events' uploads could not be sent ({e})"));
            }
            for (h, _) in &textures {
                h.set_sent(number);
            }
            keep_small(number, (lease, list), Vec::new());
            self.card_sent(crate::queues::GRAPHICS);
        }
        // Until this submission has finished (it is counted started).
        for upload in drained.uploads {
            if let Some(buffer) = upload.buffer() {
                retire(buffer);
            }
        }
        for handle in drained.mirrors {
            crate::descriptor::mirror_now(handle);
        }
        for handle in drained.remakes {
            crate::descriptor::remake(handle, crate::descriptor::host::By::Drain);
        }
    }

    /// Whether a `mips_send` batch can touch any texture that a prior compute
/// submission may still be reading. Every op that enters `seen` (including
/// `Op::Shows`, which can emit a resource barrier) must be checked.
fn mips_ops_need_compute_wait(ops: &[crate::mips::Op]) -> bool {
    use crate::mips::Op;
    ops.iter().any(|op| match op {
        Op::Upload { into, .. } => into.may_be_read(),
        Op::Copy { .. } => true,
        Op::Shows { hosted, .. } => hosted.may_be_read(),
    })
}

/// [`Host::texture_send`]'s part for the mip handles (`crate::mips`):
    /// one list makes their queued uploads and card copies in the order
    /// they were queued, each texture moved to the copy state it needs
    /// (destination, or source for a card copy) from the state the last op
    /// left it in (one never drained is in the copy-destination state, one
    /// drained in its resting state, `crate::texevents::Hosted::rest`), and
    /// every texture of the list to its resting state at its end. A texture
    /// that became a handle's
    /// is recorded as copied ahead of this submission, becomes the handle's
    /// entry if it waited behind it (`crate::texevents::handle_shows`:
    /// exchanged while no drain had sent it), and the slots
    /// showing the handle are made again ([`crate::texevents::hold`] keeps
    /// each on its old texture until the new one's copies run before every
    /// list that can read it).
    fn mips_send(&self, number: u64) {
        use crate::mips::Op;
        use crate::texevents::Hosted;
        // The kept textures' look at the card's memory, once a submission.
        crate::mips::submission();
        let ops = crate::mips::take();
        if ops.is_empty() {
            return;
        }
        let _zone = larp_tracy::zone!("mips: the handles' copies");
        struct Seen {
            hosted: std::sync::Arc<Hosted>,
            texture: ID3D12Resource,
            state: D3D12_RESOURCE_STATES,
        }
        // (A texture the host had no memory for has no copy and no state.)
        fn find(
            seen: &mut Vec<Seen>,
            seen_index: &mut FastMap<usize, usize>,
            hosted: &std::sync::Arc<Hosted>,
        ) -> Option<usize> {
            let key = std::sync::Arc::as_ptr(hosted) as usize;
            if let Some(&i) = seen_index.get(&key) {
                return Some(i);
            }
            let texture = hosted.texture(crate::texevents::Maker::Drain)?.clone();
            let state = if hosted.ready() { hosted.rest() } else { D3D12_RESOURCE_STATE_COPY_DEST };
            let i = seen.len();
            seen.push(Seen { hosted: hosted.clone(), texture, state });
            seen_index.insert(key, i);
            Some(i)
        }
        fn move_to(seen: &mut [Seen], i: usize, state: D3D12_RESOURCE_STATES, barriers: &mut Vec<D3D12_RESOURCE_BARRIER>) {
            if seen[i].state != state {
                barriers.push(transition(&seen[i].texture, seen[i].state, state));
                seen[i].state = state;
            }
        }
        // Same guard as `texture_drain`: skip the graphics->compute wait only
        // when no op touches a texture that may already be read on compute (note:
        // `Op::Shows` also enters `seen` and can emit a barrier, so check it too).
        if Self::mips_ops_need_compute_wait(&ops) {
            self.graphics_send(crate::queues::SEND_MIP_HANDLES, |_| false);
        } else {
            self.sends_made.store(true, Ordering::Relaxed);
        }
        let Some((lease, list)) = self.small_list() else {
            fail(format_args!("no host list for the mip handles' copies"));
        };
        crate::cardzones::layer(&list, true, "layer: mip handles' copies");
        let mut seen: Vec<Seen> = Vec::new();
        let mut seen_index: FastMap<usize, usize> = FastMap::default();
        let mut shows = Vec::new();
        let mut buffers = Vec::new();
        // Resolve every op's texture slot once in O(1) via `seen_index`, then
        // partition independent ops into contiguous waves so each wave issues
        // one batched `ResourceBarrier` before all copies in that wave
        // (`larpcity/larp#4404`, GPL-3.0-or-later).
        let mut resolved: Vec<(Option<usize>, Option<usize>)> = Vec::with_capacity(ops.len());
        for op in &ops {
            match op {
                Op::Upload { into, buffer, .. } => {
                    buffers.push(buffer.clone());
                    resolved.push((None, find(&mut seen, &mut seen_index, into)));
                }
                Op::Copy { from, into, .. } => {
                    let pair = match (find(&mut seen, &mut seen_index, from), find(&mut seen, &mut seen_index, into)) {
                        (Some(f), Some(i)) => (Some(f), Some(i)),
                        _ => (None, None),
                    };
                    resolved.push(pair);
                }
                Op::Shows { handle, hosted } => {
                    let _ = find(&mut seen, &mut seen_index, hosted);
                    shows.push((*handle, hosted.clone()));
                    resolved.push((None, None));
                }
            }
        }
        let waves = mips_waves(&resolved);
        // SAFETY: the list's last submission finished; live textures and
        // upload buffers (retired below, held until then), footprints and
        // subresources inside them.
        let sent = unsafe {
            (|| -> windows::core::Result<()> {
                let mut barriers = Vec::new();
                for wave in waves {
                    for idx in wave.clone() {
                        match (&ops[idx], resolved[idx]) {
                            (Op::Upload { .. }, (_, Some(i))) => {
                                move_to(&mut seen, i, D3D12_RESOURCE_STATE_COPY_DEST, &mut barriers);
                            }
                            (Op::Copy { .. }, (Some(f), Some(i))) => {
                                move_to(&mut seen, f, D3D12_RESOURCE_STATE_COPY_SOURCE, &mut barriers);
                                move_to(&mut seen, i, D3D12_RESOURCE_STATE_COPY_DEST, &mut barriers);
                            }
                            _ => {}
                        }
                    }
                    if !barriers.is_empty() {
                        crate::barriers::resource_barrier(&list, &std::mem::take(&mut barriers));
                    }
                    for idx in wave {
                        match (&ops[idx], resolved[idx]) {
                            (Op::Upload { buffer, copies, .. }, (_, Some(i))) => {
                                for &(subresource, footprint) in copies {
                                    let to = D3D12_TEXTURE_COPY_LOCATION {
                                        pResource: std::mem::transmute_copy(&seen[i].texture),
                                        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                                        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: subresource },
                                    };
                                    let from = D3D12_TEXTURE_COPY_LOCATION {
                                        pResource: std::mem::transmute_copy(buffer),
                                        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                                        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: footprint },
                                    };
                                    list.CopyTextureRegion(&to, 0, 0, 0, &from, None);
                                }
                            }
                            (Op::Copy { subresources, .. }, (Some(f), Some(i))) => {
                                for &(source, destination) in subresources {
                                    let to = D3D12_TEXTURE_COPY_LOCATION {
                                        pResource: std::mem::transmute_copy(&seen[i].texture),
                                        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                                        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: destination },
                                    };
                                    let from = D3D12_TEXTURE_COPY_LOCATION {
                                        pResource: std::mem::transmute_copy(&seen[f].texture),
                                        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                                        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: source },
                                    };
                                    list.CopyTextureRegion(&to, 0, 0, 0, &from, None);
                                }
                            }
                            _ => {}
                        }
                    }
                }
                for i in 0..seen.len() {
                    let rest = seen[i].hosted.rest();
                    move_to(&mut seen, i, rest, &mut barriers);
                }
                if !barriers.is_empty() {
                    crate::barriers::resource_barrier(&list, &barriers);
                }
                crate::cardzones::layer_close(&list);
                crate::submitzones::host(|| -> windows::core::Result<()> {
                    list.Close()?;
                    self.queues[crate::queues::GRAPHICS].ExecuteCommandLists(&[Some(list.cast()?)]);
                    Ok(())
                })?;
                Ok(())
            })()
        };
        if let Err(e) = sent {
            fail(format_args!("the mip handles' copies could not be sent ({e})"));
        }
        for s in &seen {
            s.hosted.drained();
        }
        for (_, hosted) in &shows {
            hosted.set_sent(number);
        }
        // Batch registry and mips state transitions under one lock each per
        // submission (`larpcity/larp#5698` / `freaky-larp 935b18d`, GPL-3.0-or-later).
        crate::texevents::handles_sent(&shows);
        crate::mips::sent_batch(&shows);
        keep_small(number, (lease, list), Vec::new());
        self.card_sent(crate::queues::GRAPHICS);
        // Until this submission has finished (it is counted started).
        for buffer in buffers {
            retire(buffer);
        }
        drop(seen);
        drop(ops);
        let slots = crate::texevents::slots_showing_batch(&shows);
        crate::mips::remade(slots.len() as u64);
        for slot in slots {
            crate::descriptor::remake(slot, crate::descriptor::host::By::Drain);
        }
    }

    /// Runs GPU metadata initialization for any newly placed render targets
    /// queued by `resource::try_create_placed_rt`, ahead of any submission
    /// uploads or title lists on either queue. Must only be called while
    /// `self.submitted` is held.
    ///
    /// Returns the drained batch sequence number; the caller (`Host::submit`)
    /// defers `PENDING_PLACED_RT_INITS.mark_submitted(seq)` until after all
    /// associated object uploads and submission lists have also executed on
    /// `GRAPHICS`, so a concurrent `Host::present` / `run_own` cannot overtake
    /// either initialization or an upload into a newly initialized target.
    fn init_placed_rts(&self, number: u64) -> Option<u64> {
        if !PENDING_PLACED_RT_INITS.has_unsubmitted() {
            return None;
        }
        let (pending, batch_seq) = PENDING_PLACED_RT_INITS.take()?;
        let Some((lease, list)) = self.small_list() else {
            fail(format_args!("no host list to initialize newly placed render targets"));
        };
        crate::cardzones::layer(&list, true, "layer: initialize placed render targets");
        let mut to_rt = Vec::with_capacity(pending.len());
        let mut to_target = Vec::with_capacity(pending.len());
        for (tex, target_layout) in &pending {
            let [pre, post] = crate::barriers::placed_rt_init_barriers(tex, *target_layout);
            to_rt.push(pre);
            to_target.push(post);
        }
        // SAFETY: an open direct command list of ours; every queued texture is
        // live now and retired below past submission `number`.
        let sent = unsafe {
            (|| -> windows::core::Result<()> {
                crate::barriers::record_textures(&list, &to_rt);
                for (tex, _) in &pending {
                    list.DiscardResource(tex, None);
                }
                crate::barriers::record_textures(&list, &to_target);
                crate::cardzones::layer_close(&list);
                crate::submitzones::host(|| -> windows::core::Result<()> {
                    list.Close()?;
                    self.queues[crate::queues::GRAPHICS].ExecuteCommandLists(&[Some(list.cast()?)]);
                    Ok(())
                })?;
                Ok(())
            })()
        };
        if let Err(e) = sent {
            fail(format_args!("newly placed render targets could not be initialized ({e})"));
        }
        self.card_sent(crate::queues::GRAPHICS);
        self.sends_made.store(true, Ordering::Relaxed);
        keep_small(number, (lease, list), Vec::new());
        for (tex, _) in pending {
            retire(tex);
        }
        Some(batch_seq)
    }

    /// Send ready texture events ahead of the lists and return `(blocked, seq)`,
    /// where `blocked` is the number of uploads blocked by split barriers at
    /// the start of this submission and `seq` is any placed-RT init batch
    /// drained ahead of them.
    fn object_send(&self, number: u64) -> (usize, Option<u64>) {
        let _zone = larp_tracy::zone!("object_send");
        let track_in_flight = crate::resource::placed_rt_enabled();
        let (uploads, blocked) = crate::texevents::take_objects(number, None, track_in_flight);
        // Drain newly placed RT initializations after capturing the upload
        // batch and before executing it so concurrent threads cannot slip an
        // upload ahead of initialization or have uploaded contents discarded.
        // Leave `mark_submitted` to `Host::submit` after uploads and lists are
        // queued so `Host::present` / `run_own` cannot overtake the uploads.
        let init_seq = self.init_placed_rts(number);
        if !uploads.is_empty() {
            self.graphics_send(crate::queues::SEND_OBJECT_TEXTURES, |t| {
                uploads.iter().any(|u| t.textures.contains_key(&(std::sync::Arc::as_ptr(&u.host) as usize)))
            });
            let list = self.object_list(number, uploads, true);
            // SAFETY: a closed direct list held until this submission finishes.
            crate::submitzones::host(|| unsafe {
                self.queues[crate::queues::GRAPHICS].ExecuteCommandLists(&[Some(list)]);
            });
            self.card_sent(crate::queues::GRAPHICS);
        }
        (blocked, init_seq)
    }

    /// Record the copies in event order using the layouts at this point
    /// in the submission. Only the initial drain runs in its own queue call.
    fn object_list(&self, number: u64, uploads: Vec<crate::texevents::ObjectUpload>, ahead: bool) -> ID3D12CommandList {
        // Each texture is taken once to the copy layout and once out of it.
        let mut seen = std::collections::BTreeSet::new();
        let mut to_copy = Vec::new();
        let mut back = Vec::new();
        for u in &uploads {
            if !seen.insert(std::sync::Arc::as_ptr(&u.host) as usize) {
                continue;
            }
            let (there, from) = crate::barriers::bracket(&u.host, crate::barriers::ACCESS_COPY_DEST);
            to_copy.extend(there);
            back.extend(from);
        }
        let Some((lease, list)) = self.small_list() else {
            fail(format_args!("no host list for the texture events' uploads into texture objects"));
        };
        crate::cardzones::layer(&list, ahead, "layer: uploads into texture objects");
        // An inline copy can share an ExecuteCommandLists call with both
        // neighbours. Order even layouts that already allow COPY_DEST and
        // therefore get no texture barrier from bracket().
        if !ahead {
            crate::barriers::copy_before_on(&list);
        }
        // SAFETY: the list's last submission finished. Both the textures
        // and the buffers containing the footprints are retired below.
        let recorded = unsafe {
            (|| -> windows::core::Result<ID3D12CommandList> {
                crate::barriers::record_textures(&list, &to_copy);
                for u in &uploads {
                    if !seen.remove(&(std::sync::Arc::as_ptr(&u.host) as usize)) {
                        crate::barriers::copy_waw_on(&list);
                    }
                    for &(subresource, footprint) in &u.copies {
                        let to = D3D12_TEXTURE_COPY_LOCATION {
                            pResource: std::mem::transmute_copy(&u.host.texture),
                            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: subresource },
                        };
                        let from = D3D12_TEXTURE_COPY_LOCATION {
                            pResource: std::mem::transmute_copy(&u.buffer),
                            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: footprint },
                        };
                        list.CopyTextureRegion(&to, 0, 0, 0, &from, None);
                    }
                }
                crate::barriers::record_textures(&list, &back);
                if !ahead {
                    crate::barriers::copy_after_on(&list);
                }
                crate::cardzones::layer_close(&list);
                crate::submitzones::host(|| list.Close())?;
                list.cast()
            })()
        };
        let recorded = recorded.unwrap_or_else(|e| fail(format_args!("could not record texture object uploads ({e})")));
        keep_small(number, (lease, list), Vec::new());
        // Until this submission has finished (it is counted started).
        for u in uploads {
            retire(u.buffer);
            retire(u.host);
        }
        recorded
    }

    /// Lists of ours just went to host queue `queue`: the clock's signal
    /// goes behind them, and that queue's idle stretch, if one was under
    /// way, ends here, with the card's if the other queue was idle too
    /// ([`CARD_CLOCK_US`]).
    fn card_sent(&self, queue: usize) {
        if !card_clock_active() {
            CARD_CLOCK_WAS_ON.store(false, Ordering::Relaxed);
            return;
        }
        let Some(clock) = self.card_clock() else {
            return;
        };
        let resumed = !CARD_CLOCK_WAS_ON.swap(true, Ordering::Relaxed);
        CARD_CLOCK_SAMPLES.fetch_add(1, Ordering::Relaxed);
        let _host = crate::submitzones::within(crate::submitzones::Kind::Host);
        let mut state = clock.state.lock().unwrap_or_else(|e| e.into_inner());
        if resumed {
            state.none = None;
        }
        state.sent[queue] += 1;
        // SAFETY: our queue and the clock's fence.
        let _ = unsafe { self.queues[queue].Signal(&clock.fences[queue], state.sent[queue]) };
        if state.idle[queue].take().is_some() {
            if let Some((since, worked_then)) = state.none.take() {
                CARD_CLOCK_US[0].fetch_add(since.elapsed().as_micros() as u64, Ordering::Relaxed);
                CARD_CLOCK_US[1].fetch_add(worked().saturating_sub(worked_then), Ordering::Relaxed);
            }
            clock_both(&mut state);
        }
        drop(state);
        clock.sent[queue].notify_one();
    }

    /// Whether the host has what copies in the card's memory need (three
    /// lists and the compare); made at the first ask. A copy goes to the
    /// card's memory only if it has.
    pub(crate) fn card_ready(&self) -> bool {
        static READY: OnceLock<bool> = OnceLock::new();
        *READY.get_or_init(|| match self.make_card_work() {
            Ok(work) => {
                *CARD_WORK.lock().unwrap_or_else(|e| e.into_inner()) = Some(work);
                true
            }
            Err(e) => {
                tracing::warn!(error = %e, "copies in the card's memory: off; the compare pass could not be made");
                false
            }
        })
    }

    fn make_card_work(&self) -> windows::core::Result<CardWork> {
        use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
        use windows::Win32::Graphics::Direct3D::ID3DBlob;
        let mut code: Option<ID3DBlob> = None;
        let mut errors: Option<ID3DBlob> = None;
        let source = CARD_COMPARE_WIDE;
        // SAFETY: the source and names live through the call; the out
        // pointer is ours.
        let compiled = unsafe {
            D3DCompile(
                source.as_ptr().cast(),
                source.len(),
                windows::core::s!("card compare"),
                None,
                None,
                windows::core::s!("main"),
                windows::core::s!("cs_5_1"),
                0,
                0,
                &mut code,
                Some(&mut errors),
            )
        };
        if let Err(e) = compiled {
            if let Some(errors) = errors {
                let text = unsafe {
                    std::slice::from_raw_parts(
                        errors.GetBufferPointer().cast::<u8>(),
                        errors.GetBufferSize(),
                    )
                };
                tracing::warn!("card compare: its shader did not compile: {}", String::from_utf8_lossy(text));
            }
            return Err(e);
        }
        let code = code.ok_or_else(windows::core::Error::empty)?;
        let list = || self.own_pair().ok_or_else(windows::core::Error::empty);
        // A megabyte of results: 262,144 pieces, 16 GB of declared ranges
        // in one submission.
        const RESULTS: u64 = 1 << 20;
        let (differs, data) = self.shared_buffer(Pool::ReadBack, RESULTS).ok_or_else(windows::core::Error::empty)?;
        name(&differs, || "card compare results".into());
        let root = card_compare_root_signature(&self.device)?;
        // SAFETY: the blob's own bytes.
        unsafe {
            let bytes = std::slice::from_raw_parts(code.GetBufferPointer().cast::<u8>(), code.GetBufferSize());
            let pso: ID3D12PipelineState = self.device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                CS: D3D12_SHADER_BYTECODE {
                    pShaderBytecode: bytes.as_ptr().cast(),
                    BytecodeLength: bytes.len(),
                },
                ..Default::default()
            })?;
            Ok(CardWork {
                sync: vec![list()?],
                check: vec![list()?],
                fetch: list()?,
                root,
                pso,
                differs: (differs, data as usize, RESULTS),
                fetched: None,
                taken: 0,
                out: 0,
                inflight: if inflight_fetch() { self.make_card_inflight(RESULTS) } else { None },
            })
        }
    }

    /// [`CardInflight`] for `results` bytes of the compare's results; `None`
    /// (and the old fetch) if the shader or the memory cannot be had.
    fn make_card_inflight(&self, results: u64) -> Option<CardInflight> {
        use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
        use windows::Win32::Graphics::Direct3D::ID3DBlob;
        let made = (|| -> windows::core::Result<CardInflight> {
            let mut code: Option<ID3DBlob> = None;
            let mut errors: Option<ID3DBlob> = None;
            // SAFETY: the source and names live through the call; the out
            // pointer is ours.
            let compiled = unsafe {
                D3DCompile(
                    CARD_FETCH.as_ptr().cast(),
                    CARD_FETCH.len(),
                    windows::core::s!("card fetch in flight"),
                    None,
                    None,
                    windows::core::s!("main"),
                    windows::core::s!("cs_5_1"),
                    0,
                    0,
                    &mut code,
                    Some(&mut errors),
                )
            };
            if let Err(e) = compiled {
                if let Some(errors) = errors {
                    let text = unsafe {
                        std::slice::from_raw_parts(
                            errors.GetBufferPointer().cast::<u8>(),
                            errors.GetBufferSize(),
                        )
                    };
                    tracing::warn!("card fetch in flight: its shader did not compile: {}", String::from_utf8_lossy(text));
                }
                return Err(e);
            }
            let code = code.ok_or_else(windows::core::Error::empty)?;
            let slots = inflight_slots(INFLIGHT_FETCH_BYTES);
            let (table, table_data) =
                self.shared_buffer(Pool::ReadBack, results).ok_or_else(windows::core::Error::empty)?;
            name(&table, || "card fetch in flight: tickets".into());
            // Device-local (`DEFAULT`) VRAM buffer for `InterlockedAdd`.
            // Explicitly zeroed on the GPU before first use via `counter_zero`
            // (`vkd3d-proton`'s buddy sub-allocator does not zero recycled
            // `DEFAULT` VRAM blocks).
            let counter = self.uav_buffer(Pool::ReadBack, 256).ok_or_else(windows::core::Error::empty)?;
            name(&counter, || "card fetch in flight: counter".into());
            let (counter_zero, counter_zero_data) =
                self.upload_buffer(Pool::ReadBack, 256).ok_or_else(windows::core::Error::empty)?;
            name(&counter_zero, || "card fetch in flight: counter zero".into());
            // SAFETY: mapped 256-byte upload buffer; zero dword 0 before first GPU copy.
            unsafe {
                std::ptr::write_volatile(counter_zero_data.cast::<u32>(), 0);
            }
            let fetched_bytes = u64::from(slots) * INFLIGHT_SLOT;
            let (fetched, fetched_data) =
                self.shared_buffer(Pool::ReadBack, fetched_bytes).ok_or_else(windows::core::Error::empty)?;
            name(&fetched, || "card fetch in flight: pieces".into());
            let root = card_fetch_root_signature(&self.device)?;
            // SAFETY: the blob's own bytes.
            unsafe {
                let bytes = std::slice::from_raw_parts(code.GetBufferPointer().cast::<u8>(), code.GetBufferSize());
                let pso: ID3D12PipelineState = self.device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::transmute_copy(&root),
                    CS: D3D12_SHADER_BYTECODE {
                        pShaderBytecode: bytes.as_ptr().cast(),
                        BytecodeLength: bytes.len(),
                    },
                    ..Default::default()
                })?;
                Ok(CardInflight {
                    root,
                    pso,
                    table: (table, table_data as usize, results),
                    counter,
                    counter_zero,
                    counter_zeroed: false,
                    fetched: (fetched, fetched_data as usize, slots),
                    landed: 0,
                    brought: Vec::new(),
                })
            }
        })();
        match made {
            Ok(inflight) => {
                tracing::debug!(
                    slots = inflight.fetched.2,
                    "card copies' pieces: flagged ones are fetched inside their flights"
                );
                Some(inflight)
            }
            Err(e) => {
                tracing::warn!(error = %e, "card copies' pieces: no fetch inside flights; they are fetched after their flight lands");
                None
            }
        }
    }

    /// Before a submission's lists run, for copies in the card's memory
    /// ([`crate::shadow::cards`]): what changed on their CPU side since
    /// the last submission goes to their card side (a list of ours, run
    /// now; the submission's lists follow it on the queue), and the ranges
    /// this submission's shaders may write get a compare to run after its
    /// lists. `None` if there is nothing to do.
    ///
    /// `flown`: the submission is sent ahead with [`late`]. Its compare
    /// then stores the hashes it makes (see [`flagged_pieces`] and
    /// `crate::shadow`'s notes on the relay).
    fn card_before(&self, runs: &[&HostList], flown: bool) -> Option<CardPlan> {
        let _zone = larp_tracy::zone!("card_before: copies in the card's memory up");
        use std::sync::Arc;
        // The ranges this submission's shaders may write, per copy.
        let mut declared: Vec<(Arc<crate::shadow::Shadow>, Vec<(usize, usize)>)> = Vec::new();
        for list in runs {
            for step in &list.deferred().copies {
                if let Step::GpuWrite(shadow, address, len) = step
                    && shadow.carded()
                {
                    let range = (*address, *address + *len);
                    match declared.iter_mut().find(|(s, _)| Arc::ptr_eq(s, shadow)) {
                        Some((_, ranges)) => {
                            if !ranges.contains(&range) {
                                ranges.push(range);
                            }
                        }
                        None => declared.push((shadow.clone(), vec![range])),
                    }
                }
            }
            // What the list's card copies write ([`copy_late`]).
            for (shadow, address, len) in list.card_declared.lock().unwrap_or_else(|e| e.into_inner()).iter() {
                if !shadow.carded() {
                    continue;
                }
                let range = (*address, *address + *len);
                match declared.iter_mut().find(|(s, _)| Arc::ptr_eq(s, shadow)) {
                    Some((_, ranges)) => {
                        if !ranges.contains(&range) {
                            ranges.push(range);
                        }
                    }
                    None => declared.push((shadow.clone(), vec![range])),
                }
            }
        }
        // Fast path: when this submission declares no card writes, has no queued
        // card-to-card copies, and no card-backed shadow has unconsumed CPU writes,
        // skip the compute-flight `FastSet` scan, `QUEUE_ORDER`, and `CARDED` locks
        // (`freaky-larp 0bd090f`, GPL-3.0-or-later).
        if declared.is_empty()
            && !crate::shadow::has_card_dirty()
            && CARD_COPIES.with(|c| c.borrow().is_empty())
        {
            return None;
        }
        // The compute flights in the air the sends below go behind
        // ([`Host::graphics_send`]): the newest, and the host copies they
        // name (`None`: one of them is not known). Taken before the order of
        // the queue is held, which the line's lock must not be taken under.
        let air = self
            .flights(crate::queues::COMPUTE, 0, |flights, waited| {
                let live: Vec<_> = flights.iter().filter(|f| f.0 > waited).collect();
                let latest = live.last()?.0;
                let mut named: Option<FastSet<usize>> = Some(FastSet::default());
                for (_, t) in &live {
                    match (t, named.as_mut()) {
                        (Some(t), Some(n)) => n.extend(
                            t.held.iter().chain(t.reads.keys()).chain(t.writes.keys()).chain(t.steps.keys()).chain(t.card.iter()).copied(),
                        ),
                        _ => named = None,
                    }
                }
                Some((latest, named))
            })
            .flatten();
        // With the relay: the order of the queue is held from here until
        // what is taken is on the queue, and the taking is numbered.
        let mut order = late().then(|| QUEUE_ORDER.lock().unwrap_or_else(|e| e.into_inner()));
        let sent_as = match order.as_mut() {
            Some(order) => {
                **order += 1;
                **order
            }
            None => 0,
        };
        let mut dirty = crate::shadow::card_dirty(sent_as);
        // The submission's copies between host copies ([`copy_late`],
        // [`refresh_late`]).
        let copies = CARD_COPIES.with(|c| std::mem::take(&mut *c.borrow_mut()));
        if declared.is_empty() && dirty.is_empty() && copies.is_empty() {
            return None;
        }
        let mut work = CARD_WORK.lock().unwrap_or_else(|e| e.into_inner());
        let work = work.as_mut()?;
        // A copy whose shader writes are declared for the first time gets
        // its bytes from before, whole.
        let mut whole: Vec<Arc<crate::shadow::Shadow>> = Vec::new();
        for (shadow, _) in &declared {
            if shadow.card_make_before(|size| {
                let before = self.uav_buffer(Pool::Copies, crate::shadow::card_hash_bytes(size))?;
                name(&before, || "title buffer on the card, hashes of its pieces".into());
                Some(before)
            }) {
                whole.push(shadow.clone());
                if !dirty.iter().any(|(s, _)| Arc::ptr_eq(s, shadow)) {
                    dirty.push((shadow.clone(), Vec::new()));
                }
            }
        }
        // The sends below behind the compute flights in the air, and
        // marked for the compute queue's lists ([`Host::sends_signal`]).
        if !dirty.is_empty() || !copies.is_empty() {
            self.sends_made.store(true, Ordering::Relaxed);
        }
        if let Some((latest, named)) = &air
            && (!dirty.is_empty() || !copies.is_empty())
        {
            let key = |s: &Arc<crate::shadow::Shadow>| Arc::as_ptr(s) as usize;
            let touches = named.as_ref().is_none_or(|n| {
                dirty.iter().map(|(s, _)| key(s)).any(|k| n.contains(&k))
                    || copies.iter().any(|c| n.contains(&key(&c.src)) || n.contains(&key(&c.dst)))
            });
            let why = if touches { crate::queues::WHY_SEND } else { crate::queues::WHY_UNTOLD };
            if self.order(crate::queues::GRAPHICS, *latest, why) && !touches {
                crate::queues::untold_send(crate::queues::SEND_COPIES);
            }
        }
        // A copy between host copies may write or read a buffer the copy
        // queue was sent bytes for (a taken buffer's copy, a buffer
        // object's): the graphics queue, which runs them, goes behind
        // those first, as the submission's lists do.
        if !copies.is_empty() {
            self.behind_copies(crate::queues::GRAPHICS);
        }
        let mut used: Vec<(bool, Prelude)> = Vec::new();
        if !dirty.is_empty() {
            let Some(sync) = work.sync.pop().or_else(|| self.own_pair()) else {
                fail(format_args!("no host list to bring host copies in the card's memory up to date"));
            };
            let (allocator, list) = &sync;
            // SAFETY: the list's last run finished (it ran ahead of a
            // submission that was waited for, and came back after that);
            // live buffers, and the ranges lie in them.
            let recorded = unsafe {
                (|| -> windows::core::Result<()> {
                    crate::submitzones::host(|| -> windows::core::Result<()> {
                        allocator.Reset()?;
                        list.Reset(allocator, None)
                    })?;
                    crate::cardzones::layer(list, true, "layer: card copies brought up to date");
                    let copies = |shadow: &crate::shadow::Shadow, staging: &ID3D12Resource, ranges: &[(usize, usize)]| {
                        for &(a, b) in ranges {
                            list.CopyBufferRegion(&shadow.buffer, a as u64, staging, a as u64, (b - a) as u64);
                            crate::shadow::CARD_STATS[0].fetch_add((b - a) as u64, Ordering::Relaxed);
                        }
                        crate::shadow::CARD_STATS[1].fetch_add(ranges.len() as u64, Ordering::Relaxed);
                    };
                    // All copies first, then one barrier, then all passes.
                    let mut barriers = Vec::new();
                    for (shadow, ranges) in &dirty {
                        let Some((staging, before, _)) = shadow.card_sides() else {
                            continue;
                        };
                        copies(shadow, staging, ranges);
                        if before.is_some() && !ranges.is_empty() {
                            barriers.push(transition(
                                &shadow.buffer,
                                D3D12_RESOURCE_STATE_COPY_DEST,
                                D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                            ));
                        }
                    }
                    if !barriers.is_empty() {
                        crate::barriers::resource_barrier(list, &barriers);
                    }
                    let mut hash_bound = false;
                    for (shadow, ranges) in &dirty {
                        let Some((_, before, size)) = shadow.card_sides() else {
                            continue;
                        };
                        let Some(before) = before else {
                            continue;
                        };
                        // No twin (it cost the card the copy's size again,
                        // 399 MB in one run): `before` holds a 128-bit hash
                        // of each 64 KiB piece. The pieces just sent up are
                        // hashed again, all of them the first time; the
                        // compare after the lists hashes the declared
                        // pieces and flags those whose hash is another.
                        if !hash_bound {
                            list.SetComputeRootSignature(&work.root);
                            list.SetPipelineState(&work.pso);
                            hash_bound = true;
                        }
                        list.SetComputeRootShaderResourceView(1, shadow.buffer.GetGPUVirtualAddress());
                        list.SetComputeRootUnorderedAccessView(2, before.GetGPUVirtualAddress());
                        list.SetComputeRootUnorderedAccessView(3, work.differs.0.GetGPUVirtualAddress());
                        let runs: Vec<crate::shadow::CardSpan> = if whole.iter().any(|s| Arc::ptr_eq(s, shadow)) {
                            vec![shadow.card_run(0, usize::MAX)]
                        } else {
                            ranges.iter().map(|&(a, b)| shadow.card_run(a, b)).collect()
                        };
                        CARD_PASSES[0].fetch_add(runs.len() as u64, Ordering::Relaxed);
                        CARD_PASSES[1].fetch_add(runs.iter().map(|r| u64::from(r.pieces)).sum::<u64>(), Ordering::Relaxed);
                        for run in runs {
                            let constants = [run.first, run.skew, size as u32, run.pieces, 0, 0];
                            list.SetComputeRoot32BitConstants(0, 6, constants.as_ptr().cast(), 0);
                            list.Dispatch(run.pieces, 1, 1);
                        }
                    }
                    crate::cardzones::layer_close(list);
                    crate::submitzones::host(|| -> windows::core::Result<()> {
                        list.Close()?;
                        self.queues[crate::queues::GRAPHICS].ExecuteCommandLists(&[Some(list.cast()?)]);
                        Ok(())
                    })?;
                    Ok(())
                })()
            };
            if let Err(e) = recorded {
                fail(format_args!("host copies in the card's memory could not be brought up to date ({e})"));
            }
            self.card_sent(crate::queues::GRAPHICS);
            used.push((false, sync));
        }
        // Behind the send-up, in a list of their own (every buffer starts
        // it in the common state and is in one state there: a copy's
        // source, or its destination): the copies between host copies,
        // behind the flights' shader writes (the graphics queue's by its
        // order, the compute queue's by the wait above), ahead of the
        // submission's lists.
        if !copies.is_empty() {
            let Some(sync) = work.sync.pop().or_else(|| self.own_pair()) else {
                fail(format_args!("no host list for copies between host copies on the card"));
            };
            let (allocator, list) = &sync;
            // SAFETY: as for the send-up's list; the ranges lie in the
            // buffers (checked when they were planned).
            let recorded = unsafe {
                (|| -> windows::core::Result<()> {
                    crate::submitzones::host(|| -> windows::core::Result<()> {
                        allocator.Reset()?;
                        list.Reset(allocator, None)
                    })?;
                    crate::cardzones::layer(list, true, "layer: copies between card copies");
                    for c in &copies {
                        list.CopyBufferRegion(&c.dst.buffer, c.to, &c.src.buffer, c.from, c.len);
                    }
                    crate::cardzones::layer_close(list);
                    crate::submitzones::host(|| -> windows::core::Result<()> {
                        list.Close()?;
                        self.queues[crate::queues::GRAPHICS].ExecuteCommandLists(&[Some(list.cast()?)]);
                        Ok(())
                    })?;
                    Ok(())
                })()
            };
            if let Err(e) = recorded {
                fail(format_args!("copies between host copies on the card could not be sent ({e})"));
            }
            self.card_sent(crate::queues::GRAPHICS);
            used.push((false, sync));
        }
        // The copies' buffers live until the flight lands.
        let held: Vec<Arc<crate::shadow::Shadow>> = copies.into_iter().flat_map(|c| [c.src, c.dst]).collect();
        drop(order);
        let mut plan = CardPlan {
            ranges: Vec::new(),
            check: None,
            _synced: dirty.into_iter().map(|(shadow, _)| shadow).chain(held).collect(),
            lists: used,
            sent_as,
            inflight: false,
            inflight_landed: 0,
        };
        // Each byte once, as the copy-back joins the declared ranges. The
        // results go behind those of plans still in the air.
        let mut at = work.taken;
        for (shadow, ranges) in &declared {
            let mut sorted = ranges.clone();
            sorted.sort_unstable();
            let mut spans: Vec<(usize, usize)> = Vec::new();
            for (from, to) in sorted {
                match spans.last_mut() {
                    Some(last) if from <= last.1 => last.1 = last.1.max(to),
                    _ => spans.push((from, to)),
                }
            }
            let twin = shadow.card_sides().is_some_and(|(_, before, _)| before.is_some());
            for (from, to) in spans {
                let Some(span) = shadow.card_span(from, to) else {
                    continue;
                };
                let compared = twin && u64::from(at + span.pieces) * 4 <= work.differs.2;
                plan.ranges.push(CardRange {
                    shadow: shadow.clone(),
                    declared: (from, to),
                    span,
                    at,
                    compared,
                });
                if compared {
                    at += span.pieces;
                }
            }
        }
        work.taken = at;
        if plan.ranges.iter().any(|r| r.compared) {
            let Some(check) = work.check.pop().or_else(|| self.own_pair()) else {
                fail(format_args!("no host list for the compare of host copies in the card's memory"));
            };
            let (allocator, list) = &check;
            // SAFETY: the list's last run finished (its submission was
            // waited for, and it came back after that); live buffers; the
            // compare's own root signature.
            let mut zeroed_counter = false;
            let recorded = unsafe {
                (|| -> windows::core::Result<ID3D12CommandList> {
                    allocator.Reset()?;
                    list.Reset(allocator, None)?;
                    crate::cardzones::layer(list, false, "layer: compare of card copies");
                    // What the submission's shaders wrote, first. Keep a broad
                    // legacy NULL UAV barrier here (runs once per compare list)
                    // so vkd3d-proton also flushes any pending ClearUAV work.
                    crate::barriers::resource_barrier(
                        list,
                        &[D3D12_RESOURCE_BARRIER {
                            Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
                            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                                UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                                    pResource: std::mem::ManuallyDrop::new(None),
                                }),
                            },
                        }],
                    );
                    list.SetComputeRootSignature(&work.root);
                    list.SetPipelineState(&work.pso);
                    list.SetComputeRootUnorderedAccessView(3, work.differs.0.GetGPUVirtualAddress());
                    for r in plan.ranges.iter().filter(|r| r.compared) {
                        let Some((_, Some(before), size)) = r.shadow.card_sides() else {
                            continue;
                        };
                        let store = flown;
                        let constants = [r.span.first, r.span.skew, size as u32, r.span.pieces, r.at * 4, if store { 2 } else { 1 }];
                        list.SetComputeRoot32BitConstants(0, 6, constants.as_ptr().cast(), 0);
                        list.SetComputeRootShaderResourceView(1, r.shadow.buffer.GetGPUVirtualAddress());
                        list.SetComputeRootUnorderedAccessView(2, before.GetGPUVirtualAddress());
                        list.Dispatch(r.span.pieces, 1, 1);
                        CARD_PASSES[2].fetch_add(1, Ordering::Relaxed);
                    }
                    // The fetch inside the flight (`inflight_fetch`): behind
                    // every compare of the list, the pieces they flagged go
                    // to slots in the PC's memory.
                    if flown && let Some(inflight) = &work.inflight {
                        if !inflight.counter_zeroed {
                            // Explicitly zero `counter[0]` once on the GPU before
                            // the first `CARD_FETCH` (`counter` starts in COMMON
                            // and implicitly promotes to COPY_DEST; transition it
                            // unconditionally to UNORDERED_ACCESS so D3D12 state
                            // tracking is valid on both list7 and non-list7 paths
                            // and the 4-byte copy is ordered before `CARD_FETCH`).
                            list.CopyBufferRegion(&inflight.counter, 0, &inflight.counter_zero, 0, 4);
                            crate::barriers::resource_barrier(
                                list,
                                &[transition(
                                    &inflight.counter,
                                    D3D12_RESOURCE_STATE_COPY_DEST,
                                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                                )],
                            );
                            zeroed_counter = true;
                        }
                        crate::barriers::global_on(list, CARD_FETCH_BEFORE_BARRIER);
                        list.SetComputeRootSignature(&inflight.root);
                        list.SetPipelineState(&inflight.pso);
                        list.SetComputeRootUnorderedAccessView(2, work.differs.0.GetGPUVirtualAddress());
                        list.SetComputeRootUnorderedAccessView(3, inflight.table.0.GetGPUVirtualAddress());
                        list.SetComputeRootUnorderedAccessView(4, inflight.fetched.0.GetGPUVirtualAddress());
                        list.SetComputeRootUnorderedAccessView(5, inflight.counter.GetGPUVirtualAddress());
                        let mut every = true;
                        for r in plan.ranges.iter().filter(|r| r.compared) {
                            let Some((_, Some(_), size)) = r.shadow.card_sides() else {
                                every = false;
                                continue;
                            };
                            let groups = r.span.pieces.clamp(1, 65535);
                            let constants =
                                [r.span.first, r.span.skew, size as u32, r.span.pieces, r.at * 4, inflight.landed, inflight.fetched.2, groups];
                            list.SetComputeRoot32BitConstants(0, 8, constants.as_ptr().cast(), 0);
                            list.SetComputeRootShaderResourceView(1, r.shadow.buffer.GetGPUVirtualAddress());
                            list.Dispatch(groups, 1, 1);
                        }
                        plan.inflight = every;
                        plan.inflight_landed = inflight.landed;
                    }
                    crate::cardzones::layer_close(list);
                    list.Close()?;
                    list.cast()
                })()
            };
            match recorded {
                Ok(list) => {
                    if zeroed_counter && let Some(inflight) = &mut work.inflight {
                        inflight.counter_zeroed = true;
                    }
                    plan.check = Some(list);
                }
                Err(e) => fail(format_args!("the compare of host copies in the card's memory could not be recorded ({e})")),
            }
            plan.lists.push((true, check));
        }
        work.out += 1;
        Some(plan)
    }

    /// With [`late`]: whether the compare's result area is half taken by
    /// plans in the air. It starts from the beginning only when no plan is
    /// out, so the caller lets the flights land first.
    fn card_results_low(&self) -> bool {
        CARD_WORK
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|work| u64::from(work.taken) * 8 > work.differs.2)
    }

    /// The plan's submission has run and its results were read
    /// ([`Host::card_back`]): its lists are free for the next plan. Called
    /// when nothing of ours is on the card, so the compare's results start
    /// from the beginning again.
    fn card_done(&self, plan: CardPlan) {
        let mut work = CARD_WORK.lock().unwrap_or_else(|e| e.into_inner());
        let Some(work) = work.as_mut() else {
            return;
        };
        const KEEP_CARD_LISTS: usize = 16;
        for (check, list) in plan.lists {
            let pool = if check { &mut work.check } else { &mut work.sync };
            if pool.len() < KEEP_CARD_LISTS {
                pool.push(list);
            }
        }
        work.out = work.out.saturating_sub(1);
        // With the relay other plans may be on the card, their results
        // not read yet: the area starts again only when none is out.
        if !late() || work.out == 0 {
            work.taken = 0;
        }
    }

    /// The relay's own list, fence, event for [`Host::relay_card_back`].
    fn make_relay_fetch(&self) -> Option<RelayFetch> {
        let list = self.own_pair()?;
        // SAFETY: plain objects of our own.
        unsafe {
            let fence: ID3D12Fence = self.device.CreateFence(0, D3D12_FENCE_FLAG_NONE).ok()?;
            let event = CreateEventW(None, false, false, None).ok()?;
            Some(RelayFetch {
                list,
                fence,
                event,
                sent: 0,
                buffer: None,
            })
        }
    }

    /// Copies subresources of `texture` (in a state a copy reads, with no
    /// move) into a read-back buffer at their footprints (`parts`, offsets
    /// from the buffer's start; `total` its bytes), on the graphics queue
    /// behind everything sent to it so far, with a list, a fence and an
    /// event of the layer's own (one such read at a time), and waits for it:
    /// the buffer's bytes. The layer's fences and submission numbers are
    /// not touched; the card's clock hears of the list as of any of ours.
    /// For `crate::mips::level_image`, on the thread that asks.
    pub(crate) fn read_now(
        &self,
        texture: &ID3D12Resource,
        parts: &[(u32, D3D12_PLACED_SUBRESOURCE_FOOTPRINT)],
        total: u64,
    ) -> Option<Vec<u8>> {
        struct Own {
            list: Prelude,
            fence: ID3D12Fence,
            event: HANDLE,
            sent: u64,
        }
        // SAFETY: D3D12 objects and an event handle, used under the lock.
        unsafe impl Send for Own {}
        static OWN: Mutex<Option<Own>> = Mutex::new(None);
        let _zone = larp_tracy::zone!("mips: a level read back");
        let mut own = OWN.lock().unwrap_or_else(|e| e.into_inner());
        if own.is_none() {
            let list = self.own_pair()?;
            // SAFETY: plain objects of our own.
            *own = unsafe {
                let fence: ID3D12Fence = self.device.CreateFence(0, D3D12_FENCE_FLAG_NONE).ok()?;
                let event = CreateEventW(None, false, false, None).ok()?;
                Some(Own { list, fence, event, sent: 0 })
            };
        }
        let o = own.as_mut()?;
        let buffer = self.read_back_buffer(Pool::ReadBack, total)?;
        o.sent += 1;
        let ((allocator, list), fence, event, sent) = (&o.list, &o.fence, o.event, o.sent);
        // SAFETY: the list's last run was waited for under this lock; a live
        // texture and buffer, footprints inside the buffer, subresources of
        // the texture; the fence and the event are ours.
        let ran = unsafe {
            (|| -> windows::core::Result<()> {
                allocator.Reset()?;
                list.Reset(allocator, None)?;
                for (sub, footprint) in parts {
                    let to = D3D12_TEXTURE_COPY_LOCATION {
                        pResource: std::mem::transmute_copy(&buffer),
                        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: *footprint },
                    };
                    let from = D3D12_TEXTURE_COPY_LOCATION {
                        pResource: std::mem::transmute_copy(texture),
                        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: *sub },
                    };
                    list.CopyTextureRegion(&to, 0, 0, 0, &from, None);
                }
                list.Close()?;
                let graphics = &self.queues[crate::queues::GRAPHICS];
                graphics.ExecuteCommandLists(&[Some(list.cast::<ID3D12CommandList>()?)]);
                graphics.Signal(fence, sent)?;
                self.card_sent(crate::queues::GRAPHICS);
                fence.SetEventOnCompletion(sent, event)?;
                let _waiting = larp_tracy::zone!("wait: the card (a level read back)");
                wait_card(event, "a level read back");
                Ok(())
            })()
        };
        if let Err(e) = ran {
            tracing::warn!(error = %e, "mips: a level could not be read back from the card");
            return None;
        }
        let mut data = std::ptr::null_mut();
        let read = D3D12_RANGE { Begin: 0, End: total as usize };
        let written = D3D12_RANGE::default();
        // SAFETY: a read-back buffer of `total` bytes the card has written
        // and finished with; mapped for reading, copied, unmapped with
        // nothing written.
        unsafe {
            buffer.Map(0, Some(&raw const read), Some(&mut data)).ok()?;
            let bytes = std::slice::from_raw_parts(data.cast::<u8>(), total as usize).to_vec();
            buffer.Unmap(0, Some(&raw const written));
            Some(bytes)
        }
    }

    /// [`late`], on the thread that lands flights: for the plans of the
    /// flights being landed (the card has run them), the pieces their
    /// compares flagged are fetched, once each, with a list and a wait of
    /// this thread's own, and what shaders wrote in them goes into title
    /// memory (`Shadow::card_merge_relay`). As [`Host::card_back`], but:
    /// no submission lock; a piece flagged under one range of a plan is
    /// fetched under all ([`flagged_pieces`]); the fetch runs behind
    /// whatever was sent meanwhile, so it may bring a later flight's
    /// bytes, which that flight's landing then finds merged already; and
    /// nothing is sent back up.
    ///
    /// With [`inflight_fetch`] the pieces are first looked for where the
    /// flights' own compare lists put them ([`Host::relay_card_inflight`]);
    /// only a landing that cannot take them from there fetches, as here.
    fn relay_card_back(&self, plans: &[&CardPlan], fetch: &mut Option<RelayFetch>) {
        let _zone = larp_tracy::zone!("relay: card copies back");
        if inflight_fetch() {
            let landed = self.relay_card_inflight(plans);
            inflight_tickets_landed(plans);
            if landed {
                return;
            }
        }
        let differs = {
            let work = CARD_WORK.lock().unwrap_or_else(|e| e.into_inner());
            work.as_ref().map(|work| (work.differs.1, (work.differs.2 / 4) as usize))
        };
        let mut pieces: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize, u64)> = Vec::new();
        let mut total = 0u64;
        if let Some((differs, dwords)) = differs {
            // SAFETY: the mapping of the results. The compares of these
            // plans have run, and their dwords are given to no other plan
            // before these are done with (`card_done`).
            let differs = unsafe { std::slice::from_raw_parts(differs as *const u32, dwords) };
            let mut seen: FastSet<(usize, usize, usize)> = FastSet::default();
            for plan in plans {
                let flags: Vec<(usize, u32, bool)> = plan
                    .ranges
                    .iter()
                    .flat_map(|r| {
                        (0..r.span.pieces).map(move |p| {
                            let flagged = !r.compared || differs.get((r.at + p) as usize).is_none_or(|&d| d != 0);
                            (std::sync::Arc::as_ptr(&r.shadow) as usize, r.span.first + p, flagged)
                        })
                    })
                    .collect();
                let fetched = flagged_pieces(&flags);
                for r in &plan.ranges {
                    let copy = std::sync::Arc::as_ptr(&r.shadow) as usize;
                    for p in 0..r.span.pieces {
                        if !fetched.contains(&(copy, r.span.first + p)) {
                            continue;
                        }
                        let (lo, hi) = r.shadow.card_piece(&r.span, p);
                        if lo < hi && seen.insert((copy, lo, hi)) {
                            pieces.push((r.shadow.clone(), lo, hi, total));
                            total += (hi - lo) as u64;
                        }
                    }
                    crate::shadow::CARD_STATS[2].fetch_add(u64::from(r.span.pieces), Ordering::Relaxed);
                }
            }
        }
        if pieces.is_empty() {
            if inflight_fetch() {
                // The next merge may be of a flight in the air now, with
                // bytes from when it ran: only sends up to these plans' are
                // older than it.
                if let Some(last) = plans.iter().map(|p| p.sent_as).max() {
                    crate::shadow::relay_fetched(last);
                }
                return;
            }
            // Nothing to fetch: every send so far is older than the next fetch.
            crate::shadow::relay_fetched(*QUEUE_ORDER.lock().unwrap_or_else(|e| e.into_inner()));
            return;
        }
        if inflight_fetch() {
            INFLIGHT_STATS[3].fetch_add(1, Ordering::Relaxed);
        }
        if fetch.is_none() {
            *fetch = self.make_relay_fetch();
        }
        let Some(f) = fetch.as_mut() else {
            fail(format_args!("no list, fence or event to fetch what shaders wrote to the card's memory"));
        };
        if f.buffer.as_ref().is_none_or(|b| b.2 < total) {
            let size = total.next_multiple_of(16 << 20);
            f.buffer = self.shared_buffer(Pool::ReadBack, size).map(|(buffer, data)| (buffer, data as usize, size));
        }
        let Some((buffer, data, _)) = f.buffer.clone() else {
            fail(format_args!("no memory to fetch what shaders wrote to the card's memory ({total} bytes)"));
        };
        f.sent += 1;
        let ((allocator, list), fence, event, sent) = (f.list.clone(), f.fence.clone(), f.event, f.sent);
        let waiting = std::time::Instant::now();
        // SAFETY: the list's last run was waited for by this thread; live
        // buffers (the copies are held by the plans); the fence and the
        // event are this thread's.
        let ran = unsafe {
            (|| -> windows::core::Result<u64> {
                allocator.Reset()?;
                list.Reset(&allocator, None)?;
                for (shadow, lo, hi, at) in &pieces {
                    list.CopyBufferRegion(&buffer, *at, &shadow.buffer, *lo as u64, (*hi - *lo) as u64);
                }
                list.Close()?;
                let lists = [Some(list.cast::<ID3D12CommandList>()?)];
                // In the order of the graphics queue, where every send
                // goes: the sends of title bytes so far are ahead of this
                // fetch, every later one behind it. Behind the compute
                // queue's work sent so far too: the copies it reads may be
                // written there; and the compute queue's lists sent after it
                // go behind it ([`Host::behind_fetch`]), so it never reads
                // a piece a later flight is writing.
                let order = QUEUE_ORDER.lock().unwrap_or_else(|e| e.into_inner());
                let graphics = &self.queues[crate::queues::GRAPHICS];
                self.order(
                    crate::queues::GRAPHICS,
                    self.signalled[crate::queues::COMPUTE].load(Ordering::Acquire),
                    crate::queues::WHY_SEND,
                );
                graphics.ExecuteCommandLists(&lists);
                graphics.Signal(&fence, sent)?;
                {
                    let mut mark = RELAY_FETCH.lock().unwrap_or_else(|e| e.into_inner());
                    let told = mark.as_ref().map_or(0, |m| m.told);
                    *mark = Some(FetchMark { fence: fence.clone(), value: sent, told });
                }
                let after = *order;
                drop(order);
                self.card_sent(crate::queues::GRAPHICS);
                fence.SetEventOnCompletion(sent, event)?;
                let waiting = larp_tracy::zone!("wait: the card (card copies fetched)");
                wait_card(event, "the relay's fetch of card copies");
                drop(waiting);
                Ok(after)
            })()
        };
        let after = match ran {
            Ok(after) => after,
            Err(e) => fail(format_args!("what shaders wrote to the card's memory could not be fetched ({e})")),
        };
        // This fetch may bring bytes of flights in the air now: their own
        // slots are older than what it puts in the CPU's side there
        // (`relay_card_inflight`). Sends up to `after` are numbered, and the
        // submission numbered `after` may not have its lists on the queue
        // yet; every one before it has (the submission lock).
        if inflight_fetch()
            && after > 1
            && let Some(inflight) = CARD_WORK.lock().unwrap_or_else(|e| e.into_inner()).as_mut().and_then(|w| w.inflight.as_mut())
        {
            inflight.brought.extend(pieces.iter().map(|(shadow, lo, hi, _)| (shadow.clone(), *lo, *hi, after - 1)));
        }
        let us = waiting.elapsed().as_micros() as u64;
        RELAY_STATS[3].fetch_add(us, Ordering::Relaxed);
        {
            use crate::shadow::CARD_STATS;
            CARD_STATS[3].fetch_add(pieces.len() as u64, Ordering::Relaxed);
            CARD_STATS[4].fetch_add(total, Ordering::Relaxed);
            CARD_STATS[5].fetch_add(1, Ordering::Relaxed);
            CARD_STATS[6].fetch_add(us, Ordering::Relaxed);
        }
        // The pieces' guards opened together, copy by copy, before any is
        // put back.
        for chunk in pieces.chunk_by(|a, b| std::sync::Arc::ptr_eq(&a.0, &b.0)) {
            chunk[0].0.opening(chunk.iter().map(|(_, lo, hi, _)| (*lo, *hi - *lo)));
        }
        let mut title = Vec::new();
        let mut written = 0;
        for (shadow, lo, hi, at) in &pieces {
            // SAFETY: the mapping of the fetched bytes, `total` of them;
            // the copy into it has run.
            let gpu = unsafe { std::slice::from_raw_parts((data + *at as usize) as *const u8, hi - lo) };
            let merged = shadow.card_merge_relay(*lo, gpu, after, &mut title);
            written += merged;
        }
        COPY_BACK[1].fetch_add(written as u64, Ordering::Relaxed);
        // Sends up to `after` are of no use to any later merge; with the
        // fetch inside flights only those up to these plans' are
        // (`fallback_fetched_mark`).
        let landed = plans.iter().map(|p| p.sent_as).max();
        crate::shadow::relay_fetched(fallback_fetched_mark(inflight_fetch(), after, landed));
    }

    /// [`Host::relay_card_back`] with [`inflight_fetch`]: the pieces these
    /// plans' compares flagged are taken from the slots their own compare
    /// lists copied them to ([`CARD_FETCH`]) and merged, plan by plan in the
    /// line's order, with no list or wait of ours. `false` (nothing merged)
    /// if any plan cannot land so; the caller then lands them all the old
    /// way, as without the switch.
    ///
    /// The merge's "fetched after" (`Shadow::card_merge_relay`) is the
    /// plan's own `sent_as`. `QUEUE_ORDER` is raised only in
    /// `Host::card_before`, under the submission lock, and that lock is held
    /// until the submission's lists and its compare's list are on the queue
    /// behind its sync list: so when the compare's list ran, the card had
    /// received exactly the sends 1..=`sent_as` of title bytes and no later
    /// one, which is what the merge's skip of later sends asks. (The old
    /// fetch, by contrast, ran whenever it reached the queue, and took the
    /// count at its own ExecuteCommandLists.)
    ///
    /// When a landing goes the old way instead, all of it does: a fetch the
    /// old way brings the card's bytes as they are now, newer than the slots
    /// of plans in the air then, and merging an older slot after it would
    /// put a flight's bytes back over a later flight's. For the same reason
    /// the bytes such a fetch brought (`CardInflight::brought`) are left
    /// out of the slots of flights whose lists were on the queue ahead of
    /// it: the CPU's side holds what the card held after them there. The
    /// rest of their slots is merged, newer than anything merged there
    /// before. (Left out whole, a flight sent before such a fetch would have
    /// had to land the old way, its fetch taking a later count still: one
    /// overflow kept every landing on the old way while flights were in
    /// the air.) Plans land in the line's order, each plan's slot as it was
    /// right behind its own lists, so every merge here is of bytes at least
    /// as new as the CPU's side holds.
    ///
    /// shortcut: all or nothing per landing, and a plan whose pieces overflow
    /// the slots lands the old way for all its pieces, not only the ones
    /// left out.
    fn relay_card_inflight(&self, plans: &[&CardPlan]) -> bool {
        let _zone = larp_tracy::zone!("relay: card copies fetched in flight");
        use std::sync::Arc;
        type Piece = (Arc<crate::shadow::Shadow>, usize, usize, usize, u64);
        let mut pieces: Vec<Piece> = Vec::new();
        {
            let work = CARD_WORK.lock().unwrap_or_else(|e| e.into_inner());
            let Some(work) = work.as_ref() else {
                return false;
            };
            let Some(inflight) = &work.inflight else {
                return false;
            };
            let dwords = (work.differs.2 / 4) as usize;
            // SAFETY: the mappings of the results and the tickets. The
            // compares and fetches of these plans have run, and their dwords
            // are given to no other plan before these are done with
            // (`card_done`).
            let (differs, table) = unsafe {
                (
                    std::slice::from_raw_parts(work.differs.1 as *const u32, dwords),
                    std::slice::from_raw_parts(inflight.table.1 as *const u32, dwords),
                )
            };
            let slots = inflight.fetched.2;
            for plan in plans {
                if plan.ranges.is_empty() {
                    continue;
                }
                if !plan.inflight || plan.ranges.iter().any(|r| !r.compared) {
                    return false;
                }
                // Pieces (copy, number) the compare flagged, with their ticket.
                let mut tickets: FastMap<(usize, u32), u32> = FastMap::default();
                let mut flags: Vec<(usize, u32, bool)> = Vec::new();
                for r in &plan.ranges {
                    let copy = Arc::as_ptr(&r.shadow) as usize;
                    for p in 0..r.span.pieces {
                        let at = (r.at + p) as usize;
                        let (Some(&flag), Some(&entry)) = (differs.get(at), table.get(at)) else {
                            return false;
                        };
                        if flag != 0 {
                            if entry == INFLIGHT_NONE {
                                return false;
                            }
                            if !inflight_gets_slot(entry, plan.inflight_landed, slots) {
                                INFLIGHT_STATS[2].fetch_add(1, Ordering::Relaxed);
                                return false;
                            }
                            tickets.insert((copy, r.span.first + p), entry);
                        }
                        flags.push((copy, r.span.first + p, flag != 0));
                    }
                }
                let fetched = flagged_pieces(&flags);
                let mut seen: FastSet<(usize, usize, usize)> = FastSet::default();
                for r in &plan.ranges {
                    let copy = Arc::as_ptr(&r.shadow) as usize;
                    for p in 0..r.span.pieces {
                        let piece = r.span.first + p;
                        if !fetched.contains(&(copy, piece)) {
                            continue;
                        }
                        let (lo, hi) = r.shadow.card_piece(&r.span, p);
                        if lo >= hi || !seen.insert((copy, lo, hi)) {
                            continue;
                        }
                        let from = inflight_piece_from(&r.span, p);
                        let Some(&k) = tickets.get(&(copy, piece)) else {
                            return false;
                        };
                        if lo < from || (hi - from) as u64 > INFLIGHT_SLOT {
                            return false;
                        }
                        let slot = inflight.fetched.1 + (k % slots) as usize * INFLIGHT_SLOT as usize;
                        // Bytes a fetch the old way brought after this flight ran.
                        let newer: Vec<(usize, usize)> = inflight
                            .brought
                            .iter()
                            .filter(|b| b.3 >= plan.sent_as && Arc::ptr_eq(&b.0, &r.shadow) && b.1 < hi && b.2 > lo)
                            .map(|b| (b.1, b.2))
                            .collect();
                        for (a, b) in crate::shadow::outside(lo, hi, newer) {
                            pieces.push((r.shadow.clone(), a, b, slot + (a - from), plan.sent_as));
                        }
                    }
                }
            }
        }
        // Outside the lock: no slot of these plans is written over before
        // their tickets are landed (`inflight_tickets_landed`, after this).
        let mut title = Vec::new();
        let (mut written, mut bytes) = (0, 0u64);
        for (shadow, lo, hi, at, after) in &pieces {
            // SAFETY: inside the mapping of the slots (checked above); the
            // copy into it ran in the plan's flight, which the card has run.
            let gpu = unsafe { std::slice::from_raw_parts(*at as *const u8, hi - lo) };
            written += shadow.card_merge_relay(*lo, gpu, *after, &mut title);
            bytes += (hi - lo) as u64;
        }
        for plan in plans {
            for r in &plan.ranges {
                crate::shadow::CARD_STATS[2].fetch_add(u64::from(r.span.pieces), Ordering::Relaxed);
            }
        }
        COPY_BACK[1].fetch_add(written as u64, Ordering::Relaxed);
        INFLIGHT_STATS[0].fetch_add(pieces.len() as u64, Ordering::Relaxed);
        INFLIGHT_STATS[1].fetch_add(bytes, Ordering::Relaxed);
        // The next merge is of a later plan, or a fetch the old way sent now.
        if let Some(last) = plans.iter().map(|p| p.sent_as).max() {
            crate::shadow::relay_fetched(last);
        }
        true
    }

    /// [`late`], on the thread that lands flights: `items` are the first
    /// things of the line, flights the card has run and what follows them.
    /// What their shaders wrote goes into title memory (copies in the
    /// card's memory first, then the others, each byte once whichever
    /// flights declared it); then every flight's ranges are done with;
    /// then, in the line's order, each flight's read-backs, its
    /// bottom-of-pipe writes and the fence signals behind it. Title memory
    /// is complete before the title is told anything.
    fn relay_land(&self, items: Vec<Late>, fetch: &mut Option<RelayFetch>) {
        let _zone = larp_tracy::zone!("relay: land flights");
        let landing = std::time::Instant::now();
        let _phase = crate::vmcalls::enter(crate::vmcalls::Phase::RelayLand);
        {
            let flights: Vec<&Flight> = items
                .iter()
                .filter_map(|l| match l {
                    Late::Run(flight) => Some(flight),
                    _ => None,
                })
                .collect();
            if !flights.is_empty() {
                // SAFETY: a plain query.
                if unsafe { self.device.GetDeviceRemovedReason() }.is_err() {
                    // A removed device's fences read as reached (vkd3d-proton
                    // with its fault report and breadcrumbs off), so these are
                    // every flight the line held, the ones the card finished
                    // before the fault among them: which one it stood in is
                    // not known here, so all are named. (With the fault
                    // report on, fences stay blocked and the wait for the
                    // first unfinished flight names it, [`wait_card`].)
                    claim_or_wait();
                    say_flights(&flights, "landing at the removal", 3, true);
                    let runs: Vec<_> = flights.iter().flat_map(|f| f.order.iter().map(|&i| f.lists[i].host().dred_run())).collect();
                    fail_claimed(format_args!(
                        "host GPU device removed after {} submissions sent ahead of {} lists{}{}",
                        flights.len(),
                        runs.len(),
                        self.removal_data(&runs),
                        last_notes(&runs)
                    ), DredSource::Skip);
                }
                let plans: Vec<&CardPlan> = flights.iter().filter_map(|f| f.card.as_ref()).collect();
                self.relay_card_back(&plans, fetch);
                let mut back: Vec<Declared> = Vec::new();
                for flight in &flights {
                    for (shadow, ranges) in &flight.back {
                        match back.iter_mut().find(|(s, _)| std::sync::Arc::ptr_eq(s, shadow)) {
                            Some((_, all)) => {
                                for range in ranges {
                                    if !all.contains(range) {
                                        all.push(*range);
                                    }
                                }
                            }
                            None => back.push((shadow.clone(), ranges.clone())),
                        }
                    }
                }
                relay_hand_back(&back);
                // Only now, and flight by flight: a range another flight
                // in the air declared too stays closed to refreshes.
                for flight in &flights {
                    release(flight);
                }
                COPY_BACK[0].fetch_add(landing.elapsed().as_micros() as u64, Ordering::Relaxed);
                RELAY_STATS[0].fetch_add(1, Ordering::Relaxed);
                RELAY_STATS[1].fetch_add(flights.len() as u64, Ordering::Relaxed);
            }
        }
        // In the order given: what tells the title the card is done.
        let mut last = 0;
        let mut landed = Vec::new();
        for item in items {
            match item {
                Late::Run(mut flight) => {
                    last = flight.number;
                    for (run, &i) in flight.order.iter().enumerate() {
                        crate::cardzones::layers_landed(&mut flight.layers, run, flight.sent_at);
                        read_backs(flight.lists[i].host());
                        crate::cardzones::landed(flight.queue, flight.lists[i].host(), flight.sent_at);
                    }
                    crate::cardzones::layers_landed(&mut flight.layers, usize::MAX, flight.sent_at);
                    if let Some(card) = flight.card {
                        self.card_done(card);
                    }
                    landed.push((flight.lists, flight.order));
                }
                Late::Write(at, what, bytes, _) => what.write(at as *mut u8, bytes),
                Late::Signal(fence, value) => settle_late_signal(fence, value),
            }
        }
        if last > 0 {
            FINISHED.store(last, Ordering::Release);
            presents_landed(last);
        }
        self.log_messages();
        {
            let mut line = line();
            let Line {
                line: items,
                written,
                by_copy,
                lists,
                settling,
                poke,
                landed: kept,
                in_hand,
                ..
            } = &mut *line;
            if !landed.is_empty() {
                let at = std::time::Instant::now();
                kept.extend(landed.into_iter().map(|(lists, order)| (at, lists, order)));
                let waiting: usize = kept.iter().map(|(_, lists, _)| lists.len()).sum();
                LAND_STATS[0].fetch_max(waiting as u64, Ordering::Relaxed);
            }
            in_hand.clear();
            // What is still in the air, from the flights that are.
            written.clear();
            by_copy.clear();
            *lists = 0;
            let mut ranges = Vec::new();
            let mut copy_ranges = Vec::new();
            for item in items.iter() {
                if let Late::Run(flight) = item {
                    *lists += flight.order.len().max(1);
                    for (shadow, r) in &flight.back {
                        let owner = std::sync::Arc::as_ptr(shadow) as usize;
                        ranges.extend(r.iter().copied());
                        copy_ranges.extend(r.iter().map(|&(a, b)| (owner, a, b)));
                    }
                    ranges.extend(flight.backs.iter().copied());
                    copy_ranges.extend(flight.backs.iter().map(|&(a, b)| (0, a, b)));
                    for (owner, a, b) in closed_in_line(&flight.closed) {
                        ranges.push((a, b));
                        copy_ranges.push((owner, a, b));
                    }
                }
            }
            join_ranges(written, ranges);
            join_copy_ranges(by_copy, copy_ranges);
            in_air_changed(written, by_copy);
            *settling = false;
            // What queues hold is looked at by the helper thread (it takes
            // locks a waiter may hold); the landed lists are reset by the
            // lander ([`lander`]), which this landing's notice wakes: not
            // here, where every settle waits for the landing to end.
            *poke = true;
        }
        LINE_MOVED.notify_all();
        LINE_LANDED.notify_all();
        // Only now, with no lock held and the waiters woken: the drops need
        // neither the line's lock nor the submission lock, and no waiter
        // counts on these objects being gone when it wakes (a settle is for
        // title memory, a fence, a value or the count of lists in the air,
        // all set above; the card's budget figures are read, not waited on).
        if last > 0 {
            bury(last);
        }
        RELAY_STATS[4].fetch_add(landing.elapsed().as_micros() as u64, Ordering::Relaxed);
    }

    /// After a submission ran, for copies in the card's memory: the pieces
    /// of the declared ranges that the compare found differing (all of a
    /// range it did not compare) are fetched, with one more wait for the
    /// card, and what shaders wrote in them goes into title memory.
    /// `submitted` holds the last values signalled on the queues' fences
    /// (the fetch goes to the graphics queue). `seen` holds the pieces
    /// fetched already since the card was last waited for (several
    /// submissions settled together name the same ones).
    fn card_back(
        &self,
        plan: &CardPlan,
        submitted: &mut [u64; 2],
        seen: &mut FastSet<(usize, usize, usize)>,
    ) {
        let _zone = larp_tracy::zone!("card copies back");
        if plan.ranges.is_empty() {
            return;
        }
        let mut work = CARD_WORK.lock().unwrap_or_else(|e| e.into_inner());
        let Some(work) = work.as_mut() else {
            return;
        };
        // SAFETY: the mapping of the results, which the compare (it has
        // run) wrote.
        let differs = unsafe { std::slice::from_raw_parts(work.differs.1 as *const u32, (work.differs.2 / 4) as usize) };
        // The pieces to fetch: the range, the offsets in its copy, and
        // where the bytes come down.
        let mut pieces: Vec<(usize, usize, usize, u64)> = Vec::new();
        let mut total = 0u64;
        for (i, r) in plan.ranges.iter().enumerate() {
            for p in 0..r.span.pieces {
                if r.compared && differs[(r.at + p) as usize] == 0 {
                    continue;
                }
                let (lo, hi) = r.shadow.card_piece(&r.span, p);
                if lo < hi && seen.insert((std::sync::Arc::as_ptr(&r.shadow) as usize, lo, hi)) {
                    pieces.push((i, lo, hi, total));
                    total += (hi - lo) as u64;
                }
            }
            crate::shadow::CARD_STATS[2].fetch_add(u64::from(r.span.pieces), Ordering::Relaxed);
        }
        let mut written = vec![0usize; plan.ranges.len()];
        if !pieces.is_empty() {
            if work.fetched.as_ref().is_none_or(|f| f.2 < total) {
                let size = total.next_multiple_of(16 << 20);
                work.fetched =
                    self.shared_buffer(Pool::ReadBack, size).map(|(buffer, data)| (buffer, data as usize, size));
            }
            let Some((fetched, data, _)) = &work.fetched else {
                fail(format_args!("no memory to fetch what shaders wrote to the card's memory ({total} bytes)"));
            };
            let waiting = std::time::Instant::now();
            let (allocator, list) = &work.fetch;
            // SAFETY: the list's last run was waited for; live buffers; the
            // fence and event are ours, under the submission lock.
            let ran = unsafe {
                (|| -> windows::core::Result<()> {
                    allocator.Reset()?;
                    list.Reset(allocator, None)?;
                    for &(i, lo, hi, at) in &pieces {
                        list.CopyBufferRegion(fetched, at, &plan.ranges[i].shadow.buffer, lo as u64, (hi - lo) as u64);
                    }
                    list.Close()?;
                    self.queues[crate::queues::GRAPHICS].ExecuteCommandLists(&[Some(list.cast()?)]);
                    self.card_sent(crate::queues::GRAPHICS);
                    let value = self.signal(submitted, crate::queues::GRAPHICS)?;
                    self.fences[crate::queues::GRAPHICS].SetEventOnCompletion(value, self.event)?;
                    let was_working = working(false);
                    wait_card(self.event, "a submission waited for at once");
                    stood(waiting);
                    working(was_working);
                    Ok(())
                })()
            };
            if let Err(e) = ran {
                fail(format_args!("what shaders wrote to the card's memory could not be fetched ({e})"));
            }
            {
                use crate::shadow::CARD_STATS;
                CARD_STATS[3].fetch_add(pieces.len() as u64, Ordering::Relaxed);
                CARD_STATS[4].fetch_add(total, Ordering::Relaxed);
                CARD_STATS[5].fetch_add(1, Ordering::Relaxed);
                CARD_STATS[6].fetch_add(waiting.elapsed().as_micros() as u64, Ordering::Relaxed);
            }
            // The pieces' guards opened together, copy by copy, before
            // any is put back.
            for chunk in pieces.chunk_by(|a, b| a.0 == b.0) {
                plan.ranges[chunk[0].0].shadow.opening(chunk.iter().map(|&(_, lo, hi, _)| (lo, hi - lo)));
            }
            let mut title = Vec::new();
            for &(i, lo, hi, at) in &pieces {
                // SAFETY: the mapping of the fetched bytes, `total` of
                // them; the copy into it has run.
                let gpu = unsafe { std::slice::from_raw_parts((*data + at as usize) as *const u8, hi - lo) };
                let merged = plan.ranges[i].shadow.card_merge(lo, gpu, &mut title);
                written[i] += merged;
            }
        }
        for (r, written) in plan.ranges.iter().zip(written) {
            COPY_BACK[1].fetch_add(written as u64, Ordering::Relaxed);
            let (from, to) = r.declared;
            #[cfg(feature = "diagnostics")]
            crate::copystat::compared(from, to - from, written);
            let _ = (from, to);
        }
    }

    /// Runs closed lists and waits for them, and with [`late`] for
    /// everything sent to the card before them, which is settled first.
    pub(crate) fn execute(&self, runs: &[&HostList]) {
        let _ = self.submit(runs, false, false, crate::queues::GRAPHICS, [0; 2]);
    }

    /// Host queue `queue` runs nothing sent to it from here on before the
    /// other queue has run what is signalled on its fence up to `value` (a
    /// value signalled already): a wait on the queue, unless it was told
    /// to wait for that much before. Counted for `why` (a `WHY_` place of
    /// `crate::queues`) if a wait was put on the queue. Taken under the
    /// lock of [`Host::waited`], so that whatever any thread sends to the
    /// queue after it returns is behind the wait.
    fn order(&self, queue: usize, value: u64, why: usize) -> bool {
        let mut waited = self.waited.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: a plain query.
        if value <= waited[queue] || unsafe { self.fences[crate::queues::other(queue)].GetCompletedValue() } >= value {
            return false;
        }
        // SAFETY: our queue and the other queue's fence, at a value whose
        // signal is on that queue.
        if let Err(e) = unsafe { self.queues[queue].Wait(&self.fences[crate::queues::other(queue)], value) } {
            fail(format_args!("a host queue could not be told to wait for the other ({e})"));
        }
        waited[queue] = value;
        crate::queues::waited(queue, why);
        crate::cardzones::behind(queue, crate::cardzones::WAIT_OTHER);
        // For the card's clock: the queue stands at this wait once what
        // was sent to it so far has run, until the other reaches `value`.
        if card_clock_held_active()
            && let Some(clock) = self.card_clock()
        {
            let mut state = clock.state.lock().unwrap_or_else(|e| e.into_inner());
            let before = state.sent[queue];
            let pushed = state.push_wait(queue, before, value);
            drop(state);
            if pushed {
                clock.waits[queue].notify_one();
            }
        }
        true
    }

    /// What host queue `queue`'s clock reads now, the clock its lists'
    /// timestamps are taken from, and its ticks a second.
    pub(crate) fn queue_clock(&self, queue: usize) -> Option<(u64, u64)> {
        let (mut card, mut ours) = (0, 0);
        // SAFETY: plain queries of our queue.
        unsafe {
            self.queues[queue].GetClockCalibration(&mut card, &mut ours).ok()?;
            Some((card, self.queues[queue].GetTimestampFrequency().ok()?))
        }
    }

    /// Signals host queue `queue`'s fence behind what was sent to it: the
    /// value (`submitted` is the submission lock's).
    fn signal(&self, submitted: &mut [u64; 2], queue: usize) -> windows::core::Result<u64> {
        submitted[queue] += 1;
        let value = submitted[queue];
        // SAFETY: our queue and its fence.
        unsafe { self.queues[queue].Signal(&self.fences[queue], value) }?;
        self.signalled[queue].store(value, Ordering::Release);
        Ok(value)
    }

    /// Sends a submission's `lists` to host queue `queue` and signals its
    /// fence behind them: the value. Counted as sent beside the other
    /// queue's work where that queue has work the card may still run that
    /// this one was not told to wait for (diagnostics).
    fn send_lists(
        &self,
        submitted: &mut [u64; 2],
        queue: usize,
        lists: &[Option<ID3D12CommandList>],
        own: Option<usize>,
    ) -> windows::core::Result<u64> {
        // (None where every list of the submission was left out: then only
        // the signal is sent.)
        if !lists.is_empty() {
            crate::cardzones::sending(self, queue);
            execute(&self.queues[queue], lists, own);
        }
        #[cfg(feature = "diagnostics")]
        {
            let other = crate::queues::other(queue);
            let waited = self.waited.lock().unwrap_or_else(|e| e.into_inner())[queue];
            // SAFETY: a plain query.
            let done = unsafe { self.fences[other].GetCompletedValue() };
            crate::queues::sent(queue, self.signalled[other].load(Ordering::Acquire) > waited.max(done));
        }
        #[cfg(not(feature = "diagnostics"))]
        crate::queues::sent(queue, false);
        self.signal(submitted, queue)
    }

    /// [`Host::send_lists`] in groups: `lists` up to each of `ends` (places
    /// in `lists`, rising, each below its length) go to the queue with the
    /// fence signalled behind them, then the rest as `send_lists` sends
    /// them. The fence values behind the groups that `ends` closes, in
    /// order, and the value behind the last. A group's signal is reached
    /// once the card has run everything sent to the queue up to it: the
    /// mark from which a bottom-of-pipe write at the end of its last list
    /// counts ([`late_met`]).
    fn send_groups(
        &self,
        submitted: &mut [u64; 2],
        queue: usize,
        lists: &[Option<ID3D12CommandList>],
        ends: &[usize],
        own: Option<usize>,
    ) -> windows::core::Result<(Vec<u64>, u64)> {
        let mut marks = Vec::with_capacity(ends.len());
        let mut start = 0;
        for &end in ends {
            crate::cardzones::sending(self, queue);
            execute(&self.queues[queue], &lists[start..end], own.and_then(|at| at.checked_sub(start)));
            marks.push(self.signal(submitted, queue)?);
            crate::queues::marked(queue);
            start = end;
        }
        let last = self.send_lists(submitted, queue, &lists[start..], own.and_then(|at| at.checked_sub(start)))?;
        Ok((marks, last))
    }

    /// The flights of host queue `of` the card may still be running whose
    /// fence value is above `floor`, oldest first, each with what it
    /// touches (`None`: not known), given to `f` under the line's lock,
    /// with the value of `of`'s fence the other queue was told to wait for
    /// so far ([`Host::order`]). `None` if there are none.
    fn flights<R>(&self, of: usize, floor: u64, f: impl FnOnce(&[(u64, Option<&Touch>)], u64) -> R) -> Option<R> {
        let latest = self.signalled[of].load(Ordering::Acquire);
        let waited = self.waited.lock().unwrap_or_else(|e| e.into_inner())[crate::queues::other(of)];
        // SAFETY: a plain query.
        let done = unsafe { self.fences[of].GetCompletedValue() };
        let floor = floor.max(done);
        if latest <= floor {
            return None;
        }
        let line = line();
        let flights: Vec<(u64, Option<&Touch>)> = line
            .line
            .iter()
            .filter_map(|item| match item {
                Late::Run(flight) if flight.queue == of && flight.fence > floor => Some((flight.fence, flight.touch.as_deref())),
                _ => None,
            })
            .collect();
        if flights.is_empty() {
            return None;
        }
        Some(f(&flights, waited))
    }

    /// Before a send of the layer's to the graphics queue (title bytes,
    /// textures, tile mappings, copies on the card): behind every compute
    /// flight in the air, as what the title's shaders read through views
    /// picked from a heap is not tracked. Counted as a send if `touches`
    /// says a flight names what it writes, else as could not tell, by the
    /// send's `kind` (a `SEND_` place of `crate::queues`). The send is
    /// marked for the compute queue's lists ([`Host::sends_signal`]).
    fn graphics_send(&self, kind: usize, touches: impl Fn(&Touch) -> bool) {
        self.sends_made.store(true, Ordering::Relaxed);
        let decided = self.flights(crate::queues::COMPUTE, 0, |flights, waited| {
            let live: Vec<_> = flights.iter().filter(|f| f.0 > waited).collect();
            let latest = live.last()?.0;
            Some((latest, live.iter().any(|(_, t)| t.is_none_or(&touches))))
        });
        if let Some(Some((latest, named))) = decided {
            let why = if named { crate::queues::WHY_SEND } else { crate::queues::WHY_UNTOLD };
            if self.order(crate::queues::GRAPHICS, latest, why) && !named {
                crate::queues::untold_send(kind);
            }
        }
    }

    /// After a submission's sends to the graphics queue (if it made any):
    /// the graphics queue's fence is signalled behind them, and the value is
    /// what every compute queue submission from here on goes behind
    /// ([`Host::compute_lists`]), whatever ran on the graphics queue after
    /// it.
    fn sends_signal(&self, submitted: &mut [u64; 2], late: bool) {
        if !self.sends_made.swap(false, Ordering::Relaxed) || !late {
            return;
        }
        match self.signal(submitted, crate::queues::GRAPHICS) {
            Ok(value) => self.sends_at.store(value, Ordering::Release),
            Err(e) => fail(format_args!("the sends to the graphics queue could not be followed by a signal ({e})")),
        }
    }

    /// Tile mappings of reserved buffers (`crate::sparse`) go to the
    /// graphics queue ahead of the submission's lists: `send` puts them on
    /// the queue it is given. With `unmaps` (mappings taken out) the queue
    /// goes behind every copy-queue write sent so far and every compute
    /// flight ([`Host::behind_copies`], [`Host::graphics_send`]): a list
    /// that holds nothing of the tiles may still read or write them there.
    /// New mappings need no wait on most hosts, but when
    /// `new_tiles_after_copies` is active (default on AMD;
    /// `LARP_NEW_TILES_AFTER_COPIES`) they also wait behind pending copy-queue
    /// writes. Either way the send is marked, so that every compute submission
    /// from here on goes behind it ([`Host::sends_signal`]).
    pub(crate) fn tiles_send(&self, unmaps: bool, send: impl FnOnce(&ID3D12CommandQueue)) {
        if unmaps {
            self.behind_copies(crate::queues::GRAPHICS);
            self.graphics_send(crate::queues::SEND_TILES, |_| false);
        } else {
            if self.new_tiles_after_copies {
                self.behind_copies(crate::queues::GRAPHICS);
            }
            self.sends_made.store(true, Ordering::Relaxed);
        }
        crate::submitzones::host(|| send(&self.queues[crate::queues::GRAPHICS]));
    }

    /// A send mapped chunks of the pieces' buffers on the graphics queue
    /// (`crate::sparse::send`, under the submission lock): a fence of
    /// their own is signalled behind them there, for the copy queue
    /// ([`Host::copies_behind_tiles`]). The queues' own fences are left to
    /// the submissions.
    pub(crate) fn geometry_tiles_sent(&self) {
        let value = self.tiles_sent.load(Ordering::Relaxed) + 1;
        // SAFETY: our queue and a fence of ours.
        if let Err(e) = unsafe { self.queues[crate::queues::GRAPHICS].Signal(&self.tiles_fence, value) } {
            fail(format_args!("the tile mappings' fence could not be signalled on the graphics queue ({e})"));
        }
        self.tiles_sent.store(value, Ordering::Relaxed);
    }

    /// The copy queue runs nothing sent to it from here on before the
    /// graphics queue has mapped every chunk of the pieces' buffers whose
    /// mapping was sent to it so far: a wait on the copy queue for the mappings' fence,
    /// unless it waits for that much already or the fence has reached it.
    /// Under the submission lock, as the sends are. No queue waits for
    /// what is sent after its own wait: the fence's signal is on the
    /// graphics queue before this wait is on the copy queue, and a host
    /// queue's wait for the copy queue ([`Host::behind_copies`]) is for a
    /// signal the copy queue got before or gets behind this.
    fn copies_behind_tiles(&self) {
        let value = self.tiles_sent.load(Ordering::Relaxed);
        if value <= self.tiles_waited.load(Ordering::Relaxed) {
            return;
        }
        self.tiles_waited.store(value, Ordering::Relaxed);
        // SAFETY: a plain query.
        let completed = unsafe { self.tiles_fence.GetCompletedValue() };
        if completed == u64::MAX {
            fail(format_args!("the host device was removed while waiting for tile mappings"));
        }
        if completed >= value {
            return;
        }
        // SAFETY: our queue and a fence of ours, at a value whose signal is
        // on the graphics queue.
        if let Err(e) = unsafe { self.copy_queue.Wait(&self.tiles_fence, value) } {
            fail(format_args!("the copy queue could not be told to wait for the tile mappings ({e})"));
        }
        crate::pieces::copies_waited();
    }

    /// The title's waits put a submission to host queue `queue` behind the
    /// flights `after` names (per host queue, [`Host::execute_late`]): the
    /// other queue's fence value its work is behind by the title's waits,
    /// this one's or an earlier one's on the same queue. What is above it
    /// on the other queue the title left unordered against this submission.
    fn title_ordered(&self, queue: usize, after: [u64; 2]) -> u64 {
        let other = after[crate::queues::other(queue)];
        self.ordered[queue].fetch_max(other, Ordering::AcqRel).max(other)
    }

    /// Before a graphics queue submission's lists (what they touch `g`) go
    /// to the card: behind each compute flight in the air they share
    /// something with ([`meet`]), behind every compute flight if the
    /// layer takes a texture a flight may read through a view picked from
    /// a heap to a copy layout ([`untold`]), and behind a compute flight
    /// whose copy back takes a texture to a copy layout that the lists may
    /// reach so ([`bracketed`]). `floor` is the compute queue's fence value
    /// the title's waits put them behind ([`Host::title_ordered`]).
    fn graphics_lists(&self, g: &Touch, floor: u64) {
        use crate::queues::{COMPUTE, GRAPHICS};
        let Some((shared, untold)) =
            self.flights(COMPUTE, floor, |flights, waited| across(GRAPHICS, g, flights, waited, floor))
        else {
            return;
        };
        self.order(GRAPHICS, shared, crate::queues::WHY_SHARED);
        if let Some((latest, found)) = untold {
            let waited = self.order(GRAPHICS, latest, crate::queues::WHY_UNTOLD);
            crate::queues::untold_textures(GRAPHICS, found, waited);
        }
    }

    /// Before a compute queue submission's lists (what they touch `c`) go
    /// to the card: behind what they need of the graphics queue, and no
    /// more. One wait, for the furthest of
    /// - `title`, the graphics queue's fence value behind the list that
    ///   ends at the bottom-of-pipe write that met the title's value waits
    ///   before them (the flight's own if the write did not end its list);
    /// - with `setup` (a title list with a wait for earlier work), all sent
    ///   to the graphics queue so far;
    /// - the layer's last sends ([`Host::sends_signal`]): its own, or an
    ///   earlier submission's;
    /// - each graphics flight in the air they share something with
    ///   ([`meet`]), every one if the layer takes a texture a flight may
    ///   read through a view picked from a heap to a copy layout
    ///   ([`untold`]), and one whose copy back takes a texture to a copy
    ///   layout that the lists may reach so ([`bracketed`]);
    ///
    /// counted for the reason that asked the furthest (the title's first on
    /// a tie, then a setup list's, the sends', what both touch). `floor` is
    /// the graphics queue's fence value the title's waits put them behind
    /// ([`Host::title_ordered`]).
    fn compute_lists(&self, c: &Touch, title: u64, floor: u64, setup: bool) {
        use crate::queues::{COMPUTE, GRAPHICS};
        let mut need = (title, crate::queues::WHY_TITLE);
        let mut raise = |value: u64, why: usize| {
            if value > need.0 {
                need = (value, why);
            }
        };
        if setup {
            raise(self.signalled[GRAPHICS].load(Ordering::Acquire), crate::queues::WHY_SETUP);
        }
        raise(self.sends_at.load(Ordering::Acquire), crate::queues::WHY_SEND);
        let mut found = [0; 2];
        if let Some((shared, untold)) = self.flights(GRAPHICS, floor, |flights, waited| across(COMPUTE, c, flights, waited, floor)) {
            raise(shared, crate::queues::WHY_SHARED);
            if let Some((latest, textures)) = untold {
                raise(latest, crate::queues::WHY_UNTOLD);
                found = textures;
            }
        }
        let (value, why) = need;
        let waited = self.order(COMPUTE, value, why) && why == crate::queues::WHY_UNTOLD;
        if found != [0; 2] {
            crate::queues::untold_textures(COMPUTE, found, waited);
        }
    }

    /// A compute queue submission's lists go behind the relay's last fetch
    /// of card copies' pieces on the graphics queue ([`RELAY_FETCH`]), if
    /// the card has not run it: a wait on the relay's own fence. Called
    /// with [`QUEUE_ORDER`] held up to the lists' `ExecuteCommandLists`, so
    /// that a fetch is either behind them (it waits for every compute flight
    /// sent before it) or ahead of them. (Not in the card's clock's waits:
    /// the compute queue counts as running while it stands there.)
    fn behind_fetch(&self) {
        let mark = {
            let mut mark = RELAY_FETCH.lock().unwrap_or_else(|e| e.into_inner());
            match mark.as_mut() {
                Some(m) if m.told < m.value => {
                    m.told = m.value;
                    Some((m.fence.clone(), m.value))
                }
                _ => None,
            }
        };
        let Some((fence, value)) = mark else { return };
        // SAFETY: a plain query.
        if unsafe { fence.GetCompletedValue() } >= value {
            return;
        }
        // SAFETY: our queue and the relay's fence, at a value whose signal
        // is on the graphics queue.
        if let Err(e) = unsafe { self.queues[crate::queues::COMPUTE].Wait(&fence, value) } {
            fail(format_args!("the compute queue could not be told to wait for the relay's fetch ({e})"));
        }
        crate::queues::waited(crate::queues::COMPUTE, crate::queues::WHY_FETCH);
        crate::cardzones::behind(crate::queues::COMPUTE, crate::cardzones::WAIT_FETCH);
    }

    /// A queue's submission with [`late`]: the host lists `lists`, taken
    /// from the title's, go to the card in `order` on host queue `queue`
    /// (`crate::queues`), behind the flights whose fence values `after`
    /// names per host queue (the title's value waits before them met by
    /// those flights' bottom-of-pipe writes), and are not waited for.
    /// They join the line of flights and are settled, with the others in
    /// the air, at the next point where what they do can be observed
    /// ([`late`] lists those points); their host lists are reset and kept
    /// for reuse then, as a queue does for the lists it ran.
    pub(crate) fn execute_late(&self, lists: Vec<crate::list::Detached>, order: Vec<usize>, queue: usize, after: [u64; 2]) {
        if order.is_empty() {
            crate::list::recycle(lists, &order);
            return;
        }
        // The profiler's zones of what is done here around the submission.
        let _zones = crate::submitzones::enter(crate::submitzones::Place::Join);
        late_threads();
        let sent = {
            let runs: Vec<&HostList> = order.iter().map(|&i| lists[i].host()).collect();
            self.submit(&runs, true, false, queue, after)
        };
        let Some((submitted, sent)) = sent else {
            // A photo retry became due while waiting for the submission lock.
            // These lists have already run synchronously.
            crate::list::recycle(lists, &order);
            return;
        };
        let most = {
            let mut line = line();
            let Line { line: items, written, by_copy, lists: flying, .. } = &mut *line;
            join_ranges(
                written,
                sent.back
                    .iter()
                    .flat_map(|(_, ranges)| ranges.iter().copied())
                    .chain(sent.backs.iter().copied())
                    .chain(closed_in_line(&sent.closed).map(|(_, a, b)| (a, b))),
            );
            join_copy_ranges(
                by_copy,
                sent.back
                    .iter()
                    .flat_map(|(shadow, ranges)| {
                        let owner = std::sync::Arc::as_ptr(shadow) as usize;
                        ranges.iter().map(move |&(a, b)| (owner, a, b))
                    })
                    .chain(sent.backs.iter().map(|&(a, b)| (0, a, b)))
                    .chain(closed_in_line(&sent.closed)),
            );
            in_air_changed(written, by_copy);
            *flying += order.len();
            items.push(Late::Run(Flight {
                number: sent.number,
                kind: FlightKind::Title,
                queue: sent.queue,
                fence: sent.fence,
                lists,
                order,
                card: sent.card,
                back: sent.back,
                closed: sent.closed,
                backs: sent.backs,
                touch: sent.touch,
                layers: sent.layers,
                sent_at: sent.sent_at,
                submitted_at: sent.submitted_at,
            }));
            items.extend(sent.writes.into_iter().map(|(at, what, bytes, mark)| Late::Write(at, what, bytes, mark)));
            *flying >= LATE_MOST
        };
        LATE_STATS[0].fetch_add(1, Ordering::Relaxed);
        RELAY_MOVED.notify_one();
        crate::submitzones::to(crate::submitzones::Place::Most);
        if most {
            // Until there are fewer, not until there are none.
            relay_wait(WHY_MOST, |line| line.lists < LATE_MOST);
        } else {
            LINE_MOVED.notify_one();
        }
        // (The lists of landed flights are reset by the lander, which each
        // landing wakes: not here, on the thread the frame waits for, nor
        // on the relay, whose landings every settle waits for.)
        drop(submitted);
    }

    /// Puts the graphics queue behind everything sent to the compute queue
    /// so far: frame generation's next list (ANR's, `crate::dlssfg`) reads
    /// depth and motion copies a title list may have written there.
    pub(crate) fn graphics_after_compute(&self) {
        use crate::queues::{COMPUTE, GRAPHICS};
        self.order(GRAPHICS, self.signalled[COMPUTE].load(Ordering::Acquire), crate::queues::WHY_SHARED);
    }

    /// Runs `list`, a closed list of frame generation's
    /// (`crate::dlssfg`), on the graphics queue, behind everything sent to
    /// it so far, and signals `fence` with `value` behind it. The list
    /// reads the texture the title presents and textures of the caller's
    /// own, and writes those and the swap chain's buffer: nothing a flight
    /// lands, so it is no flight and nothing settles for it.
    pub(crate) fn run_own(&self, list: &ID3D12GraphicsCommandList, fence: &ID3D12Fence, value: u64) -> windows::core::Result<()> {
        // SAFETY: a closed list, our queue and the caller's fence.
        unsafe {
            self.queues[crate::queues::GRAPHICS].ExecuteCommandLists(&[Some(list.cast()?)]);
            self.queues[crate::queues::GRAPHICS].Signal(fence, value)?;
        }
        self.card_sent(crate::queues::GRAPHICS);
        Ok(())
    }

    /// Sends `list`, a closed list of ours (the present's copy), as a
    /// flight ([`late`]): not waited for, settled with the
    /// others. The caller keeps the list and does not reset it before the
    /// submission whose number comes back has finished ([`FINISHED`]); 0 if
    /// it ran and was waited for after all.
    fn execute_own(&self, list: &HostList) -> u64 {
        late_threads();
        let Some((submitted, sent)) = self.submit(&[list], true, true, crate::queues::GRAPHICS, [0; 2]) else {
            return 0;
        };
        let number = sent.number;
        {
            let mut line = line();
            let Line { line: items, written, by_copy, lists: flying, .. } = &mut *line;
            join_ranges(
                written,
                sent.back
                    .iter()
                    .flat_map(|(_, ranges)| ranges.iter().copied())
                    .chain(sent.backs.iter().copied())
                    .chain(closed_in_line(&sent.closed).map(|(_, a, b)| (a, b))),
            );
            join_copy_ranges(
                by_copy,
                sent.back
                    .iter()
                    .flat_map(|(shadow, ranges)| {
                        let owner = std::sync::Arc::as_ptr(shadow) as usize;
                        ranges.iter().map(move |&(a, b)| (owner, a, b))
                    })
                    .chain(sent.backs.iter().map(|&(a, b)| (0, a, b)))
                    .chain(closed_in_line(&sent.closed)),
            );
            in_air_changed(written, by_copy);
            *flying += 1;
            items.push(Late::Run(Flight {
                number,
                kind: FlightKind::PresentCopy,
                queue: sent.queue,
                fence: sent.fence,
                lists: Vec::new(),
                order: Vec::new(),
                card: sent.card,
                back: sent.back,
                closed: sent.closed,
                backs: sent.backs,
                touch: sent.touch,
                layers: sent.layers,
                sent_at: sent.sent_at,
                submitted_at: sent.submitted_at,
            }));
            items.extend(sent.writes.into_iter().map(|(at, what, bytes, mark)| Late::Write(at, what, bytes, mark)));
        }
        LATE_STATS[0].fetch_add(1, Ordering::Relaxed);
        LINE_MOVED.notify_one();
        RELAY_MOVED.notify_one();
        drop(submitted);
        number
    }

    /// Waits until the thread that lands flights ([`relay_worker`]) has
    /// landed everything in the air ([`late`]) and nothing is being landed.
    /// Every point that settled the flights comes here, so each still sees
    /// title memory, fences and bottom-of-pipe values as after a settle.
    /// `submitted` is the submission lock's value (held by the caller; the
    /// landing thread never takes it); `why` one of the `WHY_` places.
    /// Nothing happens if nothing flies.
    fn settle(&self, _submitted: &mut [u64; 2], why: usize) {
        if !late() {
            return;
        }
        let _zone = larp_tracy::zone!("settle: every flight landed", "why {why}");
        let _phase = crate::vmcalls::enter(crate::vmcalls::Phase::RelayWait);
        relay_wait(why, |line| line.line.is_empty() && !line.settling);
    }

    /// [`Host::execute`], or with `late` the first half of
    /// [`Host::execute_late`]: the lists are prepared and sent to host
    /// queue `queue` (the graphics queue without `late`), behind the flights
    /// `after` names, and what is to be done once they have run comes back
    /// with the submission lock still held.
    fn submit<'a>(
        &'a self,
        runs: &[&HostList],
        late: bool,
        own: bool,
        queue: usize,
        after: [u64; 2],
    ) -> Option<(std::sync::MutexGuard<'a, [u64; 2]>, Sent)> {
        // The profiler's zones of the stages from here to the return.
        let _zones = crate::submitzones::submission();
        #[cfg(feature = "diagnostics")]
        let called = std::time::Instant::now();
        #[cfg(feature = "diagnostics")]
        crate::copystat::submission_begins();
        // Diagnostics: the phases of the submission (`crate::vmcalls`).
        let _phase = crate::vmcalls::enter(crate::vmcalls::Phase::Begin);
        // One submission at a time from preparation to copy-back: snapshots
        // and the ranges shaders write are per host copy, not per submission.
        let mut submitted = self.submitted.lock().unwrap_or_else(|e| e.into_inner());
        #[cfg(feature = "diagnostics")]
        let locked = std::time::Instant::now();
        // Another submitter may have deferred a photo since the queue's
        // check. Only title lists drain those retries in copyback::behind.
        let late = late && (own || !crate::copyback::buffers::photo_retry_pending());
        let queue = if late { queue } else { crate::queues::GRAPHICS };
        #[cfg(feature = "diagnostics")]
        let _fed = crate::heapfeed::Submitting::to(queue);
        crate::submitzones::to(crate::submitzones::Place::Plan);
        let was_working = working(true);
        submitting(1, runs.len());
        let prepare = PrepareGuard::enter();
        // Flights in the air ([`late`]): a submission that is waited for
        // settles them first, one sent ahead only if preparing it reads
        // what they write.
        if late {
            plan_card_order(runs);
        } else {
            PLANNED.with(|p| p.borrow_mut().clear());
        }
        crate::submitzones::to(crate::submitzones::Place::Blocked);
        if !late {
            self.settle(&mut submitted, WHY_SYNC);
        } else if let Some(why) = late_blocked(runs) {
            if why == WHY_READ {
                #[cfg(feature = "diagnostics")]
                let read_settle = ReadSettle::begin(runs);
                // Only until the flights that may write what is read have
                // landed: their copy-back's end, not the card's other work.
                relay_wait(why, |line| blocked_by(&line.written, &line.by_copy, runs, false).is_none());
                #[cfg(feature = "diagnostics")]
                read_settle.end();
            } else {
                self.settle(&mut submitted, why);
            }
        }
        crate::submitzones::to(crate::submitzones::Place::Sweep);
        tick();
        let behind = late && flying();
        // A quiescent sweep must precede STARTED and wait for every flight.
        // Only stamp-checked reclamation may run behind outstanding work.
        let last = LAST_FULL_SWEEP.load(Ordering::Relaxed);
        if !behind {
            {
                let _sweep = SweepGuard::enter();
                sweep();
            }
            LAST_FULL_SWEEP.store(now_ms(), Ordering::Relaxed);
            SWEEP_RECHECK_AT.store(0, Ordering::Relaxed);
        } else {
            let now = now_ms();
            let age = now.saturating_sub(last);
            let due = age > SWEEP_SETTLE_MS && now >= SWEEP_RECHECK_AT.load(Ordering::Relaxed);
            let mode = cleanup::mode();
            let gap = !due && mode == cleanup::Mode::Defer && prefer_sweep_gap() && sweep_gap(age, *submitted, || {
                // SAFETY: both host fences live for the duration of this submit.
                self.fences.each_ref().map(|f| unsafe { f.GetCompletedValue() })
            });
            if due || gap {
                let mut reason = if gap { "signalled queues" } else { "deadline" };
                let defer_until = if mode == cleanup::Mode::Incremental {
                    // This path never enters SweepGuard while flights are live.
                    // A partial pass does not move the full-sweep clock.
                    cleanup::maintain(age, &mut reason).map(|limit| last + limit)
                } else if !gap && defer_sweep(age, mode == cleanup::Mode::Defer, || {
                    reason = "no budget";
                    crate::cardmem::figures().is_some_and(|f| {
                        reason = "memory pressure";
                        f.used < f.target()
                    })
                }) {
                    Some(last + SWEEP_MAX_MS)
                } else {
                    None
                };
                if let Some(deadline) = defer_until {
                    // The submission lock serializes this decision. Probe the
                    // budget at most once a second during a deferral.
                    let next = (now + 1000).min(deadline);
                    if SWEEP_RECHECK_AT.swap(next, Ordering::Relaxed) == 0 && mode.log_decisions() {
                        tracing::info!(age_ms = age, "sweep: waiting for a natural idle point");
                    }
                } else {
                    // Several caches here still require *all* flights to have
                    // landed. A timeout never permits an in-flight sweep.
                    let waiting = std::time::Instant::now();
                    self.settle(&mut submitted, WHY_SYNC);
                    let wait_us = waiting.elapsed().as_micros() as u64;
                    if crate::hitch::enabled() {
                        crate::hitch::sweep(0, Some(wait_us));
                    }
                    #[cfg(feature = "diagnostics")]
                    {
                        READ_SETTLES[6].fetch_add(1, Ordering::Relaxed);
                        READ_SETTLES[7].fetch_add(wait_us, Ordering::Relaxed);
                    }
                    {
                        let _sweep = SweepGuard::enter();
                        sweep();
                    }
                    LAST_FULL_SWEEP.store(now_ms(), Ordering::Relaxed);
                    SWEEP_RECHECK_AT.store(0, Ordering::Relaxed);
                    if mode.log_decisions() {
                        tracing::info!(age_ms = age, wait_us, reason, "sweep: trial required a drain");
                    }
                }
            }
        }
        crate::submitzones::to(crate::submitzones::Place::Begin);
        let behind = late && flying();
        // The slots that waited for a texture's host copy, before the
        // lists that may read them run.
        crate::descriptor::make_waiting();
        // The title's freed view slots whose lists have finished go back to its pool.
        crate::slotfree::send();
        // Reclaim ended RTAS heap slots only at a GPU-idle submit point so no
        // active flight can concurrently fetch a slot being rewritten.
        if !behind {
            crate::rt::reclaim_ended();
        }
        let this_submission = prepare.publish();
        // The graphics queue's work of this submission (its sends, and its
        // lists if they run there) goes behind a compute flight the title's
        // value waits before it wait for. Otherwise it waits for compute
        // flights only where a send or the lists touch what they touch
        // ([`Host::graphics_send`], [`Host::graphics_lists`]). Compute
        // lists go behind the graphics queue's work they need, and no more
        // ([`Host::compute_lists`]).
        if queue == crate::queues::GRAPHICS {
            self.order(crate::queues::GRAPHICS, after[crate::queues::COMPUTE], crate::queues::WHY_TITLE);
        }
        let floor = self.title_ordered(queue, after);
        crate::queues::submitted(queue);
        // A title list with a wait for earlier work (its setup lists): the
        // submission goes behind everything submitted before it on both
        // host queues (on the compute queue at [`Host::compute_lists`]); on
        // its own queue the wait is the list's, recorded anew where the
        // list was submitted before with no reset ([`Host::sync_list`]).
        let setup = runs.iter().any(|r| r.repeat().syncs);
        for r in runs {
            let repeat = r.repeat();
            if repeat.again {
                crate::queues::repeated(queue, repeat.syncs, repeat.worked);
            }
        }
        if setup && queue == crate::queues::GRAPHICS {
            self.order(crate::queues::GRAPHICS, submitted[crate::queues::COMPUTE], crate::queues::WHY_SETUP);
        }
        // Uploads into title textures go ahead of the lists except where
        // a split forces them to follow the list containing its END.
        // (`object_send` drains `init_placed_rts` after `take_objects` and
        // before executing any uploads; `placed_rt_init_seq` is published only
        // after this submission's uploads and lists have executed.)
        let (mut blocked_objects, mut placed_rt_init_seq) = self.object_send(this_submission);
        // The ranges shaders write are counted for it (with the relay).
        crate::shadow::preparing(this_submission);
        let started = std::time::Instant::now();
        #[cfg(feature = "diagnostics")]
        let (lock, before) = ((locked - called).as_micros() as u64, (started - locked).as_micros() as u64);
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::Submissions, 1);
        let mut lists: Vec<Option<ID3D12CommandList>> = Vec::with_capacity(2 * runs.len());
        // Only synchronous timing needs the start of each run in `lists`.
        #[cfg(feature = "diagnostics")]
        let mut firsts = (!late && !runs.is_empty() && timing()).then(|| Vec::with_capacity(runs.len()));
        // Reuse the submitting thread's `Batch` capacity across submissions.
        thread_local! {
            static BATCH_POOL: std::cell::RefCell<Batch> = std::cell::RefCell::new(Batch::default());
        }
        let mut batch = BATCH_POOL.with(|b| std::mem::take(&mut *b.borrow_mut()));
        // The time a settle of flights takes inside this preparing: the
        // wait for the card and the copy-back have their own places on the
        // frame line (one run showed them twice, "preparing" 250 ms for 135).
        let mut settled = std::time::Duration::ZERO;
        crate::submitzones::to(crate::submitzones::Place::AskOnce);
        crate::vmcalls::set(crate::vmcalls::Phase::AskOnce);
        // One write-watch asking for everything the submission refreshes
        // (`crate::watch::ask_once`): per copy, the span of its refreshed
        // ranges.
        {
            thread_local! {
                static ASK_SCRATCH: std::cell::RefCell<(FastMap<usize, (usize, usize)>, Vec<(usize, usize)>)> =
                    std::cell::RefCell::new((FastMap::default(), Vec::new()));
            }
            ASK_SCRATCH.with(|cell| {
                let (spans, ranges) = &mut *cell.borrow_mut();
                spans.reuse();
                ranges.reuse();
                for list in runs {
                    for step in &list.deferred().copies {
                        if let Step::Refresh(shadow, address, len, _) = step
                            && !shadow.unwatched()
                        {
                            let span = spans
                                .entry(std::sync::Arc::as_ptr(shadow) as usize)
                                .or_insert((*address, *address + *len));
                            *span = (span.0.min(*address), span.1.max(*address + *len));
                        }
                    }
                }
                // The sources of steps done on the card ([`copy_late`],
                // [`refresh_late`]): whether the title wrote them under the
                // flights' writes is told by this asking.
                let mut add_span = |shadow: &std::sync::Arc<crate::shadow::Shadow>, a: usize, b: usize| {
                    if shadow.unwatched() {
                        return;
                    }
                    let span = spans.entry(std::sync::Arc::as_ptr(shadow) as usize).or_insert((a, b));
                    *span = (span.0.min(a), span.1.max(b));
                };
                PLANNED.with(|p| {
                    for planned in p.borrow().values() {
                        match planned {
                            Planned::Copy(source, _, src, len, _) => add_span(source, *src, *src + *len),
                            Planned::Refresh(pieces) => {
                                for (w, a, b) in pieces {
                                    add_span(w, *a, *b);
                                }
                            }
                            Planned::Fill(shadow, _, _, _, _, from, to) => add_span(shadow, *from, *to),
                            Planned::Wait(..) => {}
                        }
                    }
                });
                ranges.extend(spans.values().copied());
                crate::watch::ask_once(ranges);
                // Steps planned for the card whose source the title wrote under
                // the flights' writes: off the plan, and if that blocks the
                // submission now, the wait it would have had before its steps
                // (only for the flights that write what it reads), and the
                // asking again (the landing wrote title memory).
                if late && recheck_plan() && late_blocked(runs) == Some(WHY_READ) {
                    let settling = std::time::Instant::now();
                    {
                        let _phase = crate::vmcalls::enter(crate::vmcalls::Phase::RelayWait);
                        relay_wait(WHY_READ, |line| blocked_by(&line.written, &line.by_copy, runs, false).is_none());
                    }
                    let waited = settling.elapsed();
                    CARD_ORDER[7].fetch_add(waited.as_micros() as u64, Ordering::Relaxed);
                    settled += waited;
                    crate::watch::ask_once(ranges);
                }
                // Behind flights: the title wrote memory that a flight's shaders
                // may write too, and this submission refreshes it. The flights
                // are settled, and the asking made again: the copy-back wrote
                // title memory, which other copies of it must see.
                if behind && stale_under_flights(runs) {
                    let settling = std::time::Instant::now();
                    self.settle(&mut submitted, WHY_STALE);
                    settled += settling.elapsed();
                    crate::watch::ask_once(ranges);
                }
            });
        }
        crate::vmcalls::set(crate::vmcalls::Phase::Refresh);
        let mut noted = PreludeNotes::default();
        // Where groups of `lists` end ([`Host::send_groups`]), and per run
        // the group its list is in.
        let mut ends: Vec<usize> = Vec::new();
        let mut groups_of: Vec<usize> = Vec::with_capacity(runs.len());
        let any_waits = PLANNED.with(|p| p.borrow().values().any(|v| matches!(v, Planned::Wait(..))));
        for (i, list) in runs.iter().enumerate() {
            crate::submitzones::to(crate::submitzones::Place::Steps);
            // Fills of this list to be done on the CPU once the flights
            // that write their bytes have landed ([`fill_late`]): waited
            // for here, with no list's steps under way.
            if any_waits {
                let waits: Vec<(usize, usize)> = PLANNED.with(|p| {
                    p.borrow().values().filter_map(|v| match v {
                        &Planned::Wait(l, a, b) if l == i => Some((a, b)),
                        _ => None,
                    }).collect()
                });
                if !waits.is_empty() {
                    let met = |line: &Line| waits.iter().any(|&(a, b)| touches(&line.written, a, b));
                    if met(&line()) {
                        let waiting = std::time::Instant::now();
                        {
                            let _phase = crate::vmcalls::enter(crate::vmcalls::Phase::RelayWait);
                            relay_wait(WHY_READ, |line| !met(line));
                        }
                        let waited = waiting.elapsed();
                        FILL_LATE[1].fetch_add(1, Ordering::Relaxed);
                        FILL_LATE[2].fetch_add(waited.as_micros() as u64, Ordering::Relaxed);
                        settled += waited;
                    }
                }
            }
            // (Before its steps run: they empty some of what it checks.)
            let idle = !own && skip_idle_lists() && list.idle() && !crate::pix::capturing() && !timed_lists();
            list.run_deferred(&mut batch);
            crate::submitzones::to(crate::submitzones::Place::Preludes);
            #[cfg(feature = "diagnostics")]
            if let Some(firsts) = &mut firsts {
                firsts.push(lists.len());
            }
            let repeat = list.repeat();
            if repeat.again
                && repeat.syncs
                && let Some(sync) = self.sync_list(this_submission)
            {
                lists.push(Some(sync));
            }
            if let Some(prelude) = list.prelude(&mut noted) {
                lists.push(Some(prelude));
            }
            crate::cardzones::layers_before(i, queue);
            // A list given back with nothing recorded since (that of a
            // title list submitted again with no reset) is not run: its
            // allocator may have been reset since.
            if list.released() {
                crate::allocators::skipped();
            } else if idle {
                // A title list's host side into which nothing that runs was
                // recorded ([`HostList::idle`]): not run either. Its marks of
                // the card's clock were never reached.
                crate::allocators::skipped_idle();
                list.zones.reset();
            } else {
                #[cfg(feature = "diagnostics")]
                if list.untouched() {
                    crate::allocators::sent_untouched();
                }
                // Its title barriers run, in this order: the layouts they
                // leave are the textures' from here.
                let ends_split = list.layouts_submitted();
                lists.push(list.list.cast().ok());
                if ends_split && blocked_objects != 0 {
                    // Append to this queue's batch. An immediate graphics
                    // send here would overtake the still-unsubmitted END.
                    let (uploads, remaining) = crate::texevents::take_objects(
                        this_submission,
                        Some(blocked_objects),
                        crate::resource::placed_rt_enabled(),
                    );
                    blocked_objects = remaining;
                    if !uploads.is_empty() {
                        // Initialize any placed RTs whose uploads just drained
                        // before `lists` executes on the GPU.
                        if let Some(seq) = self.init_placed_rts(this_submission) {
                            placed_rt_init_seq = Some(placed_rt_init_seq.map_or(seq, |prev| prev.max(seq)));
                        }
                        noted.object_uploads = true;
                        lists.push(Some(self.object_list(this_submission, uploads, false)));
                    }
                }
            }
            // A list that ends at a bottom-of-pipe value write a queue may
            // wait for ends a group: the fence is signalled behind it, and
            // the write counts from there, not from the end of the flight.
            groups_of.push(ends.len());
            if late && list.ends_at_write() {
                ends.push(lists.len());
            }
        }
        // Copies of the textures the title reads by raw address
        // (`crate::copyback`), behind the lists that wrote them; every
        // host texture's layouts are as the lists leave them.
        if !own {
            if let Some(behind) = crate::copyback::behind(self, runs, this_submission, &mut noted.moves) {
                lists.push(Some(behind));
            }
        }
        crate::submitzones::to(crate::submitzones::Place::Flush);
        batch.flush();
        batch.refreshes.reuse();
        batch.index.reuse();
        BATCH_POOL.with(|b| *b.borrow_mut() = batch);
        crate::submitzones::to(crate::submitzones::Place::Snapshots);
        crate::watch::ask_once_end();
        crate::vmcalls::set(crate::vmcalls::Phase::Snapshot);
        // The snapshots of the ranges shaders may write, left for now
        // (`crate::shadow::take_snapshots`): the refreshes are done, the
        // lists have not gone to the card.
        {
            #[cfg(feature = "diagnostics")]
            let snapshots = std::time::Instant::now();
            crate::shadow::take_snapshots();
            #[cfg(feature = "diagnostics")]
            crate::copystat::add(crate::copystat::C::SnapshotUs, snapshots.elapsed().as_micros() as u64);
        }
        crate::vmcalls::set(crate::vmcalls::Phase::CardBefore);
        // Copies in the card's memory: what changed on their CPU side goes
        // up ahead of the lists, and a compare of what the shaders may
        // write follows them in the same submission.
        let flown = late;
        if flown && self.card_results_low() {
            let settling = std::time::Instant::now();
            self.settle(&mut submitted, WHY_RESULTS);
            settled += settling.elapsed();
        }
        // The pieces' uploads (`crate::pieces`): ahead of everything of
        // this submission.
        crate::submitzones::to(crate::submitzones::Place::PiecesSend);
        self.pieces_send(this_submission);
        // Textures of the title's events (`crate::texevents`): their copies
        // ahead of this submission's lists, then the slots the events wrote.
        crate::submitzones::to(crate::submitzones::Place::TextureSend);
        self.texture_send(this_submission);
        // Buffer objects (`crate::bufobj`, diagnostics): the lists that used
        // one while a write lock on it was open, against the lock now; and
        // the check's sweep, once a frame.
        // An object a list used under an open write lock: the title wrote
        // the bytes the list reads before it recorded the use, and the
        // close that would send them up has not come or comes later. Its
        // bytes as they are now go up ahead of this submission, as the
        // console's GPU reads them when the list runs.
        // Each object goes up once a submission however many of its lists used it: every
        // upload lands ahead of all of them and reads the same title memory.
        let mut sent_objects: FastSet<*const crate::bufobj::Object> = FastSet::default();
        for l in runs.iter() {
            // Diagnostics: the list's uses of textures against the title's
            // barriers, in the order of submission.
            #[cfg(feature = "diagnostics")]
            crate::barriers::submitted(l);
            let used = l.take_open_uses();
            for object in used.iter().filter(|o| o.in_class()) {
                if !sent_objects.insert(std::sync::Arc::as_ptr(object)) {
                    continue;
                }
                crate::bufobj::lock_event(object);
                crate::shadow::object_submitted(object);
            }
            #[cfg(feature = "diagnostics")]
            if !used.is_empty() {
                crate::bufobj::submitting(used);
            }
        }
        #[cfg(feature = "diagnostics")]
        crate::bufobj::check::sweep();
        // Taken buffers' and buffer objects' bytes
        // (`crate::shadow::owned_sends`): up ahead of everything.
        crate::submitzones::to(crate::submitzones::Place::SmallSend);
        if crate::shadow::owned_sends_waiting() {
            self.small_send(this_submission);
        }
        // The fed heap's uploads precede these lists via behind_copies
        // (copy or dedicated compute queue) or sends_signal (graphics).
        if crate::heapfeed::queued() {
            crate::heapfeed::send(self, this_submission);
        }
        // Tile mappings of reserved buffers (`crate::sparse`): the memory of
        // what the lists of this submission and later ones use, on the
        // graphics queue ahead of them.
        crate::sparse::send(self);
        crate::submitzones::to(crate::submitzones::Place::CardBefore);
        let card = self.card_before(runs, flown);
        // The compare goes in an ExecuteCommandLists call of its own
        // ([`execute`]): it reads copies as root views that an earlier list
        // of the submission may have promoted to COPY_DEST, which in the
        // same call is an invalid state (the debug layer's id 538) that
        // RDNA 2 loses the device on.
        let mut check_at = None;
        if let Some(check) = card.as_ref().and_then(|c| c.check.clone()) {
            check_at = Some(lists.len());
            lists.push(Some(check));
        }
        // Catch any placed render target lazily created during submission prep
        // before signalling sends_at or dispatching graphics/compute lists.
        if let Some(seq) = self.init_placed_rts(this_submission) {
            placed_rt_init_seq = Some(placed_rt_init_seq.map_or(seq, |prev| prev.max(seq)));
        }
        self.sends_signal(&mut submitted, late);
        let prepared = std::time::Instant::now();
        // What the lists touch, kept with the flight for the other queue's
        // work while they may run; the lists behind the other queue's
        // flights they need. (Every signal of a host queue is made under the
        // submission lock: the next on `queue` is this submission's first.)
        let touch = late.then(|| Box::new(Touch::of(runs, card.as_ref(), &noted, submitted[queue])));
        if let Some(t) = &touch {
            if queue == crate::queues::GRAPHICS {
                self.graphics_lists(t, floor);
            } else {
                self.compute_lists(t, after[crate::queues::GRAPHICS], floor, setup);
            }
        }
        if late {
            crate::submitzones::to(crate::submitzones::Place::Execute);
            let signalled = crate::submitzones::host(|| {
                // The compute queue's lists and the relay's fetch go to the
                // queues one at a time ([`Host::behind_fetch`]).
                let _order = (queue == crate::queues::COMPUTE).then(|| {
                    let order = QUEUE_ORDER.lock().unwrap_or_else(|e| e.into_inner());
                    self.behind_fetch();
                    order
                });
                // A group that would end with the submission's last list
                // is the submission itself.
                ends.retain(|&end| end < lists.len());
                // Behind every copy the copy queue was sent so far, whichever
                // thread queued it: the lists may read what any of them
                // copies.
                self.behind_copies(queue);
                self.send_groups(&mut submitted, queue, &lists, &ends, check_at)
            });
            self.card_sent(queue);
            crate::submitzones::to(crate::submitzones::Place::After);
            let (marks, fence) = match signalled {
                Ok(sent) => sent,
                Err(e) => fail(format_args!("a submission sent ahead could not be followed by a signal ({e})")),
            };
            if let Some(seq) = placed_rt_init_seq {
                PENDING_PLACED_RT_INITS.mark_submitted(seq);
            }
            if queue == crate::queues::COMPUTE && noted.object_uploads {
                // Order subsequent GRAPHICS queue work (including Host::present /
                // run_own for FSR and Streamline) behind inline split-unblocked
                // uploads executed on COMPUTE before releasing in-flight markers.
                self.order(crate::queues::GRAPHICS, fence, crate::queues::WHY_SEND);
            }
            if crate::resource::placed_rt_enabled() {
                crate::texevents::clear_in_flight_objects(this_submission);
            }
            let back = declared_writes(runs);
            let closed = closed_ranges(runs);
            let mut backs = Vec::new();
            let mut writes = Vec::new();
            for (list, &group) in runs.iter().zip(&groups_of) {
                let deferred = list.deferred();
                for &(_, at, [row, rows, pitch]) in &deferred.backs {
                    if row > 0 && rows > 0 {
                        let span = (rows - 1).saturating_mul(pitch).saturating_add(row);
                        backs.push((at, at.saturating_add(span)));
                    }
                }
                // Each write counts from the signal behind its list's group.
                let mark = marks.get(group).copied().unwrap_or(fence);
                writes.extend(deferred.writes.iter().map(|&(at, what, bytes)| (at, what, bytes, mark)));
            }
            SUBMISSION_US[0].fetch_add((prepared - started).saturating_sub(settled).as_micros() as u64, Ordering::Relaxed);
            submitting(0, 0);
            #[cfg(feature = "diagnostics")]
            crate::copystat::submission_ends(lock, before);
            let sent = Sent {
                number: this_submission,
                queue,
                fence,
                card,
                back,
                closed,
                backs,
                writes,
                touch,
                layers: crate::cardzones::layers_sent(runs.len(), queue),
                sent_at: crate::cardzones::sent_at(),
                submitted_at: prepared,
            };
            working(was_working);
            return Some((submitted, sent));
        }
        // Diagnostics: each list on its own, timed (`LARP_GPU_TIMING`). Keep a
        // single empty group when there are no runs so `behind_copies` still
        // signals and waits on the graphics fence before publishing `FINISHED`.
        #[cfg(feature = "diagnostics")]
        let timed_groups = firsts.is_some();
        #[cfg(feature = "diagnostics")]
        let groups: Vec<(usize, &[Option<ID3D12CommandList>])> = if let Some(firsts) = firsts {
            firsts
                .iter()
                .zip(firsts.iter().skip(1).chain([&lists.len()]))
                .map(|(&a, &b)| (a, &lists[a..b]))
                .collect()
        } else {
            vec![(0, &lists[..])]
        };
        #[cfg(not(feature = "diagnostics"))]
        let groups = [(0, &lists[..])];
        let active = SyncRuns::publish(runs);
        crate::submitzones::to(crate::submitzones::Place::Sync);
        submitting(2, runs.len());
        crate::vmcalls::set(crate::vmcalls::Phase::Card);
        // Behind every copy the copy queue was sent so far, as above.
        self.behind_copies(crate::queues::GRAPHICS);
        for (i, &(start, group)) in groups.iter().enumerate() {
            let _zone = larp_tracy::zone!("synchronous submission: run and wait");
            let started = std::time::Instant::now();
            // SAFETY: closed lists; the fence and event are ours.
            unsafe {
                let own = check_at.and_then(|at| at.checked_sub(start));
                let waited = self.send_lists(&mut submitted, crate::queues::GRAPHICS, group, own).and_then(|value| {
                    self.card_sent(crate::queues::GRAPHICS);
                    self.fences[crate::queues::GRAPHICS].SetEventOnCompletion(value, self.event)
                });
                match waited {
                    Ok(()) => {
                        working(false);
                        #[cfg(feature = "diagnostics")]
                        let _waiting = crate::submitzones::within(crate::submitzones::Kind::Landings);
                        // A submission the card has not finished in 5 s is
                        // named with what it holds, then waited for as
                        // before: a title that waits on it gives up
                        // (the title's watchdog after about 30 s)
                        // and nothing said which lists were on the card.
                        #[cfg(feature = "diagnostics")]
                        match wait_card_bounded(
                            5,
                            |_| WaitSlice::from_win32(WaitForSingleObject(self.event, 1_000)),
                            device_removed,
                            |_| {},
                        ) {
                            CardWaitOutcome::Signaled | CardWaitOutcome::CompletedWithoutEvent(_) => {}
                            CardWaitOutcome::DeviceRemoved => {
                                log_release_wait_fences("a host submission", "card wait: host GPU device removed; fence snapshot");
                                fail_sync(runs, format_args!("host GPU device removed while a host submission waited for the card"));
                            }
                            CardWaitOutcome::WaitFailed(code) => {
                                log_release_wait_fences("a host submission", "card wait: WaitForSingleObject failed; fence snapshot");
                                fail_sync(runs, format_args!(
                                    "WaitForSingleObject failed (status {code:#x}) while a host submission waited for the card"
                                ));
                            }
                            CardWaitOutcome::LongWait => {
                                let held = if timed_groups { &runs[i..=i] } else { &runs[..] };
                                tracing::warn!(lists = held.len(), submission = this_submission, "host submission: not finished after 5 s; its lists follow");
                                for (n, run) in held.iter().enumerate() {
                                    let pipelines = run.pipelines.lock().unwrap_or_else(|e| e.into_inner()).clone();
                                    let notes = run.notes.lock().unwrap_or_else(|e| e.into_inner());
                                    tracing::warn!("  unfinished list {n}: {} commands, pipelines {pipelines:?}", notes.len());
                                    // (all of them: the one the card stopped in may be the
                                    // list's first, as vkd3d-proton's breadcrumbs showed)
                                    for note in notes.iter().take(400) {
                                        tracing::warn!("  unfinished list {n} command: {}", note.0.chars().take(6000).collect::<String>());
                                    }
                                }
                                wait_long(self.event, "a host submission", runs);
                                tracing::warn!(ms = started.elapsed().as_millis(), submission = this_submission, "host submission: finished after all");
                            }
                        }
                        #[cfg(not(feature = "diagnostics"))]
                        {
                            let _waiting = crate::submitzones::within(crate::submitzones::Kind::Landings);
                            wait_long(self.event, "a host submission", runs);
                        }
                        stood(started);
                        working(true);
                    }
                    // Not sent, or sent and not waited for: what follows
                    // counts this submission finished, and what it retired
                    // is freed on that count, under lists that may run.
                    Err(e) => fail_sync(runs, format_args!("a synchronous submission could not be sent and waited for ({e})")),
                }
            }
            // With timing on each group is one of `runs` (and the compare
            // of copies in the card's memory, with the last): every
            // command's time on the card goes to the sums by pipeline.
            #[cfg(feature = "diagnostics")]
            if timed_groups {
                // SAFETY: a plain query.
                let frequency = unsafe { self.queues[crate::queues::GRAPHICS].GetTimestampFrequency() }.unwrap_or(1);
                let mut timed = 0.0;
                for (ms, op) in runs[i].slowest(frequency, usize::MAX) {
                    timed += ms;
                    crate::copystat::command_took(&op, ms);
                }
                // What the wait took past the timed commands.
                use crate::copystat::C;
                let outside = (started.elapsed().as_secs_f64() * 1e3 - timed).max(0.0);
                crate::copystat::add(C::TimedGroups, 1);
                crate::copystat::add(if i == 0 { C::TimedOutsideFirstUs } else { C::TimedOutsideUs }, (outside * 1e3) as u64);
                let notes = runs[i].notes.lock().unwrap_or_else(|e| e.into_inner()).len();
                crate::copystat::add(C::UntimedCommands, notes.saturating_sub(STAMPS as usize - 1) as u64);
            }
            // A submission of one list was never named here (`groups.len()
            // > 1` was the test): the two 50 ms lists of the gameplay
            // frame, each a submission of its own, printed nothing.
            #[cfg(feature = "diagnostics")]
            if timed_groups && started.elapsed() > std::time::Duration::from_millis(50) {
                // SAFETY: a plain query.
                let frequency = unsafe { self.queues[crate::queues::GRAPHICS].GetTimestampFrequency() }.unwrap_or(1);
                let commands = runs[i].notes.lock().unwrap_or_else(|e| e.into_inner()).len();
                tracing::debug!(ms = started.elapsed().as_millis(), commands, "host lists: a slow one (timing run)");
                for (ms, op) in runs[i].slowest(frequency, 6) {
                    tracing::debug!("  slow list command, {ms:.1} ms: {op}");
                }
            }
            let _ = (i, started);
        }
        crate::cardzones::layers_unread();
        if let Some(seq) = placed_rt_init_seq {
            PENDING_PLACED_RT_INITS.mark_submitted(seq);
        }
        if crate::resource::placed_rt_enabled() {
            crate::texevents::clear_in_flight_objects(this_submission);
        }
        FINISHED.store(this_submission, Ordering::Release);
        let gpu = prepared.elapsed();
        SUBMISSION_US[0].fetch_add((prepared - started).as_micros() as u64, Ordering::Relaxed);
        SUBMISSION_US[1].fetch_add(gpu.as_micros() as u64, Ordering::Relaxed);
        #[cfg(feature = "diagnostics")]
        crate::copystat::card_waited(gpu.as_micros() as u64, || {
            let pipelines: std::collections::BTreeSet<String> = runs
                .iter()
                .flat_map(|l| l.pipelines.lock().unwrap_or_else(|e| e.into_inner()).clone())
                .collect();
            let text = format!("{} lists, pipelines {pipelines:?}", runs.len());
            text.chars().take(1200).collect()
        });
        // The host resets a device whose submission runs for about 2 s.
        if gpu > std::time::Duration::from_millis(250) {
            let pipelines: std::collections::BTreeSet<String> = runs
                .iter()
                .flat_map(|l| l.pipelines.lock().unwrap_or_else(|e| e.into_inner()).clone())
                .collect();
            tracing::warn!(ms = gpu.as_millis(), lists = runs.len(), ?pipelines, "host submission: slow, over 250 ms");
        }
        // SAFETY: a plain query.
        if unsafe { self.device.GetDeviceRemovedReason() }.is_err() {
            fail_sync(runs, format_args!("host GPU device removed after a submission of {} lists", runs.len()));
        }
        drop(active);
        submitting(3, runs.len());
        crate::vmcalls::set(crate::vmcalls::Phase::Back);
        // What shaders wrote goes back before the bottom-of-pipe writes,
        // which tell the title the GPU is done; each range once per
        // submission, however many dispatches declared it (the world's
        // passes declare the same big ranges dozens of times).
        let copying = std::time::Instant::now();
        // For copies in the card's memory the compare has run there: the
        // pieces that differ are fetched and merged.
        if let Some(card) = &card {
            self.card_back(card, &mut submitted, &mut FastSet::default());
        }
        let back = declared_writes(runs);
        hand_back(&back);
        if let Some(card) = card {
            self.card_done(card);
        }
        #[cfg(feature = "diagnostics")]
        if !back.is_empty() {
            crate::copystat::add(crate::copystat::C::BackSubmissions, 1);
        }
        // Nothing of this submission goes back to the title: no range of
        // shader writes, no value written when it is done. The wait for
        // such a one is only for order and for what the card still holds.
        #[cfg(feature = "diagnostics")]
        if back.is_empty() && runs.iter().all(|l| l.deferred().writes.is_empty()) {
            use crate::copystat::{C, add};
            add(C::NothingBack, 1);
            add(C::NothingBackUs, gpu.as_micros() as u64);
        }
        COPY_BACK[0].fetch_add(copying.elapsed().as_micros() as u64, Ordering::Relaxed);
        for list in runs {
            // Read backs first: a value written at the bottom of the pipe
            // may be what tells the title that they are there.
            read_backs(list);
            for &(at, what, bytes) in &list.deferred().writes {
                what.write(at as *mut u8, bytes);
            }
        }
        self.log_messages();
        submitting(0, 0);
        #[cfg(feature = "diagnostics")]
        crate::copystat::submission_ends(lock, before);
        // With the relay: nothing is in the air now, so no fetch still to
        // be merged is older than the sends to card copies so far, and
        // their notes can go.
        if crate::host::late() {
            crate::shadow::relay_fetched(*QUEUE_ORDER.lock().unwrap_or_else(|e| e.into_inner()));
        }
        // What waited for this submission goes once the submission lock is
        // let go (the drops need no lock of ours, and no other submission
        // need wait for them), and still before the caller hears that the
        // submission is done. Restore `WORKING` before dropping `submitted` so
        // the next submitter cannot inherit `true` and leave `submit_working()`
        // permanently stuck on.
        working(was_working);
        drop(submitted);
        bury(this_submission);
        None
    }

    /// [`Host::removal_data`] for a thread that finds device removal outside a
    /// submission ([`fail`], [`end_if_removed`]): matches stopped command lists
    /// against flights still in `LINE` without blocking if another thread holds
    /// `LINE` (adapted from `Androtim/MiniXS` `398c650` / `#566`, GPL-3.0-or-later).
    fn removal_data_in_line(&self) -> String {
        let line = match LINE.try_lock() {
            Ok(line) => Some(line),
            Err(std::sync::TryLockError::Poisoned(e)) => Some(e.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => None,
        };
        let flights = line.as_deref().map(flights_of).unwrap_or_default();
        let runs: Vec<_> = flights
            .iter()
            .flat_map(|f| f.order.iter().filter_map(|&i| f.lists.get(i).map(|l| l.host().dred_run())))
            .collect();
        self.removal_data(&runs)
    }

    /// With `LARP_D3D12_DRED`: the faulting address and the allocations
    /// it lies in (by the names we give them) or the title memory copy just
    /// below it; for each list that did not finish, the command it stopped
    /// at and what the draws and dispatches in flight there run (the whole
    /// command in a diagnostics build, the program in one without; or, in
    /// lists that never started, the pipelines they bind).
    fn removal_data(&self, runs: &[DredRun]) -> String {
        let Ok(dred) = self.device.cast::<ID3D12DeviceRemovedExtendedData1>() else {
            // vkd3d-proton has only the settings, as stubs: no data.
            return if dred_on() { "; no device-removed data from this D3D12".to_owned() } else { String::new() };
        };
        let mut text = String::new();
        let mut fault_va = None;
        // SAFETY: the outputs are the runtime's, valid while the device
        // lives; nodes are walked as linked, histories have their counts.
        unsafe {
            if let Ok(fault) = dred.GetPageFaultAllocationOutput1()
                && fault.PageFaultVA != 0
            {
                let va = fault.PageFaultVA;
                fault_va = Some(va);
                text.push_str(&format!("; page fault at {va:#x}"));
                for (what, head) in [
                    ("inside", fault.pHeadExistingAllocationNode),
                    ("inside freed", fault.pHeadRecentFreedAllocationNode),
                ] {
                    let mut names = Vec::new();
                    let mut node = head;
                    while let Some(n) = node.as_ref()
                        && names.len() < 8
                    {
                        let name = if n.ObjectNameW.is_null() {
                            "unnamed".to_owned()
                        } else {
                            n.ObjectNameW.to_string().unwrap_or_default()
                        };
                        names.push(format!("{name} (type {})", n.AllocationType.0));
                        node = n.pNext;
                    }
                    if !names.is_empty() {
                        text.push_str(&format!("; {what} {names:?}"));
                    }
                }
                text.push_str(&crate::shadow::near(va));
                text.push_str(&crate::descriptor::host::near_heaps(va));
            }
            // The plain output: the extended one (with marker texts) came
            // back without stopped lists on this host.
            let crumbs = match dred.GetAutoBreadcrumbsOutput() {
                Ok(crumbs) => crumbs,
                Err(e) => {
                    text.push_str(&format!("; no breadcrumbs ({e})"));
                    return text;
                }
            };
            // Every list's progress (done/count), in the runtime's order.
            let mut progress = Vec::new();
            let mut node = crumbs.pHeadAutoBreadcrumbNode;
            while let Some(p) = node.as_ref() {
                let done = p.pLastBreadcrumbValue.as_ref().copied().unwrap_or(0);
                let ours = p.pCommandList.as_ref().map(|l| l.as_raw() as usize);
                let index = runs.iter().position(|r| Some(r.list) == ours);
                progress.push(format!("{done}/{} {index:?}", p.BreadcrumbCount));
                node = p.pNext;
            }
            text.push_str(&format!("; breadcrumbs (done/count, list) {progress:?}"));
            let mut plain = crumbs.pHeadAutoBreadcrumbNode;
            while let Some(p) = plain.as_ref() {
                let done = p.pLastBreadcrumbValue.as_ref().copied().unwrap_or(0);
                if done < p.BreadcrumbCount && !p.pCommandHistory.is_null() {
                    let history =
                        std::slice::from_raw_parts(p.pCommandHistory, p.BreadcrumbCount as usize);
                    text.push_str(&format!(
                        "; a list stopped at command {done} of {} (op {})",
                        p.BreadcrumbCount, history[done as usize].0
                    ));
                    let list = p.pCommandList.as_ref().map(|l| l.as_raw() as usize);
                    let run = runs.iter().find(|r| Some(r.list) == list);
                    // The k-th marker command is the k-th note.
                    let markers: Vec<(u32, String)> = run.map_or_else(Vec::new, |r| {
                        let notes = r.notes.lock().unwrap_or_else(|e| e.into_inner());
                        history
                            .iter()
                            .enumerate()
                            .filter(|(_, op)| **op == D3D12_AUTO_BREADCRUMB_OP_SETMARKER)
                            .zip(notes.iter())
                            .map(|((at, _), (note, range))| {
                                let place = fault_va.zip(*range).map(|(va, r)| fault_in(va, r));
                                (at as u32, format!("{note}{}", place.unwrap_or_default()))
                            })
                            .collect()
                    });
                    if done > 0 {
                        text.push_str(&in_flight(history, &markers, done as usize));
                    } else if let Some(r) = run {
                        let pipelines = r.pipelines.lock().unwrap_or_else(|e| e.into_inner());
                        text.push_str(&format!(", its pipelines {pipelines:?}"));
                    }
                }
                plain = p.pNext;
            }
        }
        text
    }

    /// Moves the debug layer's messages into our log; returns the first
    /// error among them.
    pub(crate) fn log_messages(&self) -> Option<String> {
        let Some(queue) = &self.messages else {
            return None;
        };
        let mut first_error = None;
        // SAFETY: each message is read into a buffer of the size the queue
        // reports, then the queue is emptied.
        unsafe {
            for i in 0..queue.GetNumStoredMessages() {
                let mut size = 0;
                if queue.GetMessage(i, None, &mut size).is_err() || size == 0 {
                    continue;
                }
                let mut buffer = vec![0u64; size.div_ceil(8)];
                let message = buffer.as_mut_ptr().cast::<D3D12_MESSAGE>();
                if queue.GetMessage(i, Some(message), &mut size).is_ok() {
                    let m = &*message;
                    let text = std::slice::from_raw_parts(m.pDescription, m.DescriptionByteLength);
                    let text = String::from_utf8_lossy(text);
                    let text = text.trim_end_matches('\0');
                    tracing::warn!(id = m.ID.0, severity = m.Severity.0, "D3D12 debug layer: {text}");
                    if m.Severity.0 <= D3D12_MESSAGE_SEVERITY_ERROR.0 && first_error.is_none() {
                        first_error = Some(text.to_owned());
                    }
                }
            }
            queue.ClearStoredMessages();
        }
        first_error
    }

    /// This thread's own view heaps ([`TargetViews`]): the start of each,
    /// render target and depth.
    fn target_views(&self) -> (D3D12_CPU_DESCRIPTOR_HANDLE, D3D12_CPU_DESCRIPTOR_HANDLE) {
        TARGET_VIEWS.with(|views| {
            let views = views.get_or_init(|| {
                let heap = |kind, count| {
                    // SAFETY: a plain creation on our device.
                    unsafe {
                        self.device.CreateDescriptorHeap::<ID3D12DescriptorHeap>(&D3D12_DESCRIPTOR_HEAP_DESC {
                            Type: kind,
                            NumDescriptors: count,
                            ..Default::default()
                        })
                    }
                    .unwrap_or_else(|e| fail(format_args!("no heap for a thread's target views ({e})")))
                };
                TargetViews {
                    rtvs: heap(D3D12_DESCRIPTOR_HEAP_TYPE_RTV, TARGET_SLOTS),
                    dsvs: heap(D3D12_DESCRIPTOR_HEAP_TYPE_DSV, 1),
                }
            });
            // SAFETY: plain queries of live heaps.
            unsafe { (views.rtvs.GetCPUDescriptorHandleForHeapStart(), views.dsvs.GetCPUDescriptorHandleForHeapStart()) }
        })
    }

    /// Pre-allocated 2-slot CPU RTV handle reserved at `Host::new` for boot
    /// clears (`slot` `0` = Host presenter, `1` = FG presenter), avoiding lazy
    /// RTV/DSV descriptor heap allocation on the presenting thread.
    pub(crate) fn boot_clear_rtv(
        &self,
        resource: &ID3D12Resource,
        desc: Option<&D3D12_RENDER_TARGET_VIEW_DESC>,
        slot: usize,
    ) -> Option<D3D12_CPU_DESCRIPTOR_HANDLE> {
        let heap = self.boot_clear_rtv.as_ref()?;
        let slot = slot.min(1);
        // SAFETY: pre-allocated 2-slot CPU RTV heap; each presenter uses its own slot.
        unsafe {
            let handle = D3D12_CPU_DESCRIPTOR_HANDLE {
                ptr: heap.GetCPUDescriptorHandleForHeapStart().ptr + slot * self.rtv_size as usize,
            };
            self.device.CreateRenderTargetView(resource, desc.map(|d| d as *const _), handle);
            Some(handle)
        }
    }

    /// A host render target view of `resource` in this thread's render
    /// target slot `slot` (below [`TARGET_SLOTS`]), valid until it is
    /// recorded or this thread makes another view at that slot
    /// ([`TargetViews`]).
    pub(crate) fn rtv(
        &self,
        slot: u32,
        resource: Option<&ID3D12Resource>,
        desc: Option<&D3D12_RENDER_TARGET_VIEW_DESC>,
    ) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        debug_assert!(slot < TARGET_SLOTS, "render target slot {slot}");
        // (A list binds no more targets than there are slots.)
        let slot = slot % TARGET_SLOTS;
        // A view of a mip or slice the host texture does not have is a
        // typed null view instead (`descriptor::host::in_texture`: a render
        // target view's description is laid out as an unordered access
        // view's): the host would draw into memory that is not the
        // texture's.
        let resource = match (resource, desc) {
            (Some(texture), Some(d))
                if !crate::descriptor::host::in_texture(
                    texture,
                    &crate::descriptor::host::view_words(d),
                    2,
                    true,
                ) =>
            {
                None
            }
            _ => resource,
        };
        // SAFETY: a slot of this thread's heap and a live resource, or none
        // with a description (a typed null view).
        unsafe {
            let mut handle = self.target_views().0;
            handle.ptr += (slot * self.rtv_size) as usize;
            self.device
                .CreateRenderTargetView(resource, desc.map(|d| d as *const _), handle);
            handle
        }
    }

    /// A host depth view of `resource` in this thread's depth slot, valid
    /// until it is recorded or this thread makes another depth view
    /// ([`TargetViews`]).
    pub(crate) fn dsv(
        &self,
        resource: &ID3D12Resource,
        desc: Option<&D3D12_DEPTH_STENCIL_VIEW_DESC>,
    ) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        // SAFETY: this thread's depth slot and a live resource.
        unsafe {
            let handle = self.target_views().1;
            self.device
                .CreateDepthStencilView(resource, desc.map(|d| d as *const _), handle);
            handle
        }
    }
}

impl HostList {
    /// The timestamp heap and its read-back buffer (diagnostics, timing on).
    #[cfg(feature = "diagnostics")]
    fn stamps(&self) -> Option<&(ID3D12QueryHeap, ID3D12Resource)> {
        if !timing() {
            return None;
        }
        self.stamps
            .get_or_init(|| {
                let device = &host()?.device;
                let mut heap: Option<ID3D12QueryHeap> = None;
                let mut back: Option<ID3D12Resource> = None;
                let readback = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_READBACK, ..Default::default() };
                let desc = D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                    Width: u64::from(STAMPS) * 8,
                    Height: 1,
                    DepthOrArraySize: 1,
                    MipLevels: 1,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                    ..Default::default()
                };
                // SAFETY: plain object creation.
                unsafe {
                    device
                        .CreateQueryHeap(
                            &D3D12_QUERY_HEAP_DESC { Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP, Count: STAMPS, NodeMask: 0 },
                            &mut heap,
                        )
                        .ok()?;
                    device
                        .CreateCommittedResource(
                            &readback,
                            D3D12_HEAP_FLAG_NONE,
                            &desc,
                            D3D12_RESOURCE_STATE_COPY_DEST,
                            None,
                            &mut back,
                        )
                        .ok()?;
                }
                crate::hostmem::committed(Pool::Diagnostics, &readback, back.as_ref()?);
                Some((heap?, back?))
            })
            .as_ref()
    }

    /// The noted commands that took longest on the GPU, longest first, as
    /// (milliseconds, text) (diagnostics, timing on, after the list ran).
    #[cfg(feature = "diagnostics")]
    fn slowest(&self, frequency: u64, n: usize) -> Vec<(f64, String)> {
        let notes = self.notes.lock().unwrap_or_else(|e| e.into_inner());
        let (Some((_, back)), count) = (self.stamps(), notes.len().min(STAMPS as usize - 1)) else {
            return Vec::new();
        };
        let mut data = std::ptr::null_mut();
        let range = D3D12_RANGE { Begin: 0, End: (count + 1) * 8 };
        // SAFETY: a read-back buffer the finished list resolved into.
        let stamps: Vec<u64> = unsafe {
            if back.Map(0, Some(&range), Some(&mut data)).is_err() {
                return Vec::new();
            }
            let s = std::slice::from_raw_parts(data.cast::<u64>(), count + 1).to_vec();
            back.Unmap(0, None);
            s
        };
        let mut times: Vec<(f64, String)> = (0..count)
            .map(|i| {
                let ticks = stamps[i + 1].saturating_sub(stamps[i]);
                // The head, and the placements the note ends with (`{mem
                // ...}`, which the sums by placement read): a dispatch's
                // note runs to thousands of characters, and cut at 300
                // those sums saw only the shortest notes.
                let full = &notes[i].0;
                let mut text: String = full.chars().take(300).collect();
                if text.len() < full.len()
                    && let Some(at) = full.rfind(" {mem ")
                {
                    text.push_str(&full[at..]);
                }
                (ticks as f64 * 1e3 / frequency.max(1) as f64, text)
            })
            .collect();
        times.sort_by(|a, b| b.0.total_cmp(&a.0));
        times.truncate(n);
        times
    }

    pub(crate) fn close(&self) {
        crate::query::close(self);
        self.card_budget_out();
        // The fills held for the close (`crate::fillclose`), on the thread
        // that closes the list.
        self.deferred().at_close.run(true);
        // After everything else the list records.
        self.own_back();
        crate::cardzones::close(self);
        #[cfg(feature = "diagnostics")]
        if let Some((heap, back)) = self.stamps() {
            let count = (self.notes.lock().unwrap_or_else(|e| e.into_inner()).len() as u32).min(STAMPS - 1);
            // SAFETY: an open list, our heap and read-back buffer.
            unsafe {
                self.list.EndQuery(heap, D3D12_QUERY_TYPE_TIMESTAMP, count);
                self.list.ResolveQueryData(heap, D3D12_QUERY_TYPE_TIMESTAMP, 0, count + 1, back, 0);
            }
        }
        // SAFETY: our list.
        if let Err(e) = unsafe { self.list.Close() } {
            fail(format_args!(
                "a host command list did not close ({e}): a command recorded into it was invalid"
            ));
        }
        self.closed_side(LEASE_LIST);
    }

    /// Opens the list for recording on one of this thread's allocators,
    /// with nothing of its last recording kept. Only after the list's last
    /// submission finished (a host list is submitted again only after
    /// that), and with the list closed.
    pub(crate) fn reset(&self) {
        #[cfg(feature = "diagnostics")]
        let started = std::time::Instant::now();
        self.clear();
        self.open();
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::ResetNs, started.elapsed().as_nanos() as u64);
    }

    /// [`HostList::reset`] for a list given back ([`HostList::release`]) or
    /// with nothing recorded since: it is opened, and holds nothing of what
    /// it held before.
    pub(crate) fn open(&self) {
        if let Err(e) = self.open_side(LEASE_LIST, &self.list) {
            fail(format_args!("a host command list did not reset ({e})"));
        }
    }

    /// Once the list's last submission finished, with the list closed: what
    /// it kept for its commands goes, as at [`HostList::reset`], and its
    /// recording, its prelude's and its list behind's give their
    /// allocators back. It stays closed and holds nothing to run
    /// ([`HostList::released`]) until it is opened again.
    pub(crate) fn release(&self) {
        self.clear();
        *self.leases.lock().unwrap_or_else(|e| e.into_inner()) = [None, None, None];
    }

    /// Whether the list was given back ([`HostList::release`]) and not
    /// opened since: it holds nothing, and its allocator may have been
    /// reset, so it is not to be run.
    pub(crate) fn released(&self) -> bool {
        self.leases.lock().unwrap_or_else(|e| e.into_inner())[LEASE_LIST].is_none()
    }

    /// Opens `list` (this list, its prelude or its list behind: `side`, a
    /// place in [`HostList::leases`]) on one of this thread's allocators;
    /// the side's last recording gives its allocator back first. Only once
    /// the side's last submission has finished.
    fn open_side(&self, side: usize, list: &ID3D12GraphicsCommandList) -> windows::core::Result<()> {
        let mut leases = self.leases.lock().unwrap_or_else(|e| e.into_inner());
        leases[side] = None;
        let lease = crate::submitzones::host(|| crate::allocators::open(crate::allocators::DIRECT, list))?;
        leases[side] = Some(lease);
        Ok(())
    }

    /// The side `side` was closed ([`HostList::open_side`]).
    fn closed_side(&self, side: usize) {
        if let Some(lease) = &self.leases.lock().unwrap_or_else(|e| e.into_inner())[side] {
            lease.closed();
        }
    }

    /// What the list kept for its last recording goes. Only after the
    /// list's last submission finished.
    fn clear(&self) {
        self._alive.used();
        self.id.store(fresh_id(), Ordering::Relaxed);
        {
            let mut deferred = self.deferred();
            deferred.clear();
            for held in &self.held_lately {
                held.store(0, Ordering::Relaxed);
            }
        }
        #[cfg(feature = "diagnostics")]
        crate::texlevels::reset(std::ptr::from_ref(self) as usize);
        crate::query::reset(self);
        self.zones.reset();
        self.named.lock().unwrap_or_else(|e| e.into_inner()).clear();
        {
            let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            entries.earlier.clear();
            entries.here.clear();
            entries.ends_split = false;
        }
        self.away.lock().unwrap_or_else(|e| e.into_inner()).clear();
        self.twins.lock().unwrap_or_else(|e| e.into_inner()).clear();
        self.pass_state.store(false, Ordering::Relaxed);
        self.barrier.store(false, Ordering::Relaxed);
        self.pipelines.lock().unwrap_or_else(|e| e.into_inner()).clear();
        self.card_reads.lock().unwrap_or_else(|e| e.into_inner()).clear();
        self.card_fills.lock().unwrap_or_else(|e| e.into_inner()).clear();
        self.card_declared.lock().unwrap_or_else(|e| e.into_inner()).clear();
        self.card_closed.lock().unwrap_or_else(|e| e.into_inner()).clear();
        self.repeat.store(0, Ordering::Relaxed);
        if let Some(c) = self.card_constants.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            // Every submission of the list has run: the buffer is free, and
            // in the common state again.
            (c.1, c.2) = (0, false);
        }
        self.notes.lock().unwrap_or_else(|e| e.into_inner()).clear();
        {
            let mut scratch = self.scratch.lock().unwrap_or_else(|e| e.into_inner());
            (scratch.current, scratch.used) = (0, 0);
            // Every submission of the list has run: nothing reads its
            // scratch memory any more, and the next list to ask takes it.
            give_chunks(std::mem::take(&mut scratch.chunks));
        }
    }

    /// A draw into or a clear of title render target `resource` writes it:
    /// if it is the phone camera's photo target, the list schedules its
    /// copy back into title memory when it closes ([`crate::copyback`]).
    /// Unlike a shader's write through unordered access, this does not
    /// depend on the texture's bind flags naming render-target use: the
    /// shape alone identifies the target, as on the console.
    pub(crate) fn render_target_written(&self, resource: crate::object::This) {
        if !crate::copyback::render_target_wanted(resource) {
            return;
        }
        let Some((copy, _)) = crate::resource::host_side(resource) else {
            return;
        };
        crate::copyback::buffers::note_phone_photo(resource, &copy);
        crate::copyback::buffers::note_photo_write(resource as usize);
        self.deferred().wrote.entry(resource as usize).or_insert(copy);
    }

    /// A command of the title's about to be recorded uses title texture
    /// `resource`, host copy `copy`, in a way that needs legacy state
    /// `wanted` (a target, a depth target read or written, a shader's read
    /// or unordered access, a copy's or resolve's side). The list records
    /// no layout change for it: the title's barriers have the texture in a
    /// layout that holds the use (`crate::barriers`; diagnostics count a
    /// use they do not, `crate::barriers::used`). Noted: that the list
    /// names the texture and whether it writes it ([`Touch`]), and a write
    /// for the copy back (`crate::copyback`). A texture of the layer's own
    /// (an object at a loaded handle) is moved for the use
    /// ([`HostList::own_use`]).
    ///
    /// Whether the use is another than the list's last of the texture: a
    /// write after a read or another write, a read after a write, or the
    /// first ([`Named::last`]).
    #[cfg_attr(feature = "diagnostics", track_caller)]
    pub(crate) fn uses(&self, resource: crate::object::This, copy: &std::sync::Arc<crate::resource::HostTexture>, wanted: u32) -> bool {
        let legal = legal_for(copy.flags(), wanted);
        if copy.rest().is_some() {
            self.own_use(copy, wanted);
        }
        // A draw into the phone-camera photo target writes it even where
        // the texture's bind flags do not name render-target use: its shape
        // identifies it, as on the console.
        const RENDER_TARGET: u32 = 0x4;
        let target = wanted & RENDER_TARGET != 0;
        let written = crate::copyback::writes(legal);
        let photo = (target || written) && crate::copyback::render_target_wanted(resource);
        let phone_photo = target && photo;
        if phone_photo {
            crate::copyback::buffers::note_phone_photo(resource, copy);
        }
        if written || phone_photo {
            // A write of the photo target is said by its address while the
            // resource is live: the submission that carries it is found by
            // that address later (`crate::copyback::photo_needs_sync`).
            if photo {
                crate::copyback::buffers::note_photo_write(resource as usize);
            }
            self.deferred().wrote.entry(resource as usize).or_insert_with(|| copy.clone());
            // Diagnostics: a GPU writer of a texture whose lock writes go
            // into its host copy (`crate::texevents` `lock_written`).
            #[cfg(feature = "diagnostics")]
            copy.note_list_write();
        }
        // (By what the title asks: unordered access to a depth texture,
        // which its host copy's flags do not allow, writes its twin.)
        let write = wanted & WRITE_STATES != 0;
        let class = use_class(wanted);
        let (before, _new) = {
            let mut named = self.named.lock().unwrap_or_else(|e| e.into_inner());
            let n = named.entry(std::sync::Arc::as_ptr(copy) as usize).or_insert_with(|| Named::of(copy));
            let before = std::mem::replace(&mut n.last, class);
            if before != class {
                n.seen = 0;
            }
            let new = n.seen & wanted != wanted || wanted == 0 && before != class;
            n.seen |= wanted;
            n.write |= write;
            if write {
                n.write_gen = n.write_gen.wrapping_add(1);
            }
            (before, new)
        };
        // Diagnostics: what the title's barriers say of the texture where
        // the use stands. (Unordered access asked of a depth texture is
        // its twin's: the title has the texture in that layout all the
        // same.)
        #[cfg(feature = "diagnostics")]
        if _new && copy.rest().is_none() {
            const UNORDERED_ACCESS: u32 = 0x8;
            let needed = if wanted == UNORDERED_ACCESS { wanted } else { legal };
            crate::barriers::used(self, resource as usize, needed, std::panic::Location::caller());
        }
        if before == class {
            return false;
        }
        self.uses_changed.fetch_add(1, Ordering::Relaxed);
        // (A texture the list names first has no draw of the list that
        // made it readable.)
        if write && before != 0 {
            self.texture_writes.fetch_add(1, Ordering::Relaxed);
        }
        true
    }

    /// Records an internal write (such as an injected discard clear) to host
    /// texture `copy` of title `resource` so alias-copy refresh, `Seen`
    /// invalidation (`uses_changed` / `texture_writes`), cross-queue write
    /// ordering (`Named::write`), and copyback tracking observe the new pixels
    /// without tripping title-barrier diagnostics (`barriers::used`).
    pub(crate) fn note_injected_write(
        &self,
        resource: crate::object::This,
        copy: &std::sync::Arc<crate::resource::HostTexture>,
    ) {
        const RENDER_TARGET: u32 = 0x4;
        if !resource.is_null() {
            if crate::copyback::render_target_wanted(resource) {
                crate::copyback::buffers::note_phone_photo(resource, copy);
                crate::copyback::buffers::note_photo_write(resource as usize);
            }
            self.deferred().wrote.entry(resource as usize).or_insert_with(|| copy.clone());
            #[cfg(feature = "diagnostics")]
            copy.note_list_write();
        }
        let class = use_class(RENDER_TARGET);
        let before = {
            let mut named = self.named.lock().unwrap_or_else(|e| e.into_inner());
            let n = named.entry(std::sync::Arc::as_ptr(copy) as usize).or_insert_with(|| Named::of(copy));
            let before = std::mem::replace(&mut n.last, class);
            if before != class {
                n.seen = 0;
            }
            n.seen |= RENDER_TARGET;
            n.write = true;
            n.write_gen = n.write_gen.wrapping_add(1);
            before
        };
        if before != class {
            self.uses_changed.fetch_add(1, Ordering::Relaxed);
            if before != 0 {
                self.texture_writes.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// How often a texture the list names went from another use to one
    /// that writes it (a target, unordered access, a copy or resolve
    /// destination, a clear): while it and [`HostList::id`] stand, what a
    /// draw did to make a texture readable for its shaders still holds
    /// (`crate::draw`'s `Seen`).
    pub(crate) fn texture_writes(&self) -> u64 {
        self.texture_writes.load(Ordering::Relaxed)
    }

    /// The list's last use of `copy` ([`HostList::uses`]), if it has one:
    /// for the diagnostics that read a texture inside the list.
    #[cfg(feature = "diagnostics")]
    pub(crate) fn last_use(&self, copy: &std::sync::Arc<crate::resource::HostTexture>) -> Option<u32> {
        let named = self.named.lock().unwrap_or_else(|e| e.into_inner());
        named.get(&(std::sync::Arc::as_ptr(copy) as usize)).map(|n| n.last).filter(|&last| last != 0)
    }

    /// The list's number and how often the last use of a texture it names
    /// changed since: while the key is the same, the last use noted of
    /// every texture is the one noted when the key was read.
    pub(crate) fn uses_key(&self) -> (u64, u64) {
        (self.id(), self.uses_changed.load(Ordering::Relaxed))
    }

    /// Batched recording of title texture barriers for this list
    /// (`crate::barriers` `title_groups`): locks `self.named` once and
    /// `self.entries` once across every texture entry in the call. Kept for
    /// the list's submission ([`HostList::layouts_submitted`]); the list names
    /// each texture for the order between the host queues ([`Touch`]), as
    /// written where the entry says so.
    pub(crate) fn stated_batch<'a>(
        &self,
        items: impl ExactSizeIterator<Item = (&'a std::sync::Arc<crate::resource::HostTexture>, [u32; 6], Option<u32>, bool)>
            + Clone,
    ) {
        if items.len() == 0 {
            return;
        }
        {
            let mut named = self.named.lock().unwrap_or_else(|e| e.into_inner());
            for (copy, _, _, written) in items.clone() {
                named.entry(std::sync::Arc::as_ptr(copy) as usize).or_insert_with(|| Named::of(copy)).write |= written;
            }
        }
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.here.reserve(items.len());
        for (copy, sub, layout, _) in items {
            entries.here.push((copy.clone(), sub, layout));
        }
    }

    /// The title keeps recording after the END. Its next part must see the
    /// same covering barriers for injected reads as if we had not cut it.
    pub(crate) fn end_at_split(&mut self, next: &mut HostList) {
        let entries = self.entries.get_mut().unwrap_or_else(|e| e.into_inner());
        entries.ends_split = true;
        let next = next.entries.get_mut().unwrap_or_else(|e| e.into_inner());
        next.earlier = std::mem::take(&mut entries.earlier);
        next.earlier.extend_from_slice(&entries.here);
    }

    /// Barrier entries already recorded on `self` (including carried split
    /// entries from `earlier`) for `copy`, in recording order.
    pub(crate) fn recorded_entries_for(
        &self,
        copy: &std::sync::Arc<crate::resource::HostTexture>,
    ) -> Vec<([u32; 6], Option<u32>)> {
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries
            .earlier
            .iter()
            .chain(&entries.here)
            .filter(|(held, ..)| std::sync::Arc::ptr_eq(held, copy))
            .map(|(_, sub, stated)| (*sub, *stated))
            .collect()
    }

    /// The last host layout recorded on `self` for `subresource` of `copy`,
    /// if this list has a covering barrier. Some(None) means split-BEGIN.
    pub(crate) fn recorded_layout(
        &self,
        copy: &std::sync::Arc<crate::resource::HostTexture>,
        subresource: u32,
    ) -> Option<Option<u32>> {
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let own = entries.earlier.iter().chain(&entries.here)
            .filter(|(held, ..)| std::sync::Arc::ptr_eq(held, copy))
            .map(|(_, sub, stated)| (*sub, *stated));
        crate::barriers::resolve_covering_layout(copy.shape(), own, subresource)
    }

    /// The host layout subresource `subresource` (by its index) of title
    /// texture `copy` is in at this point of the list's recording: the
    /// layout the lists submitted so far left it in
    /// ([`crate::resource::HostTexture::layout_of`]) with this list's own
    /// barrier entries that cover it applied in order. (Lists recorded
    /// before this one and not submitted yet are not seen: right for a
    /// texture whose last barrier is in a list submitted already, or in
    /// this one.) None out of range or between split halves.
    pub(crate) fn layout_of_now(&self, copy: &std::sync::Arc<crate::resource::HostTexture>, subresource: u32) -> Option<u32> {
        self.recorded_layout(copy, subresource).unwrap_or_else(|| copy.layout_of(subresource))
    }

    /// Apply this part's barriers once in submission order. A split END
    /// gives blocked uploads a chance to run before the next part.
    fn layouts_submitted(&self) -> bool {
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        for (copy, sub, layout) in &entries.here {
            copy.stated(*sub, *layout);
        }
        entries.ends_split
    }

    /// A texture of the layer's own (`crate::resource::HostTexture::rest`)
    /// is about to be used in this list in a way that needs legacy state
    /// `wanted`: moved there from the state the list has it in, its resting
    /// state where that holds the use. [`HostList::own_back`] brings it
    /// back before the list closes, so every list finds it resting.
    fn own_use(&self, copy: &std::sync::Arc<crate::resource::HostTexture>, wanted: u32) {
        let Some(rest) = copy.rest() else { return };
        let wanted = legal_for(copy.flags(), wanted);
        let to = if wanted & !rest == 0 { rest } else { wanted };
        let from = {
            let mut away = self.away.lock().unwrap_or_else(|e| e.into_inner());
            let at = away.iter().position(|(c, _)| std::sync::Arc::ptr_eq(c, copy));
            let from = at.map_or(rest, |at| away[at].1);
            match at {
                _ if from == to => return,
                Some(at) if to == rest => drop(away.swap_remove(at)),
                Some(at) => away[at].1 = to,
                None => away.push((copy.clone(), to)),
            }
            from
        };
        let barrier = transition(&copy.texture, D3D12_RESOURCE_STATES(from as i32), D3D12_RESOURCE_STATES(to as i32));
        // SAFETY: an open list and a live texture.
        unsafe { crate::barriers::resource_barrier_host(self, &[barrier]) };
    }

    /// Before the close: every texture of the layer's own the list has out
    /// of its resting state goes back to it ([`HostList::own_use`]).
    fn own_back(&self) {
        let away = std::mem::take(&mut *self.away.lock().unwrap_or_else(|e| e.into_inner()));
        let barriers: Vec<D3D12_RESOURCE_BARRIER> = away
            .iter()
            .filter_map(|(copy, state)| {
                let rest = copy.rest()?;
                Some(transition(&copy.texture, D3D12_RESOURCE_STATES(*state as i32), D3D12_RESOURCE_STATES(rest as i32)))
            })
            .collect();
        if !barriers.is_empty() {
            // SAFETY: an open list and live textures (`away`).
            unsafe { crate::barriers::resource_barrier_host(self, &barriers) };
        }
    }

    /// The list's commands name the twin of a depth texture (a view of it,
    /// a copy): held until the list is reset, whatever the title releases.
    pub(crate) fn holds_twin(&self, twin: &std::sync::Arc<crate::resource::Twin>) {
        self.twins.lock().unwrap_or_else(|e| e.into_inner()).entry(std::sync::Arc::as_ptr(twin) as usize).or_insert_with(|| twin.clone());
    }

    /// Records the copy of the subresources `sub` of depth texture `depth`
    /// into its colour twin (`colour`) or of the twin's into the depth
    /// texture, the depth texture in the common layout
    /// (`crate::barriers`); the twin from its resting state and back.
    /// False, counted and said once, for a range of a depth texture with a
    /// stencil plane: its planes' twins are copied whole.
    fn twin_copy(
        &self,
        depth: &std::sync::Arc<crate::resource::HostTexture>,
        twin: &std::sync::Arc<crate::resource::Twin>,
        sub: [u32; 6],
        colour: bool,
    ) -> bool {
        const UNORDERED_ACCESS: u32 = 0x8;
        const COPY_DEST: u32 = 0x400;
        const COPY_SOURCE: u32 = 0x800;
        if twin.through.is_some() && sub != crate::barriers::WHOLE {
            #[cfg(feature = "diagnostics")]
            crate::barriers::stats::add(crate::barriers::stats::TWINS_NOT, 1);
            static SAID: std::sync::Once = std::sync::Once::new();
            SAID.call_once(|| {
                tracing::warn!(
                    ?sub,
                    "title barriers: one takes a range of a depth texture with a stencil plane into or out of \
                     unordered access; the planes' twins are copied whole, and this one is not (said once; counted)"
                );
            });
            return false;
        }
        self.holds_twin(twin);
        if !colour {
            let mut named = self.named.lock().unwrap_or_else(|e| e.into_inner());
            named.entry(std::sync::Arc::as_ptr(depth) as usize).or_insert_with(|| Named::of(depth)).write = true;
        }
        crate::cardzones::own(self, "layer: depth textures and their twins");
        self.noted_barrier();
        self.own_use(&twin.colour, if colour { COPY_DEST } else { COPY_SOURCE });
        record_twin_copy(&self.list, depth, twin, sub, colour);
        self.own_use(&twin.colour, UNORDERED_ACCESS);
        true
    }

    /// Behind a barrier of the title's that takes the subresources `sub`
    /// of depth texture `depth` into UNORDERED_ACCESS: its twin, which the
    /// shaders write and read from here, is given what the texture holds.
    pub(crate) fn twin_in(
        &self,
        depth: &std::sync::Arc<crate::resource::HostTexture>,
        twin: &std::sync::Arc<crate::resource::Twin>,
        sub: [u32; 6],
    ) {
        if self.twin_copy(depth, twin, sub, true) {
            #[cfg(feature = "diagnostics")]
            crate::barriers::stats::add(crate::barriers::stats::TWINS_IN, 1);
        }
    }

    /// Ahead of a barrier of the title's that takes the subresources `sub`
    /// of depth texture `depth` out of UNORDERED_ACCESS: the texture is
    /// given what the shaders wrote to its twin. A depth plane's twin is
    /// drawn into the plane by a pass ([`record_plane_pass`]), outside the
    /// title's occlusion queries, the whole texture taken to
    /// DEPTH_STENCIL_WRITE for it and back; the pass leaves the list with
    /// its own state, which the next draw or dispatch replaces with the
    /// title's before it sets anything ([`HostList::pass_state_left`]).
    pub(crate) fn twin_out(
        &self,
        depth: &std::sync::Arc<crate::resource::HostTexture>,
        twin: &std::sync::Arc<crate::resource::Twin>,
        sub: [u32; 6],
    ) {
        const UNORDERED_ACCESS: u32 = 0x8;
        const PIXEL_SHADER_RESOURCE: u32 = 0x80;
        if !self.twin_copy(depth, twin, sub, false) {
            return;
        }
        #[cfg(feature = "diagnostics")]
        crate::barriers::stats::add(crate::barriers::stats::TWINS_OUT, 1);
        let Some(plane) = &twin.plane else { return };
        crate::query::outside(self, || {
            let [write, back] = crate::barriers::depth_written(depth);
            crate::barriers::record_textures(&self.list, &[write]);
            self.own_use(plane, PIXEL_SHADER_RESOURCE);
            record_plane_pass(&self.list, &depth.texture, &plane.texture);
            self.own_use(plane, UNORDERED_ACCESS);
            crate::barriers::record_textures(&self.list, &[back]);
        });
        self.pass_state.store(true, Ordering::Relaxed);
    }

    /// Before a draw or dispatch sets anything on the list: whether the
    /// list holds the state of the pass that draws a depth plane's twin
    /// into the plane ([`HostList::twin_out`]), which the caller replaces
    /// with the title's.
    pub(crate) fn pass_state_left(&self) -> bool {
        self.pass_state.load(Ordering::Relaxed) && self.pass_state.swap(false, Ordering::Relaxed)
    }

    /// At submission: the list that runs just before this one with the
    /// fills done on the card ([`fill_late`]), if it has any. What it
    /// reads goes into `noted`.
    fn prelude(&self, noted: &mut PreludeNotes) -> Option<ID3D12CommandList> {
        let _zone = larp_tracy::zone!("list prelude");
        let fills = std::mem::take(&mut *self.card_fills.lock().unwrap_or_else(|e| e.into_inner()));
        noted.read.extend(fills.iter().map(|(_, _, shadow, _, _)| std::sync::Arc::as_ptr(shadow) as usize));
        if fills.is_empty() {
            return None;
        }
        let Some(list) = self.prelude.get_or_init(|| host().and_then(|h| h.prelude_list())).as_ref() else {
            fail(format_args!("no host list for a prelude"));
        };
        // SAFETY: the prelude's last submission has finished (the list's
        // has: a host list is submitted again only after that); the
        // buffers are live.
        let recorded = unsafe {
            self.open_side(LEASE_PRELUDE, list).and_then(|()| {
                crate::cardzones::layer(list, false, "layer: preludes");
                // Behind what the flights' shaders wrote to the copies,
                // into the scratch (a GPU upload heap's buffer, in the
                // common state, taken to the copy state by the copy),
                // which the list's draws then read.
                FILL_LATE[5].fetch_add(1, Ordering::Relaxed);
                crate::barriers::resource_barrier(
                    list,
                    &[D3D12_RESOURCE_BARRIER {
                        Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
                        ..Default::default()
                    }],
                );
                let mut chunks: Vec<&ID3D12Resource> = Vec::new();
                for (chunk, at, shadow, from, len) in &fills {
                    list.CopyBufferRegion(chunk, *at, &shadow.buffer, *from, *len);
                    if !chunks.iter().any(|c| c.as_raw() == chunk.as_raw()) {
                        chunks.push(chunk);
                    }
                }
                let read: Vec<D3D12_RESOURCE_BARRIER> = chunks
                    .iter()
                    .map(|c| transition(c, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_GENERIC_READ))
                    .collect();
                crate::barriers::resource_barrier(list, &read);
                crate::cardzones::layer_close(list);
                list.Close()
            })
        };
        if let Err(e) = recorded {
            fail(format_args!("a host prelude did not record ({e})"));
        }
        self.closed_side(LEASE_PRELUDE);
        // The copies are held by the list's steps until it is reset.
        drop(fills);
        list.cast().ok()
    }

    /// Notes what the command about to be recorded does, as a marker
    /// command whose text the list keeps (diagnostics, with device-removed
    /// data on): the report pairs the breadcrumbs' marker commands with the
    /// texts in order and names the commands a fault stopped among.
    #[cfg(feature = "diagnostics")]
    pub(crate) fn note_op(&self, what: impl FnOnce() -> String) {
        self.note(what, None);
    }

    /// As [`HostList::note_op`], for a copy that reads the host GPU range
    /// `(address, bytes)`: the report places the faulting address in it.
    #[cfg(feature = "diagnostics")]
    pub(crate) fn note_read(&self, what: impl FnOnce() -> String, range: (u64, u64)) {
        self.note(what, Some(range));
    }

    #[cfg(feature = "diagnostics")]
    fn note(&self, what: impl FnOnce() -> String, range: Option<(u64, u64)>) {
        if !dred_on() {
            crate::capture::op(std::ptr::from_ref(self) as usize, what);
            return;
        }
        {
            let started = std::time::Instant::now();
            let at = self.notes.lock().unwrap_or_else(|e| e.into_inner()).len() as u32;
            if let Some((heap, _)) = self.stamps() && at < STAMPS - 1 {
                // SAFETY: an open list and our query heap.
                unsafe { self.list.EndQuery(heap, D3D12_QUERY_TYPE_TIMESTAMP, at) };
            }
            let what = what();
            crate::capture::op(std::ptr::from_ref(self) as usize, || what.clone());
            self.marker(what, range);
            crate::copystat::add(crate::copystat::C::NoteNs, started.elapsed().as_nanos() as u64);
        }
    }

    /// In a build without diagnostics, with device-removed data on: notes
    /// the program the title's draw or dispatch about to be recorded runs
    /// (`what`: its kind and the pipeline's name), as [`HostList::note_op`]
    /// notes the whole command in a diagnostics build. Called where that
    /// is, so the report reads the two alike; with nothing else noted, a
    /// command of the layer's own has no marker before it.
    #[cfg(not(feature = "diagnostics"))]
    pub(crate) fn note_program(&self, what: impl FnOnce() -> String) {
        if dred_on() {
            self.marker(what(), None);
        }
    }

    /// A marker command with `what` as its text, and the text kept in the
    /// order recorded: the runtime's history of a list has the marker
    /// commands and not their texts, so the k-th marker is the k-th note.
    fn marker(&self, what: String, range: Option<(u64, u64)>) {
        let text: Vec<u16> = what.encode_utf16().chain([0]).collect();
        const UNICODE: u32 = 0;
        // SAFETY: an open list; the marker is copied when recorded.
        unsafe {
            self.list.SetMarker(UNICODE, Some(text.as_ptr().cast()), 2 * text.len() as u32)
        };
        self.notes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((what, range));
    }

    /// A submission takes this host list for a title list holding `repeat`.
    pub(crate) fn mark(&self, repeat: Repeat) {
        let bits = u8::from(repeat.syncs) | (u8::from(repeat.again) << 1) | (u8::from(repeat.worked) << 2);
        self.repeat.store(bits, Ordering::Relaxed);
    }

    /// What [`HostList::mark`] was told.
    fn repeat(&self) -> Repeat {
        let bits = self.repeat.load(Ordering::Relaxed);
        Repeat { syncs: bits & 1 != 0, again: bits & 2 != 0, worked: bits & 4 != 0 }
    }

    /// Whether nothing recorded since the list was opened does any work:
    /// no draw or dispatch (the first keeps its pipeline), no copy, clear,
    /// upload or resolve (they defer a step or name a texture), no barrier
    /// of a texture, no bottom-of-pipe write. State set on the list does not count.
    pub(crate) fn untouched(&self) -> bool {
        {
            let deferred = self.deferred();
            if !(deferred.copies.is_empty()
                && deferred.uploads.is_empty()
                && deferred.kept.is_empty()
                && deferred.copies_held.is_empty()
                && deferred.held.is_empty()
                && deferred.textures.is_empty()
                && deferred.writes.is_empty()
                && deferred.backs.is_empty()
                && deferred.at_close.is_empty())
            {
                return false;
            }
        }
        self.named.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
    }

    /// Marks the list as a title list's host side ([`HostList::idle`]).
    pub(crate) fn mark_title(&mut self) {
        self.title = true;
    }

    /// A barrier was recorded into the list (`crate::barriers`): it does
    /// work, though [`HostList::untouched`] does not count it.
    pub(crate) fn noted_barrier(&self) {
        self.barrier.store(true, Ordering::Relaxed);
    }

    /// Whether the list may be left out of its submission ([`Host::submit`]):
    /// a title list's host side ([`HostList::mark_title`]) into which nothing
    /// that runs was recorded since it was opened. Nothing [`HostList::untouched`]
    /// counts (a draw or dispatch keeps its pipeline, a copy, clear or resolve
    /// names a texture or defers a step, a bottom-of-pipe write is deferred),
    /// no barrier ([`HostList::noted_barrier`]), no occlusion query
    /// (`crate::query::OnList::recorded`), no layout or twin copy of the
    /// title's barriers, no texture of ours moved, nothing read on the card
    /// for its constants or held for after its run. Such a list is the part
    /// after a title list's last bottom-of-pipe write (`crate::list`
    /// `end_at_write`), or one with only state set. Checked before its steps
    /// run ([`HostList::run_deferred`] empties some of what is checked).
    fn idle(&self) -> bool {
        if !self.title || self.barrier.load(Ordering::Relaxed) || self.queries.recorded() {
            return false;
        }
        {
            let d = self.deferred();
            let empty = d.copies.is_empty()
                && d.uploads.is_empty()
                && d.kept.is_empty()
                && d.copies_held.is_empty()
                && d.held.is_empty()
                && d.textures.is_empty()
                && d.writes.is_empty()
                && d.backs.is_empty()
                && d.wrote.is_empty()
                && d.texture_backs.is_empty()
                && d.readbacks.is_empty()
                && d.readback_backs.is_empty()
                && d.open_uses.is_empty()
                && d.at_close.is_empty()
                && !d.budget_zeroed
                && d.indirect_used == 0
                && !d.ends_at_write;
            if !empty {
                return false;
            }
        }
        self.named.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
            && self.entries.lock().unwrap_or_else(|e| e.into_inner()).here.is_empty()
            && self.away.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
            && self.twins.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
            && self.card_reads.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
            && self.card_fills.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
    }

    /// Notes a pipeline the list binds.
    pub(crate) fn used_pipeline(&self, name: &str) {
        let mut pipelines = self.pipelines.lock().unwrap_or_else(|e| e.into_inner());
        if !pipelines.contains(name) {
            pipelines.insert(name.to_owned());
        }
    }

    fn deferred(&self) -> std::sync::MutexGuard<'_, Deferred> {
        self.deferred.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Copies `len` bytes from `src` to `dst` when the list is submitted.
    ///
    /// Each copy is done at submission through the kernel, which reports a
    /// page that is not there instead of faulting (`copy_mapped`), tells
    /// the write watch and the guards, and ends the refreshes gathered so
    /// far: a call into the kernel for some 480 bytes, 14,042 times a frame
    /// in one run (6.8 MB; "moves 19 ms" with the refreshes' own reads).
    pub(crate) fn defer_copy(&self, dst: *mut u8, src: *const u8, len: usize, from: StepFrom) {
        let mut deferred = self.deferred();
        deferred
            .copies
            .push(Step::Copy(dst as usize, src as usize, len, from));
        deferred.refreshed.clear();
        self.refresh_epoch.fetch_add(1, Ordering::Relaxed);
    }

    /// `len` bytes of the host copy `shadow` from title
    /// address `address`, copied on the card where the list stands into its
    /// device-local constants buffer: the GPU address of the bytes there (on
    /// 256 bytes, for a constant buffer view), or `None` (no buffer, no room).
    ///
    /// A fill of upload memory reads title memory on the CPU at submission,
    /// and a submission whose fill reads what a flight's shaders write waits
    /// for the flight to land (52-80 ms a frame in the world, one table
    /// constant buffer of 512 bytes). Read on the card, behind the flight (on
    /// the same host queue by its order, on the other by a wait for what the
    /// list's copies on the card read, [`meet`]), those bytes are what the
    /// shaders wrote without the wait; title writes to them reach the copy
    /// first, through its refresh.
    pub(crate) fn card_constants(&self, shadow: &crate::shadow::Shadow, address: u64, len: u64) -> Option<u64> {
        let (buffer, at) = self.card_constants_at(shadow, address, len, len)?;
        // SAFETY: a live buffer.
        Some(unsafe { buffer.GetGPUVirtualAddress() } + at)
    }

    /// [`Self::card_constants`], as the buffer and the byte in it (on 256
    /// bytes) the copy is at: what a raw view of the bytes is made from (a
    /// table's constants, `crate::draw`). Zeros follow the bytes up to
    /// `zeros_to` (no further than 64 KiB past them): what a read past a
    /// console view's size reads.
    pub(crate) fn card_constants_at(
        &self,
        shadow: &crate::shadow::Shadow,
        address: u64,
        len: u64,
        zeros_to: u64,
    ) -> Option<(ID3D12Resource, u64)> {
        let offset = shadow.offset_in(address)?;
        if len == 0 || shadow.left(address) < len {
            return None;
        }
        let copied = self.constants_copy(&shadow.buffer, offset, len, zeros_to)?;
        self.card_reads.lock().unwrap_or_else(|e| e.into_inner()).push((
            std::ptr::from_ref(shadow) as usize,
            address as usize,
            (address + len) as usize,
        ));
        Some(copied)
    }

    /// `len` bytes of `source` from byte `offset`, copied on the card where
    /// the list stands into its device-local constants buffer, and zeros
    /// after them up to `zeros_to` (no further than 64 KiB past them): the
    /// buffer and the byte in it (on 256 bytes) the copy is at, or `None`
    /// (no buffer, no room). The list holds `source`.
    fn constants_copy(
        &self,
        source: &ID3D12Resource,
        offset: u64,
        len: u64,
        zeros_to: u64,
    ) -> Option<(ID3D12Resource, u64)> {
        const SIZE: u64 = 1 << 20;
        let host = host()?;
        let zeros = zeros_to.saturating_sub(len);
        let zero_source = match zeros {
            0 => None,
            _ => Some(crate::shadow::zeros_buffer().filter(|_| zeros <= crate::shadow::NULL_PAGE)?),
        };
        let room = len.max(zeros_to).next_multiple_of(256);
        let mut c = self.card_constants.lock().unwrap_or_else(|e| e.into_inner());
        if c.is_none() {
            let buffer = host.uav_buffer(Pool::Bind, SIZE)?;
            name(&buffer, || "list constants on the card".into());
            *c = Some((buffer, 0, false));
        }
        let (buffer, used, readable) = c.as_mut()?;
        let buffer: &ID3D12Resource = buffer;
        if *used + room > SIZE {
            static FULL: std::sync::Once = std::sync::Once::new();
            FULL.call_once(|| tracing::warn!("list constants on the card: 1 MiB taken in one list, a draw reading more is dropped"));
            return None;
        }
        let at = *used;
        *used += room;
        self.keep(source);
        // Read as a constant buffer (a root view) and through a raw view (a
        // table's constants): every read state a shader's buffer takes.
        let constants = D3D12_RESOURCE_STATE_VERTEX_AND_CONSTANT_BUFFER
            | D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE
            | D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE;
        // SAFETY: an open list; the buffers are live (`source` held by the
        // list, the zeros for the process) and the ranges inside them
        // (checked above, and by the callers for `source`).
        unsafe {
            if *readable {
                crate::barriers::resource_barrier_host(
                    self,
                    &[transition(buffer, constants, D3D12_RESOURCE_STATE_COPY_DEST)],
                );
            }
            // The source may have been written by a shader or by another
            // copy. Order both producers before the transfer read.
            crate::barriers::wait(self, crate::barriers::Wait::CopyBefore);
            self.list.CopyBufferRegion(buffer, at, source, offset, len);
            if let Some(z) = &zero_source {
                self.list.CopyBufferRegion(buffer, at + len, z, 0, zeros);
            }
            crate::barriers::resource_barrier_host(
                self,
                &[transition(buffer, D3D12_RESOURCE_STATE_COPY_DEST, constants)],
            );
            *readable = true;
            Some((buffer.clone(), at))
        }
    }

    /// [`copy_late`], at a title buffer copy the submission's plan takes to
    /// the card: both copies' ranges brought up to date, the destination's
    /// declared written by this submission, and the copy recorded for the
    /// list's prelude.
    fn copy_on_card(
        &self,
        source: &std::sync::Arc<crate::shadow::Shadow>,
        dest: &std::sync::Arc<crate::shadow::Shadow>,
        dst: usize,
        src: usize,
        len: usize,
        batch: &mut Batch,
    ) {
        let (Some(from), Some(to)) = (source.offset_in(src as u64), dest.offset_in(dst as u64)) else {
            return;
        };
        // The source's title bytes around what the flights' shaders write.
        batch.add(source, src, len, Ask::sized(Who::Fill, len as u64));
        // The destination as title memory has it, then declared written:
        // what changes there is found after the flight and put back, as
        // for a shader's write (`Step::GpuWrite`).
        batch.add(dest, dst, len, Ask::sized(Who::Fill, len as u64));
        batch.flush_one(dest);
        {
            let _phase = crate::vmcalls::enter(crate::vmcalls::Phase::Declare);
            dest.writing(dst, len);
        }
        self.card_declared.lock().unwrap_or_else(|e| e.into_inner()).push((dest.clone(), dst, len));
        CARD_COPIES.with(|c| {
            c.borrow_mut().push(CardCopy {
                src: source.clone(),
                from,
                dst: dest.clone(),
                to,
                len: len as u64,
            })
        });
    }

    /// The scratch chunk of this list in a GPU upload heap that holds
    /// `[dst, dst + len)`, and the offset there ([`fill_late`]).
    fn fill_chunk(&self, dst: usize, len: usize) -> Option<(ID3D12Resource, u64)> {
        let s = self.scratch.lock().unwrap_or_else(|e| e.into_inner());
        s.chunks
            .iter()
            .find(|(c, size)| c.card && c.data <= dst && dst + len <= c.data + *size as usize)
            .map(|(c, _)| (c.buffer.clone(), (dst - c.data) as u64))
    }

    /// Copies `len` bytes of title memory at `src` into the list's upload
    /// memory at `dst` when the list is submitted.
    /// (Or at the list's close, on the recording thread, for a table's
    /// constant view whose source is in the transient pool:
    /// `crate::fillclose`.)
    pub(crate) fn defer_fill(&self, dst: *mut u8, src: *const u8, len: usize, from: StepFrom) {
        // A piece's address is not memory: its system copy is read
        // (`crate::pieces`).
        let src = crate::pieces::readable(src as u64, len as u64, crate::pieces::Reader::Fill) as *const u8;
        let mut deferred = self.deferred();
        if deferred.at_close.hold(dst as usize, src as usize, len, from) {
            return;
        }
        deferred.copies.push(Step::Fill(dst as usize, src as usize, len, from));
    }

    /// Diagnostics: a bind of `pipeline` names `size` bytes of constants at
    /// title address `address` that the card reads in the heap view
    /// (`crate::constcheck`).
    #[cfg(feature = "diagnostics")]
    pub(crate) fn heap_constants(&self, address: u64, size: u32, pipeline: usize) {
        self.deferred().heap_constants.note(address, size, pipeline);
    }

    /// Diagnostics, with the fed heap's check: a bind reads `len` bytes at
    /// title address `address` of the fed heap (`crate::heapfeed::Reads`).
    #[cfg(feature = "diagnostics")]
    pub(crate) fn fed_read(&self, address: u64, len: u64, ask: crate::askwhy::Ask) {
        self.deferred().fed_reads.note(address, len, ask);
    }

    /// Brings `[address, address + len)` of a buffer's host copy up to date
    /// when the list is submitted (once per range until a title copy
    /// intervenes), keeping the copy alive until the list is reset.
    pub(crate) fn defer_refresh(
        &self,
        shadow: &std::sync::Arc<crate::shadow::Shadow>,
        address: usize,
        len: usize,
        ask: Ask,
    ) {
        let mut deferred = self.deferred();
        let key = (std::sync::Arc::as_ptr(shadow) as usize, address, len);
        if deferred.refreshed.insert(key) {
            deferred
                .copies
                .push(Step::Refresh(shadow.clone(), address, len, ask));
        }
    }

    /// Brings exactly `[address, address + len)` of a buffer's host copy up
    /// to date when the list is submitted, copied whole (`Step::Exact`),
    /// once per range until a title copy intervenes; keeps the copy alive
    /// until the list is reset.
    pub(crate) fn defer_exact(
        &self,
        shadow: &std::sync::Arc<crate::shadow::Shadow>,
        address: usize,
        len: usize,
        ask: Ask,
    ) {
        let mut deferred = self.deferred();
        // Apart from a plain refresh of the same range.
        let key = (std::sync::Arc::as_ptr(shadow) as usize, address, len | 1 << 63);
        if deferred.refreshed.insert(key) {
            deferred.copies.push(Step::Exact(shadow.clone(), address, len, ask));
        }
    }

    /// Shaders of the list write `[address, address + len)` of a buffer's
    /// host copy: copied back into title memory once the list has run.
    pub(crate) fn defer_gpu_write(
        &self,
        shadow: &std::sync::Arc<crate::shadow::Shadow>,
        address: usize,
        len: usize,
    ) {
        self.deferred()
            .copies
            .push(Step::GpuWrite(shadow.clone(), address, len));
    }

    /// A read back: once the list has run, `rows` rows of `row` bytes go
    /// from `buffer` (rows 256-byte pitched, see `PlacedFootprint::host_rows`)
    /// to title memory at `dst`, pitched `pitch`. The buffer lives until
    /// the list is reset.
    pub(crate) fn defer_read_back(&self, buffer: ID3D12Resource, dst: *mut u8, [row, rows, pitch]: [usize; 3]) {
        self.deferred().backs.push((buffer, dst as usize, [row, rows, pitch]));
    }

    /// For `crate::copyback`: the textures the list moved into a write
    /// state since its reset, by resource, with their host copies.
    pub(crate) fn wrote(&self) -> Vec<(usize, std::sync::Arc<crate::resource::HostTexture>)> {
        self.deferred().wrote.iter().map(|(&k, c)| (k, c.clone())).collect()
    }

    /// For `crate::copyback`: records the list that runs behind the
    /// submission this list ends (`record` fills it) and returns it closed.
    /// As for the prelude, the list is not executing: a host list is
    /// submitted again only once its last submission has run.
    pub(crate) fn record_behind(&self, record: impl FnOnce(&ID3D12GraphicsCommandList)) -> Option<ID3D12CommandList> {
        let list = self.behind.get_or_init(|| host().and_then(|h| h.prelude_list())).as_ref()?;
        // SAFETY: as above; the caller records commands on live objects.
        let recorded = unsafe {
            self.open_side(LEASE_BEHIND, list).and_then(|()| {
                crate::cardzones::layer(list, false, "layer: copies back behind the lists");
                record(list);
                crate::cardzones::layer_close(list);
                list.Close()
            })
        };
        if let Err(e) = recorded {
            fail(format_args!("a host list of texture copies back did not record ({e})"));
        }
        self.closed_side(LEASE_BEHIND);
        list.cast().ok()
    }

    /// For `crate::copyback`: copies into textures' readback buffers
    /// recorded behind this submission of the list, counted once it has run
    /// (`read_backs`).
    pub(crate) fn defer_texture_backs(&self, backs: Vec<crate::copyback::Back>) {
        self.deferred().texture_backs.extend(backs);
    }

    /// For `crate::copyback`: the list declares `[address, address + len)`
    /// of the readback object whose copy is `shadow` written (shader
    /// writes, a copy into it): copied back behind its submission.
    pub(crate) fn note_readback(&self, shadow: &std::sync::Arc<crate::shadow::Shadow>, address: usize, len: usize) {
        let end = address.saturating_add(len);
        if address == end {
            return;
        }
        let mut d = self.deferred();
        match d.readbacks.iter_mut().find(|writes| std::sync::Arc::ptr_eq(&writes.shadow, shadow)) {
            Some(writes) => writes.insert(address, end),
            None => {
                d.readbacks.push(crate::copyback::readbacks::Writes {
                    shadow: shadow.clone(),
                    ranges: vec![(address, end)],
                });
            }
        }
    }

    /// For `crate::copyback`: the readback objects' ranges the list
    /// declared written since its reset ([`HostList::note_readback`]).
    pub(crate) fn readback_writes(&self) -> Vec<crate::copyback::readbacks::Writes> {
        self.deferred().readbacks.clone()
    }

    /// For `crate::copyback`: copies of readback objects recorded behind
    /// this submission of the list, landed once it has run (`read_backs`).
    pub(crate) fn defer_readback_backs(&self, backs: Vec<crate::copyback::readbacks::Back>) {
        self.deferred().readback_backs.extend(backs);
    }

    #[cfg(test)]
    pub(crate) fn land_readbacks_for_test(&self) {
        read_backs(self);
    }

    /// Runs `work` once after this list's GPU execution finishes (`read_backs`).
    /// Never runs if the list is reset or dropped without executing.
    pub(crate) fn on_complete(&self, work: impl FnOnce() + Send + 'static) {
        self.deferred().on_complete.push(Box::new(work));
    }

    /// Stores `what` (`bytes` of it) at `dst` once the list has run.
    pub(crate) fn defer_write(&self, dst: *mut u8, what: crate::queue::Written, bytes: usize) {
        self.deferred().writes.push((dst as usize, what, bytes));
    }

    /// Records that this list reads host ray-tracing structures/positions (`crate::rt`).
    pub(crate) fn note_rt_read(&self) {
        self.deferred().rt_read = true;
    }

    /// Records that this list writes host ray-tracing structures/positions (`crate::rt`).
    pub(crate) fn note_rt_write(&self) {
        self.deferred().rt_write = true;
    }

    /// The list ends at a bottom-of-pipe value write a queue may wait for
    /// (`crate::list`'s cut there): its submission signals the host queue's
    /// fence behind it, and the write counts from that signal.
    pub(crate) fn end_at_write(&self) {
        self.deferred().ends_at_write = true;
    }

    /// Whether [`HostList::end_at_write`] was said since the list's reset.
    pub(crate) fn ends_at_write(&self) -> bool {
        self.deferred().ends_at_write
    }

    /// A mapped upload buffer of `size` bytes, alive until the list is
    /// reset.
    ///
    /// shortcut: one buffer per copy; pool them once uploads are frequent.
    pub(crate) fn upload(&self, host: &Host, size: u64) -> Option<(ID3D12Resource, *mut u8)> {
        let (buffer, data) = host.upload_buffer(Pool::Upload, size)?;
        name(&buffer, || format!("list upload {size:#x}"));
        self.deferred().hold_upload(buffer.clone(), size);
        Some((buffer, data))
    }

    /// `len` bytes of upload memory (256-byte aligned) until the list is
    /// reset: the host GPU address and the CPU pointer.
    pub(crate) fn scratch(&self, len: u64) -> Option<(u64, *mut u8)> {
        self.scratch_at(len, false).map(|(_, gpu, data)| (gpu, data))
    }

    /// As [`Self::scratch`], for a view of the bytes: the buffer they are
    /// in and their offset there, the host GPU address and the CPU pointer.
    ///
    /// The buffer is lent, not counted (no AddRef, and no Release when the
    /// caller is done: a count every recording thread's binds changed
    /// under vkd3d-proton). The list holds it until it is reset or released
    /// (`HostList::clear`: its chunks given back, its uploads let go), and
    /// that is done only with the list closed after its submissions ran,
    /// never while a recording call holds the list: within the caller's
    /// recording call the buffer lives. A caller that keeps it past that
    /// takes a count of its own (`InterfaceRef::to_owned`).
    #[allow(clippy::type_complexity)]
    pub(crate) fn scratch_view(&self, len: u64) -> Option<(windows::core::InterfaceRef<'_, ID3D12Resource>, u64, u64, *mut u8)> {
        let (place, gpu, data) = self.scratch_at(len, true)?;
        let (buffer, offset) = place?;
        Some((buffer, offset, gpu, data))
    }

    /// [`Self::scratch`]; with `place`, also the buffer, lent as
    /// [`Self::scratch_view`] says, and the offset in it.
    #[allow(clippy::type_complexity)]
    fn scratch_at(&self, len: u64, place: bool) -> Option<(Option<(windows::core::InterfaceRef<'_, ID3D12Resource>, u64)>, u64, *mut u8)> {
        // SAFETY: a buffer the list holds until its reset or release, which
        // a recording call that borrows the list does not see happen
        // ([`Self::scratch_view`]).
        let lent = |buffer: &ID3D12Resource| unsafe {
            windows::core::InterfaceRef::from_raw(std::ptr::NonNull::new_unchecked(buffer.as_raw()))
        };
        let host = host()?;
        let mut s = self.scratch.lock().unwrap_or_else(|e| e.into_inner());
        let len = len.max(1).next_multiple_of(256);
        if len > SCRATCH_CHUNK {
            let (buffer, data) = scratch_buffer(host, len)?;
            name(&buffer, || format!("list scratch {len:#x}"));
            // SAFETY: a live buffer.
            let gpu = unsafe { buffer.GetGPUVirtualAddress() };
            let place = place.then(|| (lent(&buffer), 0));
            self.deferred().hold_upload(buffer, len);
            return Some((place, gpu, data));
        }
        // The chunk in use while `len` fits in what is left of it, else the
        // next one (a list's first chunk may be a small one).
        while s.current < s.chunks.len() && s.used + len > s.chunks[s.current].1 {
            (s.current, s.used) = (s.current + 1, 0);
        }
        if s.current == s.chunks.len() {
            let size = scratch_chunk_size(s.chunks.last().map(|(_, size)| *size), len);
            let chunk = take_chunk(host, size)?;
            s.chunks.push((chunk, size));
            s.used = 0;
        }
        let (data, gpu) = (s.chunks[s.current].0.data, s.chunks[s.current].0.gpu);
        let at = s.used;
        s.used += len;
        let place = place.then(|| (lent(&s.chunks[s.current].0.buffer), at));
        Some((place, gpu + at, (data + at as usize) as *mut u8))
    }

    /// The bytes of scratch chunks the list holds now (after a reset:
    /// none).
    pub(crate) fn scratch_kept(&self) -> u64 {
        let scratch = self.scratch.lock().unwrap_or_else(|e| e.into_inner());
        scratch.chunks.iter().map(|c| c.1).sum()
    }

    /// The bytes of device-local per-list buffers the list keeps across resets
    /// (`card_constants`, `indirect_args`, `card_budget`), so `crate::list`
    /// bounds its idle list cache by the card memory each idle list holds.
    pub(crate) fn card_kept(&self) -> u64 {
        let constants = if self.card_constants.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
            1 << 20
        } else {
            0
        };
        let indirect = self.indirect_args.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map_or(0, |(_, cap)| *cap);
        let budget = if self.card_budget.get().is_some_and(Option::is_some) { 64 << 10 } else { 0 };
        constants + indirect + budget
    }

    /// The host address of the list's indirect-work budget, zeroed at each
    /// submission of the list from the first use after a reset on.
    pub(crate) fn budget(&self) -> Option<u64> {
        let (buffer, data) = self
            .budget
            .get_or_init(|| {
                let (b, d) = host()?.shared_buffer(Pool::Bind, 256)?;
                Some((b, d as usize))
            })
            .as_ref()?;
        let card = self.card_budget.get_or_init(|| self.make_card_budget()).as_ref();
        let mut deferred = self.deferred();
        if !deferred.budget_zeroed {
            deferred.budget_zeroed = true;
            let at = *data;
            // SAFETY: the list's own mapped words, written before it runs.
            // The words after the budget hold what the clamp noted about the
            // list's last run (mesh dispatches: the largest group count
            // asked for, the groups asked in all; with the card's copy, as
            // the list's end copied them here): taken, then zeroed.
            deferred.copies.push(Step::Host(Box::new(move || unsafe {
                let words = at as *mut u32;
                let (largest, all) = (words.add(1).read_volatile(), words.add(2).read_volatile());
                MESH_GROUPS[0].fetch_max(u64::from(largest), Ordering::Relaxed);
                MESH_GROUPS[1].fetch_add(u64::from(all), Ordering::Relaxed);
                // Word 0: the budget the last run spent (with the card's
                // copy, as the list's end copied it here).
                let spent = u64::from(words.read_volatile());
                BUDGET_SPENT[0].fetch_max(spent, Ordering::Relaxed);
                if spent >= 1 << 27 {
                    BUDGET_SPENT[1].fetch_add(1, Ordering::Relaxed);
                }
                for (k, note) in CLAMP_NOTES.iter().enumerate() {
                    note.fetch_add(u64::from(words.add(5 + k).read_volatile()), Ordering::Relaxed);
                }
                // Words 7 and 8: the check of records executed as made
                // (`crate::indirect::record_check`).
                #[cfg(feature = "diagnostics")]
                {
                    let asked = &crate::indirect::EXEMPT_ASKED;
                    asked[0].fetch_add(u64::from(words.add(7).read_volatile()), Ordering::Relaxed);
                    asked[1].fetch_max(u64::from(words.add(8).read_volatile()), Ordering::Relaxed);
                    asked[2].fetch_max(u64::from(words.add(9).read_volatile()), Ordering::Relaxed);
                }
                for k in 0..10 {
                    words.add(k).write_volatile(0);
                }
            })));
            drop(deferred);
            if let Some(card) = card {
                self.zero_card_budget(card);
            }
        }
        // SAFETY: a live buffer.
        Some(unsafe { card.unwrap_or(buffer).GetGPUVirtualAddress() })
    }

    /// The budget's words in the card's own memory, if the list can zero
    /// them itself (`WriteBufferImmediate`). The clamp charges them with
    /// atomics, at least two in a row for every clamp; in mapped memory on
    /// a card of its own each of them crosses the bus.
    fn make_card_budget(&self) -> Option<ID3D12Resource> {
        self.list.cast::<ID3D12GraphicsCommandList2>().ok()?;
        let buffer = host()?.uav_buffer(Pool::Bind, 256)?;
        name(&buffer, || "indirect budget".to_owned());
        Some(buffer)
    }

    /// Records, before the list's first clamp, the zeroing of the card's
    /// copy of the budget: common, written as a copy, then left for
    /// unordered access until the list closes ([`HostList::card_budget_out`]).
    fn zero_card_budget(&self, card: &ID3D12Resource) {
        let Ok(list2) = self.list.cast::<ID3D12GraphicsCommandList2>() else {
            return;
        };
        // SAFETY: a live buffer.
        let at = unsafe { card.GetGPUVirtualAddress() };
        let zeros = [0u64, 4, 8, 12, 16, 20, 24, 28, 32, 36].map(|offset| D3D12_WRITEBUFFERIMMEDIATE_PARAMETER {
            Dest: at + offset,
            Value: 0,
        });
        // SAFETY: an open list; the buffer is the list's own and in the
        // common state at the start of every recording.
        unsafe {
            crate::barriers::resource_barrier_host(
                self,
                &[transition(
                    card,
                    D3D12_RESOURCE_STATE_COMMON,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                )],
            );
            list2.WriteBufferImmediate(zeros.len() as u32, zeros.as_ptr(), None);
            crate::barriers::resource_barrier_host(
                self,
                &[transition(
                    card,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                )],
            );
        }
    }

    /// Before the list closes, if this recording charged the card's copy
    /// of the budget: its notes on mesh records go to the mapped words
    /// (read at the next submission), and it goes back to common.
    fn card_budget_out(&self) {
        if !self.deferred().budget_zeroed {
            return;
        }
        let (Some(Some(card)), Some(Some((mapped, _)))) =
            (self.card_budget.get(), self.budget.get())
        else {
            return;
        };
        // SAFETY: an open list; both buffers are the list's own. The
        // mapped one is promoted from common to the copy destination.
        unsafe {
            crate::barriers::resource_barrier_host(
                self,
                &[transition(
                    card,
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                )],
            );
            // The budget spent too, for the frame line (`BUDGET_SPENT`).
            self.list.CopyBufferRegion(mapped, 0, card, 0, 40);
            crate::barriers::resource_barrier_host(
                self,
                &[transition(
                    card,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                    D3D12_RESOURCE_STATE_COMMON,
                )],
            );
        }
    }

    /// A device-local unordered-access buffer of at least `size` bytes for
    /// clamped indirect arguments, reused across executions and resets of the
    /// list. Smaller buffers replaced mid-list stay alive until
    /// [`HostList::reset`].
    pub(crate) fn indirect_scratch(&self, size: u64) -> Option<ID3D12Resource> {
        let needed = size.max(64 << 10);
        let mut slot = self.indirect_args.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((buffer, cap)) = &*slot
            && *cap >= needed
        {
            return Some(buffer.clone());
        }
        let prev = slot.as_ref().map_or(0, |(_, cap)| *cap);
        let alloc = prev
            .saturating_mul(2)
            .max(needed)
            .next_multiple_of(64 << 10);
        // A piece of a heap of ours (`crate::heaps`): a clamp writes a place
        // of it before the execution it is for fetches there.
        let host = host()?;
        let buffer = crate::heaps::buffer(
            &host.device,
            crate::heaps::Kind::CardSmall,
            Pool::Bind,
            alloc,
            D3D12_RESOURCE_STATE_COMMON,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        )
        .or_else(|| host.uav_buffer(Pool::Bind, alloc))?;
        name(&buffer, || format!("indirect arguments {alloc:#x}"));
        let old = slot.replace((buffer.clone(), alloc));
        drop(slot);
        if let Some((old_buf, _)) = old {
            self.keep(&old_buf);
        }
        Some(buffer)
    }

    /// A place of `size` bytes in the list's indirect scratch buffer
    /// ([`HostList::indirect_scratch`]) that no earlier clamp of this
    /// recording wrote: from where the last one's ended, in a bigger buffer
    /// when the one in use is full (nothing of this recording read that
    /// one). A clamp's write is ordered after nothing, so it must not land
    /// where an earlier execution of the list fetches. The buffer and the
    /// offset.
    pub(crate) fn indirect_slot(&self, size: u64) -> Option<(ID3D12Resource, u64)> {
        let at = self.deferred().indirect_used;
        let buffer = self.indirect_scratch(at.checked_add(size)?)?;
        self.deferred().indirect_used = at + size;
        Some((buffer, at))
    }

    /// The list uses the buffer object `object` (`crate::bufobj`) while a
    /// write lock on it is open: noted once per object, and counted.
    /// Whether this was the list's first such use of it.
    pub(crate) fn note_open_use(&self, object: &std::sync::Arc<crate::bufobj::Object>) -> bool {
        let mut d = self.deferred();
        if d.open_uses.iter().any(|o| std::sync::Arc::ptr_eq(o, object)) {
            return false;
        }
        d.open_uses.push(object.clone());
        drop(d);
        #[cfg(feature = "diagnostics")]
        crate::bufobj::used_open(object);
        true
    }

    /// Diagnostics (the repeat check): whether the list noted a use of
    /// `object` under an open write lock ([`HostList::note_open_use`]) not
    /// yet taken.
    #[cfg(feature = "diagnostics")]
    pub(crate) fn noted_open_use(&self, object: &std::sync::Arc<crate::bufobj::Object>) -> bool {
        self.deferred().open_uses.iter().any(|o| std::sync::Arc::ptr_eq(o, object))
    }

    /// The buffer objects noted by [`HostList::note_open_use`] since the
    /// reset, taken (at the list's submission).
    pub(crate) fn take_open_uses(&self) -> Vec<std::sync::Arc<crate::bufobj::Object>> {
        std::mem::take(&mut self.deferred().open_uses)
    }

    /// What the list's refreshes are at: its number and how often
    /// `refreshed` was emptied since. While the key is the same, a refresh
    /// the list asked for is in `refreshed`.
    pub(crate) fn refresh_key(&self) -> (u64, u64) {
        (self.id(), self.refresh_epoch.load(Ordering::Relaxed))
    }

    /// Diagnostics (the repeat check): whether the list asked a refresh of
    /// `len` bytes at `address` of `shadow` since `refreshed` was last
    /// emptied.
    #[cfg(feature = "diagnostics")]
    pub(crate) fn refresh_asked(&self, shadow: &std::sync::Arc<crate::shadow::Shadow>, address: usize, len: usize) -> bool {
        self.deferred().refreshed.contains(&(std::sync::Arc::as_ptr(shadow) as usize, address, len))
    }

    /// Holds host copy `shadow` (one whose card buffer is the layer's,
    /// `crate::shadow::Shadow::only_held`) until the list is reset, once
    /// however often it is asked: the copy holds its buffer, and the
    /// submission's plan counts it as read by the list. Whether this was
    /// the list's first hold of it. A copy asked again while it is at its
    /// place in `held_lately` takes no lock (a table's entries ask once per
    /// list and view, `crate::draw`'s `Seen`; root views, vertex buffers
    /// and the heap pass ask at their every use).
    pub(crate) fn hold_copy(&self, shadow: &std::sync::Arc<crate::shadow::Shadow>) -> bool {
        let copy = std::sync::Arc::as_ptr(shadow) as usize;
        // (A copy is its own line of memory at least: the bits above 6.)
        let lately = &self.held_lately[(copy >> 6) % HELD_LATELY];
        let first = if lately.load(Ordering::Relaxed) == copy {
            false
        } else {
            let mut deferred = self.deferred();
            let first = match deferred.copies_held.entry(copy) {
                std::collections::hash_map::Entry::Vacant(v) => {
                    v.insert(shadow.clone());
                    true
                }
                std::collections::hash_map::Entry::Occupied(_) => false,
            };
            lately.store(copy, Ordering::Relaxed);
            first
        };
        #[cfg(feature = "diagnostics")]
        {
            use crate::descriptor::host::drawstat;
            drawstat::add(if first { drawstat::COPIES_HELD } else { drawstat::COPIES_HELD_AGAIN }, 1);
        }
        first
    }

    /// Diagnostics (the repeat check): whether the list holds `shadow`.
    #[cfg(feature = "diagnostics")]
    pub(crate) fn holds_copy(&self, shadow: &std::sync::Arc<crate::shadow::Shadow>) -> bool {
        self.deferred().copies_held.contains_key(&(std::sync::Arc::as_ptr(shadow) as usize))
    }

    /// Keeps `object` alive until the list is reset.
    pub(crate) fn keep(&self, object: &impl Interface) {
        let mut deferred = self.deferred();
        // Once per list: a pipeline and its root signature are named at
        // every change of pipeline, and one hold keeps them.
        if deferred.kept_ids.insert(object.as_raw() as usize)
            && let Ok(object) = object.cast::<windows::core::IUnknown>()
        {
            deferred.kept.push(object);
        }
    }

    /// Keeps a state-only COM object (such as a bound descriptor heap) alive
    /// until the list is reset, without marking the list touched or non-idle.
    pub(crate) fn keep_state(&self, object: &impl Interface) {
        let mut deferred = self.deferred();
        if deferred.kept_ids.insert(object.as_raw() as usize)
            && let Ok(object) = object.cast::<windows::core::IUnknown>()
        {
            deferred.kept_state.push(object);
        }
    }

    #[cfg(test)]
    pub(crate) fn kept_for_test(&self, object: &impl Interface) -> bool {
        self.deferred().kept_ids.contains(&(object.as_raw() as usize))
    }

    #[cfg(test)]
    pub(crate) fn idle_for_test(&self) -> bool {
        self.idle()
    }

    /// Whether this is the list's first sight of `id` since its reset: the
    /// address of a thing alive that the list then holds as one
    /// ([`HostList::hold`]), among the objects' own ([`HostList::keep`]).
    pub(crate) fn first(&self, id: usize) -> bool {
        self.deferred().kept_ids.insert(id)
    }

    /// Keeps `thing` until the list is reset (after it has run, or without
    /// running).
    pub(crate) fn hold(&self, thing: Box<dyn std::any::Any + Send>) {
        self.deferred().held.push(thing);
    }

    /// The title's occlusion queries on the list (`crate::query`).
    pub(crate) fn queries(&self) -> &crate::query::OnList {
        &self.queries
    }

    /// The list's number since its last reset ([`HostList::id`]).
    pub(crate) fn id(&self) -> u64 {
        self.id.load(Ordering::Relaxed)
    }

    /// What `crate::barriers` keeps of the list's draws and barrier calls.
    #[cfg(feature = "diagnostics")]
    pub(crate) fn barrier_marks(&self) -> std::sync::MutexGuard<'_, crate::barriers::Marks> {
        self.barrier_marks.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether this is the first time since the reset that the list asks
    /// about `key` (a texture to bring up to date).
    pub(crate) fn first_use(&self, key: usize) -> bool {
        self.deferred().textures.insert(key)
    }

    /// Current per-list write generation of `source_copy` (0 if not written on
    /// this list).
    pub(crate) fn texture_write_gen(&self, source_copy: &std::sync::Arc<crate::resource::HostTexture>) -> u64 {
        let source_ptr = std::sync::Arc::as_ptr(source_copy) as usize;
        self.named
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&source_ptr)
            .map_or(0, |n| n.write_gen)
    }

    /// Whether alias `placed`'s `subresource` needs a refresh from
    /// `source_copy` at `write_gen` without marking it copied yet:
    /// `Some(true)` on the list's first read of `(placed, source_copy,
    /// subresource)`, `Some(false)` when `source_copy` was written since that
    /// subresource was last copied, and `None` when already up to date.
    pub(crate) fn alias_subresource_stale(
        &self,
        placed: usize,
        source_copy: &std::sync::Arc<crate::resource::HostTexture>,
        subresource: u32,
        write_gen: u64,
    ) -> Option<bool> {
        let source_ptr = std::sync::Arc::as_ptr(source_copy) as usize;
        alias_subresource_check(&self.deferred().alias_gen, placed, source_ptr, subresource, write_gen)
    }

    /// Records that `subresources` of alias `placed` have been copied from
    /// `source_copy` at `write_gen`.
    pub(crate) fn mark_alias_subresources_copied(
        &self,
        placed: usize,
        source_copy: &std::sync::Arc<crate::resource::HostTexture>,
        subresources: &[usize],
        write_gen: u64,
    ) {
        let source_ptr = std::sync::Arc::as_ptr(source_copy) as usize;
        let mut deferred = self.deferred();
        for &sub in subresources {
            deferred.alias_gen.insert((placed, source_ptr, sub as u32), write_gen);
        }
    }

    /// Runs `work` when the list is submitted, in order with its copies.
    /// `work` may write title memory (refreshes after it copy again).
    pub(crate) fn defer(&self, work: impl Fn() + Send + 'static) {
        let mut deferred = self.deferred();
        deferred.copies.push(Step::Run(Box::new(work)));
        deferred.refreshed.clear();
        self.refresh_epoch.fetch_add(1, Ordering::Relaxed);
    }

    /// As [`HostList::defer`], for work that writes only host memory.
    pub(crate) fn defer_host(&self, work: impl Fn() + Send + 'static) {
        self.deferred().copies.push(Step::Host(Box::new(work)));
    }

    /// As [`HostList::defer_host`], recording the title-memory range
    /// `[src, src + len)` read by `work` so late-wait / relay waits for
    /// in-flight writes to that range.
    pub(crate) fn defer_host_read(&self, src: *const u8, len: usize, work: impl Fn() + Send + 'static) {
        self.deferred()
            .copies
            .push(Step::HostRead(src as usize, len, Box::new(work)));
    }

    /// Runs the list's submission-time steps; refreshes go into `batch`
    /// (the title's big buffers, a 174 MB one among them, are read by most
    /// lists of a submission, through many ranges).
    fn run_deferred(&self, batch: &mut Batch) {
        #[cfg(feature = "diagnostics")]
        use crate::copystat::{C, add};
        let _zone = larp_tracy::zone!("steps of a list");
        #[cfg(feature = "diagnostics")]
        crate::texlevels::submitted(std::ptr::from_ref(self) as usize, started());
        {
            let mut deferred = self.deferred();
            // Fills held for a close that did not come; with the check,
            // those done at the close against their sources now.
            deferred.at_close.run(false);
            #[cfg(feature = "diagnostics")]
            deferred.at_close.check();
            // Diagnostics: the constants read in the heap view, as a fill
            // done now would copy them.
            #[cfg(feature = "diagnostics")]
            deferred.heap_constants.take();
            // Diagnostics, with the fed heap's check: what the list reads in
            // the fed heap against what went up, before this submission's
            // copies are sent.
            #[cfg(feature = "diagnostics")]
            deferred.fed_reads.check();
        }
        // Diagnostics: the pass recorder's executions on the list get their
        // submission (`crate::passrec`).
        #[cfg(feature = "diagnostics")]
        crate::passrec::submitted(self);
        self.card_declared.lock().unwrap_or_else(|e| e.into_inner()).clear();
        self.card_closed.lock().unwrap_or_else(|e| e.into_inner()).clear();
        for step in &self.deferred().copies {
            // The profiler's zone of the step, by kind (fine zones).
            let _zone = if larp_tracy::fine() {
                use larp_tracy::location as at;
                larp_tracy::Zone::at(match step {
                    Step::Copy(..) => at!("step: title buffer copy"),
                    Step::Fill(..) => at!("step: fill of upload memory"),
                    Step::Refresh(..) => at!("step: refresh"),
                    Step::Exact(..) => at!("step: exact refresh"),
                    Step::Run(_) => at!("step: work that may write title memory"),
                    Step::Host(_) | Step::HostRead(..) => at!("step: host work"),
                    Step::GpuWrite(..) => at!("step: shader writes declared"),
                })
            } else {
                larp_tracy::Zone::off()
            };
            // Timed only where it is counted (the CPU's copies, fills and
            // steps of ours): most steps are refreshes and shader-write
            // declarations, 14,000 a frame, and a clock read each was part
            // of a run's 2.3% of the submitting thread in the clock.
            let started = matches!(step, Step::Copy(..) | Step::Fill(..) | Step::Run(_) | Step::Host(_) | Step::HostRead(..))
                .then(std::time::Instant::now);
            let since = || started.map_or(0, |s| s.elapsed().as_micros() as u64);
            let copied = match step {
                &Step::Copy(dst, src, len, made) => {
                    #[cfg(feature = "diagnostics")]
                    {
                        add(C::Copies, 1);
                        add(C::CopyBytes, len as u64);
                    }
                    #[cfg(not(feature = "diagnostics"))]
                    let _ = made;
                    // On the card, behind the flights ([`copy_late`]).
                    if let Some((source, dest, extra)) = PLANNED.with(|p| match p.borrow().get(&(step as *const Step as usize)) {
                        Some(Planned::Copy(a, b, _, _, extra)) => Some((a.clone(), b.clone(), extra.clone())),
                        _ => None,
                    }) {
                        self.copy_on_card(&source, &dest, dst, src, len, batch);
                        CARD_ORDER[0].fetch_add(1, Ordering::Relaxed);
                        CARD_ORDER[1].fetch_add(len as u64, Ordering::Relaxed);
                        // Other copies over the destination's bytes that the
                        // submission refreshes after the copy: the same.
                        for (other, a, b) in &extra {
                            self.copy_on_card(&source, other, *a, src + (a - dst), b - a, batch);
                            CARD_ORDER[8].fetch_add(1, Ordering::Relaxed);
                        }
                        #[cfg(feature = "diagnostics")]
                        crate::safecopy::count_step(made, crate::safecopy::how::CARD, len);
                        continue;
                    }
                    batch.title_written();
                    let _phase = crate::vmcalls::enter(crate::vmcalls::Phase::Steps);
                    let read = crate::safecopy::step();
                    copy_mapped(dst as *mut u8, src as *const u8, len, true);
                    #[cfg(feature = "diagnostics")]
                    crate::safecopy::count_step(made, read.how(), len);
                    drop(read);
                    // With the submission's one asking: the journal learns it.
                    crate::watch::wrote(dst, len);
                    len
                }
                &Step::Fill(dst, src, len, made) => {
                    #[cfg(feature = "diagnostics")]
                    {
                        add(C::Copies, 1);
                        add(C::CopyBytes, len as u64);
                    }
                    #[cfg(not(feature = "diagnostics"))]
                    let _ = made;
                    // On the card, in the list's prelude ([`fill_late`]).
                    if let Some((shadow, chunk, at, from)) = PLANNED.with(|p| match p.borrow().get(&(step as *const Step as usize)) {
                        Some(Planned::Fill(shadow, chunk, at, from, ..)) => Some((shadow.clone(), chunk.clone(), *at, *from)),
                        _ => None,
                    }) {
                        // The title's bytes there first (the refresh leaves
                        // what the shaders are writing alone); they go up
                        // ahead of the lists.
                        batch.add(&shadow, src, len, Ask::sized(Who::Fill, len as u64));
                        self.card_fills.lock().unwrap_or_else(|e| e.into_inner()).push((chunk, at, shadow, from, len as u64));
                        FILL_LATE[0].fetch_add(1, Ordering::Relaxed);
                        FILL_LATE[4].fetch_add(len as u64, Ordering::Relaxed);
                        #[cfg(feature = "diagnostics")]
                        crate::safecopy::count_step(made, crate::safecopy::how::CARD, len);
                        continue;
                    }
                    let _phase = crate::vmcalls::enter(crate::vmcalls::Phase::Steps);
                    // Its source in place where views the runtime mapped
                    // show it (`crate::safecopy::read`).
                    let read = crate::safecopy::step();
                    copy_mapped(dst as *mut u8, src as *const u8, len, false);
                    #[cfg(feature = "diagnostics")]
                    crate::safecopy::count_step(made, read.how(), len);
                    drop(read);
                    len
                }
                Step::Refresh(shadow, address, len, ask) => {
                    #[cfg(feature = "diagnostics")]
                    {
                        add(C::Refreshes, 1);
                        add(C::RefreshBytes, *len as u64);
                    }
                    // What other copies' shaders write there, from them on
                    // the card behind the flights ([`refresh_late`]): those
                    // bytes closed to this copy's refreshes first (the
                    // refresh leaves them as they are), until this flight
                    // lands.
                    PLANNED.with(|p| {
                        if let Some(Planned::Refresh(pieces)) = p.borrow().get(&(step as *const Step as usize)) {
                            for (source, a, b) in pieces {
                                if let (Some(from), Some(to)) = (source.offset_in(*a as u64), shadow.offset_in(*a as u64)) {
                                    {
                                        let _phase = crate::vmcalls::enter(crate::vmcalls::Phase::Declare);
                                        shadow.closing(*a, b - a);
                                    }
                                    self.card_closed.lock().unwrap_or_else(|e| e.into_inner()).push((
                                        shadow.clone(),
                                        *a,
                                        b - a,
                                        source.clone(),
                                    ));
                                    CARD_COPIES.with(|c| {
                                        c.borrow_mut().push(CardCopy {
                                            src: source.clone(),
                                            from,
                                            dst: shadow.clone(),
                                            to,
                                            len: (b - a) as u64,
                                        })
                                    });
                                    CARD_ORDER[4].fetch_add((b - a) as u64, Ordering::Relaxed);
                                }
                            }
                            CARD_ORDER[3].fetch_add(1, Ordering::Relaxed);
                            if !shadow.carded() {
                                CARD_ORDER[9].fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    });
                    batch.add(shadow, *address, *len, *ask);
                    continue;
                }
                Step::Exact(shadow, address, len, ask) => {
                    #[cfg(feature = "diagnostics")]
                    {
                        add(C::Refreshes, 1);
                        add(C::RefreshBytes, *len as u64);
                    }
                    batch.add_exact(shadow, *address, *len, *ask);
                    continue;
                }
                Step::Run(work) | Step::Host(work) | Step::HostRead(_, _, work) => {
                    if matches!(step, Step::Run(_)) {
                        batch.title_written();
                    }
                    let phase = crate::vmcalls::enter(crate::vmcalls::Phase::Steps);
                    work();
                    drop(phase);
                    // It wrote title memory, where is not known here: the
                    // submission's one asking ends, later refreshes ask anew.
                    if matches!(step, Step::Run(_)) {
                        crate::watch::ask_once_end();
                    }
                    #[cfg(feature = "diagnostics")]
                    {
                        add(C::Runs, 1);
                        add(C::RunUs, since());
                    }
                    continue;
                }
                Step::GpuWrite(shadow, address, len) => {
                    // The shaders start from the title's data: this copy's
                    // pending refresh first. The other copies' wait for
                    // the next flush of all (flushing all of them at every
                    // range a dispatch writes made thousands of write-watch
                    // askings a frame).
                    if batch.has(shadow) {
                        let _phase = crate::vmcalls::enter(crate::vmcalls::Phase::RefreshOne);
                        batch.flush_one(shadow);
                    }
                    #[cfg(feature = "diagnostics")]
                    let snapshot = std::time::Instant::now();
                    let _phase = crate::vmcalls::enter(crate::vmcalls::Phase::Declare);
                    shadow.writing(*address, *len);
                    #[cfg(feature = "diagnostics")]
                    {
                        add(C::GpuWrites, 1);
                        add(C::SnapshotUs, snapshot.elapsed().as_micros() as u64);
                    }
                    continue;
                }
            };
            PREPARING[0].fetch_add(since(), Ordering::Relaxed);
            PREPARING[1].fetch_add(copied as u64, Ordering::Relaxed);
        }
    }
}

/// A submission's refreshes of host copies run on several threads, a copy
/// to a thread, when a flush holds four or more.
///
/// A submission brings some sixty copies up to date: for each, the pages
/// the title wrote are asked for and read through the kernel into the
/// copy. One after the other on the submitting thread that was the frame
/// line's "copies", 45-50 ms a frame, and the copies have nothing to do
/// with one another: each refresh writes its own copy and its own notes,
/// and reads title memory. So the copies of a flush are spread over the
/// threads kept for the snapshots (`crate::shadow::wide`). The write-watch
/// journal and the guards are behind their own locks, as they are for the
/// title's threads.
const WIDE_FROM: usize = 4;

/// Since the last frame-rate line: flushes spread
/// over threads, their wall time (us), their jobs (a copy each), the jobs'
/// summed time, the longest job of each flush summed, and the time the
/// submitting thread spent in jobs itself.
static WIDE_REFRESH: [std::sync::atomic::AtomicU64; 6] = [const { std::sync::atomic::AtomicU64::new(0) }; 6];

/// A submission's refreshes not done yet, merged per buffer copy into the
/// range that covers them: done before a step that writes title memory or
/// gives a range to shaders, and before the lists run.
///
/// Also the textures brought up to date in the submission so far: most
/// lists of a world submission sample the same textures, and a texture in
/// physical-page memory is hashed whole each time it is checked. Checked
/// once, it is checked again only after a step that writes title memory.
#[derive(Default)]
struct Batch {
    refreshes: Vec<Gathered>,
    /// Where each copy (by address) is in `refreshes`: the list that makes
    /// the heap's buffers ready adds some 4,100 copies, and searching them
    /// for every refresh of a submission was tens of millions of
    /// comparisons a frame.
    index: FastMap<usize, usize>,
}

/// What a batch has gathered for one copy.
struct Gathered {
    shadow: std::sync::Arc<crate::shadow::Shadow>,
    /// The first span of plain refreshes (`Step::Refresh`; `from > to`: none).
    from: usize,
    to: usize,
    /// Additional sorted, disjoint plain-refresh spans kept separate when
    /// bridging their gap would cross a GPU-owned taken buffer (empty in the
    /// common case).
    extra: Vec<(usize, usize)>,
    /// The ranges to bring up to date exactly (`Step::Exact`).
    exact: Vec<(usize, usize)>,
    /// With `LARP_ASK_WHY=1`: the plain refreshes (address, bytes, who
    /// asked) and the exact ones (`crate::askwhy`), in order.
    #[cfg(feature = "diagnostics")]
    members: Vec<(usize, usize, Ask)>,
    #[cfg(feature = "diagnostics")]
    exact_members: Vec<(usize, usize, Ask)>,
}

/// Inserts `range` into the sorted, non-overlapping spans `first` + `extra`,
/// merging adjacent spans only when the gap between them does not satisfy
/// `touches_taken`.
fn merge_refresh_span(
    first: &mut (usize, usize),
    extra: &mut Vec<(usize, usize)>,
    range: (usize, usize),
    touches_taken: impl Fn(usize, usize) -> bool,
) {
    let mut all = Vec::with_capacity(extra.len() + 2);
    all.push(*first);
    all.extend(extra.drain(..));
    all.push(range);
    all.sort_unstable_by_key(|&(a, _)| a);
    let mut out: Vec<(usize, usize)> = Vec::with_capacity(all.len());
    for (a, b) in all {
        match out.last_mut() {
            Some(last) if a <= last.1 || !touches_taken(last.1, a - last.1) => {
                last.1 = last.1.max(b);
            }
            _ => out.push((a, b)),
        }
    }
    *first = out[0];
    extra.extend(out.into_iter().skip(1));
}

/// Fast-path wrapper around [`merge_refresh_span`]: merges `range` into
/// `first` without allocation when `extra` is empty and the gap does not
/// satisfy `gap_blocked`.
fn add_refresh_span(
    first: &mut (usize, usize),
    extra: &mut Vec<(usize, usize)>,
    range: (usize, usize),
    gap_blocked: impl Fn(usize, usize) -> bool,
) {
    if extra.is_empty() {
        let (gap_lo, gap_hi) = if range.1 < first.0 {
            (range.1, first.0)
        } else if first.1 < range.0 {
            (first.1, range.0)
        } else {
            (0, 0)
        };
        if gap_lo == gap_hi || !gap_blocked(gap_lo, gap_hi - gap_lo) {
            *first = (first.0.min(range.0), first.1.max(range.1));
            return;
        }
    }
    merge_refresh_span(first, extra, range, gap_blocked);
}

impl Batch {
    /// The copy's entry, made if it has none.
    fn entry(&mut self, shadow: &std::sync::Arc<crate::shadow::Shadow>) -> &mut Gathered {
        let key = std::sync::Arc::as_ptr(shadow) as usize;
        let at = match self.index.get(&key) {
            Some(&at) => at,
            None => {
                self.index.insert(key, self.refreshes.len());
                self.refreshes.push(Gathered {
                    shadow: shadow.clone(),
                    from: usize::MAX,
                    to: 0,
                    extra: Vec::new(),
                    exact: Vec::new(),
                    #[cfg(feature = "diagnostics")]
                    members: Vec::new(),
                    #[cfg(feature = "diagnostics")]
                    exact_members: Vec::new(),
                });
                self.refreshes.len() - 1
            }
        };
        &mut self.refreshes[at]
    }

    fn add(&mut self, shadow: &std::sync::Arc<crate::shadow::Shadow>, address: usize, len: usize, ask: Ask) {
        let end = address.saturating_add(len);
        let r = self.entry(shadow);
        if r.from > r.to {
            (r.from, r.to) = (address, end);
        } else {
            let (owned, window) = (r.shadow.owned(), r.shadow.window());
            let mut first = (r.from, r.to);
            add_refresh_span(&mut first, &mut r.extra, (address, end), |a, n| {
                !owned && crate::regions::gap_may_be_taken(a, n, window)
            });
            (r.from, r.to) = first;
        }
        #[cfg(feature = "diagnostics")]
        if crate::askwhy::on() {
            r.members.push((address, len, ask));
        }
        #[cfg(not(feature = "diagnostics"))]
        let _ = ask;
    }

    /// A range of `shadow`'s copy to bring up to date exactly
    /// (`Step::Exact`).
    fn add_exact(&mut self, shadow: &std::sync::Arc<crate::shadow::Shadow>, address: usize, len: usize, ask: Ask) {
        let r = self.entry(shadow);
        r.exact.push((address, address + len));
        #[cfg(feature = "diagnostics")]
        if crate::askwhy::on() {
            r.exact_members.push((address, len, ask));
        }
        #[cfg(not(feature = "diagnostics"))]
        let _ = ask;
    }

    /// Whether a refresh of `shadow`'s copy is gathered.
    fn has(&self, shadow: &std::sync::Arc<crate::shadow::Shadow>) -> bool {
        self.index.contains_key(&(std::sync::Arc::as_ptr(shadow) as usize))
    }

    /// Before shaders are given a range of `shadow`'s copy: its pending
    /// refresh is done, the others stay pending.
    fn flush_one(&mut self, shadow: &std::sync::Arc<crate::shadow::Shadow>) {
        let Some(at) = self.index.remove(&(std::sync::Arc::as_ptr(shadow) as usize)) else {
            return;
        };
        let gathered = self.refreshes.swap_remove(at);
        // The last entry took its place.
        if let Some(moved) = self.refreshes.get(at) {
            self.index.insert(std::sync::Arc::as_ptr(&moved.shadow) as usize, at);
        }
        Self::update(gathered);
    }

    /// Brings what was gathered for a copy up to date, timed.
    fn update(gathered: Gathered) {
        let Gathered { shadow, from, to, extra, .. } = &gathered;
        // (Plain refreshes there were: `from` is their lowest address.)
        if from <= to {
            for (span_from, span_to) in std::iter::once((*from, *to)).chain(extra.iter().copied()) {
                // Why it asks (`crate::askwhy`).
                #[cfg(feature = "diagnostics")]
                let why = !gathered.members.is_empty();
                #[cfg(feature = "diagnostics")]
                if why {
                    crate::askwhy::begin();
                }
                let started = std::time::Instant::now();
                let copied = shadow.update(span_from, span_to - span_from);
                let us = started.elapsed().as_micros() as u64;
                #[cfg(feature = "diagnostics")]
                if why {
                    if extra.is_empty() {
                        crate::askwhy::end(shadow, span_from, span_to, &gathered.members, crate::askwhy::Unit::Update);
                    } else {
                        let part: Vec<_> = gathered
                            .members
                            .iter()
                            .copied()
                            .filter(|&(a, n, _)| a >= span_from && a.saturating_add(n) <= span_to)
                            .collect();
                        crate::askwhy::end(shadow, span_from, span_to, &part, crate::askwhy::Unit::Update);
                    }
                }
                #[cfg(feature = "diagnostics")]
                crate::copystat::range(span_from, span_to - span_from, us, 0);
                PREPARING[0].fetch_add(us, Ordering::Relaxed);
                PREPARING[1].fetch_add(copied as u64, Ordering::Relaxed);
            }
        }
        if !gathered.exact.is_empty() {
            let started = std::time::Instant::now();
            let (ranges, copied, busy) = shadow.take_exact(&gathered.exact);
            let us = started.elapsed().as_micros() as u64;
            #[cfg(feature = "diagnostics")]
            crate::rootsize::taken_exact(ranges, copied as u64, busy as u64, us);
            #[cfg(not(feature = "diagnostics"))]
            let _ = (ranges, busy);
            #[cfg(feature = "diagnostics")]
            if !gathered.exact_members.is_empty() {
                let low = gathered.exact.iter().map(|r| r.0).min().unwrap_or(0);
                let high = gathered.exact.iter().map(|r| r.1).max().unwrap_or(0);
                crate::askwhy::end(shadow, low, high, &gathered.exact_members, crate::askwhy::Unit::Exact);
            }
            PREPARING[0].fetch_add(us, Ordering::Relaxed);
            PREPARING[1].fetch_add(copied as u64, Ordering::Relaxed);
        }
    }

    /// Before a step that writes title memory: pending refreshes are done
    /// first.
    fn title_written(&mut self) {
        self.flush();
    }

    fn flush(&mut self) {
        let _zone = larp_tracy::zone!("flush: refreshes");
        self.index.clear();
        let _phase = crate::vmcalls::enter(if self.refreshes.len() >= WIDE_FROM {
            crate::vmcalls::Phase::RefreshWide
        } else {
            crate::vmcalls::Phase::RefreshSmall
        });
        // One write-watch asking for the copies that lie close together,
        // not one per copy (skipped when `ask_once` already covers the submission).
        let ahead = self.refreshes.len() > 1 && !crate::watch::kept();
        if ahead {
            let started = std::time::Instant::now();
            let ranges: Vec<(usize, usize)> = self
                .refreshes
                .iter()
                .filter(|r| r.from <= r.to && !r.shadow.unwatched())
                .flat_map(|r| std::iter::once((r.from, r.to)).chain(r.extra.iter().copied()))
                .collect();
            crate::watch::ask_ahead(&ranges);
            PREPARING[0].fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
        }
        if self.refreshes.len() >= WIDE_FROM {
            // Each copy on its own, several at a time: a copy's refresh
            // writes that copy and reads title memory, nothing of another's.
            // The time counted is the time it took, not the threads' sum.
            let started = std::time::Instant::now();
            let before = PREPARING[0].load(Ordering::Relaxed);
            // Diagnostics ([`WIDE_REFRESH`]): each job's time, the longest,
            // and the submitting thread's own share.
            let me = std::thread::current().id();
            let times = std::sync::Arc::new([const { std::sync::atomic::AtomicU64::new(0) }; 3]);
            let n = self.refreshes.len() as u64;
            let jobs: Vec<Box<dyn FnOnce() + Send>> = self
                .refreshes
                .drain(..)
                .map(|gathered| {
                    let times = times.clone();
                    Box::new(move || {
                        let at = std::time::Instant::now();
                        Self::update(gathered);
                        let us = at.elapsed().as_micros() as u64;
                        times[0].fetch_add(us, Ordering::Relaxed);
                        times[1].fetch_max(us, Ordering::Relaxed);
                        if std::thread::current().id() == me {
                            times[2].fetch_add(us, Ordering::Relaxed);
                        }
                    }) as Box<dyn FnOnce() + Send>
                })
                .collect();
            crate::shadow::wide_run(jobs);
            let wall = started.elapsed().as_micros() as u64;
            for (i, v) in [1, wall, n, times[0].load(Ordering::Relaxed), times[1].load(Ordering::Relaxed), times[2].load(Ordering::Relaxed)]
                .into_iter()
                .enumerate()
            {
                WIDE_REFRESH[i].fetch_add(v, Ordering::Relaxed);
            }
            let summed = PREPARING[0].load(Ordering::Relaxed).saturating_sub(before);
            PREPARING[0].fetch_sub(summed.saturating_sub(started.elapsed().as_micros() as u64), Ordering::Relaxed);
        } else {
            for gathered in self.refreshes.drain(..) {
                Self::update(gathered);
            }
        }
        if ahead {
            crate::watch::ask_ahead_done();
        }
    }
}

/// Copies title memory at submission. The ranges were checked against their
/// resources when recorded, but the title may since have unmapped pages of
/// them (tiled memory, page mappings), which read as zeros here; a title
/// destination (`title_dst`) that is not all mapped is left alone.
///
/// The source is read through the kernel (`ReadProcessMemory`), which
/// reports an unmapped page instead of faulting. Asking `VirtualQuery` first
/// cost about 2 ms per copy in the title's big pools (it walks the page
/// tables to the region's end), which made copies run at 100-200 MB/s.
#[track_caller]
pub(crate) fn copy_mapped(dst: *mut u8, src: *const u8, len: usize, title_dst: bool) {
    let _zone = larp_tracy::zone_fine!("copy of title memory");
    // A title copy to or from a piece's address (`crate::pieces`) is made
    // on the card (`crate::list` `copy_owned`); here it is refused.
    if title_dst && (crate::pieces::holds(dst as u64, len as u64) || crate::pieces::holds(src as u64, len as u64)) {
        crate::pieces::refused(crate::pieces::Refused::TitleCopy, dst as u64, len as u64);
        return;
    }
    // Into a live piece's system copy: the piece does not see it (counted).
    #[cfg(feature = "diagnostics")]
    if title_dst {
        crate::pieces::ours(dst as usize, len, crate::pieces::Ours::TitleCopy);
    }
    // A source in a buffer the GPU owns (`crate::wcheap`): its bytes there
    // are not the GPU's; counted by reader.
    if crate::regions::touches_taken(src as usize, len) {
        crate::regions::stale_read(src as usize, len, std::panic::Location::caller());
    }
    if len == 0 {
        return;
    }
    #[cfg(feature = "diagnostics")]
    crate::regions::read_any(src as usize, len);
    #[cfg(feature = "diagnostics")]
    if title_dst {
        crate::regions::into(dst as usize, len);
    }
    // A title destination that is not all mapped is left alone. Asking
    // Windows first (`VirtualQuery`) walks the page tables to the end of
    // the destination's region: in the title's big blocks that is
    // milliseconds a copy, and it was a seventh of the submitting thread's
    // time in gameplay (one run: 71 of 500 looks). The kernel's copy below
    // says the same when it fails, so the question is only asked then.
    // The kernel writes the destination: it must not be guarded. Its
    // consumers are told when this is dropped, at the function's end,
    // whichever way below the bytes went in.
    let _written = title_dst.then(|| {
        // A title copy carried out in title memory: buffer objects of
        // `crate::bufobj`'s class there leave it.
        crate::bufobj::layer_writes(dst as usize, len);
        crate::watch::writing(dst as usize, len)
    });
    #[cfg(feature = "diagnostics")]
    let moved = std::time::Instant::now();
    // Into title memory: through the kernel (its protection is the
    // title's, or ours just given back; `crate::safecopy` reads in place
    // only into memory of ours).
    let whole = read_to(src, dst, len, !title_dst);
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::MoveUs, moved.elapsed().as_micros() as u64);
    if whole {
        return;
    }
    // The copy failed: a source page is not there, or the destination is
    // not all mapped. Then the destination stays as it is (the kernel may
    // have written its first pages).
    if title_dst && !crate::texture::committed(dst, len) {
        return;
    }
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::Fallbacks, 1);
    #[cfg(feature = "diagnostics")]
    let sparse = std::time::Instant::now();
    if !title_dst && len >= 64 << 10 {
        read_sparse(src, dst, len);
    } else {
        read_pieces(src, dst, len, !title_dst);
    }
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::SparseUs, sparse.elapsed().as_micros() as u64);
}

/// After a failed bulk read into host memory, skip contiguous holes. Never
/// cache the query across copies: the title may remap the same address.
fn read_sparse(src: *const u8, dst: *mut u8, len: usize) {
    let _zone = larp_tracy::zone!("read around unmapped pages");
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_NOACCESS, VirtualQuery,
    };
    let mut offset = 0;
    while offset < len {
        let at = src.wrapping_add(offset);
        let to = dst.wrapping_add(offset);
        let remaining = len - offset;
        // SAFETY: the query inspects an address and fills a local structure.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        let size = unsafe { VirtualQuery(at.cast(), &mut info, size_of_val(&info)) };
        let n = (info.BaseAddress as usize).saturating_add(info.RegionSize)
            .saturating_sub(at as usize).min(remaining);
        if size != size_of_val(&info) || n == 0 {
            read_pieces(at, to, remaining, true);
            break;
        }
        // Diagnostics: a guard page in a copy's range (a thread's stack
        // beside title memory), said once per region.
        #[cfg(feature = "diagnostics")]
        if info.State == MEM_COMMIT && info.Protect & windows_sys::Win32::System::Memory::PAGE_GUARD != 0 {
            static SAID: Mutex<Vec<usize>> = Mutex::new(Vec::new());
            let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
            if said.len() < 64 && !said.contains(&(info.AllocationBase as usize)) {
                said.push(info.AllocationBase as usize);
                tracing::debug!(
                    copy = format_args!("{:#x}+{:#x}", src as usize, len),
                    region = format_args!("{:#x}+{:#x}", info.BaseAddress as usize, info.RegionSize),
                    allocation = format_args!("{:#x}", info.AllocationBase as usize),
                    "title memory copies: a copy spans a guard page, read as zeros (said once per region, the first 64)"
                );
            }
        }
        // A guard page (a thread's stack beside title memory)
        // holds nothing of the title's GPU data: zeros, without touching it
        // (reading it takes the guard off, or overflows a stack). Two runs
        // found copies of title memory reaching ten guard pages at
        // the bottom of thread stacks (a window at 0, windows in the low
        // heaps), each read through the kernel.
        let guard = info.Protect & windows_sys::Win32::System::Memory::PAGE_GUARD != 0;
        if info.State != MEM_COMMIT || info.Protect == PAGE_NOACCESS || guard {
            #[cfg(feature = "diagnostics")]
            crate::copystat::add(crate::copystat::C::Unmapped, n as u64);
            // SAFETY: this path is only used with a writable host destination.
            unsafe { to.write_bytes(0, n) };
        } else if !read(at, to, n) {
            // A mapping may change between query and read.
            read_pieces(at, to, n, true);
        }
        offset += n;
    }
}

fn read_pieces(src: *const u8, dst: *mut u8, len: usize, in_place: bool) {
    // Something is unmapped: page by page (64 KiB, then 4 KiB in a piece
    // that fails), zeros for what cannot be read.
    for_pieces(src as usize, len, 64 << 10, |at, n| {
        let to = dst.wrapping_add(at - src as usize);
        if !read_to(at as *const u8, to, n, in_place) {
            for_pieces(at, n, 4 << 10, |at, n| {
                let to = dst.wrapping_add(at - src as usize);
                if !read_to(at as *const u8, to, n, in_place) {
                    #[cfg(feature = "diagnostics")]
                    crate::copystat::add(crate::copystat::C::Unmapped, n as u64);
                    // SAFETY: inside the destination, which is mapped.
                    unsafe { to.write_bytes(0, n) };
                }
            });
        }
    });
}

/// Puts `lists` on `queue`, the one at `own` (a place in `lists`), if any
/// past the first, and those behind it in an ExecuteCommandLists call of
/// their own after the call of the lists before it. A buffer an earlier
/// list promoted to a write state stays in it to the end of the call
/// (implicit state decay comes only between calls): the card's compare of
/// copies reads such buffers as root views ([`Host::submit`]). No signal
/// or wait goes between the two calls.
fn execute(queue: &ID3D12CommandQueue, lists: &[Option<ID3D12CommandList>], own: Option<usize>) {
    let at = own_call_at(lists.len(), own);
    // SAFETY: closed lists and our queue.
    unsafe {
        if at > 0 {
            queue.ExecuteCommandLists(&lists[..at]);
        }
        queue.ExecuteCommandLists(&lists[at..]);
    }
}

/// Where [`execute`] splits `len` lists for a list at `own` to start a call
/// of its own: 0 for one call (no such list, or it is the first already).
fn own_call_at(len: usize, own: Option<usize>) -> usize {
    own.filter(|&at| at > 0 && at < len).unwrap_or(0)
}

#[cfg(test)]
#[test]
fn the_compare_starts_a_call_of_its_own_only_inside_the_group() {
    assert_eq!(own_call_at(5, Some(4)), 4);
    assert_eq!(own_call_at(5, Some(0)), 0);
    assert_eq!(own_call_at(5, Some(5)), 0);
    assert_eq!(own_call_at(5, None), 0);
    assert_eq!(own_call_at(1, Some(0)), 0);
    // A group that ends before the compare: `checked_sub` gave `None` for
    // one after it, and a place past its end splits nothing.
    assert_eq!(own_call_at(3, Some(7)), 0);
}

#[cfg(test)]
#[test]
fn merge_refresh_span_splits_across_taken_gaps_and_merges_safe_gaps() {
    // Taken buffer sits at [0x2000, 0x3000).
    let touches_taken = |a: usize, len: usize| {
        let b = a + len;
        a < 0x3000 && b > 0x2000
    };
    let mut first = (0x1000usize, 0x1200usize);
    let mut extra = Vec::new();
    // Disjoint range above the taken gap stays separate.
    merge_refresh_span(&mut first, &mut extra, (0x4000, 0x4200), touches_taken);
    assert_eq!(first, (0x1000, 0x1200));
    assert_eq!(extra, vec![(0x4000, 0x4200)]);
    // Range with a non-taken gap merges with the lower span only.
    merge_refresh_span(&mut first, &mut extra, (0x1800, 0x1900), touches_taken);
    assert_eq!(first, (0x1000, 0x1900));
    assert_eq!(extra, vec![(0x4000, 0x4200)]);
    // Range on the upper side merges with the upper span only.
    merge_refresh_span(&mut first, &mut extra, (0x3200, 0x3400), touches_taken);
    assert_eq!(first, (0x1000, 0x1900));
    assert_eq!(extra, vec![(0x3200, 0x4200)]);
    // A range that genuinely crosses the taken region merges everything.
    merge_refresh_span(&mut first, &mut extra, (0x1900, 0x3200), touches_taken);
    assert_eq!(first, (0x1000, 0x4200));
    assert!(extra.is_empty());

    // Reversed insertion order, zero-length refreshes, and exact half-open
    // boundaries (`0x2000` and `0x3000`) do not bridge across `[0x2000, 0x3000)`.
    let mut rev_first = (0x3000usize, 0x3100usize);
    let mut rev_extra = Vec::new();
    add_refresh_span(&mut rev_first, &mut rev_extra, (0x1F00, 0x2000), touches_taken);
    assert_eq!(rev_first, (0x1F00, 0x2000));
    assert_eq!(rev_extra, vec![(0x3000, 0x3100)]);
    add_refresh_span(&mut rev_first, &mut rev_extra, (0x1F00, 0x1F00), touches_taken);
    assert_eq!(rev_first, (0x1F00, 0x2000));
    assert_eq!(rev_extra, vec![(0x3000, 0x3100)]);
    // Contiguous intervals on a loose window inside a take-eligible heap still
    // coalesce while disjoint intervals stay split even before a buffer is taken.
    let mut win_first = (0x1000usize, 0x1200usize);
    let mut win_extra = Vec::new();
    add_refresh_span(&mut win_first, &mut win_extra, (0x1200, 0x1400), |_, _| true);
    assert_eq!(win_first, (0x1000, 0x1400));
    assert!(win_extra.is_empty());
    add_refresh_span(&mut win_first, &mut win_extra, (0x3000, 0x3200), |_, _| true);
    assert_eq!(win_first, (0x1000, 0x1400));
    assert_eq!(win_extra, vec![(0x3000, 0x3200)]);
}

/// The flights in `line`, oldest first.
fn flights_of(line: &Line) -> Vec<&Flight> {
    line.line
        .iter()
        .filter_map(|l| match l {
            Late::Run(flight) => Some(flight),
            _ => None,
        })
        .collect()
}

/// Says `flights` (oldest first, the order they land in; each host queue
/// runs its own in that order): their numbers, then each one's lists in
/// the order they run, each with its
/// pipelines (the title's programs it binds, and of the layer's own passes
/// the host ray-tracing builds and position copies) and, for the
/// first `noted` flights in a diagnostics build, the commands it noted
/// (`LARP_D3D12_DRED`). `what` heads every line; `error` says them as
/// errors, else as warnings.
fn say_flights(flights: &[&Flight], what: &str, noted: usize, error: bool) {
    macro_rules! say {
        ($($t:tt)*) => {
            if error { tracing::error!($($t)*) } else { tracing::warn!($($t)*) }
        };
    }
    let numbers: Vec<u64> = flights.iter().map(|f| f.number).collect();
    say!("{what}: {} flights, oldest first (the order they land in): submissions {numbers:?}", flights.len());
    for (i, f) in flights.iter().enumerate() {
        #[cfg(not(feature = "diagnostics"))]
        let _ = (i, noted);
        for (k, &n) in f.order.iter().enumerate() {
            let Some(list) = f.lists.get(n).map(crate::list::Detached::host) else { continue };
            let pipelines = list.pipelines.lock().unwrap_or_else(|e| e.into_inner()).clone();
            #[cfg(feature = "diagnostics")]
            let notes = list.notes.lock().unwrap_or_else(|e| e.into_inner());
            #[cfg(feature = "diagnostics")]
            let count = format!("{} commands noted, ", notes.len());
            #[cfg(not(feature = "diagnostics"))]
            let count = "";
            say!(
                "{what}, submission {} ({} queue, fence {}), list {n} ({} of {} as they run): {count}pipelines {pipelines:?}",
                f.number,
                crate::queues::name(f.queue),
                f.fence,
                k + 1,
                f.order.len()
            );
            #[cfg(feature = "diagnostics")]
            if i < noted {
                for note in notes.iter().take(400) {
                    say!("{what}, submission {}, list {n} command: {}", f.number, note.0.chars().take(6000).collect::<String>());
                }
            }
        }
    }
}

/// Diagnostics: the flights the card has not finished, as the line holds
/// them now, each with its lists' pipelines and host queue, and the first
/// one's noted commands (each host queue runs its flights in order, so the
/// card stands in that one or in the first of the other queue's). Said
/// when a wait for the card does not end ([`wait_card`]).
#[cfg(feature = "diagnostics")]
fn unfinished_flights() {
    // The waiter can already hold the submission lock. Never block its
    // progress (or the next removal check) behind the relay's line.
    let Ok(line) = LINE.try_lock() else { return };
    let flights = flights_of(&line);
    if flights.is_empty() {
        tracing::warn!("unfinished: no flight in the line");
        return;
    }
    say_flights(&flights, "unfinished", 1, false);
}

/// Outcome of a single bounded `WaitForSingleObject` slice (adapted from
/// `larpcity/larp` `11d75f2a` / `#3372`, GPL-3.0-or-later).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WaitSlice {
    Signaled,
    TimedOut,
    Failed(u32),
}

impl WaitSlice {
    fn from_win32(code: windows::Win32::Foundation::WAIT_EVENT) -> Self {
        use windows::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
        if code == WAIT_OBJECT_0 {
            Self::Signaled
        } else if code == WAIT_TIMEOUT {
            Self::TimedOut
        } else {
            Self::Failed(code.0)
        }
    }
}

/// Result of classifying a host fence value on a relay timeout or poll step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FenceRecheck {
    Incomplete(u64),
    Reached(u64),
    DeviceRemoved,
}

fn classify_fence_recheck(done: u64, target: u64, removed: bool) -> FenceRecheck {
    if removed || done == u64::MAX {
        FenceRecheck::DeviceRemoved
    } else if done >= target {
        FenceRecheck::Reached(done)
    } else {
        FenceRecheck::Incomplete(done)
    }
}

fn first_unobserved_signal(done: u64, sent: u64) -> Option<u64> {
    (done != u64::MAX && sent > done).then(|| done.saturating_add(1))
}

/// Pre-watchdog 1-second timeout slices at which the relay logs stall progress
/// (`1s`, `5s`, `10s`, `20s`).
fn relay_progress_secs(slice: u32) -> Option<u64> {
    match slice {
        0 => Some(1),
        4 => Some(5),
        9 => Some(10),
        19 => Some(20),
        _ => None,
    }
}

/// Outcome of up to `max_slices` bounded 1 s wait slices on a card event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CardWaitOutcome {
    Signaled,
    CompletedWithoutEvent(u64),
    DeviceRemoved,
    WaitFailed(u32),
    LongWait,
}

fn wait_card_bounded_recheck(
    max_slices: u32,
    mut wait_slice: impl FnMut(u32) -> WaitSlice,
    mut device_removed: impl FnMut() -> bool,
    mut recheck_fence: impl FnMut(&mut dyn FnMut() -> bool) -> FenceRecheck,
    mut on_live_timeout: impl FnMut(u32, u64),
) -> CardWaitOutcome {
    for slice in 0..max_slices {
        match wait_slice(slice) {
            WaitSlice::Signaled => return CardWaitOutcome::Signaled,
            WaitSlice::TimedOut => {
                if device_removed() {
                    return CardWaitOutcome::DeviceRemoved;
                }
                match recheck_fence(&mut device_removed) {
                    FenceRecheck::DeviceRemoved => return CardWaitOutcome::DeviceRemoved,
                    FenceRecheck::Reached(done) => return CardWaitOutcome::CompletedWithoutEvent(done),
                    FenceRecheck::Incomplete(done) => on_live_timeout(slice, done),
                }
            }
            WaitSlice::Failed(code) => {
                if device_removed() {
                    return CardWaitOutcome::DeviceRemoved;
                }
                return CardWaitOutcome::WaitFailed(code);
            }
        }
    }
    CardWaitOutcome::LongWait
}

fn wait_card_bounded(
    max_slices: u32,
    wait_slice: impl FnMut(u32) -> WaitSlice,
    device_removed: impl FnMut() -> bool,
    mut on_live_timeout: impl FnMut(u32),
) -> CardWaitOutcome {
    wait_card_bounded_recheck(
        max_slices,
        wait_slice,
        device_removed,
        |_| FenceRecheck::Incomplete(0),
        |slice, _| on_live_timeout(slice),
    )
}

/// Front flight metadata snapshotted while `LINE` is held before arming the
/// relay's card wait; `LINE` is dropped before any COM call, wait, or tracing.
#[derive(Clone, Copy, Debug)]
struct RelayWaitContext {
    flight: u64,
    kind: FlightKind,
    queue: usize,
    target: u64,
    done_at_arm: u64,
    submitted_at: std::time::Instant,
    list_count: usize,
    line_lists: usize,
    line_items: usize,
}

/// Maximum number of missed-event Win32 handles quarantined before the relay
/// switches to paced fence polling for the remainder of the process.
const RELAY_MAX_EVENT_QUARANTINES: usize = 8;

/// How the relay currently waits on a host queue fence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RelayWaitMode<E> {
    Event(E),
    Polling,
}

/// Owns the relay thread's wait event and retires handles that miss a completed
/// fence wake so a delayed delivery can never hit a recycled handle or cause a
/// spurious wake on a future wait.
struct RelayEventPool<E> {
    mode: RelayWaitMode<E>,
    quarantined: Vec<E>,
    max_quarantines: usize,
}

impl<E: Copy> RelayEventPool<E> {
    fn new(initial: E) -> Self {
        Self::with_limit(initial, RELAY_MAX_EVENT_QUARANTINES)
    }

    fn with_limit(initial: E, max_quarantines: usize) -> Self {
        Self {
            mode: RelayWaitMode::Event(initial),
            quarantined: Vec::new(),
            max_quarantines,
        }
    }

    fn mode(&self) -> RelayWaitMode<E> {
        self.mode
    }

    fn quarantined_len(&self) -> usize {
        self.quarantined.len()
    }

    /// Retires the current event handle without closing it and either allocates
    /// a fresh handle or switches to paced polling when `max_quarantines` is
    /// reached or allocation fails. Returns `true` when now in polling mode.
    fn quarantine_current(&mut self, create_event: impl FnOnce() -> Option<E>) -> bool {
        if let RelayWaitMode::Event(old) = self.mode {
            self.quarantined.push(old);
            if self.quarantined.len() < self.max_quarantines
                && let Some(fresh) = create_event()
            {
                self.mode = RelayWaitMode::Event(fresh);
                return false;
            }
            self.mode = RelayWaitMode::Polling;
            return true;
        }
        true
    }
}

/// Outcome of one bounded 60-slice cycle of `wait_relay_card`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RelayAttemptOutcome {
    Ready,
    RecoveredWithoutEvent {
        done: u64,
        quarantined: usize,
        switched_to_polling: bool,
    },
    RegistrationFailed {
        hresult: u32,
        done: u64,
    },
    DeviceRemoved,
    WaitFailed(u32),
    LongWait,
}

#[allow(clippy::too_many_arguments)]
fn relay_wait_cycle<E: Copy>(
    pool: &mut RelayEventPool<E>,
    target: u64,
    max_slices: u32,
    already_registered: bool,
    mut register_event: impl FnMut(u64, E) -> Result<(), u32>,
    mut wait_slice: impl FnMut(E, u32) -> WaitSlice,
    mut poll_slice: impl FnMut(u32) -> FenceRecheck,
    mut read_fence: impl FnMut() -> u64,
    mut device_removed: impl FnMut() -> bool,
    mut create_event: impl FnMut() -> Option<E>,
    mut on_live_timeout: impl FnMut(u32, u64),
) -> RelayAttemptOutcome {
    match pool.mode() {
        RelayWaitMode::Event(event) => {
            if !already_registered
                && let Err(hresult) = register_event(target, event)
            {
                if device_removed() {
                    return RelayAttemptOutcome::DeviceRemoved;
                }
                let done = read_fence();
                return match classify_fence_recheck(done, target, done >= target && device_removed()) {
                    FenceRecheck::DeviceRemoved => RelayAttemptOutcome::DeviceRemoved,
                    FenceRecheck::Reached(_) => RelayAttemptOutcome::Ready,
                    FenceRecheck::Incomplete(done) => RelayAttemptOutcome::RegistrationFailed { hresult, done },
                };
            }
            let outcome = wait_card_bounded_recheck(
                max_slices,
                |slice| wait_slice(event, slice),
                &mut device_removed,
                |check_removed| {
                    let done = read_fence();
                    classify_fence_recheck(done, target, done >= target && check_removed())
                },
                on_live_timeout,
            );
            match outcome {
                CardWaitOutcome::Signaled => RelayAttemptOutcome::Ready,
                CardWaitOutcome::CompletedWithoutEvent(done) => {
                    let switched_to_polling = pool.quarantine_current(&mut create_event);
                    RelayAttemptOutcome::RecoveredWithoutEvent {
                        done,
                        quarantined: pool.quarantined_len(),
                        switched_to_polling,
                    }
                }
                CardWaitOutcome::DeviceRemoved => RelayAttemptOutcome::DeviceRemoved,
                CardWaitOutcome::WaitFailed(code) => RelayAttemptOutcome::WaitFailed(code),
                CardWaitOutcome::LongWait => RelayAttemptOutcome::LongWait,
            }
        }
        RelayWaitMode::Polling => {
            for slice in 0..max_slices {
                match poll_slice(slice) {
                    FenceRecheck::DeviceRemoved => return RelayAttemptOutcome::DeviceRemoved,
                    FenceRecheck::Reached(_) => return RelayAttemptOutcome::Ready,
                    FenceRecheck::Incomplete(_) => {
                        if device_removed() {
                            return RelayAttemptOutcome::DeviceRemoved;
                        }
                        let done = read_fence();
                        match classify_fence_recheck(done, target, done >= target && device_removed()) {
                            FenceRecheck::DeviceRemoved => return RelayAttemptOutcome::DeviceRemoved,
                            FenceRecheck::Reached(_) => return RelayAttemptOutcome::Ready,
                            FenceRecheck::Incomplete(done) => on_live_timeout(slice, done),
                        }
                    }
                }
            }
            RelayAttemptOutcome::LongWait
        }
    }
}

fn poll_fence_slice(
    fence: &ID3D12Fence,
    target: u64,
    slice_duration: std::time::Duration,
    step: std::time::Duration,
    mut device_removed: impl FnMut() -> bool,
) -> FenceRecheck {
    let deadline = std::time::Instant::now() + slice_duration;
    loop {
        // SAFETY: plain query on a live host fence.
        let done = unsafe { fence.GetCompletedValue() };
        match classify_fence_recheck(done, target, done >= target && device_removed()) {
            FenceRecheck::Incomplete(done) => {
                let now = std::time::Instant::now();
                if now >= deadline {
                    return FenceRecheck::Incomplete(done);
                }
                std::thread::sleep(step.min(deadline - now));
            }
            other => return other,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct LineProgressSnapshot {
    lists: usize,
    flights: usize,
    writes: usize,
    signals: usize,
}

impl std::fmt::Display for LineProgressSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "lists={} flights={} writes={} signals={}",
            self.lists, self.flights, self.writes, self.signals
        )
    }
}

fn snapshot_line_nonblocking() -> Option<LineProgressSnapshot> {
    let line = LINE.try_lock().ok()?;
    let mut flights = 0usize;
    let mut writes = 0usize;
    let mut signals = 0usize;
    for item in &line.line {
        match item {
            Late::Run(_) => flights += 1,
            Late::Write(..) => writes += 1,
            Late::Signal(..) => signals += 1,
        }
    }
    Some(LineProgressSnapshot {
        lists: line.lists,
        flights,
        writes,
        signals,
    })
}

fn device_removal_status(host: &Host) -> (&'static str, u32) {
    // SAFETY: plain query on a live host device.
    match unsafe { host.device.GetDeviceRemovedReason() } {
        Ok(()) => ("no device removal reported", 0),
        Err(e) => ("device removed", e.code().0 as u32),
    }
}

#[derive(Default)]
struct RelayRegFailLog {
    streak: u64,
    first_at: Option<std::time::Instant>,
    last_log_at: Option<std::time::Instant>,
    dumped_fences_at_10s: bool,
}

impl RelayRegFailLog {
    fn clear(&mut self) {
        if self.streak != 0 {
            *self = Self::default();
        }
    }

    fn record_and_log(&mut self, host: &Host, ctx: RelayWaitContext, hresult: u32, done: u64) {
        let now = std::time::Instant::now();
        self.streak = self.streak.saturating_add(1);
        let first = *self.first_at.get_or_insert(now);
        let should_log = self
            .last_log_at
            .is_none_or(|last| now.duration_since(last) >= std::time::Duration::from_secs(5));
        if should_log {
            self.last_log_at = Some(now);
            let sent = host.signalled[ctx.queue].load(Ordering::Acquire);
            let (removal_status, removal_hr) = device_removal_status(host);
            tracing::warn!(
                owner = "the relay",
                frame = crate::frame::current(),
                flight = ctx.flight,
                kind = ctx.kind.as_str(),
                queue = crate::queues::name(ctx.queue),
                target = ctx.target,
                done_at_arm = ctx.done_at_arm,
                done,
                sent,
                first_unobserved = ?first_unobserved_signal(done, sent),
                hresult = format_args!("{hresult:#010x}"),
                streak = self.streak,
                elapsed_ms = now.duration_since(first).as_millis() as u64,
                removal_status,
                removal_hr = format_args!("{removal_hr:#010x}"),
                "relay card wait: SetEventOnCompletion failed; pacing retry"
            );
        }
        if !self.dumped_fences_at_10s && now.duration_since(first) >= std::time::Duration::from_secs(10) {
            self.dumped_fences_at_10s = true;
            log_release_wait_fences("the relay", "card wait: SetEventOnCompletion failing for 10 s; fence snapshot");
        }
    }
}

fn log_relay_wait_progress(host: &Host, ctx: RelayWaitContext, done: u64, started: std::time::Instant, secs: u64) {
    // Snapshot LINE non-blockingly and drop its guard before COM queries or tracing.
    let line_now = snapshot_line_nonblocking();
    let sent = host.signalled[ctx.queue].load(Ordering::Acquire);
    let (removal_status, removal_hr) = device_removal_status(host);
    tracing::warn!(
        owner = "the relay",
        frame = crate::frame::current(),
        flight = ctx.flight,
        kind = ctx.kind.as_str(),
        queue = crate::queues::name(ctx.queue),
        target = ctx.target,
        done_at_arm = ctx.done_at_arm,
        done,
        delta_since_arm = done.saturating_sub(ctx.done_at_arm),
        sent,
        first_unobserved = ?first_unobserved_signal(done, sent),
        age_ms = ctx.submitted_at.elapsed().as_millis() as u64,
        waited_ms = started.elapsed().as_millis() as u64,
        list_count = ctx.list_count,
        line_lists_at_arm = ctx.line_lists,
        line_items_at_arm = ctx.line_items,
        line_now = %match line_now {
            Some(ref s) => format!("{s}"),
            None => "busy".to_owned(),
        },
        removal_status,
        removal_hr = format_args!("{removal_hr:#010x}"),
        "relay card wait: not ended after {secs} s, {removal_status}"
    );
}

fn log_release_wait_fences(what: &str, msg: &str) {
    if let Some(host) = host_if_initialized() {
        // SAFETY: plain fence queries on live host fences.
        let done = host.fences.each_ref().map(|f| unsafe { f.GetCompletedValue() });
        let sent = host.signalled.each_ref().map(|v| v.load(Ordering::Acquire));
        let graphics_first_unobserved = first_unobserved_signal(done[0], sent[0]);
        let compute_first_unobserved = first_unobserved_signal(done[1], sent[1]);
        let copy_done = unsafe { host.copy_fence.GetCompletedValue() };
        let copy_sent = host.copy_sent.load(Ordering::Acquire);
        let tiles_done = unsafe { host.tiles_fence.GetCompletedValue() };
        let tiles_sent = host.tiles_sent.load(Ordering::Acquire);
        let tiles_waited = host.tiles_waited.load(Ordering::Acquire);
        let waited = host.waited.try_lock().ok().map(|w| *w);
        let copy_waited = host.copy_waited.try_lock().ok().map(|w| *w);
        let relay_fetch = RELAY_FETCH.try_lock().ok().and_then(|m| {
            m.as_ref().map(|f| {
                // SAFETY: plain fence query while the FetchMark holds its fence alive.
                let fetch_done = unsafe { f.fence.GetCompletedValue() };
                (fetch_done, f.value, f.told)
            })
        });
        let heap_upload = host.heap_upload_wait_snapshot();
        let (removal_status, removal_hr) = device_removal_status(host);
        tracing::warn!(
            what,
            graphics_done = done[0],
            compute_done = done[1],
            graphics_signalled = sent[0],
            compute_signalled = sent[1],
            ?graphics_first_unobserved,
            ?compute_first_unobserved,
            copy_done,
            copy_sent,
            tiles_done,
            tiles_sent,
            tiles_waited,
            ?waited,
            ?copy_waited,
            ?relay_fetch,
            ?heap_upload,
            removal_status,
            removal_hr = format_args!("{removal_hr:#010x}"),
            "{msg}"
        );
    }
}

/// Relay-specific card wait: notes the exact target in `stall::doing`, rechecks
/// the queue fence on each 1 s timeout slice to recover cleanly from a missed
/// Win32 event wake (quarantining that event handle and falling back to paced
/// polling if repeated), and logs pre-watchdog progress at `1s / 5s / 10s / 20s`.
fn wait_relay_card(
    host: &Host,
    ctx: RelayWaitContext,
    pool: &mut RelayEventPool<HANDLE>,
    reg_fail: &mut RelayRegFailLog,
) {
    let _noted = crate::stall::doing(crate::stall::Doing::CardWait, ctx.target);
    let started = std::time::Instant::now();
    let mut warned = false;
    let mut registered = false;
    let mut cycle = 0u32;
    loop {
        let outcome = relay_wait_cycle(
            pool,
            ctx.target,
            60,
            registered,
            |target, event| {
                // SAFETY: the flight's queue fence and the relay's own event.
                unsafe { host.fences[ctx.queue].SetEventOnCompletion(target, event) }
                    .map_err(|e| e.code().0 as u32)
            },
            |event, _| {
                // SAFETY: an event owned by the relay thread.
                WaitSlice::from_win32(unsafe { WaitForSingleObject(event, 1_000) })
            },
            |_| {
                poll_fence_slice(
                    &host.fences[ctx.queue],
                    ctx.target,
                    std::time::Duration::from_secs(1),
                    std::time::Duration::from_millis(1),
                    device_removed,
                )
            },
            || {
                // SAFETY: plain query on a live host fence.
                unsafe { host.fences[ctx.queue].GetCompletedValue() }
            },
            device_removed,
            || {
                // SAFETY: plain auto-reset event allocated only on the exceptional quarantine path.
                unsafe { CreateEventW(None, false, false, None) }.ok()
            },
            |slice, done| {
                if cycle == 0
                    && let Some(secs) = relay_progress_secs(slice)
                {
                    warned = true;
                    log_relay_wait_progress(host, ctx, done, started, secs);
                    if secs == 10 || secs == 20 {
                        log_release_wait_fences(
                            "the relay",
                            if secs == 10 {
                                "card wait: not ended after 10 s, no device removal reported"
                            } else {
                                "card wait: not ended after 20 s, no device removal reported"
                            },
                        );
                    }
                    #[cfg(feature = "diagnostics")]
                    if secs == 10 {
                        unfinished_flights();
                    }
                }
            },
        );
        match outcome {
            RelayAttemptOutcome::Ready => {
                reg_fail.clear();
                if warned {
                    tracing::warn!(
                        owner = "the relay",
                        flight = ctx.flight,
                        kind = ctx.kind.as_str(),
                        queue = crate::queues::name(ctx.queue),
                        target = ctx.target,
                        ms = started.elapsed().as_millis() as u64,
                        "card wait: ended after all"
                    );
                }
                return;
            }
            RelayAttemptOutcome::RecoveredWithoutEvent {
                done,
                quarantined,
                switched_to_polling,
            } => {
                reg_fail.clear();
                let sent = host.signalled[ctx.queue].load(Ordering::Acquire);
                tracing::warn!(
                    owner = "the relay",
                    frame = crate::frame::current(),
                    flight = ctx.flight,
                    kind = ctx.kind.as_str(),
                    queue = crate::queues::name(ctx.queue),
                    target = ctx.target,
                    done_at_arm = ctx.done_at_arm,
                    done,
                    sent,
                    first_unobserved = ?first_unobserved_signal(done, sent),
                    age_ms = ctx.submitted_at.elapsed().as_millis() as u64,
                    waited_ms = started.elapsed().as_millis() as u64,
                    list_count = ctx.list_count,
                    line_lists_at_arm = ctx.line_lists,
                    quarantined_events = quarantined,
                    switched_to_polling,
                    "relay card wait: fence reached target without event wake; quarantined event and returning to landable"
                );
                return;
            }
            RelayAttemptOutcome::RegistrationFailed { hresult, done } => {
                reg_fail.record_and_log(host, ctx, hresult, done);
                std::thread::sleep(std::time::Duration::from_millis(1));
                return;
            }
            RelayAttemptOutcome::DeviceRemoved => {
                // SAFETY: plain query on a live host fence.
                let done = unsafe { host.fences[ctx.queue].GetCompletedValue() };
                log_relay_wait_progress(host, ctx, done, started, started.elapsed().as_secs());
                log_release_wait_fences("the relay", "card wait: host GPU device removed; fence snapshot");
                fail(format_args!("host GPU device removed while the relay waited for the card"));
            }
            RelayAttemptOutcome::WaitFailed(code) => {
                // SAFETY: plain query on a live host fence.
                let done = unsafe { host.fences[ctx.queue].GetCompletedValue() };
                log_relay_wait_progress(host, ctx, done, started, started.elapsed().as_secs());
                log_release_wait_fences("the relay", "card wait: WaitForSingleObject failed; fence snapshot");
                #[cfg(feature = "diagnostics")]
                unfinished_flights();
                fail(format_args!(
                    "WaitForSingleObject failed (status {code:#x}) while the relay waited for the card"
                ));
            }
            RelayAttemptOutcome::LongWait => {
                warned = true;
                registered = true;
                cycle = cycle.saturating_add(1);
                // SAFETY: plain query on a live host fence.
                let done = unsafe { host.fences[ctx.queue].GetCompletedValue() };
                log_relay_wait_progress(host, ctx, done, started, started.elapsed().as_secs());
                log_release_wait_fences("the relay", "card wait: still not ended; fence snapshot");
                #[cfg(feature = "diagnostics")]
                unfinished_flights();
                tracing::warn!(
                    owner = "the relay",
                    flight = ctx.flight,
                    kind = ctx.kind.as_str(),
                    queue = crate::queues::name(ctx.queue),
                    target = ctx.target,
                    secs = started.elapsed().as_secs(),
                    "card wait: still not ended; no device removal reported, waiting on"
                );
            }
        }
    }
}

/// Waits for `event` in 1 s slices; a removed host device ends the run within
/// 1 s, and `WAIT_FAILED` is never misread as signaled. With vkd3d-proton's
/// fault report or breadcrumbs on (`VKD3D_CONFIG=fault`, `breadcrumbs`) a
/// removed device's fences stay where they were (its `command.c`,
/// `d3d12_device_removed_unblocks_fences`), so an infinite wait would never end.
fn wait_long(event: HANDLE, what: &str, runs: &[&HostList]) {
    let started = std::time::Instant::now();
    let mut warned = false;
    loop {
        let outcome = wait_card_bounded(
            60,
            |_| {
                // SAFETY: an event of ours.
                WaitSlice::from_win32(unsafe { WaitForSingleObject(event, 1_000) })
            },
            device_removed,
            |slice| {
                if slice == 9 && !warned {
                    warned = true;
                    log_release_wait_fences(what, "card wait: not ended after 10 s, no device removal reported");
                }
            },
        );
        match outcome {
            CardWaitOutcome::Signaled | CardWaitOutcome::CompletedWithoutEvent(_) => return,
            CardWaitOutcome::DeviceRemoved => {
                log_release_wait_fences(what, "card wait: host GPU device removed; fence snapshot");
                fail_sync(runs, format_args!("host GPU device removed while {what} waited for the card"));
            }
            CardWaitOutcome::WaitFailed(code) => {
                log_release_wait_fences(what, "card wait: WaitForSingleObject failed; fence snapshot");
                fail_sync(runs, format_args!(
                    "WaitForSingleObject failed (status {code:#x}) while {what} waited for the card"
                ));
            }
            CardWaitOutcome::LongWait => {
                log_release_wait_fences(what, "card wait: still not ended; fence snapshot");
                #[cfg(feature = "diagnostics")]
                unfinished_flights();
                tracing::warn!(
                    what,
                    secs = started.elapsed().as_secs(),
                    "card wait: still not ended; no device removal reported, waiting on"
                );
            }
        }
    }
}

/// Waits for `event`, which the card sets at a fence value, in 1 s slices so
/// device removal is detected within 1 s in both release and diagnostics
/// builds. A wait of more than 10 s is logged once (and again when it ends):
/// a title that stops making frames with no other line then shows whether the
/// card is what it waits for (a shader that does not end, a fence nothing
/// signals) or not.
fn wait_card(event: HANDLE, what: &'static str) {
    let _noted = crate::stall::doing(crate::stall::Doing::CardWait, 0);
    let started = std::time::Instant::now();
    let mut warned = false;
    loop {
        let outcome = wait_card_bounded(
            60,
            |_| {
                // SAFETY: an event of ours.
                WaitSlice::from_win32(unsafe { WaitForSingleObject(event, 1_000) })
            },
            device_removed,
            |slice| {
                if slice == 9 && !warned {
                    warned = true;
                    log_release_wait_fences(what, "card wait: not ended after 10 s, no device removal reported");
                    #[cfg(feature = "diagnostics")]
                    unfinished_flights();
                }
            },
        );
        match outcome {
            CardWaitOutcome::Signaled | CardWaitOutcome::CompletedWithoutEvent(_) => {
                if warned {
                    tracing::warn!(what, ms = started.elapsed().as_millis() as u64, "card wait: ended after all");
                }
                return;
            }
            CardWaitOutcome::DeviceRemoved => {
                log_release_wait_fences(what, "card wait: host GPU device removed; fence snapshot");
                fail(format_args!("host GPU device removed while {what} waited for the card"));
            }
            CardWaitOutcome::WaitFailed(code) => {
                log_release_wait_fences(what, "card wait: WaitForSingleObject failed; fence snapshot");
                #[cfg(feature = "diagnostics")]
                unfinished_flights();
                fail(format_args!(
                    "WaitForSingleObject failed (status {code:#x}) while {what} waited for the card"
                ));
            }
            CardWaitOutcome::LongWait => {
                log_release_wait_fences(what, "card wait: still not ended; fence snapshot");
                #[cfg(feature = "diagnostics")]
                unfinished_flights();
                tracing::warn!(
                    what,
                    secs = started.elapsed().as_secs(),
                    "card wait: still not ended; no device removal reported, waiting on"
                );
            }
        }
    }
}

#[cfg(test)]
mod card_wait_tests {
    use super::{
        CardWaitOutcome, ClockState, FenceRecheck, LATE_STATS, LATE_WAITED, RelayAttemptOutcome, RelayEventPool,
        RelayWaitMode, WHY_MOST, WHY_RESULTS, WaitSlice, classify_fence_recheck, first_unobserved_signal,
        relay_progress_secs, relay_wait_cycle, wait_card_bounded, wait_card_bounded_recheck,
    };

    #[test]
    fn signals_without_checking_device_removal() {
        let mut removed_checks = 0;
        let mut live_timeouts = 0;
        let out = wait_card_bounded(
            60,
            |_| WaitSlice::Signaled,
            || {
                removed_checks += 1;
                false
            },
            |_| live_timeouts += 1,
        );
        assert_eq!(out, CardWaitOutcome::Signaled);
        assert_eq!(removed_checks, 0);
        assert_eq!(live_timeouts, 0);
    }

    #[test]
    fn stops_promptly_when_device_is_removed_before_live_timeout_callback() {
        let slices = std::cell::Cell::new(0u32);
        let mut live_timeout_slices = Vec::new();
        let out = wait_card_bounded(
            60,
            |_| {
                slices.set(slices.get() + 1);
                WaitSlice::TimedOut
            },
            || slices.get() >= 3,
            |slice| live_timeout_slices.push(slice),
        );
        assert_eq!(out, CardWaitOutcome::DeviceRemoved);
        assert_eq!(slices.get(), 3);
        // Slice 2 (the 3rd slice) saw device removal, so it must not fire `on_live_timeout`.
        assert_eq!(live_timeout_slices, vec![0, 1]);
    }

    #[test]
    fn reports_long_wait_on_live_device_without_killing_the_run() {
        let mut slices = 0;
        let mut live_timeouts = 0;
        let out = wait_card_bounded(
            5,
            |_| {
                slices += 1;
                WaitSlice::TimedOut
            },
            || false,
            |_| live_timeouts += 1,
        );
        assert_eq!(out, CardWaitOutcome::LongWait);
        assert_eq!(slices, 5);
        assert_eq!(live_timeouts, 5);
    }

    #[test]
    fn wait_failed_is_never_reported_as_signaled() {
        use windows::Win32::Foundation::{WAIT_ABANDONED, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT};
        assert_eq!(WaitSlice::from_win32(WAIT_OBJECT_0), WaitSlice::Signaled);
        assert_eq!(WaitSlice::from_win32(WAIT_TIMEOUT), WaitSlice::TimedOut);
        assert_eq!(WaitSlice::from_win32(WAIT_FAILED), WaitSlice::Failed(WAIT_FAILED.0));
        assert_eq!(WaitSlice::from_win32(WAIT_ABANDONED), WaitSlice::Failed(WAIT_ABANDONED.0));

        let out = wait_card_bounded(60, |_| WaitSlice::from_win32(WAIT_FAILED), || false, |_| {});
        assert_eq!(out, CardWaitOutcome::WaitFailed(WAIT_FAILED.0));

        let out_removed = wait_card_bounded(60, |_| WaitSlice::from_win32(WAIT_FAILED), || true, |_| {});
        assert_eq!(out_removed, CardWaitOutcome::DeviceRemoved);
    }

    #[test]
    fn relay_incomplete_wait_keeps_event_and_hits_pre_watchdog_marks() {
        let mut pool = RelayEventPool::with_limit(10u32, 3);
        let mut progress_marks = Vec::new();
        let mut register_calls = 0;
        let out = relay_wait_cycle(
            &mut pool,
            340_337,
            25,
            false,
            |target, ev| {
                register_calls += 1;
                assert_eq!(target, 340_337);
                assert_eq!(ev, 10);
                Ok(())
            },
            |ev, _| {
                assert_eq!(ev, 10);
                WaitSlice::TimedOut
            },
            |_| unreachable!("event mode must not poll"),
            || 340_336,
            || false,
            || unreachable!("incomplete wait must not replace event"),
            |slice, done| {
                assert_eq!(done, 340_336);
                if let Some(secs) = relay_progress_secs(slice) {
                    progress_marks.push(secs);
                }
            },
        );
        assert_eq!(out, RelayAttemptOutcome::LongWait);
        assert_eq!(register_calls, 1);
        assert_eq!(pool.mode(), RelayWaitMode::Event(10));
        assert_eq!(pool.quarantined_len(), 0);
        assert_eq!(progress_marks, vec![1, 5, 10, 20]);
        assert_eq!(first_unobserved_signal(340_336, 340_350), Some(340_337));
        assert_eq!(first_unobserved_signal(340_350, 340_350), None);
        assert_eq!(first_unobserved_signal(u64::MAX, 340_350), None);

        // Continuation cycle after LongWait must not re-register the same event.
        let mut second_register_calls = 0;
        let cont = relay_wait_cycle(
            &mut pool,
            340_337,
            5,
            true,
            |_, _| {
                second_register_calls += 1;
                Ok(())
            },
            |ev, _| {
                assert_eq!(ev, 10);
                WaitSlice::Signaled
            },
            |_| unreachable!(),
            || 340_337,
            || false,
            || unreachable!(),
            |_, _| unreachable!(),
        );
        assert_eq!(cont, RelayAttemptOutcome::Ready);
        assert_eq!(second_register_calls, 0);
    }

    #[test]
    fn relay_recovers_when_fence_reaches_target_without_event_wake() {
        let mut pool = RelayEventPool::with_limit(100u32, 3);
        let slices = std::cell::Cell::new(0u32);
        let mut timeouts = Vec::new();
        let out = relay_wait_cycle(
            &mut pool,
            50,
            60,
            false,
            |_, _| Ok(()),
            |ev, _| {
                assert_eq!(ev, 100);
                slices.set(slices.get() + 1);
                WaitSlice::TimedOut
            },
            |_| unreachable!(),
            || if slices.get() == 1 { 49 } else { 52 },
            || false,
            || Some(101),
            |slice, done| timeouts.push((slice, done)),
        );
        assert_eq!(
            out,
            RelayAttemptOutcome::RecoveredWithoutEvent {
                done: 52,
                quarantined: 1,
                switched_to_polling: false,
            }
        );
        assert_eq!(timeouts, vec![(0, 49)]);
        assert_eq!(pool.mode(), RelayWaitMode::Event(101));
        assert_eq!(pool.quarantined_len(), 1);
    }

    #[test]
    fn relay_quarantines_stale_events_and_falls_back_to_paced_polling() {
        let mut pool = RelayEventPool::with_limit(1u32, 2);
        let mut seen_events = Vec::new();
        let mut next_event = 2u32;

        // First missed event quarantines 1 and allocates 2.
        let out1 = relay_wait_cycle(
            &mut pool,
            10,
            5,
            false,
            |_, ev| {
                seen_events.push(ev);
                Ok(())
            },
            |_, _| WaitSlice::TimedOut,
            |_| unreachable!(),
            || 10,
            || false,
            || {
                let ev = next_event;
                next_event += 1;
                Some(ev)
            },
            |_, _| unreachable!(),
        );
        assert_eq!(
            out1,
            RelayAttemptOutcome::RecoveredWithoutEvent {
                done: 10,
                quarantined: 1,
                switched_to_polling: false,
            }
        );
        assert_eq!(pool.mode(), RelayWaitMode::Event(2));

        // Second missed event must use fresh handle 2 (never stale handle 1),
        // quarantine 2, and switch to paced polling without allocating again.
        let out2 = relay_wait_cycle(
            &mut pool,
            20,
            5,
            false,
            |_, ev| {
                seen_events.push(ev);
                Ok(())
            },
            |_, _| WaitSlice::TimedOut,
            |_| unreachable!(),
            || 21,
            || false,
            || unreachable!("limit reached; must not allocate another handle"),
            |_, _| unreachable!(),
        );
        assert_eq!(
            out2,
            RelayAttemptOutcome::RecoveredWithoutEvent {
                done: 21,
                quarantined: 2,
                switched_to_polling: true,
            }
        );
        assert_eq!(seen_events, vec![1, 2]);
        assert_eq!(pool.mode(), RelayWaitMode::Polling);
        assert_eq!(pool.quarantined_len(), 2);

        // Third wait runs in paced polling mode without touching events.
        let mut poll_calls = 0u32;
        let out3 = relay_wait_cycle(
            &mut pool,
            30,
            5,
            false,
            |_, _| unreachable!("polling mode must not register events"),
            |_, _| unreachable!("polling mode must not wait on events"),
            |slice| {
                poll_calls += 1;
                if slice == 0 {
                    FenceRecheck::Incomplete(29)
                } else {
                    FenceRecheck::Reached(30)
                }
            },
            || 29,
            || false,
            || unreachable!(),
            |slice, done| {
                assert_eq!((slice, done), (0, 29));
            },
        );
        assert_eq!(out3, RelayAttemptOutcome::Ready);
        assert_eq!(poll_calls, 2);

        // Allocation failure on first quarantine also falls back cleanly to polling.
        let mut pool_oom = RelayEventPool::with_limit(50u32, 4);
        assert!(pool_oom.quarantine_current(|| None));
        assert_eq!(pool_oom.mode(), RelayWaitMode::Polling);
        assert_eq!(pool_oom.quarantined_len(), 1);
    }

    #[test]
    fn relay_treats_u64_max_removal_sentinel_as_device_removed() {
        assert_eq!(classify_fence_recheck(u64::MAX, 10, false), FenceRecheck::DeviceRemoved);
        assert_eq!(classify_fence_recheck(10, 10, true), FenceRecheck::DeviceRemoved);
        assert_eq!(classify_fence_recheck(10, 10, false), FenceRecheck::Reached(10));
        assert_eq!(classify_fence_recheck(9, 10, false), FenceRecheck::Incomplete(9));

        // Even if device_removed() has not tripped yet, u64::MAX must go straight
        // to DeviceRemoved and must never quarantine the event or trigger timeout logs.
        let mut pool = RelayEventPool::with_limit(7u32, 3);
        let out = relay_wait_cycle(
            &mut pool,
            100,
            10,
            false,
            |_, _| Ok(()),
            |_, _| WaitSlice::TimedOut,
            |_| unreachable!(),
            || u64::MAX,
            || false,
            || unreachable!("removal sentinel must not quarantine event"),
            |_, _| unreachable!("removal sentinel must not log live timeout"),
        );
        assert_eq!(out, RelayAttemptOutcome::DeviceRemoved);
        assert_eq!(pool.mode(), RelayWaitMode::Event(7));
        assert_eq!(pool.quarantined_len(), 0);

        // Direct wait_card_bounded_recheck also turns FenceRecheck::DeviceRemoved into DeviceRemoved.
        let bounded = wait_card_bounded_recheck(
            5,
            |_| WaitSlice::TimedOut,
            || false,
            |_| classify_fence_recheck(u64::MAX, 1, false),
            |_, _| unreachable!(),
        );
        assert_eq!(bounded, CardWaitOutcome::DeviceRemoved);

        // Polling mode also treats u64::MAX as DeviceRemoved.
        let mut polling = RelayEventPool::with_limit(9u32, 1);
        assert!(polling.quarantine_current(|| None));
        let polled = relay_wait_cycle(
            &mut polling,
            100,
            5,
            false,
            |_, _| unreachable!(),
            |_, _| unreachable!(),
            |_| FenceRecheck::Incomplete(50),
            || u64::MAX,
            || false,
            || unreachable!(),
            |_, _| unreachable!(),
        );
        assert_eq!(polled, RelayAttemptOutcome::DeviceRemoved);
    }

    #[test]
    fn relay_handles_registration_failure_live_removed_and_already_reached() {
        // Live incomplete target: returns RegistrationFailed with exact HRESULT and done.
        let mut pool = RelayEventPool::with_limit(42u32, 3);
        let live = relay_wait_cycle(
            &mut pool,
            500,
            10,
            false,
            |_, _| Err(0x8007_000E),
            |_, _| unreachable!("must not wait after failed registration"),
            |_| unreachable!(),
            || 499,
            || false,
            || unreachable!(),
            |_, _| unreachable!(),
        );
        assert_eq!(
            live,
            RelayAttemptOutcome::RegistrationFailed {
                hresult: 0x8007_000E,
                done: 499,
            }
        );
        assert_eq!(pool.mode(), RelayWaitMode::Event(42));

        // Device removed (or sentinel): escalates to DeviceRemoved instead of retrying.
        let removed = relay_wait_cycle(
            &mut pool,
            500,
            10,
            false,
            |_, _| Err(0x887A_0005),
            |_, _| unreachable!(),
            |_| unreachable!(),
            || 499,
            || true,
            || unreachable!(),
            |_, _| unreachable!(),
        );
        assert_eq!(removed, RelayAttemptOutcome::DeviceRemoved);

        let sentinel = relay_wait_cycle(
            &mut pool,
            500,
            10,
            false,
            |_, _| Err(0x8000_4005),
            |_, _| unreachable!(),
            |_| unreachable!(),
            || u64::MAX,
            || false,
            || unreachable!(),
            |_, _| unreachable!(),
        );
        assert_eq!(sentinel, RelayAttemptOutcome::DeviceRemoved);

        // Fence already completed before/during failed registration: returns Ready cleanly.
        let reached = relay_wait_cycle(
            &mut pool,
            500,
            10,
            false,
            |_, _| Err(0x8007_000E),
            |_, _| unreachable!(),
            |_| unreachable!(),
            || 500,
            || false,
            || unreachable!(),
            |_, _| unreachable!(),
        );
        assert_eq!(reached, RelayAttemptOutcome::Ready);
    }

    #[test]
    fn settle_reasons_distinguish_list_cap_from_results_space() {
        assert_ne!(WHY_MOST, WHY_RESULTS);
        assert!(WHY_MOST < LATE_STATS.len());
        assert!(WHY_RESULTS < LATE_STATS.len());
        assert!(WHY_MOST < LATE_WAITED.len());
        assert!(WHY_RESULTS < LATE_WAITED.len());
    }

    #[test]
    fn clock_state_stop_waits_clears_and_disables_queue_independently() {
        let mut state = ClockState {
            sent: [0; 2],
            idle: [None; 2],
            none: None,
            waits: Default::default(),
            waits_stopped: [false; 2],
            held: [None; 2],
            both: None,
        };
        assert!(state.push_wait(0, 1, 10));
        assert!(state.push_wait(1, 2, 20));
        state.stop_waits(0);
        assert!(state.waits[0].is_empty());
        assert!(!state.push_wait(0, 3, 30));
        assert!(state.waits[0].is_empty());
        // The other queue remains unaffected.
        assert_eq!(state.waits[1].len(), 1);
        assert!(state.push_wait(1, 4, 40));
        assert_eq!(state.waits[1].len(), 2);
    }
}

/// Reads title memory at `src` into `dst`; false if a page of it is not
/// readable.
#[track_caller]
pub(crate) fn read_into(src: *const u8, dst: &mut [u8]) -> bool {
    // In a buffer the GPU owns (`crate::wcheap`): counted by reader.
    if crate::regions::touches_taken(src as usize, dst.len()) {
        crate::regions::stale_read(src as usize, dst.len(), std::panic::Location::caller());
    }
    read_title(src, dst)
}

/// [`read_into`] with no count of reads inside buffers the GPU owns: for
/// the one reader that is meant to read them, the upload of a taken
/// buffer's bytes to its copy on the card (`crate::shadow`).
pub(crate) fn read_title(src: *const u8, dst: &mut [u8]) -> bool {
    #[cfg(feature = "diagnostics")]
    crate::regions::read_any(src as usize, dst.len());
    read(src, dst.as_mut_ptr(), dst.len())
}

/// Copies `len` bytes from `src` to `dst` unless a source page is not
/// readable.
fn read(src: *const u8, dst: *mut u8, len: usize) -> bool {
    read_to(src, dst, len, true)
}

/// [`read`]; in place ([`crate::safecopy`]) only with `in_place` (the
/// destination is memory of ours) and where the source is known readable.
fn read_to(src: *const u8, dst: *mut u8, len: usize, in_place: bool) -> bool {
    use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // In place, with no call into the system (`crate::safecopy`), where
    // the source is known readable; else the kernel, as before.
    if in_place && crate::safecopy::read(src, dst, len) {
        return true;
    }
    if !in_place {
        crate::safecopy::not_in_place(0, len);
        crate::safecopy::step_read(crate::safecopy::how::TITLE_DST);
    }
    let mut done = 0;
    // SAFETY: the destination is mapped writable memory of `len` bytes; the
    // kernel checks the source.
    // (timed with `crate::vmcalls` in diagnostics builds)
    crate::vmcalls::timed(
        || unsafe { ReadProcessMemory(GetCurrentProcess(), src.cast(), dst.cast(), len, &mut done) },
        |_| crate::vmcalls::Vm::Read,
    ) != 0
}

#[link(name = "ntdll", kind = "raw-dylib")]
unsafe extern "system" {
    /// The kernel's write into a process's memory, `(process, address,
    /// bytes, length, written out)`: an NTSTATUS, negative when a page of
    /// the range is not there or not writable. It changes no protection.
    fn NtWriteVirtualMemory(
        process: *mut std::ffi::c_void,
        base: *mut std::ffi::c_void,
        buffer: *const std::ffi::c_void,
        size: usize,
        written: *mut usize,
    ) -> i32;
}

/// Wine version string from `ntdll!wine_get_version`, or `None` on native Windows.
pub(crate) fn wine_version() -> Option<&'static str> {
    static VER: OnceLock<Option<&'static str>> = OnceLock::new();
    *VER.get_or_init(|| {
        use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
        type WineGetVersionFn = unsafe extern "C" fn() -> *const std::ffi::c_char;
        // SAFETY: plain lookup in ntdll; returned string has static lifetime in Wine.
        unsafe {
            let ntdll = GetModuleHandleA(c"ntdll.dll".as_ptr().cast());
            if ntdll.is_null() {
                return None;
            }
            let proc = GetProcAddress(ntdll, c"wine_get_version".as_ptr().cast())?;
            let get_ver: WineGetVersionFn = std::mem::transmute(proc);
            let ptr = get_ver();
            if ptr.is_null() {
                return None;
            }
            std::ffi::CStr::from_ptr(ptr).to_str().ok()
        }
    })
}

/// Whether we run under Wine (either `ntdll!wine_get_version` or the
/// `kernel32` Wine path-conversion exports are present, covering setups where
/// `HideWineExports` hides the `ntdll` version exports).
pub fn on_wine() -> bool {
    static WINE: OnceLock<bool> = OnceLock::new();
    *WINE.get_or_init(|| {
        use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
        // SAFETY: plain lookups in ntdll and kernel32, both always loaded.
        unsafe {
            let ntdll = GetModuleHandleA(c"ntdll.dll".as_ptr().cast());
            let kernel32 = GetModuleHandleA(c"kernel32.dll".as_ptr().cast());
            let version_export =
                !ntdll.is_null() && GetProcAddress(ntdll, c"wine_get_version".as_ptr().cast()).is_some();
            let path_export = !kernel32.is_null()
                && (GetProcAddress(kernel32, c"wine_get_unix_file_name".as_ptr().cast()).is_some()
                    || GetProcAddress(kernel32, c"wine_get_dos_file_name".as_ptr().cast()).is_some());
            larp_core::wine::is_wine(version_export, path_export)
        }
    })
}

/// Copies host memory into title memory after a submission (what shaders
/// wrote), leaving pages that are not mapped alone.
pub(crate) fn write_mapped(dst: *mut u8, src: *const u8, len: usize) {
    use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // Under Wine, writes into our own process (`NtWriteVirtualMemory`,
    // `WriteProcessMemory`) are wineserver requests, thousands a second
    // in gameplay behind one busy server thread; a read of our own process
    // is copied in place, and checks that its destination is writable
    // first. So there the write is a read from the host copy into the
    // title page.
    let wine = on_wine();
    let write = |at: usize, n: usize| {
        let from = src.wrapping_add(at - dst as usize);
        let mut done = 0;
        if wine {
            // SAFETY: the source is our mapped host copy; Wine checks the
            // destination before it copies.
            return unsafe {
                ReadProcessMemory(GetCurrentProcess(), from.cast(), at as _, n, &mut done) != 0
            };
        }
        // Elsewhere with the kernel's own call (`NtWriteVirtualMemory`) and
        // not `WriteProcessMemory`, which first asks what the pages are (as
        // `VirtualQuery` does: about 2 ms a call in the title's big pools,
        // see [`copy_mapped`]): putting back what shaders wrote cost
        // 1.2-1.9 s a frame for 430-800 pieces, 2 ms each whatever their
        // size.
        // SAFETY: the source is our mapped host copy; the kernel checks the
        // destination and writes nothing it cannot (the caller opened its
        // guards: `crate::watch::writing`).
        unsafe { NtWriteVirtualMemory(GetCurrentProcess(), at as _, from.cast(), n, &mut done) >= 0 }
    };
    // (timed with `crate::vmcalls` in diagnostics builds)
    let write = |at: usize, n: usize| crate::vmcalls::timed(|| write(at, n), |_| crate::vmcalls::Vm::Write);
    if len == 0 || write(dst as usize, len) {
        return;
    }
    for_pieces(dst as usize, len, 64 << 10, |at, n| {
        if !write(at, n) {
            for_pieces(at, n, 4 << 10, |at, n| {
                if !write(at, n) {
                    crate::shadow::race(7, || format!("our write into title memory at {at:#x}+{n:#x} failed"));
                }
            });
        }
    });
}

/// Calls `f` with the pieces of `[start, start + len)` cut at multiples of
/// `step`.
fn for_pieces(start: usize, len: usize, step: usize, mut f: impl FnMut(usize, usize)) {
    let end = start + len;
    let mut at = start;
    while at < end {
        let next = ((at / step + 1) * step).min(end);
        f(at, next - at);
        at = next;
    }
}

impl Host {
    /// A buffer of `size` bytes the card writes and we read (a read back),
    /// in the state copies into it need, counted in `pool`
    /// (`crate::hostmem`).
    #[track_caller]
    pub(crate) fn read_back_buffer(&self, pool: Pool, size: u64) -> Option<ID3D12Resource> {
        // A piece of a heap of ours (`crate::heaps`): a copy fills what is
        // read from it.
        if let Some(buffer) = crate::heaps::buffer(
            &self.device,
            crate::heaps::Kind::ReadBack,
            pool,
            size,
            D3D12_RESOURCE_STATE_COPY_DEST,
            D3D12_RESOURCE_FLAG_NONE,
        ) {
            note_buffer("read-back", &buffer, size);
            return Some(buffer);
        }
        crate::made::at("read-back buffer", size);
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_READBACK,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: size.max(1),
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        let mut buffer: Option<ID3D12Resource> = None;
        // SAFETY: plain creation of a read-back buffer.
        let made = unsafe {
            self.device.CreateCommittedResource(
                &heap,
                D3D12_HEAP_FLAG_NONE,
                &desc,
                D3D12_RESOURCE_STATE_COPY_DEST,
                None,
                &mut buffer,
            )
        };
        match made {
            Ok(()) => buffer.inspect(|b| {
                crate::hostmem::committed(pool, &heap, b);
                note_buffer("read-back", b, size);
            }),
            Err(e) => {
                tracing::warn!(error = %e, size, "host buffers: no read-back buffer");
                None
            }
        }
    }

    /// A buffer in the upload heap, mapped for writing, counted in `pool`
    /// (`crate::hostmem`).
    #[track_caller]
    pub(crate) fn upload_buffer(&self, pool: Pool, size: u64) -> Option<(ID3D12Resource, *mut u8)> {
        MADE[0].fetch_add(1, Ordering::Relaxed);
        MADE[1].fetch_add(size, Ordering::Relaxed);
        // A piece of a heap of ours (`crate::heaps`): the CPU fills what it
        // sends, so what the piece held before does not matter.
        if let Some(buffer) = crate::heaps::buffer(
            &self.device,
            crate::heaps::Kind::Upload,
            pool,
            size,
            D3D12_RESOURCE_STATE_GENERIC_READ,
            D3D12_RESOURCE_FLAG_NONE,
        ) {
            let mut data = std::ptr::null_mut();
            // SAFETY: a live upload buffer, mapped whole.
            if unsafe { buffer.Map(0, None, Some(&mut data)) }.is_ok() {
                note_buffer("upload", &buffer, size);
                return Some((buffer, data.cast()));
            }
        }
        crate::made::at("upload buffer", size);
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_UPLOAD,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: size.max(1),
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        let mut buffer: Option<ID3D12Resource> = None;
        let mut data = std::ptr::null_mut();
        // SAFETY: plain creation and mapping of an upload buffer.
        let made = unsafe {
            self.device
                .CreateCommittedResource(
                    &heap,
                    D3D12_HEAP_FLAG_NONE,
                    &desc,
                    D3D12_RESOURCE_STATE_GENERIC_READ,
                    None,
                    &mut buffer,
                )
                .and_then(|()| {
                    let b = buffer.as_ref().ok_or_else(windows::core::Error::empty)?;
                    b.Map(0, None, Some(&mut data))
                })
        };
        match made {
            Ok(()) => Some((
                buffer.inspect(|b| {
                    crate::hostmem::committed(pool, &heap, b);
                    note_buffer("upload", b, size);
                })?,
                data.cast(),
            )),
            Err(e) => {
                tracing::warn!(error = %e, size, "host buffers: no upload buffer");
                None
            }
        }
    }
}

/// The swap chain formats a presented texture can be copied into: its own
/// family's.
fn swap_format(format: DXGI_FORMAT) -> Option<DXGI_FORMAT> {
    Some(match format.0 {
        27..=32 => DXGI_FORMAT_R8G8B8A8_UNORM,
        87 | 90 | 91 => DXGI_FORMAT_B8G8R8A8_UNORM,
        23..=25 => DXGI_FORMAT_R10G10B10A2_UNORM,
        9..=14 => DXGI_FORMAT_R16G16B16A16_FLOAT,
        _ => return None,
    })
}

const BUFFERS: u32 = 2;
/// Triple-buffered swap chain when frame generation is active so presenting
/// generated + real frames does not block `Present()` on a second back buffer
/// (`freaky-larp ffd2557`, GPL-3.0-or-later).
const FG_BUFFERS: u32 = 3;

fn swap_chain_buffers(frame_gen: bool) -> u32 {
    if frame_gen { FG_BUFFERS } else { BUFFERS }
}

/// Attempts swap chain creation with `wanted` back buffers, falling back once
/// to [`BUFFERS`] (2) if a higher buffer count is rejected by the driver/proxy.
fn create_with_buffer_fallback<T, E>(
    wanted: u32,
    mut make: impl FnMut(u32) -> Result<T, E>,
) -> Result<(T, u32), E> {
    match make(wanted) {
        Ok(made) => Ok((made, wanted)),
        Err(_) if wanted > BUFFERS => make(BUFFERS).map(|made| (made, BUFFERS)),
        Err(e) => Err(e),
    }
}

/// Whether the swap chain was made to present without waiting for the
/// screen's refresh and with tearing allowed (the system says it can:
/// `DXGI_FEATURE_PRESENT_ALLOW_TEARING`). A present that names it goes to the
/// screen when it is made, which a screen of variable refresh follows
/// (G-SYNC, FreeSync); one that does not is held to the fixed refresh, in a
/// window as on the whole screen. Set where the swap chain is made.
static TEARING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The swap chain's flags, at its making and at every resize (which must
/// name them again).
fn swap_chain_flags() -> DXGI_SWAP_CHAIN_FLAG {
    if TEARING.load(Ordering::Relaxed) { DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING } else { DXGI_SWAP_CHAIN_FLAG(0) }
}

/// The flags of a present at interval 0 ([`TEARING`]).
pub(crate) fn present_flags() -> DXGI_PRESENT {
    if TEARING.load(Ordering::Relaxed) { DXGI_PRESENT_ALLOW_TEARING } else { DXGI_PRESENT(0) }
}

struct Presenter {
    swap_chain: IDXGISwapChain3,
    /// XeSS frame generation under the swap chain, which is then its proxy
    /// (`crate::xefg`): after `swap_chain`, which drops first.
    xefg: Option<crate::xefg::Presentation>,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
    buffers: u32,
    copy: HostList,
    /// With presents sent ahead ([`late`]): a list for each
    /// present in the air, the submission it last flew as (it is used
    /// again once that one has finished), and any inline fence-protected
    /// overlay hold pinned for that submission.
    ahead: Vec<(HostList, u64, Option<crate::overlay::batch::Hold>)>,
    /// Retained GPU overlay output state exclusively owned by this presenter.
    ui: crate::overlay::batch::UiOutput,
    hwnd: HWND,
    meter: Meter,
}

/// The profiler's plots (`larp_tracy`), at each present: the frame's
/// time and its share of counters, some of which the lines below take
/// every second (`Second`) or every five (`Lines`, diagnostics builds).
/// Each is read at every present and the difference plotted; a counter
/// taken by a line counts from 0 again.
struct Plots {
    hitch: crate::hitch::Meter,
    last: [u64; PLOTTED],
    carry: [u64; PLOTTED],
}

/// [`Plots::read`]'s figures, and those of them the one-second lines take.
const PLOTTED: usize = 17;
const TAKEN_EACH_SECOND: [usize; 7] = [2, 4, 5, 6, 7, 8, 9];
#[cfg(feature = "diagnostics")]
const TAKEN_BY_LINES: [usize; 7] = [10, 11, 12, 13, 14, 15, 16];

impl Plots {
    fn new() -> Plots {
        Plots { hitch: crate::hitch::Meter::default(), last: Plots::read(), carry: [0; PLOTTED] }
    }

    fn read() -> [u64; PLOTTED] {
        let mut v = [0; PLOTTED];
        if !larp_tracy::ON && !crate::hitch::enabled() {
            return v;
        }
        v[0] = crate::draw::drawn();
        v[1] = crate::draw::dispatched();
        v[2] = crate::draw::dropped_now();
        v[3] = STARTED.load(Ordering::Relaxed);
        v[4] = SUBMISSION_US[0].load(Ordering::Relaxed);
        v[5] = SUBMISSION_US[1].load(Ordering::Relaxed);
        for i in 0..2 {
            v[6 + i] = PREPARING[i].load(Ordering::Relaxed);
        }
        v[8] = COPY_BACK[0].load(Ordering::Relaxed);
        v[9] = COPY_BACK[1].load(Ordering::Relaxed);
        #[cfg(feature = "diagnostics")]
        {
            use crate::copystat::{C, count};
            for (i, c) in [C::Copies, C::CopyBytes, C::Refreshes, C::RefreshBytes, C::RecordCalls, C::RecordNs, C::WatchUs]
                .into_iter()
                .enumerate()
            {
                v[10 + i] = count(c);
            }
        }
        v
    }

    /// A frame was presented: its plots.
    fn frame(&mut self, frame: u64, at: std::time::Instant, interval: Option<std::time::Duration>) {
        if !larp_tracy::ON && !crate::hitch::enabled() {
            return;
        }
        let now = Plots::read();
        let d = self.deltas(now);
        if crate::hitch::enabled() && self.hitch.frame(at, interval, frame, &d) {
            crate::phases::hitch(frame);
        }
        if !larp_tracy::ON {
            return;
        }
        if let Some(_interval) = interval {
            larp_tracy::plot!("frame ms", _interval.as_secs_f64() * 1e3);
        }
        larp_tracy::plot!("draws", d[0]);
        larp_tracy::plot!("dispatches", d[1]);
        larp_tracy::plot!("draws dropped", d[2]);
        larp_tracy::plot!("pipelines being made", crate::pipeline::making() as f64);
        larp_tracy::plot!("submissions", d[3]);
        larp_tracy::plot!("submissions: preparing ms", d[4] / 1e3);
        larp_tracy::plot!("submissions: waiting for the card ms", d[5] / 1e3);
        larp_tracy::plot!("copies ms", d[6] / 1e3);
        larp_tracy::plot!("copies MB", d[7] / 1e6);
        larp_tracy::plot!("copying back ms", d[8] / 1e3);
        larp_tracy::plot!("copying back MB", d[9] / 1e6);
        #[cfg(feature = "diagnostics")]
        {
            larp_tracy::plot!("title copies", d[10]);
            larp_tracy::plot!("title copies MB", d[11] / 1e6);
            larp_tracy::plot!("refreshes", d[12]);
            larp_tracy::plot!("refreshes MB", d[13] / 1e6);
            larp_tracy::plot!("list calls", d[14]);
            larp_tracy::plot!("list calls ms", d[15] / 1e6);
            larp_tracy::plot!("write-watch askings ms", d[16] / 1e3);
        }
    }

    fn deltas(&mut self, now: [u64; PLOTTED]) -> [f64; PLOTTED] {
        let d = std::array::from_fn(|i| {
            (now[i].saturating_sub(self.last[i]) + std::mem::take(&mut self.carry[i])) as f64
        });
        self.last = now;
        d
    }

    /// The relay and recording threads can add work between the last
    /// sample and each swap. That work belongs to the next interval.
    fn taken_second(&mut self, totals: [u64; 7]) {
        for (i, total) in TAKEN_EACH_SECOND.into_iter().zip(totals) {
            self.carry[i] = total.saturating_sub(self.last[i]);
            self.last[i] = 0;
        }
    }

    #[cfg(feature = "diagnostics")]
    /// The counters `which` were taken (set to 0) by a line.
    fn taken(&mut self, which: &[usize]) {
        for &i in which {
            self.last[i] = 0;
        }
    }
}

#[test]
fn work_after_the_plots_sample_survives_the_counter_reset() {
    let mut plots = Plots::new();
    plots.deltas([10; PLOTTED]);
    plots.taken_second([13; 7]);
    let delta = plots.deltas([2; PLOTTED]);
    for i in TAKEN_EACH_SECOND {
        assert_eq!(delta[i], 5.0);
    }
    assert_eq!(plots.deltas([3; PLOTTED])[8], 1.0);
}

/// The build of the program, for the window's caption ([`name_build`]).
static BUILD: OnceLock<&'static str> = OnceLock::new();

/// Names the build that runs, which the caption then shows after `larp`:
/// what a window on the screen is can be read off it. The front end knows
/// the name (`apps/larp` `stamp.rs`); set before the title starts.
pub fn name_build(build: &'static str) {
    let _ = BUILD.set(build);
    crate::overlay::perf::start_session();
}

/// The short build hash passed to [`name_build`], if set.
pub fn build_name() -> Option<&'static str> {
    BUILD.get().copied()
}

/// The frame rate, shown in the window's caption every second and logged
/// every few seconds.
struct Meter {
    since: std::time::Instant,
    frames: u32,
    #[cfg(feature = "diagnostics")]
    copy_stats_frames: u64,
    drawn: u64,
    logged: std::time::Instant,
    /// When the frame before was presented, and the times between
    /// presents since the last logged line, in microseconds
    /// ([`Meter::intervals_line`]).
    presented: Option<std::time::Instant>,
    intervals: Vec<u32>,
    plots: Plots,
}

impl Meter {
    fn new() -> Self {
        let now = std::time::Instant::now();
        Meter {
            since: now,
            frames: 0,
            #[cfg(feature = "diagnostics")]
            copy_stats_frames: 0,
            drawn: crate::draw::drawn(),
            logged: now,
            presented: None,
            intervals: Vec::new(),
            plots: Plots::new(),
        }
    }

    /// The line of the times between the title's presents since the last
    /// such line, each taken where the present call returned: how even
    /// the frames reach the screen, which the frame line's average does
    /// not say. The title moves its world by the time its frame before took,
    /// so what shows as uneven motion is the change from
    /// one time to the next.
    fn intervals_line(&mut self) {
        let mut times = std::mem::take(&mut self.intervals);
        if times.len() >= 2 {
            let mut steps: Vec<u32> = times.windows(2).map(|w| w[0].abs_diff(w[1])).collect();
            times.sort_unstable();
            steps.sort_unstable();
            let at = |sorted: &[u32], share: f64| {
                f64::from(sorted[((sorted.len() - 1) as f64 * share).round() as usize]) / 1e3
            };
            tracing::info!(
                "times between presents over {} frames: shortest {:.1} ms, median {:.1}, 95th percentile {:.1}, 99th \
                 {:.1}, longest {:.1}; change from one to the next: median {:.1} ms, 95th percentile {:.1}, largest {:.1}",
                times.len(),
                at(&times, 0.0),
                at(&times, 0.5),
                at(&times, 0.95),
                at(&times, 0.99),
                at(&times, 1.0),
                at(&steps, 0.5),
                at(&steps, 0.95),
                at(&steps, 1.0),
            );
        }
        times.clear();
        self.intervals = times;
    }

    /// Counts a presented frame.
    fn frame(&mut self, hwnd: HWND, frame: u64, vis: crate::overlay::Visible) {
        let now = std::time::Instant::now();
        let interval = self.presented.replace(now).map(|before| now - before);
        if let Some(dt) = interval {
            self.intervals.push(dt.as_micros().min(u128::from(u32::MAX)) as u32);
        }
        #[cfg(feature = "diagnostics")]
        tracing::trace!(target: "larp_gpu::frame", token = crate::frame::current(), "present: counted");
        #[cfg(feature = "diagnostics")]
        crate::copystat::presented();
        self.frames += 1;
        #[cfg(feature = "diagnostics")]
        {
            self.copy_stats_frames += 1;
        }
        self.plots.frame(frame, now, interval);
        if vis.has_hud() && !vis.boot() {
            crate::overlay::perf::frame();
        }
        crate::cardzones::frame();
        let elapsed = self.since.elapsed();
        if elapsed < std::time::Duration::from_secs(1) {
            return;
        }
        let drawn = crate::draw::drawn();
        let frames = f64::from(self.frames);
        let fps = frames / elapsed.as_secs_f64();
        let ms = elapsed.as_secs_f64() * 1000.0 / frames;
        let draws = (drawn - self.drawn) as f64 / frames;
        (self.since, self.frames, self.drawn) = (std::time::Instant::now(), 0, drawn);
        // Of a frame, ms preparing submissions and ms waiting for the GPU.
        let take = |counter: &std::sync::atomic::AtomicU64| counter.swap(0, Ordering::Relaxed);
        let submit = SUBMISSION_US.each_ref().map(take);
        let copy = PREPARING.each_ref().map(take);
        let back = COPY_BACK.each_ref().map(take);
        let dropped = crate::draw::take_dropped();
        self.plots.taken_second([dropped, submit[0], submit[1], copy[0], copy[1], back[0], back[1]]);
        let [cpu, gpu] = submit.map(|us| us as f64 / 1000.0 / frames);
        let per_frame = |[us, bytes]: [u64; 2]| [us as f64 / 1e3 / frames, bytes as f64 / 1e6 / frames];
        let [copy_ms, copy_mb] = per_frame(copy);
        let [back_ms, back_mb] = per_frame(back);
        let dropped = dropped as f64 / frames;
        let indirect = crate::list::take_indirect() as f64 / frames;
        let mesh_largest = MESH_GROUPS[0].swap(0, Ordering::Relaxed);
        let mesh_groups = MESH_GROUPS[1].swap(0, Ordering::Relaxed) as f64 / frames;
        let [spent, full] = [0, 1].map(|i| BUDGET_SPENT[i].swap(0, Ordering::Relaxed));
        tracing::debug!(
            "indirect mesh dispatches: the largest group count asked for {mesh_largest} (run: at most 65535), {mesh_groups:.0} groups asked per frame \
             by records clamped for their own draw (alone or replayed); the most of a list's indirect budget one run spent {:.2}%, \
             {full} runs spent all of it (their later records ran empty)",
            spent as f64 * 100.0 / f64::from(1u32 << 27),
        );
        {
            let n = CLAMP_NOTES.each_ref().map(|c| c.swap(0, Ordering::Relaxed) as f64 / frames);
            tracing::debug!(
                "indirect records the clamp bounded per frame: for their own execution {:.1}, the counts of {:.2} of them \
                 changed (bounds or budget)",
                n[1],
                n[0],
            );
        }
        {
            let m = |i: usize| crate::shadow::MAPPED[i].load(Ordering::Relaxed);
            let c = |i: usize| SCRATCH_ON_CARD[i].load(Ordering::Relaxed);
            tracing::debug!(
                "buffers in the card's memory that the CPU maps (GPU upload heaps), since the start: windows outside buffers \
                 {} MB alive ({} made, {} left in the PC's memory for room), {} declarations of \
                 shader writes to them (the CPU reads those over the bus); list scratch {} chunks {} MB",
                m(0) >> 20,
                m(1),
                m(2),
                m(3),
                c(0),
                c(1) >> 20
            );
            let r = crate::shadow::MAPPED_READ.each_ref().map(|r| r.swap(0, Ordering::Relaxed) as f64 / 1e6 / frames);
            tracing::debug!(
                "  read by the CPU from copies mapped in the card's memory (write-combined, over the bus; each megabyte \
                 costs some tens of milliseconds), MB per frame: snapshots of declared ranges {:.3}, the compare after \
                 the card {:.3}, the landing's merges {:.3}, diagnostics {:.3}",
                r[0],
                r[1],
                r[3],
                r[4],
            );
        }
        {
            let r = crate::shadow::RACE.each_ref().map(|r| r.swap(0, Ordering::Relaxed));
            tracing::debug!(
                "  shader-written bytes at risk since the last line (each kind warned the first 8 times): declared ranges \
                 released while a flight in the air still declared them {} (diagnostics builds), released twice by one \
                 landing {}, snapshots given back with parts not yet taken {}, compares or merges that \
                 found no snapshot {}, merges left with title memory not there {}; snapshot parts taken {}; \
                 4 KiB pieces of our writes into title memory that failed {}",
                r[0],
                r[1],
                r[2],
                r[4],
                r[5],
                r[6],
                r[7],
            );
        }
        late_line(frames);
        #[cfg(feature = "diagnostics")]
        crate::queues::line(frames);
        #[cfg(feature = "diagnostics")]
        crate::safecopy::steps_line(frames);
        #[cfg(feature = "diagnostics")]
        crate::fillclose::line(frames);
        #[cfg(feature = "diagnostics")]
        crate::constcheck::line(frames);
        #[cfg(feature = "diagnostics")]
        crate::passrec::line(frames);
        #[cfg(feature = "diagnostics")]
        crate::descriptor::host::drawstat::line(frames);
        #[cfg(feature = "diagnostics")]
        crate::descriptor::stage::line(frames);
        #[cfg(feature = "diagnostics")]
        crate::list::dispatch_x_line(frames);
        #[cfg(feature = "diagnostics")]
        crate::skinstat::line(frames);
        #[cfg(feature = "diagnostics")]
        crate::nullviews::line(frames);
        let copy_queue_mb = copy_line(frames);
        if vis.has_hud() {
            crate::overlay::perf::second(
                card_clock_line(frames, ms),
                None,
                fps,
                copy_mb + copy_queue_mb,
                copy_ms,
                back_mb,
                back_ms,
                draws,
            );
        } else if tracing::enabled!(tracing::Level::DEBUG) {
            let _ = card_clock_line(frames, ms);
        }
        crate::hostmem::second();
        crate::heapfeed::line(frames);
        presents_ahead_line();
        crate::shadow::back_line(frames);
        {
            let [passes, pieces, compares] = [0, 1, 2].map(|i| CARD_PASSES[i].swap(0, Ordering::Relaxed) as f64 / frames);
            if passes + compares > 0.0 {
                tracing::debug!(
                    "our passes over copies in the card's memory per frame: {passes:.0} hash passes over {pieces:.0} pieces after \
                     ranges were sent up, {compares:.0} compare passes"
                );
            }
        }
        {
            #[cfg(feature = "diagnostics")]
            crate::texture::unfed_line(frames);
            let [changes, waiting, under_way] = [0, 1, 2].map(|i| {
                crate::watch::REMAPS[i].swap(0, Ordering::Relaxed) as f64 / [1.0, 1e3, 1e3][i] / frames
            });
            if changes > 0.0 {
                let [maps, mapped, unmaps, unmapped, cuts, again, faults, late, section, place, singly, joined] =
                    crate::watch::VIEW_CALLS.each_ref().map(|c| c.swap(0, Ordering::Relaxed) as f64 / frames);
                tracing::debug!(
                    "changes of title memory's mapping per frame: {changes:.0}, {waiting:.1} ms of them waiting for reads in place, \
                     {under_way:.1} ms under way (each holds the bytes it changes); views mapped {maps:.1} showing {mapped:.1} \
                     pages, taken away {unmaps:.1} showing {unmapped:.1} pages, of them {cuts:.1} for a part only ({again:.1} \
                     pages mapped again) and {joined:.1} to be mapped again as part of a longer view; views that \
                     ended short of the pages asked for: {section:.1} at a page of another section, {place:.1} at a page not at the next place of the section, {singly:.1} pages \
                     mapped one by one over placeholders that would not join; title threads' faults in such a gap: \
                     {faults:.2} waited out, {late:.2} that found the address mapped again; views alive now {}",
                    crate::watch::VIEWS_ALIVE.load(Ordering::Relaxed)
                );
            }
            // The layer's allocator makes no such changes: its own line.
            crate::pager::line(frames);
            crate::mips::line(frames);
            crate::slotfree::line(frames);
            #[cfg(feature = "diagnostics")]
            crate::shows::line();
            #[cfg(feature = "diagnostics")]
            crate::tableslots::line(frames);
        }
        // Passes over the heap's buffer views for shaders that pick them by index.
        let picked = crate::draw::HEAP_BUFFER_PASSES.swap(0, Ordering::Relaxed) as f64 / frames;
        let picked_ms =
            crate::draw::HEAP_BUFFER_MICROS.swap(0, Ordering::Relaxed) as f64 / 1e3 / frames;
        let [picked_views, picked_copies] =
            [0, 1].map(|i| crate::draw::HEAP_PASS_VIEWS[i].swap(0, Ordering::Relaxed) as f64 / frames);
        // Copies between depth textures and their colour twins, each way.
        let [twin_to_depth, twin_to_colour] =
            [2, 3].map(|i| crate::resource::TWINS[i].swap(0, Ordering::Relaxed) as f64 / frames);
        // Depth planes drawn from their twins.
        let planes = crate::resource::PLANES[0].swap(0, Ordering::Relaxed) as f64 / frames;
        // Copies in the card's memory (`crate::shadow::cards`).
        let card = crate::shadow::card_stats();
        #[cfg(feature = "diagnostics")]
        let slow = crate::watch::slow_asks();
        // Over the same frames as the counts above.
        #[cfg(feature = "diagnostics")]
        let drops = crate::pipeline::take_drops();
        if self.logged.elapsed() >= std::time::Duration::from_secs(5) {
            self.logged = std::time::Instant::now();
            self.intervals_line();
            crate::reflex::line();
            #[cfg(feature = "diagnostics")]
            crate::descriptor::makings_line();
            #[cfg(feature = "diagnostics")]
            tracing::debug!(
                "write-watch askings of a millisecond or more: {:.1} a frame, {:.1} ms a frame; the longest asking {:.1} ms",
                slow[0] as f64 / frames,
                slow[1] as f64 / 1e3 / frames,
                slow[2] as f64 / 1e3
            );
            {
                use crate::shadow::SMALL;
                let taken: [f64; 2] = std::array::from_fn(|i| SMALL[1 + i].swap(0, Ordering::Relaxed) as f64 / frames);
                let merge: [f64; 4] =
                    std::array::from_fn(|i| crate::shadow::MERGE_SETTLES[i].swap(0, Ordering::Relaxed) as f64 / frames);
                tracing::debug!(
                    "small title buffers' copies (under the least size of a copy in the card's memory) alive: {} in the \
                     PC's memory; per frame: {:.0} asked for in the card's memory, {:.0} in the PC's memory only; \
                     settles asked by the merge of title bytes under flights' writes, per frame, by why: not \
                     write-watched {:.2}, the journal could not say {:.2}, no snapshot {:.2}, too many changed runs for \
                     copies in the card's memory {:.2}",
                    SMALL[0].load(Ordering::Relaxed),
                    taken[0],
                    taken[1],
                    merge[0],
                    merge[1],
                    merge[2],
                    merge[3],
                );
            }
            {
                let per_frame = |i: usize| card[i] as f64 / frames;
                tracing::debug!(
                    "host copies in the card's memory: {} copies {} MB, their bytes from before {} MB; per frame: \
                     {:.1} MB sent up in {:.0} ranges, {:.0} pieces compared on the card, {:.0} of them fetched \
                     ({:.1} MB) with {:.1} more waits for the card ({:.1} ms)",
                    card[7],
                    card[8] >> 20,
                    card[9] >> 20,
                    per_frame(0) / 1e6,
                    per_frame(1),
                    per_frame(2),
                    per_frame(3),
                    per_frame(4) / 1e6,
                    per_frame(5),
                    per_frame(6) / 1e3
                );
            }
            crate::made::log(frames);
            crate::allocators::log(frames);
            {
                let why = [0, 1, 2, 3, 4].map(|i| crate::draw::HEAP_PASS_WHY[i].swap(0, Ordering::Relaxed) as f64 / frames);
                let freed = [0, 1].map(|i| crate::descriptor::host::FREED_SLOTS[i].swap(0, Ordering::Relaxed) as f64 / frames);
                // The sweep is a diagnostics build's (`crate::draw`'s pass).
                #[cfg(feature = "diagnostics")]
                let sweep = {
                    let found = [0, 1, 2, 3, 4].map(|i| crate::draw::HEAP_SWEEP_FOUND[i].load(Ordering::Relaxed));
                    format!(
                        "{:.0} as the sweep's share; slots the sweep found changed that none of those had named, so far: {} \
                         whose view had ended, {} whose memory has no copy any more, {} with a copy where there was none, {} \
                         with another copy, {} reading another range of the same copy",
                        why[4], found[0], found[1], found[2], found[3], found[4],
                    )
                };
                #[cfg(not(feature = "diagnostics"))]
                let sweep = "no sweep in this build";
                tracing::debug!(
                    "buffer views picked by index, looked at per frame by what named them: {:.0} written, {:.0} whose \
                     view a release ended, {:.0} whose memory's host copies changed, {:.0} in a pass over all of them, \
                     {sweep}; view slots the title freed per frame: {:.0}, {:.0} of them holding a buffer view (named as \
                     written)",
                    why[0],
                    why[1],
                    why[2],
                    why[3],
                    freed[0],
                    freed[1],
                );
            }
            tracing::debug!(
                "heap buffer views picked by index per frame: {picked:.1} passes, {picked_ms:.1} ms, {picked_views:.0} \
                 buffer views looked at, {picked_copies:.0} host copies refreshed; texture slots written so far: {placed} \
                 placed, {objects} of objects; buffer views left null as the host would refuse them, so far: {refused}",
                placed = crate::descriptor::host::PLACED_TEXTURE_SLOTS.load(Ordering::Relaxed),
                objects = crate::descriptor::host::OBJECT_TEXTURE_SLOTS.load(Ordering::Relaxed),
                refused = crate::descriptor::host::REFUSED_VIEWS.load(Ordering::Relaxed),
            );
            tracing::debug!(
                "depth textures with unordered access, so far: {du0} made, bound as depth {du1} times, cleared as depth \
                 {du2} times, unordered views refused {du3} times; depth twins: {} alive, {} depth textures left without \
                 one; per frame: twin copies {twin_to_depth:.1} into depth textures and {twin_to_colour:.1} into twins, \
                 depth planes drawn from their twins {planes:.1}; depth planes not given back to a twin, so far: {}",
                crate::resource::TWINS[0].load(Ordering::Relaxed),
                crate::resource::TWINS[1].load(Ordering::Relaxed),
                crate::resource::PLANES[1].load(Ordering::Relaxed),
                du0 = crate::resource::DEPTH_UNORDERED[0].load(Ordering::Relaxed),
                du1 = crate::resource::DEPTH_UNORDERED[1].load(Ordering::Relaxed),
                du2 = crate::resource::DEPTH_UNORDERED[2].load(Ordering::Relaxed),
                du3 = crate::resource::DEPTH_UNORDERED[3].load(Ordering::Relaxed),
            );
            tracing::info!(
                "{fps:.1} fps, {ms:.1} ms/frame ({cpu:.1} ms preparing: copies {copy_ms:.1} ms {copy_mb:.1} MB; {gpu:.1} ms \
                 on the GPU; {back_ms:.1} ms copying back {back_mb:.1} MB), {draws:.0} draws/frame; dropped per frame: \
                 {dropped:.0} without a host pipeline ({making} being made), {indirect:.0} indirect executions; copies of \
                 title memory alive: windows outside buffers {card_windows} on the card {card_windows_mb} MB, \
                 {pc_windows} in the PC's memory {pc_windows_mb} MB; big title buffers' {card_buffers} on the card \
                 {card_buffers_mb} MB; left in the PC's memory for room since the start {refused}",
                making = crate::pipeline::making(),
                card_windows = crate::shadow::MAPPED_ALIVE.load(Ordering::Relaxed),
                card_windows_mb = crate::shadow::MAPPED[0].load(Ordering::Relaxed) >> 20,
                pc_windows = crate::shadow::WINDOWS_IN_PC[0].load(Ordering::Relaxed),
                pc_windows_mb = crate::shadow::WINDOWS_IN_PC[1].load(Ordering::Relaxed) >> 20,
                card_buffers = card[7],
                card_buffers_mb = card[8] >> 20,
                refused = crate::cardmem::REFUSED.load(Ordering::Relaxed),
            );
            crate::cardzones::report();
            if let Some(report) = ON_EVERY_REPORT.get() {
                report();
            }
            #[cfg(feature = "diagnostics")]
            {
                crate::copystat::log(std::mem::take(&mut self.copy_stats_frames) as f64);
                let reports = ON_REPORT.lock().unwrap_or_else(|e| e.into_inner()).clone();
                for report in reports {
                    report();
                }
                self.plots.taken(&TAKEN_BY_LINES);
                for (why, n) in drops.iter().take(40) {
                    tracing::debug!(
                        "draws dropped without a host pipeline: {:.1} a frame, {why}",
                        *n as f64 / frames
                    );
                }
            }
        }
        let build = BUILD.get().map(|build| format!(" ({build})")).unwrap_or_default();
        let text = format!("mythical | larp{build} {fps:.0} fps {ms:.1} ms/frame {draws:.0} draws/frame");
        let mut text: Vec<u16> = text.encode_utf16().collect();
        text.push(0);
        // Setting the text waits for the window's thread (a title thread,
        // which may not pump for a while), so a thread of ours does it and
        // presenting never waits; it takes the newest text when free.
        static PENDING: Mutex<Option<(usize, Vec<u16>)>> = Mutex::new(None);
        static SETTER: std::sync::Once = std::sync::Once::new();
        *PENDING.lock().unwrap_or_else(|e| e.into_inner()) = Some((hwnd.0 as usize, text));
        SETTER.call_once(|| {
            let _ = std::thread::Builder::new()
                .name("larp-caption".into())
                .spawn(|| {
                    loop {
                        let next = PENDING.lock().unwrap_or_else(|e| e.into_inner()).take();
                        match next {
                            // SAFETY: a window handle and a NUL-terminated text.
                            Some((hwnd, text)) => unsafe {
                                let _ = SetWindowTextW(HWND(hwnd as *mut _), PCWSTR(text.as_ptr()));
                            },
                            None => std::thread::sleep(std::time::Duration::from_millis(100)),
                        }
                    }
                });
        });
    }
}

impl Host {
    /// Shows `shown`, a title texture's host copy, as frame `frame` (saved
    /// if captures are on), with the planes `over` laid over it in their
    /// order (`crate::planes`); the window's picture has the size of the
    /// largest of them. The title has handed them to the display, which
    /// on the host is the common layout (`crate::barriers`): the copy and
    /// the draws read them there, bracketed like any of the layer's own at
    /// a submission if they are not. `spaces` are the colour spaces
    /// (`DXGI_COLOR_SPACE_TYPE`) the title presents them in, `shown`'s first
    /// and then each of `over`'s, for HDR output (`crate::hdr`). `None` if
    /// nothing was shown; else, in diagnostics builds, whether the frame was
    /// black.
    pub(crate) fn present(
        &self,
        shown: &crate::resource::HostTexture,
        over: &[std::sync::Arc<crate::resource::HostTexture>],
        spaces: &[u32],
        frame: u64,
    ) -> Option<bool> {
        let _zone = larp_tracy::zone!("present: copy and Present");
        let texture = &shown.texture;
        // SAFETY: a live resource.
        let desc = unsafe { texture.GetDesc() };
        let Some(format) = swap_format(desc.Format) else {
            tracing::warn!(format = desc.Format.0, "present: a picture of this format cannot be presented");
            return None;
        };
        // The planes laid over the first, each with the format it is read
        // in: its own as the window has it.
        let space_of = |i: usize| spaces.get(i).copied().unwrap_or(0);
        let over: Vec<(&crate::resource::HostTexture, DXGI_FORMAT, u32, u32, u32)> = over
            .iter()
            .enumerate()
            .filter_map(|(i, plane)| {
                // SAFETY: a live resource.
                let of = unsafe { plane.texture.GetDesc() };
                let Some(viewed) = swap_format(of.Format) else {
                    static ONCE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
                    if !ONCE.swap(true, Ordering::Relaxed) {
                        tracing::warn!(format = of.Format.0, "present: a plane of this format is not shown (said once)");
                    }
                    return None;
                };
                Some((&**plane, viewed, of.Width as u32, of.Height, space_of(i + 1)))
            })
            .collect();
        let own = (desc.Width as u32, desc.Height);
        // For custom/ultrawide outputs, keep the swap chain at the scene's own
        // dimensions rather than scaling it up to a supersampled UI overlay
        // plane (avoids double-resampling the 3D scene and running frame
        // generation at 5160x2160+ for a 3440x1440 output). Likewise under
        // AMD's frame generation swap chain (`FSR_FG_PROXY=1`): it generates
        // at the picture's size and its present callback copies each picture
        // whole into the swap chain's buffer, so a buffer of the 4K UI
        // plane's size under a smaller output got black generated frames.
        // The callback scales the planes down to the buffer itself.
        let (width, height) = if crate::dxgi::custom_output().is_some() || crate::fsrfg::proxy_asked() {
            own
        } else {
            over.iter().fold(own, |(w, h), plane| (w.max(plane.2), h.max(plane.3)))
        };
        // Under HDR output (`crate::hdr`) the swap chain is HDR10 whatever
        // the title's format, and every plane is drawn by the HDR pass.
        let hdr = crate::hdr::active();
        let picture_format = format;
        let format = if hdr { crate::hdr::FORMAT } else { picture_format };
        // The first plane is copied where it has the picture's size, and
        // drawn stretched where it has not.
        let whole = own == (width, height) && !hdr;
        if !over.is_empty() {
            static ONCE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
            if !ONCE.swap(true, Ordering::Relaxed) {
                tracing::debug!(
                    first = ?own,
                    over = ?over.iter().map(|plane| (plane.2, plane.3)).collect::<Vec<_>>(),
                    picture = ?(width, height),
                    frame,
                    "present: the title presents more than one plane; the later ones are blended over the first"
                );
            }
        }
        // Initialize any lazily created placed render targets (including
        // `shown` or `over` planes created just before present) and drain any
        // queued or in-flight CPU-lock uploads targeting those planes with
        // full submission serialization and fence-backed lifetime before frame
        // generation (`dlssfg::present` / `run_own` / Streamline) or present
        // copies read them. Because `submitted` and `in_flight_objects` clear
        // only after `ExecuteCommandLists` returns, `Host::present` blocks via
        // `execute(&[])` if a concurrent submission is still mid-init or
        // mid-upload, or if an upload for `shown`/`over` was queued after an
        // earlier submission's `take_objects` snapshot.
        if !present_allowed_given(EXITING_PRESENT.load(Ordering::Acquire)) {
            return None;
        }
        let needs_placed_drain = PENDING_PLACED_RT_INITS.has_unsubmitted()
            || (PENDING_PLACED_RT_INITS.any_queued() && {
                let mut targets = Vec::with_capacity(1 + over.len());
                targets.push(std::ptr::from_ref(shown) as usize);
                targets.extend(over.iter().map(|plane| std::ptr::from_ref(plane.0) as usize));
                crate::texevents::has_pending_object_uploads(&targets)
            });
        if needs_placed_drain {
            self.execute(&[]);
        }
        let mut presenter = self.presenter.lock().unwrap_or_else(|e| e.into_inner());
        if !present_allowed_given(EXITING_PRESENT.load(Ordering::Acquire)) {
            return None;
        }
        if presenter.is_none() {
            *presenter = match self.presenter(width, height, format) {
                Ok(p) => Some(p),
                Err(e) => {
                    tracing::warn!(error = %e, "swap chain: not made");
                    return None;
                }
            };
        }
        let p = presenter.as_mut()?;
        if (p.width, p.height, p.format) != (width, height, format) {
            // Presents sent ahead hold back buffers until they have run.
            settle_now(WHY_SYNC);
            crate::dlssfg::before_resize();
            // SAFETY: no back buffer is held; every submission was waited
            // for. Under XeSS's proxy once its own queue work is done too.
            let swap_chain = &p.swap_chain;
            let buffers = p.buffers;
            let resize = || unsafe { swap_chain.ResizeBuffers(buffers, width, height, format, swap_chain_flags()) };
            let resized = match p.xefg.as_mut() {
                Some(xefg) => match xefg.resize(resize) {
                    Some(resized) => resized,
                    None => {
                        // A pending fence is not a failed ResizeBuffers.
                        // Keep the entire proxy and retry the same fence.
                        static SLOW: std::sync::Once = std::sync::Once::new();
                        SLOW.call_once(|| tracing::warn!("XeSS: waiting for its queue before resizing the swap chain"));
                        return None;
                    }
                },
                None => resize(),
            };
            match resized {
                Ok(()) => {
                    (p.width, p.height, p.format) = (width, height, format);
                    for entry in &mut p.ahead {
                        if let Some(h) = entry.2.take() {
                            p.ui.retire_hold(h);
                        }
                    }
                    p.ui.invalidate();
                    crate::overlay::perf::set_output_size(width, height);
                    if hdr {
                        crate::hdr::prepare(&p.swap_chain);
                    }
                    crate::overlay::set_output_state(format, width, height);
                    p.ui.spawn_prepare(format, width, height);
                    tracing::info!(
                        width,
                        height,
                        format = format.0,
                        buffers,
                        frame,
                        "swap chain: buffers made again for another size or format"
                    );
                    self.log_video_memory("right after the swap chain's buffers were made again");
                }
                Err(e) => {
                    tracing::warn!(error = %e, width, height, buffers, "swap chain: not resized");
                    if p.xefg.is_some() {
                        // ResizeBuffers itself failed after a completed wait.
                        // Fall back once instead of failing every present.
                        for entry in &mut p.ahead {
                            if let Some(h) = entry.2.take() {
                                p.ui.retire_hold(h);
                            }
                        }
                        crate::xefg::give_up("the proxy refused ResizeBuffers");
                        *presenter = None;
                    }
                    return None;
                }
            }
        }
        // The swap chain's HDR10 metadata after a change of the look: not
        // while frame generation's thread presents on the swap chain.
        if hdr && crate::hdr::look_changed() {
            crate::dlssfg::held_still(|| crate::hdr::refresh(&p.swap_chain));
        }
        // Frame generation shows the frame itself, behind the frames it
        // generates before it, unless the frame is read back at once.
        let read_now = crate::capture::wanted(frame) || crate::capture::listed(frame);
        let laid: Vec<crate::dlssfg::Over> = over.iter().map(|plane| (plane.0, plane.1)).collect();
        // The colour spaces of what is laid: the picture's, then the planes'.
        let laid_in: Vec<u32> = std::iter::once(space_of(0)).chain(over.iter().map(|plane| plane.4)).collect();
        // Single Acquire visibility load for the entire Present path: when empty,
        // zero overlay, boot, or HUD telemetry work runs.
        let vis = crate::overlay::visible();
        // Drain host-side post-boot resources and completed `p.ahead` holds
        // BEFORE `dlssfg::present` can early-return so active frame generation
        // cannot strand Host presenter boot resources or holds. Both outer gates
        // inspect presenter-local fields only (zero extra atomics on hidden gameplay).
        if !vis.boot() && p.ui.has_boot_resources() {
            p.ui.release_boot_if_done();
        }
        if !vis.has_progress() && p.ui.has_legacy_progress_cache() {
            p.ui.release_legacy_progress_cache();
        }
        if p.ahead.iter().any(|(_, _, h)| h.is_some()) {
            let finished = FINISHED.load(Ordering::Acquire);
            for entry in &mut p.ahead {
                if entry.1 <= finished
                    && let Some(h) = entry.2.take()
                {
                    p.ui.retire_hold(h);
                }
            }
        }
        // XeSS's swap chain shows its frames itself (`crate::xefg`).
        if p.xefg.is_none() && crate::dlssfg::present(
            self,
            &p.swap_chain,
            shown,
            &laid,
            &laid_in,
            [own.0, own.1],
            [width, height],
            picture_format,
            format,
            read_now,
            vis,
        ) {
            p.meter.frame(p.hwnd, frame, vis);
            return Some(false);
        }
        // SAFETY: our swap chain, list and a live source texture.
        unsafe {
            let index = p.swap_chain.GetCurrentBackBufferIndex();
            let Ok(back) = p.swap_chain.GetBuffer::<ID3D12Resource>(index) else {
                return None;
            };
            // Sent ahead ([`late`]) unless the frame is to be
            // read back at once (a saved or listed frame): then a list of
            // its own, one whose last flight has finished or a new one.
            let mut air = 0;
            let slot = if late() && !read_now {
                let finished = FINISHED.load(Ordering::Acquire);
                air = p.ahead.iter().filter(|(_, flown, _)| *flown > finished).count() as u64;
                let chosen = p.ahead.iter().position(|(_, flown, _)| *flown <= finished).or_else(|| {
                    let list = self.new_list().ok()?;
                    list.close();
                    p.ahead.push((list, 0, None));
                    Some(p.ahead.len() - 1)
                });
                // Release finished idle entries' allocator leases and inline UI
                // holds off-Present, and drop excess spike entries beyond a steady-state pool.
                const AHEAD_KEEP: usize = 4;
                if let Some(mut new_chosen) = chosen {
                    if let Some(h) = p.ahead[new_chosen].2.take() {
                        p.ui.retire_hold(h);
                    }
                    let mut idle_kept = 0usize;
                    let mut i = 0;
                    while i < p.ahead.len() {
                        if i != new_chosen && p.ahead[i].1 <= finished {
                            if idle_kept < AHEAD_KEEP {
                                p.ahead[i].0.release();
                                if let Some(h) = p.ahead[i].2.take() {
                                    p.ui.retire_hold(h);
                                }
                                idle_kept += 1;
                                i += 1;
                            } else {
                                let (_, _, old_hold) = p.ahead.remove(i);
                                if let Some(h) = old_hold {
                                    p.ui.retire_hold(h);
                                }
                                if i < new_chosen {
                                    new_chosen -= 1;
                                }
                            }
                        } else {
                            i += 1;
                        }
                    }
                    Some(new_chosen)
                } else {
                    None
                }
            } else {
                None
            };
            let copy = match slot {
                Some(i) => &p.ahead[i].0,
                None => &p.copy,
            };
            copy.reset();
            let list = &copy.list;
            // Its card time under its own name; it goes with the
            // submission made of it below (`crate::cardzones::layer`).
            crate::cardzones::layer(list, false, "layer: the present's copy");
            let reads = if whole { crate::barriers::ACCESS_COPY_SOURCE } else { crate::barriers::ACCESS_SHADER_RESOURCE };
            let (mut read, mut unread) = crate::barriers::bracket(shown, reads);
            for plane in &over {
                let (there, from) = crate::barriers::bracket(plane.0, crate::barriers::ACCESS_SHADER_RESOURCE);
                read.extend(there);
                unread.extend(from);
            }
            crate::barriers::record_textures(list, &read);
            // The picture: the first plane, then the others over it. With
            // planes drawn, a saved frame is read from the picture.
            let drawn = !whole || !over.is_empty();
            let mut state = D3D12_RESOURCE_STATE_PRESENT;
            let to = |state: &mut D3D12_RESOURCE_STATES, next: D3D12_RESOURCE_STATES| {
                crate::barriers::resource_barrier(list, &[transition(&back, *state, next)]);
                *state = next;
            };
            let (booting, mut overlay_shown) = if vis.empty() {
                (false, false)
            } else {
                let b = vis.boot() && !crate::overlay::boot::check_dismissed();
                (b, !b && vis.has_panels())
            };
            // XeSS (`crate::xefg`) and Streamline DLSS-G (`crate::streamline`)
            // are given the frame's inputs once the scene is in the back buffer,
            // before the title's planes or our overlay are drawn over it: the
            // back buffer then is the scene without the interface (HUD-less
            // colour), avoiding any separate 4K HUD-less copy or second command
            // list submission.
            let stretched = u64::from(own.0) * u64::from(height) != u64::from(own.1) * u64::from(width);
            let plain_xess = read_now || stretched || booting;
            let plain_sl = read_now || booting;
            let sl_active = p.xefg.is_none() && crate::dlssfg::streamline_active();
            // The scene drawn alone first under HDR only for a frame XeSS or
            // Streamline generates to.
            let scene_for_fg = (p.xefg.is_some() && !plain_xess && crate::dlssfg::xess_inputs_waiting())
                || (sl_active && !plain_sl && crate::dlssfg::streamline_inputs_waiting());
            let mut xess = p.xefg.as_mut().map(|x| (x, plain_xess));
            let mut sl = sl_active.then_some(plain_sl);
            // An interface plane or overlay is laid over the picture: a frame
            // tagged without the scene before it gets no HUD-less copy.
            let hud = !over.is_empty() || overlay_shown;
            let mut tag = |hudless: Option<crate::dlssfg::Hudless<'_>>| {
                if let Some((x, plain)) = xess.take() {
                    crate::dlssfg::tag_xess(self, x, copy, frame, [width, height], plain, hud, hudless);
                } else if let Some(plain) = sl.take() {
                    crate::dlssfg::tag_streamline(self, copy, [width, height], format, plain, hudless);
                }
            };
            if !booting && p.ui.has_boot_resources() {
                p.ui.release_boot_if_done();
            }
            let mut ui_hold: Option<crate::overlay::batch::Hold> = None;
            let mut boot_drawn = false;
            if booting {
                let retained_ok = {
                    let hold = ui_hold.get_or_insert_with(crate::overlay::batch::Hold::empty);
                    p.ui.draw_boot(self, list, &back, &mut state, format, width, height, hold)
                };
                if retained_ok {
                    boot_drawn = true;
                } else {
                    match crate::overlay::boot::resolve_boot_fallback(
                        crate::overlay::boot::check_dismissed(),
                        crate::overlay::batch::shaders_available(),
                        crate::overlay::batch::renderer_failed(),
                    ) {
                        crate::overlay::boot::BootFallbackAction::RenderScene => {
                            p.ui.rollback_unsubmitted();
                            overlay_shown = vis.has_panels();
                        }
                        crate::overlay::boot::BootFallbackAction::ClearCanvas => {
                            to(&mut state, D3D12_RESOURCE_STATE_RENDER_TARGET);
                            crate::overlay::boot::clear_canvas(self, list, &back, format, 0);
                            boot_drawn = true;
                        }
                        crate::overlay::boot::BootFallbackAction::LegacyFallback => {
                            if let Some(copy_src) = p.ui.resolve_legacy_boot(format, width, height, vis) {
                                to(&mut state, D3D12_RESOURCE_STATE_RENDER_TARGET);
                                crate::overlay::boot::clear_black(self, list, &back, 0);
                                to(&mut state, D3D12_RESOURCE_STATE_COPY_DEST);
                                let buf =
                                    crate::overlay::boot::copy_legacy_ready(list, &back, width, height, copy_src);
                                ui_hold
                                    .get_or_insert_with(crate::overlay::batch::Hold::empty)
                                    .legacy_boot = Some(buf);
                                boot_drawn = true;
                            } else if crate::overlay::boot::check_dismissed() {
                                p.ui.rollback_unsubmitted();
                                overlay_shown = vis.has_panels();
                            } else {
                                to(&mut state, D3D12_RESOURCE_STATE_RENDER_TARGET);
                                crate::overlay::boot::clear_black(self, list, &back, 0);
                                boot_drawn = true;
                            }
                        }
                    }
                }
            }
            let capture = if boot_drawn {
                tag(None);
                None
            } else {
                if whole {
                    to(&mut state, D3D12_RESOURCE_STATE_COPY_DEST);
                    list.CopyResource(&back, texture);
                }
                if drawn {
                    to(&mut state, D3D12_RESOURCE_STATE_RENDER_TARGET);
                    let scene = || crate::dlssfg::Hudless { back: &back, state: D3D12_RESOURCE_STATE_RENDER_TARGET };
                    let by_hdr = hdr && {
                        let planes: Vec<crate::hdr::Plane> = std::iter::once((texture, picture_format, space_of(0)))
                            .chain(over.iter().map(|plane| (&plane.0.texture, plane.1, plane.4)))
                            .collect();
                        // The HDR pass draws all planes at once: for XeSS or
                        // Streamline DLSS-G, draw the scene alone first, tag
                        // it HUD-less, then composite all planes over it.
                        if !over.is_empty()
                            && scene_for_fg
                            && crate::hdr::record_hudless(self, list, &back, [width, height], format, planes[0])
                        {
                            tag(Some(scene()));
                        }
                        crate::hdr::record(self, list, &back, [width, height], format, &planes)
                    };
                    // Without HDR output, and where its pass drew nothing (it
                    // could not be made): the planes as they are, so that a
                    // picture is shown.
                    if !by_hdr {
                        if !whole {
                            crate::planes::record(self, list, &back, [width, height], format, texture, picture_format, false);
                        }
                        tag(hud.then(scene));
                        for plane in &over {
                            crate::planes::record(self, list, &back, [width, height], format, &plane.0.texture, plane.1, true);
                        }
                    }
                }
                // With only our own panel the current back buffer is the
                // clean scene, including on the direct copy and HDR paths.
                // A failed HDR scene pass with title planes has no such copy.
                tag((overlay_shown && over.is_empty()).then_some(crate::dlssfg::Hudless { back: &back, state }));
                crate::capture::wanted(frame)
                    .then(|| {
                        if drawn {
                            to(&mut state, D3D12_RESOURCE_STATE_COPY_SOURCE);
                            crate::capture::read_back(&self.device, list, &back)
                        } else {
                            crate::capture::read_back(&self.device, list, texture)
                        }
                    })
                    .flatten()
            };
            // The layer's panel over the frame, if one shows (never while booting).
            // Retained GPU UI composites active Progress (and HUD in Phase 2B) in
            // one pass; legacy CPU upload runs only for surfaces still using the
            // legacy painter (HUD/F10 until Phases 2B-3, or shader/runtime fallback).
            if overlay_shown {
                let retained_hud_published = vis.has_hud()
                    && crate::overlay::batch::retained_ready()
                    && crate::overlay::after_sunset::published_version(crate::overlay::batch::Surface::Hud) != 0;
                // Record active legacy HUD panels BEFORE retained Progress so
                // frame-local `legacy_hud_rects` reflects the exact rects drawn
                // into this command list (immune to concurrent show/hide races).
                let mut legacy_hud_drawn = false;
                let mut legacy_hud_rects = [None; 2];
                if vis.has_hud_panel() && !retained_hud_published {
                    if state != D3D12_RESOURCE_STATE_COPY_DEST {
                        to(&mut state, D3D12_RESOURCE_STATE_COPY_DEST);
                    }
                    let recorded = crate::overlay::record_filtered(
                        self,
                        list,
                        &back,
                        format,
                        width,
                        height,
                        false,
                        true,
                        true,
                    );
                    legacy_hud_rects = recorded.hud_rects;
                    if let Some(panels) = recorded.panels {
                        let hold = ui_hold.get_or_insert_with(crate::overlay::batch::Hold::empty);
                        if let Some(existing) = hold.legacy_panels.as_mut() {
                            existing.extend(panels);
                        } else {
                            hold.legacy_panels = Some(panels);
                        }
                    }
                    legacy_hud_drawn = true;
                }
                let (hud_drawn, prog_drawn) = if vis.has_hud() || vis.has_progress() {
                    let hold = ui_hold.get_or_insert_with(crate::overlay::batch::Hold::empty);
                    p.ui.draw_retained_surfaces(
                        self,
                        list,
                        &back,
                        &mut state,
                        format,
                        width,
                        height,
                        vis,
                        &legacy_hud_rects,
                        hold,
                    )
                } else {
                    (false, false)
                };
                if vis.has_progress()
                    && !prog_drawn
                    && crate::overlay::batch::use_legacy_fallback()
                    && let Some(copy_src) = p.ui.resolve_legacy_progress(format, width, height)
                {
                    if state != D3D12_RESOURCE_STATE_COPY_DEST {
                        to(&mut state, D3D12_RESOURCE_STATE_COPY_DEST);
                    }
                    let buf =
                        crate::overlay::copy_legacy_progress(list, &back, width, height, &legacy_hud_rects, copy_src);
                    ui_hold
                        .get_or_insert_with(crate::overlay::batch::Hold::empty)
                        .legacy_progress = Some(buf);
                }
                let need_fallback_hud = vis.has_hud_panel() && !hud_drawn && !legacy_hud_drawn;
                if vis.has_menu() || need_fallback_hud {
                    if state != D3D12_RESOURCE_STATE_COPY_DEST {
                        to(&mut state, D3D12_RESOURCE_STATE_COPY_DEST);
                    }
                    if let Some(panels) = crate::overlay::record_filtered(
                        self,
                        list,
                        &back,
                        format,
                        width,
                        height,
                        !need_fallback_hud,
                        true,
                        !vis.has_menu(),
                    )
                    .panels
                    {
                        let hold = ui_hold.get_or_insert_with(crate::overlay::batch::Hold::empty);
                        if let Some(existing) = hold.legacy_panels.as_mut() {
                            existing.extend(panels);
                        } else {
                            hold.legacy_panels = Some(panels);
                        }
                    }
                }
            }
            #[cfg(feature = "diagnostics")]
            let probe = if slot.is_some() { None } else { crate::capture::probe(&self.device, list, texture) };
            // Diagnostics: rows for the pass recorder's flash detector.
            #[cfg(feature = "diagnostics")]
            let rows = crate::passrec::rows(list, texture, frame);
            crate::barriers::record_textures(list, &unread);
            if state != D3D12_RESOURCE_STATE_PRESENT {
                to(&mut state, D3D12_RESOURCE_STATE_PRESENT);
            }
            crate::cardzones::layer_close(list);
            copy.close();
            let flown = match slot {
                Some(i) => {
                    let flown = self.execute_own(copy);
                    p.ahead[i].1 = flown;
                    // `execute_own` either submitted and fence-signaled (`flown != 0`)
                    // or executed synchronously to completion (`flown == 0`); confirm
                    // any recorded first-draw atlas init before storing or dropping.
                    if let Some(h) = ui_hold.as_mut() {
                        h.confirm_submitted();
                        p.ui.commit_submitted();
                    }
                    if flown != 0 {
                        p.ahead[i].2 = ui_hold;
                    } else if let Some(h) = ui_hold {
                        p.ui.retire_hold(h);
                    }
                    flown
                }
                None => {
                    self.execute(&[copy]);
                    // Synchronous execute completed on the GPU; confirm then retire `ui_hold` off-Present.
                    if let Some(h) = ui_hold.as_mut() {
                        h.confirm_submitted();
                        p.ui.commit_submitted();
                    }
                    if let Some(h) = ui_hold {
                        p.ui.retire_hold(h);
                    }
                    0
                }
            };
            // Retire prior Streamline DLSS-G input-copy pins strictly behind
            // this graphics-queue submission (fast-path no-op when inactive).
            crate::dlssfg::streamline_after_submit(flown);
            // The frame's submission ends with the present's list (XeLL's or
            // Reflex/PCL's marker).
            if let Some(xefg) = p.xefg.as_mut() {
                xefg.submitted();
            } else {
                crate::reflex::submit_end();
            }
            #[cfg(feature = "diagnostics")]
            crate::passrec::rows_sent(rows, flown);
            if let Some((buffer, footprint)) = capture {
                crate::capture::save_read_back(frame, &buffer, &footprint);
            }
            {
                let _zone = larp_tracy::zone!("swap chain Present");
                let called = std::time::Instant::now();
                match p.xefg.as_mut() {
                    Some(xefg) => {
                        xefg.present_starting();
                        let flags = if xefg.no_tearing { DXGI_PRESENT(0) } else { present_flags() };
                        let mut result = p.swap_chain.Present(0, flags);
                        if flags == DXGI_PRESENT_ALLOW_TEARING && result == DXGI_ERROR_INVALID_CALL {
                            xefg.set_present_id();
                            result = p.swap_chain.Present(0, DXGI_PRESENT(0));
                            // Remember a working flag set for this proxy only. ResizeBuffers
                            // still needs the flags used at swap chain creation.
                            xefg.no_tearing = result.is_ok();
                        }
                        let generated = xefg.presented(result == windows::Win32::Foundation::S_OK);
                        if vis.has_hud() {
                            crate::overlay::perf::presented_more(u64::from(generated));
                        }
                        presented_with_vis(result, vis);
                    }
                    None => {
                        crate::reflex::present_starting();
                        let result = p.swap_chain.Present(0, present_flags());
                        crate::reflex::present_ending();
                        if sl_active {
                            crate::dlssfg::streamline_after_present(vis);
                        }
                        if vis.has_hud_detailed() {
                            crate::dlssfg::sample_present_with_vis(result, called.elapsed(), vis);
                        }
                        presented_with_vis(result, vis);
                    }
                }
                if flown != 0 {
                    present_ahead(flown, air, called.elapsed());
                }
            }
            p.meter.frame(p.hwnd, frame, vis);
            #[cfg(feature = "diagnostics")]
            return Some(probe.is_some_and(|b| crate::capture::black(&b)));
            #[cfg(not(feature = "diagnostics"))]
            Some(false)
        }
    }

    fn presenter(
        &self,
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
    ) -> windows::core::Result<Presenter> {
        let hwnd = match title_window() {
            Some(hwnd) => hwnd,
            None => window(width, height)?,
        };
        self.log_video_memory("right before the swap chain is made");
        // SAFETY: plain object creation for our window.
        unsafe {
            let mut factory: IDXGIFactory2 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))?;
            // With Streamline, its proxy: the swap chain made through it is
            // Streamline's, which presents and paces DLSS-G's frames.
            let mut streamline = false;
            if let Some(proxy) = crate::streamline::upgrade_factory(&factory) {
                factory = proxy;
                streamline = true;
            }
            // Presents that the screen's refresh does not hold, where the
            // system has them ([`TEARING`]).
            let mut tearing = windows::core::BOOL(0);
            let asked = factory.cast::<IDXGIFactory5>().and_then(|f| {
                f.CheckFeatureSupport(
                    DXGI_FEATURE_PRESENT_ALLOW_TEARING,
                    std::ptr::from_mut(&mut tearing).cast(),
                    std::mem::size_of::<windows::core::BOOL>() as u32,
                )
            });
            TEARING.store(asked.is_ok() && tearing.as_bool(), Ordering::Relaxed);
            let wanted_buffers = swap_chain_buffers(crate::dlssfg::asked_generation());
            let make_desc = |count| DXGI_SWAP_CHAIN_DESC1 {
                Width: width,
                Height: height,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: count,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                Flags: swap_chain_flags().0 as u32,
                ..Default::default()
            };
            // The present's list first: nothing fallible is left between
            // XeSS's proxy being made and the presenter that retires it.
            let copy = self.new_list()?;
            copy.close();
            // XeSS frame generation's proxy, when it is the generator asked
            // for (`crate::xefg`): it then presents and paces the frames. Not
            // over Streamline's proxy (left out of such a run) or under AMD's
            // swap chain (`FSR_FG_PROXY=1`: XeSS is not offered beside it).
            let xess_desc = make_desc(wanted_buffers);
            let xess = (crate::dlssfg::xess_asked() && !streamline)
                .then(|| {
                    crate::xefg::Presentation::create(&factory, &self.device, &self.queues[crate::queues::GRAPHICS], hwnd, &xess_desc)
                })
                .flatten();
            crate::xefg::swap_chain_made(xess.is_some());
            if xess.is_none() {
                crate::dlssfg::present_latency_for_generation();
            }
            let (swap_chain, xefg, buffers) = match xess {
                Some((proxy, xefg, applied)) => (proxy, Some(xefg), applied),
                None => {
                    let (swap_chain, applied) = create_with_buffer_fallback(wanted_buffers, |count| {
                        let d = make_desc(count);
                        factory
                            .CreateSwapChainForHwnd(&self.queues[crate::queues::GRAPHICS], hwnd, &d, None, None)
                            .and_then(|sc| sc.cast::<IDXGISwapChain3>())
                    })?;
                    if applied != wanted_buffers {
                        tracing::warn!(
                            wanted = wanted_buffers,
                            applied,
                            "swap chain: triple-buffered creation refused; fell back to double buffering"
                        );
                    }
                    (swap_chain, None, applied)
                }
            };
            // AMD's frame generation swap chain over ours, when asked for
            // (`crate::fsrfg::wrap`): FSR frame generation then shows and
            // paces its frames itself. Not over Streamline's proxy: each of
            // the two presents and paces generated frames of its own, and
            // neither is made to sit under the other.
            let swap_chain = if xefg.is_some() {
                swap_chain
            } else if streamline {
                if crate::fsrfg::proxy_asked() {
                    tracing::warn!(
                        "FSR frame generation: AMD's swap chain was asked for (FSR_FG_PROXY=1), but the swap chain is \
                         Streamline's; the layer shows and paces FSR's frames itself"
                    );
                }
                swap_chain
            } else {
                crate::fsrfg::wrap(&swap_chain, &self.queues[crate::queues::GRAPHICS]).unwrap_or(swap_chain)
            };
            let hdr10 = crate::hdr::active() && crate::hdr::prepare(&swap_chain);
            // DXGI's own Alt+Enter puts the swap chain into its full-screen
            // state, where a flip-model swap chain presents nothing until
            // its buffers are made again for the screen; ours follow the
            // title's picture. The layer takes the key itself
            // ([`alt_enter`]). On the factory the swap chain names as its
            // parent, which is the one whose association counts.
            let associated = swap_chain
                .GetParent::<IDXGIFactory1>()
                .and_then(|parent| parent.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER));
            if let Err(e) = associated {
                tracing::warn!(error = %e, "window: DXGI still handles Alt+Enter (its full-screen state shows nothing)");
            }
            SHOWN_IN.store(hwnd.0 as usize, Ordering::Release);
            tracing::info!(
                width,
                height,
                format = format.0,
                buffers,
                tearing = TEARING.load(Ordering::Relaxed),
                hdr10,
                xess = xefg.is_some(),
                "swap chain: presenting to a window"
            );
            self.log_video_memory("right after the swap chain is made");
            // Publish output size and queue non-blocking off-Present GPU UI prep on
            // the coordinator pre-started in `Host::new` (zero allocations/spawns here).
            crate::overlay::perf::set_output_size(width, height);
            crate::overlay::set_output_state(format, width, height);
            let mut ui = crate::overlay::batch::UiOutput::with_coordinator(Arc::clone(&self.ui_prep_host));
            ui.spawn_prepare(format, width, height);
            Ok(Presenter {
                swap_chain,
                xefg,
                width,
                height,
                format,
                buffers,
                copy,
                ahead: Vec::new(),
                ui,
                hwnd,
                meter: Meter::new(),
            })
        }
    }
}

/// A visible top-level window of this process: the one the title made, if
/// it made one.
fn title_window() -> Option<HWND> {
    extern "system" fn visit(hwnd: HWND, found: LPARAM) -> windows::core::BOOL {
        let mut process = 0;
        // SAFETY: a window handle from the enumeration; `found` is ours.
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut process));
            if process == windows::Win32::System::Threading::GetCurrentProcessId()
                && IsWindowVisible(hwnd).as_bool()
            {
                *(found.0 as *mut Option<HWND>) = Some(hwnd);
                return false.into();
            }
        }
        true.into()
    }
    let mut found: Option<HWND> = None;
    // SAFETY: the callback only writes `found`, which outlives the call.
    let _ = unsafe { EnumWindows(Some(visit), LPARAM(&raw mut found as isize)) };
    found
}

/// The window the swap chain shows the picture in; 0 before there is one.
static SHOWN_IN: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// The DPI of the monitor the picture's window is on, and the height of the
/// window's client area in that monitor's pixels: for the size of what the
/// layer draws over the picture (`crate::overlay`). Asked as a thread that
/// knows each monitor's DPI, whatever the process declared of itself (one
/// that declared nothing is told 96 and a client area scaled to match).
pub(crate) fn shown_dpi() -> Option<(u32, u32)> {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONEAREST, MonitorFromWindow};
    use windows::Win32::UI::WindowsAndMessaging::GetClientRect;
    #[link(name = "user32")]
    unsafe extern "system" {
        fn SetThreadDpiAwarenessContext(context: isize) -> isize;
    }
    #[link(name = "shcore")]
    unsafe extern "system" {
        fn GetDpiForMonitor(monitor: *mut std::ffi::c_void, kind: u32, x: *mut u32, y: *mut u32) -> i32;
    }
    /// `DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2`.
    const PER_MONITOR: isize = -4;
    /// `MDT_EFFECTIVE_DPI`.
    const EFFECTIVE: u32 = 0;
    let hwnd = HWND(SHOWN_IN.load(Ordering::Acquire) as *mut _);
    if hwnd.0.is_null() {
        return None;
    }
    // SAFETY: plain queries of a window of this process; the thread's
    // context is put back as it was.
    unsafe {
        let was = SetThreadDpiAwarenessContext(PER_MONITOR);
        let (mut x, mut y) = (0u32, 0u32);
        let asked = GetDpiForMonitor(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST).0, EFFECTIVE, &mut x, &mut y);
        let mut client = RECT::default();
        let sized = GetClientRect(hwnd, &mut client);
        if was != 0 {
            SetThreadDpiAwarenessContext(was);
        }
        (asked >= 0 && y > 0 && sized.is_ok() && client.bottom > client.top).then(|| (y, (client.bottom - client.top) as u32))
    }
}

/// The result of a swap chain's Present: one other than plain success is
/// said once for each result, since a swap chain that shows nothing says
/// why only there.
/// Set once process exit has started so no new `Host::present` can enter or
/// recreate a swap chain while GPU/Streamline teardown runs.
static EXITING_PRESENT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Serializes and makes [`shutdown_for_exit`] idempotent across concurrent
/// exit paths (`kernel::exit`, `lifecycle::end`, `detach_all`, `run` drop).
static SHUTDOWN_DONE: Mutex<bool> = Mutex::new(false);

const fn present_allowed_given(exiting: bool) -> bool {
    !exiting
}

const fn should_teardown_after_drain(status: crate::streamline::DrainStatus) -> bool {
    matches!(status, crate::streamline::DrainStatus::Idle)
}

impl Host {
    /// Bounded version of [`Host::settle`] for pre-exit shutdown: waits up to
    /// `timeout_ms` for every in-flight [`late`] submission to land while
    /// holding `self.submitted`, checking [`device_removed`] on each slice so
    /// shutdown never blocks indefinitely.
    fn settle_for_exit_bounded_locked(&self, timeout_ms: u32) -> crate::streamline::DrainStatus {
        use crate::streamline::DrainStatus;
        if device_removed() {
            return DrainStatus::Removed;
        }
        if !late() {
            return DrainStatus::Idle;
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(u64::from(timeout_ms));
        let mut line = line();
        while !(line.line.is_empty() && !line.settling) {
            if device_removed() {
                return DrainStatus::Removed;
            }
            let Some(rem) = deadline.checked_duration_since(std::time::Instant::now()) else {
                tracing::warn!(
                    pending = line.line.len(),
                    settling = line.settling,
                    "shutdown: bounded flight settle timed out"
                );
                return DrainStatus::TimedOut;
            };
            if rem.is_zero() {
                tracing::warn!(
                    pending = line.line.len(),
                    settling = line.settling,
                    "shutdown: bounded flight settle timed out"
                );
                return DrainStatus::TimedOut;
            }
            // Cap each wait slice so device removal set on another thread is
            // observed promptly even if no further flights land.
            let slice = rem.min(std::time::Duration::from_millis(50));
            let (guard, _) = LINE_LANDED.wait_timeout(line, slice).unwrap_or_else(|e| e.into_inner());
            line = guard;
        }
        if device_removed() { DrainStatus::Removed } else { DrainStatus::Idle }
    }

    /// Signals and waits (bounded by `timeout_ms` per queue) on `GRAPHICS`,
    /// `COMPUTE`, and `copy_queue` using a temporary fence while holding
    /// `self.submitted`, confirming live completion before teardown.
    fn drain_all_queues_bounded_locked(&self, timeout_ms: u32) -> crate::streamline::DrainStatus {
        use crate::streamline::DrainStatus;
        use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
        if device_removed() {
            return DrainStatus::Removed;
        }
        // SAFETY: live D3D12 device; fence is forgotten if a signal remains in flight.
        let fence: ID3D12Fence = match unsafe { self.device.CreateFence(0, D3D12_FENCE_FLAG_NONE) } {
            Ok(f) => f,
            Err(e) => {
                tracing::warn!(error = %e, "shutdown: could not create queue drain fence");
                return if device_removed() { DrainStatus::Removed } else { DrainStatus::TimedOut };
            }
        };
        // SAFETY: Win32 auto-reset event closed before return.
        let event = match unsafe { CreateEventW(None, false, false, None) } {
            Ok(e) => e,
            Err(e) => {
                tracing::warn!(error = %e, "shutdown: could not create queue drain event");
                return if device_removed() { DrainStatus::Removed } else { DrainStatus::TimedOut };
            }
        };
        let queues = [
            ("graphics", &self.queues[crate::queues::GRAPHICS]),
            ("compute", &self.queues[crate::queues::COMPUTE]),
            ("copy", &self.copy_queue),
        ];
        let mut status = DrainStatus::Idle;
        for (idx, (name, queue)) in queues.into_iter().enumerate() {
            let target = (idx as u64) + 1;
            // SAFETY: live queue and fence, serialized under `self.submitted`.
            if let Err(e) = unsafe { queue.Signal(&fence, target) } {
                tracing::warn!(queue = name, error = %e, "shutdown: queue signal failed");
                let after = unsafe { fence.GetCompletedValue() };
                status = if after == u64::MAX || device_removed() { DrainStatus::Removed } else { DrainStatus::TimedOut };
                break;
            }
            // SAFETY: live fence.
            let completed = unsafe { fence.GetCompletedValue() };
            if completed == u64::MAX || device_removed() {
                tracing::warn!(queue = name, "shutdown: device removed during queue drain");
                status = DrainStatus::Removed;
                break;
            }
            if completed < target {
                // SAFETY: live fence and event handle.
                if let Err(e) = unsafe { fence.SetEventOnCompletion(target, event) } {
                    tracing::warn!(queue = name, error = %e, "shutdown: SetEventOnCompletion failed");
                    let after = unsafe { fence.GetCompletedValue() };
                    status = if after == u64::MAX || device_removed() { DrainStatus::Removed } else { DrainStatus::TimedOut };
                    break;
                }
                // SAFETY: live event handle.
                let waited = unsafe { WaitForSingleObject(event, timeout_ms) };
                // SAFETY: live fence; recheck after event wake for removal or incomplete signal.
                let after = unsafe { fence.GetCompletedValue() };
                if after == u64::MAX || device_removed() {
                    tracing::warn!(queue = name, "shutdown: device removed while waiting for queue drain");
                    status = DrainStatus::Removed;
                    break;
                }
                if waited != WAIT_OBJECT_0 || after < target {
                    tracing::warn!(queue = name, waited = waited.0, completed = after, target, "shutdown: queue drain did not complete");
                    status = DrainStatus::TimedOut;
                    break;
                }
            }
        }
        // SAFETY: closing our event handle.
        let _ = unsafe { CloseHandle(event) };
        if status == DrainStatus::Idle && device_removed() {
            status = DrainStatus::Removed;
        }
        if status != DrainStatus::Idle {
            // Keep the temporary fence alive until process exit if a signal
            // may still be pending on a queue.
            std::mem::forget(fence);
        }
        status
    }
}

fn try_lock_bounded<T>(mutex: &Mutex<T>, timeout_ms: u32) -> Option<std::sync::MutexGuard<'_, T>> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(u64::from(timeout_ms));
    loop {
        match mutex.try_lock() {
            Ok(guard) => return Some(guard),
            Err(std::sync::TryLockError::Poisoned(e)) => return Some(e.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => {
                if std::time::Instant::now() >= deadline {
                    return None;
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        }
    }
}

/// Ordered pre-exit GPU idle drain and Streamline/swap-chain teardown.
///
/// Runs while worker threads are still alive (before `larp_loader`'s
/// `end_other_threads()` or `TerminateProcess`) so DLSS-G's optical-flow and
/// frame-generation work finishes cleanly, the proxied `IDXGISwapChain3` is
/// dropped before `slShutdown()`, and `DLL_PROCESS_DETACH` sees an idle,
/// already-shut-down Streamline runtime instead of crashing in
/// `nvngx_dlssg.dll` or triggering GPU `Xid 13` MMU faults.
///
/// If GPU idle cannot be confirmed (timeout, fence error, busy lock, or device
/// removal), all GPU-owned presenter, pin, and Streamline resources are
/// retained until process termination rather than freed while potentially in
/// flight.
pub fn shutdown_for_exit() {
    EXITING_PRESENT.store(true, Ordering::Release);
    let mut done = SHUTDOWN_DONE.lock().unwrap_or_else(|e| e.into_inner());
    if *done {
        return;
    }
    *done = true;
    let Some(host) = host_if_initialized() else {
        return;
    };
    // Canonical lock order: acquire `presenter` first (bounded so a stuck
    // Present cannot hang exit) so any in-progress `Present()` completes and
    // no new present can enter.
    let Some(mut presenter) = try_lock_bounded(&host.presenter, 2000) else {
        tracing::warn!(
            "shutdown: presenter lock still held after timeout; retaining GPU/Streamline state until process exit"
        );
        crate::streamline::mark_shut_down();
        return;
    };
    // Sample device removal AFTER acquiring `presenter` so a TDR during the
    // final `Present()` is observed before issuing any vendor call.
    if device_removed() {
        tracing::warn!("shutdown: host device removed; skipping GPU drain and vendor teardown");
        crate::streamline::mark_shut_down();
        return;
    }
    // Close the external Streamline call gate (`reflex_sleep`, `marker`, etc.)
    // and wait boundedly for any in-flight caller on another thread to return.
    let Some(sl) = crate::streamline::begin_shutdown(2000) else {
        tracing::warn!(
            "shutdown: external Streamline call still in flight after timeout; retaining GPU/Streamline state until process exit"
        );
        return;
    };
    if device_removed() {
        tracing::warn!("shutdown: host device removed while gating Streamline; skipping vendor teardown");
        return;
    }
    // Quiesce the background FSR/ANR pacer BEFORE vendor calls or queue drains
    // so it cannot submit graphics work or call a proxied `Present()` mid-drain.
    let had_sl_dlssg = match crate::dlssfg::shutdown_for_exit(&sl, 2000) {
        crate::dlssfg::QuiesceStatus::Quiesced { had_sl_dlssg } => had_sl_dlssg,
        crate::dlssfg::QuiesceStatus::Busy => {
            tracing::warn!(
                "shutdown: background frame-generation pacer did not quiesce; retaining presenter and Streamline state until process exit"
            );
            return;
        }
    };
    // 1. Wait boundedly for Streamline DLSS-G's async inputs-processing fence.
    let mut status = if sl.is_loaded() {
        sl.wait_dlssg_inputs_fence(2000, had_sl_dlssg)
    } else {
        crate::streamline::DrainStatus::Idle
    };
    if !should_teardown_after_drain(status) {
        tracing::warn!(
            ?status,
            "shutdown: DLSS-G inputs fence did not confirm live idle; retaining presenter, pins, and Streamline state until process exit"
        );
        return;
    }
    // 2. Acquire `host.submitted` boundedly and hold it across bounded flight
    //    settle, queue drain, resource release, swap-chain drop, and
    //    `slShutdown()` so no title thread can queue new GPU work during
    //    teardown (and an existing submitter stuck in `relay_wait` cannot hang
    //    process exit).
    let Some(_submitted) = try_lock_bounded(&host.submitted, 2000) else {
        tracing::warn!(
            "shutdown: submission lock still held after timeout; retaining presenter, pins, and Streamline state until process exit"
        );
        return;
    };
    status = host.settle_for_exit_bounded_locked(2000);
    if status == crate::streamline::DrainStatus::Idle {
        status = host.drain_all_queues_bounded_locked(2000);
    }
    if status == crate::streamline::DrainStatus::Idle && device_removed() {
        status = crate::streamline::DrainStatus::Removed;
    }
    if !should_teardown_after_drain(status) {
        tracing::warn!(
            ?status,
            "shutdown: GPU idle could not be confirmed; retaining presenter, pins, and Streamline state until process exit"
        );
        return;
    }
    if !crate::dlssfg::drain_after_idle() {
        tracing::warn!(
            "shutdown: frame-generation pacer did not confirm live idle; retaining presenter and Streamline state until process exit"
        );
        return;
    }
    if device_removed() {
        tracing::warn!(
            "shutdown: host device removed before vendor/presenter teardown; retaining presenter until process exit"
        );
        return;
    }
    if sl.is_loaded() {
        sl.free_dlssg_resources();
        if device_removed() {
            tracing::warn!(
                "shutdown: host device removed during slFreeResources; retaining presenter and skipping slShutdown"
            );
            return;
        }
    }
    // Drop `Presenter` (holding Streamline's proxied `IDXGISwapChain3`, or
    // XeSS FG's proxy swap chain) BEFORE `slShutdown()`.
    if let Some(mut p) = presenter.take() {
        if let Some(mut xefg) = p.xefg.take() {
            let mut sc = Some(p.swap_chain);
            if xefg
                .shutdown(|| {
                    drop(sc.take());
                })
                .is_none()
            {
                tracing::warn!(
                    "shutdown: XeSS FG shutdown did not complete; retaining presenter resources until process exit"
                );
                std::mem::forget((xefg, sc, p.copy, p.ahead, p.ui));
            } else {
                drop(sc);
            }
        }
    }
    if sl.is_loaded() {
        if device_removed() {
            tracing::warn!("shutdown: host device removed before slShutdown; skipping slShutdown");
        } else {
            sl.finish_shutdown();
        }
    }
}

pub(crate) fn presented_with_vis(result: windows::core::HRESULT, vis: crate::overlay::Visible) {
    if result.0 == 0 {
        if vis.has_hud() {
            crate::overlay::perf::presented();
        }
        return;
    }
    static SAID: Mutex<Vec<i32>> = Mutex::new(Vec::new());
    let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
    if !said.contains(&result.0) {
        said.push(result.0);
        tracing::warn!(
            result = format_args!("{:#010x}", result.0 as u32),
            message = %result.message(),
            "swap chain: Present did not plainly succeed (said once per result)"
        );
    }
}

/// What a list notes as its last use of a texture for every use that
/// reads it ([`use_class`]): by shaders through a view (both shader read
/// states), by a depth view that writes no plane (the depth read state),
/// as a copy's or resolve's source. One for every read: a depth texture
/// one draw tests and another's shaders read is used the same way by
/// both.
pub(crate) const TEXTURE_READ: u32 = 0x20 | 0x40 | 0x80;

/// A use that needs legacy state `state` as a list notes it
/// (`HostList::uses`): the state for one that writes the texture,
/// [`TEXTURE_READ`] for one that reads it.
pub(crate) fn use_class(state: u32) -> u32 {
    if state & WRITE_STATES != 0 { state } else { TEXTURE_READ }
}

/// `state` without the bits a host texture's flags `flags` forbid: the
/// console lets the title name states its own resources allow (unordered
/// access on a depth target, whose host copy cannot have both).
pub(crate) fn legal_for(flags: u32, state: u32) -> u32 {
    // (flag, set or clear forbids, state bits): render target, unordered
    // access, depth, denied shader resource.
    const FORBIDDEN: [(u32, bool, u32); 4] = [
        (0x1, false, 0x4),
        (0x4, false, 0x8),
        (0x2, false, 0x10 | 0x20),
        (0x8, true, 0x40 | 0x80),
    ];
    FORBIDDEN
        .iter()
        .filter(|&&(flag, deny, _)| (flags & flag != 0) == deny)
        .fold(state, |s, &(_, _, bits)| s & !bits)
}

impl Host {
    /// The card's memory as the system accounts it to this process, in
    /// bytes: the budget and the use of the card's own memory, then of the
    /// PC's memory shared with the card (where the system moves what does
    /// not fit on the card).
    pub(crate) fn video_memory(&self) -> Option<[u64; 4]> {
        let adapter = self.adapter.as_ref()?;
        let mut own = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        let mut shared = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        // SAFETY: plain queries that fill our structures.
        unsafe {
            adapter
                .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut own)
                .ok()?;
            let _ = adapter.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL, &mut shared);
        }
        // The card's budget moved by 256 MB or more since the last look:
        // said at once, with what was in use at the last look, so the log
        // has the moment. (It fell from 11,242 MB to some 10,300 MB with
        // the first world frame in seven runs, and the memory line,
        // seconds later, was the first to show it. We reserve nothing
        // and make the swap chain once, at the start.)
        static LAST: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];
        let now = [own.Budget, own.CurrentUsage, shared.CurrentUsage];
        let last = [0, 1, 2].map(|i| LAST[i].swap(now[i], Ordering::Relaxed));
        if last[0] != 0 && last[0].abs_diff(own.Budget) >= (256u64 << 20) {
            tracing::debug!(
                "card memory: the system changed its budget from {} MB to {} MB (frame {}); at the last look {} MB of \
                 the card's and {} MB of the PC's shared memory were in use",
                last[0] >> 20,
                own.Budget >> 20,
                crate::frame::current(),
                last[1] >> 20,
                last[2] >> 20
            );
            self.log_video_memory("right after that change");
        }
        Some([own.Budget, own.CurrentUsage, shared.Budget, shared.CurrentUsage])
    }

    /// Both of the system's memory groups for this process, in bytes: for
    /// the card's own memory and then for the PC's memory shared with the
    /// card, the budget, the use, what could still be reserved and what
    /// is reserved (the layer reserves none).
    pub(crate) fn video_memory_groups(&self) -> Option<[[u64; 4]; 2]> {
        let adapter = self.adapter.as_ref()?;
        let mut own = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        let mut shared = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        // SAFETY: plain queries that fill our structures.
        unsafe {
            adapter
                .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut own)
                .ok()?;
            let _ = adapter.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL, &mut shared);
        }
        let all = |m: &DXGI_QUERY_VIDEO_MEMORY_INFO| {
            [m.Budget, m.CurrentUsage, m.AvailableForReservation, m.CurrentReservation]
        };
        Some([all(&own), all(&shared)])
    }

    /// Logs [`Self::video_memory_groups`], with `when` it is said.
    pub(crate) fn log_video_memory(&self, when: &str) {
        let Some([own, shared]) = self.video_memory_groups() else {
            return;
        };
        tracing::debug!(
            "video memory as the system counts it, {}: the card's own: budget {} MB, in use {} MB, {} MB could still be \
             reserved, {} MB reserved; the PC's shared with the card: budget {} MB, in use {} MB, {} MB could still be \
             reserved, {} MB reserved",
            when,
            own[0] >> 20,
            own[1] >> 20,
            own[2] >> 20,
            own[3] >> 20,
            shared[0] >> 20,
            shared[1] >> 20,
            shared[2] >> 20,
            shared[3] >> 20
        );
    }

    /// A buffer in system memory that the CPU maps (write-back, so reading
    /// it is fast too) and shaders read and write: for host copies of title
    /// memory that shaders write, which upload memory cannot be. Starts in
    /// the common state (buffers move out of it implicitly).
    /// [`Host::shared_buffer`] for a taker that writes every byte it later
    /// reads: a piece of a heap of ours (`crate::heaps`), not zeroed; a
    /// committed one where none can be placed.
    #[track_caller]
    pub(crate) fn shared_scratch(&self, pool: Pool, size: u64) -> Option<(ID3D12Resource, *mut u8)> {
        if let Some(buffer) = crate::heaps::buffer(
            &self.device,
            crate::heaps::Kind::Shared,
            pool,
            size,
            D3D12_RESOURCE_STATE_COMMON,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        ) {
            let mut data = std::ptr::null_mut();
            // SAFETY: a live buffer in memory the CPU maps, mapped whole.
            if unsafe { buffer.Map(0, None, Some(&mut data)) }.is_ok() {
                return Some((buffer, data.cast()));
            }
        }
        self.shared_buffer(pool, size)
    }

    /// A buffer in system memory the CPU maps and shaders read and write,
    /// counted in `pool` (`crate::hostmem`); committed, so zeroed.
    #[track_caller]
    pub(crate) fn shared_buffer(&self, pool: Pool, size: u64) -> Option<(ID3D12Resource, *mut u8)> {
        crate::made::at("shared buffer", size);
        MADE[2].fetch_add(1, Ordering::Relaxed);
        MADE[3].fetch_add(size, Ordering::Relaxed);
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_CUSTOM,
            CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
            MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: size.max(1),
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            ..Default::default()
        };
        let mut buffer: Option<ID3D12Resource> = None;
        let mut data = std::ptr::null_mut();
        // SAFETY: plain creation and mapping of a CPU-visible buffer.
        let made = unsafe {
            self.device
                .CreateCommittedResource(
                    &heap,
                    D3D12_HEAP_FLAG_NONE,
                    &desc,
                    D3D12_RESOURCE_STATE_COMMON,
                    None,
                    &mut buffer,
                )
                .and_then(|()| {
                    let b = buffer.as_ref().ok_or_else(windows::core::Error::empty)?;
                    b.Map(0, None, Some(&mut data))
                })
        };
        match made {
            Ok(()) => Some((
                buffer.inspect(|b| {
                    crate::hostmem::committed(pool, &heap, b);
                    note_buffer("shared", b, size);
                })?,
                data.cast(),
            )),
            Err(e) => {
                tracing::warn!(error = %e, size, "host buffers: no shared buffer");
                None
            }
        }
    }

    /// Whether the host supports CPU-mapped buffers in the card's memory
    /// (`GPUUploadHeapSupported`; a large BAR).
    pub(crate) fn card_mapped_supported(&self) -> bool {
        static SUPPORTED: OnceLock<bool> = OnceLock::new();
        *SUPPORTED.get_or_init(|| {
            let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS16::default();
            // SAFETY: a plain query into a struct of its size.
            let asked = unsafe {
                self.device.CheckFeatureSupport(
                    D3D12_FEATURE_D3D12_OPTIONS16,
                    (&raw mut options).cast(),
                    size_of_val(&options) as u32,
                )
            };
            asked.is_ok() && options.GPUUploadHeapSupported.as_bool()
        })
    }

    /// A buffer in the card's memory that the CPU maps (write-combined, over
    /// the bus: the CPU should write it and not read it) and shaders read,
    /// if the host has such heaps (`GPUUploadHeapSupported`; a large BAR).
    /// Starts in the common state. Counted in `pool` (`crate::hostmem`).
    pub(crate) fn card_mapped_buffer(&self, pool: Pool, size: u64) -> Option<(ID3D12Resource, *mut u8)> {
        self.card_mapped_buffer_as(pool, size, false)
    }

    /// [`Host::card_mapped_buffer`], with `uav` one shaders may also write
    /// (unordered access).
    pub(crate) fn card_mapped_buffer_as(
        &self,
        pool: Pool,
        size: u64,
        uav: bool,
    ) -> Option<(ID3D12Resource, *mut u8)> {
        if !self.card_mapped_supported() {
            return None;
        }
        let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_GPU_UPLOAD, ..Default::default() };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: size.max(1),
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: if uav { D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS } else { D3D12_RESOURCE_FLAG_NONE },
            ..Default::default()
        };
        let mut buffer: Option<ID3D12Resource> = None;
        let mut data = std::ptr::null_mut();
        // SAFETY: plain creation and mapping of a CPU-visible buffer.
        let made = unsafe {
            self.device
                .CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_COMMON, None, &mut buffer)
                .and_then(|()| {
                    let b = buffer.as_ref().ok_or_else(windows::core::Error::empty)?;
                    b.Map(0, None, Some(&mut data))
                })
        };
        match made {
            Ok(()) => Some((
                buffer.inspect(|b| {
                    crate::hostmem::committed(pool, &heap, b);
                    note_buffer("mapped in the card's memory", b, size);
                })?,
                data.cast(),
            )),
            Err(e) => {
                tracing::warn!(error = %e, size, "host buffers: no buffer in the card's memory that the CPU maps");
                None
            }
        }
    }

    /// A device-local buffer shaders may write (unordered access) and indirect
    /// execution may read, starting in the common state, counted in `pool`
    /// (`crate::hostmem`).
    #[track_caller]
    pub(crate) fn uav_buffer(&self, pool: Pool, size: u64) -> Option<ID3D12Resource> {
        crate::made::at("card buffer", size);
        MADE[4].fetch_add(1, Ordering::Relaxed);
        MADE[5].fetch_add(size, Ordering::Relaxed);
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: size.max(1),
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            ..Default::default()
        };
        let mut buffer: Option<ID3D12Resource> = None;
        // SAFETY: plain creation of a device-local buffer.
        let made = unsafe {
            self.device.CreateCommittedResource(
                &heap,
                D3D12_HEAP_FLAG_NONE,
                &desc,
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut buffer,
            )
        };
        match made {
            Ok(()) => buffer.inspect(|b| {
                crate::hostmem::committed(pool, &heap, b);
                note_buffer("unordered access", b, size);
            }),
            Err(e) => {
                tracing::warn!(error = %e, size, "host buffers: no unordered-access buffer");
                None
            }
        }
    }

    /// Title memory synchronized with enhanced barriers. Creating the buffer
    /// with an initial layout keeps copies and shader accesses in the same
    /// barrier model, including when a copy destination becomes a source in
    /// one ExecuteCommandLists scope.
    pub(crate) fn owned_title_buffer(
        &self,
        size: u64,
        placement: Option<(&ID3D12Heap, u64)>,
    ) -> Option<ID3D12Resource> {
        let device = self.device.cast::<ID3D12Device10>().ok()?;
        let desc = D3D12_RESOURCE_DESC1 {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: size.max(1),
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            ..Default::default()
        };
        let mut buffer: Option<ID3D12Resource> = None;
        // SAFETY: a plain buffer, with a live heap for a placed allocation.
        let made = unsafe {
            if let Some((heap, offset)) = placement {
                device.CreatePlacedResource2(heap, offset, &desc, D3D12_BARRIER_LAYOUT_UNDEFINED, None, None, &mut buffer)
            } else {
                crate::made::at("card buffer", size);
                MADE[4].fetch_add(1, Ordering::Relaxed);
                MADE[5].fetch_add(size, Ordering::Relaxed);
                let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
                device.CreateCommittedResource3(
                    &heap,
                    D3D12_HEAP_FLAG_NONE,
                    &desc,
                    D3D12_BARRIER_LAYOUT_UNDEFINED,
                    None,
                    None,
                    None,
                    &mut buffer,
                ).map(|()| {
                    if let Some(buffer) = &buffer {
                        crate::hostmem::committed(Pool::Copies, &heap, buffer);
                        note_buffer("unordered access", buffer, size);
                    }
                })
            }
        };
        match made {
            Ok(()) => buffer,
            Err(error) => {
                tracing::warn!(%error, size, placed = placement.is_some(), "host buffers: no GPU-owned title buffer");
                None
            }
        }
    }

    /// A buffer as [`Host::uav_buffer`]'s of `size` bytes (a multiple of
    /// 64 KiB) placed at byte `lead` (a multiple of 64 KiB) of a heap of its
    /// own in the card's memory, `lead + size` bytes, running to its end,
    /// with the heap: the buffer's bytes are the heap's, so a further buffer
    /// placed in the heap shows the same bytes from another first byte
    /// ([`Host::uav_buffer_from`]), also one from below the buffer's.
    /// Zeroed, as a committed buffer is: the heap is new and made zeroed.
    /// The heap is counted in `pool` (`crate::hostmem`).
    #[track_caller]
    pub(crate) fn uav_buffer_in_heap(&self, pool: Pool, size: u64, lead: u64) -> Option<(ID3D12Resource, ID3D12Heap)> {
        crate::made::at("card buffer", size);
        MADE[4].fetch_add(1, Ordering::Relaxed);
        MADE[5].fetch_add(size, Ordering::Relaxed);
        let desc = D3D12_HEAP_DESC {
            SizeInBytes: lead.saturating_add(size).max(1),
            Properties: D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_DEFAULT,
                ..Default::default()
            },
            Alignment: 0,
            Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS,
        };
        let mut heap: Option<ID3D12Heap> = None;
        // SAFETY: plain creation.
        let made = unsafe { self.device.CreateHeap(&desc, &mut heap) };
        let heap = match made.ok().and(heap) {
            Some(heap) => heap,
            None => {
                tracing::warn!(size, "host buffers: no heap in the card's memory for an unordered-access buffer");
                return None;
            }
        };
        crate::hostmem::heap(pool, &heap);
        let buffer = self.uav_buffer_from(&heap, lead, size)?;
        note_buffer("unordered access, over a heap of its own", &buffer, size);
        Some((buffer, heap))
    }

    /// A buffer as [`Host::uav_buffer`]'s of `size` bytes placed at byte
    /// `from` (a multiple of 64 KiB) of `heap`, a heap of
    /// [`Host::uav_buffer_in_heap`]'s: it takes no memory of its own and
    /// shows the heap's bytes from `from` on.
    pub(crate) fn uav_buffer_from(&self, heap: &ID3D12Heap, from: u64, size: u64) -> Option<ID3D12Resource> {
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: size.max(1),
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            ..Default::default()
        };
        let mut buffer: Option<ID3D12Resource> = None;
        // SAFETY: plain creation in a live heap.
        let made =
            unsafe { self.device.CreatePlacedResource(heap, from, &desc, D3D12_RESOURCE_STATE_COMMON, None, &mut buffer) };
        match made {
            Ok(()) => buffer,
            Err(e) => {
                tracing::warn!(error = %e, from, size, "host buffers: no unordered-access buffer placed in its heap");
                None
            }
        }
    }
}

/// For adapters without device-removed data (the software one): the last
/// commands each list of the failed submission noted (with
/// `LARP_D3D12_DRED`).
fn last_notes(runs: &[DredRun]) -> String {
    let mut text = String::new();
    for (i, r) in runs.iter().enumerate() {
        let notes = r.notes.lock().unwrap_or_else(|e| e.into_inner());
        for (n, _) in notes.iter().rev().take(6).rev() {
            text.push_str(&format!("; list {i} of {}, of its {}: {n}", runs.len(), notes.len()));
        }
    }
    text
}

/// Where the faulting address `va` lies against a range `(start, bytes)` a
/// command reads.
fn fault_in(va: u64, (start, bytes): (u64, u64)) -> String {
    let end = start + bytes;
    if va < start {
        format!(" (fault {:#x} below its source)", start - va)
    } else if va < end {
        format!(" (fault at source +{:#x})", va - start)
    } else {
        format!(" (fault {:#x} past its source's end)", va - end)
    }
}

/// The commands that may have been running where a list stopped at
/// command `done`: those between the barriers around it (work between
/// barriers overlaps on the GPU; either legacy `ResourceBarrier` or enhanced
/// `Barrier`, as host lists record enhanced barriers), by kind, and what the
/// markers just before them say (`HostList::note_op`, `HostList::note_program`:
/// with device-removed data on).
fn in_flight(history: &[D3D12_AUTO_BREADCRUMB_OP], markers: &[(u32, String)], done: usize) -> String {
    let barrier = |op: &D3D12_AUTO_BREADCRUMB_OP| {
        *op == D3D12_AUTO_BREADCRUMB_OP_RESOURCEBARRIER || *op == D3D12_AUTO_BREADCRUMB_OP_BARRIER
    };
    let from = history[..done].iter().rposition(barrier).map_or(0, |b| b + 1);
    let to = history[done..]
        .iter()
        .position(barrier)
        .map_or(history.len(), |b| (done + b).max(done + 1));
    let mut text = format!(", commands {from}..{to} between its barriers:");
    let mut shown = 0;
    // From just before the command the GPU had not finished: the first
    // twelve after the barrier named draws long done when a list of 79
    // mesh draws stopped at its 45th.
    for i in from.max(done.saturating_sub(4))..to {
        let op = history[i];
        if op == D3D12_AUTO_BREADCRUMB_OP_SETMARKER || shown == 12 {
            continue;
        }
        shown += 1;
        let marker = i
            .checked_sub(1)
            .filter(|&m| history[m] == D3D12_AUTO_BREADCRUMB_OP_SETMARKER)
            .and_then(|m| markers.iter().find(|(at, _)| *at as usize == m))
            .map_or("no marker", |(_, s)| s.as_str());
        text.push_str(&format!("; command {i} (op {}): {marker}", op.0));
    }
    text
}

pub(crate) fn transition(
    resource: &ID3D12Resource,
    before: D3D12_RESOURCE_STATES,
    after: D3D12_RESOURCE_STATES,
) -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                // SAFETY: a borrowed pointer; the barrier never releases it.
                pResource: unsafe { std::mem::transmute_copy(resource) },
                Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                StateBefore: before,
                StateAfter: after,
            }),
        },
    }
}

/// A window of the given client size, owned by its own message thread.
fn window(width: u32, height: u32) -> windows::core::Result<HWND> {
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("larp-window".into())
        .spawn(move || {
            let made = make_window(width, height);
            let ok = made.is_ok();
            let _ = sender.send(made.map(|h| h.0 as usize));
            if ok {
                pump();
            }
        })
        .map_err(|_| windows::core::Error::empty())?;
    let hwnd = receiver
        .recv()
        .map_err(|_| windows::core::Error::empty())??;
    Ok(HWND(hwnd as *mut _))
}

extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if alt_enter(hwnd.0, message, wparam.0, lparam.0) {
        return LRESULT(0);
    }
    // SAFETY: the default handling for our window.
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

/// For the procedure of a window (the title's, through `larp-hle`, or
/// ours), before anything else sees `message`: true if it is Alt+Enter in
/// the window the picture is shown in, which then goes no further. The key
/// switches that window between how it was and a borderless window over
/// its monitor ([`switch_borderless`]). The swap chain is not touched: its
/// buffers keep the title's size and stretch to the window, as they do to
/// a window of any size, so neither the copy into them nor frame
/// generation (made for the picture's size) is told anything.
pub fn alt_enter(hwnd: *mut std::ffi::c_void, message: u32, wparam: usize, lparam: isize) -> bool {
    // Alt held: bit 29 of the key's flags.
    const ALT: isize = 1 << 29;
    // The key was already down: a repeat.
    const REPEAT: isize = 1 << 30;
    const VK_RETURN: usize = 0x0D;
    let enter = match message {
        WM_SYSKEYDOWN => wparam == VK_RETURN,
        // The character the key makes, which the default procedure would
        // turn into the window menu's key.
        WM_SYSCHAR => wparam == usize::from(b'\r'),
        _ => false,
    };
    if !enter || lparam & ALT == 0 || hwnd as usize != SHOWN_IN.load(Ordering::Acquire) {
        return false;
    }
    if message == WM_SYSKEYDOWN && lparam & REPEAT == 0 {
        switch_borderless(HWND(hwnd));
    }
    true
}

/// How a window was before [`switch_borderless`] made it cover its monitor.
struct Windowed {
    hwnd: usize,
    style: isize,
    ex_style: isize,
    placement: WINDOWPLACEMENT,
}

// SAFETY: a window's handle as a number and plain values.
unsafe impl Send for Windowed {}

static WINDOWED: Mutex<Option<Windowed>> = Mutex::new(None);

/// Borderless window style: strips the overlapped frame, and under Wine/Proton
/// also sets `WS_POPUP` so Wayland/KWin/Hyprland compositors treat it as a true
/// borderless fullscreen surface without altering native Windows DWM
/// Direct/Composed Flip style bits.
fn borderless_style(style: isize, wine: bool) -> isize {
    let frame = WS_OVERLAPPEDWINDOW.0 as isize;
    let stripped = style & !frame;
    if wine {
        stripped | (WS_POPUP.0 as isize)
    } else {
        stripped
    }
}

/// Restored windowed style: takes the saved style but preserves the window's
/// live `WS_VISIBLE` state so exiting borderless never hides a visible window.
fn restored_style(saved: isize, current: isize) -> isize {
    let visible = WS_VISIBLE.0 as isize;
    (saved & !visible) | (current & visible)
}

/// Makes `hwnd` a borderless window over the monitor it is on, or, if it
/// is one, puts back its frame, place and size. On the window's thread.
fn switch_borderless(hwnd: HWND) {
    use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow};
    // Not held while the window is moved: that sends it messages.
    let was = WINDOWED.lock().unwrap_or_else(|e| e.into_inner()).take();
    // SAFETY: our caller's window, on its own thread; plain calls on it.
    unsafe {
        if let Some(was) = was.filter(|w| w.hwnd == hwnd.0 as usize) {
            let current = GetWindowLongPtrW(hwnd, GWL_STYLE);
            SetWindowLongPtrW(hwnd, GWL_STYLE, restored_style(was.style, current));
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, was.ex_style);
            let _ = SetWindowPlacement(hwnd, &was.placement);
            // The frame put back is drawn.
            let _ = SetWindowPos(
                hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_FRAMECHANGED,
            );
            tracing::debug!("Alt+Enter: the window is back as it was");
            return;
        }
        let mut placement = WINDOWPLACEMENT { length: size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
        let mut monitor = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        if GetWindowPlacement(hwnd, &mut placement).is_err()
            || !GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut monitor).as_bool()
        {
            tracing::warn!("Alt+Enter: the window's place or its monitor is not known; the window stays as it is");
            return;
        }
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE);
        let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let edges = (WS_EX_DLGMODALFRAME | WS_EX_WINDOWEDGE | WS_EX_CLIENTEDGE | WS_EX_STATICEDGE).0 as isize;
        SetWindowLongPtrW(hwnd, GWL_STYLE, borderless_style(style, on_wine()));
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex_style & !edges);
        let m = monitor.rcMonitor;
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOP),
            m.left,
            m.top,
            m.right - m.left,
            m.bottom - m.top,
            SWP_NOOWNERZORDER | SWP_FRAMECHANGED,
        );
        *WINDOWED.lock().unwrap_or_else(|e| e.into_inner()) =
            Some(Windowed { hwnd: hwnd.0 as usize, style, ex_style, placement });
        tracing::debug!(
            left = m.left,
            top = m.top,
            width = m.right - m.left,
            height = m.bottom - m.top,
            "Alt+Enter: the window covers its monitor, without a frame"
        );
    }
}

fn make_window(width: u32, height: u32) -> windows::core::Result<HWND> {
    const CLASS: PCWSTR = w!("larp");
    // SAFETY: registers our class once and creates a window of it.
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let load_icon = |cx_metric, cy_metric| {
            LoadImageW(
                Some(instance.into()),
                PCWSTR(1usize as *const u16),
                IMAGE_ICON,
                GetSystemMetrics(cx_metric),
                GetSystemMetrics(cy_metric),
                LR_SHARED,
            )
            .ok()
            .map(|h| HICON(h.0))
            .unwrap_or_default()
        };
        let class = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(window_proc),
            hInstance: instance.into(),
            lpszClassName: CLASS,
            hIcon: load_icon(SM_CXICON, SM_CYICON),
            hIconSm: load_icon(SM_CXSMICON, SM_CYSMICON),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            ..Default::default()
        };
        RegisterClassExW(&class);
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: width as i32,
            bottom: height as i32,
        };
        AdjustWindowRect(&mut rect, WS_OVERLAPPEDWINDOW, false)?;
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            CLASS,
            w!("mythical | larp"),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            rect.right - rect.left,
            rect.bottom - rect.top,
            None,
            None,
            Some(instance.into()),
            None,
        )
    }
}

fn pump() {
    let mut message = MSG::default();
    // SAFETY: the standard message loop of this thread's window.
    unsafe {
        while GetMessageW(&mut message, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}

/// Whether PCI device ID `device_id` (under AMD vendor `0x1002`) is an AMD
/// RDNA 2 (GFX10.3) GPU: Navi 21–24 discrete cards (RX 6000 / Radeon PRO W6000)
/// and RDNA 2 APUs (Van Gogh / Steam Deck, Rembrandt, Mendocino, Raphael /
/// Dragon Range, Granite Ridge). Excludes `0x73f0` (Navi 33, RDNA 3).
fn is_rdna2_device_id(device_id: u32) -> bool {
    matches!(
        device_id,
        0x73a0..=0x73af
            | 0x73bf
            | 0x73c0..=0x73df
            | 0x73e0..=0x73ef
            | 0x73ff
            | 0x7420..=0x7424
            | 0x743f
            | 0x13c0
            | 0x1435
            | 0x1506
            | 0x163f
            | 0x164d
            | 0x164e
            | 0x1681
    )
}

#[cfg(test)]
mod idle_list_tests {
    /// Only a title list's host side with nothing that runs recorded into
    /// it is left out of a submission: a barrier, a kept object (a draw's
    /// pipeline) or a texture named keeps it in, until it is cleared.
    #[test]
    #[ignore = "requires D3D12"]
    fn only_an_empty_title_list_is_idle() {
        let mut list = super::host().unwrap().new_list().unwrap();
        assert!(list.untouched());
        assert!(!list.idle(), "a list of the layer's own is always sent");
        list.mark_title();
        assert!(list.idle());
        // A global or buffer barrier: work `untouched` does not count.
        list.noted_barrier();
        assert!(list.untouched());
        assert!(!list.idle());
        list.clear();
        assert!(list.idle());
        // A draw keeps its pipeline: any kept object.
        list.keep(&list.list);
        assert!(!list.idle());
        list.clear();
        assert!(list.idle());
        // A barrier recorded the way the layer records its own.
        // SAFETY: an open list; a UAV barrier names no resource.
        unsafe {
            crate::barriers::resource_barrier_host(
                &list,
                &[windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_BARRIER {
                    Type: windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_BARRIER_TYPE_UAV,
                    ..Default::default()
                }],
            )
        };
        assert!(!list.idle());
        list.close();
        list.release();
        assert!(list.idle());
    }
}

#[cfg(test)]
mod rdna2_id_tests {
    use super::is_rdna2_device_id;

    #[test]
    fn matches_rx_6000_and_rdna2_apus() {
        for id in [0x73bf, 0x73df, 0x73ef, 0x73ff, 0x743f, 0x13c0, 0x163f, 0x164e, 0x1681] {
            assert!(is_rdna2_device_id(id), "{id:#06x} should match RDNA 2");
        }
    }

    #[test]
    fn excludes_rdna3_and_rdna4() {
        // 0x73f0 Navi 33, 0x744c RX 7900 XTX, 0x747e RX 7800 XT, 0x7550 RX 9070 XT
        for id in [0x73f0, 0x744c, 0x747e, 0x7550, 0x15bf, 0x150e, 0x0000] {
            assert!(!is_rdna2_device_id(id), "{id:#06x} must not match RDNA 2");
        }
    }
}

#[cfg(test)]
mod spare_tests {
    use super::Spare;

    #[test]
    fn drain_where_removes_only_matching_entries_and_updates_bytes() {
        let mut spare = Spare::new();
        assert!(spare.give((1u32, true), 4 << 20, 32 << 20).is_none());
        assert!(spare.give((2u32, false), 256 << 10, 32 << 20).is_none());
        assert!(spare.give((3u32, true), 4 << 20, 32 << 20).is_none());
        assert_eq!(spare.bytes, (8 << 20) + (256 << 10));

        let removed = spare.drain_where(|&(_, card)| card);
        assert_eq!(removed.len(), 2);
        assert_eq!(spare.bytes, 256 << 10);
        assert_eq!(spare.take(4 << 20), None);
        assert_eq!(spare.take(256 << 10), Some((2, false)));
        assert_eq!(spare.bytes, 0);
    }
}

#[cfg(test)]
mod card_vectorized_tests {
    use super::{CARD_FETCH_BEFORE_BARRIER, INFLIGHT_SLOT};
    use crate::barriers::{ACCESS_UNORDERED_ACCESS, SYNC_ALL, SYNC_COMPUTE_SHADING};

    /// Mirrors `CARD_COMPARE_WIDE` / `CARD_FETCH` piece byte bounds `[lo, hi)`
    /// (widened to 16-byte `uint4` boundaries).
    fn piece_bounds_16(piece: u32, skew: u32, size: u32) -> (u32, u32) {
        let raw_lo = (piece * 65536).saturating_sub(skew);
        let raw_hi = ((piece + 1) * 65536 - skew).min(size);
        let lo = raw_lo & !15;
        let hi = (raw_hi + 15) & !15;
        (lo, hi)
    }

    #[test]
    fn piece_bounds_are_16_byte_aligned_and_fit_inflight_slot() {
        // Card buffers are always 64 KiB-aligned (`Shadow::mirrored`).
        for size in [65536u32, 131072, 1 << 20] {
            for skew in [0u32, 1, 4, 12, 15, 16, 31, 4095, 65532, 65535] {
                let pieces = (size + skew).div_ceil(65536);
                for piece in 0..pieces {
                    let raw_lo = (piece * 65536).saturating_sub(skew);
                    let raw_hi = ((piece + 1) * 65536 - skew).min(size);
                    let (lo, hi) = piece_bounds_16(piece, skew, size);
                    assert_eq!(lo % 16, 0, "lo not 16B aligned for piece={piece} skew={skew} size={size}");
                    assert_eq!(hi % 16, 0, "hi not 16B aligned for piece={piece} skew={skew} size={size}");
                    assert!(lo <= raw_lo && hi >= raw_hi);
                    assert!(hi <= size, "hi={hi} exceeds buffer size={size}");
                    assert!(
                        u64::from(hi - lo) <= INFLIGHT_SLOT,
                        "piece span {} exceeds INFLIGHT_SLOT {}",
                        hi - lo,
                        INFLIGHT_SLOT
                    );
                    assert_eq!((hi - lo) % 16, 0);
                }
            }
        }
        assert_eq!(INFLIGHT_SLOT % 16, 0);
        assert_eq!(INFLIGHT_SLOT / 16, 4097);
    }

    #[test]
    fn parallel_tree_reduction_matches_serial_sum_exactly() {
        let mut part = [[0u32; 4]; 64];
        for (i, slot) in part.iter_mut().enumerate() {
            let t = i as u32;
            *slot = [
                t.wrapping_mul(0x9E37_79B9).wrapping_add(1),
                t.wrapping_mul(0x85EB_CA6B).wrapping_add(7),
                t.wrapping_mul(0xC2B2_AE35).wrapping_add(13),
                t.wrapping_mul(0x27D4_EB2F).wrapping_add(29),
            ];
        }
        let mut serial = [0u32; 4];
        for v in &part {
            for c in 0..4 {
                serial[c] = serial[c].wrapping_add(v[c]);
            }
        }
        let mut s = 32usize;
        while s > 0 {
            for t in 0..s {
                for c in 0..4 {
                    part[t][c] = part[t][c].wrapping_add(part[t + s][c]);
                }
            }
            s >>= 1;
        }
        assert_eq!(part[0], serial);
    }

    #[test]
    fn card_fetch_barrier_is_narrow_compute_uav() {
        assert_eq!(CARD_FETCH_BEFORE_BARRIER.sync[0] & SYNC_ALL, 0);
        assert_eq!(CARD_FETCH_BEFORE_BARRIER.sync[1] & SYNC_ALL, 0);
        assert_eq!(CARD_FETCH_BEFORE_BARRIER.sync, [SYNC_COMPUTE_SHADING, SYNC_COMPUTE_SHADING]);
        assert_eq!(CARD_FETCH_BEFORE_BARRIER.access, [ACCESS_UNORDERED_ACCESS, ACCESS_UNORDERED_ACCESS]);
    }

    #[test]
    fn new_tiles_after_copies_defaults_on_for_amd_and_respects_override() {
        use crate::host::new_tiles_after_copies_enabled;
        assert!(new_tiles_after_copies_enabled(true, None));
        assert!(!new_tiles_after_copies_enabled(false, None));
        assert!(!new_tiles_after_copies_enabled(true, Some("0")));
        assert!(!new_tiles_after_copies_enabled(true, Some("off")));
        assert!(!new_tiles_after_copies_enabled(true, Some("false")));
        assert!(new_tiles_after_copies_enabled(false, Some("1")));
        assert!(new_tiles_after_copies_enabled(false, Some("true")));
        assert!(new_tiles_after_copies_enabled(false, Some(" YES ")));
        // Unrecognized/blank values fall back to vendor default.
        assert!(new_tiles_after_copies_enabled(true, Some("")));
        assert!(!new_tiles_after_copies_enabled(false, Some("auto")));
    }
}

#[cfg(test)]
mod fullscreen_tests {
    use super::*;

    #[test]
    fn borderless_style_drops_frame_sets_popup_only_on_wine_and_is_idempotent() {
        let initial = (WS_OVERLAPPEDWINDOW | WS_VISIBLE).0 as isize;
        let wine = borderless_style(initial, true);
        assert_eq!(wine & (WS_OVERLAPPEDWINDOW.0 as isize), 0);
        assert_ne!(wine & (WS_POPUP.0 as isize), 0);
        assert_ne!(wine & (WS_VISIBLE.0 as isize), 0);
        assert_eq!(borderless_style(wine, true), wine);

        let native = borderless_style(initial, false);
        assert_eq!(native & (WS_OVERLAPPEDWINDOW.0 as isize), 0);
        assert_eq!(native & (WS_POPUP.0 as isize), 0);
        assert_ne!(native & (WS_VISIBLE.0 as isize), 0);
        assert_eq!(borderless_style(native, false), native);
    }

    #[test]
    fn restored_style_preserves_live_visibility() {
        let saved_hidden = WS_OVERLAPPEDWINDOW.0 as isize;
        let current_visible = (WS_POPUP | WS_VISIBLE).0 as isize;
        let restored = restored_style(saved_hidden, current_visible);
        assert_ne!(restored & (WS_VISIBLE.0 as isize), 0);
        assert_eq!(restored & (WS_OVERLAPPEDWINDOW.0 as isize), saved_hidden);
        assert_eq!(restored & (WS_POPUP.0 as isize), 0);

        let saved_visible = (WS_OVERLAPPEDWINDOW | WS_VISIBLE).0 as isize;
        let current_hidden = WS_POPUP.0 as isize;
        let restored_hidden = restored_style(saved_visible, current_hidden);
        assert_eq!(restored_hidden & (WS_VISIBLE.0 as isize), 0);
        assert_eq!(restored_hidden & (WS_OVERLAPPEDWINDOW.0 as isize), saved_hidden);
    }

    #[test]
    #[ignore = "requires an interactive Win32 desktop or Wine compositor"]
    fn live_wine_borderless_hwnd_enters_fullscreen_and_restores_visible_window() {
        use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow};
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetWindowRect, IsWindowVisible, MSG,
            PM_REMOVE, PeekMessageW, RegisterClassW, SW_SHOW, ShowWindow, TranslateMessage, WINDOW_EX_STYLE,
            WNDCLASSW,
        };
        use windows::core::w;

        unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
            // SAFETY: delegates directly to DefWindowProcW.
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }

        let class_name = w!("LarpBorderlessSmokeTestClass");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wnd_proc),
            lpszClassName: class_name,
            ..Default::default()
        };
        // SAFETY: valid WNDCLASSW and HWND lifecycle on this thread.
        unsafe {
            let _ = RegisterClassW(&wc);
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class_name,
                w!("larp borderless smoke"),
                WS_OVERLAPPEDWINDOW,
                100,
                100,
                1280,
                720,
                None,
                None,
                None,
                None,
            )
            .expect("CreateWindowExW");

            let pump = || {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            };

            let _ = ShowWindow(hwnd, SW_SHOW);
            pump();
            std::thread::sleep(std::time::Duration::from_millis(50));
            pump();
            switch_borderless(hwnd);
            pump();
            std::thread::sleep(std::time::Duration::from_millis(100));
            pump();

            let mut monitor = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
            assert!(GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut monitor).as_bool());
            let mut rc = RECT::default();
            GetWindowRect(hwnd, &mut rc).expect("GetWindowRect borderless");
            let bl_style = GetWindowLongPtrW(hwnd, GWL_STYLE);
            assert!(IsWindowVisible(hwnd).as_bool(), "borderless window must be visible");
            assert_eq!(bl_style & (WS_OVERLAPPEDWINDOW.0 as isize), 0, "overlapped frame must be stripped");
            if on_wine() {
                assert_ne!(bl_style & (WS_POPUP.0 as isize), 0, "Wine borderless must set WS_POPUP");
            }
            assert_eq!(
                (rc.right - rc.left, rc.bottom - rc.top),
                (monitor.rcMonitor.right - monitor.rcMonitor.left, monitor.rcMonitor.bottom - monitor.rcMonitor.top),
                "borderless window must fill the monitor"
            );

            if let Some(w) = WINDOWED.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
                w.style &= !(WS_VISIBLE.0 as isize);
            }
            switch_borderless(hwnd);
            pump();
            std::thread::sleep(std::time::Duration::from_millis(100));
            pump();

            let rest_style = GetWindowLongPtrW(hwnd, GWL_STYLE);
            assert!(IsWindowVisible(hwnd).as_bool(), "restored window must stay visible (WS_VISIBLE preserved)");
            assert_eq!(
                rest_style & (WS_OVERLAPPEDWINDOW.0 as isize),
                WS_OVERLAPPEDWINDOW.0 as isize,
                "restored window must regain WS_OVERLAPPEDWINDOW"
            );
            assert_eq!(rest_style & (WS_POPUP.0 as isize), 0, "restored window must clear WS_POPUP");

            let _ = DestroyWindow(hwnd);
            pump();
        }
    }
}

#[cfg(test)]
pub(crate) mod wait_test_support;

#[cfg(test)]
mod in_flight_tests {
    use super::*;

    /// A compute list as the host records one: a marker, the command, an
    /// enhanced barrier (`D3D12_AUTO_BREADCRUMB_OP_BARRIER`).
    #[test]
    fn enhanced_barrier_bounds_commands_in_flight() {
        const MARKER: D3D12_AUTO_BREADCRUMB_OP = D3D12_AUTO_BREADCRUMB_OP_SETMARKER;
        const BARRIER: D3D12_AUTO_BREADCRUMB_OP = D3D12_AUTO_BREADCRUMB_OP_BARRIER;
        let history = [
            MARKER,
            D3D12_AUTO_BREADCRUMB_OP_DISPATCH,
            BARRIER,
            MARKER,
            D3D12_AUTO_BREADCRUMB_OP_EXECUTEINDIRECT,
            BARRIER,
            MARKER,
            D3D12_AUTO_BREADCRUMB_OP_DISPATCH,
            BARRIER,
        ];
        let markers = [(0, "first".to_owned()), (3, "second".to_owned()), (6, "third".to_owned())];
        // Stopped at the enhanced barrier behind the indirect execution.
        let text = in_flight(&history, &markers, 5);
        assert!(text.starts_with(", commands 3..6 between its barriers:"), "{text}");
        let expected_op = format!("command 4 (op {}): second", D3D12_AUTO_BREADCRUMB_OP_EXECUTEINDIRECT.0);
        assert!(text.contains(&expected_op), "{text}");
        assert!(!text.contains("first") && !text.contains("third"), "{text}");
    }

    #[test]
    fn legacy_and_enhanced_barriers_both_bound_window() {
        const MARKER: D3D12_AUTO_BREADCRUMB_OP = D3D12_AUTO_BREADCRUMB_OP_SETMARKER;
        let history = [
            MARKER,
            D3D12_AUTO_BREADCRUMB_OP_DISPATCH,
            D3D12_AUTO_BREADCRUMB_OP_RESOURCEBARRIER,
            MARKER,
            D3D12_AUTO_BREADCRUMB_OP_DRAWINSTANCED,
            D3D12_AUTO_BREADCRUMB_OP_BARRIER,
            MARKER,
            D3D12_AUTO_BREADCRUMB_OP_DISPATCH,
        ];
        let markers = [(0, "before".to_owned()), (3, "middle".to_owned()), (6, "after".to_owned())];
        let text = in_flight(&history, &markers, 4);
        assert!(text.starts_with(", commands 3..5 between its barriers:"), "{text}");
        assert!(text.contains("middle"), "{text}");
        assert!(!text.contains("before") && !text.contains("after"), "{text}");
    }

    #[test]
    fn mips_ops_compute_wait_checks_shows_and_bound_textures() {
        use super::Host;
        use crate::mips::Op;
        use crate::texevents::Hosted;
        let mut desc = [0u32; 14];
        desc[0] = 3; // Texture2D
        desc[4] = 64; // width
        desc[6] = 64; // height
        desc[7] = (1 << 16) | 1; // depth_or_array_size=1, mip_levels=1
        desc[8] = 28; // DXGI_FORMAT_R8G8B8A8_UNORM
        desc[9] = 1; // sample_count=1
        let shape = crate::texevents::handle_shape(&desc, 0).expect("valid shape");
        let fresh = Hosted::for_test(&shape);
        let bound = Hosted::for_test(&shape);
        bound.mark_bound_for_test();
        let drained = Hosted::for_test(&shape);
        drained.drained();

        assert!(!Host::mips_ops_need_compute_wait(&[Op::Shows { handle: 1, hosted: fresh.clone() }]));
        assert!(Host::mips_ops_need_compute_wait(&[Op::Shows { handle: 1, hosted: bound.clone() }]));
        assert!(Host::mips_ops_need_compute_wait(&[Op::Shows { handle: 1, hosted: drained.clone() }]));
        assert!(Host::mips_ops_need_compute_wait(&[Op::Copy {
            from: fresh.clone(),
            into: fresh.clone(),
            subresources: Vec::new(),
        }]));
    }

    #[test]
    fn swap_chain_buffers_and_creation_fallback() {
        use super::{BUFFERS, FG_BUFFERS, create_with_buffer_fallback, swap_chain_buffers};
        assert_eq!(swap_chain_buffers(false), BUFFERS);
        assert_eq!(swap_chain_buffers(false), 2);
        assert_eq!(swap_chain_buffers(true), FG_BUFFERS);
        assert_eq!(swap_chain_buffers(true), 3);

        // 3 succeeds directly without fallback.
        let mut tried = Vec::new();
        let res: Result<(u32, u32), &str> = create_with_buffer_fallback(3, |n| {
            tried.push(n);
            Ok(n * 10)
        });
        assert_eq!(res, Ok((30, 3)));
        assert_eq!(tried, vec![3]);

        // 3 fails -> retries once with 2 and reports applied count 2.
        tried.clear();
        let res: Result<(u32, u32), &str> = create_with_buffer_fallback(3, |n| {
            tried.push(n);
            if n == 3 { Err("refused") } else { Ok(n * 10) }
        });
        assert_eq!(res, Ok((20, 2)));
        assert_eq!(tried, vec![3, 2]);

        // 2 fails -> propagates error without redundant retry.
        tried.clear();
        let res: Result<(u32, u32), &str> = create_with_buffer_fallback(2, |n| {
            tried.push(n);
            Err("failed")
        });
        assert_eq!(res, Err("failed"));
        assert_eq!(tried, vec![2]);
    }

    #[test]
    fn alias_copy_needed_tracks_source_write_generations_per_subresource() {
        let mut gens = super::FastMap::default();
        // First read of subresource 0 and 1 at write_gen 0 -> both stale (first = true).
        assert_eq!(super::alias_subresource_check(&gens, 0x100, 0x200, 0, 0), Some(true));
        assert_eq!(super::alias_subresource_check(&gens, 0x100, 0x200, 1, 0), Some(true));
        // Only subresource 0 was copy-ready and copied -> mark 0, leave 1 unmarked.
        gens.insert((0x100, 0x200, 0), 0);
        assert_eq!(super::alias_subresource_check(&gens, 0x100, 0x200, 0, 0), None);
        assert_eq!(super::alias_subresource_check(&gens, 0x100, 0x200, 1, 0), Some(true));
        // Once subresource 1 becomes ready and copies, both are current.
        gens.insert((0x100, 0x200, 1), 0);
        assert_eq!(super::alias_subresource_check(&gens, 0x100, 0x200, 1, 0), None);
        // Source written (write_gen advances 0 -> 1); intervening direct shader read
        // leaves write_gen == 1 -> both subresources refresh (first = false).
        assert_eq!(super::alias_subresource_check(&gens, 0x100, 0x200, 0, 1), Some(false));
        assert_eq!(super::alias_subresource_check(&gens, 0x100, 0x200, 1, 1), Some(false));
        gens.insert((0x100, 0x200, 0), 1);
        assert_eq!(super::alias_subresource_check(&gens, 0x100, 0x200, 0, 1), None);
        assert_eq!(super::alias_subresource_check(&gens, 0x100, 0x200, 1, 1), Some(false));
        // Second independent alias and replacement source stay isolated.
        assert_eq!(super::alias_subresource_check(&gens, 0x140, 0x200, 0, 1), Some(true));
        assert_eq!(super::alias_subresource_check(&gens, 0x100, 0x300, 0, 0), Some(true));
    }

    #[test]
    fn placed_rt_init_queue_stays_unsubmitted_until_execute_completes() {
        let q = super::PlacedRtInitQueue::<u32>::new();
        assert!(!q.has_unsubmitted());
        assert!(q.take().is_none());

        // Queue batch 1; taking items before ExecuteCommandLists must NOT
        // clear `has_unsubmitted()`, preventing Host::present / run_own from
        // overtaking an in-flight initialization batch.
        q.push(10);
        q.push(20);
        assert!(q.has_unsubmitted());
        let (batch1, seq1) = q.take().expect("batch 1");
        assert_eq!(batch1, vec![10, 20]);
        assert_eq!(seq1, 2);
        assert!(q.has_unsubmitted(), "must stay unsubmitted while batch 1 is in flight");
        assert!(q.take().is_none());

        // A concurrent producer queues batch 2 while batch 1 is mid-submit.
        q.push(30);
        q.mark_submitted(seq1);
        assert!(q.has_unsubmitted(), "batch 2 is still unsubmitted after batch 1 completes");

        let (batch2, seq2) = q.take().expect("batch 2");
        assert_eq!(batch2, vec![30]);
        assert_eq!(seq2, 3);
        assert!(q.has_unsubmitted());

        // Out-of-order lower mark cannot regress `submitted`; batch 2 clears it.
        q.mark_submitted(seq1);
        assert!(q.has_unsubmitted());
        q.mark_submitted(seq2);
        assert!(!q.has_unsubmitted());

        // Interleaving: submission captures an object upload, drains placed-RT
        // init (`batch3`), executes init, and pauses BEFORE executing the
        // upload and submission lists. Holding `mark_submitted(seq3)` until
        // after the upload/lists execute keeps `has_unsubmitted()` true so a
        // concurrent `Host::present` / `run_own` synchronizes via `execute(&[])`
        // instead of reading discarded contents ahead of the upload.
        q.push(40);
        let (batch3, seq3) = q.take().expect("batch 3");
        assert_eq!(batch3, vec![40]);
        assert!(q.has_unsubmitted(), "present must block while associated upload is pending");
        // Additional blocked-upload batch drained in the same submission merges
        // into the highest sequence published only at submission completion.
        q.push(50);
        let (batch4, seq4) = q.take().expect("batch 4");
        assert_eq!(batch4, vec![50]);
        let merged = seq3.max(seq4);
        assert!(q.has_unsubmitted(), "present must block until both init and blocked uploads finish");
        q.mark_submitted(merged);
        assert!(!q.has_unsubmitted());
    }
}

fn alias_subresource_check(
    alias_gen: &FastMap<(usize, usize, u32), u64>,
    placed: usize,
    source_ptr: usize,
    subresource: u32,
    write_gen: u64,
) -> Option<bool> {
    match alias_gen.get(&(placed, source_ptr, subresource)) {
        None => Some(true),
        Some(&copied_gen) if copied_gen != write_gen => Some(false),
        Some(_) => None,
    }
}

/// Partitions a sequence of `(source_texture, dest_texture)` mip ops into
/// contiguous waves whose transitions can be batched into a single
/// `ResourceBarrier` call ahead of each wave (`larpcity/larp#4404`,
/// GPL-3.0-or-later).
///
/// Within one wave:
/// - A texture may be read (`src`) multiple times if it is never written (`dst`).
/// - A texture may be written (`dst`) at most once and never read (`src`).
/// - Entries with `(None, None)` (e.g. `Op::Shows` or unmade textures) never
///   split a wave.
/// - A degenerate self-copy (`src == dst`) runs isolated in its own 1-op wave.
fn mips_waves(ops: &[(Option<usize>, Option<usize>)]) -> Vec<std::ops::Range<usize>> {
    let mut waves = Vec::new();
    let mut read = FastSet::default();
    let mut written = FastSet::default();
    let mut start = 0;
    for (idx, &(src, dst)) in ops.iter().enumerate() {
        let self_copy = src.is_some() && src == dst;
        let conflict = self_copy
            || src.is_some_and(|s| written.contains(&s))
            || dst.is_some_and(|d| read.contains(&d) || written.contains(&d));
        if conflict && idx > start {
            waves.push(start..idx);
            read.clear();
            written.clear();
            start = idx;
        }
        if let Some(s) = src {
            read.insert(s);
        }
        if let Some(d) = dst {
            written.insert(d);
        }
        if self_copy {
            waves.push(start..idx + 1);
            read.clear();
            written.clear();
            start = idx + 1;
        }
    }
    if start < ops.len() {
        waves.push(start..ops.len());
    }
    waves
}

#[cfg(test)]
mod mips_waves_tests {
    use super::mips_waves;

    #[test]
    fn batches_independent_uploads_and_shared_source_copies_into_one_wave() {
        let ops = [
            (None, Some(1)),
            (None, Some(2)),
            (None, None),
            (Some(10), Some(3)),
            (Some(10), Some(4)),
        ];
        assert_eq!(mips_waves(&ops), vec![0..5]);
    }

    #[test]
    fn splits_waves_on_raw_war_waw_and_self_copy() {
        // RAW: write 1 -> read 1
        assert_eq!(mips_waves(&[(None, Some(1)), (Some(1), Some(2))]), vec![0..1, 1..2]);
        // WAR: read 1 -> write 1
        assert_eq!(mips_waves(&[(Some(1), Some(2)), (None, Some(1))]), vec![0..1, 1..2]);
        // WAW: write 1 -> write 1
        assert_eq!(mips_waves(&[(None, Some(1)), (None, Some(1))]), vec![0..1, 1..2]);
        // Self-copy isolated between independent ops
        assert_eq!(
            mips_waves(&[(None, Some(1)), (Some(2), Some(2)), (None, Some(3))]),
            vec![0..1, 1..2, 2..3]
        );
        // Empty input
        assert_eq!(mips_waves(&[]), Vec::<std::ops::Range<usize>>::new());
    }

    #[test]
    fn shutdown_gates_present_and_requires_confirmed_idle_before_teardown() {
        use crate::streamline::DrainStatus;
        assert!(super::present_allowed_given(false));
        assert!(!super::present_allowed_given(true));
        assert!(super::should_teardown_after_drain(DrainStatus::Idle));
        assert!(!super::should_teardown_after_drain(DrainStatus::TimedOut));
        assert!(!super::should_teardown_after_drain(DrainStatus::Removed));
    }
}
