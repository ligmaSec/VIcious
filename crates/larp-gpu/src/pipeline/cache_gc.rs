//! Keeps the pipeline cache from stacking up across builds.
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
//! Two passes run once a run, after the menu's warm-up has drained:
//!
//! - `prune_host_folders_at` removes the `blobs-<host>` folders of
//!   other vkd3d-proton builds, shader interface keys and driver cache
//!   UUIDs. Nothing in them can be used by this host.
//! - `run_after_warmup` keeps the entries whose names this build's
//!   warm-up produced. A manifest of those names is written beside them
//!   (`manifests/<key>.names`), and an entry that is not in it and was
//!   written before this process began is removed. A `.done` marker is
//!   written first, so a manifest is never used before a warm-up has
//!   actually drained; a `.cleaned` marker keeps later runs of the same
//!   build from scanning again.
//!
//! The manifest's key is the translator build (`shader_cache::build_id`)
//! and a fingerprint of the replacement shaders, which change the DXIL a
//! pipeline is named by without changing the translator's build. A run
//! with `LARP_SKIP_PIPELINES` (or `LARP_LEAVE_OUT`) is not used: its
//! warm-up deliberately leaves pipelines out, so its manifest would be
//! incomplete. `LARP_CACHE_GC=0` turns all of it off.

use std::collections::{HashMap, HashSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, Once, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use super::blobs;

/// The manifest's format, part of its key. Bumped when the sweep's own
/// rules change, so a manifest a broken or older sweep marked `.cleaned`
/// is not trusted again.
const MANIFEST_FORMAT: &str = "larp-pipeline-cache-manifest-v2";
/// The folder of the manifests, under the pipelines' folder.
const MANIFESTS: &str = "manifests";
/// A blob name is 32 lower-case hex digits (`super::blobs::name`).
const NAME_LEN: usize = 32;
/// A `.tmp` file a killed writer left is removed after this.
const STALE_TMP: Duration = Duration::from_secs(24 * 60 * 60);

/// This run's names: those seen, those the manifest already holds, and
/// those not written to it yet. `written` is filled from the manifest when
/// it is first needed; `noted` is this run's names.
#[derive(Default)]
struct State {
    loaded: bool,
    noted: HashSet<String>,
    written: HashSet<String>,
    pending: Vec<String>,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);
/// When this process started; entries written since are never swept, so a
/// run and the sweep can never race over a file this run just wrote.
static START: OnceLock<SystemTime> = OnceLock::new();
/// What the executable was built from (`larp`'s stamp): a new build can
/// give a pipeline a new name without changing the translator's build.
static BUILD: OnceLock<String> = OnceLock::new();
/// The sweep runs at most once a process.
static WARMED: Once = Once::new();
/// Whether the switches that make the warm-up incomplete are set (read once).
static ENABLED: OnceLock<bool> = OnceLock::new();

fn enabled() -> bool {
    *ENABLED.get_or_init(|| {
        if std::env::var_os("LARP_CACHE_GC").is_some_and(|v| v == "0") {
            tracing::info!(
                "pipeline cache: LARP_CACHE_GC=0, old entries and host folders are kept"
            );
            return false;
        }
        for name in ["LARP_SKIP_PIPELINES", "LARP_LEAVE_OUT"] {
            if std::env::var_os(name).is_some_and(|v| !v.is_empty()) {
                tracing::info!(
                    switch = name,
                    "pipeline cache: pipelines are skipped, so this run does not sweep old entries"
                );
                return false;
            }
        }
        true
    })
}

/// Remembers when this process began, what it was built from, and whether
/// the sweep is enabled.
pub(crate) fn init(build: &str) {
    let _ = START.set(SystemTime::now());
    let _ = BUILD.set(build.to_owned());
    let _ = enabled();
}

/// Whether names are waiting to be written to the manifest.
pub(crate) fn waiting() -> bool {
    STATE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_some_and(|s| !s.pending.is_empty())
}

/// The name a host pipeline was made (or passed over) by: one of the
/// manifest's names. Called from `super::blobs::pipeline` before it tests
/// whether the entry is on disk, so a passed-over pipeline is listed too.
pub(crate) fn note(name: &str) {
    if !is_name(name) || blobs::dir().is_none() || !enabled() {
        return;
    }
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let state = state.get_or_insert_with(State::default);
    if state.noted.insert(name.to_owned()) {
        state.pending.push(name.to_owned());
    }
}

/// Writes the names not on the manifest yet. The `false` return means the
/// manifest could not be written; the names are kept for the next try.
pub(crate) fn flush() -> bool {
    if !enabled() {
        return true;
    }
    let Some(dir) = blobs::dir() else { return true };
    {
        let state = STATE.lock().unwrap_or_else(|e| e.into_inner());
        if state.as_ref().is_none_or(|s| s.pending.is_empty()) {
            return true;
        }
    }
    let Some(key) = manifest_key() else {
        tracing::debug!("pipeline cache: the manifest's key is not known yet, its names are kept");
        return false;
    };
    let path = names_path(dir, &key);
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let state = state.get_or_insert_with(State::default);
    if !state.loaded {
        match read_names(&path) {
            Ok(names) => state.written.extend(names),
            Err(e) => {
                tracing::warn!(error = %e, path = %path.display(), "pipeline cache: the manifest does not read");
                return false;
            }
        }
        state.loaded = true;
    }
    let fresh: Vec<String> = std::mem::take(&mut state.pending)
        .into_iter()
        .filter(|name| !state.written.contains(name))
        .collect();
    if fresh.is_empty() {
        return true;
    }
    let mut names: Vec<&str> = state.written.iter().map(String::as_str).collect();
    names.extend(fresh.iter().map(String::as_str));
    names.sort_unstable();
    let mut text = String::with_capacity(names.iter().map(|name| name.len() + 1).sum());
    for name in names {
        text.push_str(name);
        text.push('\n');
    }
    match write_atomic(&path, text.as_bytes()) {
        Ok(()) => {
            state.written.extend(fresh);
            true
        }
        Err(e) => {
            state.pending.extend(fresh);
            tracing::warn!(error = %e, path = %path.display(), "pipeline cache: the manifest is not written");
            false
        }
    }
}

/// Called once a second by the host's sweep, with the list's save: writes
/// the names seen since the last time, so a killed run keeps them.
pub(crate) fn save_soon() {
    let _ = flush();
}

/// At the end of a run: the names seen since the last save.
pub(crate) fn end() {
    let _ = flush();
}

/// The menu's warm-up has drained: sweep the cache, on a thread of its
/// own, below the title's work. Called once from `super::make::progress`.
pub(crate) fn warmup_finished() {
    if !enabled() {
        return;
    }
    WARMED.call_once(|| {
        let spawned = std::thread::Builder::new()
            .name("larp-cache-gc".into())
            .spawn(run_after_warmup);
        if let Err(e) = spawned {
            tracing::warn!(error = %e, "pipeline cache: no thread to sweep old entries");
        }
    });
}

fn run_after_warmup() {
    let Some(dir) = blobs::dir().cloned() else {
        return;
    };
    if crate::pix::capturing() {
        tracing::debug!("pipeline cache: a capture run keeps its entries apart, nothing is swept");
        return;
    }
    let Some(entries) = blobs::entries_dir() else {
        return;
    };
    let began = Instant::now();
    let hosts = prune_host_folders_at(&dir, &entries);
    if hosts > 0 {
        tracing::info!(
            folders = hosts,
            "pipeline cache: the entries of other hosts are removed"
        );
    }
    if !flush() {
        return;
    }
    let Some(key) = manifest_key() else {
        tracing::warn!("pipeline cache: no manifest key, old entries are kept");
        return;
    };
    if cleaned(&dir, &key) {
        tracing::debug!(
            key,
            "pipeline cache: this build's entries were swept already"
        );
        prune_old_manifests(&dir, &key);
        return;
    }
    if !write_done(&dir, &key) {
        return;
    }
    let mut names = read_names(&names_path(&dir, &key)).unwrap_or_default();
    names.extend(seen_snapshot());
    if names.is_empty() {
        tracing::warn!(
            key,
            "pipeline cache: the manifest is empty, old entries are kept"
        );
        return;
    }
    let before = names.len();
    let Some((scanned, deleted, bytes)) = collect_at(
        &entries,
        &names,
        *START.get_or_init(SystemTime::now),
        &blobs::queued,
    ) else {
        tracing::warn!(key, "pipeline cache: the entries' folder does not read, it is not swept");
        return;
    };
    if write_cleaned(&dir, &key).is_err() {
        tracing::warn!(key, "pipeline cache: the sweep's marker is not written");
    }
    prune_old_manifests(&dir, &key);
    tracing::info!(
        key,
        names = before,
        scanned,
        deleted,
        deleted_mb = format_args!("{:.1}", bytes as f64 / 1e6),
        hosts,
        ms = began.elapsed().as_millis() as u64,
        "pipeline cache: entries this build does not name are removed"
    );
}

/// The manifest for the translator, replacements and executable in use, as
/// 32 hex digits: the translator's build, whose DXIL the names are made
/// from, a fingerprint of the replacement shaders, which swaps that DXIL
/// (`crate::shader_replace::apply`) without changing the build, and the
/// executable's stamp, since a change in the layer can change a name too.
fn manifest_key() -> Option<String> {
    let build = crate::shader_cache::build_id();
    let replacements = crate::shader_replace::fingerprint()?;
    let executable = BUILD.get().map(String::as_bytes).unwrap_or_default();
    let mut hash = blake3::Hasher::new();
    hash.update(&(MANIFEST_FORMAT.len() as u64).to_le_bytes());
    hash.update(MANIFEST_FORMAT.as_bytes());
    hash.update(build);
    hash.update(&replacements);
    hash.update(&(executable.len() as u64).to_le_bytes());
    hash.update(executable);
    let key = hash.finalize().to_hex()[..32].to_owned();
    tracing::debug!(
        key,
        build = %build.iter().map(|b| format!("{b:02x}")).collect::<String>(),
        replacements = %replacements.iter().map(|b| format!("{b:02x}")).collect::<String>(),
        "pipeline cache: this run's manifest"
    );
    Some(key)
}

fn manifests(dir: &Path) -> PathBuf {
    dir.join(MANIFESTS)
}

fn names_path(dir: &Path, key: &str) -> PathBuf {
    manifests(dir).join(format!("{key}.names"))
}

fn done_path(dir: &Path, key: &str) -> PathBuf {
    manifests(dir).join(format!("{key}.done"))
}

fn cleaned_path(dir: &Path, key: &str) -> PathBuf {
    manifests(dir).join(format!("{key}.cleaned"))
}

/// Marks the manifest complete: it was written after a warm-up that
/// drained, so every entry this build names is in it.
fn write_done(dir: &Path, key: &str) -> bool {
    let names = match read_names(&names_path(dir, key)) {
        Ok(names) => names,
        Err(e) => {
            tracing::warn!(error = %e, "pipeline cache: the manifest does not read, it is not marked done");
            return false;
        }
    };
    if names.is_empty() {
        return false;
    }
    let text = format!("{MANIFEST_FORMAT}\nnames={}\n", names.len());
    match write_atomic(&done_path(dir, key), text.as_bytes()) {
        Ok(()) => true,
        Err(e) => {
            tracing::warn!(error = %e, "pipeline cache: the manifest is not marked done");
            false
        }
    }
}

/// Whether a completed sweep has already run for this manifest, and no
/// new name has been added to it since: a name new to this build (a code
/// change that renames pipelines, say) means there may be entries to
/// remove now, so the sweep runs again.
fn cleaned(dir: &Path, key: &str) -> bool {
    let (Ok(done), Ok(cleaned), Ok(names)) = (
        modified(&done_path(dir, key)),
        modified(&cleaned_path(dir, key)),
        modified(&names_path(dir, key)),
    ) else {
        return false;
    };
    cleaned >= done && names <= done
}

fn write_cleaned(dir: &Path, key: &str) -> std::io::Result<()> {
    let text = format!("{MANIFEST_FORMAT}\n");
    write_atomic(&cleaned_path(dir, key), text.as_bytes())
}

fn modified(path: &Path) -> std::io::Result<SystemTime> {
    std::fs::metadata(path)?.modified()
}

fn seen_snapshot() -> HashSet<String> {
    STATE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map(|state| state.noted.clone())
        .unwrap_or_default()
}

/// The `blobs-<host>` folders of other hosts, removed. `blobs` (the host
/// could not be read) and `blobs-pix` (a capture run) are kept, and if this
/// run's entries are in either, nothing is removed: a failed host read must
/// not delete the entries a successful one wrote.
fn prune_host_folders_at(dir: &Path, current: &Path) -> usize {
    let name = current
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    if name == "blobs" || name == "blobs-pix" {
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
        if !is_hex(host, 16) {
            continue;
        }
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_symlink() || !kind.is_dir() {
            continue;
        }
        match std::fs::remove_dir_all(&path) {
            Ok(()) => {
                removed += 1;
                tracing::debug!(folder = %path.display(), "pipeline cache: another host's entries are removed");
            }
            Err(e) => {
                tracing::warn!(error = %e, folder = %path.display(), "pipeline cache: another host's folder is not removed")
            }
        }
    }
    removed
}

/// Removes the entries of `entries` that `names` does not hold and that
/// were written before `start`; `queued` says what the writer still has.
/// Returns how many and their bytes.
fn collect_at(
    entries: &Path,
    names: &HashSet<String>,
    start: SystemTime,
    queued: &dyn Fn(&str) -> bool,
) -> Option<(u64, u64, u64)> {
    let dirs = std::fs::read_dir(entries).ok()?;
    let now = SystemTime::now();
    let (mut scanned, mut deleted, mut bytes) = (0, 0, 0);
    for dir in dirs.flatten() {
        let path = dir.path();
        let Ok(kind) = dir.file_type() else { continue };
        if kind.is_symlink() || !kind.is_dir() {
            continue;
        }
        let name = dir.file_name();
        let Some(short) = name.to_str() else { continue };
        if !is_hex(short, 2) {
            continue;
        }
        let Ok(files) = std::fs::read_dir(&path) else {
            continue;
        };
        for file in files.flatten() {
            let rest = file.file_name();
            let Some(rest) = rest.to_str() else { continue };
            let path = file.path();
            let Ok(kind) = file.file_type() else { continue };
            if kind.is_symlink() || !kind.is_file() {
                continue;
            }
            if let Some(stem) = rest.strip_suffix(".tmp") {
                if is_hex(stem, NAME_LEN - 2) && is_older_than(&path, now, STALE_TMP) {
                    let _ = std::fs::remove_file(&path);
                }
                continue;
            }
            // The file name is the name without its first two digits, which
            // are the name of the folder it is in (`super::blobs::path_of`).
            if !is_hex(rest, NAME_LEN - 2) {
                continue;
            }
            let name = format!("{short}{rest}");
            scanned += 1;
            if names.contains(&name) || queued(&name) {
                continue;
            }
            let Ok(meta) = file.metadata() else { continue };
            let Ok(modified) = meta.modified() else {
                continue;
            };
            if modified >= start {
                continue;
            }
            if std::fs::remove_file(&path).is_ok() {
                deleted += 1;
                bytes += meta.len();
            }
        }
        // A two-hex folder that is empty now.
        let _ = std::fs::remove_dir(&path);
    }
    Some((scanned, deleted, bytes))
}

fn is_older_than(path: &Path, now: SystemTime, age: Duration) -> bool {
    std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|modified| now.duration_since(modified).ok())
        .is_some_and(|old| old > age)
}

/// A manifest's names; an empty set with no file.
fn read_names(path: &Path) -> std::io::Result<HashSet<String>> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(HashSet::new()),
        Err(e) => return Err(e),
    };
    Ok(text
        .lines()
        .filter(|line| is_name(line))
        .map(str::to_owned)
        .collect())
}

/// Keeps this build's manifest and one before it (for a rollback); the
/// files of the others are removed.
fn prune_old_manifests(dir: &Path, current: &str) {
    let Ok(entries) = std::fs::read_dir(manifests(dir)) else {
        return;
    };
    let mut keys: HashMap<String, SystemTime> = HashMap::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some(key) = name.split_once('.').map(|(key, _)| key) else {
            continue;
        };
        if !is_name(key) || key == current {
            continue;
        }
        let modified = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        keys.entry(key.to_owned())
            .and_modify(|at| *at = (*at).max(modified))
            .or_insert(modified);
    }
    let mut keys: Vec<(String, SystemTime)> = keys.into_iter().collect();
    keys.sort_by_key(|(_, at)| std::cmp::Reverse(*at));
    for (key, _) in keys.into_iter().skip(1) {
        for suffix in [".names", ".done", ".cleaned"] {
            let path = manifests(dir).join(format!("{key}{suffix}"));
            let _ = std::fs::remove_file(&path);
        }
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let tmp = path.with_extension(format!(
        "tmp-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let written = (|| {
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()
    })();
    let renamed = written.and_then(|()| std::fs::rename(&tmp, path));
    if renamed.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    renamed
}

fn is_name(name: &str) -> bool {
    is_hex(name, NAME_LEN)
}

fn is_hex(text: &str, len: usize) -> bool {
    text.len() == len
        && text
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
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

    fn age(path: &Path, age: Duration) {
        let file = fs::OpenOptions::new().write(true).open(path).unwrap();
        file.set_times(FileTimes::new().set_modified(SystemTime::now() - age))
            .unwrap();
    }

    #[test]
    fn other_hosts_are_removed() {
        let root = temp("hosts");
        let current = root.join("blobs-0123456789abcdef");
        for name in [
            "blobs-0123456789abcdef",
            "blobs-fedcba9876543210",
            "blobs",
            "blobs-pix",
            "notes",
        ] {
            fs::create_dir_all(root.join(name)).unwrap();
        }
        assert_eq!(prune_host_folders_at(&root, &current), 1);
        assert!(current.is_dir());
        assert!(!root.join("blobs-fedcba9876543210").exists());
        assert!(root.join("blobs").is_dir());
        assert!(root.join("blobs-pix").is_dir());
        assert!(root.join("notes").is_dir());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_fallback_folder_removes_nothing() {
        let root = temp("fallback");
        fs::create_dir_all(root.join("blobs-0123456789abcdef")).unwrap();
        assert_eq!(prune_host_folders_at(&root, &root.join("blobs")), 0);
        assert!(root.join("blobs-0123456789abcdef").is_dir());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn collection_keeps_named_and_new_entries() {
        let root = temp("collect");
        let entries = root.join("blobs");
        let short = entries.join("ab");
        fs::create_dir_all(&short).unwrap();
        let named_rest = "a".repeat(30);
        let dead_rest = "b".repeat(30);
        let fresh_rest = "c".repeat(30);
        let named = short.join(&named_rest);
        let dead = short.join(&dead_rest);
        let fresh = short.join(&fresh_rest);
        for path in [&named, &dead, &fresh] {
            fs::write(path, b"blob").unwrap();
        }
        age(&named, Duration::from_secs(60));
        age(&dead, Duration::from_secs(60));
        let start = SystemTime::now() - Duration::from_secs(5);
        let names = HashSet::from([format!("ab{named_rest}")]);
        let (_, deleted, _) = collect_at(&entries, &names, start, &|_| false).unwrap();
        assert_eq!(deleted, 1);
        assert!(named.is_file());
        assert!(!dead.exists());
        assert!(fresh.is_file(), "a file written by this run is kept");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn collection_keeps_queued_entries() {
        let root = temp("queued");
        let entries = root.join("blobs");
        let short = entries.join("cd");
        fs::create_dir_all(&short).unwrap();
        let rest = "b".repeat(30);
        let path = short.join(&rest);
        fs::write(&path, b"blob").unwrap();
        age(&path, Duration::from_secs(60));
        let start = SystemTime::now();
        let queued_name = format!("cd{rest}");
        let (_, deleted, _) = collect_at(&entries, &HashSet::new(), start, &|name| {
            name == queued_name
        })
        .unwrap();
        assert_eq!(deleted, 0);
        assert!(path.is_file());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn collection_keeps_temporary_files_until_they_are_stale() {
        let root = temp("tmp");
        let entries = root.join("blobs");
        let short = entries.join("ef");
        fs::create_dir_all(&short).unwrap();
        let path = short.join(format!("{}.tmp", "c".repeat(30)));
        fs::write(&path, b"half").unwrap();
        let start = SystemTime::now();
        let (_, deleted, _) = collect_at(&entries, &HashSet::new(), start, &|_| false).unwrap();
        assert_eq!(deleted, 0);
        assert!(
            path.is_file(),
            "a temporary file this run may write is kept"
        );
        age(&path, STALE_TMP + Duration::from_secs(1));
        collect_at(&entries, &HashSet::new(), start, &|_| false).unwrap();
        assert!(!path.exists(), "a stale temporary file is removed");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn manifests_ignore_a_torn_last_line() {
        let root = temp("names");
        let path = names_path(&root, "0123456789abcdef0123456789abcdef");
        write_atomic(&path, b"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\nbbbb").unwrap();
        let names = read_names(&path).unwrap();
        assert!(names.contains("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"));
        assert_eq!(names.len(), 1);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_cleaned_marker_must_be_newer_than_done_and_names() {
        let root = temp("cleaned");
        let key = "0123456789abcdef0123456789abcdef";
        write_atomic(&names_path(&root, key), b"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n").unwrap();
        std::thread::sleep(Duration::from_millis(20));
        write_atomic(&done_path(&root, key), b"done\n").unwrap();
        assert!(!cleaned(&root, key));
        std::thread::sleep(Duration::from_millis(20));
        write_atomic(&cleaned_path(&root, key), b"done\n").unwrap();
        assert!(cleaned(&root, key));
        std::thread::sleep(Duration::from_millis(20));
        write_atomic(
            &names_path(&root, key),
            b"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaabbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\n",
        )
        .unwrap();
        assert!(!cleaned(&root, key), "a name new since the sweep runs it again");
        let _ = fs::remove_dir_all(&root);
    }
}
