//! Keeps the pipeline cache from stacking up across builds without evicting
//! active, recent, or unobserved-but-valid entries.
//!
//! A blob's name is a hash of what the host pipeline is made from
//! (`super::blobs::name`), so a translation change gives the pipelines it
//! changes new names; the entries of the old names are never read again.
//! The writer only ever adds or replaces an entry (`super::blobs::write`),
//! so without a sweep the folder grows by the changed subset on every
//! translation change, and by a whole set on every vkd3d-proton build or
//! driver change, which gives the entries a folder of their own
//! (`super::blobs::vkd3d_host`).
//!
//! Cleanup runs once per process, on a low-priority background thread after
//! the menu's warm-up drains:
//!
//! - `shader_cache::prune_after_warmup` prunes old `cache/shaders/<build>`
//!   generations (keeping the current build, the newest other build, any build
//!   used within a grace period, and the legacy flat layout for a grace
//!   period).
//! - `prune_host_folders_at` removes sibling `blobs-<host>` folders that have
//!   not been used within [`HOST_GRACE`] and are not locked by another live
//!   process.
//! - `collect_at` sweeps entries in the current entries folder only when the
//!   menu warm-up replayed an intact, world-populated creation list with no
//!   missing shaders or host failures, and only while holding an exclusive
//!   cross-process lease on that entries folder. Entries named by this run,
//!   queued in the writer, written since process start, or within
//!   [`UNSEEN_GRACE`] (unless unseen entries older than [`MIN_UNSEEN_AGE`]
//!   exceed [`MAX_UNSEEN_BYTES`]) are kept.
//!
//! `LARP_CACHE_GC=0` turns all pipeline and shader cache cleanup off. Runs
//! with `LARP_SKIP_PIPELINES` or PIX capture (`crate::pix::capturing`) do not
//! sweep.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs::{File, Metadata, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, Once, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::blobs;

/// Format version stored in `<entries>/.gc-state.txt`.
const GC_STATE_FORMAT: &str = "larp-pipeline-cache-gc-v3";
/// Per-entries-folder sweep state file.
const GC_STATE_FILE: &str = ".gc-state.txt";
/// Explicit last-used timestamp marker inside each host/shader cache folder.
const LAST_USED_FILE: &str = ".last-used";
/// A blob name is 32 lower-case hex digits (`super::blobs::name`).
const NAME_LEN: usize = 32;
/// Unused sibling `blobs-<host>` folders are kept for this long before removal
/// so driver rollbacks, `VKD3D_CONFIG=fault`, `VKD3D_STRIX_HALO_UMA=1`, and
/// multi-GPU switches stay warm.
const HOST_GRACE: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// Unseen pipeline blobs older than this are removed on an eligible sweep.
const UNSEEN_GRACE: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// Minimum age before an unseen blob can be evicted under the unseen-size
/// budget (same-day rollbacks, switch experiments, and recent gameplay stay).
const MIN_UNSEEN_AGE: Duration = Duration::from_secs(24 * 60 * 60);
/// Soft byte budget for unseen blobs aged between [`MIN_UNSEEN_AGE`] and
/// [`UNSEEN_GRACE`]: oldest unseen blobs beyond this budget are evicted first.
const MAX_UNSEEN_BYTES: u64 = 8 * 1024 * 1024 * 1024;
/// Minimum interval between completed sweeps for the same build key on the
/// same entries folder (a build key change or incomplete sweep runs sooner).
const SWEEP_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
/// A `.tmp` file left by a killed writer is removed after this.
const STALE_TMP: Duration = Duration::from_secs(24 * 60 * 60);
/// Minimum age before a sweep refreshes the mtime of a live (seen) blob, so
/// blob mtimes track last-seen recency rather than original compile time.
const TOUCH_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

/// Names observed by this process (`blobs::pipeline`).
static NOTED: Mutex<Option<HashSet<String>>> = Mutex::new(None);
/// When this process started; entries written since are never swept.
static START: OnceLock<SystemTime> = OnceLock::new();
/// What the executable was built from (`larp`'s stamp).
static BUILD: OnceLock<String> = OnceLock::new();
/// Whether a host failure occurred before naming a pipeline (e.g. device loss).
static HOST_FAILURE: AtomicBool = AtomicBool::new(false);
/// The sweep runs at most once per process.
static WARMED: Once = Once::new();
/// Whether pipeline cache GC is enabled for this process (read once).
static ENABLED: OnceLock<bool> = OnceLock::new();
/// Shared cross-process lease on the active entries folder (`<root>/.lock-<name>`).
static ENTRIES_LEASE: Mutex<Option<(PathBuf, String, File)>> = Mutex::new(None);

/// Parses `LARP_CACHE_GC` (`0`, `false`, `off` disable GC; unset or anything
/// else enables it).
pub(crate) fn parse_gc_enabled(value: Option<&OsStr>) -> bool {
    let Some(value) = value else {
        return true;
    };
    let Some(text) = value.to_str() else {
        return true;
    };
    let trimmed = text.trim();
    !(trimmed == "0" || trimmed.eq_ignore_ascii_case("false") || trimmed.eq_ignore_ascii_case("off"))
}

/// Whether `LARP_CACHE_GC` explicitly disabled cache cleanup (shared by both
/// pipeline and shader caches).
pub(crate) fn gc_disabled_by_env() -> bool {
    static DISABLED: OnceLock<bool> = OnceLock::new();
    *DISABLED.get_or_init(|| !parse_gc_enabled(std::env::var_os("LARP_CACHE_GC").as_deref()))
}

fn enabled() -> bool {
    *ENABLED.get_or_init(|| {
        if gc_disabled_by_env() {
            tracing::info!(
                "cache gc: LARP_CACHE_GC=0, old pipeline entries, host folders and shader generations are kept"
            );
            return false;
        }
        if std::env::var_os("LARP_SKIP_PIPELINES").is_some_and(|v| !v.is_empty()) {
            tracing::info!(
                switch = "LARP_SKIP_PIPELINES",
                "pipeline cache: pipelines are skipped, so this run does not sweep old entries"
            );
            return false;
        }
        true
    })
}

/// Remembers when this process began, what it was built from, and whether
/// cleanup is enabled.
pub(crate) fn init(build: &str) {
    let _ = START.set(SystemTime::now());
    let _ = BUILD.set(build.to_owned());
    let _ = enabled();
}

/// Records that a host failure (such as device removal during root signature
/// creation) aborted a pipeline before it could be named, suppressing sweeps.
pub(crate) fn note_host_failure() {
    HOST_FAILURE.store(true, Ordering::Relaxed);
}

/// Records a blob name produced (or passed over) by this process. Called from
/// `super::blobs::pipeline` before `on_disk`, so passed-over entries are noted
/// too. Never performs disk I/O.
pub(crate) fn note(name: &str) {
    if !is_name(name) || blobs::dir().is_none() || crate::pix::capturing() || !enabled() {
        return;
    }
    let mut noted = NOTED.lock().unwrap_or_else(|e| e.into_inner());
    noted.get_or_insert_with(HashSet::new).insert(name.to_owned());
}

fn is_noted(name: &str) -> bool {
    NOTED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_some_and(|set| set.contains(name))
}

fn seen_snapshot() -> HashSet<String> {
    NOTED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .cloned()
        .unwrap_or_default()
}

/// Whether `meta` is a symlink or (on Windows) any reparse point such as an
/// NTFS directory junction.
pub(crate) fn is_reparse_or_symlink(meta: &Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return true;
        }
    }
    false
}

/// Whether `path` exists as a plain directory and is not a symlink or Windows
/// reparse point.
pub(crate) fn is_safe_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir() && !is_reparse_or_symlink(&meta))
}

/// Whether `path` exists as a plain file and is not a symlink or reparse point.
pub(crate) fn is_safe_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file() && !is_reparse_or_symlink(&meta))
}

/// Path of the cross-process lock file in `parent` guarding child directory
/// `name`. Keeping lock files in `parent` (outside `name`) lets Windows remove
/// `parent/name` while holding the exclusive lock.
pub(crate) fn lock_file_path(parent: &Path, name: &str) -> PathBuf {
    parent.join(format!(".lock-{name}"))
}

fn open_lock_file(parent: &Path, name: &str) -> Option<File> {
    if !is_safe_dir(parent) {
        return None;
    }
    let path = lock_file_path(parent, name);
    if std::fs::symlink_metadata(&path).is_ok_and(|meta| !meta.is_file() || is_reparse_or_symlink(&meta)) {
        return None;
    }
    OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&path).ok()
}

/// Acquires a blocking shared OS lock on `parent/.lock-<name>` (waiting if
/// another process is currently deleting `parent/<name>`).
#[allow(clippy::incompatible_msrv)] // repo toolchain is pinned to 1.98.1
pub(crate) fn lock_shared(parent: &Path, name: &str) -> Option<File> {
    let file = open_lock_file(parent, name)?;
    file.lock_shared().ok()?;
    Some(file)
}

/// Attempts a non-blocking exclusive OS lock on `parent/.lock-<name>`. Returns
/// `None` if another process holds a shared or exclusive lock.
#[allow(clippy::incompatible_msrv)] // repo toolchain is pinned to 1.98.1
pub(crate) fn try_lock_exclusive(parent: &Path, name: &str) -> Option<File> {
    let file = open_lock_file(parent, name)?;
    file.try_lock().ok()?;
    Some(file)
}

/// Stamps `dir/.last-used` with the current Unix timestamp (seconds).
pub(crate) fn stamp_last_used(dir: &Path) {
    stamp_last_used_at(dir, SystemTime::now());
}

pub(crate) fn stamp_last_used_at(dir: &Path, when: SystemTime) {
    if !is_safe_dir(dir) {
        return;
    }
    let Ok(secs) = when.duration_since(UNIX_EPOCH).map(|d| d.as_secs()) else {
        return;
    };
    let _ = write_atomic(&dir.join(LAST_USED_FILE), format!("{secs}\n").as_bytes());
}

/// Reads the explicit `dir/.last-used` marker if present. Returns `None` for
/// pre-patch folders that have never been stamped yet.
pub(crate) fn read_stamped_last_used(dir: &Path) -> Option<SystemTime> {
    let marker = dir.join(LAST_USED_FILE);
    if !is_safe_file(&marker) {
        return None;
    }
    if let Ok(text) = std::fs::read_to_string(&marker)
        && let Some(secs) = text.lines().next().and_then(|l| l.trim().parse::<u64>().ok())
        && let Some(when) = UNIX_EPOCH.checked_add(Duration::from_secs(secs))
    {
        return Some(when);
    }
    std::fs::symlink_metadata(&marker).ok()?.modified().ok()
}

/// Reads the last-used timestamp of `dir`: prefers `dir/.last-used`, falling
/// back (for sorting unstamped folders) to the newest mtime of `dir` and its
/// direct two-hex shard subdirectories.
pub(crate) fn read_last_used(dir: &Path) -> Option<SystemTime> {
    if let Some(stamped) = read_stamped_last_used(dir) {
        return Some(stamped);
    }
    let mut newest = std::fs::symlink_metadata(dir).ok()?.modified().ok()?;
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if !is_hex(name, 2) {
                continue;
            }
            let Ok(meta) = std::fs::symlink_metadata(entry.path()) else {
                continue;
            };
            if meta.is_dir()
                && !is_reparse_or_symlink(&meta)
                && let Ok(modified) = meta.modified()
                && modified > newest
            {
                newest = modified;
            }
        }
    }
    Some(newest)
}

/// Refreshes `.last-used` for this process's active entries folder (called at
/// exit so multi-day sessions remain fresh).
pub(crate) fn touch_active_last_used() {
    if let Some(entries) = blobs::entries_dir()
        && is_safe_dir(&entries)
    {
        stamp_last_used(&entries);
    }
}

/// Acquires a shared cross-process lease on `entries` (stored under `root`)
/// and stamps `entries/.last-used`. Called once when `blobs::entries()` picks
/// this run's entries folder.
pub(crate) fn acquire_entries_lease(root: &Path, entries: &Path) {
    if !is_safe_dir(root) {
        tracing::warn!(root = %root.display(), "pipeline cache: cache root is not a plain directory, lease skipped");
        return;
    }
    let Some(name) = entries.file_name().and_then(|n| n.to_str()) else {
        return;
    };
    let Some(file) = lock_shared(root, name) else {
        tracing::warn!(folder = %entries.display(), "pipeline cache: could not acquire shared entries lease");
        return;
    };
    if std::fs::create_dir_all(entries).is_ok() && is_safe_dir(entries) {
        stamp_last_used(entries);
    }
    let mut lease = ENTRIES_LEASE.lock().unwrap_or_else(|e| e.into_inner());
    *lease = Some((root.to_path_buf(), name.to_owned(), file));
}

struct ExclusiveEntriesGuard {
    root: PathBuf,
    name: String,
    exclusive: Option<File>,
}

impl Drop for ExclusiveEntriesGuard {
    fn drop(&mut self) {
        // Release the exclusive lock before restoring our shared lease.
        self.exclusive.take();
        if let Some(shared) = lock_shared(&self.root, &self.name) {
            let mut lease = ENTRIES_LEASE.lock().unwrap_or_else(|e| e.into_inner());
            *lease = Some((self.root.clone(), self.name.clone(), shared));
        }
    }
}

/// Temporarily upgrades this process's shared entries lease to an exclusive
/// non-blocking lease. Returns `None` if another process is using the same
/// entries folder (or if no safe lease was held), restoring our shared lease.
fn try_acquire_exclusive_entries_lease() -> Option<ExclusiveEntriesGuard> {
    let (root, name) = {
        let mut lease = ENTRIES_LEASE.lock().unwrap_or_else(|e| e.into_inner());
        let (root, name, shared) = lease.take()?;
        // Refresh `.last-used` before briefly releasing our shared lease so
        // another host's pruner can never treat this folder as expired.
        stamp_last_used(&root.join(&name));
        drop(shared);
        (root, name)
    };
    if let Some(exclusive) = try_lock_exclusive(&root, &name) {
        Some(ExclusiveEntriesGuard {
            root,
            name,
            exclusive: Some(exclusive),
        })
    } else {
        // Another process holds a shared lease on the same entries folder.
        if let Some(shared) = lock_shared(&root, &name) {
            let mut lease = ENTRIES_LEASE.lock().unwrap_or_else(|e| e.into_inner());
            *lease = Some((root, name, shared));
        }
        None
    }
}

/// The menu's warm-up has drained: run shader and pipeline cache cleanup once,
/// on a low-priority background thread. `replay_complete` is true only when
/// `created-pipelines.bin` and `created-shaders.bin` parsed whole to EOF, all
/// shader containers were present, and an earlier run reached the world.
pub(crate) fn warmup_finished(replay_complete: bool) {
    if !enabled() || crate::pix::capturing() {
        return;
    }
    WARMED.call_once(|| {
        let spawned = std::thread::Builder::new()
            .name("larp-cache-gc".into())
            .spawn(move || run_after_warmup(replay_complete));
        if let Err(e) = spawned {
            tracing::warn!(error = %e, "cache gc: no thread to sweep old entries");
        }
    });
}

fn lower_thread_priority() {
    #[cfg(windows)]
    // SAFETY: a plain call on our own background thread.
    unsafe {
        use windows::Win32::System::Threading::*;
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
}

fn run_after_warmup(replay_complete: bool) {
    crate::host::background_thread();
    lower_thread_priority();

    if crate::pix::capturing() || !enabled() {
        return;
    }

    // Translated shader generations first (shares this low-priority thread and
    // respects LARP_CACHE_GC=0, active leases, rollback, and legacy flat grace).
    crate::shader_cache_gc::prune_after_warmup();

    let Some(dir) = blobs::dir().cloned() else {
        return;
    };
    if !is_safe_dir(&dir) {
        tracing::warn!(dir = %dir.display(), "pipeline cache: root is not a plain directory, cleanup skipped");
        return;
    }
    let Some(entries) = blobs::entries_dir() else {
        return;
    };
    if !is_safe_dir(&entries) {
        tracing::warn!(dir = %entries.display(), "pipeline cache: entries folder is not a plain directory, cleanup skipped");
        return;
    }

    let began = Instant::now();
    let now = SystemTime::now();
    let hosts = prune_host_folders_at(&dir, &entries, now, HOST_GRACE);
    if hosts > 0 {
        tracing::info!(
            folders = hosts,
            "pipeline cache: unused entries folders of other hosts are removed"
        );
    }

    if !replay_complete {
        tracing::debug!(
            "pipeline cache: creation list is missing, incomplete, or not yet world-populated; unseen entries are kept"
        );
        return;
    }
    if HOST_FAILURE.load(Ordering::Relaxed) {
        tracing::warn!("pipeline cache: a host failure occurred during warm-up, unseen entries are kept");
        return;
    }
    let Some(key) = manifest_key() else {
        tracing::warn!("pipeline cache: no build key, unseen entries are kept");
        return;
    };

    let Some(_exclusive) = try_acquire_exclusive_entries_lease() else {
        tracing::debug!("pipeline cache: another instance shares this entries folder, sweep skipped");
        return;
    };
    if !is_safe_dir(&entries) {
        return;
    }

    let prev = read_gc_state(&entries);
    if !should_sweep(prev.as_ref(), &key, now, SWEEP_INTERVAL) {
        tracing::debug!(key, "pipeline cache: this build's entries were swept recently");
        return;
    }

    let names = seen_snapshot();
    if names.is_empty() {
        tracing::warn!(key, "pipeline cache: no pipeline names were observed, unseen entries are kept");
        return;
    }

    let start = *START.get_or_init(SystemTime::now);
    let Some(stats) = collect_at(
        &entries,
        &names,
        start,
        now,
        UNSEEN_GRACE,
        MIN_UNSEEN_AGE,
        MAX_UNSEEN_BYTES,
        &is_noted,
        &blobs::queued,
    ) else {
        tracing::warn!(key, "pipeline cache: entries folder does not read, sweep skipped");
        return;
    };

    if write_gc_state(&entries, &key, now, stats.complete).is_err() {
        tracing::warn!(key, "pipeline cache: sweep state could not be written");
    }
    tracing::info!(
        key,
        names = names.len(),
        scanned = stats.scanned,
        deleted = stats.deleted,
        deleted_mb = format_args!("{:.1}", stats.deleted_bytes as f64 / 1e6),
        kept_unseen = stats.kept_unseen,
        kept_unseen_mb = format_args!("{:.1}", stats.kept_unseen_bytes as f64 / 1e6),
        complete = stats.complete,
        hosts,
        ms = began.elapsed().as_millis() as u64,
        "pipeline cache: stale unseen entries are removed"
    );
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct GcState {
    last_sweep_unix: u64,
    last_key: String,
    complete: bool,
}

fn read_gc_state(entries: &Path) -> Option<GcState> {
    let path = entries.join(GC_STATE_FILE);
    if !is_safe_file(&path) {
        return None;
    }
    let bytes = std::fs::read(&path).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let mut format_ok = false;
    let mut last_sweep_unix = None;
    let mut last_key = None;
    let mut complete = false;
    for line in text.lines() {
        let line = line.trim();
        if let Some(v) = line.strip_prefix("format=") {
            format_ok = v == GC_STATE_FORMAT;
        } else if let Some(v) = line.strip_prefix("last_sweep_unix=") {
            last_sweep_unix = v.parse::<u64>().ok();
        } else if let Some(v) = line.strip_prefix("last_key=") {
            if is_name(v) {
                last_key = Some(v.to_owned());
            }
        } else if let Some(v) = line.strip_prefix("complete=") {
            complete = v == "1";
        }
    }
    if !format_ok {
        return None;
    }
    Some(GcState {
        last_sweep_unix: last_sweep_unix?,
        last_key: last_key?,
        complete,
    })
}

fn write_gc_state(entries: &Path, key: &str, now: SystemTime, complete: bool) -> std::io::Result<()> {
    let secs = now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let text = format!(
        "format={GC_STATE_FORMAT}\nlast_sweep_unix={secs}\nlast_key={key}\ncomplete={}\n",
        u8::from(complete)
    );
    write_atomic(&entries.join(GC_STATE_FILE), text.as_bytes())
}

fn should_sweep(prev: Option<&GcState>, key: &str, now: SystemTime, interval: Duration) -> bool {
    let Some(prev) = prev else {
        return true;
    };
    if !prev.complete || prev.last_key != key {
        return true;
    }
    let Ok(now_secs) = now.duration_since(UNIX_EPOCH).map(|d| d.as_secs()) else {
        return false;
    };
    // If a bogus timestamp lies further in the future than UNSEEN_GRACE, do
    // not stay wedged forever; minor backwards steps (e.g. dual-boot RTC
    // offset) wait for the clock rather than rescanning every boot.
    if prev.last_sweep_unix > now_secs.saturating_add(UNSEEN_GRACE.as_secs()) {
        return true;
    }
    now_secs.saturating_sub(prev.last_sweep_unix) >= interval.as_secs()
}

/// Identifies the translator, replacement shaders, and executable in use, as
/// 32 lower-case hex digits.
fn manifest_key() -> Option<String> {
    let build = crate::shader_cache::build_id();
    let replacements = crate::shader_replace::fingerprint()?;
    let executable = BUILD.get().map(String::as_bytes).unwrap_or_default();
    let mut hash = blake3::Hasher::new();
    hash.update(&(GC_STATE_FORMAT.len() as u64).to_le_bytes());
    hash.update(GC_STATE_FORMAT.as_bytes());
    hash.update(build);
    hash.update(&replacements);
    hash.update(&(executable.len() as u64).to_le_bytes());
    hash.update(executable);
    Some(hash.finalize().to_hex()[..32].to_owned())
}

/// Removes sibling `blobs-<host>` folders that have been unused for longer
/// than `grace` and are not locked by another live process. `blobs` (native
/// Windows or fallback) and `blobs-pix` (capture) are never removed, and when
/// `current` is either, nothing is removed.
fn prune_host_folders_at(dir: &Path, current: &Path, now: SystemTime, grace: Duration) -> usize {
    if !is_safe_dir(dir) || !is_safe_dir(current) {
        return 0;
    }
    let current_name = current
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    if current_name == "blobs" || current_name == "blobs-pix" {
        return 0;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        if path == current {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name == "blobs" || name == "blobs-pix" {
            continue;
        }
        let Some(host) = name.strip_prefix("blobs-") else {
            continue;
        };
        if !is_hex(host, 16) || !is_safe_dir(&path) {
            continue;
        }
        let Some(_lock) = try_lock_exclusive(dir, name) else {
            tracing::debug!(folder = %path.display(), "pipeline cache: another host's folder is active, kept");
            continue;
        };
        // Re-check directory safety and last-used time under the exclusive lock.
        if !is_safe_dir(&path) {
            continue;
        }
        // Pre-patch host folders have no `.last-used` marker yet: stamp them
        // on first sight so a recently read rollback cache gets the full grace
        // window instead of being deleted on the first patched launch.
        let Some(last_used) = read_stamped_last_used(&path) else {
            stamp_last_used_at(&path, now);
            continue;
        };
        let Ok(age) = now.duration_since(last_used) else {
            // Future timestamp (clock skew): do not delete.
            continue;
        };
        if age <= grace {
            continue;
        }
        match std::fs::remove_dir_all(&path) {
            Ok(()) => {
                removed += 1;
                tracing::debug!(
                    folder = %path.display(),
                    unused_hours = age.as_secs() / 3600,
                    "pipeline cache: another host's unused entries are removed"
                );
            }
            Err(e) => {
                tracing::warn!(error = %e, folder = %path.display(), "pipeline cache: another host's folder is not removed");
            }
        }
    }
    removed
}

#[derive(Debug, Default)]
struct CollectStats {
    scanned: u64,
    deleted: u64,
    deleted_bytes: u64,
    kept_unseen: u64,
    kept_unseen_bytes: u64,
    complete: bool,
}

struct Candidate {
    path: PathBuf,
    name: String,
    len: u64,
    age: Duration,
}

/// Parses a writer temporary filename in a 2-hex shard directory:
/// `<30-hex>.tmp` (legacy) or `<30-hex>.<pid>-<seq>.tmp` (current).
/// Returns the 30-hex stem if valid.
fn parse_tmp_stem(file_name: &str) -> Option<&str> {
    let body = file_name.strip_suffix(".tmp")?;
    if is_hex(body, NAME_LEN - 2) {
        return Some(body);
    }
    let (stem, tag) = body.split_once('.')?;
    if !is_hex(stem, NAME_LEN - 2) {
        return None;
    }
    let (pid, seq) = tag.split_once('-')?;
    if !pid.is_empty()
        && !seq.is_empty()
        && pid.bytes().all(|b| b.is_ascii_digit())
        && seq.bytes().all(|b| b.is_ascii_digit())
    {
        Some(stem)
    } else {
        None
    }
}

/// Sweeps `entries`, removing unseen entries older than `unseen_grace` (and
/// oldest unseen entries aged at least `min_unseen_age` when remaining unseen
/// entries exceed `max_unseen_bytes`). Never deletes entries named in `names`,
/// currently noted via `live_noted`, queued via `queued`, or modified at or
/// after `start`. Empty 2-hex shard folders are left in place so the writer's
/// `create_dir_all` never races a directory removal.
#[allow(clippy::too_many_arguments)]
fn collect_at(
    entries: &Path,
    names: &HashSet<String>,
    start: SystemTime,
    now: SystemTime,
    unseen_grace: Duration,
    min_unseen_age: Duration,
    max_unseen_bytes: u64,
    live_noted: &dyn Fn(&str) -> bool,
    queued: &dyn Fn(&str) -> bool,
) -> Option<CollectStats> {
    if !is_safe_dir(entries) {
        return None;
    }
    let dirs = std::fs::read_dir(entries).ok()?;
    let mut stats = CollectStats {
        complete: true,
        ..Default::default()
    };
    let mut expired: Vec<Candidate> = Vec::new();
    let mut recent_unseen: Vec<Candidate> = Vec::new();

    for dir in dirs {
        let Ok(dir) = dir else {
            stats.complete = false;
            continue;
        };
        let path = dir.path();
        let name = dir.file_name();
        let Some(short) = name.to_str() else { continue };
        if !is_hex(short, 2) {
            continue;
        }
        if !is_safe_dir(&path) {
            continue;
        }
        let Ok(files) = std::fs::read_dir(&path) else {
            stats.complete = false;
            continue;
        };
        for file in files {
            let Ok(file) = file else {
                stats.complete = false;
                continue;
            };
            let rest = file.file_name();
            let Some(rest) = rest.to_str() else { continue };
            let path = file.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                stats.complete = false;
                continue;
            };
            if is_reparse_or_symlink(&meta) || !meta.is_file() {
                continue;
            }
            if let Some(stem) = parse_tmp_stem(rest) {
                let full_name = format!("{short}{stem}");
                if !queued(&full_name)
                    && meta
                        .modified()
                        .ok()
                        .and_then(|m| now.duration_since(m).ok())
                        .is_some_and(|age| age > STALE_TMP)
                    && let Err(e) = std::fs::remove_file(&path)
                    && e.kind() != std::io::ErrorKind::NotFound
                {
                    stats.complete = false;
                }
                continue;
            }
            if !is_hex(rest, NAME_LEN - 2) {
                continue;
            }
            let full_name = format!("{short}{rest}");
            stats.scanned += 1;
            let Ok(modified) = meta.modified() else {
                stats.complete = false;
                continue;
            };
            if names.contains(&full_name) || live_noted(&full_name) || queued(&full_name) {
                // Refresh mtime of live blobs older than TOUCH_INTERVAL so
                // unseen-blob age reflects last use, not original compile time.
                if now.duration_since(modified).is_ok_and(|age| age > TOUCH_INTERVAL) {
                    touch_mtime(&path, now);
                }
                continue;
            }
            if modified >= start {
                continue;
            }
            let Ok(age) = now.duration_since(modified) else {
                continue;
            };
            let candidate = Candidate {
                path,
                name: full_name,
                len: meta.len(),
                age,
            };
            if age > unseen_grace {
                expired.push(candidate);
            } else {
                recent_unseen.push(candidate);
            }
        }
    }

    // Helper: attempt to unlink one candidate after re-verifying live state,
    // parent shard safety, file safety, and mtime. Returns `Some(deleted_len)`
    // if unlinked (or already gone), or `None` if kept / failed.
    let try_unlink = |candidate: &Candidate, stats: &mut CollectStats| -> Option<u64> {
        if live_noted(&candidate.name) || queued(&candidate.name) {
            return None;
        }
        if let Some(parent) = candidate.path.parent()
            && !is_safe_dir(parent)
        {
            return None;
        }
        let meta = match std::fs::symlink_metadata(&candidate.path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(candidate.len),
            Err(_) => {
                stats.complete = false;
                return None;
            }
        };
        if is_reparse_or_symlink(&meta) || !meta.is_file() {
            return None;
        }
        let Ok(modified) = meta.modified() else {
            stats.complete = false;
            return None;
        };
        if modified >= start {
            return None;
        }
        match std::fs::remove_file(&candidate.path) {
            Ok(()) => {
                stats.deleted += 1;
                stats.deleted_bytes += meta.len();
                Some(candidate.len)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(candidate.len),
            Err(_) => {
                stats.complete = false;
                None
            }
        }
    };

    for candidate in expired {
        if try_unlink(&candidate, &mut stats).is_none() {
            stats.kept_unseen += 1;
            stats.kept_unseen_bytes += candidate.len;
        }
    }

    // Apply the soft byte budget to remaining unseen entries (oldest first,
    // never evicting entries younger than `min_unseen_age`), decrementing
    // remaining bytes only after an actual deletion succeeds.
    let mut remaining_bytes: u64 = recent_unseen.iter().map(|c| c.len).sum();
    if remaining_bytes > max_unseen_bytes {
        recent_unseen.sort_by(|a, b| b.age.cmp(&a.age).then_with(|| a.name.cmp(&b.name)));
    }
    for candidate in recent_unseen {
        if remaining_bytes > max_unseen_bytes
            && candidate.age >= min_unseen_age
            && let Some(freed) = try_unlink(&candidate, &mut stats)
        {
            remaining_bytes = remaining_bytes.saturating_sub(freed);
        } else {
            stats.kept_unseen += 1;
            stats.kept_unseen_bytes += candidate.len;
        }
    }

    Some(stats)
}

fn touch_mtime(path: &Path, when: SystemTime) {
    if let Ok(file) = OpenOptions::new().write(true).open(path) {
        let _ = file.set_times(std::fs::FileTimes::new().set_modified(when));
    }
}

/// Writes `bytes` to `path` via a unique sibling temporary file and atomic
/// rename. Refuses to overwrite a symlink or reparse point.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
        if !is_safe_dir(parent) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "parent directory is a symlink or reparse point",
            ));
        }
    }
    if std::fs::symlink_metadata(path).is_ok_and(|meta| is_reparse_or_symlink(&meta)) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "destination is a symlink or reparse point",
        ));
    }
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let base = path.file_name().and_then(|n| n.to_str()).unwrap_or("tmp");
    let tmp = path.with_file_name(format!(
        ".{base}.tmp-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let written = (|| {
        let mut file = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_data()
    })();
    let renamed = written.and_then(|()| std::fs::rename(&tmp, path));
    if renamed.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    renamed
}

pub(crate) fn is_name(name: &str) -> bool {
    is_hex(name, NAME_LEN)
}

pub(crate) fn is_hex(text: &str, len: usize) -> bool {
    text.len() == len && text.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, FileTimes};
    use std::sync::atomic::{AtomicU64, Ordering};

    fn temp(what: &str) -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "larp-cache-gc-{}-{}-{what}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn set_modified(path: &Path, when: SystemTime) {
        let file = fs::OpenOptions::new().write(true).open(path).unwrap();
        file.set_times(FileTimes::new().set_modified(when)).unwrap();
    }

    fn write_blob(entries: &Path, name: &str, bytes: &[u8], when: SystemTime) -> PathBuf {
        let path = blobs::path_of(entries, name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, bytes).unwrap();
        set_modified(&path, when);
        path
    }

    #[test]
    fn env_parser_honours_opt_out_values() {
        assert!(parse_gc_enabled(None));
        assert!(parse_gc_enabled(Some(OsStr::new("1"))));
        assert!(parse_gc_enabled(Some(OsStr::new(""))));
        assert!(!parse_gc_enabled(Some(OsStr::new("0"))));
        assert!(!parse_gc_enabled(Some(OsStr::new(" 0 "))));
        assert!(!parse_gc_enabled(Some(OsStr::new("false"))));
        assert!(!parse_gc_enabled(Some(OsStr::new("OFF"))));
    }

    #[test]
    fn other_hosts_respect_grace_and_active_locks() {
        let root = temp("hosts");
        let now = SystemTime::now();
        let current = root.join("blobs-0123456789abcdef");
        let recent = root.join("blobs-1111111111111111");
        let stale = root.join("blobs-2222222222222222");
        let locked_stale = root.join("blobs-3333333333333333");
        for dir in [
            &current,
            &recent,
            &stale,
            &locked_stale,
            &root.join("blobs"),
            &root.join("blobs-pix"),
            &root.join("notes"),
        ] {
            fs::create_dir_all(dir).unwrap();
        }
        stamp_last_used_at(&current, now);
        stamp_last_used_at(&recent, now - Duration::from_secs(2 * 24 * 60 * 60));
        stamp_last_used_at(&stale, now - Duration::from_secs(10 * 24 * 60 * 60));
        stamp_last_used_at(&locked_stale, now - Duration::from_secs(10 * 24 * 60 * 60));

        // Simulate a live process holding a shared lease on `locked_stale`.
        let _active = lock_shared(&root, "blobs-3333333333333333").unwrap();

        assert_eq!(prune_host_folders_at(&root, &current, now, HOST_GRACE), 1);
        assert!(current.is_dir());
        assert!(recent.is_dir(), "recently used host must be kept within grace");
        assert!(!stale.exists(), "stale unused host must be removed");
        assert!(locked_stale.is_dir(), "active locked host must never be removed");
        assert!(root.join("blobs").is_dir());
        assert!(root.join("blobs-pix").is_dir());
        assert!(root.join("notes").is_dir());

        drop(_active);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_fallback_folder_removes_nothing() {
        let root = temp("fallback");
        let now = SystemTime::now();
        let other = root.join("blobs-0123456789abcdef");
        fs::create_dir_all(&other).unwrap();
        fs::create_dir_all(root.join("blobs")).unwrap();
        stamp_last_used_at(&other, now - Duration::from_secs(30 * 24 * 60 * 60));
        assert_eq!(prune_host_folders_at(&root, &root.join("blobs"), now, HOST_GRACE), 0);
        assert!(other.is_dir());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn collection_respects_names_live_notes_fresh_grace_and_budget() {
        let root = temp("collect");
        let entries = root.join("blobs-0123456789abcdef");
        fs::create_dir_all(&entries).unwrap();
        let now = SystemTime::now();
        let start = now - Duration::from_secs(60);

        let named_id = format!("ab{}", "1".repeat(30));
        let live_id = format!("ab{}", "2".repeat(30));
        let queued_id = format!("ab{}", "3".repeat(30));
        let fresh_id = format!("ab{}", "4".repeat(30));
        let today_unseen_id = format!("ab{}", "5".repeat(30));
        let mid_old_id = format!("cd{}", "6".repeat(30));
        let mid_newer_id = format!("cd{}", "7".repeat(30));
        let expired_id = format!("ef{}", "8".repeat(30));

        let named = write_blob(&entries, &named_id, &[0u8; 64], now - Duration::from_secs(20 * 86_400));
        let live = write_blob(&entries, &live_id, &[0u8; 64], now - Duration::from_secs(20 * 86_400));
        let queued = write_blob(&entries, &queued_id, &[0u8; 64], now - Duration::from_secs(20 * 86_400));
        let fresh = write_blob(&entries, &fresh_id, &[0u8; 64], now - Duration::from_secs(5));
        // Unseen, < MIN_UNSEEN_AGE (12 h): never evicted even over budget.
        let today_unseen = write_blob(&entries, &today_unseen_id, &[0u8; 100], now - Duration::from_secs(12 * 3600));
        // Unseen, within UNSEEN_GRACE but >= MIN_UNSEEN_AGE: oldest evicted when over 150-byte budget.
        let mid_old = write_blob(&entries, &mid_old_id, &[0u8; 100], now - Duration::from_secs(5 * 86_400));
        let mid_newer = write_blob(&entries, &mid_newer_id, &[0u8; 40], now - Duration::from_secs(2 * 86_400));
        // Unseen, past UNSEEN_GRACE (10 d): always deleted.
        let expired = write_blob(&entries, &expired_id, &[0u8; 64], now - Duration::from_secs(10 * 86_400));

        let names = HashSet::from([named_id]);
        let stats = collect_at(
            &entries,
            &names,
            start,
            now,
            UNSEEN_GRACE,
            MIN_UNSEEN_AGE,
            150,
            &|name| name == live_id,
            &|name| name == queued_id,
        )
        .unwrap();

        assert!(stats.complete);
        assert_eq!(stats.deleted, 2);
        assert!(named.is_file(), "named entry kept");
        assert!(live.is_file(), "entry noted during scan kept");
        assert!(queued.is_file(), "queued entry kept");
        assert!(fresh.is_file(), "entry written after process start kept");
        assert!(today_unseen.is_file(), "entry younger than MIN_UNSEEN_AGE kept");
        assert!(mid_newer.is_file(), "newer entry fitting within budget kept");
        assert!(!mid_old.exists(), "oldest over-budget unseen entry evicted");
        assert!(!expired.exists(), "expired unseen entry evicted");
        assert!(entries.join("ef").is_dir(), "empty 2-hex shard dir kept to avoid writer race");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn collection_handles_unique_and_legacy_tmp_files_and_queued_guard() {
        let root = temp("tmp");
        let entries = root.join("blobs-0123456789abcdef");
        fs::create_dir_all(&entries).unwrap();
        let now = SystemTime::now();
        let start = now - Duration::from_secs(10);

        let id1 = format!("ef{}", "a".repeat(30));
        let id2 = format!("ef{}", "b".repeat(30));
        let id3 = format!("ef{}", "c".repeat(30));

        let unique_tmp = blobs::temp_path_of(&blobs::path_of(&entries, &id1));
        fs::create_dir_all(unique_tmp.parent().unwrap()).unwrap();
        fs::write(&unique_tmp, b"half").unwrap();
        set_modified(&unique_tmp, now - STALE_TMP - Duration::from_secs(60));

        let queued_tmp = blobs::temp_path_of(&blobs::path_of(&entries, &id2));
        fs::write(&queued_tmp, b"active").unwrap();
        set_modified(&queued_tmp, now - STALE_TMP - Duration::from_secs(60));

        let legacy_tmp = blobs::path_of(&entries, &id3).with_extension("tmp");
        fs::write(&legacy_tmp, b"old").unwrap();
        set_modified(&legacy_tmp, now - STALE_TMP - Duration::from_secs(60));

        let fresh_tmp = blobs::temp_path_of(&blobs::path_of(&entries, &id3));
        fs::write(&fresh_tmp, b"writing").unwrap();
        set_modified(&fresh_tmp, now - Duration::from_secs(5));

        collect_at(
            &entries,
            &HashSet::new(),
            start,
            now,
            UNSEEN_GRACE,
            MIN_UNSEEN_AGE,
            MAX_UNSEEN_BYTES,
            &|_| false,
            &|name| name == id2,
        )
        .unwrap();

        assert!(!unique_tmp.exists(), "stale unique tmp removed");
        assert!(queued_tmp.is_file(), "queued tmp kept");
        assert!(!legacy_tmp.exists(), "stale legacy tmp removed");
        assert!(fresh_tmp.is_file(), "fresh tmp kept");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn gc_state_handles_key_change_rollback_interval_and_incomplete_retry() {
        let root = temp("state");
        let entries = root.join("blobs-0123456789abcdef");
        fs::create_dir_all(&entries).unwrap();
        let t0 = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let key_a = "a".repeat(32);
        let key_b = "b".repeat(32);

        assert!(should_sweep(None, &key_a, t0, SWEEP_INTERVAL));

        write_gc_state(&entries, &key_a, t0, true).unwrap();
        let state = read_gc_state(&entries).unwrap();
        assert!(!should_sweep(Some(&state), &key_a, t0 + Duration::from_secs(3600), SWEEP_INTERVAL));
        assert!(
            should_sweep(Some(&state), &key_b, t0 + Duration::from_secs(60), SWEEP_INTERVAL),
            "different build key (upgrade or rollback) must trigger sweep"
        );
        assert!(
            should_sweep(Some(&state), &key_a, t0 + SWEEP_INTERVAL, SWEEP_INTERVAL),
            "same build key re-sweeps after SWEEP_INTERVAL to collect newly aged blobs"
        );

        // Incomplete sweep must retry on the next eligible run.
        write_gc_state(&entries, &key_a, t0, false).unwrap();
        let incomplete = read_gc_state(&entries).unwrap();
        assert!(should_sweep(Some(&incomplete), &key_a, t0 + Duration::from_secs(1), SWEEP_INTERVAL));

        // Wildly-future clock stamp (> UNSEEN_GRACE ahead) must not wedge GC forever.
        write_gc_state(&entries, &key_a, t0 + UNSEEN_GRACE + Duration::from_secs(3600), true).unwrap();
        let future = read_gc_state(&entries).unwrap();
        assert!(should_sweep(Some(&future), &key_a, t0, SWEEP_INTERVAL));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn unstamped_pre_patch_host_folder_gets_full_grace_on_first_sight() {
        let root = temp("prepatch-host");
        let now = SystemTime::now();
        let current = root.join("blobs-0123456789abcdef");
        let legacy = root.join("blobs-aaaaaaaaaaaaaaaa");
        fs::create_dir_all(&current).unwrap();
        fs::create_dir_all(&legacy).unwrap();
        stamp_last_used_at(&current, now);
        // `legacy` has no `.last-used` marker yet (pre-patch folder).
        assert_eq!(prune_host_folders_at(&root, &current, now, HOST_GRACE), 0);
        assert!(legacy.is_dir(), "unstamped pre-patch host folder must not be deleted on first launch");
        assert!(legacy.join(LAST_USED_FILE).is_file(), "first sight must stamp .last-used");

        // Still kept within HOST_GRACE, removed once grace expires.
        assert_eq!(
            prune_host_folders_at(&root, &current, now + Duration::from_secs(3 * 86_400), HOST_GRACE),
            0
        );
        assert!(legacy.is_dir());
        assert_eq!(
            prune_host_folders_at(&root, &current, now + Duration::from_secs(8 * 86_400), HOST_GRACE),
            1
        );
        assert!(!legacy.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn collection_refreshes_mtime_of_old_seen_blobs() {
        let root = temp("touch-seen");
        let entries = root.join("blobs-0123456789abcdef");
        fs::create_dir_all(&entries).unwrap();
        let now = SystemTime::now();
        let start = now - Duration::from_secs(60);
        let id = format!("ab{}", "9".repeat(30));
        let path = write_blob(&entries, &id, &[0u8; 32], now - Duration::from_secs(20 * 86_400));

        let names = HashSet::from([id]);
        collect_at(
            &entries,
            &names,
            start,
            now,
            UNSEEN_GRACE,
            MIN_UNSEEN_AGE,
            MAX_UNSEEN_BYTES,
            &|_| false,
            &|_| false,
        )
        .unwrap();

        let refreshed = fs::metadata(&path).unwrap().modified().unwrap();
        assert!(
            now.duration_since(refreshed).unwrap_or_default() < Duration::from_secs(60),
            "seen blob older than TOUCH_INTERVAL should have its mtime refreshed"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn overflow_last_used_timestamp_does_not_panic() {
        let root = temp("overflow-ts");
        let dir = root.join("blobs-0123456789abcdef");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(LAST_USED_FILE), format!("{}\n", u64::MAX)).unwrap();
        // Falls back to marker mtime cleanly instead of panicking on SystemTime overflow.
        assert!(read_stamped_last_used(&dir).is_some());
        let _ = fs::remove_dir_all(&root);
    }
}
