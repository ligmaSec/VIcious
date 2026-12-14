//! Exports the two data symbols the D3D12 loader reads to pick the Agility
//! SDK's runtime (`src/agility.rs`), embeds the application icon (`icon.ico`),
//! keeps the build's stamp in the file, and compiles the replacement shaders.
//!
//! The replacement shaders (`shaders/replace/`, its `README.md`) are loaded
//! by the layer from `target/shader-replace/`, compiled. They are compiled
//! here so that no build of the program leaves them out or behind their
//! sources: each `<16 hex>.<stage>.hlsl` into `<16 hex>.<stage>.dxil` when
//! that is missing or older than the source or than any include (`*.hlsli`,
//! `*.h` under `shaders/`); and a `.views` or `.interface` file beside a
//! source is copied beside the output. A file that fails, or is misnamed,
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

/// One file compiled; written beside the output and renamed, so a reader
/// never sees half a file, and on failure the old output stays.
fn compile(dxc: &Path, from: &Path, to: &Path, profile: &str) -> Result<(), String> {
    let part = to.with_extension("dxil.part");
    let mut command = Command::new(dxc);
    // RenoDX declares half/uint16 helpers for SM 6.2+ (float32 path only),
    // and f8425d3c03df62a0 uses native fp16 math.
    if matches!(
        from.file_name().and_then(|s| s.to_str()),
        Some("7c649c422f6208e4.pixel.hlsl" | "f8425d3c03df62a0.compute.hlsl")
    ) {
        command.arg("-enable-16bit-types");
    }
    let run = command
        .args(["-nologo", "-T", profile, "-E", "main", "-HV", "2021", "-O3", "-Qstrip_reflect"])
        .arg(from)
        .arg("-Fo")
        .arg(&part)
        .output()
        .map_err(|e| format!("dxc ({}) did not start: {e}; name the compiler in DXC", dxc.display()))?;
    if !run.status.success() {
        return Err(format!("{}:\n{}", from.display(), String::from_utf8_lossy(&run.stderr)));
    }
    std::fs::rename(&part, to).map_err(|e| format!("{}: {e}", to.display()))
}

fn compile_dir(
    sources: &Path,
    out: &Path,
    include: Option<SystemTime>,
    compiler: &mut Option<PathBuf>,
    failed: &mut Vec<String>,
    compute_only: bool,
) {
    let Ok(entries) = std::fs::read_dir(sources) else {
        return;
    };
    let mut files: Vec<PathBuf> = entries.flatten().map(|e| e.path()).filter(|p| p.is_file()).collect();
    files.sort();
    std::fs::create_dir_all(out).unwrap_or_else(|e| panic!("{}: {e}", out.display()));
    let mut expected_rr: Vec<String> = Vec::new();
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
        }
        let from = modified(path);
        if kind != "hlsl" {
            let to = out.join(format!("{name}.{kind}"));
            if modified(&to) < from
                && let Err(e) = std::fs::copy(path, &to)
            {
                failed.push(format!("{}: {e}", to.display()));
            }
            continue;
        }
        let to = out.join(format!("{name}.dxil"));
        if modified(&to).is_some_and(|made| Some(made) >= from && Some(made) >= include) {
            continue;
        }
        if let Err(e) = compile(compiler.get_or_insert_with(dxc), path, &to, profile) {
            failed.push(e);
        }
    }
    if compute_only {
        for entry in std::fs::read_dir(out).into_iter().flatten().flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let keep = path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| expected_rr.iter().any(|e| e == n));
            if !keep {
                let _ = std::fs::remove_file(&path);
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
    let mut compiler: Option<PathBuf> = None;
    let mut failed: Vec<String> = Vec::new();
    compile_dir(&sources, &out, include, &mut compiler, &mut failed, false);
    let rr_bypass = sources.join("rr_bypass");
    let rr_out = out.join("rr_bypass");
    println!("cargo:rerun-if-changed={}", rr_bypass.display());
    println!("cargo:rerun-if-changed={}", rr_out.display());
    if rr_bypass.is_dir() {
        compile_dir(&rr_bypass, &rr_out, include, &mut compiler, &mut failed, true);
    } else if rr_out.is_dir() {
        let _ = std::fs::remove_dir_all(&rr_out);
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
