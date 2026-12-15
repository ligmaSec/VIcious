//! Compiled host pipelines kept on disk, one cached blob each.
//!
//! Each host pipeline's own cache, `GetCachedBlob`, is kept in a file of
//! its own, named by a hash of all that its host description holds
//! ([`name`]: kind, root signature, the translated shaders' code, which
//! changes when a translation does, and the graphics state), and handed
//! back at creation as `D3D12_CACHED_PIPELINE_STATE`. A pipeline is
//! written once, when it is made, and nothing written is written again.
//!
//! The host's pipeline library, which this replaced, is written whole at
//! every save: 5.35 GB with the pipelines of earlier translations in it,
//! over 79 s under Proton, and a run that ended before a save did lost all
//! it had compiled (two runs compiled the same 2,500 one after
//! the other).
//!
//! - An entry is `blobs/<first two hex digits>/<the rest>` beside the
//!   library's file: a header of ours (a tag, the blob's length and a hash
//!   of it), then the host's blob. A file that is short, of another tag or
//!   whose hash does not match is counted as damaged and taken as absent.
//! - Entries are written once, by one writer thread below normal priority
//!   fed by a channel, to a temporary name and renamed when complete: a
//!   file under an entry's name is always whole. The one lock shared with
//!   creation is the map of blobs still queued, held for a lookup, an
//!   insert or a removal and never over a disk call. What the queue holds
//!   when the process is killed is lost and compiled again by the next run.
//! - The host refuses a blob of another adapter, driver or vkd3d-proton
//!   build (`D3D12_ERROR_ADAPTER_NOT_FOUND`, `D3D12_ERROR_DRIVER_VERSION_MISMATCH`,
//!   also for a blob it finds damaged) or of another description
//!   (`E_INVALIDARG`): vkd3d-proton's `d3d12_cached_pipeline_state_validate`.
//!   The pipeline is then created without it, the code counted, and the
//!   entry replaced.
//!   Under vkd3d-proton each such host has a folder of its own
//!   ([`vkd3d_host`]), so only a blob it finds damaged is refused there.
//! - Under vkd3d-proton a pipeline made without a library has a
//!   `VkPipelineCache` of its own, and its blob holds that cache's data and
//!   the pipeline's SPIR-V, while vkd3d-proton keeps no cache of its own
//!   ([`prepare_host`]); with its own cache a blob holds no driver data.
//! - The list of the title's creations (`created`) is appended to by the
//!   writer (at most every 20 s, from the sweep), and at the end.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_DEVICE_HUNG, DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET,
    DXGI_ERROR_DRIVER_INTERNAL_ERROR,
};
use windows::core::{Error, HRESULT};

/// The cache's folder for pipelines: the entries in `blobs/` under it, the
/// lists of the title's creations (`super::created`) beside them.
static DIR: OnceLock<PathBuf> = OnceLock::new();

/// Keeps compiled pipelines and the lists of the title's creations in
/// `dir` from now on; `build` identifies the executable.
pub fn use_pipeline_cache(dir: PathBuf, build: &str) {
    let dir = std::path::absolute(&dir).unwrap_or(dir);
    let _ = DIR.set(dir);
    super::cache_gc::init(build);
}

/// The folder they are kept in, if any.
pub(crate) fn dir() -> Option<&'static PathBuf> {
    DIR.get()
}

/// The entries' folder: one of its own with the GPU capture library in
/// the process, which the host takes no other run's pipelines with
/// (`crate::pix`), and under vkd3d-proton one for each host the blobs are
/// made for ([`vkd3d_host`]).
fn entries() -> Option<PathBuf> {
    static ENTRIES: OnceLock<PathBuf> = OnceLock::new();
    let dir = DIR.get()?;
    Some(
        ENTRIES
            .get_or_init(|| {
                let path = if crate::pix::capturing() {
                    dir.join("blobs-pix")
                } else if let Some(host) = vkd3d_host() {
                    dir.join(format!("blobs-{host}"))
                } else {
                    dir.join("blobs")
                };
                super::cache_gc::acquire_entries_lease(dir, &path);
                path
            })
            .clone(),
    )
}

/// The entries' folder, for the sweep that removes what this build does
/// not name (`super::cache_gc`).
pub(crate) fn entries_dir() -> Option<PathBuf> {
    entries()
}

/// Whether the writer still has an entry with this name: the sweep keeps
/// it even if it is not on disk yet.
pub(crate) fn queued(name: &str) -> bool {
    QUEUED.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|queued| queued.contains_key(name))
}

/// Under vkd3d-proton, what it takes a cached blob by, as 16 hex digits:
/// a hash of the blob header's version, vendor and device, its build, its
/// shader interface key and the driver's cache UUID
/// (`struct vkd3d_pipeline_blob`, `d3d12_cached_pipeline_state_validate`:
/// a blob that differs in one of them is refused), read from the blob of
/// a pipeline of our own (`crate::indirect::own_pipeline`). `None` on
/// Windows, where a blob's layout is the driver's own, and if that
/// pipeline or its blob is not to be had.
///
/// The entries of each such host are in a folder of their own, so a run
/// of one neither is refused the other's nor writes its own over them:
/// the interface key differs by `VKD3D_CONFIG` (`fault`,
/// `descriptor_qa_checks`) and by the extensions left to vkd3d-proton
/// (`VKD3D_DISABLE_EXTENSIONS`), the UUID by driver version. In one folder,
/// 818 compute pipelines of one run were refused the blobs an earlier run
/// of another interface key had written under their names, and compiled
/// for 5 s each at the load.
fn vkd3d_host() -> Option<&'static str> {
    static HOST: OnceLock<Option<String>> = OnceLock::new();
    HOST.get_or_init(|| {
        if !crate::host::on_wine() {
            return None;
        }
        let Some(pso) = crate::indirect::own_pipeline() else {
            tracing::warn!("pipeline blobs: no pipeline of ours to read the host from, the entries are in `blobs`");
            return None;
        };
        // SAFETY: a live pipeline; the header is copied out before the blob is let go.
        let header = unsafe { pso.GetCachedBlob() }.ok().and_then(|blob| {
            // SAFETY: the blob's own bytes, alive until it is released.
            let bytes =
                unsafe { std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize()) };
            // Version, vendor, device (12 bytes), a checksum of the
            // contents (4), then build, interface key and UUID (32).
            (bytes.len() >= 48).then(|| [&bytes[..12], &bytes[16..48]].concat())
        });
        let Some(header) = header else {
            tracing::warn!("pipeline blobs: no cached blob of our own pipeline to read the host from, the entries are in `blobs`");
            return None;
        };
        // FNV-1a, 64 bits.
        let hash = header.iter().fold(0xcbf2_9ce4_8422_2325_u64, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3));
        let word = |at: usize| u64::from_le_bytes(header[at..at + 8].try_into().unwrap_or_default());
        let host = format!("{hash:016x}");
        tracing::info!(
            folder = %format!("blobs-{host}"),
            build = %format!("{:x}", word(12)),
            interface_key = %format!("{:x}", word(20)),
            cache_uuid = %header[28..44].iter().map(|b| format!("{b:02x}")).collect::<String>(),
            "pipeline blobs: this host's entries (vkd3d-proton's build, its shader interface key and the driver's cache UUID)"
        );
        Some(host)
    })
    .as_deref()
}

/// Appends the title's creations the list on disk lacks
/// (`super::created::save`), flushes the warm pipeline manifest if it
/// changed (`super::manifest::flush`), and says so. Returns `true` when
/// creations had nothing pending or saved durably.
fn save_created() -> bool {
    let saved = match super::created::save() {
        Some(Ok((new, listed))) => {
            if new > 0 {
                tracing::debug!(new, listed, "pipeline creations: listed for the next start");
            }
            true
        }
        Some(Err(e)) if e.kind() == std::io::ErrorKind::WouldBlock => {
            static BUSY: std::sync::Once = std::sync::Once::new();
            BUSY.call_once(|| tracing::warn!("pipeline creations: cache writer busy, deferring this run's saves"));
            false
        }
        Some(Err(e)) => {
            tracing::warn!(error = %e, "pipeline creations: the list for the next start is not saved");
            false
        }
        None => true,
    };
    match super::manifest::flush() {
        Some(Ok(entries)) => tracing::debug!(entries, "pipeline warm manifest: saved for the next start"),
        Some(Err(e)) => tracing::warn!(error = %e, "pipeline warm manifest: not saved"),
        None => {}
    }
    super::sampler_pin::flush();
    saved
}

/// The option of vkd3d-proton's `VKD3D_CONFIG` that has it keep compiled
/// pipelines in the application's library.
const APP_CACHE: &str = "pipeline_library_app_cache";

/// Called before the host device is made: under Wine (vkd3d-proton), with
/// pipelines kept on disk, asks vkd3d-proton to keep no cache of its own,
/// so that a pipeline's cached blob holds what it is made from.
///
/// vkd3d-proton keeps a shader cache of its own (`vkd3d-proton.cache` in
/// the working folder) and then gives the application a library of names
/// only: it enforces `global_pipeline_cache` (`device_workarounds.c`,
/// "shader_cache is used, global_pipeline_cache is enforced"), with which
/// `CreatePipelineLibrary` stores neither the SPIR-V nor the driver's
/// compiled pipeline (`d3d12_device_CreatePipelineLibrary`). Its own cache
/// on an NVIDIA card holds shader module identifiers only (2,407 entries of
/// 200 bytes in one), which answer only while the driver's cache
/// still has the pipeline; else the DXIL is converted and compiled again.
/// Measured offline under Proton on the RTX 5090 with the driver's cache
/// off, 11 compute pipelines, made by one process and loaded by the next:
/// as before, a library of 1,816 bytes and every load as slow as a compile
/// (1.7-2.6 s for the 300 KB programs); with this option, 4.2 MB and each
/// load 1-23 ms. A pipeline made without a library then has a
/// `VkPipelineCache` of its own, and its cached blob holds that cache's
/// data and the pipeline's SPIR-V (`vkd3d_serialize_pipeline_state`).
/// vkd3d-proton reads `VKD3D_CONFIG` once, when the first
/// device is made, from this process's environment.
pub(crate) fn prepare_host() {
    if DIR.get().is_none() || !crate::host::on_wine() {
        return;
    }
    let config = std::env::var("VKD3D_CONFIG").unwrap_or_default();
    if config.split([',', ';']).any(|o| o.trim() == APP_CACHE) {
        return;
    }
    let config = if config.trim().is_empty() { APP_CACHE.to_owned() } else { format!("{config},{APP_CACHE}") };
    // SAFETY: on Windows the standard library sets the variable under its
    // own lock with SetEnvironmentVariableW, which is safe to call while
    // other threads run; nothing holds a pointer into the environment.
    unsafe { std::env::set_var("VKD3D_CONFIG", &config) };
    tracing::info!(
        config,
        "vkd3d-proton: keeps compiled pipelines in their cached blobs, not in a cache of its own"
    );
}

/// Host pipelines made, and created from their blobs, since the start.
pub(crate) static MADE: AtomicU64 = AtomicU64::new(0);
pub(crate) static LOADED: AtomicU64 = AtomicU64::new(0);

/// The pipeline creations running now: thread, what (load, make), the
/// pipeline, and since when (`crate::host::now_us`).
static CALLS: Mutex<Vec<(u32, &'static str, String, u64)>> = Mutex::new(Vec::new());

/// Fixed-size, destructor-free (`Copy`) per-thread snapshot of the active host
/// pipeline creation call. Storing plain `Cell` bytes with no `Drop` guarantees
/// `const` TLS with zero destructor registration, zero locks, and zero heap
/// allocation when read inside a Windows exception handler.
const CRASH_NOTE_CAP: usize = 256;

#[derive(Clone, Copy)]
struct CrashNoteBuf {
    len: usize,
    buf: [u8; CRASH_NOTE_CAP],
}

const _: () = assert!(!std::mem::needs_drop::<CrashNoteBuf>());

impl CrashNoteBuf {
    const EMPTY: Self = Self {
        len: 0,
        buf: [0; CRASH_NOTE_CAP],
    };

    fn from_str(text: &str) -> Self {
        let bytes = text.as_bytes();
        let mut len = bytes.len().min(CRASH_NOTE_CAP);
        while len > 0 && !text.is_char_boundary(len) {
            len -= 1;
        }
        let mut buf = [0u8; CRASH_NOTE_CAP];
        buf[..len].copy_from_slice(&bytes[..len]);
        Self { len, buf }
    }

    fn copy_into(&self, dst: &mut [u8]) -> usize {
        let mut n = self.len.min(dst.len());
        if let Ok(text) = std::str::from_utf8(&self.buf[..self.len]) {
            while n > 0 && !text.is_char_boundary(n) {
                n -= 1;
            }
        }
        dst[..n].copy_from_slice(&self.buf[..n]);
        n
    }
}

thread_local! {
    /// The pipeline this thread is making (its shaders), for [`CALLS`].
    static LABEL: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
    /// The host driver pipeline creation call currently executing on this
    /// thread (`"active pipeline: make compute <name> <label>"`), cleared when
    /// [`Call`] drops. Destructor-free (`const` + `Cell<Copy>`) so reading it
    /// from a Windows exception handler never registers a TLS destructor,
    /// acquires a lock, or allocates on the heap.
    static ACTIVE_CALL: std::cell::Cell<CrashNoteBuf> = const { std::cell::Cell::new(CrashNoteBuf::EMPTY) };
}

/// Names the pipeline this thread makes next: its shaders.
pub(crate) fn label(text: String) {
    LABEL.with(|l| *l.borrow_mut() = text);
}

/// The pipeline this thread is making ([`label`]).
fn label_now() -> String {
    LABEL.with(|l| l.borrow().clone())
}

/// Copies the host driver pipeline call currently executing on the calling
/// thread into `out` as UTF-8, returning the byte count written (0 if idle).
/// Destructor-free, lock-free, and zero-allocation for crash handlers
/// (`larp_loader::set_crash_note`).
pub(super) fn crash_note(out: &mut [u8]) -> usize {
    ACTIVE_CALL.try_with(|c| c.get().copy_into(out)).unwrap_or(0)
}

/// A creation of this thread, listed in [`CALLS`] and [`ACTIVE_CALL`] until dropped.
struct Call {
    thread: u32,
    since: u64,
    prev_active: CrashNoteBuf,
    #[allow(dead_code)]
    zone: larp_tracy::Zone,
}

fn call(what: &'static str, kind: &str, name: &str) -> Call {
    let (thread, since) = (crate::host::thread_id(), crate::host::now_us());
    let label = LABEL.with(|l| l.borrow().clone());
    let zone = larp_tracy::Zone::at(match what {
        "load" => larp_tracy::location!("pipeline: load"),
        _ => larp_tracy::location!("pipeline: create"),
    });
    zone.text(format_args!("{label}"));
    let snapshot = CrashNoteBuf::from_str(&format!("active pipeline: {what} {kind} {name} {label}"));
    let prev_active = ACTIVE_CALL.with(|c| c.replace(snapshot));
    CALLS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push((thread, what, format!("{name} {label}"), since));
    Call {
        thread,
        since,
        prev_active,
        zone,
    }
}

impl Drop for Call {
    fn drop(&mut self) {
        let _ = ACTIVE_CALL.try_with(|c| c.set(self.prev_active));
        CALLS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|c| (c.0, c.3) != (self.thread, self.since));
    }
}

/// For the report when the host device is removed: the pipeline creations
/// running at that moment.
pub(crate) fn removal_note() -> String {
    use std::fmt::Write;
    let now = crate::host::now_us();
    let mut text = String::from("pipelines: ");
    let calls = CALLS.lock().unwrap_or_else(|e| e.into_inner());
    if calls.is_empty() {
        text.push_str("no creation running");
    }
    for (i, (thread, what, name, since)) in calls.iter().enumerate() {
        let _ = write!(
            text,
            "{}{what} of {name} running for {:.1} ms on thread {thread}",
            if i == 0 { "" } else { ", " },
            now.saturating_sub(*since) as f64 / 1000.0
        );
    }
    text
}

/// A pipeline's name on disk: the hash of what its host
/// description holds.
pub(crate) fn name(kind: &str, root: &[u8], code: &[&[u8]], state: &str) -> String {
    let mut h = blake3::Hasher::new();
    for part in [kind.as_bytes(), root].into_iter().chain(code.iter().copied()).chain([state.as_bytes()]) {
        h.update(&(part.len() as u64).to_le_bytes());
        h.update(part);
    }
    h.finalize().to_hex()[..32].to_owned()
}

/// The entry's file for the pipeline named `name` ([`name`], 32 hex
/// digits).
pub(crate) fn path_of(dir: &Path, name: &str) -> PathBuf {
    let split = name.len().min(2);
    dir.join(&name[..split]).join(&name[split..])
}

/// A unique temporary file beside `path`, so concurrent writers never contend
/// on the same temporary name.
pub(crate) fn temp_path_of(path: &Path) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    path.with_extension(format!("{}-{}.tmp", std::process::id(), NEXT.fetch_add(1, Relaxed)))
}

/// An entry's header: [`TAG`], the blob's length (u64, little-endian) and
/// the first 16 bytes of its blake3 hash; the blob follows.
const TAG: &[u8; 8] = b"VICBLOB1";
const HEADER: usize = 8 + 8 + 16;

fn header(blob: &[u8]) -> [u8; HEADER] {
    let mut header = [0u8; HEADER];
    header[..8].copy_from_slice(TAG);
    header[8..16].copy_from_slice(&(blob.len() as u64).to_le_bytes());
    header[16..].copy_from_slice(&blake3::hash(blob).as_bytes()[..16]);
    header
}

thread_local! {
    /// This thread makes a pipeline only for its blob ([`unless_on_disk`]),
    /// and whether [`pipeline`] passed one over because it had one.
    static WARMING: std::cell::Cell<(bool, bool)> = const { std::cell::Cell::new((false, false)) };
    /// The name of the pipeline [`pipeline`] was last asked for on this
    /// thread ([`take_last_name`]).
    static LAST_NAME: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// The name of the pipeline [`pipeline`] was last asked for on this thread,
/// made, loaded, or passed over, taken (so `None` until asked for another):
/// what `super::manifest` keeps against a title pipeline's key.
pub(crate) fn take_last_name() -> Option<String> {
    LAST_NAME.with(|name| name.borrow_mut().take())
}

/// `make`'s result and whether it was passed over: with `warming`, a
/// graphics or mesh pipeline [`pipeline`] is asked for on this thread
/// meanwhile is not created if its entry is on disk or queued for the
/// writer ([`on_disk`]); `make` then sees the creation fail, and says
/// nothing of it ([`passed_over`]). For a pipeline made at the menu for
/// its blob alone (`super::make`): at a start after the first, every one.
pub(crate) fn unless_on_disk<T>(warming: bool, make: impl FnOnce() -> T) -> (T, bool) {
    /// Clears this thread's state when `make` returns or unwinds (a panic
    /// caught by `super::make` must not leave the next pipeline warming).
    struct Clear;
    impl Drop for Clear {
        fn drop(&mut self) {
            WARMING.set((false, false));
        }
    }
    WARMING.set((warming, false));
    let clear = Clear;
    let made = make();
    let (_, passed) = WARMING.get();
    drop(clear);
    (made, passed)
}

#[cfg(test)]
#[test]
fn a_panic_while_warming_leaves_the_thread_not_warming() {
    let unwound = std::panic::catch_unwind(|| unless_on_disk(true, || panic!("a pipeline build panics (test)")));
    assert!(unwound.is_err());
    assert_eq!(WARMING.get(), (false, false));
    assert_eq!(unless_on_disk(false, || 7), (7, false));
}

/// Whether [`pipeline`] passed over the creation it was last asked for on
/// this thread ([`unless_on_disk`]): not a failure, and not to be tried
/// another way.
pub(crate) fn passed_over() -> bool {
    WARMING.get().1
}

/// Whether the entry named `name` is queued for the writer or on disk at
/// its full header's length (a damaged one is found when it is read).
pub(crate) fn on_disk(name: &str) -> bool {
    if QUEUED.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|q| q.contains_key(name)) {
        return true;
    }
    let Some(dir) = entries() else { return false };
    let path = path_of(&dir, name);
    if !path.parent().is_some_and(super::cache_gc::is_safe_dir) {
        return false;
    }
    let Ok(meta) = std::fs::symlink_metadata(&path) else { return false };
    if !meta.is_file() || super::cache_gc::is_reparse_or_symlink(&meta) || meta.len() <= HEADER as u64 {
        return false;
    }
    // Reject torn entries without reading the whole driver blob at startup.
    // read() checks the payload digest on use (also in manifest verify mode).
    use std::io::Read;
    let mut header = [0; HEADER];
    std::fs::File::open(path).and_then(|mut file| file.read_exact(&mut header)).is_ok()
        && &header[..8] == TAG
        && u64::from_le_bytes(header[8..16].try_into().unwrap()) == meta.len() - HEADER as u64
}

/// What [`read`] found for a pipeline.
enum Found {
    /// The host's blob.
    Blob(Arc<[u8]>),
    /// No entry.
    Absent,
    /// An entry that is short, of another tag or whose hash does not match.
    Damaged,
}

/// The entry named `name`: still in the writer's queue, or on disk.
fn read(name: &str) -> Found {
    if let Some(blob) = QUEUED.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|q| q.get(name)) {
        return Found::Blob(blob.clone());
    }
    let Some(dir) = entries() else { return Found::Absent };
    let _zone = larp_tracy::zone!("pipeline blob: read");
    let began = Instant::now();
    let bytes = std::fs::read(path_of(&dir, name));
    let found = match bytes {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Found::Absent,
        Err(_) => Found::Damaged,
        Ok(bytes) => {
            let whole = bytes.len() >= HEADER
                && &bytes[..8] == TAG
                && u64::from_le_bytes(bytes[8..16].try_into().unwrap_or_default()) == (bytes.len() - HEADER) as u64
                && bytes[16..HEADER] == blake3::hash(&bytes[HEADER..]).as_bytes()[..16];
            if whole { Found::Blob(Arc::from(&bytes[HEADER..])) } else { Found::Damaged }
        }
    };
    COUNTS.read.add(began.elapsed());
    found
}

/// A time measured many times: how many, the total and the longest, in
/// microseconds.
struct Timed([AtomicU64; 3]);

impl Timed {
    const fn new() -> Timed {
        Timed([const { AtomicU64::new(0) }; 3])
    }

    fn add(&self, took: Duration) {
        let us = took.as_micros() as u64;
        self.0[0].fetch_add(1, Relaxed);
        self.0[1].fetch_add(us, Relaxed);
        self.0[2].fetch_max(us, Relaxed);
    }

    fn n(&self) -> u64 {
        self.0[0].load(Relaxed)
    }

    /// "<n> in <total> ms, longest <longest> ms".
    fn text(&self) -> String {
        let ms = |i: usize| self.0[i].load(Relaxed) as f64 / 1e3;
        format!("{} in {:.1} ms, longest {:.1} ms", self.n(), ms(1), ms(2))
    }
}

/// The kinds of pipeline [`pipeline`] is given.
const KINDS: [&str; 3] = ["compute", "graphics", "mesh"];

struct Counts {
    /// Pipelines whose entry was not on disk, was damaged, or was refused
    /// by the host (and created without it).
    absent: AtomicU64,
    damaged: AtomicU64,
    /// Entries written, and their bytes (header included); writes that
    /// failed; `GetCachedBlob` calls that failed.
    written: AtomicU64,
    written_bytes: AtomicU64,
    write_failed: AtomicU64,
    blob_failed: AtomicU64,
    /// Entries in the writer's queue now, and the most at once; peak queued
    /// blob bytes and backpressure waits.
    queue: AtomicU64,
    queue_peak: AtomicU64,
    queue_bytes_peak: AtomicU64,
    queue_waits: AtomicU64,
    write: Timed,
    get_blob: Timed,
    read: Timed,
    /// Creation by kind ([`KINDS`]): with a blob (accepted), and without.
    with_blob: [Timed; 3],
    without: [Timed; 3],
    /// The bytes of the blobs pipelines were created with, by kind: what a
    /// pipeline kept alive holds on the host's side is about its blob.
    blob_bytes: [AtomicU64; 3],
}

static COUNTS: Counts = Counts {
    absent: AtomicU64::new(0),
    damaged: AtomicU64::new(0),
    written: AtomicU64::new(0),
    written_bytes: AtomicU64::new(0),
    write_failed: AtomicU64::new(0),
    blob_failed: AtomicU64::new(0),
    queue: AtomicU64::new(0),
    queue_peak: AtomicU64::new(0),
    queue_bytes_peak: AtomicU64::new(0),
    queue_waits: AtomicU64::new(0),
    write: Timed::new(),
    get_blob: Timed::new(),
    read: Timed::new(),
    with_blob: [const { Timed::new() }; 3],
    without: [const { Timed::new() }; 3],
    blob_bytes: [const { AtomicU64::new(0) }; 3],
};

/// Blobs the host refused at creation, by result code.
static REFUSED: Mutex<BTreeMap<i32, u64>> = Mutex::new(BTreeMap::new());

/// Pipelines not created because their entry was there ([`unless_on_disk`]).
pub(crate) static PASSED_OVER: AtomicU64 = AtomicU64::new(0);

/// Blobs handed to the writer and not on disk yet, by name: a second
/// pipeline of the same name meanwhile is given this one.
static QUEUED: Mutex<Option<HashMap<String, Arc<[u8]>>>> = Mutex::new(None);

/// Errors that make further pipeline creation attempts on the same device futile.
pub(super) fn device_lost(code: HRESULT) -> bool {
    matches!(
        code,
        DXGI_ERROR_DEVICE_HUNG
            | DXGI_ERROR_DEVICE_REMOVED
            | DXGI_ERROR_DEVICE_RESET
            | DXGI_ERROR_DRIVER_INTERNAL_ERROR
    )
}

/// Result of classifying a pipeline creation error against device removal state.
#[derive(Debug)]
struct CreationError {
    error: Error,
    device_removed: bool,
}

/// D3D12 can return a generic error from creation after removing its device.
/// A healthy device returns `S_OK` from `GetDeviceRemovedReason`; any failed
/// removal query (including `DXGI_ERROR_INVALID_CALL` under vkd3d-proton)
/// confirms device removal so retries stop.
fn creation_failure(
    error: Error,
    removed_reason: impl FnOnce() -> windows::core::Result<()>,
) -> CreationError {
    if device_lost(error.code()) {
        return CreationError { error, device_removed: true };
    }
    match removed_reason() {
        Ok(()) => CreationError { error, device_removed: false },
        Err(reason) => CreationError { error: reason, device_removed: true },
    }
}

/// Attempts cached pipeline creation first; refuses to retry when the device is lost.
fn run_cached_or_fresh<T>(
    cached: Option<&[u8]>,
    mut try_cached: impl FnMut(&[u8]) -> Result<T, CreationError>,
    mut on_refused: impl FnMut(&Error),
    mut try_fresh: impl FnMut() -> Result<T, CreationError>,
) -> windows::core::Result<(T, bool)> {
    if let Some(blob) = cached {
        match try_cached(blob) {
            Ok(pso) => return Ok((pso, true)),
            Err(failure) if failure.device_removed => return Err(failure.error),
            Err(failure) => on_refused(&failure.error),
        }
    }
    try_fresh().map(|pso| (pso, false)).map_err(|failure| failure.error)
}

/// The pipeline named `name`, of `kind`: by `create` with its cached blob
/// if there is one, else (or if the host refuses the blob) by `create(None)`,
/// its blob then queued for the writer. Returned at once in every case.
pub(crate) fn pipeline(
    device: &ID3D12Device,
    name: &str,
    kind: &str,
    create: impl Fn(Option<&[u8]>) -> windows::core::Result<ID3D12PipelineState>,
) -> windows::core::Result<ID3D12PipelineState> {
    LAST_NAME.with(|last| *last.borrow_mut() = Some(name.to_owned()));
    super::cache_gc::note(name);
    if WARMING.get().0 && kind != "compute" && on_disk(name) {
        WARMING.set((true, true));
        PASSED_OVER.fetch_add(1, Relaxed);
        return Err(windows::core::Error::from(windows::Win32::Foundation::E_ABORT));
    }
    let kind_name = kind;
    let kind = KINDS.iter().position(|&k| k == kind).unwrap_or(KINDS.len() - 1);
    let began = Instant::now();
    let create = |blob: Option<&[u8]>| {
        // SAFETY: reads the status of the device that just rejected creation.
        create(blob).map_err(|error| creation_failure(error, || unsafe { device.GetDeviceRemovedReason() }))
    };
    let (blob, mut found, mut replace) = match read(name) {
        Found::Blob(blob) => (Some(blob), String::new(), false),
        Found::Absent => {
            COUNTS.absent.fetch_add(1, Relaxed);
            (None, "no blob".to_owned(), false)
        }
        Found::Damaged => {
            COUNTS.damaged.fetch_add(1, Relaxed);
            (None, "its blob damaged".to_owned(), true)
        }
    };
    let (pso, loaded_from_blob) = run_cached_or_fresh(
        blob.as_deref(),
        |bytes| {
            let created = Instant::now();
            let pso = {
                let _call = call("load", kind_name, name);
                create(Some(bytes))?
            };
            COUNTS.with_blob[kind].add(created.elapsed());
            COUNTS.blob_bytes[kind].fetch_add(bytes.len() as u64, Relaxed);
            LOADED.fetch_add(1, Relaxed);
            crate::host::trail(|| {
                format!(
                    "pipeline blobs: created {} from its blob in {:.1} ms",
                    label_now(),
                    began.elapsed().as_secs_f64() * 1e3
                )
            });
            Ok(pso)
        },
        |e| {
            let first = {
                let mut refused = REFUSED.lock().unwrap_or_else(|e| e.into_inner());
                let first = refused.is_empty();
                *refused.entry(e.code().0).or_default() += 1;
                first
            };
            if first {
                tracing::debug!(
                    error = %e,
                    "pipeline blobs: the host refused a cached blob (another driver, adapter or vkd3d-proton \
                     build, or a damaged blob), the pipeline is made without it and its entry replaced; the \
                     counts line has them by code"
                );
            }
            found = format!("its blob refused: {e}");
            replace = true;
        },
        || {
            let created = Instant::now();
            let pso = {
                let _call = call("make", kind_name, name);
                create(None)?
            };
            COUNTS.without[kind].add(created.elapsed());
            MADE.fetch_add(1, Relaxed);
            Ok(pso)
        },
    )?;
    if loaded_from_blob {
        return Ok(pso);
    }
    crate::host::trail(|| {
        format!(
            "pipeline blobs: made {} in {:.1} ms ({found})",
            label_now(),
            began.elapsed().as_secs_f64() * 1e3
        )
    });

    if DIR.get().is_none() {
        return Ok(pso);
    }
    let asked = Instant::now();
    let getting = larp_tracy::zone!("pipeline blob: get from the host");
    // SAFETY: a live pipeline; the blob is copied out before it is let go.
    let blob = unsafe { pso.GetCachedBlob() }.map(|blob| {
        // SAFETY: the blob's own bytes, alive until it is released.
        let bytes = unsafe { std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize()) };
        Arc::<[u8]>::from(bytes)
    });
    drop(getting);
    COUNTS.get_blob.add(asked.elapsed());
    match blob {
        Ok(blob) if !blob.is_empty() => queue(name, blob, replace),
        Ok(_) => {
            COUNTS.blob_failed.fetch_add(1, Relaxed);
        }
        Err(e) => {
            if COUNTS.blob_failed.fetch_add(1, Relaxed) == 0 {
                tracing::warn!(error = %e, "pipeline blobs: the host gave none for a pipeline, it is compiled again by the next run");
            }
        }
    }
    Ok(pso)
}

/// What the writer is given.
enum Job {
    /// An entry: written unless one is there already, or over it
    /// (`replace`: the one there was refused or damaged).
    Entry { name: String, blob: Arc<[u8]>, replace: bool },
    /// The list of the title's creations, and the counts' line after it.
    Created,
    /// Persists creations after world render phases finish and publishes the
    /// world-reached marker only if the save succeeds.
    WorldReached,
    /// Acknowledge only after all earlier jobs and final cache writes.
    End { offline: bool, done: Sender<()> },
}

/// Queues a background save of creations and, on success, publishes the
/// world-reached marker for `super::cache_gc`. Never blocks the title thread.
pub(crate) fn mark_world_reached() {
    let _ = send(Job::WorldReached);
}

/// Bounds for the background blob-writer queue byte budget.
const MIN_QUEUE_BYTES: u64 = 16 << 20;
const DEFAULT_QUEUE_BYTES: u64 = 64 << 20;
const MAX_QUEUE_BYTES: u64 = 256 << 20;
const HEADROOM_CACHE_MS: Duration = Duration::from_millis(250);

/// Computes the queued-blob byte budget from available host commit/RAM
/// headroom: `min(256 MiB, max(16 MiB, headroom / 8))`, defaulting to
/// 64 MiB if host memory status cannot be queried.
fn queue_byte_limit(headroom: Option<u64>) -> u64 {
    match headroom {
        Some(avail) => (avail / 8).clamp(MIN_QUEUE_BYTES, MAX_QUEUE_BYTES),
        None => DEFAULT_QUEUE_BYTES,
    }
}

/// Available host commit/RAM headroom in bytes (`GlobalMemoryStatusEx`).
/// Returns `None` only when the OS query itself fails; a genuine `0` byte
/// headroom stays `Some(0)` so the budget clamps to `MIN_QUEUE_BYTES`.
fn avail_commit_headroom() -> Option<u64> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut mem = MEMORYSTATUSEX { dwLength: size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
    // SAFETY: `dwLength` is initialized to the struct size.
    if unsafe { GlobalMemoryStatusEx(&raw mut mem) } == 0 {
        return None;
    }
    Some(mem.ullAvailPageFile.min(mem.ullAvailPhys))
}

struct BudgetState {
    in_flight: u64,
    closed: bool,
    cached_limit: Option<(Instant, u64)>,
    #[cfg(test)]
    waiters: usize,
}

/// Byte-bounded Condvar backpressure gate for queued pipeline blobs.
/// Prevents bulk cold-compile worker bursts from exhausting system RAM
/// while never deadlocking on a single oversized blob or writer exit.
struct QueueBudget {
    state: Mutex<BudgetState>,
    space: Condvar,
    #[cfg(test)]
    waiter_entered: Condvar,
}

impl QueueBudget {
    const fn new() -> Self {
        Self {
            state: Mutex::new(BudgetState {
                in_flight: 0,
                closed: false,
                cached_limit: None,
                #[cfg(test)]
                waiters: 0,
            }),
            space: Condvar::new(),
            #[cfg(test)]
            waiter_entered: Condvar::new(),
        }
    }

    fn limit_locked(&self, state: &mut BudgetState, query_headroom: impl Fn() -> Option<u64>) -> u64 {
        let now = Instant::now();
        if let Some((at, limit)) = state.cached_limit
            && now.saturating_duration_since(at) < HEADROOM_CACHE_MS
        {
            return limit;
        }
        let limit = queue_byte_limit(query_headroom());
        state.cached_limit = Some((now, limit));
        limit
    }

    /// Waits until `bytes` fits within the dynamic byte budget (or the queue is
    /// empty, so a single blob larger than the budget still makes progress),
    /// returning `(admitted, waited, new_in_flight)`. Returns `(false, ..)` if
    /// the writer has closed.
    fn acquire(&self, bytes: u64, query_headroom: impl Fn() -> Option<u64>) -> (bool, bool, u64) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut waited = false;
        loop {
            if state.closed {
                return (false, waited, state.in_flight);
            }
            let limit = self.limit_locked(&mut state, &query_headroom);
            if state.in_flight == 0 || state.in_flight.saturating_add(bytes) <= limit {
                state.in_flight = state.in_flight.saturating_add(bytes);
                return (true, waited, state.in_flight);
            }
            waited = true;
            #[cfg(test)]
            {
                state.waiters += 1;
                self.waiter_entered.notify_all();
            }
            state = self.space.wait(state).unwrap_or_else(|e| e.into_inner());
            #[cfg(test)]
            {
                state.waiters -= 1;
            }
        }
    }

    #[cfg(test)]
    fn wait_for_waiters(&self, target: usize, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while state.waiters < target {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            let (next, res) = self.waiter_entered.wait_timeout(state, rem).unwrap_or_else(|e| e.into_inner());
            state = next;
            if res.timed_out() && state.waiters < target {
                return false;
            }
        }
        true
    }

    /// Releases `bytes` after a blob finishes writing (or fails to enqueue) and
    /// wakes any blocked producers.
    fn release(&self, bytes: u64) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.in_flight = state.in_flight.saturating_sub(bytes);
        self.space.notify_all();
    }

    /// Marks the writer closed and wakes all blocked producers so none can hang.
    fn close(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.closed = true;
        self.space.notify_all();
    }
}

static BUDGET: QueueBudget = QueueBudget::new();

/// Hands `blob` to the writer, applying byte-bounded backpressure so cold
/// compiles cannot exhaust host RAM while the writer thread catches up.
fn queue(name: &str, blob: Arc<[u8]>, replace: bool) {
    // Ensure the writer thread exists before waiting on the byte budget; if
    // thread creation failed, skip queueing immediately.
    if writer().is_none() {
        COUNTS.write_failed.fetch_add(1, Relaxed);
        return;
    }
    let bytes = blob.len() as u64;
    let (admitted, waited, in_flight) = BUDGET.acquire(bytes, avail_commit_headroom);
    if !admitted {
        COUNTS.write_failed.fetch_add(1, Relaxed);
        return;
    }
    if waited {
        COUNTS.queue_waits.fetch_add(1, Relaxed);
    }
    COUNTS.queue_bytes_peak.fetch_max(in_flight, Relaxed);

    QUEUED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_with(HashMap::new)
        .insert(name.to_owned(), blob.clone());
    COUNTS.queue_peak.fetch_max(COUNTS.queue.fetch_add(1, Relaxed) + 1, Relaxed);
    if !send(Job::Entry { name: name.to_owned(), blob, replace }) {
        COUNTS.write_failed.fetch_add(1, Relaxed);
        forget(name);
        BUDGET.release(bytes);
    }
}

/// The entry named `name` is no longer in the queue.
fn forget(name: &str) {
    if let Some(queued) = QUEUED.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        queued.remove(name);
    }
    COUNTS.queue.fetch_sub(1, Relaxed);
}

/// The background writer channel, started on first use.
fn writer() -> Option<&'static Mutex<Sender<Job>>> {
    static WRITER: OnceLock<Option<Mutex<Sender<Job>>>> = OnceLock::new();
    WRITER
        .get_or_init(|| {
            let (sender, jobs) = channel::<Job>();
            let spawned = std::thread::Builder::new().name("larp-pipeline-blobs".into()).spawn(move || {
                struct CloseOnDrop;
                impl Drop for CloseOnDrop {
                    fn drop(&mut self) {
                        BUDGET.close();
                    }
                }
                let _close = CloseOnDrop;
                crate::host::background_thread();
                // Below the title's threads and ours that it waits for.
                // SAFETY: a plain call on our own thread.
                unsafe {
                    use windows::Win32::System::Threading::*;
                    let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
                }
                for job in jobs {
                    match job {
                        Job::Entry { name, blob, replace } => {
                            let bytes = blob.len() as u64;
                            write(&name, &blob, replace);
                            // Drop both QUEUED's clone and our own blob Arc before waking
                            // producers so memory is freed before new blobs are admitted.
                            forget(&name);
                            drop(blob);
                            BUDGET.release(bytes);
                        }
                        Job::Created => {
                            save_created();
                            say("a save of the list");
                        }
                        Job::WorldReached => {
                            if save_created() {
                                super::created::mark_world_reached();
                            }
                        }
                        Job::End { offline, done } => {
                            if offline {
                                super::sampler_pin::flush();
                            } else {
                                save_created();
                            }
                            super::cache_gc::touch_active_last_used();
                            crate::shader_cache::touch_last_used();
                            say("the end");
                            let _ = done.send(());
                        }
                    }
                }
            });
            match spawned {
                Ok(_) => Some(Mutex::new(sender)),
                Err(e) => {
                    BUDGET.close();
                    tracing::warn!(error = %e, "pipeline blobs: no thread to write them, pipelines are not kept");
                    None
                }
            }
        })
        .as_ref()
}

/// Sends `job` to the writer, started on first use; whether it went.
fn send(job: Job) -> bool {
    writer().is_some_and(|sender| sender.lock().unwrap_or_else(|e| e.into_inner()).send(job).is_ok())
}

/// Writes the entry named `name` (the writer's thread): to a temporary
/// name beside it, renamed over it when whole.
fn write(name: &str, blob: &[u8], replace: bool) {
    let Some(dir) = entries() else { return };
    let _zone = larp_tracy::zone!("pipeline blob: write");
    let path = path_of(&dir, name);
    if !replace && path.is_file() {
        return;
    }
    let began = Instant::now();
    let tmp = temp_path_of(&path);
    let written = path
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| {
            use std::io::Write;
            let mut file = std::fs::File::create(&tmp)?;
            file.write_all(&header(blob))?;
            file.write_all(blob)
        })
        .and_then(|()| std::fs::rename(&tmp, &path));
    COUNTS.write.add(began.elapsed());
    match written {
        Ok(()) => {
            COUNTS.written.fetch_add(1, Relaxed);
            COUNTS.written_bytes.fetch_add((HEADER + blob.len()) as u64, Relaxed);
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            if COUNTS.write_failed.fetch_add(1, Relaxed) == 0 {
                tracing::warn!(error = %e, path = %path.display(), "pipeline blobs: an entry was not written");
            }
        }
    }
}

/// Called once a second by the host's sweep: at most
/// every 20 s, when the title created pipelines the list lacks or
/// entries were written since the last time, the writer appends to the
/// list and says the counts.
pub(crate) fn save_soon() {
    static LAST: AtomicU64 = AtomicU64::new(0);
    static WRITTEN: AtomicU64 = AtomicU64::new(0);
    let now = crate::host::now_ms();
    if now < LAST.load(Relaxed) + 20_000 {
        return;
    }
    let written = COUNTS.written.load(Relaxed);
    if !super::created::waiting()
        && !super::manifest::dirty()
        && !super::sampler_pin::dirty()
        && WRITTEN.load(Relaxed) == written
    {
        return;
    }
    LAST.store(now, Relaxed);
    WRITTEN.store(written, Relaxed);
    send(Job::Created);
}

/// Keep the offline compiler from outrunning the disk. In-flight workers
/// can still add one result each. Gameplay never waits on this threshold.
pub(super) fn offline_room() -> bool {
    const LIMIT: usize = 128 * 1024 * 1024;
    let start = Instant::now();
    loop {
        let queued = QUEUED.lock().unwrap_or_else(|e| e.into_inner());
        if queued.as_ref().is_none_or(|q| q.values().map(|b| b.len()).sum::<usize>() < LIMIT) {
            return true;
        }
        drop(queued);
        if start.elapsed() >= Duration::from_secs(60) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// No producers remain after the offline workers have joined. Do not
/// report success with writes outstanding, rejected or missing blobs.
pub(super) fn finish_offline() -> Result<(), String> {
    let start = Instant::now();
    while COUNTS.queue.load(Relaxed) > 0 && start.elapsed() < Duration::from_secs(60) {
        std::thread::sleep(Duration::from_millis(10));
    }
    finish_writes(true);
    let pending = COUNTS.queue.load(Relaxed);
    let writes = COUNTS.write_failed.load(Relaxed);
    let absent = COUNTS.blob_failed.load(Relaxed);
    if pending != 0 || writes != 0 || absent != 0 {
        return Err(format!("pipeline cache incomplete: {pending} pending, {writes} write failures, {absent} missing blobs"));
    }
    Ok(())
}

/// At the end of gameplay, also save creations and the warm manifest.
pub(super) fn end() {
    finish_writes(false);
}

/// Queue the final writes behind the blobs. Even if a previous save is
/// stuck in disk I/O, the caller never waits for a disk lock or sync.
fn finish_writes(offline: bool) {
    let (done, finished) = channel();
    if send(Job::End { offline, done }) {
        let _ = finished.recv_timeout(Duration::from_secs(2));
    }
}

/// The counts' line, said `at` a save of the list, the end, or the
/// diagnostics report.
fn say(at: &str) {
    let refused = {
        let refused = REFUSED.lock().unwrap_or_else(|e| e.into_inner());
        let n: u64 = refused.values().sum();
        let codes: Vec<String> = refused.iter().map(|(code, n)| format!("{n} with {:#x}", *code as u32)).collect();
        if codes.is_empty() { "0".to_owned() } else { format!("{n} ({})", codes.join(", ")) }
    };
    let by_kind = |timed: &[Timed; 3]| {
        KINDS.iter().zip(timed).map(|(kind, t)| format!("{kind} {}", t.text())).collect::<Vec<_>>().join("; ")
    };
    let blob_mb = KINDS
        .iter()
        .zip(&COUNTS.blob_bytes)
        .map(|(kind, b)| format!("{kind} {:.0}", b.load(Relaxed) as f64 / 1e6))
        .collect::<Vec<_>>()
        .join("; ");
    let loaded: u64 = COUNTS.with_blob.iter().map(Timed::n).sum();
    let made: u64 = COUNTS.without.iter().map(Timed::n).sum();
    tracing::debug!(
        at,
        loaded_with_blob = loaded,
        made_without = made,
        no_entry = COUNTS.absent.load(Relaxed),
        damaged = COUNTS.damaged.load(Relaxed),
        refused = %refused,
        written = COUNTS.written.load(Relaxed),
        written_mb = format_args!("{:.1}", COUNTS.written_bytes.load(Relaxed) as f64 / 1e6),
        write_failed = COUNTS.write_failed.load(Relaxed),
        no_blob_from_host = COUNTS.blob_failed.load(Relaxed),
        queue_now = COUNTS.queue.load(Relaxed),
        queue_peak = COUNTS.queue_peak.load(Relaxed),
        queue_peak_mb = format_args!("{:.1}", COUNTS.queue_bytes_peak.load(Relaxed) as f64 / 1e6),
        queue_waits = COUNTS.queue_waits.load(Relaxed),
        writes = %COUNTS.write.text(),
        get_cached_blob = %COUNTS.get_blob.text(),
        reads = %COUNTS.read.text(),
        create_with_blob = %by_kind(&COUNTS.with_blob),
        create_without = %by_kind(&COUNTS.without),
        blob_mb = %blob_mb,
        "pipeline blobs since the start: pipelines created with their blob and made without one (no entry \
         on disk, a damaged entry, or a blob the host refused, by result code), entries written by the writer \
         thread and their MB, its queue now and at most, and the times: writes, GetCachedBlob, reads, creation \
         with a blob and without by kind, and the MB of the blobs created with by kind"
    );
}

/// The diagnostics report's line (`copystat`).
#[cfg(feature = "diagnostics")]
pub(crate) fn report() {
    say("the diagnostics report");
}

#[cfg(test)]
mod budget_tests {
    use super::*;

    #[test]
    fn queue_byte_limit_clamps_headroom_and_defaults_cleanly() {
        assert_eq!(queue_byte_limit(None), DEFAULT_QUEUE_BYTES);
        assert_eq!(queue_byte_limit(Some(0)), MIN_QUEUE_BYTES);
        assert_eq!(queue_byte_limit(Some(64 << 20)), MIN_QUEUE_BYTES);
        assert_eq!(queue_byte_limit(Some(1 << 30)), 128 << 20);
        assert_eq!(queue_byte_limit(Some(32 << 30)), MAX_QUEUE_BYTES);
    }

    #[test]
    fn budget_blocks_over_limit_allows_single_oversized_and_wakes_on_release_or_close() {
        let budget = Arc::new(QueueBudget::new());
        // Limit is 16 MiB (headroom = 128 MiB -> 128 / 8 = 16 MiB).
        let headroom = || Some(128u64 << 20);

        // Single oversized blob (20 MiB > 16 MiB limit) is admitted when queue is empty.
        assert_eq!(budget.acquire(20 << 20, headroom), (true, false, 20 << 20));
        budget.release(20 << 20);

        // Fill to 12 MiB.
        assert_eq!(budget.acquire(12 << 20, headroom), (true, false, 12 << 20));

        // Second producer asking for 8 MiB (12 + 8 > 16) blocks until first releases.
        let b2 = budget.clone();
        let handle = std::thread::spawn(move || b2.acquire(8 << 20, headroom));
        assert!(budget.wait_for_waiters(1, Duration::from_secs(2)), "producer did not enter wait path");
        assert!(!handle.is_finished(), "producer should block under backpressure");
        budget.release(12 << 20);
        let (admitted, waited, in_flight) = handle.join().unwrap();
        assert!(admitted);
        assert!(waited);
        assert_eq!(in_flight, 8 << 20);

        // Closing wakes any blocked producer cleanly without deadlock.
        let b3 = budget.clone();
        let blocked = std::thread::spawn(move || b3.acquire(12 << 20, headroom));
        assert!(budget.wait_for_waiters(1, Duration::from_secs(2)), "producer did not enter wait path before close");
        assert!(!blocked.is_finished());
        budget.close();
        let (admitted, waited, _) = blocked.join().unwrap();
        assert!(!admitted);
        assert!(waited);
        assert!(!budget.acquire(1, headroom).0);
    }

    #[test]
    fn creation_failure_preserves_healthy_errors_and_recognizes_confirmed_removal() {
        use windows::Win32::Foundation::{E_FAIL, E_INVALIDARG};
        use windows::Win32::Graphics::Dxgi::DXGI_ERROR_INVALID_CALL;

        let healthy = creation_failure(E_INVALIDARG.into(), || Ok(()));
        assert_eq!(healthy.error.code(), E_INVALIDARG);
        assert!(!healthy.device_removed);

        let hung = creation_failure(E_FAIL.into(), || Err(DXGI_ERROR_DEVICE_HUNG.into()));
        assert_eq!(hung.error.code(), DXGI_ERROR_DEVICE_HUNG);
        assert!(hung.device_removed);

        let invalid_call = creation_failure(E_INVALIDARG.into(), || Err(DXGI_ERROR_INVALID_CALL.into()));
        assert_eq!(invalid_call.error.code(), DXGI_ERROR_INVALID_CALL);
        assert!(invalid_call.device_removed);

        let generic = creation_failure(E_INVALIDARG.into(), || Err(E_FAIL.into()));
        assert_eq!(generic.error.code(), E_FAIL);
        assert!(generic.device_removed);

        let removed = creation_failure(DXGI_ERROR_DEVICE_REMOVED.into(), || {
            panic!("explicit device removal needs no follow-up query")
        });
        assert_eq!(removed.error.code(), DXGI_ERROR_DEVICE_REMOVED);
        assert!(removed.device_removed);
    }

    #[test]
    fn device_loss_does_not_retry_a_cached_pso() {
        use windows::Win32::Foundation::E_INVALIDARG;
        use windows::Win32::Graphics::Dxgi::DXGI_ERROR_INVALID_CALL;

        for code in [
            DXGI_ERROR_DEVICE_REMOVED,
            DXGI_ERROR_DEVICE_RESET,
            DXGI_ERROR_DEVICE_HUNG,
            DXGI_ERROR_DRIVER_INTERNAL_ERROR,
        ] {
            let mut cached_calls = 0usize;
            let mut refused_calls = 0usize;
            let mut fresh_calls = 0usize;
            let result = run_cached_or_fresh(
                Some(b"blob"),
                |_| -> Result<u32, CreationError> {
                    cached_calls += 1;
                    Err(creation_failure(code.into(), || {
                        panic!("explicit device removal needs no follow-up query")
                    }))
                },
                |_| refused_calls += 1,
                || {
                    fresh_calls += 1;
                    Ok(1)
                },
            );
            assert_eq!(result.unwrap_err().code(), code);
            assert_eq!(cached_calls, 1);
            assert_eq!(refused_calls, 0);
            assert_eq!(fresh_calls, 0);
        }

        // Confirmed removal via `DXGI_ERROR_INVALID_CALL` (vkd3d-proton) must also stop retries.
        let mut cached_calls = 0usize;
        let mut refused_calls = 0usize;
        let mut fresh_calls = 0usize;
        let result = run_cached_or_fresh(
            Some(b"blob"),
            |_| -> Result<u32, CreationError> {
                cached_calls += 1;
                Err(creation_failure(E_INVALIDARG.into(), || Err(DXGI_ERROR_INVALID_CALL.into())))
            },
            |_| refused_calls += 1,
            || {
                fresh_calls += 1;
                Ok(1)
            },
        );
        assert_eq!(result.unwrap_err().code(), DXGI_ERROR_INVALID_CALL);
        assert_eq!(cached_calls, 1);
        assert_eq!(refused_calls, 0);
        assert_eq!(fresh_calls, 0);
    }

    #[test]
    fn cached_oom_on_a_healthy_device_retries_without_the_blob() {
        use windows::Win32::Foundation::E_OUTOFMEMORY;

        let mut cached_calls = 0usize;
        let mut refused_calls = 0usize;
        let mut fresh_calls = 0usize;
        let result = run_cached_or_fresh(
            Some(b"blob"),
            |_| -> Result<u32, CreationError> {
                cached_calls += 1;
                Err(creation_failure(E_OUTOFMEMORY.into(), || Ok(())))
            },
            |e| {
                assert_eq!(e.code(), E_OUTOFMEMORY);
                refused_calls += 1;
            },
            || {
                fresh_calls += 1;
                Ok(7)
            },
        );
        assert_eq!(result.unwrap(), (7, false));
        assert_eq!(cached_calls, 1);
        assert_eq!(refused_calls, 1);
        assert_eq!(fresh_calls, 1);
    }

    #[test]
    fn active_call_crash_note_tracks_scope_and_clears_on_drop_or_unwind() {
        let read_note = || {
            let mut buf = [0u8; CRASH_NOTE_CAP];
            let n = crash_note(&mut buf);
            (n > 0).then(|| std::str::from_utf8(&buf[..n]).unwrap().to_owned())
        };
        assert_eq!(read_note(), None);
        label("[compute fd46520032208bed (replaced)]".to_owned());
        {
            let _guard = call("make", "compute", "0123456789abcdef");
            assert_eq!(
                read_note().as_deref(),
                Some("active pipeline: make compute 0123456789abcdef [compute fd46520032208bed (replaced)]")
            );
            {
                let _nested = call("load", "graphics", "fedcba9876543210");
                assert_eq!(
                    read_note().as_deref(),
                    Some("active pipeline: load graphics fedcba9876543210 [compute fd46520032208bed (replaced)]")
                );
            }
            assert_eq!(
                read_note().as_deref(),
                Some("active pipeline: make compute 0123456789abcdef [compute fd46520032208bed (replaced)]")
            );
            // Small destination buffers truncate cleanly on UTF-8 boundaries.
            let mut small = [0u8; 15];
            let n = crash_note(&mut small);
            assert_eq!(std::str::from_utf8(&small[..n]).unwrap(), "active pipeline");
        }
        assert_eq!(read_note(), None);

        let unwound = std::panic::catch_unwind(|| {
            let _guard = call("make", "compute", "deadbeef");
            assert!(read_note().is_some());
            panic!("simulated driver crash unwind");
        });
        assert!(unwound.is_err());
        assert_eq!(read_note(), None);

        // Multi-byte UTF-8 truncation preserves valid UTF-8.
        let wide = format!("{}é", "a".repeat(CRASH_NOTE_CAP - 1));
        let snap = CrashNoteBuf::from_str(&wide);
        let mut out = [0u8; CRASH_NOTE_CAP];
        let n = snap.copy_into(&mut out);
        assert_eq!(n, CRASH_NOTE_CAP - 1);
        assert!(std::str::from_utf8(&out[..n]).is_ok());
    }
}
