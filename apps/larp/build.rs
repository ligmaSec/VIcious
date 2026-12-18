//! Exports the two data symbols the D3D12 loader reads to pick the Agility
//! SDK's runtime (`src/agility.rs`), embeds the application icon (`icon.ico`),
//! keeps the build's stamp in the file, and compiles the replacement shaders.
//!
//! The replacement shaders (`shaders/replace/`, its `README.md`) are loaded
//! by the layer from `target/shader-replace/`, compiled. They are compiled
//! here so that no build of the program leaves them out or behind their
//! sources: each `<16 hex>.<stage>.hlsl` into `<16 hex>.<stage>.dxil` (portable
//! 1M view heap) and `<16 hex>.<stage>.2m.dxil` (uncapped 2M view heap, AMD
//! Radeon) when missing or older than the source or than any include (`*.hlsli`,
//! `*.h` under `shaders/`); and a `.views` or `.interface` file beside a
//! source is copied beside the output. Graphics sources opting into
//! LARP_PACKED_HALVES also produce `.packed.dxil` and `.packed.2m.dxil` beside it.
//! A file that fails, or is misnamed,
//! fails the build.
//!
//! The compiler is dxc: the one `DXC` names, else on a Windows host the
//! newest of the Windows Kits, else `dxc` on the path. Flags: `-O3` (dxc's
//! default, stated); validation on, which also writes the container's hash
//! (native D3D12 refuses a container without one outside developer mode);
//! `-Qstrip_reflect` drops the reflection part, which no runtime reads.
//!
//! The script runs again when anything under `shaders/` changes, and when
//! the output folder does: a compiled file taken out of it (to see a fault
//! go with a replacement) is put back by the next build. A build that
//! wrote into that folder is therefore followed by one more run of the
//! script, which writes nothing.
//!
//! It also records what the program is built from (`src/stamp.rs`), in
//! `LARP_BUILD_STAMP`: the commit checked out, followed by `-dirty` when
//! the source differs from that commit, or `unknown` outside a git
//! checkout. `LARP_BUILD` is the same with the commit cut short. Source here is what [`SOURCE`] names, so an edited README
//! does not make a build dirty; `launch-linux.sh` applies the same rule
//! to the checkout when it compares the two. For the stamp to follow the
//! source, the script also runs again when any of that source changes and
//! when the checkout moves to another commit.

#![cfg_attr(test, allow(dead_code))]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-arg-bins=/EXPORT:D3D12SDKVersion,DATA");
        println!("cargo:rustc-link-arg-bins=/EXPORT:D3D12SDKPath,DATA");
        // Nothing in the program reads the stamp `launch-linux.sh` looks
        // for (`src/stamp.rs`), and the linker drops what nothing reads.
        println!("cargo:rustc-link-arg-bins=/INCLUDE:LARP_BUILD_STAMP");
        icon();
    }
    stamp();
    replacements();
}

/// What the program is built from, relative to the repository's root.
/// `launch-linux.sh` (`SOURCE_PATHS`) has the same list.
const SOURCE: [&str; 7] = ["apps", "crates", "shaders", "Cargo.toml", "Cargo.lock", "rust-toolchain.toml", ".cargo"];

fn git(repo: &Path, args: &[&str]) -> Option<String> {
    let run = Command::new("git").arg("-C").arg(repo).args(args).output().ok()?;
    run.status.success().then(|| String::from_utf8_lossy(&run.stdout).trim_end().to_string())
}

/// The commit and state of the checkout this is built in; `None` when the
/// source is not a git checkout of its own (an unpacked archive, also one
/// unpacked inside some other repository), or git is not installed.
fn checkout(repo: &Path) -> Option<String> {
    let top = PathBuf::from(git(repo, &["rev-parse", "--show-toplevel"])?);
    if top.canonicalize().ok()? != repo.canonicalize().ok()? {
        return None;
    }
    let commit = git(repo, &["rev-parse", "--verify", "HEAD"])?;
    if commit.len() != 40 || !commit.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    // Without the optional locks, so that asking never rewrites the index.
    let mut status = vec!["--no-optional-locks", "status", "--porcelain", "--untracked-files=normal", "--"];
    status.extend(SOURCE);
    let dirty = !git(repo, &status)?.is_empty();
    // HEAD names the branch, and its log grows with every commit made or
    // checked out. Where no log is kept, the index stands in: a commit
    // or a checkout rewrites it.
    let git_path = |file: &str| {
        git(repo, &["rev-parse", "--path-format=absolute", "--git-path", file]).filter(|path| Path::new(path).exists())
    };
    for path in [git_path("HEAD"), git_path("logs/HEAD").or_else(|| git_path("index"))].into_iter().flatten() {
        println!("cargo:rerun-if-changed={path}");
    }
    Some(if dirty { format!("{commit}-dirty") } else { commit })
}

/// The folder of this package, read when the script runs. `env!` would keep the folder the script
/// was compiled in, and cargo does not compile it again when the checkout is moved or renamed.
fn manifest_dir() -> PathBuf {
    PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"))
}

fn stamp() {
    let repo = manifest_dir().join("..").join("..");
    for path in SOURCE {
        println!("cargo:rerun-if-changed={}", repo.join(path).display());
    }
    let stamp = checkout(&repo).unwrap_or_else(|| "unknown".to_string());
    // The same with the commit cut to the seven digits git shows.
    let short = match stamp.split_at_checked(40) {
        Some((commit, state)) => format!("{}{state}", &commit[..7]),
        None => stamp.clone(),
    };
    println!("cargo:rustc-env=LARP_BUILD={short}");
    println!("cargo:rustc-env=LARP_BUILD_STAMP={stamp}");
}

/// A replacement's stage names and dxc's target profiles.
const STAGES: [(&str, &str); 4] = [("compute", "cs_6_6"), ("pixel", "ps_6_6"), ("vertex", "vs_6_6"), ("mesh", "ms_6_6")];

/// The target profile of a file named `<16 hex>.<stage>` (without its
/// extension); `None` for any other name.
fn profile(name: &str) -> Option<&'static str> {
    let (hash, stage) = name.split_once('.')?;
    if hash.len() != 16 || !hash.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
        return None;
    }
    STAGES.iter().find(|(s, _)| *s == stage).map(|(_, p)| *p)
}

fn modified(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// The newest include under `dir`, by modification time.
fn newest_include(dir: &Path, newest: &mut Option<SystemTime>, hlsl: bool) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            newest_include(&path, newest, hlsl);
        } else if matches!(path.extension().and_then(|e| e.to_str()), Some("hlsli" | "h"))
            || (hlsl && path.extension().and_then(|e| e.to_str()) == Some("hlsl"))
        {
            *newest = (*newest).max(modified(&path));
        }
    }
}

fn dxc() -> PathBuf {
    if let Some(named) = std::env::var_os("DXC").filter(|d| !d.is_empty()) {
        return named.into();
    }
    #[cfg(windows)]
    {
        let kits = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
        let mut found: Vec<PathBuf> = std::fs::read_dir(kits)
            .into_iter()
            .flatten()
            .flatten()
            .map(|version| version.path().join("x64").join("dxc.exe"))
            .filter(|exe| exe.is_file())
            .collect();
        found.sort();
        if let Some(newest) = found.pop() {
            return newest;
        }
    }
    "dxc".into()
}

fn dxc_command(dxc: &Path, from: &Path, to: &Path, profile: &str, packed: bool, sun_ss: bool, heap_2m: bool) -> Command {
    let mut command = Command::new(dxc);
    // RenoDX declares half/uint16 helpers for SM 6.2+ (float32 path only),
    // and f8425d3c03df62a0 uses native fp16 math.
    if matches!(
        from.file_name().and_then(|s| s.to_str()),
        Some("7c649c422f6208e4.pixel.hlsl" | "7c649c422f6208e4.pixel.packed.hlsl" | "f8425d3c03df62a0.compute.hlsl")
    ) {
        command.arg("-enable-16bit-types");
    }
    if packed {
        command.args(["-D", "LARP_PACKED_HALVES=1"]);
    }
    if sun_ss {
        command.args(["-D", "LARP_SUN_SUPERSAMPLE=1"]);
    }
    if heap_2m {
        command.args([
            "-D",
            "LARP_HEAP_LIMIT=2097151u",
            "-D",
            "LARP_TITLE_LIMIT=1703934u",
            "-D",
            "LARP_HEAP_VIEW_SLOT=1703935u",
        ]);
    }
    command
        .args(["-nologo", "-T", profile, "-E", "main", "-HV", "2021", "-O3", "-Qstrip_reflect"])
        .arg(from)
        .arg("-Fo")
        .arg(to);
    command
}

/// One file compiled; written beside the output and renamed, so a reader
/// never sees half a file, and on failure the old output stays.
fn compile(dxc: &Path, from: &Path, to: &Path, profile: &str, packed: bool, sun_ss: bool, heap_2m: bool) -> Result<(), String> {
    let part = to.with_extension("dxil.part");
    let run = dxc_command(dxc, from, &part, profile, packed, sun_ss, heap_2m)
        .output()
        .map_err(|e| format!("dxc ({}) did not start: {e}; name the compiler in DXC", dxc.display()))?;
    if !run.status.success() {
        let _ = std::fs::remove_file(&part);
        return Err(format!("{}:\n{}", from.display(), String::from_utf8_lossy(&run.stderr)));
    }
    std::fs::rename(&part, to).map_err(|e| format!("{}: {e}", to.display()))
}

/// Compiles `from` into a temporary file purely to derive its primary-contract
/// digest, without touching `target/shader-replace/<name>.dxil`. When
/// `allow_missing_dxc` is true (precompiled no-DXC builds), a missing `dxc`
/// binary returns `Ok(None)` instead of failing the build.
fn compile_for_digest(
    dxc: &Path,
    from: &Path,
    tmp: &Path,
    profile: &str,
    allow_missing_dxc: bool,
) -> Result<Option<Vec<u8>>, String> {
    let run = match dxc_command(dxc, from, tmp, profile, false, false, false).output() {
        Ok(run) => run,
        Err(e) if allow_missing_dxc && e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("dxc ({}) did not start: {e}; name the compiler in DXC", dxc.display())),
    };
    if !run.status.success() {
        let _ = std::fs::remove_file(tmp);
        return Err(format!("{}:\n{}", from.display(), String::from_utf8_lossy(&run.stderr)));
    }
    let bytes = std::fs::read(tmp).map_err(|e| format!("{}: {e}", tmp.display()));
    let _ = std::fs::remove_file(tmp);
    bytes.map(Some)
}

/// RR-bypass shaders whose output encoding depends on the repository's matching
/// compiled primary replacement; each gets a `<name>.primary.sha256` sidecar
/// beside its bypass `.dxil` recording the SHA-256 of the primary DXBC
/// container with its 16-byte DXBC digest field (`bytes[4..20]`) zeroed.
const RR_PRIMARY_DIGEST_NAMES: [&str; 2] = ["b1eb5db361c10621.compute", "c07823591d4c66c0.compute"];

/// Standard FIPS 180-4 SHA-256 over a sequence of byte slices.
fn sha256(chunks: &[&[u8]]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut state: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];
    let compress = |st: &mut [u32; 8], block: &[u8; 64]| {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([block[i * 4], block[i * 4 + 1], block[i * 4 + 2], block[i * 4 + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *st;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = h.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (dst, add) in st.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *dst = dst.wrapping_add(add);
        }
    };
    let mut buf = [0u8; 64];
    let mut len = 0usize;
    let mut total_bytes = 0u64;
    for chunk in chunks {
        total_bytes = total_bytes.checked_add(chunk.len() as u64).expect("sha256 length overflow");
        let mut rest = *chunk;
        while !rest.is_empty() {
            let take = rest.len().min(64 - len);
            buf[len..len + take].copy_from_slice(&rest[..take]);
            len += take;
            rest = &rest[take..];
            if len == 64 {
                compress(&mut state, &buf);
                len = 0;
            }
        }
    }
    buf[len] = 0x80;
    len += 1;
    if len > 56 {
        buf[len..64].fill(0);
        compress(&mut state, &buf);
        len = 0;
    }
    buf[len..56].fill(0);
    buf[56..64].copy_from_slice(&total_bytes.checked_mul(8).expect("sha256 bit length overflow").to_be_bytes());
    compress(&mut state, &buf);
    let mut out = [0u8; 32];
    for (i, word) in state.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

/// Validates DXBC container framing, exact container size, absence of an
/// embedded root signature (`RTS0`), and presence of a well-formed Compute
/// (`ShaderKind::Compute == 5`) DXIL program before emitting a primary digest
/// sidecar.
fn validate_compute_dxbc(bytes: &[u8]) -> Result<(), String> {
    const HEADER_SIZE: usize = 32;
    const MAX_PARTS: usize = 64;
    const SHADER_KIND_COMPUTE: u16 = 5;

    let u32_at = |buf: &[u8], off: usize| -> Result<u32, String> {
        let slice = buf.get(off..off + 4).ok_or_else(|| "truncated DXBC container".to_owned())?;
        Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
    };

    if bytes.len() < HEADER_SIZE || &bytes[..4] != b"DXBC" {
        return Err("missing DXBC header".to_owned());
    }
    let total = u32_at(bytes, 24)? as usize;
    if total != bytes.len() {
        return Err(format!("DXBC declared size {total} disagrees with file size {}", bytes.len()));
    }
    let count = u32_at(bytes, 28)? as usize;
    if count > MAX_PARTS {
        return Err(format!("implausible DXBC part count {count}"));
    }
    let table_end = count
        .checked_mul(4)
        .and_then(|n| HEADER_SIZE.checked_add(n))
        .filter(|&end| end <= bytes.len())
        .ok_or_else(|| "truncated DXBC part offset table".to_owned())?;

    let mut has_compute_dxil = false;
    for i in 0..count {
        let off = u32_at(bytes, HEADER_SIZE + i * 4)? as usize;
        if off < table_end {
            return Err("DXBC part offset overlaps header".to_owned());
        }
        let body_start = off
            .checked_add(8)
            .filter(|&end| end <= bytes.len())
            .ok_or_else(|| "truncated DXBC part header".to_owned())?;
        let fourcc = &bytes[off..off + 4];
        let part_size = u32_at(bytes, off + 4)? as usize;
        let body_end = body_start
            .checked_add(part_size)
            .filter(|&end| end <= bytes.len())
            .ok_or_else(|| "truncated DXBC part body".to_owned())?;
        if fourcc == b"RTS0" {
            return Err("contains an embedded root signature (RTS0)".to_owned());
        }
        if fourcc == b"DXIL" {
            let part = &bytes[body_start..body_end];
            if part.len() < 24 {
                return Err("truncated DXIL part".to_owned());
            }
            let version = u32_at(part, 0)?;
            let kind = (version >> 16) as u16;
            if kind != SHADER_KIND_COMPUTE {
                return Err(format!("DXIL program kind {kind} is not Compute"));
            }
            let prog_bytes = (u32_at(part, 4)? as usize)
                .checked_mul(4)
                .filter(|&s| s >= 24 && s <= part.len())
                .ok_or_else(|| "DXIL program size disagrees with part size".to_owned())?;
            if &part[8..12] != b"DXIL" {
                return Err("missing DXIL program magic".to_owned());
            }
            let bc_off = 8usize
                .checked_add(u32_at(part, 16)? as usize)
                .filter(|&off| off >= 24)
                .ok_or_else(|| "DXIL bitcode offset overlaps header or overflows".to_owned())?;
            let bc_len = u32_at(part, 20)? as usize;
            let bc_end = bc_off
                .checked_add(bc_len)
                .filter(|&end| bc_len >= 4 && end <= prog_bytes)
                .ok_or_else(|| "DXIL bitcode range out of bounds".to_owned())?;
            if &part[bc_off..bc_off + 4] != b"BC\xc0\xde" || bc_end > part.len() {
                return Err("missing LLVM bitcode magic in DXIL part".to_owned());
            }
            has_compute_dxil = true;
        }
    }
    if !has_compute_dxil {
        return Err("DXBC container has no Compute DXIL part".to_owned());
    }
    Ok(())
}

fn primary_container_sha256_hex(bytes: &[u8]) -> Result<String, String> {
    validate_compute_dxbc(bytes)?;
    let digest = sha256(&[&bytes[..4], &[0u8; 16], &bytes[20..]]);
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    Ok(hex)
}

struct RrBypassContext<'a> {
    primary_sources: &'a Path,
    primary_out: &'a Path,
    compiled_primaries: &'a [String],
    allow_missing_dxc: bool,
}

fn write_digest_if_changed(
    out: &Path,
    manifest: &Path,
    name: &str,
    digest_path: &Path,
    bytes: &[u8],
) -> Result<(), String> {
    let hex = primary_container_sha256_hex(bytes)?;
    let expected = format!("{hex}\n");
    if std::fs::read_to_string(digest_path).ok().as_deref() != Some(expected.as_str()) {
        invalidate_manifest(manifest)?;
        let part = out.join(format!("{name}.primary.sha256.part"));
        if let Err(e) = std::fs::write(&part, &expected).and_then(|()| std::fs::rename(&part, digest_path)) {
            let _ = std::fs::remove_file(&part);
            return Err(format!("{}: {e}", digest_path.display()));
        }
    }
    Ok(())
}

fn invalidate_manifest(manifest: &Path) -> Result<(), String> {
    match std::fs::remove_file(manifest) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("{}: {e}", manifest.display())),
    }
}

fn compile_dir(
    sources: &Path,
    out: &Path,
    include: Option<SystemTime>,
    compiler: &mut Option<PathBuf>,
    failed: &mut Vec<String>,
    rr_ctx: Option<&RrBypassContext<'_>>,
    compiled_primaries: &mut Vec<String>,
) {
    let compute_only = rr_ctx.is_some();
    let manifest = rr_ctx.map_or_else(|| out.join(".sources.sha256"), |ctx| ctx.primary_out.join(".sources.sha256"));
    let Ok(entries) = std::fs::read_dir(sources) else {
        return;
    };
    let mut files: Vec<PathBuf> = entries.flatten().map(|e| e.path()).filter(|p| p.is_file()).collect();
    files.sort();
    std::fs::create_dir_all(out).unwrap_or_else(|e| panic!("{}: {e}", out.display()));
    let mut expected_rr: Vec<String> = Vec::new();
    let mut expected_outputs = Vec::new();
    let mut digest_names: Vec<String> = Vec::new();
    struct Job {
        src: PathBuf,
        to: PathBuf,
        profile: &'static str,
        packed: bool,
        sun_ss: bool,
        heap_2m: bool,
        rr_primary_name: Option<String>,
    }
    let mut jobs: Vec<Job> = Vec::new();
    for path in &files {
        let (Some(name), Some(kind)) =
            (path.file_stem().and_then(|s| s.to_str()), path.extension().and_then(|e| e.to_str()))
        else {
            continue;
        };
        if compute_only {
            if kind != "hlsl" {
                continue;
            }
        } else if !matches!(kind, "hlsl" | "views" | "interface") {
            continue;
        }
        if kind == "hlsl" && let Some(base) = name.strip_suffix(".packed") {
            // Compiled once, from the primary's entry below.
            if compute_only || !matches!(profile(base), Some("ps_6_6" | "vs_6_6" | "ms_6_6"))
                || !sources.join(format!("{base}.hlsl")).is_file()
            {
                failed.push(format!("{}: packed variant requires a graphics .hlsl sibling", path.display()));
            }
            continue;
        }
        let Some(profile) = profile(name) else {
            failed.push(format!("{}: not named <16 hex digits>.<compute|pixel|vertex|mesh>.{kind}", path.display()));
            continue;
        };
        if compute_only && profile != "cs_6_6" {
            failed.push(format!("{}: rr_bypass shaders must be compute (<16 hex digits>.compute.hlsl)", path.display()));
            continue;
        }
        if compute_only {
            expected_rr.push(format!("{name}.dxil"));
            if RR_PRIMARY_DIGEST_NAMES.contains(&name) {
                expected_rr.push(format!("{name}.primary.sha256"));
                digest_names.push(name.to_owned());
            }
        }
        if kind != "hlsl" {
            let to = out.join(format!("{name}.{kind}"));
            expected_outputs.push(to.clone());
            match std::fs::read(path) {
                Ok(src_bytes) => {
                    if std::fs::read(&to).ok().as_deref() != Some(src_bytes.as_slice()) {
                        if let Err(e) = invalidate_manifest(&manifest) {
                            failed.push(e);
                        } else if let Err(e) = std::fs::write(&to, &src_bytes) {
                            failed.push(format!("{}: {e}", to.display()));
                        }
                    }
                }
                Err(e) => failed.push(format!("{}: {e}", path.display())),
            }
            continue;
        }
        let packed_source = if profile == "cs_6_6" {
            None
        } else {
            let sibling = path.with_extension("packed.hlsl");
            if sibling.is_file() {
                Some(sibling)
            } else {
                match std::fs::read_to_string(path) {
                    Ok(text) => text.contains("LARP_PACKED_HALVES").then(|| path.clone()),
                    Err(e) => {
                        failed.push(format!("{}: {e}", path.display()));
                        continue;
                    }
                }
            }
        };
        let sun_ss_source = if !compute_only && profile == "cs_6_6" {
            match std::fs::read_to_string(path) {
                Ok(text) => text.contains("LARP_SUN_SUPERSAMPLE").then(|| path.clone()),
                Err(e) => {
                    failed.push(format!("{}: {e}", path.display()));
                    continue;
                }
            }
        } else {
            None
        };
        // Primary shaders produce both 1M portable (`.dxil`) and 2M uncapped
        // (`.2m.dxil`, AMD Radeon) variants; `rr_bypass` is NVIDIA 1M-only.
        let heap_variants: &[bool] = if compute_only { &[false] } else { &[false, true] };
        for (src, packed, sun_ss) in [
            (Some(path), false, false),
            (packed_source.as_ref(), true, false),
            (sun_ss_source.as_ref(), false, true),
        ] {
            let Some(src) = src else { continue };
            for &heap_2m in heap_variants {
                let suffix = match (packed, sun_ss, heap_2m) {
                    (false, false, false) => "dxil",
                    (false, false, true) => "2m.dxil",
                    (true, false, false) => "packed.dxil",
                    (true, false, true) => "packed.2m.dxil",
                    (false, true, false) => "ss4x.dxil",
                    (false, true, true) => "ss4x.2m.dxil",
                    (true, true, _) => unreachable!(),
                };
                let to = out.join(format!("{name}.{suffix}"));
                if !compute_only {
                    expected_outputs.push(to.clone());
                }
                // Removing an explicit sibling can switch back to an older
                // #ifdef source. Directory entries change even if that file didn't.
                let newest = if packed { include.max(modified(sources)) } else { include };
                if modified(&to).is_some_and(|made| Some(made) >= modified(src) && Some(made) >= newest) {
                    continue;
                }
                let rr_primary_name = (!compute_only && !packed && !sun_ss && !heap_2m && RR_PRIMARY_DIGEST_NAMES.contains(&name))
                    .then(|| name.to_owned());
                jobs.push(Job { src: src.clone(), to, profile, packed, sun_ss, heap_2m, rr_primary_name });
            }
        }
    }
    if !jobs.is_empty() {
        if let Err(e) = invalidate_manifest(&manifest) {
            failed.push(e);
            return;
        }
        let dxc_path = compiler.get_or_insert_with(dxc).clone();
        let workers = std::thread::available_parallelism()
            .map_or(4, |n| n.get())
            .clamp(1, 16)
            .min(jobs.len());
        let next = std::sync::atomic::AtomicUsize::new(0);
        let mut results: Vec<(usize, Result<Option<String>, String>)> = std::thread::scope(|s| {
            let mut handles = Vec::with_capacity(workers);
            for _ in 0..workers {
                handles.push(s.spawn(|| {
                    let mut local = Vec::new();
                    loop {
                        let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Some(job) = jobs.get(i) else { break };
                        let res = compile(&dxc_path, &job.src, &job.to, job.profile, job.packed, job.sun_ss, job.heap_2m)
                            .map(|()| job.rr_primary_name.clone());
                        local.push((i, res));
                    }
                    local
                }));
            }
            let mut all = Vec::with_capacity(jobs.len());
            for h in handles {
                all.extend(h.join().expect("shader compile worker panicked"));
            }
            all
        });
        results.sort_unstable_by_key(|(i, _)| *i);
        for (_, res) in results {
            match res {
                Ok(Some(name)) => compiled_primaries.push(name),
                Ok(None) => {}
                Err(e) => failed.push(e),
            }
        }
    }
    if let Some(ctx) = rr_ctx {
        for name in &digest_names {
            let digest_path = out.join(format!("{name}.primary.sha256"));
            if ctx.compiled_primaries.iter().any(|c| c == name) {
                // This build just compiled the repository's own primary HLSL:
                // validate and record its digest as the expected association.
                let primary = ctx.primary_out.join(format!("{name}.dxil"));
                let bytes = match std::fs::read(&primary) {
                    Ok(b) => b,
                    Err(e) => {
                        failed.push(format!("{}: missing compiled primary replacement ({e})", primary.display()));
                        continue;
                    }
                };
                if let Err(e) = write_digest_if_changed(out, &manifest, name, &digest_path, &bytes) {
                    failed.push(format!("{}: {e}", primary.display()));
                }
            } else if !digest_path.is_file() {
                // Never hash an unverified existing primary DXIL from disk.
                // When DXC is available (e.g. upgrading an existing build tree
                // or recovering a deleted sidecar), compile the repository's
                // primary HLSL to a temporary file to derive the authentic
                // digest; when DXC is absent (precompiled build without a
                // sidecar), leave the sidecar absent so runtime disables only
                // the unverified Poisson bypass.
                let primary_src = ctx.primary_sources.join(format!("{name}.hlsl"));
                if !primary_src.is_file() {
                    failed.push(format!("{}: missing primary HLSL source for rr_bypass digest", primary_src.display()));
                    continue;
                }
                let tmp = out.join(format!("{name}.primary.dxil.tmp"));
                match compile_for_digest(
                    compiler.get_or_insert_with(dxc),
                    &primary_src,
                    &tmp,
                    "cs_6_6",
                    ctx.allow_missing_dxc,
                ) {
                    Ok(Some(bytes)) => {
                        if let Err(e) = write_digest_if_changed(out, &manifest, name, &digest_path, &bytes) {
                            failed.push(format!("{}: {e}", primary_src.display()));
                        }
                    }
                    Ok(None) => {}
                    Err(e) => failed.push(e),
                }
            }
            // Otherwise: the primary was not compiled in this run and a sidecar
            // already exists. Preserve the existing association verbatim so a
            // substituted custom primary DXIL can never overwrite it.
            if digest_path.is_file() {
                println!("cargo:rerun-if-changed={}", digest_path.display());
            }
        }
        let out_not_symlink = out.symlink_metadata().is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink());
        let parent_not_symlink = ctx.primary_out.symlink_metadata().is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink());
        if out_not_symlink && parent_not_symlink {
            for entry in std::fs::read_dir(out).into_iter().flatten().flatten() {
                let path = entry.path();
                if !path.is_file() {
                    continue;
                }
                let name = path.file_name().and_then(|n| n.to_str());
                let is_managed = name.is_some_and(|n| {
                    n.strip_suffix(".dxil")
                        .or_else(|| n.strip_suffix(".primary.sha256"))
                        .and_then(profile)
                        .is_some()
                });
                let keep = name.is_some_and(|n| expected_rr.iter().any(|e| e == n));
                if is_managed && !keep {
                    if let Err(e) = invalidate_manifest(&manifest) {
                        failed.push(e);
                    } else if let Err(e) = std::fs::remove_file(&path) {
                        failed.push(format!("{}: {e}", path.display()));
                    }
                }
            }
        }
    } else if failed.is_empty() && out.symlink_metadata().is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink()) {
        // A removed source, sidecar, or opt-in must not leave a selectable output behind.
        for entry in std::fs::read_dir(out).into_iter().flatten().flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let is_managed = path
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| {
                    n.strip_suffix(".packed.2m.dxil")
                        .or_else(|| n.strip_suffix(".packed.dxil"))
                        .or_else(|| n.strip_suffix(".ss4x.2m.dxil"))
                        .or_else(|| n.strip_suffix(".ss4x.dxil"))
                        .or_else(|| n.strip_suffix(".2m.dxil"))
                        .or_else(|| n.strip_suffix(".dxil"))
                        .or_else(|| n.strip_suffix(".views"))
                        .or_else(|| n.strip_suffix(".interface"))
                })
                .and_then(profile)
                .is_some();
            if is_managed && !expected_outputs.contains(&path) {
                if let Err(e) = invalidate_manifest(&manifest) {
                    failed.push(e);
                } else if let Err(e) = std::fs::remove_file(&path) {
                    failed.push(format!("{}: {e}", path.display()));
                }
            }
        }
    }
}

fn replacements() {
    let repo = manifest_dir().join("..").join("..");
    let shaders = repo.join("shaders");
    let sources = shaders.join("replace");
    let out = repo.join("target").join("shader-replace");
    println!("cargo:rerun-if-changed={}", shaders.display());
    println!("cargo:rerun-if-changed={}", out.display());
    println!("cargo:rerun-if-env-changed=DXC");
    if !sources.is_dir() {
        return;
    }
    let mut include = None;
    newest_include(&shaders, &mut include, false);
    // The final composite includes the vendored RenoDX shaders here.
    let renodx = repo.join("crates/larp-gpu/src/hdr/renodx");
    println!("cargo:rerun-if-changed={}", renodx.display());
    newest_include(&renodx, &mut include, true);
    // Compiler flags and heap macros live in build.rs; editing it invalidates cached DXIL.
    let build_rs = manifest_dir().join("build.rs");
    println!("cargo:rerun-if-changed={}", build_rs.display());
    if let Some(t) = modified(&build_rs) {
        include = include.max(Some(t));
    }
    let mut compiler: Option<PathBuf> = None;
    let mut failed: Vec<String> = Vec::new();
    let mut compiled_primaries: Vec<String> = Vec::new();
    compile_dir(&sources, &out, include, &mut compiler, &mut failed, None, &mut compiled_primaries);
    let rr_bypass = sources.join("rr_bypass");
    let rr_out = out.join("rr_bypass");
    println!("cargo:rerun-if-changed={}", rr_bypass.display());
    println!("cargo:rerun-if-changed={}", rr_out.display());
    if rr_bypass.is_dir() {
        let rr_ctx = RrBypassContext {
            primary_sources: &sources,
            primary_out: &out,
            compiled_primaries: &compiled_primaries,
            allow_missing_dxc: std::env::var_os("DXC").filter(|d| !d.is_empty()).is_none(),
        };
        let mut unused = Vec::new();
        compile_dir(&rr_bypass, &rr_out, include, &mut compiler, &mut failed, Some(&rr_ctx), &mut unused);
    } else if out.symlink_metadata().is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
        && rr_out.symlink_metadata().is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
    {
        for entry in std::fs::read_dir(&rr_out).into_iter().flatten().flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let is_managed = path
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_suffix(".dxil").or_else(|| n.strip_suffix(".primary.sha256")))
                .and_then(profile)
                .is_some();
            if is_managed {
                if let Err(e) = invalidate_manifest(&out.join(".sources.sha256")) {
                    failed.push(e);
                } else if let Err(e) = std::fs::remove_file(&path) {
                    failed.push(format!("{}: {e}", path.display()));
                }
            }
        }
        let _ = std::fs::remove_dir(&rr_out);
    }
    assert!(failed.is_empty(), "replacement shaders:\n{}", failed.join("\n"));
}

/// Packs `apps/larp/icon.ico` into a 32-bit Win32 `.res` file (`RT_GROUP_ICON`
/// ordinal `1` plus `RT_ICON` ordinals `1..=N`) and passes it to the linker so
/// `larp.exe` carries the application icon with no external resource compiler.
fn icon() {
    let manifest = manifest_dir();
    let src = manifest.join("icon.ico");
    println!("cargo:rerun-if-changed={}", src.display());
    let ico = std::fs::read(&src).unwrap_or_else(|e| panic!("{}: {e}", src.display()));
    assert!(ico.len() >= 6, "{}: truncated ICO header", src.display());
    let reserved = u16::from_le_bytes([ico[0], ico[1]]);
    let kind = u16::from_le_bytes([ico[2], ico[3]]);
    let count = u16::from_le_bytes([ico[4], ico[5]]);
    assert!(reserved == 0 && kind == 1 && count > 0, "{}: invalid ICO header", src.display());
    let dir_end = 6 + usize::from(count) * 16;
    assert!(ico.len() >= dir_end, "{}: truncated ICO directory", src.display());

    let mut res = Vec::with_capacity(ico.len() + 256);
    // 32-byte empty header required at the start of every 32-bit `.res` file.
    push_res_entry(&mut res, 0, 0, 0, &[]);

    let mut group = Vec::with_capacity(6 + usize::from(count) * 14);
    group.extend_from_slice(&ico[0..6]);
    for i in 0..usize::from(count) {
        let entry = &ico[6 + i * 16..6 + (i + 1) * 16];
        let size = u32::from_le_bytes([entry[8], entry[9], entry[10], entry[11]]) as usize;
        let offset = u32::from_le_bytes([entry[12], entry[13], entry[14], entry[15]]) as usize;
        let end = offset.checked_add(size).expect("ICO entry overflow");
        assert!(end <= ico.len(), "{}: ICO image {i} out of bounds", src.display());
        let id = (i + 1) as u16;
        // RT_ICON = 3
        push_res_entry(&mut res, 3, id, 0x1030, &ico[offset..end]);
        group.extend_from_slice(&entry[0..12]);
        group.extend_from_slice(&id.to_le_bytes());
    }
    // RT_GROUP_ICON = 14, ordinal ID 1 (the executable's primary icon).
    push_res_entry(&mut res, 14, 1, 0x1030, &group);

    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR")).join("icon.res");
    std::fs::write(&out, &res).unwrap_or_else(|e| panic!("{}: {e}", out.display()));
    println!("cargo:rustc-link-arg-bins={}", out.display());
}

fn push_res_entry(out: &mut Vec<u8>, res_type: u16, res_id: u16, flags: u16, data: &[u8]) {
    let data_size = u32::try_from(data.len()).expect("resource too large");
    out.extend_from_slice(&data_size.to_le_bytes());
    out.extend_from_slice(&32u32.to_le_bytes()); // HeaderSize (ordinals for type & name)
    out.extend_from_slice(&0xffffu16.to_le_bytes());
    out.extend_from_slice(&res_type.to_le_bytes());
    out.extend_from_slice(&0xffffu16.to_le_bytes());
    out.extend_from_slice(&res_id.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // DataVersion
    out.extend_from_slice(&flags.to_le_bytes()); // MemoryFlags
    out.extend_from_slice(&0u16.to_le_bytes()); // LanguageId (neutral)
    out.extend_from_slice(&0u32.to_le_bytes()); // Version
    out.extend_from_slice(&0u32.to_le_bytes()); // Characteristics
    out.extend_from_slice(data);
    while out.len() % 4 != 0 {
        out.push(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_dxbc(parts: &[(&[u8; 4], &[u8])]) -> Vec<u8> {
        let header_end = 32 + parts.len() * 4;
        let mut offsets = Vec::with_capacity(parts.len());
        let mut body = Vec::new();
        for (fourcc, data) in parts {
            offsets.push((header_end + body.len()) as u32);
            body.extend_from_slice(*fourcc);
            body.extend_from_slice(&(data.len() as u32).to_le_bytes());
            body.extend_from_slice(data);
        }
        let total = (header_end + body.len()) as u32;
        let mut out = Vec::with_capacity(total as usize);
        out.extend_from_slice(b"DXBC");
        out.extend_from_slice(&[0u8; 16]);
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&total.to_le_bytes());
        out.extend_from_slice(&(parts.len() as u32).to_le_bytes());
        for off in offsets {
            out.extend_from_slice(&off.to_le_bytes());
        }
        out.extend_from_slice(&body);
        out
    }

    fn make_dxil_part(kind_raw: u16, extra_word: u32) -> Vec<u8> {
        let mut dxil = Vec::with_capacity(32);
        dxil.extend_from_slice(&((u32::from(kind_raw) << 16) | 0x66u32).to_le_bytes());
        dxil.extend_from_slice(&8u32.to_le_bytes()); // 8 dwords = 32 bytes
        dxil.extend_from_slice(b"DXIL");
        dxil.extend_from_slice(&0x0001_0006u32.to_le_bytes());
        dxil.extend_from_slice(&16u32.to_le_bytes());
        dxil.extend_from_slice(&8u32.to_le_bytes());
        dxil.extend_from_slice(b"BC\xc0\xde");
        dxil.extend_from_slice(&extra_word.to_le_bytes());
        dxil
    }

    #[test]
    fn primary_container_validation_rejects_truncated_and_invalid_containers() {
        let mut truncated = b"DXBC".to_vec();
        truncated.resize(20, 0);
        assert!(primary_container_sha256_hex(&truncated).is_err());

        let valid_cs = make_dxbc(&[(b"DXIL", &make_dxil_part(5, 1))]);
        let hex = primary_container_sha256_hex(&valid_cs).expect("valid compute DXBC");
        assert_eq!(hex.len(), 64);

        // Signed digest slot bytes[4..20] must not affect the digest.
        let mut signed = valid_cs.clone();
        signed[4..20].fill(0xCC);
        assert_eq!(primary_container_sha256_hex(&signed).unwrap(), hex);

        // Trailing garbage / mismatched declared size rejected.
        let mut extra = valid_cs.clone();
        extra.push(0);
        assert!(primary_container_sha256_hex(&extra).is_err());

        // Pixel DXIL rejected.
        let pixel_dxbc = make_dxbc(&[(b"DXIL", &make_dxil_part(0, 1))]);
        assert!(primary_container_sha256_hex(&pixel_dxbc).is_err());

        // Missing DXIL part rejected.
        let no_dxil = make_dxbc(&[(b"PSV0", &[0u8; 8])]);
        assert!(primary_container_sha256_hex(&no_dxil).is_err());

        // Embedded RTS0 rejected.
        let with_rts0 = make_dxbc(&[(b"DXIL", &make_dxil_part(5, 1)), (b"RTS0", &[0u8; 8])]);
        assert!(primary_container_sha256_hex(&with_rts0).is_err());

        // Bitcode offset overlapping the 24-byte DXIL program header (relative offset 4 -> byte 12) rejected.
        let mut overlapping_dxil = make_dxil_part(5, 1);
        overlapping_dxil[12..16].copy_from_slice(b"BC\xc0\xde");
        overlapping_dxil[16..20].copy_from_slice(&4u32.to_le_bytes());
        overlapping_dxil[20..24].copy_from_slice(&4u32.to_le_bytes());
        let overlapping = make_dxbc(&[(b"DXIL", &overlapping_dxil)]);
        assert!(primary_container_sha256_hex(&overlapping).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn graphics_only_packed_variants_follow_sources_includes_and_precompiled_outputs() {
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!("larp-packed-build-{}", std::process::id()));
        let sources = root.join("src");
        let out = root.join("out");
        std::fs::create_dir_all(&sources).unwrap();
        let dxc = root.join("mock-dxc");
        std::fs::write(&dxc, r#"#!/bin/sh
set -eu
args="$*"
while [ "$1" != -Fo ]; do shift; done
printf '%s' "$args" > "$2"
"#).unwrap();
        std::fs::set_permissions(&dxc, std::fs::Permissions::from_mode(0o755)).unwrap();
        let build = |compiler: &Path| {
            let mut failed = Vec::new();
            let mut include = None;
            newest_include(&sources, &mut include, false);
            compile_dir(&sources, &out, include, &mut Some(compiler.to_owned()), &mut failed, None, &mut Vec::new());
            failed
        };
        let pixel = sources.join("1234567890abcdef.pixel.hlsl");
        let mesh = sources.join("1234567890abcdef.mesh.hlsl");
        let sibling = mesh.with_extension("packed.hlsl");
        std::fs::write(&pixel, "#ifdef LARP_PACKED_HALVES").unwrap();
        std::fs::write(pixel.with_extension("views"), "0 1 24\nheap").unwrap();
        std::fs::write(pixel.with_extension("interface"), "strides").unwrap();
        std::fs::write(&mesh, "// mesh").unwrap();
        std::fs::write(&sibling, "// explicit").unwrap();
        std::fs::write(sources.join("1234567890abcdef.vertex.hlsl"), "// plain").unwrap();
        std::fs::write(sources.join("1234567890abcdef.compute.hlsl"), "// LARP_PACKED_HALVES").unwrap();
        std::fs::write(sources.join("abcdef1234567890.compute.hlsl"), "#ifdef LARP_SUN_SUPERSAMPLE\n#endif\n").unwrap();
        assert_eq!(build(&dxc), Vec::<String>::new());
        // 5 primary .dxil + 5 primary .2m.dxil + 2 packed .dxil + 2 packed .2m.dxil + 1 ss4x .dxil + 1 ss4x .2m.dxil + .views + .interface = 18
        assert_eq!(std::fs::read_dir(&out).unwrap().count(), 18);
        let ss4x_base = out.join("abcdef1234567890.compute.dxil");
        let ss4x_1m = std::fs::read_to_string(ss4x_base.with_extension("ss4x.dxil")).unwrap();
        let ss4x_2m = std::fs::read_to_string(ss4x_base.with_extension("ss4x.2m.dxil")).unwrap();
        assert!(ss4x_1m.contains("-D LARP_SUN_SUPERSAMPLE=1"));
        assert!(!ss4x_1m.contains("LARP_HEAP_LIMIT=2097151u"));
        assert!(ss4x_2m.contains("-D LARP_SUN_SUPERSAMPLE=1"));
        assert!(ss4x_2m.contains("LARP_HEAP_LIMIT=2097151u"));
        assert!(!std::fs::read_to_string(&ss4x_base).unwrap().contains("LARP_SUN_SUPERSAMPLE"));
        for (stage, profile, source) in [("pixel", "ps_6_6", &pixel), ("mesh", "ms_6_6", &sibling)] {
            let base = out.join(format!("1234567890abcdef.{stage}.dxil"));
            let plain = std::fs::read_to_string(&base).unwrap();
            let plain_2m = std::fs::read_to_string(base.with_extension("2m.dxil")).unwrap();
            let packed = std::fs::read_to_string(base.with_extension("packed.dxil")).unwrap();
            let packed_2m = std::fs::read_to_string(base.with_extension("packed.2m.dxil")).unwrap();
            let flags = format!("-nologo -T {profile} -E main -HV 2021 -O3 -Qstrip_reflect");
            let defs_2m = "-D LARP_HEAP_LIMIT=2097151u -D LARP_TITLE_LIMIT=1703934u -D LARP_HEAP_VIEW_SLOT=1703935u";
            assert!(plain.starts_with(&flags) && !plain.contains("-D"));
            assert!(plain_2m.starts_with(&format!("{defs_2m} {flags}")));
            assert!(packed.starts_with(&format!("-D LARP_PACKED_HALVES=1 {flags} {}", source.display())));
            assert!(packed_2m.starts_with(&format!("-D LARP_PACKED_HALVES=1 {defs_2m} {flags} {}", source.display())));
        }
        let missing = root.join("no-dxc");
        assert!(build(&missing).is_empty());
        let packed = out.join("1234567890abcdef.pixel.packed.dxil");
        let packed_2m = out.join("1234567890abcdef.pixel.packed.2m.dxil");
        std::fs::remove_file(&packed).unwrap();
        assert_eq!(build(&missing).len(), 1);
        assert!(build(&dxc).is_empty());
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(sources.join("packed_halves.hlsli"), "// changed").unwrap();
        // 5 primary 1M + 5 primary 2M + 2 packed 1M + 2 packed 2M + 1 ss4x 1M + 1 ss4x 2M = 16 out-of-date outputs.
        assert_eq!(build(&missing).len(), 16);
        assert!(build(&dxc).is_empty());
        std::thread::sleep(std::time::Duration::from_millis(20));
        let override_src = pixel.with_extension("packed.hlsl");
        std::fs::write(&override_src, "// override").unwrap();
        assert!(build(&dxc).is_empty());
        assert!(std::fs::read_to_string(&packed).unwrap().contains(".packed.hlsl"));
        assert!(std::fs::read_to_string(&packed_2m).unwrap().contains(".packed.hlsl"));
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::remove_file(override_src).unwrap();
        assert!(build(&dxc).is_empty());
        assert!(!std::fs::read_to_string(&packed).unwrap().contains(".packed.hlsl"));
        assert!(!std::fs::read_to_string(&packed_2m).unwrap().contains(".packed.hlsl"));
        std::fs::write(&pixel, "// plain").unwrap();
        std::fs::remove_file(&sibling).unwrap();
        std::fs::write(sources.join("abcdef1234567890.compute.hlsl"), "// plain compute").unwrap();
        assert!(build(&dxc).is_empty());
        assert!(!packed.exists());
        assert!(!packed_2m.exists());
        assert!(!ss4x_base.with_extension("ss4x.dxil").exists());
        assert!(!ss4x_base.with_extension("ss4x.2m.dxil").exists());
        assert!(!out.join("1234567890abcdef.mesh.packed.dxil").exists());
        assert!(!out.join("1234567890abcdef.mesh.packed.2m.dxil").exists());
        // Removing a primary HLSL source or sidecar (.views / .interface) must prune its outputs
        // and invalidate any pre-existing .sources.sha256 manifest before modifying outputs.
        let manifest = out.join(".sources.sha256");
        std::fs::write(&manifest, "0000\n").unwrap();
        let views_src = sources.join("1234567890abcdef.compute.views");
        let iface_src = sources.join("1234567890abcdef.compute.interface");
        std::fs::write(&views_src, "0 1 2\n").unwrap();
        std::fs::write(&iface_src, "user 0 0\n").unwrap();
        assert!(build(&dxc).is_empty());
        assert!(!manifest.exists());
        assert!(out.join("1234567890abcdef.compute.views").is_file());
        assert!(out.join("1234567890abcdef.compute.interface").is_file());
        // A no-op incremental build leaves an existing manifest intact.
        std::fs::write(&manifest, "1111\n").unwrap();
        assert!(build(&dxc).is_empty());
        assert_eq!(std::fs::read_to_string(&manifest).unwrap(), "1111\n");
        std::fs::remove_file(&views_src).unwrap();
        std::fs::remove_file(&iface_src).unwrap();
        std::fs::remove_file(sources.join("1234567890abcdef.vertex.hlsl")).unwrap();
        assert!(build(&dxc).is_empty());
        assert!(!manifest.exists());
        assert!(!out.join("1234567890abcdef.compute.views").exists());
        assert!(!out.join("1234567890abcdef.compute.interface").exists());
        assert!(!out.join("1234567890abcdef.vertex.dxil").exists());
        assert!(!out.join("1234567890abcdef.vertex.2m.dxil").exists());
        std::fs::write(sources.join("1234567890abcdef.compute.packed.hlsl"), "").unwrap();
        std::fs::write(sources.join("abcdef1234567890.vertex.packed.hlsl"), "").unwrap();
        assert_eq!(build(&dxc).len(), 2);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn substituted_primary_dxil_is_never_blessed_by_incremental_build() {
        use std::os::unix::fs::PermissionsExt;

        let unique = format!(
            "larp-build-rs-test-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        );
        let root = std::env::temp_dir().join(unique);
        let sources = root.join("shaders/replace");
        let rr_sources = sources.join("rr_bypass");
        let out = root.join("target/shader-replace");
        let rr_out = out.join("rr_bypass");
        std::fs::create_dir_all(&rr_sources).unwrap();
        std::fs::create_dir_all(&rr_out).unwrap();

        let repo_dxbc = make_dxbc(&[(b"DXIL", &make_dxil_part(5, 0x1111_2222))]);
        let custom_dxbc = make_dxbc(&[(b"DXIL", &make_dxil_part(5, 0x9999_AAAA))]);
        let repo_hex = primary_container_sha256_hex(&repo_dxbc).unwrap();
        let custom_hex = primary_container_sha256_hex(&custom_dxbc).unwrap();
        assert_ne!(repo_hex, custom_hex);

        let fixture_bin = root.join("repo-primary.dxil");
        std::fs::write(&fixture_bin, &repo_dxbc).unwrap();

        let mock_dxc = root.join("mock-dxc.sh");
        std::fs::write(
            &mock_dxc,
            format!(
                "#!/bin/sh\nout=''\nwhile [ $# -gt 0 ]; do\n  if [ \"$1\" = \"-Fo\" ]; then out=\"$2\"; shift 2; continue; fi\n  shift\ndone\ncp '{}' \"$out\"\n",
                fixture_bin.display()
            ),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&mock_dxc).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&mock_dxc, perms).unwrap();

        let primary_hlsl = sources.join("b1eb5db361c10621.compute.hlsl");
        let rr_hlsl = rr_sources.join("b1eb5db361c10621.compute.hlsl");
        std::fs::write(&primary_hlsl, "// repo linear primary\n").unwrap();
        std::fs::write(&rr_hlsl, "// repo bypass\n").unwrap();

        let run_build = |compiler_path: PathBuf, allow_missing_dxc: bool| -> Vec<String> {
            let mut compiler = Some(compiler_path);
            let mut failed = Vec::new();
            let mut compiled_primaries = Vec::new();
            compile_dir(&sources, &out, None, &mut compiler, &mut failed, None, &mut compiled_primaries);
            let rr_ctx = RrBypassContext {
                primary_sources: &sources,
                primary_out: &out,
                compiled_primaries: &compiled_primaries,
                allow_missing_dxc,
            };
            let mut unused = Vec::new();
            compile_dir(&rr_sources, &rr_out, None, &mut compiler, &mut failed, Some(&rr_ctx), &mut unused);
            failed
        };

        // 1. Clean build with DXC compiles the repo primary and writes its digest sidecar.
        assert_eq!(run_build(mock_dxc.clone(), false), Vec::<String>::new());
        let sidecar = rr_out.join("b1eb5db361c10621.compute.primary.sha256");
        assert_eq!(std::fs::read_to_string(&sidecar).unwrap(), format!("{repo_hex}\n"));

        // 2. Substitute a newer custom primary DXIL and run an incremental build:
        // compile_dir skips recompiling the primary, and the sidecar MUST still hold repo_hex.
        std::thread::sleep(std::time::Duration::from_millis(20));
        let out_primary = out.join("b1eb5db361c10621.compute.dxil");
        std::fs::write(&out_primary, &custom_dxbc).unwrap();
        assert_eq!(run_build(mock_dxc.clone(), false), Vec::<String>::new());
        assert_eq!(std::fs::read(&out_primary).unwrap(), custom_dxbc);
        assert_eq!(std::fs::read_to_string(&sidecar).unwrap(), format!("{repo_hex}\n"));

        // 3. Even if the sidecar is deleted while the custom primary sits on disk:
        // - With DXC, build.rs derives the sidecar from repo HLSL (repo_hex), never custom_dxbc.
        std::fs::remove_file(&sidecar).unwrap();
        assert_eq!(run_build(mock_dxc.clone(), false), Vec::<String>::new());
        assert_eq!(std::fs::read(&out_primary).unwrap(), custom_dxbc);
        assert_eq!(std::fs::read_to_string(&sidecar).unwrap(), format!("{repo_hex}\n"));

        // - Without DXC, build.rs succeeds without synthesizing a sidecar from unverified custom_dxbc.
        std::fs::remove_file(&sidecar).unwrap();
        assert_eq!(run_build(root.join("missing-dxc"), true), Vec::<String>::new());
        assert!(!sidecar.exists());

        let _ = std::fs::remove_dir_all(&root);
    }
}
