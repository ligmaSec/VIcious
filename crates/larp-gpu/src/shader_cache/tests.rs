//! The cache's test on the host GPU. Kept out of `shader_cache.rs`, whose
//! text is part of the translator build ID (`build`): an edit here leaves
//! the translations kept on disk valid.

use super::*;

#[path = "../../../larp-shader/tests/page_boundaries/dispatch.rs"]
mod page_boundary;

#[test]
#[ignore = "requires D3D12 with shader model 6.6"]
fn page_boundary_shader_cache_replays_dispatch() {
    use larp_shader::emit::{self, host::Host};

    let host = Host::new().expect("D3D12 host");
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("larp-shader-boundary-{}-{unique}", std::process::id()));
    let cache = Cache::open(&dir).expect("create empty shader cache");
    let lookup = |cache: &Cache, container: &[u8], translate: fn(&[u8]) -> Result<HostShader, String>| {
        let build = build();
        cached(
            cache,
            "shader.dxil",
            build,
            emit::host_uses_wave32(),
            emit::differs_by_diagnostics(container),
            &emit::rules_for(container),
            container,
            translate,
        )
        .expect("load shader translation")
    };

    let before = counts();
    page_boundary::resident_boundary_load(&host, |container| {
        lookup(&cache, container, |bytes| emit::translate(bytes).map_err(|e| e.to_string()))
    });
    assert_eq!(counts(), (before.0, before.1 + 1), "cold dispatch must translate");

    let cache = Cache::open(&dir).expect("reopen populated shader cache");
    page_boundary::resident_boundary_load(&host, |container| {
        lookup(&cache, container, |_| panic!("disk cache did not serve the translation"))
    });
    assert_eq!(counts(), (before.0 + 1, before.1 + 1), "warm dispatch must load from disk");
    std::fs::remove_dir_all(dir).expect("remove test shader cache");
}

#[test]
fn host_min_wave_key_only_changes_below_32() {
    let key = |min_wave: u32| {
        let mut h = blake3::Hasher::new();
        h.update(b"base");
        hash_host_min_wave(&mut h, min_wave);
        *h.finalize().as_bytes()
    };
    let mut plain = blake3::Hasher::new();
    plain.update(b"base");
    let plain = *plain.finalize().as_bytes();

    assert_eq!(key(32), plain);
    assert_eq!(key(64), plain);
    assert_ne!(key(16), plain);
    assert_ne!(key(8), plain);
    assert_ne!(key(8), key(16));
}
