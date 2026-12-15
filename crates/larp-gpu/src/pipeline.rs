//! Pipeline states. Both descriptions start as on PC: the root signature,
//! then the shader stages (five for graphics, one for compute); streams
//! carry the rest of the graphics state as subobjects of the standard
//! types.
//!
//! Host pipelines are made on a pipeline's first draw, not at creation:
//! The title creates some 60,000 pipelines in its first 20
//! seconds and draws with a few dozen (decision 0007, step 3). Shader
//! containers are shared by content hash and translated once, on first
//! use (decision 0003).
//!
//! shortcut: only vertex plus pixel pipelines from streams and compute
//! pipelines get host pipelines; mesh, tessellation and geometry stages,
//! and the plain graphics description, keep their containers only. The 32-byte
//! packet after the header stays zero: titles only copy it inline, which
//! our null command-list limits keep from running.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::collections::HashMap;
use std::mem::offset_of;
use std::sync::{Arc, Mutex, OnceLock};

use crate::object::{self, E_INVALIDARG, HRESULT, Iid, Object, PIPELINE, Table, This, guid};
use crate::resource::PAGEABLE_IIDS;

const PIPELINE_IIDS: [Iid; 4] = [
    guid(
        0x765a30f3,
        0xf624,
        0x4c6f,
        [0xa8, 0x28, 0xac, 0xe9, 0x48, 0x62, 0x24, 0x45],
    ),
    PAGEABLE_IIDS[0],
    PAGEABLE_IIDS[1],
    PAGEABLE_IIDS[2],
];

#[repr(C)]
pub(crate) struct Bytecode {
    code: *const u8,
    size: usize,
}

#[repr(C)]
pub(crate) struct GraphicsHead {
    root: This,
    /// Vertex, pixel, domain, hull, geometry.
    stages: [Bytecode; 5],
}

#[repr(C)]
pub(crate) struct ComputeHead {
    root: This,
    stage: Bytecode,
}

/// Whether the compute program `hash` is translated with its tables' constant views as
/// constant buffers ([`Shader::constant_translated`]): none by default (review found reads past
/// a view's own size and stale constants for views the card writes). `LARP_CONSTANT_BUFFERS=on`
/// (or `1`, `all`): every one; `off` (or `0`, `none`): none; 16-digit hashes separated by commas:
/// those alone. Read by the layer, which asks the translator for that variant (an entry of
/// its own in the shader cache): the translator reads no switch.
fn constant_programs() -> Option<&'static [String]> {
    // None: every program.
    static PROGRAMS: OnceLock<Option<Vec<String>>> = OnceLock::new();
    let programs = PROGRAMS.get_or_init(|| {
        let value = std::env::var("LARP_CONSTANT_BUFFERS").unwrap_or_default();
        let programs = match value.trim().to_ascii_lowercase().as_str() {
            "all" | "on" | "1" => None,
            "" | "off" | "0" | "none" => Some(Vec::new()),
            list => Some(list.split(',').map(|h| h.trim().to_owned()).filter(|h| !h.is_empty()).collect()),
        };
        if !value.trim().is_empty() || constant_buffers_compared().is_some() {
            tracing::info!(
                programs = ?programs.as_deref().map_or("all".to_owned(), |p| format!("{p:?}")),
                compared = ?constant_buffers_compared(),
                "LARP_CONSTANT_BUFFERS: the compute programs that read their tables' constant views as constant buffers"
            );
        }
        programs
    });
    programs.as_deref()
}

pub(crate) fn uses_constant_buffers() -> bool {
    constant_programs().is_none_or(|p| !p.is_empty())
}

fn constant_buffers(hash: &str) -> bool {
    constant_programs().is_none_or(|p| p.iter().any(|h| h == hash))
}

/// Whether a stage of `s`'s runs its translation with constant buffers where it has one: a
/// compute program by [`constant_buffers`]; a mesh, vertex or pixel program too where
/// `LARP_CONSTANT_BUFFERS_GRAPHICS` names its stage (`1`, `all`: all three; else stage names
/// separated by commas; unset: all three; `0`, `off`, `none`: none).
pub(crate) fn constant_buffers_for(s: &Shader) -> bool {
    static STAGES: OnceLock<Vec<String>> = OnceLock::new();
    let stages = STAGES.get_or_init(|| {
        let value = std::env::var("LARP_CONSTANT_BUFFERS_GRAPHICS").unwrap_or_default().trim().to_ascii_lowercase();
        let stages: Vec<String> = match value.as_str() {
            "0" | "off" | "none" => Vec::new(),
            "" | "1" | "on" | "all" => ["mesh", "vertex", "pixel"].map(str::to_owned).to_vec(),
            list => list.split(',').map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()).collect(),
        };
        if let Some(other) = stages.iter().find(|s| !matches!(s.as_str(), "mesh" | "vertex" | "pixel")) {
            tracing::warn!(stage = %other, "LARP_CONSTANT_BUFFERS_GRAPHICS: not a stage name (mesh, vertex, pixel)");
        }
        if !stages.is_empty() {
            tracing::info!(?stages, "LARP_CONSTANT_BUFFERS_GRAPHICS: graphics stages that read their tables' constant views as constant buffers");
        }
        stages
    });
    (s.stage == "compute" || stages.iter().any(|st| st == s.stage)) && constant_buffers(&s.hash)
}

/// `LARP_CONSTANT_BUFFERS_AB`: the programs of [`constant_buffers`] keep their pipeline and
/// get a second one with constant buffers, bound in about half the frames and timed apart
/// (`host::HostPipeline::alt`). `same`: the second is made like the first (the comparison's
/// own check: both must take the same time).
pub(crate) fn constant_buffers_compared() -> Option<bool> {
    static MODE: OnceLock<Option<bool>> = OnceLock::new();
    *MODE.get_or_init(|| {
        let value = std::env::var("LARP_CONSTANT_BUFFERS_AB").ok()?;
        match value.trim().to_ascii_lowercase().as_str() {
            "" | "0" | "off" => None,
            "same" => Some(false),
            _ => Some(true),
        }
    })
}

/// A shader container a title passed, shared by every pipeline with the
/// same bytes.
pub(crate) struct Shader {
    pub(crate) stage: &'static str,
    /// The first 8 bytes of its BLAKE3, as logged.
    pub(crate) hash: String,
    /// Builds or consumes data in the title's GPU culling chain.
    cull: bool,
    /// Per-container settings absent from the global translator build ID.
    manifest_rules: OnceLock<[u8; 32]>,
    container: Vec<u8>,
    translated: OnceLock<Option<Translated>>,
    /// A pixel program's quad mask variant ([`Shader::quad_translated`]).
    quad: OnceLock<Option<Translated>>,
    /// Its translation with constant buffers ([`Shader::constant_translated`]).
    constant: OnceLock<Option<Translated>>,
    /// The original translation retained once if a replacement's PSO is refused.
    unreplaced: OnceLock<Option<Translated>>,
    /// The original quad-mask translation, when that variant needs the same fallback.
    unreplaced_quad: OnceLock<Option<Translated>>,
    /// Whole-element pruned mesh translations (`LARP_MESH_PRUNE=1`), keyed by
    /// `(live.digest, constant_buffers)`.
    pruned: Mutex<HashMap<([u8; 32], bool), Option<Arc<Translated>>>>,
}

impl std::fmt::Debug for Shader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}", self.stage, self.hash)
    }
}

/// Every container seen, by full content hash.
static SHADERS: Mutex<Option<HashMap<[u8; 32], Arc<Shader>>>> = Mutex::new(None);

/// For the memory lines: containers kept and their bytes, resident translations
/// and the bytes of their host code. Containers are never let go; translated
/// DXIL blobs may be shed after warm-up ([`shed_dxil_async`]).
static KEPT: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// What the shader table keeps in memory: containers and their bytes,
/// resident translations and their bytes.
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
pub(crate) fn kept() -> [u64; 4] {
    use std::sync::atomic::Ordering::Relaxed;
    [
        KEPT[0].load(Relaxed),
        KEPT[1].load(Relaxed),
        KEPT[2].load(Relaxed),
        KEPT[3].load(Relaxed),
    ]
}

/// Whether translated DXIL blobs are shed once warm-up finishes (default on;
/// `LARP_SHED_DXIL=0` disables). Ported from DarlingLucia `03ad2d8` / `skuza-oss/vodka` `3fa131b`.
fn shed_dxil_enabled_from(val: Option<&str>) -> bool {
    !val.is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false" | "no"))
}

fn shed_dxil_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| shed_dxil_enabled_from(std::env::var("LARP_SHED_DXIL").ok().as_deref()))
}

/// Which translation owns a stage's bytecode. Fallbacks have their own
/// residency slots, backed by the same cache entries as ordinary translations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DxilVariant {
    Plain,
    Quad,
    Constant,
    Original,
    OriginalQuad,
}

impl DxilVariant {
    fn selected(quad: bool, constant: bool, fallback: bool) -> Self {
        match (fallback, quad, constant) {
            (true, true, _) => Self::OriginalQuad,
            (true, false, _) => Self::Original,
            (false, true, _) => Self::Quad,
            (false, false, true) => Self::Constant,
            _ => Self::Plain,
        }
    }

    fn slot(self, shader: &Shader) -> &OnceLock<Option<Translated>> {
        match self {
            Self::Plain => &shader.translated,
            Self::Quad => &shader.quad,
            Self::Constant => &shader.constant,
            Self::Original => &shader.unreplaced,
            Self::OriginalQuad => &shader.unreplaced_quad,
        }
    }
}

/// Pure read-only lookup of a cached shader's DXIL bytes from the active
/// `shader_cache` generation directory (`VSH1` entry), with zero translation,
/// zero cache repair/writes, and zero `HITS`/`MISSES` counter side effects.
/// Mirrors `shader_cache::cached` key layout without modifying `shader_cache.rs`
/// (preserving `LARP_SHADER_CACHE_SOURCE`).
fn read_cached_dxil(container: &[u8], variant: DxilVariant) -> Option<Arc<[u8]>> {
    let (root, generation) = crate::shader_cache::gc_target()?;
    let id = match variant {
        DxilVariant::Plain | DxilVariant::Original => "shader.dxil",
        DxilVariant::Quad | DxilVariant::OriginalQuad => "shader-quad-mask.dxil",
        DxilVariant::Constant => "shader-constant-buffers.dxil",
    };
    let mut h = blake3::Hasher::new();
    h.update(id.as_bytes());
    h.update(&[0]);
    h.update(&2u32.to_le_bytes()); // shader_cache::Translate::version() == 2
    h.update(crate::shader_cache::build_id());
    h.update(&[
        u8::from(larp_shader::emit::host_uses_wave32()),
        u8::from(larp_shader::emit::differs_by_diagnostics(container)),
    ]);
    h.update(&larp_shader::emit::rules_for(container));
    h.update(container);
    let hex = h.finalize().to_hex();
    let path = root.join(generation).join(&hex[..2]).join(&hex[2..]);
    let bytes = std::fs::read(&path).ok()?;
    extract_vsh1_dxil(&bytes)
}

/// Extracts the `dxil` slice from a `VSH1` shader-cache entry (`shader_cache::encode`):
/// `b"VSH1"` (4B) + stage (u32 LE, < 8) + dxil_len (u32 LE) + dxil bytes + trailing metadata.
fn extract_vsh1_dxil(bytes: &[u8]) -> Option<Arc<[u8]>> {
    if bytes.get(..4) != Some(b"VSH1".as_slice()) {
        return None;
    }
    let stage = u32::from_le_bytes(bytes.get(4..8)?.try_into().ok()?);
    if stage >= 8 {
        return None;
    }
    let len = u32::from_le_bytes(bytes.get(8..12)?.try_into().ok()?) as usize;
    let end = 12usize.checked_add(len)?;
    let dxil = bytes.get(12..end)?;
    // Require at least the next list-count word after DXIL so truncated files are rejected.
    if bytes.len() < end.checked_add(4)? {
        return None;
    }
    Some(Arc::from(dxil))
}

/// Direct uncached translation fallback when a shed shader's on-disk cache
/// entry was removed, corrupted, or mutated after shedding.
fn translate_dxil_direct(container: &[u8], variant: DxilVariant) -> Option<Arc<[u8]>> {
    let res = match variant {
        DxilVariant::Quad | DxilVariant::OriginalQuad => larp_shader::emit::translate_quad_masked(container),
        DxilVariant::Constant => larp_shader::emit::translate_constant_buffers(container),
        DxilVariant::Plain | DxilVariant::Original => larp_shader::emit::translate(container),
    };
    match res {
        Ok(host) => Some(Arc::from(host.dxil)),
        Err(e) => {
            tracing::warn!(error = %e, ?variant, "shader: direct fallback translation for shed DXIL failed");
            None
        }
    }
}

struct ShedState {
    active: bool,
    pending: bool,
}

static SHED_STATE: Mutex<ShedState> = Mutex::new(ShedState {
    active: false,
    pending: false,
});

/// Requests a shedding sweep under `state`.
///
/// Both `active` and `pending` are updated atomically under `state` so the
/// invariant `pending => active` holds at every lock release (no torn
/// `(active=false, pending=true)` state is possible on normal exit, spawn
/// failure, or panic unwind). `spawn` must start an asynchronous worker (never
/// call [`run_shed_worker_loop`] synchronously on the calling thread).
fn request_shed_with(
    state: &Mutex<ShedState>,
    spawn: impl FnOnce() -> std::io::Result<()>,
) -> bool {
    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
    if guard.active {
        guard.pending = true;
        return false;
    }
    match spawn() {
        Ok(()) => {
            guard.active = true;
            guard.pending = false;
            true
        }
        Err(_) => {
            guard.active = false;
            guard.pending = false;
            false
        }
    }
}

/// Runs the coalesced shedding loop while `state.active` is owned by this
/// worker. On panic unwind, releases ownership under `state` and respawns a
/// single replacement worker if a concurrent caller set `pending` before the
/// panic (stopping immediately if `pending` is false, preventing panic loops).
fn run_shed_worker_loop(
    state: &'static Mutex<ShedState>,
    mut pass: impl FnMut(),
    respawn: fn() -> std::io::Result<()>,
) {
    struct UnwindReset {
        armed: bool,
        state: &'static Mutex<ShedState>,
        respawn: fn() -> std::io::Result<()>,
    }
    impl Drop for UnwindReset {
        fn drop(&mut self) {
            if self.armed {
                let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                guard.active = false;
                let had_pending = std::mem::replace(&mut guard.pending, false);
                if had_pending && (self.respawn)().is_ok() {
                    guard.active = true;
                }
            }
        }
    }
    let mut reset = UnwindReset { armed: true, state, respawn };
    loop {
        pass();
        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.pending {
            guard.pending = false;
            continue;
        }
        guard.active = false;
        reset.armed = false;
        break;
    }
}

fn spawn_shed_worker() -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("larp-shed-dxil".into())
        .spawn(|| run_shed_worker_loop(&SHED_STATE, shed_dxil_now, spawn_shed_worker))
        .map(|_| ())
}

/// Schedules a background sweep to shed translated DXIL blobs from non-replaced
/// shaders after warm-up, keeping `Shader::container` and binding metadata
/// resident. Runs off the calling thread so warm-up completion never stalls
/// title input; coalesces overlapping requests to at most one worker thread.
pub(crate) fn shed_dxil_async() {
    if !shed_dxil_enabled() || crate::shader_cache::gc_target().is_none() {
        return;
    }
    let _ = request_shed_with(&SHED_STATE, spawn_shed_worker);
}

/// Drops translated DXIL bytecodes from non-replaced shaders whose cache reload
/// probe reproduces the exact held bytes. Never sheds `Shader::container`.
fn shed_dxil_now() {
    if !shed_dxil_enabled() || crate::shader_cache::gc_target().is_none() {
        return;
    }
    let snapshot: Vec<Arc<Shader>> = {
        let guard = SHADERS.lock().unwrap_or_else(|e| e.into_inner());
        guard.as_ref().map(|m| m.values().cloned().collect()).unwrap_or_default()
    };
    let mut count = 0u64;
    let mut freed = 0u64;
    for s in &snapshot {
        use DxilVariant::*;
        for variant in [Plain, Quad, Constant, Original, OriginalQuad] {
            if let Some(bytes) = s.shed_dxil_if_safe(variant) {
                count += 1;
                freed += bytes;
            }
        }
    }
    if count > 0 {
        tracing::info!(
            count,
            freed_mb = format_args!("{:.1}", freed as f64 / (1024.0 * 1024.0)),
            "shader translations: shed DXIL blobs after warm-up (reloaded from shader cache on demand)"
        );
    }
}

/// The shared container for `bytes`.
fn shader(stage: &'static str, bytes: &[u8]) -> Arc<Shader> {
    shader_hashed(stage, bytes, blake3::hash(bytes))
}

/// `full` was computed from these bytes, not from a pipeline's short recorded name.
fn shader_hashed(stage: &'static str, bytes: &[u8], full: blake3::Hash) -> Arc<Shader> {
    let mut shaders = SHADERS.lock().unwrap_or_else(|e| e.into_inner());
    shaders
        .get_or_insert_with(HashMap::new)
        .entry(*full.as_bytes())
        .or_insert_with(|| {
            KEPT[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            KEPT[1].fetch_add(bytes.len() as u64, std::sync::atomic::Ordering::Relaxed);
            Arc::new(Shader {
                stage,
                hash: full.to_hex()[..16].to_owned(),
                cull: crate::cullfirst::on() && crate::cullfirst::of_container(stage, bytes),
                manifest_rules: OnceLock::new(),
                container: bytes.to_vec(),
                translated: OnceLock::new(),
                quad: OnceLock::new(),
                constant: OnceLock::new(),
                unreplaced: OnceLock::new(),
                unreplaced_quad: OnceLock::new(),
                pruned: Mutex::new(HashMap::new()),
            })
        })
        .clone()
}

/// Residency state of a translated shader's host DXIL bytecode.
enum DxilSlot {
    /// Held in RAM and eligible for fail-closed shedding after warm-up.
    Held(Arc<[u8]>),
    /// Verified on disk in the shader cache and shed from RAM; retains the
    /// BLAKE3 digest of the shed bytes to validate subsequent reloads.
    Shed([u8; 32]),
    /// Permanently pinned in RAM (replaced, synthetic empty container, or uncached).
    Pinned(Arc<[u8]>),
}

/// A translated shader and the console resources its code reads.
pub(crate) struct Translated {
    pub(crate) host: larp_shader::emit::HostShader,
    pub(crate) used: Vec<larp_shader::UsedResource>,
    /// Whether the shader's code can store to buffer memory ([`stores`]);
    /// true when its code is not known.
    pub(crate) stores: bool,
    /// Whether it can store through raw addresses ([`stores_by_address`]);
    /// true when its code is not known.
    pub(crate) stores_by_address: bool,
    /// Whether it can store to textures through unordered access
    /// ([`stores_images`]); true when its code is not known.
    pub(crate) stores_images: bool,
    /// A compute program's thread-group size on the console (`numthreads`;
    /// a host group runs one console group, whatever its own size).
    pub(crate) threads: Option<[u32; 3]>,
    /// Its code is a replacement's (`crate::shader_replace`), not the translation's.
    pub(crate) replaced: bool,
    /// Pixel replacement with repacked inputs, linkable only after a mesh shader.
    mesh_only: bool,
    /// Host DXIL bytes, moved out of `host.dxil` once finalized so they may be
    /// shed after warm-up while keeping binding metadata resident.
    dxil: Mutex<DxilSlot>,
}

impl Translated {
    /// Moves `host.dxil` into the residency slot and records its bytes in `KEPT`.
    fn store_dxil(&mut self, pinned: bool) {
        let bytes: Arc<[u8]> = Arc::from(std::mem::take(&mut self.host.dxil));
        let len = bytes.len() as u64;
        *self.dxil.lock().unwrap_or_else(|e| e.into_inner()) =
            if pinned { DxilSlot::Pinned(bytes) } else { DxilSlot::Held(bytes) };
        KEPT[2].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        KEPT[3].fetch_add(len, std::sync::atomic::Ordering::Relaxed);
    }
}

impl Shader {
    /// Host DXIL for pipeline creation: held buffer, or read-only reload from
    /// the shader cache once shed (verified against the shed digest, falling
    /// back to direct translation if the cache entry was removed or corrupted).
    fn dxil_bytes(&self, variant: DxilVariant) -> Option<Arc<[u8]>> {
        self.dxil_bytes_with(variant, &read_cached_dxil, &translate_dxil_direct)
    }

    fn dxil_bytes_with(
        &self,
        variant: DxilVariant,
        read_cache: &dyn Fn(&[u8], DxilVariant) -> Option<Arc<[u8]>>,
        fallback_translate: &dyn Fn(&[u8], DxilVariant) -> Option<Arc<[u8]>>,
    ) -> Option<Arc<[u8]>> {
        let t = variant.slot(self).get()?.as_ref()?;
        let expected_digest = match &*t.dxil.lock().unwrap_or_else(|e| e.into_inner()) {
            DxilSlot::Held(bytes) | DxilSlot::Pinned(bytes) => return Some(Arc::clone(bytes)),
            DxilSlot::Shed(digest) => *digest,
        };
        if t.replaced || self.container.is_empty() {
            return None;
        }
        if let Some(bytes) = read_cache(&self.container, variant) {
            if *blake3::hash(&bytes).as_bytes() == expected_digest {
                return Some(bytes);
            }
            tracing::warn!(
                hash = %self.hash,
                ?variant,
                "shader: cached DXIL digest mismatch after shedding; falling back to direct translation"
            );
        } else {
            tracing::warn!(
                hash = %self.hash,
                ?variant,
                "shader: shed DXIL missing from shader cache; falling back to direct translation"
            );
        }
        let bytes = fallback_translate(&self.container, variant)?;
        if *blake3::hash(&bytes).as_bytes() != expected_digest {
            tracing::warn!(
                hash = %self.hash,
                ?variant,
                "shader: fallback translation digest mismatch for shed DXIL; refusing mismatched bytecode"
            );
            return None;
        }
        Some(bytes)
    }

    /// Sheds held DXIL when safely resident on disk; returns bytes freed. Never sheds `container`.
    fn shed_dxil_if_safe(&self, variant: DxilVariant) -> Option<u64> {
        self.shed_dxil_if_safe_with(variant, shed_dxil_enabled(), &read_cached_dxil)
    }

    fn shed_dxil_if_safe_with(
        &self,
        variant: DxilVariant,
        enabled: bool,
        reload: &dyn Fn(&[u8], DxilVariant) -> Option<Arc<[u8]>>,
    ) -> Option<u64> {
        if !enabled || self.container.is_empty() {
            return None;
        }
        let slot = variant.slot(self);
        shed_slot(slot, &self.container, variant, reload)
    }
    /// The translation, made on first use; a shader that does not
    /// translate is logged once.
    pub(crate) fn translated(&self) -> Option<&Translated> {
        timed(
            &self.translated,
            || {
                let zone = larp_tracy::zone!("shader translation", "{} {}", self.stage, self.hash);
                let mut done = translate(&self.container, crate::shader_cache::host_shader);
                drop(zone);
                // A program that does not translate, with a replacement whose interface is made
                // from the console layout (`shader_replace::without_translation`).
                let mut without = false;
                if let Err(e) = &done
                    && let Some(t) = untranslated(&self.container, &self.hash, self.stage)
                {
                    tracing::debug!(
                        stage = self.stage,
                        hash = %self.hash,
                        error = %e,
                        "shader: does not translate, its replacement is used without a translation"
                    );
                    done = Ok(t);
                    without = true;
                }
                // `LARP_SHADER_SAVE=<dir>`: each shader as the title gave it (`.cdxil`) and as
                // translated (`.dxil`), by the hash crash reports name it with
                if let Some(dir) = std::env::var_os("LARP_SHADER_SAVE") {
                    let dir = std::path::PathBuf::from(dir);
                    let _ = std::fs::create_dir_all(&dir);
                    let stem = format!("{}.{}", self.hash, self.stage);
                    let _ = std::fs::write(dir.join(format!("{stem}.cdxil")), &self.container);
                    if let Ok(t) = &done {
                        let _ = std::fs::write(dir.join(format!("{stem}.dxil")), &t.host.dxil);
                    }
                }
                // Our own code for the program in place of the translation's, its bindings the
                // translation's (`shader_replace`); after the save, which keeps the translator's
                // output.
                match &mut done {
                    Ok(t) => {
                        let applied = crate::shader_replace::apply(&self.hash, self.stage, &mut t.host);
                        t.replaced = applied.is_some();
                        t.mesh_only = applied.as_ref().is_some_and(|a| a.mesh_only);
                        if without && applied.is_none() {
                            done = Err("it does not translate, and its replacement was refused".to_owned());
                        }
                    }
                    Err(_) => crate::shader_replace::untranslated(&self.hash, self.stage),
                }
                if let Ok(t) = &mut done {
                    crate::halves::translated(&self.hash, self.stage, &t.host);
                    #[cfg(feature = "diagnostics")]
                    if let [made, left] = t.host.lds_meetings
                        && made + left > 0
                    {
                        use std::sync::atomic::Ordering::Relaxed;
                        LDS_MEETINGS[0].fetch_add(1, Relaxed);
                        LDS_MEETINGS[1].fetch_add(u64::from(made), Relaxed);
                        LDS_MEETINGS[2].fetch_add(u64::from(left), Relaxed);
                        tracing::debug!(
                            hash = %self.hash,
                            made,
                            left,
                            "console waves in two host waves: LDS meetings made, and left out where no LDS write lies \
                             since they met"
                        );
                    }
                    t.store_dxil(t.replaced || self.container.is_empty());
                }
                match &done {
                    Ok(t) => tracing::trace!(
                        stage = self.stage,
                        hash = %self.hash,
                        user_data = t.host.user_data.len(),
                        samplers = t.host.samplers.len(),
                        "shader: translated"
                    ),
                    Err(e) => tracing::warn!(
                        stage = self.stage,
                        hash = %self.hash,
                        error = %e,
                        "shader: does not translate, its pipelines' draws are dropped"
                    ),
                }
                if let Some(e) = larp_shader::emit::live_quads_fell_back() {
                    tracing::debug!(
                        hash = %self.hash,
                        error = %e,
                        "killed lanes: leave at the kill in this program, which does not translate with them going on \
                         with their quad"
                    );
                }
                #[cfg(feature = "diagnostics")]
                if done.is_ok() && self.stage == "pixel" {
                    let kills = larp_shader::emit::live_quad_kills(&self.container);
                    if kills > 0 {
                        use std::sync::atomic::Ordering::Relaxed;
                        LIVE_QUADS[0].fetch_add(1, Relaxed);
                        LIVE_QUADS[1].fetch_add(kills as u64, Relaxed);
                        tracing::trace!(hash = %self.hash, kills, "killed lanes go on with their quad");
                    }
                }
                #[cfg(feature = "diagnostics")]
                if done.is_ok() {
                    use std::sync::atomic::Ordering::Relaxed;
                    for (k, n) in larp_shader::emit::lane_reads(&self.container).into_iter().enumerate() {
                        if n > 0 {
                            LANE_READS[2 * k].fetch_add(1, Relaxed);
                            LANE_READS[2 * k + 1].fetch_add(n as u64, Relaxed);
                        }
                    }
                }
                done.ok()
            },
        )
    }

    /// Whole-element pruned translation of a mesh shader for a canonical live
    /// output subset (`LARP_MESH_PRUNE=1`). The caller selects an original
    /// mesh translation, including on a replacement retry.
    pub(crate) fn mesh_pruned_translated(
        &self,
        plan: &larp_shader::emit::MeshPrunePlan,
        constant_buffers: bool,
    ) -> Option<Arc<Translated>> {
        if self.stage != "mesh" {
            return None;
        }
        let key = (plan.live.digest, constant_buffers);
        if let Some(hit) = self.pruned.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
            return hit.clone();
        }
        let zone = larp_tracy::zone!("shader translation (mesh pruned)", "{}", self.hash);
        let done = translate_with(&self.container, |c| {
            crate::shader_cache::host_shader_mesh_pruned(c, &plan.live, constant_buffers)
        });
        drop(zone);
        let built = match done {
            Ok(t) => Some(t),
            Err(e) => {
                tracing::warn!(
                    hash = %self.hash,
                    error = %e,
                    "LARP_MESH_PRUNE: pruned mesh translation failed, falling back to unpruned"
                );
                None
            }
        };
        let mut map = self.pruned.lock().unwrap_or_else(|e| e.into_inner());
        let inserted = !map.contains_key(&key);
        let res = map.entry(key).or_insert_with(|| {
            built.map(|mut t| {
                // Pruned entries have their own converter and live-set key.
                // Never shed one through the ordinary mesh reload path.
                t.store_dxil(true);
                Arc::new(t)
            })
        }).clone();
        drop(map);
        if inserted && res.is_some() {
            use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
            static VARIANTS: AtomicU64 = AtomicU64::new(0);
            static CROSSED_16K: AtomicU64 = AtomicU64::new(0);
            let v = VARIANTS.fetch_add(1, Relaxed) + 1;
            let crossed = plan.before_bytes > 16_384 && plan.after_bytes <= 16_384;
            let c = if crossed {
                CROSSED_16K.fetch_add(1, Relaxed) + 1
            } else {
                CROSSED_16K.load(Relaxed)
            };
            if v == 1 || v.is_multiple_of(64) {
                tracing::info!(
                    hash = %self.hash,
                    dropped = plan.dropped,
                    before_bytes = plan.before_bytes,
                    after_bytes = plan.after_bytes,
                    variants = v,
                    crossed_16k = c,
                    "LARP_MESH_PRUNE: pruned mesh shader variant active"
                );
            }
        }
        res
    }

    /// The translation that reads its tables' constant views as constant buffers
    /// (`larp_shader::emit::translate_constant_buffers`), made on first use. None for
    /// a program that does not translate, one whose code is a replacement's, and one
    /// that reads no such view: its pipelines are made of [`Shader::translated`].
    pub(crate) fn constant_translated(&self) -> Option<&Translated> {
        timed(&self.constant, || {
            if self.translated()?.replaced {
                return None;
            }
            match translate(&self.container, crate::shader_cache::host_shader_constant_buffers) {
                Ok(mut t) if !t.host.table_cbvs.is_empty() => {
                    t.store_dxil(self.container.is_empty());
                    Some(t)
                }
                Ok(_) => None,
                Err(e) => {
                    tracing::warn!(hash = %self.hash, error = %e, "constant buffers: the program does not translate with them");
                    None
                }
            }
        })
    }

    /// The original translation without applying a shader replacement. Made once
    /// per shader (and variant), shared by every pipeline that needs the fallback.
    pub(crate) fn translate_unreplaced(&self, quad: bool) -> Option<&Translated> {
        let cell = if quad { &self.unreplaced_quad } else { &self.unreplaced };
        timed(cell, || {
            let zone = larp_tracy::zone!("shader translation (PSO fallback)", "{} {}", self.stage, self.hash);
            let done = translate(&self.container, if quad {
                crate::shader_cache::host_shader_quad_masked
            } else {
                crate::shader_cache::host_shader
            });
            drop(zone);
            match done {
                Ok(mut t) => {
                    t.store_dxil(self.container.is_empty());
                    Some(t)
                }
                Err(error) => {
                    tracing::warn!(stage = self.stage, hash = %self.hash, %error, "shader fallback translation: does not translate");
                    None
                }
            }
        })
    }

    #[cfg(test)]
    pub(crate) fn for_test(
        stage: &'static str,
        hash: &str,
        translated: Translated,
        unreplaced: Option<Translated>,
    ) -> Arc<Self> {
        let cell = OnceLock::new();
        let _ = cell.set(Some(translated));
        let fallback = OnceLock::new();
        if let Some(unreplaced) = unreplaced {
            let _ = fallback.set(Some(unreplaced));
        }
        Arc::new(Shader {
            stage,
            hash: hash.to_owned(),
            container: Vec::new(),
            cull: false,
            manifest_rules: OnceLock::new(),
            constant: OnceLock::new(),
            translated: cell,
            quad: OnceLock::new(),
            unreplaced: fallback,
            unreplaced_quad: OnceLock::new(),
            pruned: Default::default(),
        })
    }

    /// A pixel program's quad mask variant, made on first use: its translation
    /// that begins by killing the pixels the draw's quad sample mask leaves out
    /// and is depth-tested after it runs
    /// (`larp_shader::emit::translate_quad_masked`). None for other stages, for
    /// a program that does not translate, and for one whose code is a
    /// replacement's (a replacement has no variant): its draws with a quad
    /// sample mask are drawn whole. Each is said once.
    pub(crate) fn quad_translated(&self) -> Option<&Translated> {
        timed(
            &self.quad,
            || {
                if self.stage != "pixel" || self.translated()?.replaced {
                    if self.stage == "pixel" {
                        tracing::warn!(
                            hash = %self.hash,
                            "quad mask variant: none for a replaced pixel program, its draws with a quad sample \
                             mask are drawn whole"
                        );
                    }
                    return None;
                }
                let zone = larp_tracy::zone!("shader translation (quad mask variant)", "{}", self.hash);
                let done = translate(&self.container, crate::shader_cache::host_shader_quad_masked);
                drop(zone);
                match done {
                    Ok(mut t) => {
                        t.store_dxil(self.container.is_empty());
                        let first = depth_first(&self.container);
                        let stores = t.stores || t.stores_images;
                        tracing::trace!(
                            hash = %self.hash,
                            depth_tested_first_on_the_console = first,
                            stores,
                            "quad mask variant: translated"
                        );
                        #[cfg(feature = "diagnostics")]
                        crate::draw::quad_variant_translated(first, stores);
                        Some(t)
                    }
                    Err(e) => {
                        tracing::warn!(
                            hash = %self.hash,
                            error = %e,
                            "quad mask variant: does not translate, draws with a quad sample mask are drawn whole"
                        );
                        None
                    }
                }
            },
        )
    }
}

/// Sheds one translation slot's DXIL only when `reload` reproduces the exact
/// held bytes (persisted in the shader cache). Pins on mismatch/failure so
/// subsequent sweeps never re-probe unsheddable slots. Never touches `container`.
fn shed_slot(
    slot: &OnceLock<Option<Translated>>,
    container: &[u8],
    variant: DxilVariant,
    reload: &dyn Fn(&[u8], DxilVariant) -> Option<Arc<[u8]>>,
) -> Option<u64> {
    let t = slot.get()?.as_ref()?;
    if t.replaced {
        return None;
    }
    let held = {
        let guard = t.dxil.lock().unwrap_or_else(|e| e.into_inner());
        match &*guard {
            DxilSlot::Held(bytes) => Arc::clone(bytes),
            DxilSlot::Shed(_) | DxilSlot::Pinned(_) => return None,
        }
    };
    let matches = reload(container, variant).as_deref() == Some(&held[..]);
    let digest = if matches { *blake3::hash(&held).as_bytes() } else { [0u8; 32] };
    let mut guard = t.dxil.lock().unwrap_or_else(|e| e.into_inner());
    match std::mem::replace(&mut *guard, DxilSlot::Shed(digest)) {
        DxilSlot::Held(cur) if matches && Arc::ptr_eq(&cur, &held) => {
            let len = cur.len() as u64;
            KEPT[2].fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
            KEPT[3].fetch_sub(len, std::sync::atomic::Ordering::Relaxed);
            Some(len)
        }
        DxilSlot::Held(cur) => {
            *guard = DxilSlot::Pinned(cur);
            None
        }
        other => {
            *guard = other;
            None
        }
    }
}

/// The time taken to have a shader's translation (or its quad mask
/// variant's), in ns since the start: by the thread that made it (with the
/// cache's read and the console program's parse; a variant's includes its
/// program's translation where that was made for it), and by threads that
/// waited for another's to be made. Read by the "host pipelines: all made" line.
pub(crate) static TRANSLATION_NS: [std::sync::atomic::AtomicU64; 2] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// `cell`'s translation, made by `init` on first use, its time counted in
/// [`TRANSLATION_NS`] unless it was there already.
fn timed(cell: &OnceLock<Option<Translated>>, init: impl FnOnce() -> Option<Translated>) -> Option<&Translated> {
    if let Some(t) = cell.get() {
        return t.as_ref();
    }
    let began = std::time::Instant::now();
    let mut made_here = false;
    let t = cell.get_or_init(|| {
        made_here = true;
        init()
    });
    let ns = u64::try_from(began.elapsed().as_nanos()).unwrap_or(u64::MAX);
    TRANSLATION_NS[usize::from(!made_here)].fetch_add(ns, std::sync::atomic::Ordering::Relaxed);
    t.as_ref()
}

/// Whether the console depth-tests the pixel program of `container` before it
/// runs (its depth control's test-before-the-program bit, 12, with no depth,
/// stencil or coverage export, bits 0 to 2 and 8). For the diagnostics'
/// counts: the translation declares such a program early depth and stencil
/// to the host unless its outputs' kinds forbid it (`larp_shader`
/// `lower::early_depth`), and its quad mask variant does not.
fn depth_first(container: &[u8]) -> bool {
    use larp_shader::{Container, FourCC, HwStage, native::StageIo};
    let Some(programs) = Container::parse(container)
        .ok()
        .and_then(|c| larp_shader::native_programs(c.part(FourCC::DXIL)?.data).ok())
    else {
        return false;
    };
    programs.iter().any(|p| {
        matches!((p.stage, &p.io), (HwStage::Ps, StageIo::Ps { db_shader_control, .. })
            if db_shader_control & 1 << 12 != 0 && db_shader_control & (0b111 | 1 << 8) == 0)
    })
}

fn quad_mask_source(first: &Shader, fallback: bool) -> Option<Arc<[u8]>> {
    let variant = if fallback {
        first.translate_unreplaced(false)?;
        DxilVariant::Original
    } else {
        first.translated()?;
        DxilVariant::Plain
    };
    first.dxil_bytes(variant)
}

/// The pixel stage of the quad mask variant of a pipeline that has none, for
/// its first stage `first` (`larp_shader::emit::quad_mask_ps`): it reads
/// nothing of the title's and stores nothing. On a replacement fallback,
/// `fallback` makes its input signature from the same original translation
/// that the first stage will use.
pub(crate) fn quad_mask_stage(first: &Shader, fallback: bool) -> Option<Arc<Shader>> {
    let source = quad_mask_source(first, fallback)?;
    let mut host = match larp_shader::emit::quad_mask_ps(&source) {
        Ok(host) => host,
        Err(e) => {
            tracing::warn!(first = %first.hash, error = %e, "quad mask variant: no pixel stage made");
            return None;
        }
    };
    let dxil = Arc::from(std::mem::take(&mut host.dxil));
    let translated = OnceLock::new();
    let _ = translated.set(Some(Translated {
        host,
        used: Vec::new(),
        stores: false,
        stores_by_address: false,
        stores_images: false,
        threads: None,
        replaced: false,
        mesh_only: false,
        dxil: Mutex::new(DxilSlot::Pinned(dxil)),
    }));
    Some(Arc::new(Shader {
        stage: "pixel",
        // (not a program's hash: nothing is found by it)
        hash: format!(
            "{}-quad-mask{}",
            first.hash,
            if fallback { "-fallback" } else { "" }
        ),
        cull: false,
        manifest_rules: OnceLock::new(),
        container: Vec::new(),
        translated,
        quad: OnceLock::new(),
        constant: OnceLock::new(),
        unreplaced: OnceLock::new(),
        unreplaced_quad: OnceLock::new(),
        pruned: Mutex::new(HashMap::new()),
    }))
}

/// For a program that does not translate, what its replacement binds when
/// the folder has one with an interface (`shader_replace::without_translation`),
/// and the console resources its code reads, as [`translate`] gives them.
fn untranslated(container: &[u8], hash: &str, stage: &str) -> Option<Translated> {
    use larp_shader::{Container, FourCC};
    let c = Container::parse(container).ok()?;
    let programs = larp_shader::native_programs(c.part(FourCC::DXIL)?.data).ok()?;
    use larp_shader::HwStage;
    let native = programs.iter().find(|p| matches!(p.stage, HwStage::Vs | HwStage::Ps | HwStage::Ms | HwStage::Cs))?;
    let host = crate::shader_replace::without_translation(hash, stage, native)?;
    Some(native_half(host, programs))
}

/// The translation of `container` that `host_shader` makes (the program's, its quad
/// mask variant, the one with constant buffers: `crate::shader_cache`).
fn translate(
    container: &[u8],
    host_shader: fn(&[u8]) -> Result<larp_shader::emit::HostShader, String>,
) -> Result<Translated, String> {
    translate_with(container, host_shader)
}

fn translate_with(
    container: &[u8],
    host_shader: impl FnOnce(&[u8]) -> Result<larp_shader::emit::HostShader, String>,
) -> Result<Translated, String> {
    use larp_shader::{Container, FourCC};
    // The translation depends on it (a view index past a capped heap).
    crate::descriptor::host::probe_view_limit();
    let c = Container::parse(container).map_err(|e| e.to_string())?;
    let programs = match c.part(FourCC::DXIL) {
        Some(part) => larp_shader::native_programs(part.data).map_err(|e| e.to_string())?,
        None => Vec::new(),
    };
    let host = host_shader(container)?;
    Ok(native_half(host, programs))
}

/// [`Translated`] of `host` and the console programs of its container.
fn native_half(host: larp_shader::emit::HostShader, programs: Vec<larp_shader::NativeProgram>) -> Translated {
    use larp_shader::HwStage;
    let stores = programs.is_empty() || programs.iter().any(stores);
    let stores_by_address = programs.is_empty() || programs.iter().any(stores_by_address);
    let stores_images = programs.is_empty() || programs.iter().any(stores_images);
    let threads = programs.iter().find_map(|p| match p.io {
        larp_shader::native::StageIo::Cs(cs) => Some(cs.threads),
        _ => None,
    });
    let used = programs
        .into_iter()
        .find(|p| {
            matches!(
                p.stage,
                HwStage::Vs | HwStage::Ps | HwStage::Ms | HwStage::Cs
            )
        })
        .map(|p| p.used)
        .unwrap_or_default();
    Translated {
        host,
        used,
        stores,
        stores_by_address,
        stores_images,
        threads,
        replaced: false,
        mesh_only: false,
        dxil: Mutex::new(DxilSlot::Shed([0u8; 32])),
    }
}

/// The console's ray-tracing structure builder (`XboxBvhBuilder.dll`; its programs are the
/// ones with a spilled user-data table) never runs: its calls are answered by host structures
/// (`crate::bvh`), so its stages are dispatched only when those calls are not hooked. Its
/// pipelines are created by the DLL as any other; none gets a host pipeline, and a dispatch of
/// one is dropped (`draw.rs`).
/// Whether `shaders` are a pipeline of the structure builder.
fn of_builder(shaders: &[Arc<Shader>]) -> bool {
    use larp_shader::{Container, FourCC};
    let [shader] = shaders else { return false };
    if shader.stage != "compute" {
        return false;
    }
    let Ok(c) = Container::parse(&shader.container) else {
        return false;
    };
    c.part(FourCC::DXIL)
        .and_then(|part| larp_shader::native_programs(part.data).ok())
        .is_some_and(|programs| programs.iter().any(larp_shader::spill::is_spilled))
}

/// Whether the title's pipeline `this` is one of the structure builder's.
pub(crate) fn is_builder(this: This) -> bool {
    !this.is_null() && pipeline(this).builder
}

/// Whether a console program can store to buffer memory: it has a buffer,
/// typed-buffer, scalar-memory, flat or global store or atomic, or code
/// that is not all known (an instruction of those kinds outside our table,
/// an indirect jump, code that does not decode). Stores to textures
/// (image instructions) and to the program's own scratch memory do not
/// count: neither reaches a buffer's host copy. After upstream #413,
/// which leaves scalar-memory stores out and counts image stores.
fn stores(program: &larp_shader::NativeProgram) -> bool {
    use larp_shader::gfx10::{Encoding, decode};
    let Ok(code) = decode(&program.code) else {
        return true;
    };
    code.iter().any(|i| {
        let name = i.name();
        match i.encoding {
            Encoding::Mubuf
            | Encoding::Mtbuf
            | Encoding::Smem
            | Encoding::Flat
            | Encoding::Global => name.is_none_or(|n| {
                (n.contains("store") || n.contains("atomic")) && !n.contains("scratch")
            }),
            Encoding::Sop1 => name.is_none_or(|n| matches!(n, "s_setpc_b64" | "s_swappc_b64")),
            _ => false,
        }
    })
}

/// Whether a console program can store to a texture through unordered
/// access: an image store or atomic, or code that does not decode. With
/// [`stores`] these are all of a program's unordered-access writes.
fn stores_images(program: &larp_shader::NativeProgram) -> bool {
    use larp_shader::gfx10::{Encoding, decode};
    let Ok(code) = decode(&program.code) else {
        return true;
    };
    code.iter().any(|i| {
        matches!(i.encoding, Encoding::Mimg) && i.name().is_none_or(|n| n.contains("store") || n.contains("atomic"))
    })
}

/// Whether a console program can store through a raw address (title
/// memory by address, `memory.rs`): a flat, global or scalar-memory store
/// or atomic, or code that is not all known. A program that reads by
/// address and stores only through its views writes no copy of title
/// memory by address.
fn stores_by_address(program: &larp_shader::NativeProgram) -> bool {
    use larp_shader::gfx10::{Encoding, decode};
    let Ok(code) = decode(&program.code) else {
        return true;
    };
    code.iter().any(|i| {
        let name = i.name();
        match i.encoding {
            Encoding::Smem | Encoding::Flat | Encoding::Global => {
                name.is_none_or(|n| (n.contains("store") || n.contains("atomic")) && !n.contains("scratch"))
            }
            Encoding::Sop1 => name.is_none_or(|n| matches!(n, "s_setpc_b64" | "s_swappc_b64")),
            _ => false,
        }
    })
}

#[repr(C)]
struct Pipeline {
    object: Object,
    packet: [u32; 8],
    /// Each used stage's container.
    shaders: Vec<Arc<Shader>>,
    /// Whether a list has bound it yet (its shaders are logged then).
    bound: std::sync::atomic::AtomicBool,
    /// What its host pipeline is made from, and the host pipeline once made
    /// (by a worker: the title may release the pipeline meanwhile).
    host: Arc<make::Pending>,
    /// Its quad mask variant's ([`quad_pipeline`]): the one queued at the
    /// start if the list had it (`make::listed`), else queued when a draw
    /// first asks for it.
    quad: OnceLock<Arc<make::Pending>>,
    /// One of the ray-tracing structure builder's ([`of_builder`]): never made nor run.
    builder: bool,
}
const _: () = assert!(offset_of!(Pipeline, packet) == 0x10);

/// Stage names, in description order.
const GRAPHICS_STAGES: [&str; 5] = ["vertex", "pixel", "domain", "hull", "geometry"];

fn pipeline<'a>(this: This) -> &'a Pipeline {
    // SAFETY: the title passes one of our pipelines.
    unsafe { &*this.cast::<Pipeline>() }
}

/// List method: logs each pipeline's shaders the first time a list binds
/// it, so a run lists the shaders its frames need first.
pub(crate) fn bound(this: This) {
    if this.is_null() {
        return;
    }
    let p = pipeline(this);
    if p.bound.swap(true, std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    let frame = crate::frame::current();
    for shader in &p.shaders {
        tracing::trace!(pipeline = ?this, frame, stage = shader.stage, size = shader.container.len(), hash = %shader.hash, "pipeline: first bind");
    }
}

/// The host pipeline of a title pipeline; `None` if one of its shaders does
/// not translate, the host refuses it, or it is still being made (its first
/// use starts that, see [`make`]).
pub(crate) fn host_pipeline<'a>(this: This) -> Option<&'a host::HostPipeline> {
    if this.is_null() {
        return None;
    }
    make::ready(&pipeline(this).host)
}

/// The quad mask variant of a title pipeline's host pipeline: its pixel
/// program's variant in place of the program (`Shader::quad_translated`), or a
/// pixel stage that kills by the mask where it has none, and the sample mask
/// all enabled (the quad mask takes the pipeline's place). Queued on first use;
/// `None` while it is being made, or if it cannot be made.
pub(crate) fn quad_pipeline<'a>(this: This) -> Option<&'a host::HostPipeline> {
    if this.is_null() {
        return None;
    }
    let p = pipeline(this);
    make::ready(p.quad.get_or_init(|| make::shared(make::Pending::quad_of(&p.host))))
}

/// Host pipelines queued and not made yet.
pub(crate) fn making() -> u64 {
    make::waiting()
}

/// Host pipelines, for the performance panel: made (compiled by the
/// driver) and loaded from the library since the start; being made now (our
/// translation and the driver's compile), and queued and not made yet.
pub(crate) fn host_counts() -> [u64; 4] {
    use std::sync::atomic::Ordering::Relaxed;
    [blobs::MADE.load(Relaxed), blobs::LOADED.load(Relaxed), make::making_now(), make::waiting()]
}

/// Draws and dispatches dropped since the last [`take_drops`], by reason
/// (diagnostics).
#[cfg(feature = "diagnostics")]
static DROPS: Mutex<Option<HashMap<String, u64>>> = Mutex::new(None);

/// Shader hashes as printed in the pipeline diagnostics.
fn parse_skip_hashes(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|hash| !hash.is_empty())
        .filter_map(|hash| {
            if hash.len() == 16 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                Some(hash.to_ascii_lowercase())
            } else {
                tracing::warn!(
                    hash,
                    "LARP_SKIP_PIPELINES: expects 16-digit shader hashes, this one is ignored"
                );
                None
            }
        })
        .collect()
}

fn skipped_shader(shaders: &[Arc<Shader>]) -> Option<&str> {
    static HASHES: OnceLock<Vec<String>> = OnceLock::new();
    let hashes = HASHES.get_or_init(|| {
        let value = std::env::var("LARP_SKIP_PIPELINES").unwrap_or_default();
        parse_skip_hashes(&value)
    });
    if hashes.is_empty() || shaders.iter().any(|shader| shader.cull) {
        return None;
    }
    shaders
        .iter()
        .find(|shader| hashes.contains(&shader.hash))
        .map(|shader| shader.hash.as_str())
}

pub(crate) fn is_skipped(this: This) -> bool {
    !this.is_null() && skipped_shader(&pipeline(this).shaders).is_some()
}

/// Counts a draw or dispatch of `this` intentionally skipped or dropped
/// for want of a host pipeline (diagnostics).
#[cfg(feature = "diagnostics")]
pub(crate) fn note_drop(this: This) {
    let why = if this.is_null() {
        Some("no pipeline set".to_owned())
    } else {
        let p = pipeline(this);
        skipped_shader(&p.shaders)
            .map(|hash| format!("skipped shader {hash}"))
            .or_else(|| {
                let why = make::missing(&p.host);
                if why.as_deref() == Some("being made") {
                    make::note_dropped(&p.host);
                }
                why
            })
    };
    if let Some(why) = why {
        note_why_of(this, why);
    }
}

/// Counts a draw or dispatch dropped for `why` (diagnostics).
#[cfg(feature = "diagnostics")]
pub(crate) fn note_why(why: String) {
    note_why_of(std::ptr::null_mut(), why);
}

/// [`note_why`] for a draw or dispatch of `this`: its listing line names
/// the pipeline's programs (and whether they are the structure builder's).
#[cfg(feature = "diagnostics")]
pub(crate) fn note_why_of(this: This, why: String) {
    crate::capture::op(0, || {
        let mut line = format!("DROPPED {why}");
        if !this.is_null() {
            let p = pipeline(this);
            for shader in &p.shaders {
                line.push_str(" | ");
                line.push_str(&shader.hash);
                if p.builder {
                    line.push_str(" (the structure builder's)");
                }
            }
        }
        line
    });
    let mut drops = DROPS.lock().unwrap_or_else(|e| e.into_inner());
    *drops.get_or_insert_with(HashMap::new).entry(why).or_default() += 1;
}

/// The drops counted since the last call, most first (diagnostics).
#[cfg(feature = "diagnostics")]
pub(crate) fn take_drops() -> Vec<(String, u64)> {
    let drops = DROPS.lock().unwrap_or_else(|e| e.into_inner()).take();
    let mut drops: Vec<(String, u64)> = drops.into_iter().flatten().collect();
    // Frame reports only show the first 40 reasons. Keep ties ordered so
    // a HashMap iteration order change cannot change which reasons appear.
    drops.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    drops
}

/// The stage's container, if it has one.
fn copy(stage: &'static str, code: &Bytecode) -> Option<Arc<Shader>> {
    if code.code.is_null() || code.size == 0 {
        return None;
    }
    // SAFETY: the title passes `size` bytes of shader code.
    Some(shader(stage, unsafe {
        std::slice::from_raw_parts(code.code, code.size)
    }))
}

fn hand_out(
    shaders: Vec<Arc<Shader>>,
    graphics: Option<Box<host::GraphicsState>>,
    mut record: created::Record,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    tracing::trace!(?shaders, "pipeline: created");
    let host = make::Pending::new(shaders.clone(), graphics);
    let builder = of_builder(&shaders);
    // The structure builder's are never made; every other is queued for
    // the workers now, and listed for the next start.
    let host = if builder || shaders.is_empty() {
        Arc::new(host)
    } else {
        for s in &shaders {
            record.shader(s);
        }
        created::note(host.key(), &record, &shaders);
        make::created(host)
    };
    let quad = OnceLock::new();
    let pipeline = Box::new(Pipeline {
        object: Object::new(&FUNCTIONS),
        packet: [0; 8],
        host,
        quad,
        builder,
        shaders,
        bound: std::sync::atomic::AtomicBool::new(false),
    });
    object::hand_out(PIPELINE, pipeline, iid, &PIPELINE_IIDS, out)
}

/// Device method.
pub(crate) extern "system" fn create_graphics(
    _: This,
    desc: *const GraphicsHead,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    let stages = GRAPHICS_STAGES.iter().zip(&desc.stages);
    let shaders = stages.filter_map(|(s, c)| copy(s, c)).collect();
    hand_out(shaders, None, created::Record::new(false), iid, out)
}

/// Device method.
pub(crate) extern "system" fn create_compute(
    _: This,
    desc: *const ComputeHead,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    hand_out(
        copy("compute", &desc.stage).into_iter().collect(),
        None,
        created::Record::new(false),
        iid,
        out,
    )
}

/// Device method 0x1f0: the plain compute description plus console
/// extensions `(desc, extension count, extensions, iid, out)`.
/// shortcut: the extensions (console shader settings) are ignored, as is
/// the rest of the description.
pub(crate) extern "system" fn create_compute_x(
    this: This,
    desc: *const ComputeHead,
    _extensions: u32,
    _extended: *const u8,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    create_compute(this, desc, iid, out)
}

/// A pipeline described as a stream: its size and the subobjects, each a
/// type then its data, padded to 8 bytes.
#[repr(C)]
pub(crate) struct StreamDesc {
    size: usize,
    stream: *const u8,
}

/// A subobject type's size (type included), and the stage it is if it is a
/// shader. The console numbers amplification and mesh shaders 23 and 24
/// (PC: 24 and 25); its own types from 25 on are not sized yet.
fn subobject(kind: u32) -> Option<(usize, Option<&'static str>)> {
    let stage = |name| Some((24, Some(name)));
    match kind {
        1 => stage("vertex"),
        2 => stage("pixel"),
        3 => stage("domain"),
        4 => stage("hull"),
        5 => stage("geometry"),
        6 => stage("compute"),
        23 => stage("amplification"),
        24 => stage("mesh"),
        0 => Some((16, None)),
        12 | 19 => Some((24, None)),
        7 | 15 => Some((40, None)),
        8 => Some((336, None)),
        10 => Some((48, None)),
        11 => Some((56, None)),
        17 => Some((16, None)),
        21 => Some((64, None)),
        22 => Some((32, None)),
        9 | 13 | 14 | 16 | 18 | 20 => Some((8, None)),
        _ => None,
    }
}

/// Device method: a pipeline from a stream; the shaders are kept, and the
/// graphics state for the host pipeline.
pub(crate) extern "system" fn create_stream(
    _: This,
    desc: *const StreamDesc,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    if desc.stream.is_null() {
        return E_INVALIDARG;
    }
    let mut shaders = Vec::new();
    let mut graphics = host::GraphicsState::default();
    let mut record = created::Record::new(true);
    let mut at = 0;
    while at + 8 <= desc.size {
        // SAFETY: inside the stream the title passes.
        let kind = unsafe { desc.stream.add(at).cast::<u32>().read_unaligned() };
        let Some((size, stage)) = subobject(kind) else {
            tracing::warn!(
                kind,
                at,
                "pipeline subobject: of unknown size, the rest of the description is ignored"
            );
            break;
        };
        if let Some(stage) = stage {
            // SAFETY: a shader subobject has its bytecode at +8.
            let code = unsafe { &*desc.stream.add(at + 8).cast::<Bytecode>() };
            shaders.extend(copy(stage, code));
        }
        // SAFETY: a whole subobject of this kind, `size` bytes, lies at `at`.
        unsafe {
            if graphics.read(kind, desc.stream.add(at)) {
                record.subobject(kind, desc.stream.add(at), size);
            }
        }
        at += size;
    }
    hand_out(shaders, Some(Box::new(graphics)), record, iid, out)
}

extern "system" fn query(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    let found = object::is(iid, &PIPELINE_IIDS).then_some(this);
    object::answer(PIPELINE, iid, found, out)
}
extern "system" fn release(this: This) -> u32 {
    object::release_boxed::<Pipeline>(this)
}

/// IUnknown 3, object 4, device child 1, pipeline 3.
static FUNCTIONS: Table<24> = {
    let mut f = object::d3d12_object(object::missing_table::<PIPELINE, 24>());
    f[0] = query as *const ();
    f[2] = release as *const ();
    f[7] = object::parent_device as *const (); // 0x38
    Table(f)
};

mod blobs;
pub(crate) mod cache_gc;
mod created;
pub(crate) mod host;
mod make;
mod manifest;
pub(crate) mod sampler_pin;
mod warm;
pub use warm::warm_pipelines;

/// Has the blobs' writer append to the lists of the title's creations
/// (`blobs::save_soon`); called by the host's sweep.
pub(crate) fn save_lists_soon() {
    blobs::save_soon();
}

/// The pipelines' part of the report when the host device is removed
/// (`blobs::removal_note`).
pub(crate) fn removal_note() -> String {
    blobs::removal_note()
}

/// Copies the host driver pipeline compilation call currently executing on the
/// calling thread into `out` as UTF-8, returning the byte count written
/// (`blobs::crash_note`). Destructor-free, lock-free, and zero-allocation for
/// crash handlers.
pub fn crash_note(out: &mut [u8]) -> usize {
    blobs::crash_note(out)
}

/// `dump` prints every thread's stack (`larp_loader::dump_stacks`); the
/// stall observer calls it at the first report of each of the first
/// `LARP_STALL_STACKS` stalls (one by default).
pub fn stacks_at_stall(dump: fn()) {
    crate::stall::stacks_with(dump);
}

/// Keeps compiled host pipelines, and the list of the pipelines the title
/// creates, in `dir` (a folder of the cache) across runs. `build` is what
/// the executable was built from: a change to it is a change to the names
/// a pipeline can have, so the sweep (`cache_gc`) runs again.
pub fn use_pipeline_cache(dir: std::path::PathBuf, build: &str) {
    blobs::use_pipeline_cache(dir, build);
}

/// The title's watchdog heartbeat is at `at` (`larp_loader::watchdog_heartbeat`):
/// while the title's threads wait for pipelines it is fed ([`make`]).
pub fn feed_watchdog_at(at: usize) {
    make::feed_watchdog_at(at);
}

pub(crate) use make::Feeding;

/// Whether the title is kept at its menu while its pipelines are made
/// (`make::holding_input`).
pub fn holding_input() -> bool {
    make::holding_input()
}

/// Holds the calling title thread until every queued pipeline is made
/// (`make::wait_until_all_made`).
pub fn wait_until_all_made() {
    make::wait_until_all_made();
}

/// Before the host device is made (`blobs::prepare_host`).
pub(crate) fn prepare_host() {
    blobs::prepare_host();
}

/// Give the background writer up to two seconds to finish queued blobs
/// and save the title's pipeline lists and cache metadata.
pub fn save_pipeline_cache() {
    blobs::end();
}

/// The diagnostics report's line of the pipeline blobs (`blobs::report`).
#[cfg(feature = "diagnostics")]
pub(crate) fn blobs_report() {
    blobs::report();
}

/// Pixel programs translated (or taken from the cache) whose killed lanes go on with their
/// quad, and their kills (`larp_shader::emit::live_quad_kills`).
#[cfg(feature = "diagnostics")]
static LIVE_QUADS: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Compute programs translated (or taken from the cache), not replaced, whose console waves run
/// as two host waves that meet around their LDS accesses, with their meetings made and left out
/// (`larp_shader::emit::HostShader::lds_meetings`).
#[cfg(feature = "diagnostics")]
static LDS_MEETINGS: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// The diagnostics report's line of [`LDS_MEETINGS`].
#[cfg(feature = "diagnostics")]
pub(crate) fn lds_meetings_report() {
    use std::sync::atomic::Ordering::Relaxed;
    tracing::debug!(
        "compute programs whose console waves are two host waves meeting around their LDS accesses: {} \
         translated since the start, {} meetings made in them and {} left out where no LDS write lies since \
         they met (each named in a line \"console waves in two host waves\")",
        LDS_MEETINGS[0].load(Relaxed),
        LDS_MEETINGS[1].load(Relaxed),
        LDS_MEETINGS[2].load(Relaxed)
    );
}

/// Programs translated (or taken from the cache) that read other lanes as the console's lanes, and
/// those instructions, by kind (`larp_shader::emit::lane_reads`): pixel reads within a quad,
/// compute samples with implicit derivatives, `ds_bpermute_b32` in a compute wave of 64.
#[cfg(feature = "diagnostics")]
static LANE_READS: [std::sync::atomic::AtomicU64; 6] = [const { std::sync::atomic::AtomicU64::new(0) }; 6];

/// The diagnostics report's line of [`LANE_READS`].
#[cfg(feature = "diagnostics")]
pub(crate) fn lane_reads_report() {
    use std::sync::atomic::Ordering::Relaxed;
    let n = |k: usize| LANE_READS[k].load(Relaxed);
    tracing::debug!(
        "cross-lane reads as the console's, translated since the start: pixel programs reading within their \
         quads through quad operations (helper lanes included) {} ({} reads); compute programs sampling by \
         gradients from their quads {} ({} samples); compute programs permuting within each half of a wave of \
         64 {} ({} permutes)",
        n(0),
        n(1),
        n(2),
        n(3),
        n(4),
        n(5)
    );
}

/// The diagnostics report's line of [`LIVE_QUADS`].
#[cfg(feature = "diagnostics")]
pub(crate) fn live_quads_report() {
    use std::sync::atomic::Ordering::Relaxed;
    tracing::debug!(
        "pixel programs whose killed lanes go on with their quad (structure::live_quad_sources): {} \
         translated since the start, {} kills in them (each named in a line \"killed lanes go on \
         with their quad\")",
        LIVE_QUADS[0].load(Relaxed),
        LIVE_QUADS[1].load(Relaxed)
    );
}

#[cfg(test)]
mod shed_tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use super::*;

    /// Serializes tests that observe or mutate process-global `KEPT` counters.
    static KEPT_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn host_shader(dxil: Vec<u8>) -> larp_shader::emit::HostShader {
        larp_shader::emit::HostShader {
            stage: larp_shader::HwStage::Ps,
            dxil,
            user_data: Vec::new(),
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

    fn translated(dxil: Vec<u8>, replaced: bool) -> Translated {
        let mut t = Translated {
            host: host_shader(dxil),
            used: Vec::new(),
            stores: false,
            stores_by_address: false,
            stores_images: false,
            threads: None,
            replaced,
            mesh_only: false,
            dxil: Mutex::new(DxilSlot::Shed([0u8; 32])),
        };
        t.store_dxil(replaced);
        t
    }

    fn make_shader(
        stage: &'static str,
        container: &[u8],
        normal: Option<Translated>,
        quad: Option<Translated>,
    ) -> Shader {
        let translated = OnceLock::new();
        let _ = translated.set(normal);
        let quad_lock = OnceLock::new();
        let _ = quad_lock.set(quad);
        Shader {
            stage,
            hash: "0123456789abcdef".to_owned(),
            container: container.to_vec(),
            translated,
            quad: quad_lock,
            constant: OnceLock::new(),
            cull: false,
            manifest_rules: OnceLock::new(),
            unreplaced: OnceLock::new(),
            unreplaced_quad: OnceLock::new(),
            pruned: Default::default(),
        }
    }

    fn rebalance(t: &Translated) {
        let prev = std::mem::replace(&mut *t.dxil.lock().unwrap(), DxilSlot::Shed([0u8; 32]));
        if let DxilSlot::Held(bytes) | DxilSlot::Pinned(bytes) = prev {
            KEPT[2].fetch_sub(1, Ordering::Relaxed);
            KEPT[3].fetch_sub(bytes.len() as u64, Ordering::Relaxed);
        }
    }

    #[test]
    fn shed_dxil_flag_parser_defaults_on_and_accepts_off_values() {
        assert!(shed_dxil_enabled_from(None));
        assert!(shed_dxil_enabled_from(Some("1")));
        assert!(shed_dxil_enabled_from(Some("true")));
        assert!(!shed_dxil_enabled_from(Some("0")));
        assert!(!shed_dxil_enabled_from(Some("off")));
        assert!(!shed_dxil_enabled_from(Some(" FALSE ")));
        assert!(!shed_dxil_enabled_from(Some("no")));
    }

    #[test]
    fn store_dxil_moves_host_dxil_into_slot_and_tracks_kept() {
        let _lock = KEPT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut t = Translated {
            host: host_shader(vec![1, 2, 3, 4]),
            used: Vec::new(),
            stores: false,
            stores_by_address: false,
            stores_images: false,
            threads: None,
            replaced: false,
            mesh_only: false,
            dxil: Mutex::new(DxilSlot::Shed([0u8; 32])),
        };
        let before = kept();
        t.store_dxil(false);
        assert!(t.host.dxil.is_empty());
        assert!(matches!(&*t.dxil.lock().unwrap(), DxilSlot::Held(b) if &**b == [1, 2, 3, 4]));
        let after = kept();
        assert_eq!(after[2], before[2] + 1);
        assert_eq!(after[3], before[3] + 4);
        rebalance(&t);
        assert_eq!(kept()[2], before[2]);
        assert_eq!(kept()[3], before[3]);
    }

    #[test]
    fn shed_and_reload_round_trip_normal_and_quad_masked() {
        let _lock = KEPT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let no_fallback = |_: &[u8], _: DxilVariant| -> Option<Arc<[u8]>> { panic!("unexpected fallback") };
        let s = make_shader("pixel", b"fake-container-normal", Some(translated(vec![1, 2, 3, 4], false)), None);
        let reload = |_: &[u8], variant: DxilVariant| {
            assert_eq!(variant, DxilVariant::Plain);
            Some(Arc::from(&[1u8, 2, 3, 4][..]))
        };
        assert_eq!(s.shed_dxil_if_safe_with(DxilVariant::Plain, true, &reload), Some(4));
        // Second shed attempt is a no-op (never double-subtracts KEPT).
        assert_eq!(s.shed_dxil_if_safe_with(DxilVariant::Plain, true, &reload), None);
        assert_eq!(s.container, b"fake-container-normal".to_vec(), "container must never be shed");
        assert!(matches!(&*s.translated().unwrap().dxil.lock().unwrap(), DxilSlot::Shed(_)));
        assert_eq!(s.dxil_bytes_with(DxilVariant::Plain, &reload, &no_fallback).as_deref(), Some(&[1u8, 2, 3, 4][..]));
        assert!(
            matches!(&*s.translated().unwrap().dxil.lock().unwrap(), DxilSlot::Shed(_)),
            "on-demand reload must not re-pin"
        );

        let q = make_shader("pixel", b"fake-container-quad", None, Some(translated(vec![5, 6, 7], false)));
        let reload_q = |_: &[u8], variant: DxilVariant| {
            assert_eq!(variant, DxilVariant::Quad);
            Some(Arc::from(&[5u8, 6, 7][..]))
        };
        assert_eq!(q.shed_dxil_if_safe_with(DxilVariant::Quad, true, &reload_q), Some(3));
        assert_eq!(q.container, b"fake-container-quad".to_vec());
        assert_eq!(q.dxil_bytes_with(DxilVariant::Quad, &reload_q, &no_fallback).as_deref(), Some(&[5u8, 6, 7][..]));
        assert!(matches!(&*q.quad_translated().unwrap().dxil.lock().unwrap(), DxilSlot::Shed(_)));
    }

    #[test]
    fn in_flight_bytecode_survives_shedding_of_each_additional_variant() {
        let _lock = KEPT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let s = make_shader("pixel", b"container", None, None);
        for (variant, byte) in [
            (DxilVariant::Constant, 1u8),
            (DxilVariant::Original, 2),
            (DxilVariant::OriginalQuad, 3),
        ] {
            assert!(variant.slot(&s).set(Some(translated(vec![byte], false))).is_ok());
            let held = s.dxil_bytes(variant).unwrap();
            let reload = |_: &[u8], which| {
                assert_eq!(which, variant);
                Some(Arc::<[u8]>::from([byte]))
            };
            assert_eq!(s.shed_dxil_if_safe_with(variant, true, &reload), Some(1));
            assert_eq!(&*held, &[byte]);
            let reloaded = s.dxil_bytes_with(variant, &reload, &|_, _| unreachable!()).unwrap();
            assert_eq!(reloaded, held);
        }
    }

    #[test]
    fn shed_reload_verifies_digest_and_falls_back_to_direct_translation() {
        let _lock = KEPT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let s = make_shader("pixel", b"fake-container", Some(translated(vec![10, 20, 30, 40], false)), None);
        let initial_cache = |_: &[u8], _: DxilVariant| Some(Arc::from(&[10u8, 20, 30, 40][..]));
        assert_eq!(s.shed_dxil_if_safe_with(DxilVariant::Plain, true, &initial_cache), Some(4));

        // 1. Missing cache entry recovers via direct translation fallback.
        let missing_cache = |_: &[u8], _: DxilVariant| None;
        let good_fallback = |_: &[u8], _: DxilVariant| Some(Arc::from(&[10u8, 20, 30, 40][..]));
        assert_eq!(
            s.dxil_bytes_with(DxilVariant::Plain, &missing_cache, &good_fallback).as_deref(),
            Some(&[10u8, 20, 30, 40][..])
        );

        // 2. Single-byte mutated cache entry is rejected by digest check and recovered via fallback.
        let mutated_cache = |_: &[u8], _: DxilVariant| Some(Arc::from(&[10u8, 20, 30, 99][..]));
        assert_eq!(
            s.dxil_bytes_with(DxilVariant::Plain, &mutated_cache, &good_fallback).as_deref(),
            Some(&[10u8, 20, 30, 40][..])
        );

        // 3. If fallback also fails digest check, fail closed (never pair mismatched DXIL).
        let bad_fallback = |_: &[u8], _: DxilVariant| Some(Arc::from(&[1u8, 2, 3, 4][..]));
        assert_eq!(s.dxil_bytes_with(DxilVariant::Plain, &mutated_cache, &bad_fallback), None);
    }

    #[test]
    fn extract_vsh1_dxil_validates_header_and_bounds() {
        let mut entry = b"VSH1".to_vec();
        entry.extend(5u32.to_le_bytes()); // HwStage::Ps
        entry.extend(4u32.to_le_bytes());
        entry.extend([0xDE, 0xAD, 0xBE, 0xEF]);
        entry.extend(0u32.to_le_bytes()); // trailing user_data count
        assert_eq!(extract_vsh1_dxil(&entry).as_deref(), Some(&[0xDEu8, 0xAD, 0xBE, 0xEF][..]));

        assert!(extract_vsh1_dxil(b"BAD!").is_none());
        let mut bad_stage = entry.clone();
        bad_stage[4..8].copy_from_slice(&8u32.to_le_bytes());
        assert!(extract_vsh1_dxil(&bad_stage).is_none());
        // Truncated before trailing metadata word.
        assert!(extract_vsh1_dxil(&entry[..16]).is_none());
        // Truncated inside DXIL.
        assert!(extract_vsh1_dxil(&entry[..14]).is_none());
    }

    #[test]
    fn opt_out_replaced_empty_and_mismatch_stay_pinned_without_reprobing() {
        let _lock = KEPT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let probes = AtomicUsize::new(0);
        let reload = |_: &[u8], _: DxilVariant| {
            probes.fetch_add(1, Ordering::Relaxed);
            Some(Arc::from(&[1u8, 2][..]))
        };
        let no_fallback = |_: &[u8], _: DxilVariant| -> Option<Arc<[u8]>> { panic!("unexpected fallback") };

        let s = make_shader("pixel", b"fake-optout", Some(translated(vec![1, 2], false)), None);
        assert_eq!(s.shed_dxil_if_safe_with(DxilVariant::Plain, false, &reload), None);
        assert_eq!(probes.load(Ordering::Relaxed), 0);
        rebalance(s.translated().unwrap());

        let r = make_shader("pixel", b"fake-replaced", Some(translated(vec![1, 2], true)), None);
        assert_eq!(r.shed_dxil_if_safe_with(DxilVariant::Plain, true, &reload), None);
        assert_eq!(probes.load(Ordering::Relaxed), 0);
        rebalance(r.translated().unwrap());

        let empty = make_shader("pixel", b"", Some(translated(vec![1, 2], false)), None);
        assert_eq!(empty.shed_dxil_if_safe_with(DxilVariant::Plain, true, &reload), None);
        assert_eq!(probes.load(Ordering::Relaxed), 0);
        rebalance(empty.translated().unwrap());

        let mismatch = make_shader("pixel", b"fake-mismatch", Some(translated(vec![9, 9], false)), None);
        assert_eq!(mismatch.shed_dxil_if_safe_with(DxilVariant::Plain, true, &reload), None);
        assert_eq!(probes.load(Ordering::Relaxed), 1);
        // Pinned after first mismatch: subsequent sweeps must not re-probe.
        assert_eq!(mismatch.shed_dxil_if_safe_with(DxilVariant::Plain, true, &reload), None);
        assert_eq!(probes.load(Ordering::Relaxed), 1);
        assert_eq!(mismatch.dxil_bytes_with(DxilVariant::Plain, &reload, &no_fallback).as_deref(), Some(&[9u8, 9][..]));
        rebalance(mismatch.translated().unwrap());
    }

    #[test]
    fn shed_worker_coordinates_coalescing_spawn_failure_and_panic_without_stranding() {
        use std::sync::Barrier;
        use std::sync::atomic::AtomicUsize;

        // 1. Normal exit & coalescing: a concurrent request while active runs a 2nd pass.
        static STATE_NORM: Mutex<ShedState> = Mutex::new(ShedState { active: true, pending: false });
        let ran = AtomicUsize::new(0);
        fn no_respawn() -> std::io::Result<()> {
            panic!("unexpected respawn on normal exit")
        }
        run_shed_worker_loop(
            &STATE_NORM,
            || {
                if ran.fetch_add(1, Ordering::SeqCst) == 0 {
                    assert!(!request_shed_with(&STATE_NORM, || panic!("must coalesce, not spawn")));
                }
            },
            no_respawn,
        );
        assert_eq!(ran.load(Ordering::SeqCst), 2);
        {
            let g = STATE_NORM.lock().unwrap();
            assert!(!g.active && !g.pending);
        }

        // 2. Concurrent caller during spawn failure is serialized and spawns its own worker.
        static STATE_SPAWN: Mutex<ShedState> = Mutex::new(ShedState { active: false, pending: false });
        let entered_fail = Arc::new(Barrier::new(2));
        let release_fail = Arc::new(Barrier::new(2));
        let e1 = Arc::clone(&entered_fail);
        let r1 = Arc::clone(&release_fail);
        let t1 = std::thread::spawn(move || {
            request_shed_with(&STATE_SPAWN, || {
                e1.wait();
                r1.wait();
                Err(std::io::Error::new(std::io::ErrorKind::WouldBlock, "simulated EAGAIN"))
            })
        });
        entered_fail.wait();
        let spawned_second = Arc::new(AtomicBool::new(false));
        let s2 = Arc::clone(&spawned_second);
        let t2 = std::thread::spawn(move || {
            request_shed_with(&STATE_SPAWN, || {
                s2.store(true, Ordering::SeqCst);
                Ok(())
            })
        });
        // Give t2 time to block on STATE_SPAWN before t1 fails spawn.
        std::thread::sleep(std::time::Duration::from_millis(10));
        release_fail.wait();
        assert!(!t1.join().unwrap(), "failing spawn must report false");
        assert!(t2.join().unwrap(), "concurrent caller after failed spawn must acquire and spawn");
        assert!(spawned_second.load(Ordering::SeqCst));
        {
            let mut g = STATE_SPAWN.lock().unwrap();
            assert!(g.active && !g.pending);
            g.active = false;
        }

        // 3. Panic without pending clears cleanly without respawning.
        static STATE_PANIC_IDLE: Mutex<ShedState> = Mutex::new(ShedState { active: true, pending: false });
        static RESPAWN_IDLE: AtomicUsize = AtomicUsize::new(0);
        fn count_idle() -> std::io::Result<()> {
            RESPAWN_IDLE.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_shed_worker_loop(&STATE_PANIC_IDLE, || panic!("simulated panic"), count_idle);
        }));
        assert!(res.is_err());
        assert_eq!(RESPAWN_IDLE.load(Ordering::SeqCst), 0);
        {
            let g = STATE_PANIC_IDLE.lock().unwrap();
            assert!(!g.active && !g.pending);
        }

        // 4. Panic with a concurrent pending request respawns a replacement worker (never strands).
        static STATE_PANIC_PEND: Mutex<ShedState> = Mutex::new(ShedState { active: true, pending: false });
        static RESPAWN_RAN: AtomicUsize = AtomicUsize::new(0);
        fn respawn_replacement() -> std::io::Result<()> {
            std::thread::spawn(|| {
                run_shed_worker_loop(
                    &STATE_PANIC_PEND,
                    || {
                        RESPAWN_RAN.fetch_add(1, Ordering::SeqCst);
                    },
                    respawn_replacement,
                );
            });
            Ok(())
        }
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_shed_worker_loop(
                &STATE_PANIC_PEND,
                || {
                    assert!(!request_shed_with(&STATE_PANIC_PEND, || panic!("must coalesce")));
                    panic!("simulated panic with pending caller");
                },
                respawn_replacement,
            );
        }));
        assert!(res.is_err());
        // Wait for replacement worker to finish and release STATE_PANIC_PEND.
        for _ in 0..200 {
            let g = STATE_PANIC_PEND.lock().unwrap();
            if !g.active && !g.pending && RESPAWN_RAN.load(Ordering::SeqCst) == 1 {
                break;
            }
            drop(g);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(RESPAWN_RAN.load(Ordering::SeqCst), 1);
        {
            let g = STATE_PANIC_PEND.lock().unwrap();
            assert!(!g.active && !g.pending);
        }
    }
}
