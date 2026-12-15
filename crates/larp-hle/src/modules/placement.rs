//! Which of the host's processors the title runs on.
//!
//! The console is uniform: eight cores of one kind with two hardware
//! threads each, seven of them the title's, which are the fourteen
//! processors its masks count. The title places its threads by those
//! numbers with `SetThreadGroupAffinity`, its only placement call (the five
//! recording threads share 8 to 12). On the console that only keeps groups
//! of threads apart; it says nothing about which of a host's cores are the
//! better ones, and a host has kinds: cores with a larger shared cache, or
//! cores of a faster class.
//!
//! `LARP_CORES` says what is done:
//! - `fast`, the default: the threads that run the title are bound to the
//!   host's primary fast/V-Cache domain ([`plan_topology`]), with the layer's
//!   threads that do a frame's work beside them, and the title's masks are
//!   not passed on: the host's scheduler spreads those threads over those
//!   cores. On asymmetric dual-CCD X3D CPUs, hybrid P+E CPUs, and symmetric
//!   multi-CCD CPUs with at least six physical cores per L3 domain, heavy
//!   background workers of the layer (pipeline compiles, cache writers and GC,
//!   DirectStorage decompression/store, XMA decoding) are explicitly offloaded
//!   to the secondary domain (`allowed & !primary`) via [`background_thread`]
//!   so they do not evict hot V-Cache lines or compete with frame threads.
//!   Host D3D12 device and queue creation temporarily widens the calling
//!   thread back to `allowed` so Linux/Proton `vkd3d-proton` / Vulkan driver
//!   threads do not inherit a primary-CCD-only mask. The process itself is
//!   not bound: a thread's mask must lie inside its process's. A new thread
//!   starts with its process's mask, not its creator's (on Windows; Wine's
//!   server does the same), so each thread is bound by itself, before it runs
//!   anything of its own:
//!   - the title's main thread first thing (`spawn_main`'s start, [`title_thread`]);
//!   - every thread a title image creates: the title's `CreateThread` is
//!     this module's, which creates it suspended and binds it ([`CreateThread`]);
//!   - the layer's threads that run title code (the task queues' workers,
//!     delayed deliveries and completions, input callbacks, suspend
//!     routines) as each starts ([`title_thread`]);
//!   - the layer's frame threads as each starts (`larp_gpu::on_frame_thread`);
//!   - the layer's heavy background workers as each starts
//!     (`larp_gpu::on_background_thread`, [`background_thread`]).
//!
//!   A mask a title image gives a thread with `SetThreadAffinityMask` (the
//!   video library's, for its own threads: one console processor) is not
//!   passed on either ([`SetThreadAffinityMask`]): it would take the thread
//!   off those cores, or put it on one processor of them.
//!
//!   A host whose cores are all alike within one L3 domain (e.g., single-CCD
//!   8-core CPUs) binds nothing.
//! - `title`: the process is not bound, and a mask of console processors is
//!   translated: each console processor is one host core, taken in the
//!   host's order, and the thread may run on every hardware thread of the
//!   cores its mask names. (The call as it was put the five recording
//!   threads on two cores and a half on Windows, which numbers a core's two
//!   hardware threads next to each other: the other hardware thread of a
//!   recording thread's core busy for 76 to 84% of its running time, kernel
//!   traces.) A host that cannot give each console processor
//!   a core of its own gets no placement.
//! - `free`: nothing is bound and no mask is passed on.
#![allow(non_snake_case)]
// Title code calls this through its import table, passing pointers the real
// API would trust.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ffi::c_void;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Mutex, OnceLock};

use crate::modules::files::host;
use crate::{HleModule, hle_export};

/// `GROUP_AFFINITY`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct GroupAffinity {
    mask: usize,
    group: u16,
    reserved: [u16; 3],
}

/// Processors the console gives a title, numbered from 0.
const CONSOLE_PROCESSORS: usize = 14;

/// Why the host has no core for each console processor.
#[derive(Clone, Copy)]
enum NoCores {
    /// The host would not describe its cores.
    NotTold,
    /// Its processors are in more than one group: a thread's mask names
    /// processors of one group only.
    Groups,
    /// It has this many cores of its fastest kind, fewer than the console
    /// has processors.
    Few(usize),
}

/// The host's cores of its fastest kind in the host's order, as the mask of
/// each core's processors: the first [`CONSOLE_PROCESSORS`] of them, one
/// for each console processor.
fn cores() -> &'static Result<[u64; CONSOLE_PROCESSORS], NoCores> {
    static CORES: OnceLock<Result<[u64; CONSOLE_PROCESSORS], NoCores>> = OnceLock::new();
    CORES.get_or_init(|| {
        let cores = host_cores();
        match &cores {
            Ok(cores) => tracing::info!(
                "thread placement: a console processor is a host core; console processors 0 to {} are the host's \
                 processors {}",
                CONSOLE_PROCESSORS - 1,
                cores.iter().map(|&core| listed(core)).collect::<Vec<_>>().join(", ")
            ),
            Err(why) => tracing::info!(
                "thread placement: the host has no core for each of the console's {CONSOLE_PROCESSORS} processors \
                 ({}); the title's placement of its threads is not passed on",
                match why {
                    NoCores::NotTold => "it would not describe its cores".to_owned(),
                    NoCores::Groups => "its processors are in more than one group".to_owned(),
                    NoCores::Few(cores) => format!("it has {cores} cores of its fastest kind"),
                }
            ),
        }
        cores
    })
}

/// `RelationProcessorCore`.
const CORE: u32 = 0;
/// `RelationCache`.
const CACHE: u32 = 2;

/// The host's description of itself by `relation`
/// (`GetLogicalProcessorInformationEx`): of each entry, its bytes.
fn described(relation: u32) -> Option<Vec<Vec<u8>>> {
    let describe = host!("kernel32.dll", "GetLogicalProcessorInformationEx": extern "system" fn(u32, *mut u8, *mut u32) -> i32);
    let mut len = 0u32;
    describe(relation, std::ptr::null_mut(), &mut len);
    // (In 8-byte words: the entries hold 8-byte masks.)
    let mut words = vec![0u64; (len as usize).div_ceil(8)];
    if len == 0 || describe(relation, words.as_mut_ptr().cast(), &mut len) == 0 {
        return None;
    }
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).take(len as usize).collect();
    let mut entries = Vec::new();
    let mut at = 0;
    while at + 8 <= bytes.len() {
        let size = word(&bytes, at + 4, 4) as usize;
        if size < 8 || at + size > bytes.len() {
            return None;
        }
        if word(&bytes, at, 4) as u32 == relation {
            entries.push(bytes[at..at + size].to_vec());
        }
        at += size;
    }
    Some(entries)
}

/// The `n` bytes of `bytes` at `at` as a number.
fn word(bytes: &[u8], at: usize, n: usize) -> u64 {
    bytes[at..at + n].iter().rev().fold(0u64, |v, &b| v << 8 | u64::from(b))
}

/// The host's cores: of each, its efficiency class and its processors.
fn classed_cores() -> Result<Vec<(u8, u64)>, NoCores> {
    /// A `SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX` of a core with one group:
    /// relationship and size, flags, efficiency class, 20 reserved bytes,
    /// the group count at 30, the group's mask at 32 and its number at 40.
    const ENTRY: usize = 48;
    let mut found = Vec::new();
    for entry in described(CORE).ok_or(NoCores::NotTold)? {
        if entry.len() < ENTRY {
            return Err(NoCores::NotTold);
        }
        if word(&entry, 30, 2) != 1 || word(&entry, 40, 2) != 0 {
            return Err(NoCores::Groups);
        }
        found.push((entry[9], word(&entry, 32, 8)));
    }
    Ok(found)
}

/// Minimum physical fastest-class cores required in the primary domain before
/// isolating title and frame threads to a subset of the process's processors.
/// Prevents starving the title's 5+ recording threads on small hybrid P-core
/// slices (e.g., 2P+8E laptops) or restricted-affinity X3D masks.
const MIN_PRIMARY_CORES: usize = 4;

/// Minimum logical processors required in the secondary offload domain so heavy
/// background compilation/decompression workers are never crammed onto one thread.
const MIN_OFFLOAD_THREADS: u32 = 2;

/// Minimum physical cores required in a single L3 cache domain before isolating
/// a symmetric multi-CCD CPU (identical L3 sizes across CCDs) to one domain.
/// Avoids starving the title's 5+ recording threads on tiny 4-core CCDs while
/// isolating 6-core and 8-core CCDs (e.g., Ryzen 9 7900X/9900X/7950X/9950X)
/// to avoid cross-CCD Infinity Fabric migration latency.
const MIN_SYMMETRIC_CCD_CORES: usize = 6;

/// Resolved processor placement plan in [`Mode::Fast`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TopologyPlan {
    /// Primary fast / 3D V-Cache CCD mask (non-zero, strict subset of `allowed`).
    primary: u64,
    /// Number of physical fastest-class cores inside `primary`.
    primary_cores: usize,
    /// Remaining allowed processors (`allowed & !primary`, non-zero) for
    /// offloading background compilation, decompression, and cache writers.
    offload: u64,
    /// Full process affinity mask (`allowed`).
    allowed: u64,
}

/// Computes the primary/offload processor split from `RelationProcessorCore`
/// `(efficiency_class, core_mask)` entries, `RelationCache` L3 `(size_bytes, mask)`
/// entries (group 0), and the process affinity mask `allowed`.
///
/// Returns `None` when the host has no usable split inside `allowed` (for example,
/// uniform single-CCD CPUs such as 7800X3D/9800X3D/9850X3D, or when the process
/// affinity is already restricted to one domain).
fn plan_topology(cores: &[(u8, u64)], l3_caches: &[(u64, u64)], allowed: u64) -> Option<TopologyPlan> {
    let fastest = cores.iter().filter(|c| c.1 & allowed != 0).map(|c| c.0).max()?;
    let fast_cores: Vec<u64> = cores
        .iter()
        .filter(|c| c.0 == fastest)
        .map(|c| c.1 & allowed)
        .filter(|&m| m != 0)
        .collect();
    let fast = fast_cores.iter().copied().fold(0u64, |acc, m| acc | m);
    if fast == 0 {
        return None;
    }
    // Distinct L3 domains intersecting the fastest-class cores within `allowed`.
    let mut domains: Vec<(u64, u64)> = Vec::new();
    for &(size, mask) in l3_caches {
        let domain = mask & fast;
        if domain == 0 {
            continue;
        }
        if let Some(existing) = domains.iter_mut().find(|d| d.1 == domain) {
            existing.0 = existing.0.max(size);
        } else {
            domains.push((size, domain));
        }
    }
    // Validate that L3 descriptors form a complete, disjoint partition over all
    // allowed fastest-class physical cores: reject incomplete coverage, partial
    // overlap, or descriptors that split an allowed physical core's SMT siblings,
    // falling back cleanly to `fast`.
    let domains_union = domains.iter().fold(0u64, |acc, &(_, d)| acc | d);
    let domains_valid = !domains.is_empty()
        && domains_union == fast
        && domains.iter().enumerate().all(|(i, &(_, a))| {
            domains[i + 1..].iter().all(|&(_, b)| a & b == 0)
                && fast_cores.iter().all(|&c| {
                    let hit = c & a;
                    hit == 0 || hit == c
                })
        });
    let primary = if domains_valid
        && let Some(largest) = domains.iter().map(|d| d.0).max()
    {
        let mut best_domains: Vec<u64> = domains
            .iter()
            .filter(|d| d.0 == largest)
            .map(|d| d.1)
            .collect();
        best_domains.sort_unstable_by_key(|m| m.trailing_zeros());
        if best_domains.len() == 1 {
            // Asymmetric X3D (one larger V-Cache CCD) or single shared L3 over P-cores.
            best_domains[0]
        } else {
            // Symmetric multi-CCD (identical L3 size across domains): isolate to the
            // largest single domain (ties -> lowest bit index / CCD0) only when EVERY
            // participating symmetric domain has at least `MIN_SYMMETRIC_CCD_CORES`
            // physical cores inside `allowed` (preventing e.g. an 8+1 restricted
            // affinity from cramming all background workers onto one logical thread).
            let cores_in = |d: u64| fast_cores.iter().filter(|&&c| c & d != 0).count();
            let all_viable = best_domains.iter().all(|&d| cores_in(d) >= MIN_SYMMETRIC_CCD_CORES);
            let best = best_domains
                .iter()
                .copied()
                .max_by(|&a, &b| cores_in(a).cmp(&cores_in(b)).then_with(|| b.trailing_zeros().cmp(&a.trailing_zeros())))
                .unwrap_or(0);
            if all_viable && (allowed & !best) != 0 {
                best
            } else {
                best_domains.iter().copied().fold(0u64, |acc, m| acc | m)
            }
        }
    } else {
        // No reliable L3 partition: still separate P-cores from E-cores if present.
        fast
    };
    let primary = primary & allowed;
    let offload = allowed & !primary;
    if primary == 0 || offload == 0 {
        return None;
    }
    let primary_cores = fast_cores.iter().filter(|&&c| c & primary != 0).count();
    if primary_cores < MIN_PRIMARY_CORES || offload.count_ones() < MIN_OFFLOAD_THREADS {
        return None;
    }
    Some(TopologyPlan { primary, primary_cores, offload, allowed })
}

/// Counts distinct physical cores intersecting the process affinity mask `allowed`.
fn physical_cores_in(cores: &[(u8, u64)], allowed: u64) -> usize {
    cores.iter().filter(|c| c.1 & allowed != 0).count()
}

/// Host L3 cache descriptors `(size_bytes, processor_mask)` in group 0.
fn l3_caches() -> Vec<(u64, u64)> {
    /// A cache's entry: its level at 8, its size at 12, its processors'
    /// mask at 40 and their group at 48.
    const ENTRY: usize = 56;
    described(CACHE)
        .unwrap_or_default()
        .iter()
        .filter(|entry| entry.len() >= ENTRY && entry[8] == 3 && word(entry, 48, 2) == 0)
        .map(|entry| (word(entry, 12, 4), word(entry, 40, 8)))
        .collect()
}

/// What `LARP_CORES` asks for (the module's text).
#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Fast,
    Title,
    Free,
}

/// The mode, read when first asked ([`start`]).
fn mode() -> Mode {
    static MODE: OnceLock<Mode> = OnceLock::new();
    *MODE.get_or_init(|| {
        let mode = match std::env::var("LARP_CORES").as_deref().map(str::trim) {
            Ok("title") => Mode::Title,
            Ok("free") => Mode::Free,
            Ok("fast") | Err(_) => Mode::Fast,
            Ok(other) => {
                tracing::warn!("thread placement: LARP_CORES={other} is none of fast, title and free; fast is used");
                Mode::Fast
            }
        };
        if mode == Mode::Free {
            tracing::info!("thread placement: LARP_CORES=free; nothing is bound");
        }
        mode
    })
}

/// Reads the mode and, in [`Mode::Fast`], computes the primary/offload
/// processor plan and registers the layer's frame, background, and driver-init
/// hooks. Called once, before any title code runs.
pub fn start() {
    if topology_plan().is_some() {
        larp_gpu::on_frame_thread(frame_thread);
        larp_gpu::on_background_thread(background_thread);
        larp_gpu::on_driver_init(driver_init_enter, driver_init_exit);
        #[cfg(feature = "diagnostics")]
        larp_gpu::on_report(report);
    }
}

/// Physical core count of the primary fast/V-Cache CCD when [`Mode::Fast`]
/// actively binds title threads to a subset domain; `None` when unbound.
pub fn primary_core_count() -> Option<usize> {
    topology_plan().map(|plan| plan.primary_cores)
}

/// Total physical core count intersecting the process affinity mask, whether or
/// not thread placement binds a subset domain. Used to cap automatic recording
/// thread counts on smaller single-CCD Intel/AMD CPUs (e.g. 4- or 6-core CPUs).
pub fn available_physical_cores() -> Option<usize> {
    static COUNT: OnceLock<Option<usize>> = OnceLock::new();
    *COUNT.get_or_init(|| {
        let process = host!("kernel32.dll", "GetCurrentProcess": extern "system" fn() -> *mut c_void)();
        let get = host!("kernel32.dll", "GetProcessAffinityMask": extern "system" fn(*mut c_void, *mut usize, *mut usize) -> i32);
        let (mut allowed, mut system) = (0usize, 0usize);
        if get(process, &mut allowed, &mut system) == 0 {
            return None;
        }
        let cores = classed_cores().ok()?;
        let count = physical_cores_in(&cores, allowed as u64);
        (count > 0).then_some(count)
    })
}

/// The active processor split in [`Mode::Fast`], or `None` when nothing is bound.
fn topology_plan() -> Option<TopologyPlan> {
    static PLAN: OnceLock<Option<TopologyPlan>> = OnceLock::new();
    *PLAN.get_or_init(|| if mode() == Mode::Fast { chosen() } else { None })
}

/// The processors the title's threads and the layer's frame threads are
/// bound to in [`Mode::Fast`]; `None` when unbound.
fn bound_to() -> Option<usize> {
    topology_plan().map(|plan| plan.primary as usize)
}

fn chosen() -> Option<TopologyPlan> {
    let process = host!("kernel32.dll", "GetCurrentProcess": extern "system" fn() -> *mut c_void)();
    let get = host!("kernel32.dll", "GetProcessAffinityMask": extern "system" fn(*mut c_void, *mut usize, *mut usize) -> i32);
    let (mut allowed, mut system) = (0usize, 0usize);
    if get(process, &mut allowed, &mut system) == 0 {
        tracing::warn!("thread placement: the host would not say the process's processors; nothing is bound");
        return None;
    }
    let Ok(cores) = classed_cores() else {
        tracing::info!("thread placement: the host does not describe its cores in one group; nothing is bound");
        return None;
    };
    let caches = l3_caches();
    let Some(plan) = plan_topology(&cores, &caches, allowed as u64) else {
        tracing::info!(
            processors = listed(allowed as u64),
            "thread placement: the host's cores are all alike to the process; nothing is bound"
        );
        return None;
    };
    tracing::info!(
        primary = listed(plan.primary),
        primary_cores = plan.primary_cores,
        offload = listed(plan.offload),
        free = listed(plan.allowed),
        "thread placement: title and frame threads bound to primary domain; heavy background workers (pipeline \
         compiles, cache writers/GC, DirectStorage, XMA) offloaded to secondary domain"
    );
    Some(plan)
}

/// Whose a bound thread is.
#[derive(Clone, Copy)]
enum Side {
    Title,
    Layer,
    Background,
}

/// Threads bound so far: title, layer frame threads, background offloaded threads;
/// and binds the host refused.
static BOUND_THREADS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// Binds `thread` to `mask` and records the counter for `side`.
fn bind_mask(thread: *mut c_void, mask: usize, side: Side) {
    let set = host!("kernel32.dll", "SetThreadAffinityMask": extern "system" fn(*mut c_void, usize) -> usize);
    if set(thread, mask) == 0 {
        if BOUND_THREADS[3].fetch_add(1, Relaxed) == 0 {
            tracing::warn!(
                error = %std::io::Error::last_os_error(),
                "thread placement: the host refused to bind a thread; it runs on all of the process's processors"
            );
        }
        return;
    }
    BOUND_THREADS[side as usize].fetch_add(1, Relaxed);
}

/// Binds `thread` to [`bound_to`]'s processors, if any.
fn bind(thread: *mut c_void, side: Side) {
    let Some(mask) = bound_to() else { return };
    bind_mask(thread, mask, side);
}

fn current_thread() -> *mut c_void {
    host!("kernel32.dll", "GetCurrentThread": extern "system" fn() -> *mut c_void)()
}

/// Binds the calling thread, one that runs title code, where the title's
/// threads run (the module's text). Called first by such a thread.
pub fn title_thread() {
    bind(current_thread(), Side::Title);
}

/// [`title_thread`] for a thread of the layer's that does a frame's work
/// (`larp_gpu::on_frame_thread`).
fn frame_thread() {
    bind(current_thread(), Side::Layer);
}

/// Binds the calling background worker thread (pipeline compilation, cache
/// writers/GC, DirectStorage decompression/store, XMA decoding) to the
/// secondary offload domain when present (`allowed & !primary`). No-op on
/// single-CCD CPUs or when unbound.
pub fn background_thread() {
    let Some(plan) = topology_plan() else { return };
    bind_mask(current_thread(), plan.offload as usize, Side::Background);
}

/// Temporarily widens the calling thread to `plan.allowed` during host D3D12
/// device/queue creation so Linux/Proton `vkd3d-proton` / Vulkan driver
/// threads do not inherit a primary-CCD-only mask. Returns the previous mask
/// (or `0` on no-op/failure).
fn driver_init_enter() -> usize {
    let Some(plan) = topology_plan() else { return 0 };
    let set = host!("kernel32.dll", "SetThreadAffinityMask": extern "system" fn(*mut c_void, usize) -> usize);
    set(current_thread(), plan.allowed as usize)
}

/// Restores the calling thread's affinity mask saved by [`driver_init_enter`].
fn driver_init_exit(prev: usize) {
    if prev == 0 {
        return;
    }
    let set = host!("kernel32.dll", "SetThreadAffinityMask": extern "system" fn(*mut c_void, usize) -> usize);
    let _ = set(current_thread(), prev);
}

/// The report's line, when threads were bound since the last one.
#[cfg(feature = "diagnostics")]
fn report() {
    static SAID: Mutex<[u64; 4]> = Mutex::new([0; 4]);
    let now: [u64; 4] = std::array::from_fn(|i| BOUND_THREADS[i].load(Relaxed));
    let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
    if *said == now {
        return;
    }
    *said = now;
    tracing::debug!(
        "thread placement: bound so far: {} title threads, {} frame threads, {} background offloaded threads; \
         {} binds refused",
        now[0],
        now[1],
        now[2],
        now[3]
    );
}

/// `CREATE_SUSPENDED`.
const CREATE_SUSPENDED: u32 = 4;

/// A title image's new thread, bound where the title's threads run (the
/// module's text) before it runs: created suspended, bound, then let go
/// unless the title asked for it suspended.
pub extern "system" fn CreateThread(
    attributes: *const c_void,
    stack: usize,
    start: *const c_void,
    parameter: *mut c_void,
    flags: u32,
    id: *mut u32,
) -> *mut c_void {
    let create = host!("kernel32.dll", "CreateThread": extern "system" fn(*const c_void, usize, *const c_void, *mut c_void, u32, *mut u32) -> *mut c_void);
    if bound_to().is_none() {
        return create(attributes, stack, start, parameter, flags, id);
    }
    let thread = create(attributes, stack, start, parameter, flags | CREATE_SUSPENDED, id);
    if thread.is_null() {
        return thread;
    }
    bind(thread, Side::Title);
    if flags & CREATE_SUSPENDED == 0 {
        host!("kernel32.dll", "ResumeThread": extern "system" fn(*mut c_void) -> u32)(thread);
    }
    thread
}

/// A title image's mask for a thread: in [`Mode::Fast`] not passed on (the
/// module's text; the answer is the mask the thread is taken to have, the
/// better cores); in the other modes the host's call as it is.
pub extern "system" fn SetThreadAffinityMask(thread: *mut c_void, mask: usize) -> usize {
    static SAID: std::sync::Once = std::sync::Once::new();
    match bound_to() {
        Some(bound) => {
            SAID.call_once(|| {
                tracing::debug!(
                    asked = listed(mask as u64),
                    "thread placement: a title image places a thread with SetThreadAffinityMask; not passed on"
                )
            });
            bound
        }
        None => host!("kernel32.dll", "SetThreadAffinityMask": extern "system" fn(*mut c_void, usize) -> usize)(thread, mask),
    }
}

fn host_cores() -> Result<[u64; CONSOLE_PROCESSORS], NoCores> {
    // (efficiency class, the core's processors)
    let found = classed_cores()?;
    // On a host with two kinds of core, the faster kind (the higher class).
    let fastest = found.iter().map(|core| core.0).max().ok_or(NoCores::NotTold)?;
    let mut masks: Vec<u64> = found.iter().filter(|core| core.0 == fastest && core.1 != 0).map(|core| core.1).collect();
    masks.sort_unstable_by_key(|mask| mask.trailing_zeros());
    if masks.len() < CONSOLE_PROCESSORS {
        return Err(NoCores::Few(masks.len()));
    }
    Ok(std::array::from_fn(|k| masks[k]))
}

/// The processors of `mask` as text: "8-12", "0-7, 13".
fn listed(mask: u64) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut n = 0;
    while n < 64 {
        if mask >> n & 1 == 0 {
            n += 1;
            continue;
        }
        let first = n;
        while n < 64 && mask >> n & 1 == 1 {
            n += 1;
        }
        out.push(if n - 1 == first { format!("{first}") } else { format!("{first}-{}", n - 1) });
    }
    out.join(", ")
}

/// What the layer does with a mask the title places a thread with, in
/// [`Mode::Title`].
enum Placed {
    /// A mask of console processors: these host processors.
    Host(u64),
    /// A mask of console processors on a host with no core for each: the
    /// thread is not placed.
    Dropped,
    /// Not console processors (no processor, or one past the console's:
    /// the title's mask of "all", which it makes from the host's own
    /// count): to the host as it is.
    AsItIs,
}

fn placed(mask: u64) -> Placed {
    if mask == 0 || mask >> CONSOLE_PROCESSORS != 0 {
        return Placed::AsItIs;
    }
    match cores() {
        Ok(cores) => Placed::Host(
            (0..CONSOLE_PROCESSORS).filter(|k| mask >> k & 1 == 1).fold(0, |host, k| host | cores[k]),
        ),
        Err(_) => Placed::Dropped,
    }
}

/// Says each mask of console processors the title places threads with once,
/// with what became of it.
fn said(mask: u64, host: Option<u64>, done: bool) {
    static SAID: Mutex<Vec<u64>> = Mutex::new(Vec::new());
    let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
    if said.contains(&mask) {
        return;
    }
    said.push(mask);
    match host {
        Some(host) => tracing::debug!(
            console = listed(mask),
            host = listed(host),
            accepted = done,
            "thread placement: the title places a thread on console processors; it runs on the host's"
        ),
        None => tracing::debug!(console = listed(mask), "thread placement: the title places a thread on console processors; not passed on"),
    }
}

/// The title's placement of a thread: not passed on, or translated from the
/// console's processors to the host's, by the mode (the module's text).
pub extern "system" fn SetThreadGroupAffinity(
    thread: *mut c_void,
    affinity: *const GroupAffinity,
    previous: *mut GroupAffinity,
) -> i32 {
    let set = host!("kernel32.dll", "SetThreadGroupAffinity": extern "system" fn(*mut c_void, *const GroupAffinity, *mut GroupAffinity) -> i32);
    if affinity.is_null() {
        return set(thread, affinity, previous);
    }
    // SAFETY: the title passes a `GROUP_AFFINITY`.
    let asked = unsafe { affinity.read_unaligned() };
    let placed = if mode() == Mode::Title { placed(asked.mask as u64) } else { Placed::Dropped };
    match placed {
        Placed::AsItIs => set(thread, affinity, previous),
        Placed::Host(mask) => {
            // (The group as the title has it: it reads the thread's own
            // first, and the cores are all of group 0.)
            let host = GroupAffinity { mask: mask as usize, ..asked };
            let done = set(thread, &host, previous);
            said(asked.mask as u64, Some(mask), done != 0);
            done
        }
        Placed::Dropped => {
            said(asked.mask as u64, None, true);
            if previous.is_null() {
                return 1;
            }
            // What the thread has, as the call would have told it.
            let get = host!("kernel32.dll", "GetThreadGroupAffinity": extern "system" fn(*mut c_void, *mut GroupAffinity) -> i32);
            get(thread, previous)
        }
    }
}

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "placement",
        dlls: &[
            "kernel32.dll",
            "kernelbase.dll",
            "api-ms-win-core-processtopology-*",
            "api-ms-win-core-processthreads-*",
        ],
        exports: vec![hle_export!(SetThreadGroupAffinity), hle_export!(SetThreadAffinityMask), hle_export!(CreateThread)],
    }
}

#[cfg(test)]
mod tests {
    use super::{TopologyPlan, physical_cores_in, plan_topology};

    fn smt_cores(count: usize, start_bit: usize, class: u8) -> Vec<(u8, u64)> {
        (0..count).map(|i| (class, 0b11u64 << (start_bit + i * 2))).collect()
    }

    #[test]
    fn asymmetric_16core_x3d_isolates_vcache_ccd_and_offloads_to_ccd1() {
        let mut cores = smt_cores(8, 0, 0);
        cores.extend(smt_cores(8, 16, 0));
        let l3 = [(96 << 20, 0x0000_FFFF), (32 << 20, 0xFFFF_0000)];
        let plan = plan_topology(&cores, &l3, 0xFFFF_FFFF).expect("dual-CCD X3D split");
        assert_eq!(
            plan,
            TopologyPlan { primary: 0x0000_FFFF, primary_cores: 8, offload: 0xFFFF_0000, allowed: 0xFFFF_FFFF }
        );
    }

    #[test]
    fn asymmetric_12core_x3d_reports_six_primary_cores() {
        let mut cores = smt_cores(6, 0, 0);
        cores.extend(smt_cores(6, 12, 0));
        let l3 = [(96 << 20, 0x000_FFF), (32 << 20, 0xFFF_000)];
        let plan = plan_topology(&cores, &l3, 0xFFF_FFF).expect("12-core X3D split");
        assert_eq!(
            plan,
            TopologyPlan { primary: 0x000_FFF, primary_cores: 6, offload: 0xFFF_000, allowed: 0xFFF_FFF }
        );
    }

    #[test]
    fn symmetric_dual_ccd_with_six_or_more_cores_isolates_one_domain() {
        let mut cores = smt_cores(8, 0, 0);
        cores.extend(smt_cores(8, 16, 0));
        let l3 = [(32 << 20, 0x0000_FFFF), (32 << 20, 0xFFFF_0000)];
        let plan = plan_topology(&cores, &l3, 0xFFFF_FFFF).expect("symmetric 8+8 CCD split");
        assert_eq!(
            plan,
            TopologyPlan { primary: 0x0000_FFFF, primary_cores: 8, offload: 0xFFFF_0000, allowed: 0xFFFF_FFFF }
        );

        // 6+6 symmetric dual-CCD (e.g., 7900X / 9900X) also isolates CCD0.
        let mut cores_6 = smt_cores(6, 0, 0);
        cores_6.extend(smt_cores(6, 12, 0));
        let l3_6 = [(32 << 20, 0x000_FFF), (32 << 20, 0xFFF_000)];
        let plan_6 = plan_topology(&cores_6, &l3_6, 0xFFF_FFF).expect("symmetric 6+6 CCD split");
        assert_eq!(
            plan_6,
            TopologyPlan { primary: 0x000_FFF, primary_cores: 6, offload: 0xFFF_000, allowed: 0xFFF_FFF }
        );
    }

    #[test]
    fn symmetric_restricted_or_small_secondary_domain_stays_unbound() {
        // 4+4 symmetric CCDs stay unbound.
        let mut cores_4 = smt_cores(4, 0, 0);
        cores_4.extend(smt_cores(4, 8, 0));
        let l3_4 = [(32 << 20, 0x00FF), (32 << 20, 0xFF00)];
        assert_eq!(plan_topology(&cores_4, &l3_4, 0xFFFF), None);

        // 8+1 and 8+4 under restricted process affinity must not cram background workers
        // onto a tiny secondary slice.
        let mut cores_8 = smt_cores(8, 0, 0);
        cores_8.extend(smt_cores(8, 16, 0));
        let l3_8 = [(32 << 20, 0x0000_FFFF), (32 << 20, 0xFFFF_0000)];
        assert_eq!(plan_topology(&cores_8, &l3_8, 0x0001_FFFF), None);
        assert_eq!(plan_topology(&cores_8, &l3_8, 0x00FF_FFFF), None);
    }

    #[test]
    fn duplicate_l3_descriptors_work_while_overlapping_and_split_smt_fall_back() {
        // Exact duplicates keep the largest reported size and still split cleanly.
        let mut dual = smt_cores(8, 0, 0);
        dual.extend(smt_cores(8, 16, 0));
        let dup_l3 = [
            (32 << 20, 0x0000_FFFF),
            (96 << 20, 0x0000_FFFF),
            (32 << 20, 0xFFFF_0000),
            (32 << 20, 0xFFFF_0000),
        ];
        let plan = plan_topology(&dual, &dup_l3, 0xFFFF_FFFF).expect("deduplicated X3D split");
        assert_eq!(plan.primary, 0x0000_FFFF);
        assert_eq!(plan.offload, 0xFFFF_0000);

        // Partially overlapping L3 descriptors across 8 SMT cores must not manufacture a split.
        let single_8 = smt_cores(8, 0, 0);
        let overlap_l3 = [(32 << 20, 0x0FFF), (32 << 20, 0xFFF0)];
        assert_eq!(plan_topology(&single_8, &overlap_l3, 0xFFFF), None);

        // L3 descriptors that split an SMT core's two sibling threads must be rejected,
        // falling back to `fast` (None on uniform cores; P-cores on hybrid CPUs).
        let split_smt_l3 = [(96 << 20, 0x0001), (32 << 20, 0xFFFE)];
        assert_eq!(plan_topology(&single_8, &split_smt_l3, 0xFFFF), None);

        let mut hybrid = smt_cores(8, 0, 1);
        hybrid.extend((16..24).map(|b| (0u8, 1u64 << b)));
        let hybrid_plan = plan_topology(&hybrid, &split_smt_l3, 0x00FF_FFFF).expect("hybrid split-SMT fallback");
        assert_eq!(hybrid_plan.primary, 0x0000_FFFF);
        assert_eq!(hybrid_plan.offload, 0x00FF_0000);

        // Hybrid CPUs also preserve P-core placement and E-core offload under duplicate
        // and partially overlapping L3 descriptors.
        let hybrid_dup_l3 = [(36 << 20, 0x00FF_FFFF), (36 << 20, 0x00FF_FFFF)];
        let hybrid_dup = plan_topology(&hybrid, &hybrid_dup_l3, 0x00FF_FFFF).expect("hybrid dup L3");
        assert_eq!(hybrid_dup.primary, 0x0000_FFFF);
        assert_eq!(hybrid_dup.offload, 0x00FF_0000);

        let hybrid_overlap_l3 = [(36 << 20, 0x0FFF), (36 << 20, 0xFFF0)];
        let hybrid_overlap = plan_topology(&hybrid, &hybrid_overlap_l3, 0x00FF_FFFF).expect("hybrid overlap fallback");
        assert_eq!(hybrid_overlap.primary, 0x0000_FFFF);
        assert_eq!(hybrid_overlap.offload, 0x00FF_0000);
    }

    #[test]
    fn incomplete_l3_coverage_falls_back_to_fast_cores() {
        // 16 uniform SMT cores with allowed = 0x0001_FFFF but L3 reported only for CCD0:
        // must not manufacture a 1-thread offload domain.
        let mut uniform_16 = smt_cores(8, 0, 0);
        uniform_16.extend(smt_cores(8, 16, 0));
        let partial_l3 = [(32 << 20, 0x0000_FFFF)];
        assert_eq!(plan_topology(&uniform_16, &partial_l3, 0x0001_FFFF), None);

        // Hybrid P+E with incomplete L3 coverage over P-cores falls back cleanly to all
        // allowed P-cores as primary and E-cores as offload.
        let mut hybrid = smt_cores(8, 0, 1);
        hybrid.extend((16..24).map(|b| (0u8, 1u64 << b)));
        let partial_p_l3 = [(36 << 20, 0x0000_00FF)];
        let plan = plan_topology(&hybrid, &partial_p_l3, 0x00FF_FFFF).expect("hybrid incomplete-L3 fallback");
        assert_eq!(
            plan,
            TopologyPlan { primary: 0x0000_FFFF, primary_cores: 8, offload: 0x00FF_0000, allowed: 0x00FF_FFFF }
        );
    }

    #[test]
    fn hybrid_p_and_e_cores_offload_background_to_e_cores() {
        let mut cores = smt_cores(8, 0, 1);
        cores.extend((16..24).map(|b| (0u8, 1u64 << b)));
        let l3 = [(36 << 20, 0x00FF_FFFF)];
        let plan = plan_topology(&cores, &l3, 0x00FF_FFFF).expect("hybrid P+E split");
        assert_eq!(
            plan,
            TopologyPlan { primary: 0x0000_FFFF, primary_cores: 8, offload: 0x00FF_0000, allowed: 0x00FF_FFFF }
        );
    }

    #[test]
    fn single_ccd_and_already_pinned_process_are_noop() {
        let cores = smt_cores(8, 0, 0);
        let l3 = [(96 << 20, 0xFFFF)];
        assert_eq!(plan_topology(&cores, &l3, 0xFFFF), None);

        // Dual-CCD X3D, but process affinity was already restricted to CCD0 externally.
        let mut dual = smt_cores(8, 0, 0);
        dual.extend(smt_cores(8, 16, 0));
        let dual_l3 = [(96 << 20, 0x0000_FFFF), (32 << 20, 0xFFFF_0000)];
        assert_eq!(plan_topology(&dual, &dual_l3, 0x0000_FFFF), None);
    }

    #[test]
    fn small_primary_or_tiny_offload_domains_stay_unbound_across_all_modes() {
        // Intel 2P+8E laptop CPU must not pin all title threads onto 2 P-cores.
        let mut laptop_2p8e = smt_cores(2, 0, 1);
        laptop_2p8e.extend((4..12).map(|b| (0u8, 1u64 << b)));
        let laptop_l3 = [(12 << 20, 0x0FFF)];
        assert_eq!(plan_topology(&laptop_2p8e, &laptop_l3, 0x0FFF), None);
        assert_eq!(physical_cores_in(&laptop_2p8e, 0x0FFF), 10);

        // Intel 4P+8E hybrid CPU has enough primary P-cores (4) and E-core offload threads (8).
        let mut hybrid_4p8e = smt_cores(4, 0, 1);
        hybrid_4p8e.extend((8..16).map(|b| (0u8, 1u64 << b)));
        let hybrid_4p_l3 = [(24 << 20, 0xFFFF)];
        let plan_4p = plan_topology(&hybrid_4p8e, &hybrid_4p_l3, 0xFFFF).expect("4P+8E split");
        assert_eq!(plan_4p.primary_cores, 4);
        assert_eq!(plan_4p.primary, 0x00FF);
        assert_eq!(plan_4p.offload, 0xFF00);

        // Asymmetric X3D restricted to only 2 V-Cache cores + 8 freq cores must stay unbound.
        let mut dual = smt_cores(8, 0, 0);
        dual.extend(smt_cores(8, 16, 0));
        let dual_l3 = [(96 << 20, 0x0000_FFFF), (32 << 20, 0xFFFF_0000)];
        assert_eq!(plan_topology(&dual, &dual_l3, 0xFFFF_000F), None);

        // Asymmetric X3D restricted to 8 V-Cache cores + only 1 offload logical thread must stay unbound.
        assert_eq!(plan_topology(&dual, &dual_l3, 0x0001_FFFF), None);

        // Single-CCD 6-core SMT CPU reports 6 physical cores for unbound worker capping.
        let single_6 = smt_cores(6, 0, 0);
        assert_eq!(physical_cores_in(&single_6, 0x0FFF), 6);
        assert_eq!(physical_cores_in(&single_6, 0x00FF), 4);
    }
}
