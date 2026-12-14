//! Translated shaders kept on disk (decision 0003): under the configured
//! cache folder, keyed by the container's content, by the translator
//! that translated it (the BLAKE3 of its sources and settings, [`build`]),
//! and by the rules by hash that apply to the container's program
//! (`larp_shader::emit::rules_for`), so a changed translator never serves
//! an old translation, one that did not change keeps its translations
//! through a rebuild, and a rule by hash edited, added or removed translates
//! again only the programs it applies to. Entries go through
//! `larp-pipeline`'s content-addressed cache, which writes them
//! atomically; an entry that does not read back is translated again.
//!
//! The entry is our own encoding of [`HostShader`]: a field added to it
//! must be added to `encode` and `decode` too (entries of older builds
//! are ignored anyway).

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use larp_pipeline::{Cache, Converter};
use larp_shader::emit::{HostShader, StaticSampler, UserData};
use larp_shader::resource::RootIndexedView;
use larp_shader::{HwStage, RootType};

use crate::pipeline::cache_gc;

static ROOT: OnceLock<PathBuf> = OnceLock::new();
static CURRENT_GEN: OnceLock<String> = OnceLock::new();
static LEASE: OnceLock<File> = OnceLock::new();
static CACHE: OnceLock<Option<Cache>> = OnceLock::new();
static HITS: AtomicU64 = AtomicU64::new(0);
static MISSES: AtomicU64 = AtomicU64::new(0);

/// Keeps translated shaders in `dir` from now on.
///
/// The cache is opened at its first use, under `dir/<translator build>`:
/// a translation's key holds the build, so no entry of one build is ever
/// read by another. Cleanup of older builds runs later, after warm-up, in
/// `crate::shader_cache_gc` (outside this file so GC edits do not invalidate
/// cached translations).
pub fn use_shader_cache(dir: PathBuf) {
    let dir = std::path::absolute(&dir).unwrap_or(dir);
    let _ = ROOT.set(dir);
}

/// The cache for this build, opened at its first use.
fn cache() -> Option<&'static Cache> {
    CACHE.get_or_init(open_cache).as_ref()
}

fn open_cache() -> Option<Cache> {
    let root = ROOT.get()?;
    if !cache_gc::is_safe_dir(root) {
        tracing::warn!(root = %root.display(), "shader cache: root is not a plain directory, every shader is translated afresh");
        return None;
    }
    let generation = hex(build());
    let dir = root.join(&generation);
    let Some(lease) = cache_gc::lock_shared(root, &generation) else {
        tracing::warn!(dir = %dir.display(), "shader cache: could not acquire shared lease, every shader is translated afresh");
        return None;
    };
    let _ = LEASE.set(lease);
    if std::fs::symlink_metadata(&dir).is_ok() && !cache_gc::is_safe_dir(&dir) {
        tracing::warn!(dir = %dir.display(), "shader cache: generation folder is not a plain directory, every shader is translated afresh");
        return None;
    }
    match Cache::open(&dir) {
        Ok(cache) => {
            if !cache_gc::is_safe_dir(&dir) {
                tracing::warn!(dir = %dir.display(), "shader cache: generation folder is not a plain directory, every shader is translated afresh");
                return None;
            }
            cache_gc::stamp_last_used(&dir);
            let _ = CURRENT_GEN.set(generation);
            Some(cache)
        }
        Err(e) => {
            tracing::warn!(error = %e, "shader cache: cannot be opened, every shader is translated afresh");
            None
        }
    }
}

/// What identifies this translator, by which the entries are kept apart.
pub(crate) fn build_id() -> &'static [u8; 32] {
    build()
}

/// The shader cache root and active generation name, for `crate::shader_cache_gc`.
pub(crate) fn gc_target() -> Option<(&'static Path, &'static str)> {
    Some((ROOT.get()?.as_path(), CURRENT_GEN.get()?.as_str()))
}

/// Refreshes `.last-used` for the active shader generation (called at exit so
/// long sessions remain fresh).
pub(crate) fn touch_last_used() {
    if let Some((root, current)) = gc_target() {
        cache_gc::stamp_last_used(&root.join(current));
    }
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(text, "{byte:02x}");
    }
    text
}

/// Shaders found in the cache and translated since the start.
pub(crate) fn counts() -> (u64, u64) {
    (HITS.load(Ordering::Relaxed), MISSES.load(Ordering::Relaxed))
}

/// Mixes the host's minimum wave width into the shader cache key only when
/// `< 32` (sub-32-lane hosts such as Intel Arc Xe), leaving 32/64-lane hosts
/// (AMD RDNA, NVIDIA) with an unchanged cache key.
fn hash_host_min_wave(hash: &mut blake3::Hasher, min_wave: u32) {
    if min_wave < 32 {
        hash.update(b"min_wave=");
        hash.update(&min_wave.to_le_bytes());
    }
}

/// What identifies this translator: the BLAKE3 of its sources
/// (`larp_shader::SOURCES`, their code without comments, doc comments and
/// tests: the rules by hash are not among them, each program's key takes
/// its own, [`cached`]), of this file's code likewise (the entries'
/// encoding, `LARP_SHADER_CACHE_SOURCE` from `build.rs`), of
/// the package version, and of the translation settings it runs with (the loop limit, the view heap's null slot and the
/// end of the title's slots there, the clean-up passes, and every
/// `LARP_` switch a translation reads, `larp_shader::SWITCHES`).
fn build() -> &'static [u8; 32] {
    static BUILD: OnceLock<[u8; 32]> = OnceLock::new();
    BUILD.get_or_init(|| {
        let limit = larp_shader::emit::loop_limit();
        if limit != larp_shader::emit::DEFAULT_LOOP_LIMIT {
            tracing::info!(
                limit,
                "LARP_SHADER_LOOP_LIMIT: translated loops stop sooner"
            );
        }
        let mut hash = blake3::Hasher::new();
        for source in [larp_shader::SOURCES, env!("LARP_SHADER_CACHE_SOURCE")] {
            hash.update(&(source.len() as u64).to_le_bytes());
            hash.update(source.as_bytes());
        }
        hash.update(env!("CARGO_PKG_VERSION").as_bytes());
        hash.update(&limit.to_le_bytes());
        // So are the view heap's null slot (it differs by host GPU) and the
        // null slot that ends the title's slots there (it follows from the
        // host's own regions, `descriptor/host.rs`): a translation cached
        // with another clamp must not be served.
        crate::descriptor::host::probe_view_limit();
        hash.update(&larp_shader::emit::view_heap_limit().to_le_bytes());
        hash.update(&larp_shader::emit::view_title_limit().to_le_bytes());
        // And whether the host runs waves of 32 (wave64 programs are made
        // for them then), whether AMD pixel heap-index scalarization is
        // active, whether rounded reciprocals are corrected (not on AMD) and
        // whether halves are rounded natively (`LARP_NATIVE_F16` on a host with them)
        // and whether packed halves travel packed (`LARP_PACKED_HALVES` on a host with
        // barycentrics): known once the host is made, as it is now.
        hash.update(&[
            u8::from(larp_shader::emit::host_uses_wave32()),
            u8::from(larp_shader::emit::heap_first_lane()),
            u8::from(larp_shader::emit::rcp_rounded()),
            u8::from(larp_shader::emit::native_f16()),
            u8::from(larp_shader::emit::packed_halves()),
            u8::from(larp_shader::emit::flat_wave_base()),
        ]);
        // And the programs whose heap indices are marked non-uniform: their
        // default list depends on the host (RDNA 2), not only on
        // LARP_HEAP_NONUNIFORM.
        for program in larp_shader::emit::heap_nonuniform_programs() {
            hash.update(&program.to_le_bytes());
        }
        // So are the switches a translation reads: without them here a
        // run with a translator switch set is served the translations an
        // earlier run of the same executable cached with the switch unset.
        for name in larp_shader::SWITCHES {
            // Keyed per mesh in emit::rules_for (`LARP_MESH_COUNTS`) or in its own
            // pruned cache converter (`LARP_MESH_PRUNE`). Toggling them need not
            // invalidate unrelated shaders.
            if *name == "LARP_MESH_COUNTS" || *name == "LARP_MESH_PRUNE" {
                continue;
            }
            hash.update(name.as_bytes());
            hash.update(b"=");
            if let Some(value) = std::env::var_os(name) {
                hash.update(value.as_encoded_bytes());
            }
            hash.update(&[0]);
        }
        // And which clean-up passes ran over the translated code.
        hash.update(&larp_shader::emit::shader_opt().to_le_bytes());
        hash_host_min_wave(&mut hash, larp_shader::emit::host_min_wave());
        *hash.finalize().as_bytes()
    })
}

/// The translation of a console shader container, from the cache when
/// there is one.
pub(crate) fn host_shader(container: &[u8]) -> Result<HostShader, String> {
    let translate = |c: &[u8]| larp_shader::emit::translate(c).map_err(|e| e.to_string());
    translation(container, "shader.dxil", translate)
}

/// The translation that reads tables' constant views as constant buffers
/// (`larp_shader::emit::translate_constant_buffers`), from the cache when there
/// is one: an entry of its own, beside the program's translation.
pub(crate) fn host_shader_constant_buffers(container: &[u8]) -> Result<HostShader, String> {
    let translate = |c: &[u8]| larp_shader::emit::translate_constant_buffers(c).map_err(|e| e.to_string());
    translation(container, "shader-constant-buffers.dxil", translate)
}

/// The quad mask variant of a pixel program's translation
/// (`larp_shader::emit::translate_quad_masked`), from the cache when there
/// is one: an entry of its own, beside the program's translation.
pub(crate) fn host_shader_quad_masked(container: &[u8]) -> Result<HostShader, String> {
    let translate = |c: &[u8]| larp_shader::emit::translate_quad_masked(c).map_err(|e| e.to_string());
    translation(container, "shader-quad-mask.dxil", translate)
}

/// The mesh-output-pruned translation for a specific canonical live-output
/// subset (`larp_shader::emit::translate_mesh_pruned`), cached in its own
/// converter namespace keyed by `(rules_for(container), live.digest, constant_buffers)`.
pub(crate) fn host_shader_mesh_pruned(
    container: &[u8],
    live: &larp_shader::emit::MeshLiveOutputs,
    constant_buffers: bool,
) -> Result<HostShader, String> {
    let mut rules_hash = blake3::Hasher::new();
    rules_hash.update(&larp_shader::emit::rules_for(container));
    rules_hash.update(&live.digest);
    rules_hash.update(&[u8::from(constant_buffers)]);
    let rules = *rules_hash.finalize().as_bytes();
    let translate = |c: &[u8]| {
        larp_shader::emit::translate_mesh_pruned(c, live, constant_buffers).map_err(|e| e.to_string())
    };
    match cache() {
        Some(cache) => cached(
            cache,
            "shader-mesh-pruned.dxil",
            build(),
            larp_shader::emit::host_uses_wave32(),
            larp_shader::emit::differs_by_diagnostics(container),
            &rules,
            container,
            translate,
        ),
        None => translate(container),
    }
}

fn translation(
    container: &[u8],
    id: &'static str,
    translate: impl Fn(&[u8]) -> Result<HostShader, String> + Send + Sync,
) -> Result<HostShader, String> {
    match cache() {
        Some(cache) => cached(
            cache,
            id,
            build(),
            larp_shader::emit::host_uses_wave32(),
            larp_shader::emit::differs_by_diagnostics(container),
            &larp_shader::emit::rules_for(container),
            container,
            translate,
        ),
        None => translate(container),
    }
}

/// The cache entry's converter: the build, host wave mode, diagnostics mark,
/// rules and container in ([`KEYED`] bytes before the container), the encoded
/// translation out. `ran` tells a miss from a hit.
struct Translate<F> {
    /// The converter's name: the translation or its quad mask variant.
    id: &'static str,
    translate: F,
    ran: AtomicBool,
}

impl<F: Fn(&[u8]) -> Result<HostShader, String> + Send + Sync> Converter for Translate<F> {
    fn id(&self) -> &'static str {
        self.id
    }
    fn version(&self) -> u32 {
        // Version 1 did not distinguish translations made for 32-lane hosts.
        2
    }
    fn convert(&self, input: &[u8]) -> anyhow::Result<Vec<u8>> {
        self.ran.store(true, Ordering::Relaxed);
        let shader = (self.translate)(&input[KEYED..]).map_err(anyhow::Error::msg)?;
        let _zone = larp_tracy::zone!("shader cache: encode");
        Ok(encode(&shader))
    }
}

/// The key's bytes before the container: the build, the host wave mode, the
/// diagnostics mark and the rules.
const KEYED: usize = 32 + 1 + 1 + 32;

/// `diagnostics`: whether this build's translation of the container is one a
/// build without the diagnostics feature does not make
/// (`larp_shader::emit::differs_by_diagnostics`). Only those entries are
/// kept apart: every other translation is the same in both builds, which
/// share them. `rules`: the digest of the rules by hash that apply to the
/// container's program (`larp_shader::emit::rules_for`).
fn cached(
    cache: &Cache,
    id: &'static str,
    build: &[u8; 32],
    wave32: bool,
    diagnostics: bool,
    rules: &[u8; 32],
    container: &[u8],
    translate: impl Fn(&[u8]) -> Result<HostShader, String> + Send + Sync,
) -> Result<HostShader, String> {
    let input = [&build[..], &[u8::from(wave32)], &[u8::from(diagnostics)], &rules[..], container].concat();
    debug_assert_eq!(input.len(), KEYED + container.len());
    let converter = Translate {
        id,
        translate,
        ran: AtomicBool::new(false),
    };
    for _ in 0..2 {
        let path = cache
            .get_or_convert(&converter, &input)
            .map_err(|e| format!("{e:#}"))?;
        let read = {
            let _zone = larp_tracy::zone!("shader cache: read");
            std::fs::read(&path).ok().and_then(|b| decode(&b))
        };
        if let Some(shader) = read {
            let (counter, what) = if converter.ran.load(Ordering::Relaxed) {
                (&MISSES, "translated and cached")
            } else {
                (&HITS, "from the cache")
            };
            counter.fetch_add(1, Ordering::Relaxed);
            tracing::trace!(path = %path.display(), "shader cache: {what}");
            return Ok(shader);
        }
        tracing::debug!(path = %path.display(), "shader cache: entry unreadable, translated again");
        let _ = std::fs::remove_file(&path);
    }
    MISSES.fetch_add(1, Ordering::Relaxed);
    (converter.translate)(container)
}

const MAGIC: &[u8; 4] = b"VSH1";
const STAGES: [HwStage; 8] = [
    HwStage::Ls,
    HwStage::Hs,
    HwStage::Es,
    HwStage::Gs,
    HwStage::Vs,
    HwStage::Ps,
    HwStage::Ms,
    HwStage::Cs,
];

fn root_code(r: RootType) -> u32 {
    match r {
        RootType::Constants => 0,
        RootType::Descriptor => 1,
        RootType::Table => 2,
        RootType::ImmediateSampler => 3,
        RootType::ResourceHeap => 4,
        RootType::SamplerHeap => 5,
        RootType::Other(x) => 6 + x,
    }
}

fn root_type(code: u32) -> RootType {
    match code {
        0 => RootType::Constants,
        1 => RootType::Descriptor,
        2 => RootType::Table,
        3 => RootType::ImmediateSampler,
        4 => RootType::ResourceHeap,
        5 => RootType::SamplerHeap,
        x => RootType::Other(x - 6),
    }
}

/// Little-endian words and length-prefixed lists.
fn encode(s: &HostShader) -> Vec<u8> {
    let mut out = MAGIC.to_vec();
    let word = |out: &mut Vec<u8>, v: u32| out.extend(v.to_le_bytes());
    let stage = STAGES.iter().position(|&x| x == s.stage).unwrap_or(0) as u32;
    word(&mut out, stage);
    word(&mut out, s.dxil.len() as u32);
    out.extend(&s.dxil);
    word(&mut out, s.user_data.len() as u32);
    for u in &s.user_data {
        for v in [u.index, u32::from(u.slot), root_code(u.root), u.dword] {
            word(&mut out, v);
        }
    }
    word(&mut out, s.samplers.len() as u32);
    for sampler in &s.samplers {
        for &v in sampler {
            word(&mut out, v);
        }
    }
    word(&mut out, s.static_samplers.len() as u32);
    for t in &s.static_samplers {
        let [u, v, w] = t.address;
        let words = [
            t.filter,
            u,
            v,
            w,
            t.mip_lod_bias.to_bits(),
            t.max_anisotropy,
            t.comparison,
            t.border,
            t.min_lod.to_bits(),
            t.max_lod.to_bits(),
        ];
        for v in words {
            word(&mut out, v);
        }
    }
    for slots in [&s.root_cbvs, &s.root_srvs, &s.root_uavs] {
        word(&mut out, slots.len() as u32);
        out.extend(slots);
    }
    word(&mut out, s.root_indexed_views.len() as u32);
    for view in &s.root_indexed_views {
        for value in [
            u32::from(view.table_slot),
            u32::from(view.constant_slot),
            view.constant_dword,
            view.byte_offset,
            u32::from(view.shift),
        ] {
            word(&mut out, value);
        }
    }
    word(&mut out, s.half_views.len() as u32);
    for &(slot, dword) in &s.half_views {
        word(&mut out, u32::from(slot));
        word(&mut out, dword);
    }
    word(&mut out, s.half_accesses);
    for n in s.lds_meetings {
        word(&mut out, n);
    }
    word(&mut out, s.constant_reads.len() as u32);
    for &(slot, dword, end, computed) in &s.constant_reads {
        for value in [u32::from(slot), dword, end, computed] {
            word(&mut out, value);
        }
    }
    word(&mut out, s.table_cbvs.len() as u32);
    for &(slot, dword) in &s.table_cbvs {
        word(&mut out, u32::from(slot));
        word(&mut out, dword);
    }
    word(&mut out, s.slot_views.len() as u32);
    for &(slot, entry) in &s.slot_views {
        word(&mut out, u32::from(slot));
        word(&mut out, entry);
    }
    out
}

fn decode(bytes: &[u8]) -> Option<HostShader> {
    struct Reader<'a>(&'a [u8]);
    impl<'a> Reader<'a> {
        fn take(&mut self, n: usize) -> Option<&'a [u8]> {
            let (head, rest) = self.0.split_at_checked(n)?;
            self.0 = rest;
            Some(head)
        }
        fn word(&mut self) -> Option<u32> {
            Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
        }
        fn list(&mut self) -> Option<Vec<u8>> {
            let n = self.word()? as usize;
            Some(self.take(n)?.to_vec())
        }
    }
    let mut r = Reader(bytes);
    if r.take(4)? != MAGIC {
        return None;
    }
    let stage = *STAGES.get(r.word()? as usize)?;
    let dxil = r.list()?;
    let n = r.word()? as usize;
    let mut user_data = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        user_data.push(UserData {
            index: r.word()?,
            slot: u8::try_from(r.word()?).ok()?,
            root: root_type(r.word()?),
            dword: r.word()?,
        });
    }
    let n = r.word()? as usize;
    let mut samplers = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        samplers.push([r.word()?, r.word()?, r.word()?, r.word()?]);
    }
    let n = r.word()? as usize;
    let mut static_samplers = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        static_samplers.push(StaticSampler {
            filter: r.word()?,
            address: [r.word()?, r.word()?, r.word()?],
            mip_lod_bias: f32::from_bits(r.word()?),
            max_anisotropy: r.word()?,
            comparison: r.word()?,
            border: r.word()?,
            min_lod: f32::from_bits(r.word()?),
            max_lod: f32::from_bits(r.word()?),
        });
    }
    let root_cbvs = r.list()?;
    let root_srvs = r.list()?;
    let root_uavs = r.list()?;
    let n = r.word()? as usize;
    let mut root_indexed_views = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        root_indexed_views.push(RootIndexedView {
            table_slot: u8::try_from(r.word()?).ok()?,
            constant_slot: u8::try_from(r.word()?).ok()?,
            constant_dword: r.word()?,
            byte_offset: r.word()?,
            shift: u8::try_from(r.word()?).ok().filter(|&s| s < 32)?,
        });
    }
    let n = r.word()? as usize;
    let mut half_views = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        half_views.push((u8::try_from(r.word()?).ok()?, r.word()?));
    }
    let half_accesses = r.word()?;
    let lds_meetings = [r.word()?, r.word()?];
    let n = r.word()? as usize;
    let mut constant_reads = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        constant_reads.push((u8::try_from(r.word()?).ok()?, r.word()?, r.word()?, r.word()?));
    }
    let n = r.word()? as usize;
    let mut table_cbvs = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        table_cbvs.push((u8::try_from(r.word()?).ok()?, r.word()?));
    }
    let n = r.word()? as usize;
    let mut slot_views = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        slot_views.push((u8::try_from(r.word()?).ok()?, r.word()?));
    }
    r.0.is_empty().then_some(HostShader {
        stage,
        dxil,
        user_data,
        samplers,
        static_samplers,
        root_cbvs,
        root_srvs,
        root_uavs,
        root_indexed_views,
        half_views,
        half_accesses,
        lds_meetings,
        constant_reads,
        table_cbvs,
        slot_views,
    })
}

#[cfg(test)]
mod tests;
