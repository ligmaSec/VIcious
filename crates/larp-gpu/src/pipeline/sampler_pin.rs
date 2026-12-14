//! Deterministic static sampler slots, inspired by VictoryArch e0d11d3
//! (GPL-3.0-or-later). In descriptor-heap mode vkd3d-proton can embed the
//! sampler address at pipeline creation. Letting workers race to be first
//! can therefore defeat the driver's cache even with identical PSO blobs.
//!
//! There is no fixed table: learn the states left in real root signatures
//! after sampler-list selection. Pin the saved set serially inside host
//! creation, before either gameplay or offline workers can use the device.

use super::{blobs, cache_gc};
use crate::descriptor::host::sampler_key;
use std::collections::BTreeSet;
use std::io::{self, Read};
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use windows::Win32::Graphics::Direct3D12::*;

type Key = [u32; 10];
type Keys = BTreeSet<Key>;
pub(crate) type Pin = (ID3D12RootSignature, ID3D12PipelineState);

const FILE: &str = "sampler-pin.bin";
const MAGIC: &[u8; 8] = b"LARPSMP1";
const MAX_CATALOG_SAMPLERS: usize = 512;
// All live root signatures share 2,032 unique static samplers. Leave at
// least 1,776 slots for real pipelines, even if none of their states overlap.
const MAX_RESIDENT_PINS: usize = 256;

fn resident_keys(keys: &Keys) -> impl Iterator<Item = Key> + '_ {
    keys.iter().copied().take(MAX_RESIDENT_PINS)
}

fn warn_over_budget(count: usize) {
    if count > MAX_RESIDENT_PINS {
        static WARNED: std::sync::Once = std::sync::Once::new();
        WARNED.call_once(|| {
            tracing::warn!(
                count,
                limit = MAX_RESIDENT_PINS,
                "static sampler catalog exceeds pin budget"
            );
        });
    }
}

fn enabled(value: Option<&str>, wine: bool, vendor: Option<u32>) -> bool {
    match value
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "1" | "on" => true,
        "0" | "off" => false,
        _ => wine && vendor == Some(0x10de),
    }
}

fn descriptor(k: Key) -> D3D12_STATIC_SAMPLER_DESC {
    D3D12_STATIC_SAMPLER_DESC {
        Filter: D3D12_FILTER(k[0] as i32),
        AddressU: D3D12_TEXTURE_ADDRESS_MODE(k[1] as i32),
        AddressV: D3D12_TEXTURE_ADDRESS_MODE(k[2] as i32),
        AddressW: D3D12_TEXTURE_ADDRESS_MODE(k[3] as i32),
        MipLODBias: f32::from_bits(k[4]),
        MaxAnisotropy: k[5],
        ComparisonFunc: D3D12_COMPARISON_FUNC(k[6] as i32),
        BorderColor: D3D12_STATIC_BORDER_COLOR(k[7] as i32),
        MinLOD: f32::from_bits(k[8]),
        MaxLOD: f32::from_bits(k[9]),
        ShaderRegister: 0,
        RegisterSpace: larp_shader::emit::SAMPLER_SPACE,
        ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
    }
}

fn pin(
    device: &ID3D12Device,
    sampler: D3D12_STATIC_SAMPLER_DESC,
    code: &[u8],
) -> windows::core::Result<Pin> {
    // Both texture views are directly indexed. No descriptors are bound
    // and no command list ever references this pipeline.
    // Bypass the permanent gameplay root cache. A refused PSO must
    // release its probe signature and the static sampler it holds.
    let bytes = super::host::serialize_root_signature(&[], &[sampler], true)?;
    // SAFETY: the serialized signature stays alive through creation.
    let root: ID3D12RootSignature = unsafe { device.CreateRootSignature(0, &bytes)? };
    let desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
        pRootSignature: std::mem::ManuallyDrop::new(Some(root)),
        CS: D3D12_SHADER_BYTECODE {
            pShaderBytecode: code.as_ptr().cast(),
            BytecodeLength: code.len(),
        },
        ..Default::default()
    };
    // SAFETY: the root and shader bytes outlive the call.
    let result = unsafe { device.CreateComputePipelineState(&desc) };
    let root = std::mem::ManuallyDrop::into_inner(desc.pRootSignature).unwrap();
    let pso = result?;
    Ok((root, pso))
}

pub(crate) fn init(device: &ID3D12Device) -> Vec<Pin> {
    let value = std::env::var("LARP_SAMPLER_PIN").ok();
    let on = enabled(
        value.as_deref(),
        crate::host::on_wine(),
        crate::vendor::host(),
    );
    let mut pins = Vec::new();
    if on && let Some(dir) = blobs::dir() {
        let keys = load(dir).unwrap_or_else(|e| {
            tracing::warn!(error = %e, "static sampler pins: cache unreadable");
            Keys::new()
        });
        let mut shaders = [None, None];
        let mut warned = false;
        warn_over_budget(keys.len());
        for key in resident_keys(&keys) {
            // D3D12_FILTER_REDUCTION_TYPE_COMPARISON, bits 7..8.
            let cmp = key[0] >> 7 == 1;
            let code = shaders[usize::from(cmp)]
                .get_or_insert_with(|| larp_shader::emit::sampler_pin::compute(cmp));
            match pin(device, descriptor(key), code) {
                Ok(pair) => pins.push(pair),
                Err(e) if !warned => {
                    tracing::warn!(error = %e, "static sampler pin refused, continuing");
                    warned = true;
                }
                Err(_) => {}
            }
        }
        let _ = CATALOG.set(Mutex::new(Catalog { dirty: false, keys }));
    }
    tracing::info!(
        enabled = on,
        pinned = pins.len(),
        "static samplers: driver slot pinning (LARP_SAMPLER_PIN)"
    );
    pins
}

#[derive(Default)]
struct Catalog {
    keys: Keys,
    dirty: bool,
}

static CATALOG: OnceLock<Mutex<Catalog>> = OnceLock::new();

pub(super) fn observe(samplers: &[D3D12_STATIC_SAMPLER_DESC]) {
    if samplers.is_empty() {
        return;
    }
    let Some(catalog) = CATALOG.get() else { return };
    let mut state = catalog.lock().unwrap_or_else(|e| e.into_inner());
    for sampler in samplers {
        state.insert(sampler_key(sampler));
    }
    let count = state.keys.len();
    drop(state);
    warn_over_budget(count);
}

impl Catalog {
    fn insert(&mut self, key: Key) {
        let Some(key) = canonical_key(key) else {
            return;
        };
        // Keep the same subset regardless of worker order even at the cap.
        if !self.keys.insert(key) {
            return;
        }
        if self.keys.len() > MAX_CATALOG_SAMPLERS && self.keys.pop_last() == Some(key) {
            return;
        }
        self.dirty = true;
    }
}

pub(super) fn dirty() -> bool {
    CATALOG
        .get()
        .is_some_and(|catalog| catalog.lock().unwrap_or_else(|e| e.into_inner()).dirty)
}

pub(super) fn flush() {
    let (Some(catalog), Some(dir)) = (CATALOG.get(), blobs::dir()) else {
        return;
    };
    // Only the blob writer flushes. Release the catalog lock before disk I/O.
    let state = || catalog.lock().unwrap_or_else(|e| e.into_inner());
    let keys = {
        let mut s = state();
        if !std::mem::take(&mut s.dirty) {
            return;
        }
        s.keys.clone()
    };
    if let Err(e) = save(dir, &keys) {
        state().dirty = true;
        tracing::warn!(error = %e, "static sampler pins: cache not saved");
    }
}

fn save(dir: &Path, keys: &Keys) -> io::Result<()> {
    larp_core::policy::ensure_outside_repo(dir).map_err(io::Error::other)?;
    std::fs::create_dir_all(dir)?;
    let _lock = cache_gc::try_lock_exclusive(dir, FILE).ok_or(io::ErrorKind::WouldBlock)?;
    let mut merged = load(dir)?;
    merged.extend(keys);
    let mut bytes = MAGIC.to_vec();
    for key in merged.iter().take(MAX_CATALOG_SAMPLERS) {
        for word in key {
            bytes.extend(word.to_le_bytes());
        }
    }
    bytes.extend(blake3::hash(&bytes).as_bytes());
    cache_gc::write_atomic(&dir.join(FILE), &bytes)
}

fn load(dir: &Path) -> io::Result<Keys> {
    let path = dir.join(FILE);
    if !cache_gc::is_safe_file(&path) {
        return Ok(Keys::new());
    }
    let mut bytes = Vec::new();
    const MAX: usize = MAGIC.len() + MAX_CATALOG_SAMPLERS * size_of::<Key>() + 32;
    std::fs::File::open(path)?
        .take(MAX as u64 + 1)
        .read_to_end(&mut bytes)?;
    if !(MAGIC.len() + 32..=MAX).contains(&bytes.len()) || !bytes.starts_with(MAGIC) {
        return Ok(Keys::new());
    }
    let (data, hash) = bytes.split_at(bytes.len() - 32);
    let (records, tail) = data[MAGIC.len()..].as_chunks::<{ size_of::<Key>() }>();
    if !tail.is_empty() || blake3::hash(data).as_bytes() != hash {
        return Ok(Keys::new());
    }
    let mut keys = Keys::new();
    for record in records {
        let (words, _) = record.as_chunks::<4>();
        let key = std::array::from_fn(|i| u32::from_le_bytes(words[i]));
        if let Some(key) = canonical_key(key) {
            keys.insert(key);
        }
    }
    Ok(keys)
}

/// Apply the same rules to live descriptors and untrusted disk records.
/// Keep sampler-list binding keys independent of catalog validation.
fn canonical_key(mut key: Key) -> Option<Key> {
    for index in [4, 8, 9] {
        let value = f32::from_bits(key[index]);
        if !value.is_finite() {
            return None;
        }
        if value == 0.0 {
            key[index] = 0;
        }
    }
    // Only accept the descriptor ranges emitted by StaticSampler.
    let [filter, u, v, w, bias, anisotropy, comparison, border, _, _] = key;
    // The low seven bits are min/mag/mip (bits 4/2/0) or anisotropic.
    if filter >> 7 > 3
        || (filter & 0x7f != 0x55 && filter & 0x6a != 0)
        || [u, v, w].iter().any(|a| !(1..=5).contains(a))
        || !(-16.0..=15.99).contains(&f32::from_bits(bias))
        || !(1..=16).contains(&anisotropy)
        || !(1..=8).contains(&comparison)
        || border > 2
    {
        return None;
    }
    Some(key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;

    const POINT: Key = [0, 1, 2, 3, 0, 1, 4, 0, 0, 15f32.to_bits()];

    #[test]
    fn defaults_and_overrides() {
        for value in [None, Some(""), Some("invalid")] {
            assert!(enabled(value, true, Some(0x10de)));
            assert!(!enabled(value, false, Some(0x10de)));
            assert!(!enabled(value, true, Some(0x1002)));
            assert!(!enabled(value, true, None));
        }
        for value in ["1", " On "] {
            assert!(enabled(Some(value), false, None));
        }
        for value in ["0", " OFF "] {
            assert!(!enabled(Some(value), true, Some(0x10de)));
        }
    }

    #[test]
    fn binding_is_not_part_of_the_ordered_key() {
        let mut s = descriptor(POINT);
        assert_eq!(sampler_key(&s), POINT);
        s.ShaderRegister = 7;
        s.RegisterSpace = 1;
        s.ShaderVisibility = D3D12_SHADER_VISIBILITY_PIXEL;
        let mut biased = POINT;
        biased[4] = (-0.5f32).to_bits();
        assert_eq!(sampler_key(&descriptor(biased)), biased);
        let keys = Keys::from([biased, sampler_key(&s), POINT]);
        assert_eq!(keys.into_iter().collect::<Vec<_>>(), [POINT, biased]);
    }

    #[test]
    fn signed_zeros_are_one_catalog_entry() {
        let mut zero = POINT;
        zero[9] = 0;
        let mut catalog = Catalog::default();
        for index in [4, 8, 9] {
            let mut key = zero;
            key[index] = (-0.0f32).to_bits();
            catalog.insert(sampler_key(&descriptor(key)));
        }
        assert_eq!(catalog.keys, Keys::from([zero]));
        catalog.dirty = false;
        catalog.insert(zero);
        assert!(!catalog.dirty);
    }

    #[test]
    fn reject_nonfinite_lods_before_insertion_but_accept_float32_max() {
        let mut catalog = Catalog::default();
        for index in [4, 8, 9] {
            for value in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
                let mut key = POINT;
                key[index] = value.to_bits();
                catalog.insert(sampler_key(&descriptor(key)));
            }
        }
        assert!(catalog.keys.is_empty());
        assert!(!catalog.dirty);
        let mut unbounded = POINT;
        unbounded[9] = D3D12_FLOAT32_MAX.to_bits();
        catalog.insert(sampler_key(&descriptor(unbounded)));
        assert_eq!(catalog.keys, Keys::from([unbounded]));
        assert!(catalog.dirty);
    }

    #[test]
    fn resident_budget_leaves_room_for_gameplay() {
        let mut catalog = Catalog::default();
        let key = |n: usize| {
            let mut key = POINT;
            key[9] = (n as f32).to_bits();
            key
        };
        for n in (0..=MAX_CATALOG_SAMPLERS).rev() {
            catalog.insert(key(n));
        }
        assert_eq!(catalog.keys.len(), 512);
        assert_eq!(catalog.keys.last(), Some(&key(511)));
        let resident: Vec<_> = resident_keys(&catalog.keys).collect();
        assert_eq!(resident.len(), 256);
        assert_eq!(resident.last(), Some(&key(255)));
        assert!(D3D12_MAX_LIVE_STATIC_SAMPLERS as usize - resident.len() > 1700);
    }

    #[test]
    fn cache_merges_round_trips_and_rejects_damage() {
        let dir = std::env::temp_dir().join(format!("larp-pin-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let mut cmp = POINT;
        cmp[0] = 0x95;
        save(&dir, &Keys::from([cmp])).unwrap();
        save(&dir, &Keys::from([POINT])).unwrap();
        let keys = Keys::from([POINT, cmp]);
        assert_eq!(load(&dir).unwrap(), keys);
        let path = dir.join(FILE);
        let mut bytes = std::fs::read(&path).unwrap();
        save(&dir, &keys).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        bytes[MAGIC.len()] ^= 1;
        std::fs::write(&path, &bytes).unwrap();
        assert!(load(&dir).unwrap().is_empty());
        std::fs::write(&path, &bytes[..9]).unwrap();
        assert!(load(&dir).unwrap().is_empty());
        let mut records = Keys::from([POINT]);
        for index in [4, 8, 9] {
            for value in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
                let mut invalid = POINT;
                invalid[index] = value.to_bits();
                records.insert(invalid);
            }
        }
        let mut negative_zero = POINT;
        negative_zero[4] = (-0.0f32).to_bits();
        records.insert(negative_zero);
        save(&dir, &records).unwrap();
        assert_eq!(load(&dir).unwrap(), Keys::from([POINT]));
        std::fs::write(dir.join(larp_core::policy::ROOT_MARKER), []).unwrap();
        assert!(save(&dir, &keys).is_err());
        assert_eq!(load(&dir).unwrap(), Keys::from([POINT]));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    #[ignore = "requires a D3D12 device with Shader Model 6.6"]
    fn creates_ordinary_and_comparison_pipelines() {
        let mut device: Option<ID3D12Device> = None;
        // SAFETY: local output pointer, default adapter.
        unsafe { D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut device) }.unwrap();
        let device = device.unwrap();
        let mut pins = Vec::new();
        for filter in [0, 0x95] {
            let mut k = POINT;
            k[0] = filter;
            let code = larp_shader::emit::sampler_pin::compute(filter == 0x95);
            pins.push(pin(&device, descriptor(k), &code).unwrap());
        }
    }
}
