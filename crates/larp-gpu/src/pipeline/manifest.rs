//! The warm manifest: for each title pipeline made in an earlier run of the
//! same build, the name of its blob on disk (`super::blobs::name`), so that a
//! start after the first passes over a graphics/mesh pipeline made only for
//! its blob (`super::make`, `Pending::make`) without translating its shaders
//! or describing its host pipeline (`HostPipeline::new`) to learn that name.
//!
//! Ported from LarpCity (`gamingwithhomie69/larpcity` `pipeline/manifest.rs`)
//! and `skuza-oss/vodka` (GPL-3.0-or-later), adapted to mythical-larp's shader
//! cache identity, replacement fingerprint, cache GC, and runtime switches.
//!
//! A blob's name is a hash of the host description, which follows from the
//! title pipeline's key only for one build of everything between them: the
//! executable (translator, root signatures, the host's description of the
//! state), the translator's build & settings (`crate::shader_cache::build_id`),
//! the shader replacements (`crate::shader_replace::fingerprint`), host
//! pipeline capabilities & static sampler mode, the host's D3D12 runtime
//! modules, and every non-runtime `LARP_*` / `VKD3D_*` environment variable.
//! The file holds a BLAKE3 hash of all of them ([`Parts`]); a file of another
//! identity is not read, and the next save writes it anew. A name produced
//! after static sampler list overflow (`run_own`) is never kept ([`note`]).
//! A pipeline passed over by the manifest still has its blob checked on disk
//! (`super::blobs::on_disk`) and noted in `super::cache_gc`, so missing blobs
//! are rebuilt and live blobs are never evicted by cache GC.
//!
//! The file, `warm-manifest-v1.bin` beside the blobs: [`MAGIC`], the
//! BLAKE3 digest of the records keyed by the build identity (32 bytes),
//! then pairs of 16-byte pipeline and blob keys. Damaged or incomplete
//! records invalidate the file. It is written whole via `super::cache_gc::write_atomic` whenever creations are
//! saved (`super::blobs::save_created`) and something changed.
//!
//! `LARP_WARM_MANIFEST`: unset, empty, `1`, `on`, `true` or `yes` on;
//! `0`, `off`, `false` or `no` off; `verify` makes each pipeline the manifest
//! would pass over anyway and warns of any entry whose name differs. Any
//! other value warns and is on.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

const FILE: &str = "warm-manifest-v1.bin";
const MAGIC: &[u8; 8] = b"VICMAN01";
/// The first of the identity's parts: a change of the format or of what a
/// name follows from changes it.
const VERSION: &[u8] = b"warm-manifest-v1";
const IDENTITY: usize = 32;
const HEADER: usize = MAGIC.len() + IDENTITY;
const RECORD: usize = 32;

/// Environment variables that change nothing a pipeline blob's name follows
/// from: runtime knobs, logging, UI/presentation toggles, diagnostics, and
/// this switch itself. Anything not listed here (including all
/// `larp_shader::SWITCHES`, `LARP_SHADER_REPLACE`, `LARP_PIX`, `LARP_WARP`,
/// `LARP_D3D12_*`, `LARP_SKIP_PIPELINES`, and `VKD3D_*`) is hashed into the
/// manifest identity.
const RUNTIME_ONLY: [&str; 28] = [
    "LARP_SAMPLER_PIN",
    "LARP_WARM_MANIFEST",
    "LARP_CACHE_GC",
    "LARP_KEEP_DRAWN",
    "LARP_WORKER_STACK_MB",
    "LARP_LOG",
    "LARP_CARD_TIMES",
    "LARP_GPU_TIMING",
    "LARP_ASK_WHY",
    "LARP_STALL_S",
    "LARP_PERF_OVERLAY",
    "LARP_PERF_OVERLAY_SCALE",
    "LARP_PERF_LOWS",
    "LARP_BOOT_SCREEN",
    "LARP_VRAM_LOG",
    "LARP_TRANSFER_STATS",
    "LARP_HDR_UI_WHITE",
    "LARP_GAME_LANGUAGE",
    "LARP_VSYNC",
    "LARP_TEARING",
    "LARP_CAPTURE",
    "LARP_INPUT_SCRIPT",
    "LARP_LAUNCH_CUSTOM",
    "LARP_CLI_OPTIONS",
    "LARP_CUSTOM_OPTIONS",
    "LARP_F10_RESTARTED",
    "LARP_RELAUNCHED_FROM",
    "LARP_STARTED",
];

/// Prefixes of variables that change nothing a blob's name follows from.
const RUNTIME_ONLY_PREFIXES: [&str; 8] = [
    "LARP_LOG_",
    "LARP_TRACY_",
    "LARP_CAPTURE_",
    "LARP_INPUT_",
    "LARP_HOST_",
    "LARP_START_",
    "LARP_RELAUNCH_",
    "LARP_RESTART_",
];

/// `LARP_WARM_MANIFEST`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    Off,
    On,
    Verify,
}

/// The words `LARP_WARM_MANIFEST` takes.
const WORDS: [&str; 9] = ["0", "off", "false", "no", "1", "on", "true", "yes", "verify"];

/// `LARP_WARM_MANIFEST`'s mode: on unless an off word or `verify`; a value
/// that is none of [`WORDS`] warns and is on.
fn parse_mode(value: Option<&OsStr>) -> Mode {
    let Some(raw) = value else { return Mode::On };
    let lossy = raw.to_string_lossy();
    let said = lossy.trim();
    if said.is_empty() {
        return Mode::On;
    }
    match WORDS.iter().copied().find(|w| w.eq_ignore_ascii_case(said)) {
        Some("0" | "off" | "false" | "no") => Mode::Off,
        Some("verify") => Mode::Verify,
        Some(_) => Mode::On,
        None => {
            tracing::warn!(
                "LARP_WARM_MANIFEST: {raw:?} is none of {}; ignored",
                WORDS.join(", ")
            );
            Mode::On
        }
    }
}

/// What `Pending::make` does with a pipeline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Warm {
    /// Describes and makes it as without a manifest (`blobs::unless_on_disk`).
    Normal,
    /// Passes it over: its blob is on disk under the name the manifest has.
    Skip,
    /// Describes it as without a manifest and checks the name against it.
    Verify,
}

/// What `Pending::make` does with a pipeline made only for its blob
/// (`warming`), given whether the manifest has a name for it (`listed`) and
/// whether a blob of that name is on disk.
pub(crate) fn warm_decision(mode: Mode, warming: bool, listed: bool, on_disk: bool) -> Warm {
    if !warming || !listed || !on_disk {
        return Warm::Normal;
    }
    match mode {
        Mode::Off => Warm::Normal,
        Mode::On => Warm::Skip,
        Mode::Verify => Warm::Verify,
    }
}

// A successful retry describes a different recipe. This includes a retry
// passed over by the ordinary blob check, where no HostPipeline is returned.
thread_local! {
    static FALLBACK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(super) fn fallback() {
    FALLBACK.set(true);
}

pub(super) fn take_fallback() -> bool {
    FALLBACK.replace(false)
}

/// Keep the title key unchanged for recorded/drawn lists. The manifest also
/// needs the effective per-program rules (including reflection stability and
/// mesh choices), which the global shader-cache build deliberately excludes.
pub(super) fn pipeline_key(key: &str, shaders: &[std::sync::Arc<super::Shader>], quad: bool) -> Option<String> {
    let constants = !quad
        && shaders.iter().all(|s| {
            crate::shader_replace::second(&s.hash).is_none()
                && (!crate::rr::bypass_enabled() || crate::shader_replace::rr_bypass(&s.hash).is_none())
        });
    let mut hash = blake3::Hasher::new();
    hash.update(key.as_bytes());
    hash.update(&[u8::from(quad)]);
    for s in shaders {
        let rules = s.manifest_rules.get_or_init(|| {
            let mut h = blake3::Hasher::new();
            h.update(blake3::hash(&s.container).as_bytes());
            h.update(&larp_shader::emit::rules_for(&s.container));
            h.update(&[u8::from(larp_shader::emit::differs_by_diagnostics(&s.container))]);
            *h.finalize().as_bytes()
        });
        // The shader may have no constant-buffer translation, or may be
        // replaced. Match the precise choice in HostPipeline::build_once.
        let constant = constants && super::constant_buffers_for(s) && s.constant_translated().is_some();
        hash.update(rules);
        hash.update(&[u8::from(constant)]);
    }
    if larp_shader::emit::mesh_prune() && let Some(mesh) = shaders.iter().find(|s| s.stage == "mesh") {
        let ps = shaders.iter().find(|s| s.stage == "pixel");
        let synthetic = if quad && ps.is_none() { Some(super::quad_mask_stage(mesh, false)?) } else { None };
        let pixel = ps.map(|s| (s.as_ref(), quad)).or_else(|| synthetic.as_deref().map(|s| (s, false)));
        super::host::MeshLink::new(mesh, pixel, constants, None)?.hash_into(&mut hash);
    }
    Some(hash.finalize().to_hex()[..32].to_owned())
}

/// Pipelines passed over by the manifest, and entries `verify` found wrong.
pub(crate) static SKIPPED: AtomicU64 = AtomicU64::new(0);
pub(crate) static MISMATCHED: AtomicU64 = AtomicU64::new(0);

type Entries = HashMap<[u8; 16], [u8; 16]>;

struct Loaded {
    mode: Mode,
    path: PathBuf,
    identity: [u8; IDENTITY],
    state: Mutex<State>,
}

struct State {
    entries: Entries,
    /// Changed since the file was read or written.
    dirty: bool,
}

static MANIFEST: OnceLock<Loaded> = OnceLock::new();
/// One save at a time, in the order their contents were taken.
static FLUSHING: Mutex<()> = Mutex::new(());

fn state(loaded: &Loaded) -> std::sync::MutexGuard<'_, State> {
    loaded.state.lock().unwrap_or_else(|e| e.into_inner())
}

/// Reads the manifest of this build, if it is on (`make::listed`, before
/// the listed pipelines are queued; until then every pipeline is made as
/// without one). Hashes the executable, on the calling thread.
pub(crate) fn load() {
    if MANIFEST.get().is_some() {
        return;
    }
    let mode = parse_mode(std::env::var_os("LARP_WARM_MANIFEST").as_deref());
    if mode == Mode::Off {
        tracing::info!("pipeline warm manifest: off (LARP_WARM_MANIFEST)");
        return;
    }
    let Some(dir) = super::blobs::entries_dir() else {
        tracing::debug!("pipeline warm manifest: off, the pipelines' blobs are not kept on disk");
        return;
    };
    if !super::cache_gc::is_safe_dir(&dir) {
        tracing::warn!(
            dir = %dir.display(),
            "pipeline warm manifest: off, entries folder is not a plain directory"
        );
        return;
    }
    let began = std::time::Instant::now();
    let Some(identity) = identity_now(&dir) else { return };
    let path = dir.join(FILE);
    let (entries, found) = match std::fs::symlink_metadata(&path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => (Entries::new(), "none"),
        Err(e) => {
            tracing::warn!(error = %e, path = %path.display(), "pipeline warm manifest: not read, written anew");
            (Entries::new(), "unreadable")
        }
        Ok(meta) if super::cache_gc::is_reparse_or_symlink(&meta) || !meta.is_file() => {
            tracing::warn!(
                path = %path.display(),
                "pipeline warm manifest: off, manifest path is not a plain file"
            );
            return;
        }
        Ok(_) => match std::fs::read(&path) {
            Ok(bytes) => match decode(&bytes, &identity) {
                Some(entries) => (entries, "this build's"),
                None => (Entries::new(), "another build's, replaced at the next save"),
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => (Entries::new(), "none"),
            Err(e) => {
                tracing::warn!(error = %e, path = %path.display(), "pipeline warm manifest: not read, written anew");
                (Entries::new(), "unreadable")
            }
        },
    };
    let count = entries.len();
    let loaded = Loaded {
        mode,
        path,
        identity,
        state: Mutex::new(State { entries, dirty: false }),
    };
    if MANIFEST.set(loaded).is_err() {
        return;
    }
    let ms = began.elapsed().as_millis() as u64;
    if count > 0 {
        tracing::info!(
            entries = count,
            ?mode,
            ms,
            "pipeline warm manifest: loaded, pipelines with a blob on disk are passed over undescribed"
        );
    } else {
        tracing::debug!(file = found, ?mode, ms, "pipeline warm manifest: no entries");
    }
}

/// The mode of a loaded manifest; [`Mode::Off`] without one.
pub(crate) fn mode() -> Mode {
    MANIFEST.get().map_or(Mode::Off, |loaded| loaded.mode)
}

/// Whether the manifest has unsaved changes (`blobs::save_soon`).
pub(crate) fn dirty() -> bool {
    MANIFEST.get().is_some_and(|loaded| state(loaded).dirty)
}

/// The blob's name the manifest has for the title pipeline with `key`.
pub(crate) fn expected(key: &str) -> Option<String> {
    let loaded = MANIFEST.get()?;
    let key = hex16(key)?;
    let name = *state(loaded).entries.get(&key)?;
    Some(to_hex(&name))
}

/// The title pipeline with `key` was made, loaded or passed over under the
/// blob's name `name` (`blobs::take_last_name`). A key or name that is not
/// 32 lower-case hex digits is not kept. A name whose root signature hit
/// sampler list overflow or any other fallback (`run_own`) drops the
/// requested key's entry, even when the alternate blob already exists.
pub(crate) fn note(key: &str, name: Option<String>, run_own: bool) {
    let Some(loaded) = MANIFEST.get() else { return };
    let mut state = state(loaded);
    if described_into(&mut state.entries, key, name.as_deref(), run_own) {
        state.dirty = true;
    }
}

/// [`note`] in `entries`; whether that changed them.
fn described_into(entries: &mut Entries, key: &str, name: Option<&str>, run_own: bool) -> bool {
    if run_own {
        return hex16(key).is_some_and(|key| entries.remove(&key).is_some());
    }
    name.is_some_and(|name| note_into(entries, key, name))
}

/// Puts `key`'s `name` in `entries`; whether that changed them.
fn note_into(entries: &mut Entries, key: &str, name: &str) -> bool {
    let (Some(key), Some(name)) = (hex16(key), hex16(name)) else { return false };
    entries.insert(key, name) != Some(name)
}

/// Drops the entry of the title pipeline with `key`.
pub(crate) fn forget(key: &str) {
    let (Some(loaded), Some(key)) = (MANIFEST.get(), hex16(key)) else { return };
    let mut state = state(loaded);
    if state.entries.remove(&key).is_some() {
        state.dirty = true;
    }
}

/// `verify`: whether the name the pipeline with `key` was described under
/// (`actual`) is the one the manifest has; a mismatch is counted and said.
pub(crate) fn verified(key: &str, expected: &str, actual: Option<&str>) -> bool {
    if actual == Some(expected) {
        return true;
    }
    let n = MISMATCHED.fetch_add(1, Ordering::Relaxed);
    if n < 16 {
        tracing::warn!(
            pipeline = key,
            expected,
            actual = actual.unwrap_or("none"),
            "pipeline warm manifest: an entry names another blob than the pipeline's (LARP_WARM_MANIFEST=verify), it is replaced"
        );
    }
    false
}

/// Writes the manifest if it changed (`blobs::save_created`): the number of
/// entries written, `None` without a manifest or a change. A failed write
/// is tried again at the next save.
pub(crate) fn flush() -> Option<io::Result<usize>> {
    let loaded = MANIFEST.get()?;
    let _one = FLUSHING.lock().unwrap_or_else(|e| e.into_inner());
    let entries: Vec<([u8; 16], [u8; 16])> = {
        let mut state = state(loaded);
        if !state.dirty {
            return None;
        }
        state.dirty = false;
        state.entries.iter().map(|(k, v)| (*k, *v)).collect()
    };
    let count = entries.len();
    let bytes = encode(&loaded.identity, entries);
    match super::cache_gc::write_atomic(&loaded.path, &bytes) {
        Ok(()) => {
            tracing::debug!(
                entries = count,
                skipped = SKIPPED.load(Ordering::Relaxed),
                mismatched = MISMATCHED.load(Ordering::Relaxed),
                "pipeline warm manifest: written"
            );
            Some(Ok(count))
        }
        Err(e) => {
            state(loaded).dirty = true;
            Some(Err(e))
        }
    }
}

/// The file's entries, if it is a manifest of `identity`.
fn decode(bytes: &[u8], identity: &[u8; IDENTITY]) -> Option<Entries> {
    let records = bytes.get(HEADER..)?;
    if &bytes[..MAGIC.len()] != MAGIC
        || records.len() % RECORD != 0
        || &bytes[MAGIC.len()..HEADER] != blake3::keyed_hash(identity, records).as_bytes()
    {
        return None;
    }
    let mut entries = Entries::with_capacity(records.len() / RECORD);
    for record in records.chunks_exact(RECORD) {
        let (key, name) = record.split_at(16);
        if entries.insert(key.try_into().ok()?, name.try_into().ok()?).is_some() {
            return None;
        }
    }
    Some(entries)
}

/// The file of `entries` (in sorted order, so that one content is one file).
fn encode(identity: &[u8; IDENTITY], mut entries: Vec<([u8; 16], [u8; 16])>) -> Vec<u8> {
    entries.sort_unstable();
    let mut bytes = Vec::with_capacity(HEADER + entries.len() * RECORD);
    bytes.extend_from_slice(MAGIC);
    bytes.resize(HEADER, 0);
    for (key, name) in entries {
        bytes.extend_from_slice(&key);
        bytes.extend_from_slice(&name);
    }
    let checksum = blake3::keyed_hash(identity, &bytes[HEADER..]);
    bytes[MAGIC.len()..HEADER].copy_from_slice(checksum.as_bytes());
    bytes
}

/// 32 lower-case hex digits as 16 bytes; `None` for anything else.
fn hex16(text: &str) -> Option<[u8; 16]> {
    let digits = text.as_bytes();
    if digits.len() != 32 {
        return None;
    }
    let nibble = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    };
    let mut bytes = [0u8; 16];
    for (byte, pair) in bytes.iter_mut().zip(digits.chunks_exact(2)) {
        *byte = (nibble(pair[0])? << 4) | nibble(pair[1])?;
    }
    Some(bytes)
}

fn to_hex(bytes: &[u8; 16]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::with_capacity(32), |mut text, b| {
        let _ = write!(text, "{b:02x}");
        text
    })
}

/// What a blob's name follows from, beyond the title pipeline's key.
#[derive(Clone)]
struct Parts {
    /// The blobs' folder (adapter, driver and PIX mode, or vkd3d-proton's host).
    dir: Vec<u8>,
    /// The executable's hash: the translator, the host's description of a
    /// pipeline and every other compiled part.
    exe: [u8; 32],
    /// The translator's build & settings (`crate::shader_cache::build_id`),
    /// which covers `larp_shader::SOURCES`, `SWITCHES`, wave mode, view heap
    /// limits, `heap_first_lane`, `rcp_rounded`, `heap_nonuniform_programs`,
    /// `shader_opt`, and `host_min_wave`.
    translation: [u8; 32],
    diagnostics: bool,
    /// The shader replacements (`crate::shader_replace::fingerprint`).
    replacements: [u8; 32],
    /// Host capabilities that alter pipeline descriptions: mesh shaders,
    /// depth bounds test, and static sampler list mode.
    host_caps: [u8; 3],
    /// The loaded D3D12 runtime's modules: path and bytes.
    modules: [Vec<u8>; 2],
    /// The `LARP_` and `VKD3D_` variables that may change a description.
    env: Vec<(Vec<u8>, Vec<u8>)>,
}

impl Parts {
    fn identity(&self) -> [u8; IDENTITY] {
        let mut hash = blake3::Hasher::new();
        let mut part = |bytes: &[u8]| {
            hash.update(&(bytes.len() as u64).to_le_bytes());
            hash.update(bytes);
        };
        part(VERSION);
        part(&self.dir);
        part(&self.exe);
        part(&self.translation);
        part(&[u8::from(self.diagnostics)]);
        part(&self.replacements);
        part(&self.host_caps);
        for module in &self.modules {
            part(module);
        }
        part(&(self.env.len() as u64).to_le_bytes());
        for (key, value) in &self.env {
            part(key);
            part(value);
        }
        *hash.finalize().as_bytes()
    }
}

/// This run's identity, `None` (no manifest) if the executable, host, or
/// shader replacements cannot be read.
fn identity_now(dir: &Path) -> Option<[u8; IDENTITY]> {
    let exe = match exe_hash() {
        Ok(exe) => exe,
        Err(e) => {
            tracing::warn!(error = %e, "pipeline warm manifest: off, the executable cannot be read");
            return None;
        }
    };
    let Some(host) = crate::host::host() else {
        tracing::warn!("pipeline warm manifest: off, host device unavailable");
        return None;
    };
    let Some(replacements) = crate::shader_replace::fingerprint() else {
        tracing::warn!("pipeline warm manifest: off, replacement shaders unavailable");
        return None;
    };
    // Host is ready above so `build_id()` observes final wave/view/GPU flags.
    let translation = *crate::shader_cache::build_id();
    let host_caps = [
        u8::from(host.mesh_shaders()),
        u8::from(host.depth_bounds()),
        u8::from(crate::descriptor::host::sampler_lists_wanted()),
    ];
    let parts = Parts {
        dir: dir.as_os_str().as_encoded_bytes().to_vec(),
        exe,
        translation,
        diagnostics: cfg!(feature = "diagnostics"),
        replacements,
        host_caps,
        modules: [module("d3d12.dll"), module("D3D12Core.dll")],
        env: blob_env(std::env::vars_os()),
    };
    Some(parts.identity())
}

fn exe_hash() -> io::Result<[u8; 32]> {
    let file = File::open(std::env::current_exe()?)?;
    let mut hash = blake3::Hasher::new();
    hash.update_reader(file)?;
    Ok(*hash.finalize().as_bytes())
}

/// The loaded module `name`: its path and the bytes of its file, or that it
/// is not loaded.
fn module(name: &str) -> Vec<u8> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::System::LibraryLoader::{GetModuleFileNameW, GetModuleHandleW};
    const ROOM: usize = 32_768;
    let mut out = name.as_bytes().to_vec();
    let wide: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
    // SAFETY: a terminated name; no reference is taken.
    let handle = unsafe { GetModuleHandleW(wide.as_ptr()) };
    if handle.is_null() {
        out.extend_from_slice(b": not loaded");
        return out;
    }
    let mut path = vec![0u16; ROOM];
    // SAFETY: a module's handle and a buffer of the length given.
    let length = unsafe { GetModuleFileNameW(handle, path.as_mut_ptr(), ROOM as u32) } as usize;
    let Some(path) = path.get(..length).filter(|p| !p.is_empty() && p.len() < ROOM) else {
        out.extend_from_slice(b": no path");
        return out;
    };
    let path = PathBuf::from(OsString::from_wide(path));
    out.extend_from_slice(b": ");
    out.extend_from_slice(path.as_os_str().as_encoded_bytes());
    match module_bytes(&path) {
        Ok(identity) => {
            out.push(1);
            out.extend_from_slice(&identity);
        }
        Err(e) => {
            out.push(0);
            out.extend_from_slice(format!(" unreadable {:?}", e.kind()).as_bytes());
        }
    }
    out
}

/// The bytes of the file at `path`, hashed: a replaced module changes this
/// even when its size and modification time are put back.
fn module_bytes(path: &Path) -> io::Result<[u8; 32]> {
    let mut file = File::open(path)?;
    let mut hash = blake3::Hasher::new();
    hash.update_reader(&mut file)?;
    Ok(*hash.finalize().as_bytes())
}

/// Whether the variable `key` may change what a pipeline is described as.
fn affects_blobs(key: &OsStr) -> bool {
    let key = key.to_string_lossy().to_ascii_uppercase();
    (key.starts_with("LARP_") || key.starts_with("VKD3D_"))
        && !RUNTIME_ONLY.contains(&key.as_str())
        && !RUNTIME_ONLY_PREFIXES.iter().any(|prefix| key.starts_with(prefix))
}

/// Those of `vars` that [`affects_blobs`], sorted by name and value.
fn blob_env(vars: impl Iterator<Item = (OsString, OsString)>) -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut env: Vec<_> = vars
        .filter(|(key, _)| affects_blobs(key))
        .map(|(key, value)| (key.as_encoded_bytes().to_vec(), value.as_encoded_bytes().to_vec()))
        .collect();
    env.sort();
    env
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parts() -> Parts {
        Parts {
            dir: b"F:/cache/pipelines/blobs".to_vec(),
            exe: [1; 32],
            translation: [2; 32],
            diagnostics: false,
            replacements: [3; 32],
            host_caps: [1, 1, 1],
            modules: [
                b"d3d12.dll: C:/w/d3d12.dll".to_vec(),
                b"D3D12Core.dll: not loaded".to_vec(),
            ],
            env: vec![(b"LARP_X".to_vec(), b"1".to_vec())],
        }
    }

    #[test]
    fn every_part_changes_the_identity() {
        type Flip = fn(&mut Parts);
        let flips: [(&str, Flip); 13] = [
            ("dir", |p| p.dir.push(b'2')),
            ("exe", |p| p.exe[31] ^= 1),
            ("translation settings", |p| p.translation[0] ^= 1),
            ("diagnostics", |p| p.diagnostics = true),
            ("replacements", |p| p.replacements[5] ^= 1),
            ("mesh shaders cap", |p| p.host_caps[0] = 0),
            ("depth bounds cap", |p| p.host_caps[1] = 0),
            ("sampler lists mode", |p| p.host_caps[2] = 0),
            ("d3d12", |p| p.modules[0].push(b'!')),
            ("d3d12core", |p| p.modules[1] = b"D3D12Core.dll: C:/w/D3D12Core.dll".to_vec()),
            ("env value", |p| p.env[0].1 = b"2".to_vec()),
            ("env added", |p| p.env.push((b"VKD3D_CONFIG".to_vec(), b"fault".to_vec()))),
            ("env split", |p| p.env[0] = (b"LARP_X1".to_vec(), Vec::new())),
        ];
        let base = parts().identity();
        assert_eq!(base, parts().identity(), "deterministic");
        let mut seen = std::collections::HashSet::from([base]);
        for (name, flip) in flips {
            let mut p = parts();
            flip(&mut p);
            assert!(seen.insert(p.identity()), "{name} did not change the identity");
        }
    }

    #[test]
    fn the_environment_leaves_out_runtime_knobs() {
        let vars = [
            "LARP_SAMPLER_PIN",
            "LARP_WARM_MANIFEST",
            "LARP_CACHE_GC",
            "LARP_KEEP_DRAWN",
            "LARP_WORKER_STACK_MB",
            "LARP_LOG",
            "LARP_LOG_FILE",
            "LARP_TRACY_WAIT",
            "LARP_CARD_TIMES",
            "LARP_GPU_TIMING",
            "LARP_ASK_WHY",
            "LARP_CAPTURE",
            "LARP_CAPTURE_WORLD",
            "LARP_CAPTURE_WORLD_EVERY",
            "LARP_INPUT_SCRIPT",
            "LARP_LAUNCH_CUSTOM",
            "LARP_CLI_OPTIONS",
            "LARP_CUSTOM_OPTIONS",
            "LARP_F10_RESTARTED",
            "LARP_RELAUNCHED_FROM",
            "LARP_STARTED",
            "LARP_START_ARGS",
            "LARP_RELAUNCH_CWD",
            "LARP_RESTART_FILE",
            "LARP_HOST_OS",
            "LARP_STALL_S",
            "LARP_PERF_OVERLAY",
            "LARP_BOOT_SCREEN",
            "LARP_VSYNC",
            "LARP_TEARING",
            "larp_log",
            "PATH",
            "LARPX",
            "LARP_SHADER_REPLACE",
            "VKD3D_CONFIG",
            "LARP_PIX",
            "Larp_Skip_Pipelines",
        ];
        let env = blob_env(vars.iter().rev().map(|k| (OsString::from(k), OsString::from("v"))));
        let names: Vec<&[u8]> = env.iter().map(|(k, _)| k.as_slice()).collect();
        assert_eq!(
            names,
            [
                &b"LARP_PIX"[..],
                b"LARP_SHADER_REPLACE",
                b"Larp_Skip_Pipelines",
                b"VKD3D_CONFIG",
            ]
        );
    }

    #[test]
    fn runtime_knobs_never_name_a_description_input() {
        let inputs = larp_shader::SWITCHES.iter().copied().chain([
            "LARP_SHADER_REPLACE",
            "LARP_CONSTANT_BUFFERS",
            "LARP_CONSTANT_BUFFERS_AB",
            "LARP_CONSTANT_BUFFERS_GRAPHICS",
            "LARP_PIX",
            "LARP_WARP",
            "LARP_SKIP_PIPELINES",
            "LARP_D3D12_DEBUG",
            "LARP_D3D12_GBV",
            "VKD3D_CONFIG",
        ]);
        for input in inputs {
            assert!(affects_blobs(OsStr::new(input)), "{input} is left out of the identity");
            assert!(!RUNTIME_ONLY.contains(&input), "{input} is listed as runtime-only");
        }
        for knob in RUNTIME_ONLY {
            assert!(!affects_blobs(OsStr::new(knob)), "{knob}");
        }
    }

    #[test]
    fn launcher_custom_and_verify_mode_preserve_manifest_identity() {
        let run1 = blob_env(
            [
                ("LARP_WARM_MANIFEST", "1"),
                ("LARP_CAPTURE", "/tmp/run-1/capture"),
                ("LARP_INPUT_SCRIPT", "/tmp/run-1/input"),
                ("LARP_LAUNCH_CUSTOM", "LARP_CAPTURE=/tmp/run-1/capture\tLARP_INPUT_SCRIPT=/tmp/run-1/input"),
                ("LARP_SHADER_REPLACE", "Z:/replace"),
            ]
            .into_iter()
            .map(|(k, v)| (OsString::from(k), OsString::from(v))),
        );
        let run2 = blob_env(
            [
                ("LARP_WARM_MANIFEST", "verify"),
                ("LARP_CAPTURE", "/tmp/run-2/capture"),
                ("LARP_INPUT_SCRIPT", "/tmp/run-2/input"),
                (
                    "LARP_LAUNCH_CUSTOM",
                    "LARP_CAPTURE=/tmp/run-2/capture\tLARP_INPUT_SCRIPT=/tmp/run-2/input\tLARP_WARM_MANIFEST=verify",
                ),
                ("LARP_SHADER_REPLACE", "Z:/replace"),
            ]
            .into_iter()
            .map(|(k, v)| (OsString::from(k), OsString::from(v))),
        );
        assert_eq!(run1, run2);
        assert_eq!(run1, vec![(b"LARP_SHADER_REPLACE".to_vec(), b"Z:/replace".to_vec())]);
    }

    fn name(n: u8) -> [u8; 16] {
        [n; 16]
    }

    #[test]
    fn the_file_round_trips_and_reads_safely() {
        let identity = [7u8; IDENTITY];
        let entries = vec![(name(1), name(2)), (name(3), name(4)), (name(5), name(6))];
        let bytes = encode(&identity, entries.clone());
        assert_eq!(bytes.len(), HEADER + 3 * RECORD);
        let expected: Entries = entries.iter().copied().collect();
        assert_eq!(decode(&bytes, &identity), Some(expected.clone()));
        assert_eq!(bytes, encode(&identity, entries.iter().rev().copied().collect()));

        let mut torn = bytes.clone();
        torn.extend_from_slice(&[9; RECORD - 1]);
        assert_eq!(decode(&torn, &identity), None);
        let mut damaged = bytes.clone();
        damaged[HEADER + 16] ^= 1;
        assert_eq!(decode(&damaged, &identity), None);

        assert_eq!(decode(&bytes, &[8u8; IDENTITY]), None);
        let mut magic = bytes.clone();
        magic[0] ^= 1;
        assert_eq!(decode(&magic, &identity), None);
        assert_eq!(decode(&bytes[..HEADER - 1], &identity), None);
        assert_eq!(decode(&bytes[..HEADER], &identity), None);
        assert_eq!(decode(&encode(&identity, Vec::new()), &identity), Some(Entries::new()));

        let mut twice = bytes.clone();
        twice.extend_from_slice(&name(3));
        twice.extend_from_slice(&name(9));
        assert_eq!(decode(&twice, &identity), None);

        let nonce = std::time::UNIX_EPOCH.elapsed().unwrap_or_default().as_nanos();
        let dir = std::env::temp_dir().join(format!("larp-manifest-test-{}-{nonce}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(FILE);
        super::super::cache_gc::write_atomic(&path, &bytes).unwrap();
        super::super::cache_gc::write_atomic(&path, &twice).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), twice);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "no temporary file left");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_32_hex_digit_keys_and_names_are_kept() {
        let key = "0123456789abcdef0123456789abcdef";
        let name = "fedcba9876543210fedcba9876543210";
        assert_eq!(hex16(key).map(|b| to_hex(&b)).as_deref(), Some(key));
        let mut entries = Entries::new();
        assert!(note_into(&mut entries, key, name));
        assert!(!note_into(&mut entries, key, name), "the same entry is no change");
        for bad in [
            "",
            "abc",
            "0123456789abcdef0123456789abcde",
            "0123456789abcdef0123456789abcdef0",
            "0123456789ABCDEF0123456789abcdef",
            "0123456789abcdef0123456789abcdeg",
        ] {
            assert_eq!(hex16(bad), None, "{bad:?}");
            assert!(!note_into(&mut entries, bad, name));
            assert!(!note_into(&mut entries, key, bad));
        }
        assert_eq!(entries.len(), 1);
    }

    #[test]
    fn retries_are_scoped_to_one_worker_and_one_description() {
        take_fallback();
        fallback();
        std::thread::spawn(|| assert!(!take_fallback())).join().unwrap();
        assert!(take_fallback());
        assert!(!take_fallback());
    }

    #[test]
    fn a_name_of_this_runs_own_is_never_kept_and_drops_the_entry() {
        let key = "0123456789abcdef0123456789abcdef";
        let name = "fedcba9876543210fedcba9876543210";
        let later = "00112233445566778899aabbccddeeff";
        let mut entries = Entries::new();
        assert!(!described_into(&mut entries, key, Some(name), true));
        assert!(described_into(&mut entries, key, Some(name), false));
        assert!(!described_into(&mut entries, key, None, false));
        assert!(described_into(&mut entries, key, Some(later), true));
        assert!(entries.is_empty());
    }

    #[test]
    fn the_decision_passes_over_only_a_listed_blob_only_pipeline_on_disk() {
        for mode in [Mode::Off, Mode::On, Mode::Verify] {
            for warming in [false, true] {
                for listed in [false, true] {
                    for on_disk in [false, true] {
                        let expected = match (mode, warming && listed && on_disk) {
                            (Mode::On, true) => Warm::Skip,
                            (Mode::Verify, true) => Warm::Verify,
                            _ => Warm::Normal,
                        };
                        assert_eq!(warm_decision(mode, warming, listed, on_disk), expected);
                    }
                }
            }
        }
    }

    #[test]
    fn the_switch_reads_off_verify_and_on() {
        let mode = |value: Option<&str>| parse_mode(value.map(OsStr::new));
        for off in ["0", "off", "OFF", " false ", "no", "No", "0\r"] {
            assert_eq!(mode(Some(off)), Mode::Off, "{off:?}");
        }
        assert_eq!(mode(Some("verify")), Mode::Verify);
        assert_eq!(mode(Some(" Verify")), Mode::Verify);
        for on in [None, Some("1"), Some(""), Some(" "), Some("on"), Some("TRUE"), Some("yes")] {
            assert_eq!(mode(on), Mode::On, "{on:?}");
        }
        for bogus in ["2", "disabled", "verify-all", "\"0\""] {
            assert_eq!(mode(Some(bogus)), Mode::On, "{bogus:?}");
        }
    }
}
