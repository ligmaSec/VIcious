//! Compiles D3D12 Memory Allocator and the layer's two C functions over it (`d3d12ma/`), for
//! `src/texheap.rs` (and its tests' helpers, `d3d12ma/test_shim.cpp`). Only a Windows target has D3D12.
//!
//! Also compiles the HDR present pass (`src/hdr/composite.hlsl`, for `src/hdr.rs`) with dxc into
//! `OUT_DIR`: the one `DXC` names, else the first that can compile it of the newest of the Windows
//! Kits (on a Windows host) and `dxc` on the path. Without a compiler that can compile it (none,
//! or one too old for HLSL 2021) the files are written empty and the layer presents in
//! SDR (said at build and at run time): the build needed no dxc before the pass was there, and a
//! dxc that happens to be on the path must not break it. A compiler named in `DXC`, or one that
//! compiles the probe, fails the build on the pass's own errors.
//!
//! And `LARP_SHADER_CACHE_SOURCE`: the digest of `src/shader_cache.rs`'s code without
//! comments, doc comments and tests (`../larp-shader/src_hash.rs`), part of the shader cache's
//! key (the entries' encoding).

#[path = "../larp-shader/src_hash.rs"]
mod src_hash;

use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=d3d12ma");
    println!("cargo:rerun-if-changed=src/shader_cache.rs");
    println!("cargo:rerun-if-changed=../larp-shader/src_hash.rs");
    let root = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let digest = src_hash::digest(&root, &[PathBuf::from("src/shader_cache.rs")]).expect("src/shader_cache.rs read");
    println!("cargo:rustc-env=LARP_SHADER_CACHE_SOURCE={digest}");
    hdr();
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    cc::Build::new()
        .cpp(true)
        .std("c++17")
        .include("d3d12ma")
        .file("d3d12ma/D3D12MemAlloc.cpp")
        .file("d3d12ma/shim.cpp")
        // The tests' helpers: an object of the library nothing else calls, so not linked elsewhere.
        .file("d3d12ma/test_shim.cpp")
        .warnings(false)
        .compile("larp_d3d12ma");
}

/// The compilers to try, in order, and whether `DXC` named the one there
/// is then: else on a Windows host the newest of the Windows Kits, and
/// `dxc` on the path.
// (Only a Windows host puts the Kits' one before the path's.)
#[allow(clippy::vec_init_then_push)]
fn compilers() -> (Vec<PathBuf>, bool) {
    if let Some(named) = std::env::var_os("DXC").filter(|d| !d.is_empty()) {
        return (vec![named.into()], true);
    }
    #[allow(unused_mut)]
    let mut found: Vec<PathBuf> = Vec::new();
    #[cfg(windows)]
    {
        let kits = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
        let mut kit: Vec<PathBuf> = std::fs::read_dir(kits)
            .into_iter()
            .flatten()
            .flatten()
            .map(|version| version.path().join("x64").join("dxc.exe"))
            .filter(|exe| exe.is_file())
            .collect();
        kit.sort();
        found.extend(kit.pop());
    }
    found.push("dxc".into());
    (found, false)
}

/// The flags of every compile here (`apps/larp/build.rs` uses the same).
const FLAGS: [&str; 5] = ["-nologo", "-HV", "2021", "-O3", "-Qstrip_reflect"];

/// What the pass asks of a compiler beyond starting: HLSL 2021's templates.
const PROBE: &str = "template <typename T> T twice(T v) { return v + v; }\n\
                     float4 main() : SV_Target { return twice(float4(0.25f, 0.25f, 0.25f, 0.5f)); }\n";

/// Why `dxc` cannot compile the pass, if it cannot: it does not start, or
/// it does not compile the probe into something.
fn unfit(dxc: &Path, out: &Path) -> Option<String> {
    let probe = out.join("hdr_probe.hlsl");
    std::fs::write(&probe, PROBE).unwrap_or_else(|e| panic!("{}: {e}", probe.display()));
    // Not one an earlier compiler made.
    let made = out.join("hdr_probe.dxil");
    let _ = std::fs::remove_file(&made);
    let run = Command::new(dxc)
        .args(FLAGS)
        .args(["-T", "ps_6_0", "-E", "main"])
        .arg(&probe)
        .arg("-Fo")
        .arg(&made)
        .output();
    match run {
        Ok(run) if run.status.success() => std::fs::metadata(&made)
            .map_or(true, |m| m.len() == 0)
            .then(|| format!("dxc ({}) wrote nothing for a shader it said it compiled", dxc.display())),
        Ok(run) => Some(format!(
            "dxc ({}) does not compile HLSL 2021 ({}): {}",
            dxc.display(),
            run.status,
            String::from_utf8_lossy(&run.stderr).lines().next().unwrap_or("no message")
        )),
        Err(e) => Some(format!("dxc ({}) did not start: {e}", dxc.display())),
    }
}

/// `hdr_vs.dxil`, `hdr_ps.dxil`, and retained overlay shaders (`ui_*.dxil`) in `OUT_DIR`.
fn hdr() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src/hdr");
    println!("cargo:rerun-if-changed=src/overlay/ui.hlsl");
    println!("cargo:rerun-if-env-changed=DXC");
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
    let (tried, named) = compilers();
    let shaders = [
        ("src/hdr/composite.hlsl", "hdr_vs.dxil", "vs_6_0", "corner"),
        ("src/hdr/composite.hlsl", "hdr_ps.dxil", "ps_6_0", "composite"),
        ("src/overlay/ui.hlsl", "ui_vs.dxil", "vs_6_0", "ui_vs"),
        ("src/overlay/ui.hlsl", "ui_ps.dxil", "ps_6_0", "ui_ps"),
        ("src/overlay/ui.hlsl", "ui_corner_vs.dxil", "vs_6_0", "corner_vs"),
        ("src/overlay/ui.hlsl", "ui_over_ps.dxil", "ps_6_0", "over_ps"),
    ];
    // The first that can compile the pass; why each before it cannot.
    let mut unfits = Vec::new();
    let fit = tried.into_iter().find(|dxc| unfit(dxc, &out).map(|why| unfits.push(why)).is_none());
    let Some(dxc) = fit else {
        let why = unfits.join("; ");
        if named {
            // The compiler was chosen for this build: its fault is the build's.
            panic!("{why}");
        }
        for (_, name, _, _) in shaders {
            let to = out.join(name);
            std::fs::write(&to, []).unwrap_or_else(|e| panic!("{}: {e}", to.display()));
        }
        // A compiler put on the path later is found by the next build.
        println!("cargo:rerun-if-env-changed=PATH");
        println!(
            "cargo:warning=HDR present pass not compiled ({why}); the layer will present in SDR only. Name a dxc that compiles HLSL 2021 in DXC."
        );
        return;
    };
    for (src_rel, name, profile, entry) in shaders {
        let source = Path::new(src_rel);
        let run = Command::new(&dxc)
            .args(FLAGS)
            .args(["-T", profile, "-E", entry])
            .arg(source)
            .arg("-Fo")
            .arg(out.join(name))
            .output()
            .unwrap_or_else(|e| panic!("dxc ({}) did not start: {e}", dxc.display()));
        if !run.status.success() {
            // A source that a fit compiler refuses is a fault of ours, not of the host.
            panic!("{} ({entry}):\n{}", source.display(), String::from_utf8_lossy(&run.stderr));
        }
    }
}
