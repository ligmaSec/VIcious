//! Our own compiled shaders in place of the translator's output, chosen by
//! the title program's hash (the binding contract: `shaders/replace/README.md`).
//!
//! The folder ([`folder`]) is `LARP_SHADER_REPLACE=<folder>` when that is
//! set, else the first that exists of `shader-replace` in the executable's
//! folder (a distribution's layout) and `..\..\shader-replace` from it (the
//! build tree: the executable is `target\<target>\<profile>\larp.exe`,
//! and the build compiles the replacements into `target\shader-replace`).
//! `larp run` and `translate` stop at their start, with the folders
//! they looked for, when none is found or it cannot be read ([`open`]):
//! the programs the layer runs are those with their replacements.
//!
//! The folder holds `<hash>.<stage>.dxil`: the 16 hex digits the layer
//! prints for a program, and `vertex`, `pixel`, `compute` or `mesh`. Graphics
//! stages may also have a `<hash>.<stage>.packed.dxil` variant. Only
//! the code is replaced: the translation still runs (or comes from the
//! shader cache, which therefore never holds a replacement) and its
//! [`HostShader`] is kept, its `dxil` swapped for the file's bytes. So a
//! replacement binds a subset of what the translation binds; that is
//! checked against the container's `PSV0` at the program's first use.
//!
//! The folder is read once per process, at [`open`]; every file is checked
//! then and a file that is not a usable container is refused with one
//! line. A refused file, or a replacement whose bindings the host does not
//! declare, leaves the translation in place.
//!
//! Beside a container, `<hash>.<stage>.views` declares the structure views
//! the replacement traces with ray queries ([`View`]): what the translation
//! of a program in `sites::TABLE` declares when its walk is substituted, for
//! a program whose walk is not. [`apply`] adds them to the translation's
//! interface. A view declared with `positions` also has its top level's
//! instance array and the pool of the triangles' positions (`crate::rt`) and
//! the counters (`u252`) bound, for the replacement's position reads. A
//! `heap` line says the replacement also traces structures it picks from the
//! view heap by index, which the layer shows in their slots (`crate::rt`
//! "heap slots").
//!
//! A program that does not translate has no interface to take. Its
//! replacement comes with `<hash>.<stage>.interface` ([`Interface`]): the
//! interface is made from the console's layout and that file
//! ([`without_translation`]).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};

use larp_shader::emit::sites::{RTAS_VIEWS, SLOT_RT_COUNTS, SLOT_RTAS, USER_RTAS, is_rtas_slot};
use larp_shader::emit::{
    HostShader, ROOT_CBV_SPACE, SAMPLER_SPACE, SLOT_SHIFTS, SLOT_STRIDES, SLOT_TABLES, StaticSampler, USER_DATA_SPACE,
    USER_GROUP_BASE, UserData,
};
use larp_shader::{Container, DxilProgram, FourCC, HwStage, NativeProgram, ResourceType, RootType, ShaderKind};

/// The stages a replacement can be for, as the layer names them.
const STAGES: [(&str, ShaderKind); 4] = [
    ("vertex", ShaderKind::Vertex),
    ("pixel", ShaderKind::Pixel),
    ("compute", ShaderKind::Compute),
    ("mesh", ShaderKind::Mesh),
];

/// The layer's name of a translated program's stage.
pub fn stage_name(stage: HwStage) -> Option<&'static str> {
    match stage {
        HwStage::Vs => Some("vertex"),
        HwStage::Ps => Some("pixel"),
        HwStage::Cs => Some("compute"),
        HwStage::Ms => Some("mesh"),
        _ => None,
    }
}

/// A resource bound by register, as `PSV0` lists it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Binding {
    /// PSV resource type: 1 sampler, 2 CBV, 3 to 5 SRV (typed, raw,
    /// structured), 6 to 9 UAV (the same, and structured with a counter).
    kind: u32,
    space: u32,
    lower: u32,
    upper: u32,
    /// Whether the resource is a `RaytracingAccelerationStructure` (DXIL
    /// resource kind 16, in the records of `PSV0` version 1 and later; a raw
    /// SRV by its type).
    structure: bool,
}

/// DXIL's resource kind of a `RaytracingAccelerationStructure`.
const KIND_STRUCTURE: u32 = 16;

/// A structure view a replacement declares: the host top level bound at
/// `t<SLOT_RTAS + k> space1` is the one the title's view names that begins
/// at dword `dword` of the descriptor table at root parameter `slot`, as the
/// translation of a substituted walk declares it (`emit::sites`: root SRV
/// `SLOT_RTAS + k` and a user-data dword of kind `USER_RTAS + k` naming the
/// table and dword, which the shader does not read).
///
/// With `positions` (the word after the dword): also the root UAVs
/// `u<SLOT_INSTANCES + k> space1`, the instance array of that top level,
/// `u<SLOT_POOL> space1`, the pool of the bottom levels' copies of their
/// triangles' positions, and `u<SLOT_RT_COUNTS> space1`, the counters the
/// replacement adds to (`crate::rt::POSITION_COUNTS_AT`), all read only but
/// the counters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct View {
    k: u8,
    slot: u8,
    dword: u32,
    positions: bool,
}

impl std::fmt::Display for Binding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (class, what) = match self.kind {
            4 if self.structure => ('t', "ray-tracing structure"),
            1 => ('s', "sampler"),
            2 => ('b', "constant buffer"),
            3 => ('t', "typed SRV"),
            4 => ('t', "raw SRV"),
            5 => ('t', "structured SRV"),
            6 => ('u', "typed UAV"),
            7 => ('u', "raw UAV"),
            8 => ('u', "structured UAV"),
            9 => ('u', "structured UAV with a counter"),
            _ => ('?', "resource of unknown type"),
        };
        write!(f, "{what} {class}{}", self.lower)?;
        if self.upper != self.lower {
            write!(f, "..{}", self.upper)?;
        }
        write!(f, " space{}", self.space)
    }
}

/// Host device capabilities required by a compiled DXIL container, parsed
/// directly from its `PSV0` and `SFI0` parts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Caps {
    /// Required wave-lane count range `(min, max)` from `PSV0` (`[WaveSize(N)]` -> `(N, N)`).
    wave_range: Option<(u32, u32)>,
    /// `SFI0` bit 14 (`SHADER_FEATURE_WAVE_OPS`).
    wave_ops: bool,
    /// `SFI0` bit 18 (`SHADER_FEATURE_NATIVE_16BIT_OPS`).
    native_16bit: bool,
}

/// A usable file of the folder.
struct File {
    path: PathBuf,
    /// The container, its digest set if the file's did not match.
    bytes: Vec<u8>,
    /// Whether the file's digest was wrong (zero: compiled without
    /// validation) and was set.
    digest_set: bool,
    bindings: Vec<Binding>,
    /// Packed linkage, including all user inputs for a packed pixel shader.
    packed_sig: PackedSignature,
    /// Required host device capabilities parsed from `PSV0` and `SFI0`.
    caps: Caps,
}

/// All heap/packing variants share the same sidecars, while each variant keeps
/// its own bindings, signature, and DXIL capability requirements.
struct Replacement {
    /// Portable 1M view-heap variant (`<hash>.<stage>.dxil`).
    unpacked: File,
    /// Portable 1M packed-halves variant (`<hash>.<stage>.packed.dxil`).
    packed: Option<File>,
    /// Uncapped 2M view-heap variant (`<hash>.<stage>.2m.dxil`, AMD Radeon).
    unpacked_2m: Option<File>,
    /// Uncapped 2M packed-halves variant (`<hash>.<stage>.packed.2m.dxil`).
    packed_2m: Option<File>,
    /// The structure views its `.views` file declares (none without one).
    views: Vec<View>,
    /// Its `.views` file has a `heap` line: it picks structures from the view heap.
    heap: bool,
    /// Its `.interface` file, for a program that does not translate.
    interface: Option<Interface>,
}

/// The usable files of the folder, or why the folder was not read.
type Replacements = HashMap<(String, &'static str), Replacement>;
static FOLDER: OnceLock<Result<Replacements, String>> = OnceLock::new();

/// Programs replaced; files refused (when the folder was read, or at a
/// program's first use); files whose program does not translate.
static REPLACED: AtomicU64 = AtomicU64::new(0);
static REFUSED: AtomicU64 = AtomicU64::new(0);
static UNTRANSLATED: AtomicU64 = AtomicU64::new(0);
/// Programs replaced without a translation (an interface from the layout and the file).
static WITHOUT: AtomicU64 = AtomicU64::new(0);

/// The programs whose replacement in use picks structures from the view heap, by hash.
static HEAP: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// What `<hash>.<stage>.interface` declares, one per line (`#` begins a comment):
/// - `user <index> group-base`: user-data dword `index` is the number of the first thread
///   group in x (`USER_GROUP_BASE`), which a dispatch in parts sets;
/// - `strides`: the root SRV `t<SLOT_STRIDES> space1`, the stride table of the view heap's
///   buffer views, which also has those views made ready for the dispatch;
/// - `sampler <n> <w0> <w1> <w2> <w3> [compare]`: the immediate sampler `s<n> space0`, the
///   console's four sampler words in hex (a comparison sampler with `compare`), `n` from 0
///   without gaps.
///
/// The rest of the interface is the console layout's (see [`without_translation`]).
#[derive(Debug, Clone, Default)]
struct Interface {
    group_base: Option<u32>,
    strides: bool,
    samplers: Vec<([u32; 4], bool)>,
}

/// The usable file for program `hash` of `stage`.
fn file(hash: &str, stage: &str) -> Option<&'static Replacement> {
    let stage = STAGES.iter().find(|s| s.0 == stage)?.0;
    files().get(&(hash.to_owned(), stage))
}

/// Reads the folder, once. Called at the start of `larp run` and
/// `translate`, before any program is translated; each stops on the error,
/// which names the folders looked for.
pub fn open() -> Result<(), String> {
    FOLDER.get_or_init(|| folder().and_then(|dir| read(&dir))).as_ref().map(|_| ()).map_err(Clone::clone)
}

/// A second version of compute program `hash` to compare with the first in one run
/// (`LARP_SHADER_AB=<folder>` of `<hash>.compute.dxil` / `<hash>.compute.2m.dxil`
/// files, read once): the host pipeline is made of both, `crate::draw` binds the
/// second in about half the frames, and the card's time (`LARP_CARD_TIMES`) is
/// summed apart under the program's name with " [B]".
/// Its pipeline is made only where it binds what the first binds, runs groups of
/// the same size ([`second_fits`]), matches the active host heap layout, and
/// passes DXIL capability checks.
// ponytail: compute only; graphics stages when a comparison needs them.
pub(crate) fn second(hash: &str) -> Option<&'static [u8]> {
    static FILES: OnceLock<HashMap<(String, HeapLayout), (Vec<u8>, Caps)>> = OnceLock::new();
    let files = FILES.get_or_init(|| load_second_dir(std::env::var_os("LARP_SHADER_AB").as_deref().map(Path::new)));
    let layout = current_heap_layout();
    let (bytes, caps) = select_second(files, hash, layout)?;
    if let Some(reason) = host_caps_incompatibility(caps) {
        tracing::info!(hash, reason, "second shader version (LARP_SHADER_AB) skipped");
        return None;
    }
    Some(bytes)
}

fn load_second_dir(dir: Option<&Path>) -> HashMap<(String, HeapLayout), (Vec<u8>, Caps)> {
    let mut files = HashMap::new();
    let Some(dir) = dir else { return files };
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some((hash, layout)) = name
            .strip_suffix(".compute.2m.dxil")
            .map(|h| (h, HeapLayout::Uncapped2M))
            .or_else(|| name.strip_suffix(".compute.dxil").map(|h| (h, HeapLayout::Portable1M)))
        else {
            continue;
        };
        let loaded = std::fs::read(entry.path())
            .map_err(|e| format!("unreadable ({e})"))
            .and_then(|mut bytes| {
                if bytes.len() < 20 {
                    return Err("truncated container".to_owned());
                }
                let c = validate_compute_container(&bytes)?;
                let caps = parse_caps(&c)?;
                let digest = larp_shader::emit::container_digest(&bytes);
                bytes[4..20].copy_from_slice(&digest);
                Ok((bytes, caps))
            });
        match loaded {
            Ok(pair) => {
                files.insert((hash.to_owned(), layout), pair);
            }
            Err(why) => {
                tracing::warn!(file = name, why, "second shader versions (LARP_SHADER_AB): left out");
            }
        }
    }
    tracing::info!(
        folder = %dir.display(),
        programs = files.len(),
        "second shader versions (LARP_SHADER_AB): bound in about half the frames"
    );
    files
}

fn select_second<'a>(
    files: &'a HashMap<(String, HeapLayout), (Vec<u8>, Caps)>,
    hash: &str,
    layout: HeapLayout,
) -> Option<(&'a [u8], Caps)> {
    if layout == HeapLayout::Other {
        return None;
    }
    files.get(&(hash.to_owned(), layout)).map(|(bytes, caps)| (bytes.as_slice(), *caps))
}

/// Supported compute shader families for `LARP_RR_BYPASS=1`
/// (`shaders/replace/rr_bypass/`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RrBypassKind {
    /// Local shadowmask standard/LDS variants (`u48@1/0`, `u43@1/1`, `u44@1/2`, `u38@1/3`).
    LocalStandardLds,
    /// Local shadowmask Poisson variants (`t371..t378@1/1..7`, `u48@1/8`, `u44@1/9`).
    /// Requires the linear-visibility primary replacement to be active so steady-state
    /// bypass frames and reset/fallback frames share identical output encoding.
    LocalPoisson,
    /// Directional shadow separable X filter (`t205@0/52`, `t16@1/0`, `t385@1/1`,
    /// `t366@1/2`, `u44@1/5`, `b0@1/6`, static sampler `s0`; uses `GroupID.xy` directly).
    DirectionalSeparableX,
    /// Directional shadow single-pass (`3e55d5ea47dbcfb1`) and separable Y
    /// (`58eaf4a171102e0a`) filters (`t205@0/52`, `u31@0/60`, `t16@1/0`, `t385@1/1`,
    /// `t366@1/2`, `t368@1/4`, `u44@1/5`, `b0@1/6`, static sampler `s0`; uses
    /// `GroupID.xy` directly and performs the logical 64-lane `u31` bit-14 RMW).
    DirectionalSinglePassY,
    /// Opaque specular reflection spatial filter, standard material (`t90@0/22`,
    /// `t65@0/86`, `b17@0/129`, `t409@1/0`, `t388@1/2`, `t394@1/3`, `t330@1/4`,
    /// `t242@1/5`, `t410@1/6`, `t387@1/8`, `u31@1/9`, `u32@1/10`, static sampler `s0`;
    /// 12 user-data dwords with `USER_GROUP_BASE` at `ud[10]`).
    OpaqueSpecularStd,
}

impl RrBypassKind {
    fn for_hash(hash: &str) -> Option<Self> {
        match hash {
            "04e36794ef6fdf63" | "1963cfb471a3cf19" | "a7ea75e2653e54d1" | "0ea6fac38d096770" => {
                Some(Self::LocalStandardLds)
            }
            "b1eb5db361c10621" | "c07823591d4c66c0" => Some(Self::LocalPoisson),
            "c256ba4a5ae07ebe" => Some(Self::DirectionalSeparableX),
            "3e55d5ea47dbcfb1" | "58eaf4a171102e0a" => Some(Self::DirectionalSinglePassY),
            "63381c3250b287fa" => Some(Self::OpaqueSpecularStd),
            _ => None,
        }
    }

    fn min_user_data_dwords(self) -> u32 {
        match self {
            Self::LocalStandardLds
            | Self::LocalPoisson
            | Self::DirectionalSeparableX
            | Self::DirectionalSinglePassY => 8,
            Self::OpaqueSpecularStd => 12,
        }
    }

    fn group_base_dword(self) -> Option<u32> {
        match self {
            Self::LocalStandardLds | Self::LocalPoisson => Some(7),
            Self::DirectionalSeparableX | Self::DirectionalSinglePassY => None,
            Self::OpaqueSpecularStd => Some(10),
        }
    }

    fn required_table0_slot_entries(self) -> &'static [u32] {
        match self {
            Self::LocalStandardLds | Self::LocalPoisson => &[],
            Self::DirectionalSeparableX => &[52],
            Self::DirectionalSinglePassY => &[52, 60],
            Self::OpaqueSpecularStd => &[86],
        }
    }

    fn required_table1_slot_entries(self) -> &'static [u32] {
        match self {
            Self::LocalStandardLds => &[0, 1, 2, 3],
            Self::LocalPoisson => &[1, 2, 3, 4, 5, 6, 7, 8, 9],
            Self::DirectionalSeparableX => &[1, 2, 5],
            Self::DirectionalSinglePassY => &[1, 2, 4, 5],
            Self::OpaqueSpecularStd => &[0, 2, 3, 4, 5, 6, 8, 9, 10],
        }
    }

    fn requires_static_sampler0(self) -> bool {
        matches!(self, Self::DirectionalSeparableX | Self::DirectionalSinglePassY | Self::OpaqueSpecularStd)
    }
}

fn validate_compute_container(bytes: &[u8]) -> Result<Container<'_>, String> {
    let c = Container::parse(bytes).map_err(|e| format!("a container that does not parse ({e})"))?;
    if c.size != bytes.len() {
        return Err(format!("{} bytes, its container {}", bytes.len(), c.size));
    }
    let part = c.part(FourCC::DXIL).ok_or("a container without a DXIL part")?;
    let program = DxilProgram::parse(part.data).map_err(|e| format!("its DXIL part does not parse: {e}"))?;
    if program.kind != ShaderKind::Compute {
        return Err(format!("a {:?} program, expected Compute", program.kind));
    }
    if c.part(FourCC::RTS0).is_some() {
        return Err("contains an embedded root signature (RTS0)".to_owned());
    }
    Ok(c)
}

/// Loaded one-tap RR-bypass compute shader and its optional primary-contract digest.
pub(crate) struct RrBypass {
    pub(crate) bytes: Vec<u8>,
    /// Expected SHA-256 of the active primary replacement container (`bytes[0..4]`
    /// + zeroed `bytes[4..20]` + `bytes[20..]`) for bypasses whose output encoding
    /// depends on the repository's primary replacement (`RrBypassKind::LocalPoisson`).
    pub(crate) primary_sha256: Option<[u8; 32]>,
}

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

/// SHA-256 of a DXBC container with its 16-byte DXBC digest slot (`bytes[4..20]`)
/// zeroed, matching `apps/larp/build.rs` so the digest is invariant to whether
/// the container was signed by DXC or signed in memory by [`load`].
fn primary_container_sha256(bytes: &[u8]) -> Option<[u8; 32]> {
    if bytes.len() < 20 || &bytes[..4] != b"DXBC" {
        return None;
    }
    Some(sha256(&[&bytes[..4], &[0u8; 16], &bytes[20..]]))
}

fn parse_sha256_hex(text: &str) -> Result<[u8; 32], String> {
    let hex = text.trim();
    if hex.len() != 64 {
        return Err(format!("expected 64 hex chars, got {}", hex.len()));
    }
    let nibble = |b: u8| -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    };
    let mut out = [0u8; 32];
    let bytes = hex.as_bytes();
    for i in 0..32 {
        let (Some(hi), Some(lo)) = (nibble(bytes[i * 2]), nibble(bytes[i * 2 + 1])) else {
            return Err("contains non-hex character".to_owned());
        };
        out[i] = (hi << 4) | lo;
    }
    Ok(out)
}

/// One-tap spatial denoiser bypass bytecode for compute program `hash`
/// (`LARP_RR_BYPASS=1`), loaded from `<shader-replace>/rr_bypass/<hash>.compute.dxil`.
/// Returns `None` with zero filesystem I/O when `LARP_RR_BYPASS` is off, when
/// `hash` is not in the supported bypass set, or when the host descriptor heap
/// does not match the portable 1M layout baked into the shaders.
pub(crate) fn rr_bypass(hash: &str) -> Option<&'static RrBypass> {
    if !crate::rr::bypass_enabled() || RrBypassKind::for_hash(hash).is_none() {
        return None;
    }
    use larp_shader::emit::{heap_view_slot, view_heap_limit, view_title_limit};
    if !portable_heap_active(view_heap_limit(), view_title_limit(), heap_view_slot()) {
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| {
            tracing::warn!(
                "Ray Reconstruction bypass (LARP_RR_BYPASS=1): skipped because host view heap differs from portable 1M layout"
            );
        });
        return None;
    }
    static FILES: OnceLock<HashMap<String, RrBypass>> = OnceLock::new();
    let files = FILES.get_or_init(|| {
        let mut files = HashMap::new();
        let Some(dir) = folder().ok().map(|d| d.join("rr_bypass")).filter(|d| d.is_dir()) else {
            tracing::warn!("Ray Reconstruction bypass (LARP_RR_BYPASS=1): no rr_bypass shader folder found");
            return files;
        };
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some((hash, "compute", ShaderKind::Compute)) = key(&name, ".dxil") else {
                continue;
            };
            let Some(kind) = RrBypassKind::for_hash(&hash) else {
                continue;
            };
            match std::fs::read(entry.path()) {
                Ok(mut bytes) if bytes.len() >= 20 => match validate_compute_container(&bytes) {
                    Ok(_) => {
                        let primary_sha256 = if kind == RrBypassKind::LocalPoisson {
                            let digest_path = dir.join(format!("{hash}.compute.primary.sha256"));
                            match std::fs::read_to_string(&digest_path)
                                .map_err(|e| format!("unreadable ({e})"))
                                .and_then(|text| parse_sha256_hex(&text))
                            {
                                Ok(expected) => Some(expected),
                                Err(why) => {
                                    tracing::warn!(
                                        file = name,
                                        sidecar = %digest_path.display(),
                                        why,
                                        "Ray Reconstruction bypass (LARP_RR_BYPASS=1): missing or invalid primary digest sidecar, left out"
                                    );
                                    continue;
                                }
                            }
                        } else {
                            None
                        };
                        let digest = larp_shader::emit::container_digest(&bytes);
                        bytes[4..20].copy_from_slice(&digest);
                        files.insert(hash, RrBypass { bytes, primary_sha256 });
                    }
                    Err(why) => {
                        tracing::warn!(
                            file = name,
                            why,
                            "Ray Reconstruction bypass (LARP_RR_BYPASS=1): invalid compute container, left out"
                        );
                    }
                },
                _ => tracing::warn!(file = name, "Ray Reconstruction bypass (LARP_RR_BYPASS=1): unreadable container, left out"),
            }
        }
        tracing::info!(folder = %dir.display(), programs = files.len(), "Ray Reconstruction bypass (LARP_RR_BYPASS=1): loaded compute bypass containers");
        files
    });
    files.get(hash)
}

/// The usable files, read by [`open`] at the start.
fn files() -> &'static Replacements {
    FOLDER.get().and_then(|f| f.as_ref().ok()).expect("shader_replace::open succeeded at the start")
}

/// A digest of the replacement files in use: their names, stages and
/// bytes. A replacement's DXIL names its pipeline
/// (`crate::pipeline::blobs::name`) without changing the translator's
/// build, so the pipeline cache's manifest is keyed by this too.
pub(crate) fn fingerprint() -> Option<[u8; 32]> {
    let files = FOLDER.get()?.as_ref().ok()?;
    static FINGERPRINT: OnceLock<[u8; 32]> = OnceLock::new();
    Some(*FINGERPRINT.get_or_init(|| fingerprint_of(files)))
}

fn fingerprint_of(files: &Replacements) -> [u8; 32] {
    let mut hash = blake3::Hasher::new();
    let mut keys: Vec<(&String, &'static str)> = files.keys().map(|(name, stage)| (name, *stage)).collect();
    keys.sort();
    for (name, stage) in keys {
        let Some(file) = files.get(&(name.clone(), stage)) else { continue };
        hash.update(name.as_bytes());
        hash.update(stage.as_bytes());
        hash.update(&(file.unpacked.bytes.len() as u64).to_le_bytes());
        hash.update(&file.unpacked.bytes);
        if let Some(packed) = &file.packed {
            hash.update(b".packed");
            hash.update(&(packed.bytes.len() as u64).to_le_bytes());
            hash.update(&packed.bytes);
        }
        if let Some(unpacked_2m) = &file.unpacked_2m {
            hash.update(b".2m");
            hash.update(&(unpacked_2m.bytes.len() as u64).to_le_bytes());
            hash.update(&unpacked_2m.bytes);
        }
        if let Some(packed_2m) = &file.packed_2m {
            hash.update(b".packed.2m");
            hash.update(&(packed_2m.bytes.len() as u64).to_le_bytes());
            hash.update(&packed_2m.bytes);
        }
        // What its `.views` and `.interface` files declare is part of
        // the host shader too, and so of the pipeline's root signature.
        hash.update(&(file.views.len() as u64).to_le_bytes());
        for view in &file.views {
            hash.update(&[view.k, view.slot]);
            hash.update(&view.dword.to_le_bytes());
            hash.update(&[u8::from(view.positions)]);
        }
        hash.update(&[u8::from(file.heap)]);
        match &file.interface {
            None => {
                hash.update(&[0]);
            }
            Some(interface) => {
                hash.update(&[1]);
                hash.update(&interface.group_base.unwrap_or(u32::MAX).to_le_bytes());
                hash.update(&[u8::from(interface.strides)]);
                hash.update(&(interface.samplers.len() as u64).to_le_bytes());
                for (words, compare) in &interface.samplers {
                    for word in words {
                        hash.update(&word.to_le_bytes());
                    }
                    hash.update(&[u8::from(*compare)]);
                }
            }
        }
    }
    *hash.finalize().as_bytes()
}

/// Candidate `shader-replace` folders relative to the executable's directory:
/// `<exe_dir>/shader-replace` (deployed distribution), `<exe_dir>/../shader-replace`
/// (native Windows Cargo build `target/<profile>/larp.exe`), and
/// `<exe_dir>/../../shader-replace` (cross-compiled `target/<triple>/<profile>/larp.exe`).
fn folder_candidates(exe_dir: &Path) -> Vec<PathBuf> {
    [Some(exe_dir), exe_dir.parent(), exe_dir.parent().and_then(Path::parent)]
        .into_iter()
        .flatten()
        .map(|d| d.join("shader-replace"))
        .collect()
}

/// The replacements' folder: `LARP_SHADER_REPLACE` when set, else the
/// first that exists of [`folder_candidates`].
fn folder() -> Result<PathBuf, String> {
    if let Some(dir) = std::env::var_os("LARP_SHADER_REPLACE") {
        return Ok(PathBuf::from(dir));
    }
    let exe = std::env::current_exe()
        .map_err(|e| format!("no replacement shaders: the executable's folder is not known ({e})"))?;
    let at = exe.parent().unwrap_or(Path::new("."));
    let looked = folder_candidates(at);
    looked.iter().find(|d| d.is_dir()).cloned().ok_or_else(|| {
        let looked: Vec<String> = looked.iter().map(|d| d.display().to_string()).collect();
        format!(
            "no replacement shaders: none of these folders exists: {} (LARP_SHADER_REPLACE=<folder> names another)",
            looked.join(", ")
        )
    })
}

fn parse_sun_supersample(val: &str) -> bool {
    matches!(val.trim().to_ascii_lowercase().as_str(), "1" | "on" | "true" | "yes" | "4x")
}

/// Whether opt-in 4x sun-shadow supersampling (`LARP_SUN_SUPERSAMPLE=1`) is
/// enabled for the twenty `RTShadowTrace32*HQ` compute replacements.
/// Defaults to `false` (zero runtime or VGPR cost when off).
pub(crate) fn sun_supersample_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("LARP_SUN_SUPERSAMPLE").ok().is_some_and(|v| parse_sun_supersample(&v))
    })
}

fn read(dir: &Path) -> Result<Replacements, String> {
    read_with_options(dir, sun_supersample_enabled())
}

fn read_with_options(dir: &Path, sun_supersample: bool) -> Result<Replacements, String> {
    let mut files = Replacements::new();
    let mut refused = 0u64;
    let entries = std::fs::read_dir(dir)
        .map_err(|e| format!("the replacement shaders' folder {} cannot be read: {e}", dir.display()))?;
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file() && p.file_name().and_then(|n| n.to_str()) != Some(".sources.sha256")
        })
        .collect();
    paths.sort();
    let (declarations, paths): (Vec<PathBuf>, Vec<PathBuf>) =
        paths.into_iter().partition(|p| p.extension().is_some_and(|e| e == "views"));
    let (interfaces, paths): (Vec<PathBuf>, Vec<PathBuf>) =
        paths.into_iter().partition(|p| p.extension().is_some_and(|e| e == "interface"));
    // Process primary `.dxil` containers before any `.2m.dxil`, `.packed.dxil`,
    // `.packed.2m.dxil`, `.ss4x.dxil`, or `.ss4x.2m.dxil` siblings.
    let is_variant_name = |name: &str| {
        name.ends_with(".packed.2m.dxil")
            || name.ends_with(".packed.dxil")
            || name.ends_with(".ss4x.2m.dxil")
            || name.ends_with(".ss4x.dxil")
            || name.ends_with(".2m.dxil")
    };
    let (variants, primaries): (Vec<PathBuf>, Vec<PathBuf>) = paths
        .into_iter()
        .partition(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(is_variant_name));
    for path in primaries {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        let loaded = key(name, ".dxil")
            .ok_or_else(|| "expected <16 lower-case hex digits>.<stage>[.packed|.ss4x][.2m].dxil".to_owned())
            .and_then(|(hash, stage, kind)| {
                files.insert((hash, stage), Replacement {
                    unpacked: load(&path, stage, kind)?,
                    packed: None,
                    unpacked_2m: None,
                    packed_2m: None,
                    views: Vec::new(),
                    heap: false,
                    interface: None,
                });
                Ok(())
            });
        if let Err(why) = loaded {
            refused += 1;
            tracing::warn!(file = %path.display(), "shader replacement refused: {why}; the translation is used");
        }
    }
    let mut ss4x_overrides: HashMap<(String, &'static str), (Option<File>, Option<File>)> = HashMap::new();
    for path in variants {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        let (suffix, packed, sun_ss, heap_2m) = if name.ends_with(".packed.2m.dxil") {
            (".packed.2m.dxil", true, false, true)
        } else if name.ends_with(".packed.dxil") {
            (".packed.dxil", true, false, false)
        } else if name.ends_with(".ss4x.2m.dxil") {
            (".ss4x.2m.dxil", false, true, true)
        } else if name.ends_with(".ss4x.dxil") {
            (".ss4x.dxil", false, true, false)
        } else {
            (".2m.dxil", false, false, true)
        };
        if sun_ss && !sun_supersample {
            continue;
        }
        let loaded = key(name, suffix)
            .ok_or_else(|| "expected <16 lower-case hex digits>.<stage>[.packed|.ss4x][.2m].dxil".to_owned())
            .and_then(|(hash, stage, kind)| {
                if packed && kind == ShaderKind::Compute {
                    return Err("only graphics stages have packed variants".to_owned());
                }
                if sun_ss && kind != ShaderKind::Compute {
                    return Err("only compute stages have ss4x variants".to_owned());
                }
                if !files.contains_key(&(hash.clone(), stage)) {
                    return Err("no usable primary .dxil beside the variant".to_owned());
                }
                let file = load(&path, stage, kind)?;
                if sun_ss {
                    let slot = ss4x_overrides.entry((hash, stage)).or_insert((None, None));
                    if heap_2m {
                        slot.1 = Some(file);
                    } else {
                        slot.0 = Some(file);
                    }
                } else {
                    let entry = files.get_mut(&(hash, stage)).expect("checked above");
                    match (packed, heap_2m) {
                        (true, false) => entry.packed = Some(file),
                        (false, true) => entry.unpacked_2m = Some(file),
                        (true, true) => entry.packed_2m = Some(file),
                        (false, false) => unreachable!(),
                    }
                }
                Ok(())
            });
        if let Err(why) = loaded {
            refused += 1;
            tracing::warn!(file = %path.display(), "shader replacement refused: {why}; the translation is used");
        }
    }
    if sun_supersample {
        let (mut count_1m, mut count_2m) = (0usize, 0usize);
        for (key, (s1, s2)) in ss4x_overrides {
            if let Some(entry) = files.get_mut(&key) {
                if let Some(f1) = s1 {
                    entry.unpacked = f1;
                    count_1m += 1;
                    if let Some(f2) = s2 {
                        entry.unpacked_2m = Some(f2);
                        count_2m += 1;
                    } else {
                        // Do not silently mix a 1x 2M variant with a 4x 1M variant.
                        entry.unpacked_2m = None;
                    }
                } else if let Some(f2) = s2 {
                    entry.unpacked_2m = Some(f2);
                    count_2m += 1;
                }
            }
        }
        if count_1m > 0 || count_2m > 0 {
            tracing::info!(
                "LARP_SUN_SUPERSAMPLE=1: activated 4x sun-shadow supersampling on {count_1m} 1M / {count_2m} 2M compute replacement(s)"
            );
        } else {
            tracing::warn!("LARP_SUN_SUPERSAMPLE=1: no .ss4x.dxil sun-shadow variants found in {}", dir.display());
        }
    }
    for path in declarations {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        let declared = key(name, ".views").ok_or_else(|| {
            "not named <16 lower-case hex digits>.<vertex|pixel|compute|mesh>.views".to_owned()
        });
        let declared = declared.and_then(|(hash, stage, _)| {
            let key = (hash, stage);
            if !files.contains_key(&key) {
                return Err(format!(
                    "a declaration of structure views with no usable {}.{}.dxil beside it",
                    key.0, key.1
                ));
            }
            let views = views(&path);
            match views {
                Ok((views, heap)) => {
                    let file = files.get_mut(&key).expect("checked above");
                    file.views = views;
                    file.heap = heap;
                    Ok(())
                }
                Err(why) => {
                    // The container was written to trace these views: without them it is not used.
                    let name = files.remove(&key).map(|f| f.unpacked.path.display().to_string()).unwrap_or_default();
                    Err(format!("{why}; the replacement {name} beside it is not used"))
                }
            }
        });
        if let Err(why) = declared {
            refused += 1;
            tracing::warn!(file = %path.display(), "shader replacement refused: {why}; the translation is used");
        }
    }
    for path in interfaces {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        let declared = key(name, ".interface")
            .ok_or_else(|| "not named <16 lower-case hex digits>.<vertex|pixel|compute|mesh>.interface".to_owned())
            .and_then(|(hash, stage, _)| {
                let key = (hash, stage);
                if !files.contains_key(&key) {
                    return Err(format!("an interface with no usable {}.{}.dxil beside it", key.0, key.1));
                }
                let interface = read_interface(&path)?;
                files.get_mut(&key).expect("checked above").interface = Some(interface);
                Ok(())
            });
        if let Err(why) = declared {
            refused += 1;
            tracing::warn!(file = %path.display(), "shader replacement interface refused: {why}");
        }
    }
    REFUSED.fetch_add(refused, Relaxed);
    tracing::info!(
        folder = %dir.display(),
        usable = files.len(),
        packed = files.values().filter(|f| f.packed.is_some()).count(),
        heap_2m = files.values().filter(|f| f.unpacked_2m.is_some()).count(),
        with_structure_views = files.values().filter(|f| !f.views.is_empty()).count(),
        with_interface = files.values().filter(|f| f.interface.is_some()).count(),
        refused,
        "shader replacements: folder read"
    );
    Ok(files)
}

/// The (hash, stage name, stage) a file of the folder is for, by its name:
/// `<16 lower-case hex digits>.<stage><suffix>`.
fn key(name: &str, suffix: &str) -> Option<(String, &'static str, ShaderKind)> {
    name.strip_suffix(suffix)
        .and_then(|stem| stem.split_once('.'))
        .filter(|(hash, _)| hash.len() == 16 && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
        .and_then(|(hash, stage)| STAGES.iter().find(|s| s.0 == stage).map(|s| (hash.to_owned(), s.0, s.1)))
}

/// The structure views a `.views` file declares: one per line, `<k> <root
/// parameter> <dword>` (decimal; `#` begins a comment), `k` below
/// `RTAS_VIEWS` and each at most once, the dword a multiple of 8 (a view
/// descriptor is 32 bytes), optionally followed by the word `positions`
/// ([`View`]); and a line `heap` for a replacement that also picks
/// structures from the view heap. Whether it has that line.
fn views(path: &Path) -> Result<(Vec<View>, bool), String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("unreadable: {e}"))?;
    let mut views: Vec<View> = Vec::new();
    let mut heap = false;
    for (n, line) in text.lines().enumerate() {
        let line = line.split('#').next().unwrap_or_default().trim();
        if line.is_empty() {
            continue;
        }
        if line == "heap" {
            heap = true;
            continue;
        }
        let bad =
            |what: &str| format!("line {}: {what} (a line is `<k> <root parameter> <dword>` [positions])", n + 1);
        let mut words: Vec<&str> = line.split_whitespace().collect();
        let positions = words.len() == 4 && words[3] == "positions";
        if positions {
            words.pop();
        }
        let words: Vec<u32> = words
            .into_iter()
            .map(str::parse)
            .collect::<Result<_, _>>()
            .map_err(|_| bad("not three decimal numbers"))?;
        let &[k, slot, dword] = words.as_slice() else {
            return Err(bad("not three numbers"));
        };
        if k >= u32::from(RTAS_VIEWS) {
            return Err(bad(&format!("structure view {k}: there are {RTAS_VIEWS} (t{SLOT_RTAS}..)")));
        }
        let slot = u8::try_from(slot).map_err(|_| bad(&format!("root parameter {slot}")))?;
        if dword % 8 != 0 {
            return Err(bad(&format!("dword {dword} is not the start of a descriptor (a multiple of 8)")));
        }
        if views.iter().any(|v| u32::from(v.k) == k) {
            return Err(bad(&format!("structure view {k} declared twice")));
        }
        views.push(View { k: k as u8, slot, dword, positions });
    }
    if views.is_empty() {
        return Err("it declares no structure view".to_owned());
    }
    Ok((views, heap))
}

/// What an `.interface` file declares ([`Interface`]).
fn read_interface(path: &Path) -> Result<Interface, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("unreadable: {e}"))?;
    let mut f = Interface::default();
    for (n, line) in text.lines().enumerate() {
        let line = line.split('#').next().unwrap_or_default().trim();
        if line.is_empty() {
            continue;
        }
        let bad = |what: &str| format!("line {}: {what}", n + 1);
        let words: Vec<&str> = line.split_whitespace().collect();
        match words.as_slice() {
            ["user", index, "group-base"] => {
                let index = index.parse().map_err(|_| bad("not a decimal user-data dword"))?;
                if f.group_base.replace(index).is_some() {
                    return Err(bad("the group base declared twice"));
                }
            }
            ["strides"] => f.strides = true,
            ["sampler", at, w @ ..] if (4..=5).contains(&w.len()) => {
                let at: usize = at.parse().map_err(|_| bad("not a decimal sampler number"))?;
                if at != f.samplers.len() {
                    return Err(bad(&format!("sampler {at} where s{} comes next", f.samplers.len())));
                }
                let compare = match w.get(4) {
                    None => false,
                    Some(&"compare") => true,
                    Some(_) => return Err(bad("the word after the sampler's four is not `compare`")),
                };
                let mut words = [0u32; 4];
                for (k, word) in w[..4].iter().enumerate() {
                    words[k] = u32::from_str_radix(word.trim_start_matches("0x"), 16)
                        .map_err(|_| bad("a sampler word that is not hex"))?;
                }
                f.samplers.push((words, compare));
            }
            _ => {
                return Err(bad(
                    "not `user <index> group-base`, `strides` or `sampler <n> <four hex words> [compare]`",
                ));
            }
        }
    }
    Ok(f)
}

/// Keep the register separate so only mesh linkage can ignore its location.
type PackedSignature = Vec<(SignatureElement, u32)>;

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct SignatureElement {
    stream: u32,
    semantic: String,
    index: u32,
    system_value: u32,
    comp_type: u32,
    mask: u8,
    min_precision: u32,
}

fn interstage_sig_part(stage: &str) -> Option<FourCC> {
    match stage {
        "pixel" => Some(FourCC::ISG1),
        "vertex" | "mesh" => Some(FourCC::OSG1),
        _ => None,
    }
}

/// Empty for an unpacked shader. For packed PS inputs, DXC can also
/// relocate ordinary varyings, even when the packed rows stay put.
fn packed_signature(c: &Container, part_id: FourCC) -> Result<PackedSignature, String> {
    let Some(part) = c.part(part_id) else {
        return Ok(Vec::new());
    };
    let data = part.data;
    let word = |at: usize| {
        data.get(at..at + 4)
            .map(|b| u32::from_le_bytes(b.try_into().expect("4 bytes")))
            .ok_or_else(|| format!("a {part_id} part cut short"))
    };
    let count = word(0)? as usize;
    let base = word(4)? as usize;
    let table_bytes = count
        .checked_mul(32)
        .and_then(|n| base.checked_add(n))
        .ok_or_else(|| format!("a {part_id} part row table overflows"))?;
    if table_bytes > data.len() {
        return Err(format!("a {part_id} part cut short"));
    }
    // A packed uint4 owns a whole allocated row. A register move must
    // never alias another input/output, even one with a different semantic.
    let mut occupied = 0u32;
    let mut packed = 0u32;
    let mut out = Vec::new();
    for i in 0..count {
        let at = base + i * 32;
        let name_off = word(at + 4)? as usize;
        let tail = data
            .get(name_off..)
            .ok_or_else(|| format!("a {part_id} semantic name out of bounds"))?;
        let nul = tail
            .iter()
            .position(|&b| b == 0)
            .ok_or_else(|| format!("a {part_id} semantic name without a NUL terminator"))?;
        let register = word(at + 20)?;
        let bit = 1u32.checked_shl(register).unwrap_or(0);
        let is_packed = tail[..nul].eq_ignore_ascii_case(b"LARP_PACKED");
        if packed & bit != 0 || (is_packed && (bit == 0 || occupied & bit != 0)) {
            return Err(format!("invalid or shared {part_id} LARP_PACKED register {register}"));
        }
        occupied |= bit;
        if is_packed {
            packed |= bit;
        }
        let system_value = word(at + 12)?;
        if is_packed || system_value == 0 {
            let element = SignatureElement {
                stream: word(at)?,
                semantic: std::str::from_utf8(&tail[..nul])
                    .map_err(|_| format!("invalid {part_id} semantic name"))?
                    .to_ascii_uppercase(),
                index: word(at + 8)?,
                system_value,
                comp_type: word(at + 16)?,
                mask: data[at + 24] & 0x0f,
                min_precision: word(at + 28)?,
            };
            out.push((element, register));
        }
    }
    if packed == 0 {
        return Ok(Vec::new());
    }
    out.sort_unstable();
    Ok(out)
}

fn packed_signature_bytes(bytes: &[u8], part_id: FourCC) -> Result<PackedSignature, String> {
    let c = Container::parse(bytes).map_err(|e| format!("container does not parse ({e})"))?;
    packed_signature(&c, part_id)
}

/// Check each variant independently, including its stage and resource declarations.
fn load(path: &Path, stage: &str, kind: ShaderKind) -> Result<File, String> {
    let mut bytes = std::fs::read(path).map_err(|e| format!("unreadable: {e}"))?;
    let c = Container::parse(&bytes).map_err(|e| format!("its container does not parse ({e})"))?;
    if c.size != bytes.len() {
        return Err(format!("{} bytes, its container {}", bytes.len(), c.size));
    }
    let part = c.part(FourCC::DXIL).ok_or("a container without a DXIL part")?;
    let program = DxilProgram::parse(part.data).map_err(|e| format!("its DXIL part does not parse: {e}"))?;
    if program.kind != kind {
        return Err(format!("a {:?} program, named {stage}", program.kind));
    }
    if c.part(FourCC::RTS0).is_some() {
        return Err("it has a root signature of its own (RTS0); the host's is made from the translation".to_owned());
    }
    let bindings = bindings(&c)?;
    let caps = parse_caps(&c)?;
    let packed_sig = match interstage_sig_part(stage) {
        Some(part_id) => packed_signature(&c, part_id)?,
        None => Vec::new(),
    };
    let digest = larp_shader::emit::container_digest(&bytes);
    let digest_set = bytes[4..20] != digest;
    if digest_set {
        bytes[4..20].copy_from_slice(&digest);
    }
    Ok(File { path: path.to_owned(), bytes, digest_set, bindings, packed_sig, caps })
}

const fn valid_wave_lanes(lanes: u32) -> bool {
    lanes >= 4 && lanes <= 128 && lanes.is_power_of_two()
}

/// Extracts required wave size (`PSV0`) and shader feature flags (`SFI0`) from a DXBC container.
/// Rejects malformed `PSV0` runtime-info headers, truncated `SFI0` parts, and invalid wave ranges.
fn parse_caps(c: &Container) -> Result<Caps, String> {
    let psv = c.part(FourCC::PSV0).ok_or("no PSV0 part: its capabilities cannot be checked")?.data;
    let word = |at: usize| {
        psv.get(at..at + 4)
            .map(|b| u32::from_le_bytes(b.try_into().expect("4 bytes")))
            .ok_or_else(|| "a PSV0 part cut short".to_owned())
    };
    let info_size = word(0)? as usize;
    if info_size < 24 || info_size.checked_add(4).is_none_or(|end| end > psv.len()) {
        return Err(format!("invalid PSV0 runtime-info size {info_size}"));
    }
    let min_wave = word(20)?;
    let max_wave = word(24)?;
    let wave_range = if min_wave == 0 && (max_wave == 0 || max_wave == u32::MAX) {
        None
    } else if valid_wave_lanes(min_wave)
        && (max_wave == u32::MAX || (valid_wave_lanes(max_wave) && max_wave >= min_wave))
    {
        Some((min_wave, max_wave))
    } else {
        return Err(format!("invalid PSV0 wave lane range ({min_wave}..={max_wave})"));
    };
    let (wave_ops, native_16bit) = match c.part(FourCC::SFI0) {
        Some(sfi) => {
            if sfi.data.len() < 8 {
                return Err(format!("an SFI0 part cut short ({} bytes)", sfi.data.len()));
            }
            let flags = u64::from_le_bytes(sfi.data[..8].try_into().expect("8 bytes"));
            const SFI_WAVE_OPS: u64 = 1 << 14;
            const SFI_NATIVE_16BIT_OPS: u64 = 1 << 18;
            ((flags & SFI_WAVE_OPS) != 0, (flags & SFI_NATIVE_16BIT_OPS) != 0)
        }
        None => (false, false),
    };
    Ok(Caps { wave_range, wave_ops, native_16bit })
}

/// The resources a container binds by register (`PSV0`: the runtime
/// info's size and the info, the resource count, the record size, the
/// records, each starting type, space, lower and upper register, from
/// version 1 (24-byte records) then the resource kind and flags).
fn bindings(c: &Container) -> Result<Vec<Binding>, String> {
    let psv = c.part(FourCC::PSV0).ok_or("no PSV0 part: its bindings cannot be checked")?.data;
    let word = |at: usize| {
        psv.get(at..at + 4)
            .map(|b| u32::from_le_bytes(b.try_into().expect("4 bytes")))
            .ok_or_else(|| "a PSV0 part cut short".to_owned())
    };
    let info = word(0)? as usize;
    let count = word(4 + info)? as usize;
    if count == 0 {
        return Ok(Vec::new());
    }
    let stride = word(8 + info)? as usize;
    if stride < 16 {
        return Err(format!("PSV0 resource records of {stride} bytes"));
    }
    (0..count)
        .map(|i| {
            let at = 12 + info + i * stride;
            Ok(Binding {
                kind: word(at)?,
                space: word(at + 4)?,
                lower: word(at + 8)?,
                upper: word(at + 12)?,
                structure: stride >= 24 && word(at + 16)? == KIND_STRUCTURE,
            })
        })
        .collect()
}

/// Whether a second version (`second`, [`second`]) fits where the first
/// (`first`, the translation's code) is bound: the same resources by register
/// and the same thread-group size (`PSV0`), so the root signature and the
/// bind plan made for the first serve it and a dispatch's groups cover the
/// same threads. Why not, where not.
pub(crate) fn second_fits(first: &[u8], second: &[u8]) -> Result<(), String> {
    let read = |bytes: &[u8]| -> Result<(Vec<Binding>, [u32; 3]), String> {
        let c = Container::parse(bytes).map_err(|e| format!("a container that does not parse ({e})"))?;
        let mut bindings = bindings(&c)?;
        bindings.sort_unstable();
        // The runtime info's thread-group size (version 2 on: 48 bytes and
        // more, the size at its byte 36).
        let psv = c.part(FourCC::PSV0).ok_or("no PSV0 part")?.data;
        let word = |at: usize| psv.get(at..at + 4).map(|b| u32::from_le_bytes(b.try_into().expect("4 bytes")));
        let threads = match word(0) {
            Some(info) if info >= 48 => [word(40), word(44), word(48)],
            _ => return Err("a PSV0 runtime info without a thread-group size (before version 2)".to_owned()),
        };
        match threads {
            [Some(x), Some(y), Some(z)] => Ok((bindings, [x, y, z])),
            _ => Err("a PSV0 part cut short".to_owned()),
        }
    };
    let (first, second) = (read(first).map_err(|e| format!("the first version: {e}"))?, read(second)?);
    if first.1 != second.1 {
        return Err(format!("groups of {:?} threads, the first's {:?}", second.1, first.1));
    }
    if first.0 != second.0 {
        return Err(format!("binds {:?}, the first {:?}", second.0, first.0));
    }
    Ok(())
}

/// Whether an RR-bypass compute shader (`bypass`) for `hash` is compatible
/// with `first` (the primary container), `host` (the host root signature
/// interface), `replaced` (whether the primary shader came from
/// `shaders/replace/`), and `has_ab_second` (whether `LARP_SHADER_AB` bound a
/// second compute pipeline that can alternate on bypass-inactive frames):
/// supported bypass hash, no active `LARP_SHADER_AB` secondary, matching
/// primary output contract (`LocalPoisson` requires `replaced == true` and an
/// exact `primary_sha256` match against `first`), not `LARP_WAVE_PARTS`-split,
/// valid compute DXIL container with no embedded root signature (`RTS0`),
/// matching non-zero total threads per group (`PSV0`, allowing `[64, 1, 1]`
/// flattened translations and `[8, 8, 1]` native groups to share
/// `SV_GroupID`/`SV_GroupIndex` one-tap bypasses), exact per-family ABI
/// (`ud[4]` table 0, `ud[5]` table 1, family-specific `USER_GROUP_BASE` and
/// static sampler `s0`, `SLOT_TABLES` + `SLOT_SHIFTS`, no `table_cbvs`, and
/// required table-0/table-1 `slot_views` entries or `EVERY_ENTRY`), and every
/// root resource binding declared by `host`.
pub(crate) fn rr_bypass_fits(
    hash: &str,
    first: &[u8],
    bypass: &RrBypass,
    host: &HostShader,
    replaced: bool,
    has_ab_second: bool,
) -> Result<(), String> {
    let Some(kind) = RrBypassKind::for_hash(hash) else {
        return Err(format!("program {hash} is not in the supported RR-bypass set"));
    };
    if has_ab_second {
        return Err("LARP_SHADER_AB second version is active on this program".to_owned());
    }
    if kind == RrBypassKind::LocalPoisson {
        if !replaced {
            return Err(
                "local Poisson RR bypass requires the linear-visibility primary replacement to be active".to_owned(),
            );
        }
        let Some(expected) = bypass.primary_sha256 else {
            return Err("local Poisson RR bypass is missing its expected primary replacement digest".to_owned());
        };
        let Some(actual) = primary_container_sha256(first) else {
            return Err("the primary container is too short or lacks a DXBC header".to_owned());
        };
        if actual != expected {
            return Err(
                "the active primary replacement does not match the expected linear-visibility build".to_owned(),
            );
        }
    } else if replaced {
        return Err(format!(
            "program {hash} uses a primary replacement whose output contract is unverified for RR bypass"
        ));
    }
    if host.user_data.iter().any(|u| u.root == RootType::Other(larp_shader::emit::USER_WAVE_PART)) {
        return Err("the translation runs per console wave (LARP_WAVE_PARTS)".to_owned());
    }
    if !host.table_cbvs.is_empty() {
        return Err("host interface binds table CBVs incompatible with one-tap bypass".to_owned());
    }
    let min_ud = kind.min_user_data_dwords();
    if host.user_data_dwords() < min_ud {
        return Err(format!("host declares only {} user-data dwords (need >= {min_ud})", host.user_data_dwords()));
    }
    let ud_at = |index: u32| host.user_data.iter().find(|u| u.index == index);
    let Some(t0) = ud_at(4).filter(|u| u.root == RootType::Table && u.dword == 0) else {
        return Err("user-data dword 4 is not table 0".to_owned());
    };
    let Some(t1) = ud_at(5).filter(|u| u.root == RootType::Table && u.dword == 0) else {
        return Err("user-data dword 5 is not table 1".to_owned());
    };
    if t0.slot == t1.slot {
        return Err("user-data dwords 4 and 5 alias the same table slot".to_owned());
    }
    match kind.group_base_dword() {
        Some(base_dw) => {
            if ud_at(base_dw).filter(|u| u.root == RootType::Other(USER_GROUP_BASE) && u.dword == 0).is_none() {
                return Err(format!("user-data dword {base_dw} is not USER_GROUP_BASE"));
            }
        }
        None => {
            if host.user_data.iter().any(|u| u.root == RootType::Other(USER_GROUP_BASE)) {
                return Err("host interface expects USER_GROUP_BASE on a GroupID.xy RR bypass".to_owned());
            }
        }
    }
    if kind.requires_static_sampler0() {
        if host.static_samplers.len() != 1 {
            return Err(format!(
                "host interface declares {} static samplers (need exactly 1 unambiguous non-comparison s0)",
                host.static_samplers.len()
            ));
        }
        // D3D12_FILTER reduction type occupies bits 7..=8: 0 = standard, 1 = comparison,
        // 2 = minimum, 3 = maximum (`emit/mod.rs` ORs 0x80 for comparison samplers).
        if ((host.static_samplers[0].filter >> 7) & 3) != 0 {
            return Err(format!(
                "static sampler s0 is not a standard non-comparison sampler (filter 0x{:x})",
                host.static_samplers[0].filter
            ));
        }
    }
    if !host.root_srvs.contains(&SLOT_TABLES) || !host.root_srvs.contains(&SLOT_SHIFTS) {
        return Err("host interface lacks SLOT_TABLES or SLOT_SHIFTS root SRV".to_owned());
    }
    let check_table_slots = |table_label: &str, slot: u8, required: &[u32]| -> Result<(), String> {
        if required.is_empty() || host.slot_views.contains(&(slot, larp_shader::emit::EVERY_ENTRY)) {
            return Ok(());
        }
        if !required.iter().all(|&entry| host.slot_views.contains(&(slot, entry))) {
            return Err(format!("{table_label} (slot {slot}) entries {required:?} are not guaranteed slot-only"));
        }
        Ok(())
    };
    check_table_slots("table 0", t0.slot, kind.required_table0_slot_entries())?;
    check_table_slots("table 1", t1.slot, kind.required_table1_slot_entries())?;
    let threads_of = |c: &Container| -> Result<[u32; 3], String> {
        let psv = c.part(FourCC::PSV0).ok_or("no PSV0 part")?.data;
        let word = |at: usize| psv.get(at..at + 4).map(|b| u32::from_le_bytes(b.try_into().expect("4 bytes")));
        let threads = match word(0) {
            Some(info) if info >= 48 => [word(40), word(44), word(48)],
            _ => return Err("a PSV0 runtime info without a thread-group size (before version 2)".to_owned()),
        };
        match threads {
            [Some(x), Some(y), Some(z)] => Ok([x, y, z]),
            _ => Err("a PSV0 part cut short".to_owned()),
        }
    };
    let group_size = |t: [u32; 3]| -> Option<u32> {
        t[0].checked_mul(t[1])?.checked_mul(t[2]).filter(|&n| n > 0)
    };
    let c_first = Container::parse(first).map_err(|e| format!("the first version: a container that does not parse ({e})"))?;
    let c_second = validate_compute_container(&bypass.bytes)?;
    let t_first = threads_of(&c_first).map_err(|e| format!("the first version: {e}"))?;
    let t_second = threads_of(&c_second)?;
    let (Some(n_first), Some(n_second)) = (group_size(t_first), group_size(t_second)) else {
        return Err(format!("invalid thread-group size {t_second:?} vs {t_first:?}"));
    };
    if n_first != n_second {
        return Err(format!("groups of {t_second:?} ({n_second}) threads, the first's {t_first:?} ({n_first})"));
    }
    let second_bindings = bindings(&c_second)?;
    for b in &second_bindings {
        if b.upper < b.lower || b.upper - b.lower >= 256 {
            return Err(format!("unbounded binding kind {} space {} from {}..={}", b.kind, b.space, b.lower, b.upper));
        }
        for reg in b.lower..=b.upper {
            if !declared(host, b, reg) {
                return Err(format!(
                    "binds undeclared kind {} register {} space {} (interface: {})",
                    b.kind,
                    reg,
                    b.space,
                    interface(host)
                ));
            }
        }
    }
    Ok(())
}

/// Whether the host's root signature declares register `register` of
/// binding `b`'s kind for a stage translated as `host`
/// (`pipeline::host::HostPipeline::new`): user data as root constants at
/// `b0 space0`, root views at `b/t/u<root parameter> space1` (SRVs and UAVs
/// are raw views or, the layer's own, root descriptors), immediate samplers
/// at `s<n> space0`. A structure binds only at a host structure's slot
/// (`t<SLOT_RTAS + k>`), and nothing else does.
fn declared(host: &HostShader, b: &Binding, register: u32) -> bool {
    let root = |slots: &[u8]| b.space == ROOT_CBV_SPACE && u8::try_from(register).is_ok_and(|r| slots.contains(&r));
    match b.kind {
        2 => {
            (b.space == USER_DATA_SPACE && register == 0 && host.user_data_dwords() > 0) || root(&host.root_cbvs)
        }
        4 => root(&host.root_srvs) && u8::try_from(register).is_ok_and(is_rtas_slot) == b.structure,
        7 => root(&host.root_uavs),
        1 => b.space == SAMPLER_SPACE && (register as usize) < host.static_samplers.len(),
        _ => false,
    }
}

/// What the host declares for a stage translated as `host`, for the log.
fn interface(host: &HostShader) -> String {
    let slots = |s: &[u8]| s.iter().map(u8::to_string).collect::<Vec<_>>().join(",");
    let user = host
        .user_data
        .iter()
        .map(|u| format!("{}:{}/{:?}/{}", u.index, u.slot, u.root, u.dword))
        .collect::<Vec<_>>()
        .join(" ");
    let (structures, raw): (Vec<u8>, Vec<u8>) = host.root_srvs.iter().partition(|&&s| is_rtas_slot(s));
    format!(
        "user data b0 space0 {} dwords [dword:root parameter/type/dword {user}]; root CBVs b space1 [{}]; raw SRVs t \
         space1 [{}]; structures t space1 [{}]; raw UAVs u space1 [{}]; immediate samplers s0..s{} space0",
        host.user_data_dwords(),
        slots(&host.root_cbvs),
        slots(&raw),
        slots(&structures),
        slots(&host.root_uavs),
        host.static_samplers.len() as i64 - 1,
    )
}

/// The declared structure views, for the log: `t<slot>=<root parameter>/<dword>`, and
/// `+positions` for one declared with them.
fn views_text(views: &[View]) -> String {
    if views.is_empty() {
        return "none declared".to_owned();
    }
    let positions = |v: &View| {
        if v.positions {
            format!("+positions(u{},u{})", crate::rt::SLOT_INSTANCES + v.k, crate::rt::SLOT_POOL)
        } else {
            String::new()
        }
    };
    views
        .iter()
        .map(|v| format!("t{}={}/{}{}", SLOT_RTAS + v.k, v.slot, v.dword, positions(v)))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Whether a container binds the positions' pool (`u<SLOT_POOL> space1`).
fn reads_positions(file: &File) -> bool {
    file.bindings.iter().any(|b| {
        b.kind == 7 && b.space == ROOT_CBV_SPACE && (b.lower..=b.upper).contains(&u32::from(crate::rt::SLOT_POOL))
    })
}

/// vkd3d-proton's hash of a shader (`vkd3d_shader_hash`, FNV-1 over the
/// bytes): the name of its dumps (`VKD3D_SHADER_DUMP_PATH`).
fn fnv1(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| h.wrapping_mul(0x0000_0100_0000_01b3) ^ u64::from(b))
}

/// `host` with the structure views `views` declared as the translation of a
/// substituted walk declares them (`emit::sites`): root SRV `SLOT_RTAS + k`,
/// and a user-data dword of kind `USER_RTAS + k` naming the view's table and
/// dword, at the first dword after the translation's last (so the root
/// constants, `user_data_dwords`, cover it). A view the translation already
/// declares must be declared at the same place; why not otherwise.
fn with_views(host: &HostShader, views: &[View]) -> Result<HostShader, String> {
    let mut with = host.clone();
    for v in views {
        let root = RootType::Other(USER_RTAS + u32::from(v.k));
        if let Some(u) = host.user_data.iter().find(|u| u.root == root) {
            if (u.slot, u.dword) != (v.slot, v.dword) {
                return Err(format!(
                    "it declares structure view {} at root parameter {} dword {}, the translation at root parameter {} \
                     dword {}",
                    v.k, v.slot, v.dword, u.slot, u.dword
                ));
            }
        } else {
            let index = with.user_data.iter().map(|u| u.index + 1).max().unwrap_or(0);
            with.user_data.push(UserData { index, slot: v.slot, root, dword: v.dword });
        }
        let slot = SLOT_RTAS + v.k;
        if !with.root_srvs.contains(&slot) {
            with.root_srvs.push(slot);
        }
        if v.positions {
            for slot in [crate::rt::SLOT_INSTANCES + v.k, crate::rt::SLOT_POOL, SLOT_RT_COUNTS] {
                if !with.root_uavs.contains(&slot) {
                    with.root_uavs.push(slot);
                }
            }
        }
    }
    Ok(with)
}

// Actual device wave capabilities from `D3D12_OPTIONS1`. Defaults to unsupported
// when unknown so wave-dependent replacements stay off until confirmed.
static WAVE_OPS: AtomicBool = AtomicBool::new(false);
static WAVE_MIN: AtomicU32 = AtomicU32::new(0);
static WAVE_MAX: AtomicU32 = AtomicU32::new(0);

/// Records the host D3D12 device's wave operations support and lane-count range.
pub fn set_wave_support(wave_ops: bool, min_lanes: u32, max_lanes: u32) {
    WAVE_OPS.store(wave_ops, Relaxed);
    WAVE_MIN.store(min_lanes, Relaxed);
    WAVE_MAX.store(max_lanes, Relaxed);
}

/// Whether the host D3D12 device reported `D3D12_OPTIONS4.Native16BitShaderOpsSupported`.
/// Defaults to `false` when unknown/unqueried so replacements requiring native 16-bit
/// ops preserve the translated shader unless capability is explicitly confirmed.
static NATIVE_16BIT_OPS: AtomicBool = AtomicBool::new(false);

/// Records whether the host D3D12 device supports native 16-bit shader ops.
pub fn set_native_16bit_ops(supported: bool) {
    NATIVE_16BIT_OPS.store(supported, Relaxed);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum HeapLayout {
    Portable1M,
    Uncapped2M,
    Other,
}

fn active_heap_layout(view_heap_limit: u32, view_title_limit: u32, heap_view_slot: u32) -> HeapLayout {
    match (view_heap_limit, view_title_limit, heap_view_slot) {
        (999_999, 606_782, 606_783) => HeapLayout::Portable1M,
        (2_097_151, 1_703_934, 1_703_935) => HeapLayout::Uncapped2M,
        _ => HeapLayout::Other,
    }
}

fn portable_heap_active(view_heap_limit: u32, view_title_limit: u32, heap_view_slot: u32) -> bool {
    active_heap_layout(view_heap_limit, view_title_limit, heap_view_slot) == HeapLayout::Portable1M
}

fn current_heap_layout() -> HeapLayout {
    use larp_shader::emit::{heap_view_slot, view_heap_limit, view_title_limit};
    active_heap_layout(view_heap_limit(), view_title_limit(), heap_view_slot())
}

fn caps_incompatibility(
    caps: Caps,
    host_wave_ops: bool,
    host_wave_min: u32,
    host_wave_max: u32,
    host_native16: bool,
) -> Option<&'static str> {
    if caps.native_16bit && !host_native16 {
        return Some("host device does not support native 16-bit shader operations");
    }
    if caps.wave_ops && !host_wave_ops {
        return Some("host device does not support wave operations");
    }
    if let Some((req_min, req_max)) = caps.wave_range {
        let supported = host_wave_ops
            && host_wave_min > 0
            && host_wave_max >= host_wave_min
            && req_min <= host_wave_max
            && host_wave_min <= req_max;
        if !supported {
            return Some("host device does not support shader's required wave size");
        }
    }
    None
}

fn host_caps_incompatibility(caps: Caps) -> Option<&'static str> {
    caps_incompatibility(
        caps,
        WAVE_OPS.load(Relaxed),
        WAVE_MIN.load(Relaxed),
        WAVE_MAX.load(Relaxed),
        NATIVE_16BIT_OPS.load(Relaxed),
    )
}

pub struct Selected<'a> {
    file: &'a File,
    /// This pixel shader's input registers require a mesh producer.
    pub mesh_only: bool,
}

impl Selected<'_> {
    pub fn path(&self) -> &Path {
        &self.file.path
    }
}

impl Replacement {
    fn select(&self, stage: &str, dxil: &[u8], packed_enabled: bool, layout: HeapLayout) -> Result<Selected<'_>, String> {
        let (unpacked, packed_variant) = match layout {
            HeapLayout::Portable1M => (&self.unpacked, self.packed.as_ref()),
            HeapLayout::Uncapped2M => (
                self.unpacked_2m
                    .as_ref()
                    .ok_or_else(|| "no 2M view-heap (.2m.dxil) variant for uncapped 2M host heap".to_owned())?,
                self.packed_2m.as_ref(),
            ),
            HeapLayout::Other => {
                return Err("host view heap differs from portable 1M and uncapped 2M layouts".to_owned());
            }
        };
        let primary = Selected { file: unpacked, mesh_only: false };
        let Some(part) = interstage_sig_part(stage) else { return Ok(primary) };
        let translated = if dxil.is_empty() {
            Vec::new() // No translation (.interface). There is no packed ABI to match.
        } else {
            packed_signature_bytes(dxil, part)?
        };
        let file = if translated.is_empty() {
            unpacked
        } else {
            if !packed_enabled {
                return Err(format!("{part} has LARP_PACKED rows with LARP_PACKED_HALVES disabled"));
            }
            packed_variant.ok_or_else(|| match layout {
                HeapLayout::Portable1M => format!("{part} needs a .packed.dxil variant"),
                HeapLayout::Uncapped2M => format!("{part} needs a .packed.2m.dxil variant"),
                HeapLayout::Other => unreachable!(),
            })?
        };
        if translated == file.packed_sig {
            return Ok(Selected { file, mesh_only: false });
        }
        // D3D12 Mesh Shader, Signature Linkage: MS -> PS links by semantic,
        // not packed location. vkd3d_validate_mesh_shader_io_signatures checks
        // type, component count and precision. Its traditional counterpart
        // also checks the register. A cached PS can serve BOTH pipelines, so
        // remember a register move for the vertex path in HostPipeline.
        let moved = matches!(stage, "mesh" | "pixel")
            && translated.len() == file.packed_sig.len()
            && translated.iter().zip(&file.packed_sig).all(|(a, b)| a.0 == b.0);
        if moved {
            return Ok(Selected { file, mesh_only: stage == "pixel" });
        }
        Err(format!(
            "{}: {part} packed signature elements {:?} do not match the translation's {translated:?}",
            file.path.display(), file.packed_sig
        ))
    }
}

/// Puts the replacement for program `hash` of `stage`, if the folder has a
/// usable one, in place of `host`'s code, with the structure views it
/// declares added to the interface. Returns the file and its linkage restriction.
pub fn apply(hash: &str, stage: &str, host: &mut HostShader) -> Option<Selected<'static>> {
    let entry = file(hash, stage)?;
    // A translation run once per console wave of its group (`LARP_WAVE_PARTS`): the file is no
    // edit of that code (the host would run it as many times, on rows it does not take).
    if host.user_data.iter().any(|u| u.root == RootType::Other(larp_shader::emit::USER_WAVE_PART)) {
        REFUSED.fetch_add(1, Relaxed);
        tracing::warn!(
            hash,
            stage,
            file = %entry.unpacked.path.display(),
            "shader replacement refused: the translation runs once per console wave of its group \
             (LARP_WAVE_PARTS); the translation is used"
        );
        return None;
    }
    let Selected { file, mesh_only } =
        match entry.select(stage, &host.dxil, larp_shader::emit::packed_halves(), current_heap_layout()) {
            Ok(selected) => selected,
            Err(why) => {
                REFUSED.fetch_add(1, Relaxed);
                tracing::warn!(hash, stage, "shader replacement refused: {why}; the translation is used");
                return None;
            }
        };
    if let Some(reason) = host_caps_incompatibility(file.caps) {
        REFUSED.fetch_add(1, Relaxed);
        tracing::info!(
            hash,
            stage,
            file = %file.path.display(),
            reason,
            "shader replacement skipped, the translation is used"
        );
        return None;
    }
    let mut with = match with_views(host, &entry.views) {
        Ok(with) => with,
        Err(why) => {
            REFUSED.fetch_add(1, Relaxed);
            tracing::warn!(
                hash,
                stage,
                file = %file.path.display(),
                "shader replacement refused: {why}; the translation is used"
            );
            return None;
        }
    };
    // This replacement reserves two otherwise unused user words for the
    // live scene tonemapper controls. Never overwrite a title binding.
    if hash == "7c649c422f6208e4" && stage == "pixel" {
        if with.user_data.iter().any(|u| u.index < 2) {
            REFUSED.fetch_add(1, Relaxed);
            tracing::warn!(
                hash,
                stage,
                file = %file.path.display(),
                "shader replacement refused: reserved scene HDR user words 0..2 are occupied; the translation is used"
            );
            return None;
        }
        for index in 0..2 {
            with.user_data.push(UserData {
                index,
                slot: 0,
                root: RootType::Other(crate::hdr::USER_SCENE_HDR),
                dword: index,
            });
        }
    }
    if matches!((hash, stage), ("731a39171b568298" | "2c2075d881142585", "compute")) {
        if with.user_data.iter().any(|u| u.index == 0) {
            REFUSED.fetch_add(1, Relaxed);
            tracing::warn!(
                hash,
                stage,
                file = %file.path.display(),
                "shader replacement refused: heat haze user word 0 is occupied; the translation is used"
            );
            return None;
        }
        with.user_data.push(UserData {
            index: 0,
            slot: 0,
            root: RootType::Other(crate::heat_haze::USER_HEAT_HAZE),
            dword: 0,
        });
    }
    let undeclared = file.bindings.iter().find_map(|b| {
        let unbounded = b.upper < b.lower || b.upper - b.lower >= 256;
        (unbounded || (b.lower..=b.upper).any(|r| !declared(&with, b, r))).then_some(b)
    });
    if let Some(b) = undeclared {
        REFUSED.fetch_add(1, Relaxed);
        tracing::warn!(
            hash,
            stage,
            file = %file.path.display(),
            "shader replacement refused: it binds {b}, which the host does not declare for this program (it \
             declares: {}); the translation is used",
            interface(&with)
        );
        return None;
    }
    *host = with;
    host.dxil = file.bytes.clone();
    // The replacement's own code says how it reads its views: no place is
    // shown an unsigned twin for it (`crate::halves`).
    host.half_views.clear();
    host.half_accesses = 0;
    // And it takes every entry of its tables as a view's slot alone: none
    // is named by its bytes' place for it
    // (`larp_shader::emit::BYTES_IN_HEAP`).
    host.slot_views = host
        .user_data
        .iter()
        .filter(|u| u.root == RootType::Table)
        .map(|u| (u.slot, larp_shader::emit::EVERY_ENTRY))
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    // (nor are the translation's meetings its)
    host.lds_meetings = [0; 2];
    REPLACED.fetch_add(1, Relaxed);
    if entry.heap {
        let mut heap = HEAP.lock().unwrap_or_else(|e| e.into_inner());
        if !heap.iter().any(|h| h == hash) {
            heap.push(hash.to_owned());
        }
    }
    tracing::info!(
        hash,
        stage,
        file = %file.path.display(),
        size = file.bytes.len(),
        mesh_only,
        blake3 = %&blake3::hash(&file.bytes).to_hex()[..16],
        vkd3d_hash = format_args!("{:016x}", fnv1(&file.bytes)),
        digest = if file.digest_set { "set (the file's did not match)" } else { "kept" },
        structure_views = %views_text(&entry.views),
        heap_structures = entry.heap,
        positions = if reads_positions(file) { "read" } else { "not read" },
        interface = %interface(host),
        "shader replaced"
    );
    Some(Selected { file, mesh_only })
}

/// Program `hash` of `stage` does not translate: said if the folder has a
/// replacement for it, which then is not used.
pub fn untranslated(hash: &str, stage: &str) {
    let Some(file) = file(hash, stage) else {
        return;
    };
    if file.interface.is_some() {
        // Its interface from the layout was refused: said there.
        return;
    }
    UNTRANSLATED.fetch_add(1, Relaxed);
    tracing::warn!(
        hash,
        stage,
        file = %file.unpacked.path.display(),
        "shader replacement not used: the program does not translate, and its binding interface comes from the \
         translation"
    );
}

/// For program `hash` of `stage`, which does not translate, the interface
/// its replacement's `.interface` file asks for, if the folder has both: what
/// [`apply`] then puts the replacement in. Made from the console layout
/// `native`, as the translation binds the same parameters:
/// - user data for each `Constants` and `Table` parameter: dword `d` of the
///   parameter at index `user_data + d` (a parameter's ranges share it);
/// - the table lists `t<SLOT_TABLES>` when a table holds views;
/// - root descriptors (`Descriptor` parameters) as root views `b`, `t` or
///   `u<root parameter> space1` by the kind the used-resource list gives (a
///   root UAV gets no bias dword: the replacement reads it from its start);
/// - what the file adds ([`Interface`]).
///
/// A program with a spilled user-data table is refused (its parameters'
/// dwords are not where the layout says), as is a layout parameter of another
/// kind.
pub fn without_translation(hash: &str, stage: &str, native: &NativeProgram) -> Option<HostShader> {
    let file = file(hash, stage)?;
    let f = file.interface.as_ref()?;
    let refuse = |why: String| {
        REFUSED.fetch_add(1, Relaxed);
        tracing::warn!(hash, stage, file = %file.unpacked.path.display(), "shader replacement refused: {why}");
        None
    };
    if larp_shader::spill::is_spilled(native) {
        return refuse("the program does not translate and has a spilled user-data table".to_owned());
    }
    let mut host = HostShader {
        stage: native.stage,
        dxil: Vec::new(),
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
        constant_reads: Vec::new(),
        table_cbvs: Vec::new(),
        slot_views: Vec::new(),
    };
    for p in &native.layout {
        match p.root {
            RootType::Constants | RootType::Table => {
                for dword in 0..p.sgprs.max(1) {
                    let index = u32::from(p.user_data) + dword;
                    if !host.user_data.iter().any(|u| u.index == index) {
                        host.user_data.push(UserData { index, slot: p.slot, root: p.root, dword });
                    }
                }
            }
            RootType::Descriptor => {
                let kinds: Vec<ResourceType> =
                    native.used.iter().filter(|u| u.slot == p.slot && u.root == p.root).map(|u| u.kind).collect();
                let list = match kinds.first() {
                    Some(ResourceType::Cbv) => &mut host.root_cbvs,
                    Some(ResourceType::Srv) => &mut host.root_srvs,
                    Some(ResourceType::Uav) => &mut host.root_uavs,
                    _ => return refuse(format!("root descriptor parameter {} is read as {kinds:?}", p.slot)),
                };
                if !list.contains(&p.slot) {
                    list.push(p.slot);
                }
            }
            RootType::ImmediateSampler | RootType::ResourceHeap | RootType::SamplerHeap => {}
            RootType::Other(n) => return refuse(format!("a layout parameter of kind {n}")),
        }
    }
    let views_in_tables =
        native.used.iter().any(|u| u.root == RootType::Table && !matches!(u.kind, ResourceType::Sampler));
    if views_in_tables {
        host.root_srvs.push(SLOT_TABLES);
    }
    if f.strides {
        host.root_srvs.push(SLOT_STRIDES);
    }
    // The bytes each raw buffer view of the heap begins early by, as the
    // translation binds them for a program that reads views from tables or
    // the heap.
    if views_in_tables || f.strides {
        host.root_srvs.push(SLOT_SHIFTS);
    }
    if let Some(index) = f.group_base {
        if host.user_data.iter().any(|u| u.index == index) {
            return refuse(format!("user-data dword {index} is the layout's and the group base's"));
        }
        host.user_data.push(UserData { index, slot: 0, root: RootType::Other(USER_GROUP_BASE), dword: 0 });
    }
    for &(words, compare) in &f.samplers {
        let mut s = StaticSampler::from_words(words);
        if compare {
            s.filter |= 0x80;
        }
        host.samplers.push(words);
        host.static_samplers.push(s);
    }
    host.user_data.sort_by_key(|u| u.index);
    WITHOUT.fetch_add(1, Relaxed);
    tracing::debug!(
        hash,
        stage,
        file = %file.unpacked.path.display(),
        interface = %interface(&host),
        "shader replacement: the program does not translate, the replacement's interface is made from the console \
         layout and its .interface file"
    );
    Some(host)
}

/// Whether the replacement in use for program `hash` picks structures from
/// the view heap (its `.views` file's `heap` line).
pub fn heap_structures(hash: &str) -> bool {
    HEAP.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|h| h == hash)
}

/// Programs replaced, files refused and files for programs that do not
/// translate (and have no interface of their own), since the start.
pub fn counts() -> [u64; 3] {
    [REPLACED.load(Relaxed), REFUSED.load(Relaxed), UNTRANSLATED.load(Relaxed)]
}

/// The diagnostics report's line.
#[cfg(feature = "diagnostics")]
pub(crate) fn report() {
    let [replaced, refused, untranslated] = counts();
    let without_translation = WITHOUT.load(Relaxed);
    tracing::debug!(
        replaced,
        without_translation,
        refused,
        untranslated,
        "shader replacements since the start: programs replaced, of which without a translation (an interface \
         from the layout), files refused (when the folder was read or at the program's first use), files for \
         programs that do not translate"
    );
}

#[cfg(test)]
pub(crate) mod tests {
    use super::{
        Caps, FourCC, HeapLayout, SignatureElement, active_heap_layout, caps_incompatibility, folder_candidates,
        interstage_sig_part, load_second_dir, packed_signature_bytes, parse_caps, portable_heap_active, select_second,
    };

    pub(crate) fn make_dxbc(parts: &[(FourCC, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"DXBC");
        out.extend_from_slice(&[0u8; 16]); // digest
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        let size_pos = out.len();
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&(parts.len() as u32).to_le_bytes());
        let offsets_pos = out.len();
        out.resize(offsets_pos + 4 * parts.len(), 0);
        for (i, (fourcc, data)) in parts.iter().enumerate() {
            let off = out.len() as u32;
            out[offsets_pos + 4 * i..offsets_pos + 4 * i + 4].copy_from_slice(&off.to_le_bytes());
            out.extend_from_slice(&fourcc.0);
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(data);
        }
        let total = out.len() as u32;
        out[size_pos..size_pos + 4].copy_from_slice(&total.to_le_bytes());
        out
    }

    pub(crate) fn make_sig_part(rows: &[(&str, u32, u32, u32, u32, u8)]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&(rows.len() as u32).to_le_bytes());
        out.extend_from_slice(&8u32.to_le_bytes());
        let mut names = Vec::new();
        let names_base = 8 + 32 * rows.len();
        for &(name, index, sysval, comp, reg, mask) in rows {
            let name_off = (names_base + names.len()) as u32;
            names.extend_from_slice(name.as_bytes());
            names.push(0);
            for w in [0u32, name_off, index, sysval, comp, reg] {
                out.extend_from_slice(&w.to_le_bytes());
            }
            out.extend_from_slice(&[mask, mask, 0, 0]);
            out.extend_from_slice(&0u32.to_le_bytes());
        }
        out.extend_from_slice(&names);
        out
    }

    fn make_dxil_part(kind_raw: u16) -> Vec<u8> {
        let mut dxil = Vec::with_capacity(28);
        dxil.extend_from_slice(&((u32::from(kind_raw) << 16) | 0x66u32).to_le_bytes());
        dxil.extend_from_slice(&7u32.to_le_bytes());
        dxil.extend_from_slice(b"DXIL");
        dxil.extend_from_slice(&0x0001_0006u32.to_le_bytes());
        dxil.extend_from_slice(&16u32.to_le_bytes());
        dxil.extend_from_slice(&4u32.to_le_bytes());
        dxil.extend_from_slice(b"BC\xc0\xde");
        dxil
    }

    fn make_psv_part(min_wave: u32, max_wave: u32) -> Vec<u8> {
        let mut psv = vec![0u8; 32];
        psv[0..4].copy_from_slice(&24u32.to_le_bytes()); // PSVRuntimeInfo0 size = 24
        psv[20..24].copy_from_slice(&min_wave.to_le_bytes());
        psv[24..28].copy_from_slice(&max_wave.to_le_bytes());
        // resource_count = 0 at offset 4 + 24 = 28
        psv
    }

    fn graphics_dxbc(kind: u16, sig: &[u8]) -> Vec<u8> {
        let part = if kind == 0 { FourCC::ISG1 } else { FourCC::OSG1 };
        make_dxbc(&[(FourCC::DXIL, &make_dxil_part(kind)), (FourCC::PSV0, &make_psv_part(0, u32::MAX)), (part, sig)])
    }

    #[test]
    fn packed_siblings_load_share_sidecars_and_affect_fingerprint() {
        use std::fs;
        let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("larp-packed-{}-{nonce}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let hash = "1234567890abcdef";
        let plain = make_sig_part(&[]);
        let packed = make_sig_part(&[("LARP_PACKED", 3, 0, 1, 3, 15)]);
        for (stage, kind) in [("pixel", 0), ("vertex", 1), ("mesh", 13)] {
            let path = dir.join(format!("{hash}.{stage}.dxil"));
            fs::write(&path, graphics_dxbc(kind, &plain)).unwrap();
            fs::write(path.with_extension("2m.dxil"), graphics_dxbc(kind, &plain)).unwrap();
            fs::write(path.with_extension("packed.dxil"), graphics_dxbc(kind, &packed)).unwrap();
            fs::write(path.with_extension("packed.2m.dxil"), graphics_dxbc(kind, &packed)).unwrap();
            fs::write(path.with_extension("views"), "0 1 24\nheap").unwrap();
            fs::write(path.with_extension("interface"), "strides").unwrap();
        }
        let files = super::read(&dir).unwrap();
        assert_eq!(files.len(), 3);
        for ((_, stage), entry) in &files {
            assert!(entry.heap && entry.views.len() == 1 && entry.interface.as_ref().unwrap().strides);
            let variant = entry.packed.as_ref().unwrap();
            let variant_2m = entry.unpacked_2m.as_ref().unwrap();
            let packed_2m = entry.packed_2m.as_ref().unwrap();
            assert_eq!(variant.packed_sig.len(), 1);
            assert_eq!(packed_2m.packed_sig.len(), 1);
            assert!(entry.unpacked.packed_sig.is_empty());
            assert!(variant_2m.packed_sig.is_empty());
            for enabled in [false, true] {
                let plain = entry.select(stage, &entry.unpacked.bytes, enabled, HeapLayout::Portable1M).unwrap();
                assert_eq!(plain.file.path, entry.unpacked.path);
                let plain_2m = entry.select(stage, &entry.unpacked.bytes, enabled, HeapLayout::Uncapped2M).unwrap();
                assert_eq!(plain_2m.file.path, variant_2m.path);
            }
            assert_eq!(
                entry.select(stage, &[], true, HeapLayout::Portable1M).unwrap().file.path,
                entry.unpacked.path
            );
            assert_eq!(
                entry.select(stage, &[], true, HeapLayout::Uncapped2M).unwrap().file.path,
                variant_2m.path
            );
            assert!(entry.select(stage, &[], true, HeapLayout::Other).is_err());
            let selected = entry.select(stage, &variant.bytes, true, HeapLayout::Portable1M).unwrap();
            assert_eq!(selected.file.path, variant.path);
            assert!(!selected.mesh_only);
            let selected_2m = entry.select(stage, &variant.bytes, true, HeapLayout::Uncapped2M).unwrap();
            assert_eq!(selected_2m.file.path, packed_2m.path);
            assert!(!selected_2m.mesh_only);
            assert!(entry.select(stage, &variant.bytes, false, HeapLayout::Portable1M).is_err());
            assert!(entry.select(stage, &variant.bytes, false, HeapLayout::Uncapped2M).is_err());
        }
        let before = super::fingerprint_of(&files);
        let path_2m = dir.join(format!("{hash}.pixel.2m.dxil"));
        fs::remove_file(&path_2m).unwrap();
        let without_2m = super::read(&dir).unwrap();
        assert_ne!(before, super::fingerprint_of(&without_2m));
        let key = (hash.to_owned(), "pixel");
        assert!(without_2m[&key].select("pixel", &graphics_dxbc(0, &plain), false, HeapLayout::Uncapped2M).is_err());
        assert!(without_2m[&key].select("pixel", &graphics_dxbc(0, &plain), false, HeapLayout::Portable1M).is_ok());
        let path = dir.join(format!("{hash}.pixel.packed.dxil"));
        let changed = make_sig_part(&[("larp_packed", 3, 0, 1, 3, 15)]);
        fs::write(&path, graphics_dxbc(0, &changed)).unwrap();
        let after = super::fingerprint_of(&super::read(&dir).unwrap());
        assert_ne!(before, after);
        fs::remove_file(&path).unwrap();
        let without = super::read(&dir).unwrap();
        assert_ne!(after, super::fingerprint_of(&without));
        assert!(without[&key].select("pixel", &graphics_dxbc(0, &packed), true, HeapLayout::Portable1M).is_err());
        // A wrong-stage packed file cannot displace the valid primary.
        fs::write(&path, graphics_dxbc(1, &packed)).unwrap();
        assert_eq!(super::fingerprint_of(&super::read(&dir).unwrap()), super::fingerprint_of(&without));
        fs::remove_file(dir.join(format!("{hash}.pixel.dxil"))).unwrap();
        fs::write(&path, graphics_dxbc(0, &packed)).unwrap();
        assert!(!super::read(&dir).unwrap().contains_key(&key));
        fs::remove_dir_all(dir).unwrap();
    }

    fn signature_file(sig: &[u8]) -> super::File {
        let bytes = graphics_dxbc(0, sig);
        super::File {
            path: "fixture".into(),
            packed_sig: packed_signature_bytes(&bytes, FourCC::ISG1).unwrap(),
            bytes,
            digest_set: false,
            bindings: Vec::new(),
            caps: Caps::default(),
        }
    }

    fn replacement(sig: &[u8]) -> super::Replacement {
        super::Replacement {
            unpacked: signature_file(&make_sig_part(&[])),
            packed: Some(signature_file(sig)),
            unpacked_2m: None,
            packed_2m: None,
            views: Vec::new(),
            heap: false,
            interface: None,
        }
    }

    #[test]
    fn packed_pixel_with_only_texcoord_relocated_is_mesh_only() {
        let packed = ("LARP_PACKED", 3, 0, 1, 3, 15);
        let ps = graphics_dxbc(0, &make_sig_part(&[
            ("SV_Position", 0, 1, 3, 0, 15), packed, ("TEXCOORD", 0, 0, 3, 1, 3),
        ]));
        let variant = |name, register| make_sig_part(&[(name, 0, 0, 3, register, 3), packed]);
        let same = replacement(&variant("texcoord", 1));
        assert!(!same.select("pixel", &ps, true, HeapLayout::Portable1M).unwrap().mesh_only);
        let moved = variant("TEXCOORD", 2);
        assert!(replacement(&moved).select("pixel", &ps, true, HeapLayout::Portable1M).unwrap().mesh_only);
        assert!(replacement(&variant("COLOR", 1)).select("pixel", &ps, true, HeapLayout::Portable1M).is_err());
        assert!(replacement(&make_sig_part(&[packed])).select("pixel", &ps, true, HeapLayout::Portable1M).is_err());
        for off in [0, 8, 12, 16, 24, 28] {
            let mut changed = moved.clone();
            changed[8 + off] ^= 1;
            assert!(replacement(&changed).select("pixel", &ps, true, HeapLayout::Portable1M).is_err(), "row offset {off}");
        }
    }

    #[test]
    fn packed_vertex_with_only_texcoord_relocated_is_refused() {
        let packed = ("LARP_PACKED", 3, 0, 1, 3, 15);
        let vs_sig = make_sig_part(&[
            ("SV_Position", 0, 1, 3, 0, 15), packed, ("TEXCOORD", 0, 0, 3, 1, 3),
        ]);
        let vs = graphics_dxbc(1, &vs_sig);
        let ms = graphics_dxbc(13, &vs_sig);
        let osg_replacement = |sig: &[u8]| {
            let bytes = graphics_dxbc(1, sig);
            super::Replacement {
                unpacked: signature_file(&make_sig_part(&[])),
                packed: Some(super::File {
                    path: "vs-fixture".into(),
                    packed_sig: packed_signature_bytes(&bytes, FourCC::OSG1).unwrap(),
                    bytes,
                    digest_set: false,
                    bindings: Vec::new(),
                    caps: Caps::default(),
                }),
                unpacked_2m: None,
                packed_2m: None,
                views: Vec::new(),
                heap: false,
                interface: None,
            }
        };
        let variant = |name, register| make_sig_part(&[(name, 0, 0, 3, register, 3), packed]);
        let same = osg_replacement(&variant("texcoord", 1));
        assert!(!same.select("vertex", &vs, true, HeapLayout::Portable1M).unwrap().mesh_only);
        // Moving TEXCOORD0 from register 1 to 2 while keeping LARP_PACKED3 at 3 must fail vertex
        // selection (vertex links by register) while still passing mesh selection (mesh links by semantic).
        let moved = variant("TEXCOORD", 2);
        assert!(osg_replacement(&moved).select("vertex", &vs, true, HeapLayout::Portable1M).is_err());
        assert!(!osg_replacement(&moved).select("mesh", &ms, true, HeapLayout::Portable1M).unwrap().mesh_only);
        assert!(osg_replacement(&variant("COLOR", 1)).select("vertex", &vs, true, HeapLayout::Portable1M).is_err());
        assert!(osg_replacement(&variant("COLOR", 1)).select("mesh", &ms, true, HeapLayout::Portable1M).is_err());
        assert!(osg_replacement(&make_sig_part(&[packed])).select("vertex", &vs, true, HeapLayout::Portable1M).is_err());
    }

    #[test]
    fn only_mesh_links_allow_packed_register_moves_and_all_other_fields_must_match() {
        let sig = make_sig_part(&[("LARP_PACKED", 3, 0, 1, 3, 15)]);
        let mut entry = replacement(&sig);
        let ps = graphics_dxbc(0, &sig);
        let ms = graphics_dxbc(13, &sig);
        let vs = graphics_dxbc(1, &sig);
        let moved = make_sig_part(&[("LARP_PACKED", 3, 0, 1, 0, 15)]);
        entry.packed = Some(signature_file(&moved));
        assert!(entry.select("pixel", &ps, true, HeapLayout::Portable1M).unwrap().mesh_only);
        assert!(entry.select("mesh", &ms, true, HeapLayout::Portable1M).is_ok());
        assert!(entry.select("vertex", &vs, true, HeapLayout::Portable1M).is_err());
        // Stream, semantic index, system value, component type, mask, minimum precision.
        for off in [0, 8, 12, 16, 24, 28] {
            let mut changed = moved.clone();
            changed[8 + off] ^= 1;
            entry.packed = Some(signature_file(&changed));
            assert!(entry.select("pixel", &ps, true, HeapLayout::Portable1M).is_err(), "row offset {off}");
            assert!(entry.select("mesh", &ms, true, HeapLayout::Portable1M).is_err(), "row offset {off}");
        }
        entry.packed = Some(signature_file(&make_sig_part(&[])));
        assert!(entry.select("pixel", &ps, true, HeapLayout::Portable1M).is_err());
        assert!(entry.select("pixel", b"malformed", true, HeapLayout::Portable1M).is_err());
        let overlap = make_sig_part(&[("TEXCOORD", 0, 0, 3, 0, 3), ("LARP_PACKED", 3, 0, 1, 0, 15)]);
        let invalid = make_sig_part(&[("LARP_PACKED", 3, 0, 1, u32::MAX, 15)]);
        for bad in [overlap, invalid] {
            assert!(packed_signature_bytes(&graphics_dxbc(0, &bad), FourCC::ISG1).is_err());
        }
    }

    #[test]
    fn interstage_part_maps_graphics_stages_only() {
        assert_eq!(interstage_sig_part("pixel"), Some(FourCC::ISG1));
        assert_eq!(interstage_sig_part("vertex"), Some(FourCC::OSG1));
        assert_eq!(interstage_sig_part("mesh"), Some(FourCC::OSG1));
        assert_eq!(interstage_sig_part("compute"), None);
    }

    #[test]
    fn packed_signature_extracts_sorted_case_insensitive_rows() {
        let unpacked = make_dxbc(&[(
            FourCC::ISG1,
            &make_sig_part(&[("SV_Position", 0, 1, 3, 0, 0x0f), ("TEXCOORD", 0, 0, 3, 1, 0x03)]),
        )]);
        assert!(packed_signature_bytes(&unpacked, FourCC::ISG1).unwrap().is_empty());

        let packed_a = make_dxbc(&[(
            FourCC::ISG1,
            &make_sig_part(&[
                ("SV_Position", 0, 1, 3, 0, 0x0f),
                ("LARP_PACKED", 3, 0, 1, 3, 0x0f),
                ("LARP_PACKED", 1, 0, 1, 1, 0x0f),
            ]),
        )]);
        let packed_b = make_dxbc(&[(
            FourCC::ISG1,
            &make_sig_part(&[
                ("larp_packed", 1, 0, 1, 1, 0x0f),
                ("SV_Position", 0, 1, 3, 0, 0x0f),
                ("LARP_PACKED", 3, 0, 1, 3, 0x0f),
            ]),
        )]);
        let rows_a = packed_signature_bytes(&packed_a, FourCC::ISG1).unwrap();
        let rows_b = packed_signature_bytes(&packed_b, FourCC::ISG1).unwrap();
        assert_eq!(rows_a, rows_b);
        let element = |index| SignatureElement {
            stream: 0,
            semantic: "LARP_PACKED".into(),
            index,
            system_value: 0,
            comp_type: 1,
            mask: 0x0f,
            min_precision: 0,
        };
        assert_eq!(rows_a, vec![(element(1), 1), (element(3), 3)]);
        // Unpacked replacement vs packed translation must disagree.
        assert_ne!(rows_a, packed_signature_bytes(&unpacked, FourCC::ISG1).unwrap());
    }

    #[test]
    fn packed_signature_rejects_truncated_and_unterminated_parts() {
        let trunc = make_dxbc(&[(FourCC::ISG1, &[1, 0, 0, 0, 8, 0, 0, 0])]);
        assert!(packed_signature_bytes(&trunc, FourCC::ISG1).is_err());

        let mut unterminated = make_sig_part(&[("LARP_PACKED", 1, 0, 1, 1, 0x0f)]);
        unterminated.pop(); // strip trailing NUL
        let bad = make_dxbc(&[(FourCC::ISG1, &unterminated)]);
        assert!(packed_signature_bytes(&bad, FourCC::ISG1).is_err());

        // Missing part yields empty list (e.g., shader without inputs).
        let no_sig = make_dxbc(&[]);
        assert!(packed_signature_bytes(&no_sig, FourCC::ISG1).unwrap().is_empty());
    }

    #[test]
    fn heap_layout_and_dxil_caps_gate_replacements_automatically() {
        assert_eq!(active_heap_layout(999_999, 606_782, 606_783), HeapLayout::Portable1M);
        assert_eq!(active_heap_layout(2_097_151, 1_703_934, 1_703_935), HeapLayout::Uncapped2M);
        assert_eq!(active_heap_layout(0, 0, 1), HeapLayout::Other);
        assert_eq!(active_heap_layout(2_097_151, 606_782, 1_703_935), HeapLayout::Other);
        assert_eq!(active_heap_layout(999_999, 1_703_934, 606_783), HeapLayout::Other);
        assert_eq!(active_heap_layout(999_999, 606_782, 1_703_935), HeapLayout::Other);
        assert!(portable_heap_active(999_999, 606_782, 606_783));
        assert!(!portable_heap_active(2_097_151, 1_703_934, 1_703_935));

        let make_psv_wave = |min_wave: u32, max_wave: u32| {
            let mut psv = vec![0u8; 56];
            psv[0..4].copy_from_slice(&48u32.to_le_bytes());
            psv[20..24].copy_from_slice(&min_wave.to_le_bytes());
            psv[24..28].copy_from_slice(&max_wave.to_le_bytes());
            psv
        };
        let cs = make_dxil_part(5);

        // Plain shader: no wave size constraint, no wave ops, no native 16-bit ops.
        let plain_bytes = make_dxbc(&[
            (FourCC::DXIL, &cs),
            (FourCC::PSV0, &make_psv_wave(0, u32::MAX)),
            (FourCC::SFI0, &0u64.to_le_bytes()),
        ]);
        let plain_caps = parse_caps(&super::Container::parse(&plain_bytes).unwrap()).unwrap();
        assert_eq!(plain_caps, Caps { wave_range: None, wave_ops: false, native_16bit: false });
        assert_eq!(caps_incompatibility(plain_caps, false, 0, 0, false), None);

        // [WaveSize(32)] + WaveOps: accepted on NVIDIA (32..=32) and AMD RDNA (32..=64), rejected on Wave64-only or unknown.
        let w32_bytes = make_dxbc(&[
            (FourCC::DXIL, &cs),
            (FourCC::PSV0, &make_psv_wave(32, 32)),
            (FourCC::SFI0, &(1u64 << 14).to_le_bytes()),
        ]);
        let w32_caps = parse_caps(&super::Container::parse(&w32_bytes).unwrap()).unwrap();
        assert_eq!(w32_caps, Caps { wave_range: Some((32, 32)), wave_ops: true, native_16bit: false });
        assert_eq!(caps_incompatibility(w32_caps, true, 32, 32, false), None);
        assert_eq!(caps_incompatibility(w32_caps, true, 32, 64, false), None);
        assert!(caps_incompatibility(w32_caps, true, 64, 64, false).is_some());
        assert!(caps_incompatibility(w32_caps, false, 32, 32, false).is_some());
        assert!(caps_incompatibility(w32_caps, true, 0, 0, false).is_some());

        // Native 16-bit shader ops (SFI0 bit 18).
        let f16_bytes = make_dxbc(&[
            (FourCC::DXIL, &cs),
            (FourCC::PSV0, &make_psv_wave(0, u32::MAX)),
            (FourCC::SFI0, &(1u64 << 18).to_le_bytes()),
        ]);
        let f16_caps = parse_caps(&super::Container::parse(&f16_bytes).unwrap()).unwrap();
        assert_eq!(f16_caps, Caps { wave_range: None, wave_ops: false, native_16bit: true });
        assert_eq!(caps_incompatibility(f16_caps, false, 0, 0, true), None);
        assert!(caps_incompatibility(f16_caps, true, 32, 64, false).is_some());

        // Malformed PSV0 runtime-info size (<24), truncated SFI0, and invalid/inverted wave ranges are rejected.
        let short_psv = make_dxbc(&[(FourCC::DXIL, &cs), (FourCC::PSV0, &[0; 8])]);
        assert!(parse_caps(&super::Container::parse(&short_psv).unwrap()).is_err());

        let trunc_sfi = make_dxbc(&[
            (FourCC::DXIL, &cs),
            (FourCC::PSV0, &make_psv_wave(0, u32::MAX)),
            (FourCC::SFI0, &[0; 4]),
        ]);
        assert!(parse_caps(&super::Container::parse(&trunc_sfi).unwrap()).is_err());

        for bad_range in [(64, 32), (0, 32), (32, 0), (48, 48), (32, 48), (1, 1), (2, 2), (256, 256)] {
            let bad = make_dxbc(&[(FourCC::DXIL, &cs), (FourCC::PSV0, &make_psv_wave(bad_range.0, bad_range.1))]);
            assert!(
                parse_caps(&super::Container::parse(&bad).unwrap()).is_err(),
                "expected error for wave range {bad_range:?}"
            );
        }

        // Folder discovery covers deployed, native Windows (target/<profile>), and cross-compiled layouts.
        let native_exe_dir = std::path::Path::new("repo").join("target").join("release");
        let native_cands = folder_candidates(&native_exe_dir);
        assert_eq!(
            native_cands,
            vec![
                native_exe_dir.join("shader-replace"),
                std::path::Path::new("repo").join("target").join("shader-replace"),
                std::path::Path::new("repo").join("shader-replace"),
            ]
        );
        let cross_exe_dir = std::path::Path::new("repo")
            .join("target")
            .join("x86_64-pc-windows-msvc")
            .join("release");
        let cross_cands = folder_candidates(&cross_exe_dir);
        assert_eq!(
            cross_cands[2],
            std::path::Path::new("repo").join("target").join("shader-replace")
        );

        // LARP_SHADER_AB (second) loads both 1M and 2M variants, rejects malformed/wrong-stage/RTS0
        // containers, and never serves 1M bytecode on a 2M heap or vice versa.
        let no_dxil = make_dxbc(&[(FourCC::PSV0, &make_psv_wave(32, 32))]);
        let pixel_stage = make_dxbc(&[(FourCC::DXIL, &make_dxil_part(0)), (FourCC::PSV0, &make_psv_wave(32, 32))]);
        let with_rts0 = make_dxbc(&[
            (FourCC::DXIL, &cs),
            (FourCC::PSV0, &make_psv_wave(32, 32)),
            (FourCC::RTS0, &[0u8; 24]),
        ]);
        let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let ab_dir = std::env::temp_dir().join(format!("larp-ab-{}-{nonce}", std::process::id()));
        std::fs::create_dir(&ab_dir).unwrap();
        std::fs::write(ab_dir.join("1111111111111111.compute.dxil"), &w32_bytes).unwrap();
        std::fs::write(ab_dir.join("1111111111111111.compute.2m.dxil"), &plain_bytes).unwrap();
        std::fs::write(ab_dir.join("2222222222222222.compute.dxil"), &short_psv).unwrap();
        std::fs::write(ab_dir.join("3333333333333333.compute.dxil"), &no_dxil).unwrap();
        std::fs::write(ab_dir.join("4444444444444444.compute.dxil"), &pixel_stage).unwrap();
        std::fs::write(ab_dir.join("5555555555555555.compute.dxil"), &with_rts0).unwrap();
        let loaded = load_second_dir(Some(&ab_dir));
        assert_eq!(select_second(&loaded, "1111111111111111", HeapLayout::Portable1M).unwrap().1, w32_caps);
        assert_eq!(select_second(&loaded, "1111111111111111", HeapLayout::Uncapped2M).unwrap().1, plain_caps);
        assert!(select_second(&loaded, "1111111111111111", HeapLayout::Other).is_none());
        for bad_hash in ["2222222222222222", "3333333333333333", "4444444444444444", "5555555555555555"] {
            assert!(
                select_second(&loaded, bad_hash, HeapLayout::Portable1M).is_none(),
                "expected invalid A/B shader {bad_hash} to be rejected"
            );
        }
        std::fs::remove_dir_all(&ab_dir).unwrap();

        // Heat-haze tile mapping (derived from SV_GroupIndex `gi` in both modes):
        // verify exact bijection over 8x8 and quad-local layout under both contiguous waves
        // and non-contiguous alternating-quad wave assignments.
        let quad_orders: [[u32; 16]; 2] = [
            [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
            [0, 2, 4, 6, 8, 10, 12, 14, 1, 3, 5, 7, 9, 11, 13, 15],
        ];
        let enhanced_from_gi = |gi: u32| {
            let q_idx = gi >> 2;
            (((q_idx & 3) << 1) | (gi & 1), ((q_idx >> 2) << 1) | ((gi >> 1) & 1))
        };
        let legacy_from_gi = |gi: u32| (gi & 7, (gi >> 3) & 7);
        for order in quad_orders {
            let mut seen_enh = [[false; 8]; 8];
            let mut seen_leg = [[false; 8]; 8];
            for wave in 0..2 {
                let mut wave_enh = [(0u32, 0u32); 32];
                let mut wave_leg = [(0u32, 0u32); 32];
                for q_slot in 0..8 {
                    let q_id = order[wave * 8 + q_slot];
                    for k in 0..4u32 {
                        let gi = q_id * 4 + k;
                        let (ex, ey) = enhanced_from_gi(gi);
                        assert!(!seen_enh[ey as usize][ex as usize], "duplicate enhanced pixel ({ex},{ey})");
                        seen_enh[ey as usize][ex as usize] = true;
                        wave_enh[q_slot * 4 + k as usize] = (ex, ey);

                        let (lx, ly) = legacy_from_gi(gi);
                        assert!(!seen_leg[ly as usize][lx as usize], "duplicate legacy pixel ({lx},{ly})");
                        seen_leg[ly as usize][lx as usize] = true;
                        wave_leg[q_slot * 4 + k as usize] = (lx, ly);
                    }
                }
                for q in (0..32).step_by(4) {
                    let (ex, ey) = wave_enh[q];
                    assert_eq!(wave_enh[q + 1], (ex + 1, ey));
                    assert_eq!(wave_enh[q + 2], (ex, ey + 1));
                    assert_eq!(wave_enh[q + 3], (ex + 1, ey + 1));

                    let (lx, ly) = wave_leg[q];
                    assert_eq!(wave_leg[q + 1], (lx + 1, ly));
                    assert_eq!(wave_leg[q + 2], (lx + 2, ly));
                    assert_eq!(wave_leg[q + 3], (lx + 3, ly));
                }
            }
            assert!(seen_enh.iter().flatten().all(|&p| p));
            assert!(seen_leg.iter().flatten().all(|&p| p));
        }
    }

    #[test]
    fn sha256_and_primary_container_digest_match_nist_vectors_and_ignore_dxbc_digest_slot() {
        use super::{parse_sha256_hex, primary_container_sha256, sha256};

        let empty = parse_sha256_hex("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855").unwrap();
        assert_eq!(sha256(&[]), empty);
        assert_eq!(sha256(&[b""]), empty);

        let abc = parse_sha256_hex("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad").unwrap();
        assert_eq!(sha256(&[b"abc"]), abc);
        assert_eq!(sha256(&[b"a", b"bc"]), abc);

        // Two-block NIST vector ("abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq", 56 bytes -> 2 blocks).
        let two_block =
            parse_sha256_hex("248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1").unwrap();
        assert_eq!(sha256(&[b"abcdbcdecdefdefgefghfghighij", b"hijkijkljklmklmnlmnomnopnopq"]), two_block);

        assert!(parse_sha256_hex("short").is_err());
        assert!(parse_sha256_hex(&"g".repeat(64)).is_err());

        // Changing bytes[4..20] (the DXBC digest field signed by load()) does not change primary_container_sha256;
        // changing any byte in bytes[20..] does.
        let mut unsigned = make_dxbc(&[(FourCC::DXIL, b"DXIL_PAYLOAD_A")]);
        let mut signed = unsigned.clone();
        signed[4..20].fill(0xA5);
        assert_eq!(primary_container_sha256(&unsigned), primary_container_sha256(&signed));
        unsigned[20] ^= 0x01;
        assert_ne!(primary_container_sha256(&unsigned), primary_container_sha256(&signed));
        assert!(primary_container_sha256(b"short").is_none());
    }

    #[test]
    fn rr_bypass_fits_checks_abi_stage_threadgroup_rts0_and_declared_subset() {
        use super::{HostShader, RrBypass, SAMPLER_SPACE, USER_GROUP_BASE, primary_container_sha256, rr_bypass_fits};
        use larp_shader::HwStage;
        use larp_shader::emit::{
            EVERY_ENTRY, ROOT_CBV_SPACE, SLOT_SHIFTS, SLOT_TABLES, StaticSampler, USER_DATA_SPACE, UserData,
        };
        use larp_shader::native::RootType;

        fn make_compute_psv(threads: [u32; 3], binds: &[(u32, u32, u32, u32)]) -> Vec<u8> {
            // PSV0 v2: 4-byte info_size (=48) followed by 48 bytes of PSVRuntimeInfo2
            // (threads at byte offsets 40, 44, 48), then resource_count at byte 52 (=4+48)
            // and 16-byte resource records (kind, space, lower, upper).
            let mut psv = Vec::new();
            psv.extend_from_slice(&48u32.to_le_bytes()); // offset 0
            psv.resize(40, 0);
            for t in threads {
                psv.extend_from_slice(&t.to_le_bytes()); // offsets 40, 44, 48
            }
            psv.extend_from_slice(&(binds.len() as u32).to_le_bytes()); // offset 52
            if !binds.is_empty() {
                psv.extend_from_slice(&16u32.to_le_bytes());
                for &(kind, space, lower, upper) in binds {
                    psv.extend_from_slice(&kind.to_le_bytes());
                    psv.extend_from_slice(&space.to_le_bytes());
                    psv.extend_from_slice(&lower.to_le_bytes());
                    psv.extend_from_slice(&upper.to_le_bytes());
                }
            }
            psv
        }

        let cs_dxil = make_dxil_part(5); // ShaderKind::Compute
        let ps_dxil = make_dxil_part(0); // ShaderKind::Pixel

        let host = HostShader {
            stage: HwStage::Cs,
            dxil: Vec::new(),
            user_data: vec![
                UserData { index: 4, slot: 0, root: RootType::Table, dword: 0 },
                UserData { index: 5, slot: 1, root: RootType::Table, dword: 0 },
                UserData { index: 7, slot: 0, root: RootType::Other(USER_GROUP_BASE), dword: 0 },
            ],
            samplers: vec![[0; 4]],
            static_samplers: vec![StaticSampler::from_words([0; 4])],
            root_cbvs: vec![],
            root_srvs: vec![SLOT_TABLES, SLOT_SHIFTS],
            root_uavs: vec![],
            root_indexed_views: vec![],
            half_views: vec![],
            half_accesses: 0,
            lds_meetings: [0, 0],
            constant_reads: vec![],
            table_cbvs: vec![],
            slot_views: vec![(1, 0), (1, 1), (1, 2), (1, 3)],
        };
        let first_psv = make_compute_psv(
            [64, 1, 1],
            &[
                (2, USER_DATA_SPACE, 0, 0),
                (4, ROOT_CBV_SPACE, u32::from(SLOT_TABLES), u32::from(SLOT_TABLES)),
                (4, ROOT_CBV_SPACE, u32::from(SLOT_SHIFTS), u32::from(SLOT_SHIFTS)),
                (1, SAMPLER_SPACE, 0, 0),
            ],
        );
        let first = make_dxbc(&[(FourCC::DXIL, &cs_dxil), (FourCC::PSV0, &first_psv)]);
        let first_digest = primary_container_sha256(&first).expect("valid DXBC");

        let std_hash = "04e36794ef6fdf63";
        let poisson_wide = "b1eb5db361c10621";
        let poisson_packed = "c07823591d4c66c0";

        let make_bypass = |bytes: Vec<u8>, primary_sha256: Option<[u8; 32]>| RrBypass { bytes, primary_sha256 };

        // Subset without sampler s0 is accepted for Tier-1 standard/LDS.
        let subset_psv = make_compute_psv(
            [64, 1, 1],
            &[
                (2, USER_DATA_SPACE, 0, 0),
                (4, ROOT_CBV_SPACE, u32::from(SLOT_TABLES), u32::from(SLOT_TABLES)),
                (4, ROOT_CBV_SPACE, u32::from(SLOT_SHIFTS), u32::from(SLOT_SHIFTS)),
            ],
        );
        let subset_bytes = make_dxbc(&[(FourCC::DXIL, &cs_dxil), (FourCC::PSV0, &subset_psv)]);
        let subset = make_bypass(subset_bytes.clone(), None);
        let poisson_bypass = make_bypass(subset_bytes.clone(), Some(first_digest));
        assert_eq!(rr_bypass_fits(std_hash, &first, &subset, &host, false, false), Ok(()));

        // Active LARP_SHADER_AB secondary disables RR bypass to avoid alternating incompatible encodings.
        assert!(rr_bypass_fits(std_hash, &first, &subset, &host, false, true).is_err());

        // Unknown hash is rejected.
        assert!(rr_bypass_fits("deadbeefdeadbeef", &first, &subset, &host, true, false).is_err());

        // EVERY_ENTRY on table 1 is also accepted.
        let mut every_host = host.clone();
        every_host.slot_views = vec![(1, EVERY_ENTRY)];
        assert_eq!(rr_bypass_fits(std_hash, &first, &subset, &every_host, false, false), Ok(()));

        // Tier-2 Poisson (both full-width and packed) requires active replacement, matching primary digest,
        // no LARP_SHADER_AB secondary, and table-1 entries 1..=9 (or EVERY_ENTRY).
        for poisson_hash in [poisson_wide, poisson_packed] {
            assert!(rr_bypass_fits(poisson_hash, &first, &poisson_bypass, &every_host, false, false).is_err());
            assert!(rr_bypass_fits(poisson_hash, &first, &subset, &every_host, true, false).is_err());
            assert!(rr_bypass_fits(poisson_hash, &first, &poisson_bypass, &every_host, true, true).is_err());
            assert_eq!(rr_bypass_fits(poisson_hash, &first, &poisson_bypass, &every_host, true, false), Ok(()));

            // Signing bytes[4..20] in memory (as shader_replace::load does) still matches the expected digest.
            let mut signed_first = first.clone();
            signed_first[4..20].fill(0x5A);
            assert_eq!(rr_bypass_fits(poisson_hash, &signed_first, &poisson_bypass, &every_host, true, false), Ok(()));

            // ABI-compatible custom primary with different DXIL body is rejected by primary digest check.
            let mut custom_dxil = cs_dxil.clone();
            *custom_dxil.last_mut().unwrap() ^= 0xFF;
            let custom_first = make_dxbc(&[(FourCC::DXIL, &custom_dxil), (FourCC::PSV0, &first_psv)]);
            assert!(rr_bypass_fits(poisson_hash, &custom_first, &poisson_bypass, &every_host, true, false).is_err());

            let mut poisson_host = host.clone();
            poisson_host.slot_views = (1u32..=9).map(|e| (1, e)).collect();
            assert_eq!(rr_bypass_fits(poisson_hash, &first, &poisson_bypass, &poisson_host, true, false), Ok(()));
            // Drop an interior entry (t366@1/5).
            let mut missing_interior = poisson_host.clone();
            missing_interior.slot_views.retain(|&(_, e)| e != 5);
            assert!(rr_bypass_fits(poisson_hash, &first, &poisson_bypass, &missing_interior, true, false).is_err());
            // Drop trailing entry (u44@1/9).
            poisson_host.slot_views.pop();
            assert!(rr_bypass_fits(poisson_hash, &first, &poisson_bypass, &poisson_host, true, false).is_err());
        }

        // Equivalent total thread count ([8, 8, 1] vs [64, 1, 1]) is accepted.
        let shaped_64 = make_bypass(
            make_dxbc(&[
                (FourCC::DXIL, &cs_dxil),
                (FourCC::PSV0, &make_compute_psv([8, 8, 1], &[(2, USER_DATA_SPACE, 0, 0)])),
            ]),
            None,
        );
        assert_eq!(rr_bypass_fits(std_hash, &first, &shaped_64, &host, false, false), Ok(()));

        // Non-compute DXIL stage is rejected.
        let wrong_stage = make_bypass(make_dxbc(&[(FourCC::DXIL, &ps_dxil), (FourCC::PSV0, &subset_psv)]), None);
        assert!(rr_bypass_fits(std_hash, &first, &wrong_stage, &host, false, false).is_err());

        // Mismatched threadgroup total count is rejected.
        let wrong_tg = make_bypass(
            make_dxbc(&[
                (FourCC::DXIL, &cs_dxil),
                (FourCC::PSV0, &make_compute_psv([16, 8, 1], &[(2, USER_DATA_SPACE, 0, 0)])),
            ]),
            None,
        );
        assert!(rr_bypass_fits(std_hash, &first, &wrong_tg, &host, false, false).is_err());

        // Embedded root signature (RTS0) is rejected.
        let rts0 = [0u8; 8];
        let with_rts0 = make_bypass(
            make_dxbc(&[(FourCC::DXIL, &cs_dxil), (FourCC::PSV0, &subset_psv), (FourCC::RTS0, &rts0)]),
            None,
        );
        assert!(rr_bypass_fits(std_hash, &first, &with_rts0, &host, false, false).is_err());

        // Undeclared root binding is rejected.
        let extra_psv = make_compute_psv([64, 1, 1], &[(4, ROOT_CBV_SPACE, 99, 99)]);
        let extra = make_bypass(make_dxbc(&[(FourCC::DXIL, &cs_dxil), (FourCC::PSV0, &extra_psv)]), None);
        assert!(rr_bypass_fits(std_hash, &first, &extra, &host, false, false).is_err());

        // LARP_WAVE_PARTS-split host shader is rejected.
        let mut wave_parted = host.clone();
        wave_parted.user_data.push(UserData {
            index: 8,
            slot: 0,
            root: RootType::Other(larp_shader::emit::USER_WAVE_PART),
            dword: 0,
        });
        assert!(rr_bypass_fits(std_hash, &first, &subset, &wave_parted, false, false).is_err());

        // Insufficient user data (< 8 dwords) is rejected.
        let mut short_ud = host.clone();
        short_ud.user_data = vec![UserData { index: 0, slot: 0, root: RootType::Table, dword: 0 }];
        assert!(rr_bypass_fits(std_hash, &first, &subset, &short_ud, false, false).is_err());

        // Misplaced table/group-base user data is rejected.
        let mut bad_ud = host.clone();
        bad_ud.user_data[1].root = RootType::Constants;
        assert!(rr_bypass_fits(std_hash, &first, &subset, &bad_ud, false, false).is_err());

        // Incompatible table CBVs are rejected.
        let mut with_tcbv = host.clone();
        with_tcbv.table_cbvs.push((0, 178));
        assert!(rr_bypass_fits(std_hash, &first, &subset, &with_tcbv, false, false).is_err());

        // Missing table-1 UAV slot_views coverage is rejected.
        let mut missing_slots = host.clone();
        missing_slots.slot_views = vec![(1, 0), (1, 1), (1, 2)];
        assert!(rr_bypass_fits(std_hash, &first, &subset, &missing_slots, false, false).is_err());

        // Non-Poisson bypasses refuse unverified custom primary replacements.
        assert!(rr_bypass_fits(std_hash, &first, &subset, &host, true, false).is_err());

        // Tier-3 directional separable X (`c256ba4a5ae07ebe`): GroupID.xy directly (no USER_GROUP_BASE),
        // static sampler s0, table 0 entry 52, and table 1 entries 1, 2, 5.
        let dir_x_hash = "c256ba4a5ae07ebe";
        let with_s0_psv = make_compute_psv(
            [64, 1, 1],
            &[
                (2, USER_DATA_SPACE, 0, 0),
                (4, ROOT_CBV_SPACE, u32::from(SLOT_TABLES), u32::from(SLOT_TABLES)),
                (4, ROOT_CBV_SPACE, u32::from(SLOT_SHIFTS), u32::from(SLOT_SHIFTS)),
                (1, SAMPLER_SPACE, 0, 0),
            ],
        );
        let with_s0 = make_bypass(make_dxbc(&[(FourCC::DXIL, &cs_dxil), (FourCC::PSV0, &with_s0_psv)]), None);
        let mut dir_x_host = host.clone();
        dir_x_host.user_data = vec![
            UserData { index: 4, slot: 0, root: RootType::Table, dword: 0 },
            UserData { index: 5, slot: 1, root: RootType::Table, dword: 0 },
        ];
        dir_x_host.slot_views = vec![(0, 52), (1, 1), (1, 2), (1, 5)];
        assert_eq!(rr_bypass_fits(dir_x_hash, &first, &with_s0, &dir_x_host, false, false), Ok(()));
        assert!(rr_bypass_fits(dir_x_hash, &first, &with_s0, &dir_x_host, true, false).is_err());
        assert!(rr_bypass_fits(dir_x_hash, &first, &with_s0, &dir_x_host, false, true).is_err());
        // Rejects USER_GROUP_BASE on a GroupID.xy bypass.
        let mut dir_x_with_base = dir_x_host.clone();
        dir_x_with_base.user_data.push(UserData {
            index: 7,
            slot: 0,
            root: RootType::Other(USER_GROUP_BASE),
            dword: 0,
        });
        assert!(rr_bypass_fits(dir_x_hash, &first, &with_s0, &dir_x_with_base, false, false).is_err());
        // Rejects missing, ambiguous (> 1), or comparison static sampler s0, and missing table-0 / table-1 slot_views.
        let mut dir_x_no_sampler = dir_x_host.clone();
        dir_x_no_sampler.static_samplers.clear();
        assert!(rr_bypass_fits(dir_x_hash, &first, &with_s0, &dir_x_no_sampler, false, false).is_err());
        let mut dir_x_multi_sampler = dir_x_host.clone();
        dir_x_multi_sampler.static_samplers.push(StaticSampler::from_words([0; 4]));
        assert!(rr_bypass_fits(dir_x_hash, &first, &with_s0, &dir_x_multi_sampler, false, false).is_err());
        let mut dir_x_cmp_sampler = dir_x_host.clone();
        dir_x_cmp_sampler.static_samplers[0].filter |= 0x80;
        assert!(rr_bypass_fits(dir_x_hash, &first, &with_s0, &dir_x_cmp_sampler, false, false).is_err());
        let mut dir_x_missing_t0 = dir_x_host.clone();
        dir_x_missing_t0.slot_views.retain(|&(s, _)| s != 0);
        assert!(rr_bypass_fits(dir_x_hash, &first, &with_s0, &dir_x_missing_t0, false, false).is_err());
        let mut dir_x_missing_t1 = dir_x_host.clone();
        dir_x_missing_t1.slot_views.retain(|&(_, e)| e != 5);
        assert!(rr_bypass_fits(dir_x_hash, &first, &with_s0, &dir_x_missing_t1, false, false).is_err());

        // Directional X exceptional-value parity: `z > 1` yields NaN from `sqrt(1 - z)` so ordered
        // `sx < 0.5` fails and selects `word_in & 0xfff`, stripping populated upper bits (spec §4.1).
        let dir_x_out = |word_in: u32, r: f32, zx: f32| -> u32 {
            let ax = (1.0f32 - zx).sqrt()
                * (1.57072878f32 + zx * (-0.212114394f32 + zx * (0.0742610022f32 - 0.0187292993f32 * zx)))
                * 0.636619747f32;
            let rx = r * ax;
            let sx = rx + 0.25f32 * (r - rx);
            if sx < 0.5f32 { word_in } else { word_in & 0xfff }
        };
        assert_eq!(dir_x_out(0xCAFE_0123, 1.0, 1.0001), 0x0000_0123);
        assert_eq!(dir_x_out(0xCAFE_0123, 1.0, 1.0), 0xCAFE_0123);

        // Tier-3 opaque specular standard (`63381c3250b287fa`): 12 user-data dwords with USER_GROUP_BASE
        // at ud[10], static sampler s0, table 0 entry 86, and table 1 entries {0,2,3,4,5,6,8,9,10}.
        let spec_hash = "63381c3250b287fa";
        let mut spec_host = host.clone();
        spec_host.user_data = vec![
            UserData { index: 4, slot: 0, root: RootType::Table, dword: 0 },
            UserData { index: 5, slot: 1, root: RootType::Table, dword: 0 },
            UserData { index: 10, slot: 0, root: RootType::Other(USER_GROUP_BASE), dword: 0 },
        ];
        spec_host.slot_views = vec![
            (0, 86),
            (1, 0),
            (1, 2),
            (1, 3),
            (1, 4),
            (1, 5),
            (1, 6),
            (1, 8),
            (1, 9),
            (1, 10),
        ];
        assert_eq!(rr_bypass_fits(spec_hash, &first, &with_s0, &spec_host, false, false), Ok(()));
        assert!(rr_bypass_fits(spec_hash, &first, &with_s0, &spec_host, true, false).is_err());
        // EVERY_ENTRY on both tables is accepted.
        let mut spec_every = spec_host.clone();
        spec_every.slot_views = vec![(0, EVERY_ENTRY), (1, EVERY_ENTRY)];
        assert_eq!(rr_bypass_fits(spec_hash, &first, &with_s0, &spec_every, false, false), Ok(()));
        // Rejects < 12 user-data dwords.
        let mut spec_short = spec_host.clone();
        spec_short.user_data[2].index = 7;
        assert_eq!(spec_short.user_data_dwords(), 8);
        assert!(rr_bypass_fits(spec_hash, &first, &with_s0, &spec_short, false, false).is_err());
        // Rejects misplaced USER_GROUP_BASE while retaining 12 user-data dwords.
        let mut spec_misplaced_base = spec_host.clone();
        spec_misplaced_base.user_data[2].index = 9;
        spec_misplaced_base.user_data.push(UserData {
            index: 11,
            slot: 0,
            root: RootType::Constants,
            dword: 0,
        });
        assert_eq!(spec_misplaced_base.user_data_dwords(), 12);
        assert!(rr_bypass_fits(spec_hash, &first, &with_s0, &spec_misplaced_base, false, false).is_err());
        // Rejects missing, ambiguous (> 1), or comparison static sampler s0, and missing table-0 / table-1 slot_views.
        let mut spec_no_sampler = spec_host.clone();
        spec_no_sampler.static_samplers.clear();
        assert!(rr_bypass_fits(spec_hash, &first, &with_s0, &spec_no_sampler, false, false).is_err());
        let mut spec_multi_sampler = spec_host.clone();
        spec_multi_sampler.static_samplers.push(StaticSampler::from_words([0; 4]));
        assert!(rr_bypass_fits(spec_hash, &first, &with_s0, &spec_multi_sampler, false, false).is_err());
        let mut spec_cmp_sampler = spec_host.clone();
        spec_cmp_sampler.static_samplers[0].filter |= 0x80;
        assert!(rr_bypass_fits(spec_hash, &first, &with_s0, &spec_cmp_sampler, false, false).is_err());
        let mut spec_missing_t0 = spec_host.clone();
        spec_missing_t0.slot_views.retain(|&(s, _)| s != 0);
        assert!(rr_bypass_fits(spec_hash, &first, &with_s0, &spec_missing_t0, false, false).is_err());
        let mut spec_missing_t1 = spec_host.clone();
        spec_missing_t1.slot_views.retain(|&(_, e)| e != 10);
        assert!(rr_bypass_fits(spec_hash, &first, &with_s0, &spec_missing_t1, false, false).is_err());

        // Tier-4 directional single-pass (`3e55d5ea47dbcfb1`) and separable Y (`58eaf4a171102e0a`):
        // GroupID.xy directly (no USER_GROUP_BASE), static sampler s0, table 0 entries {52, 60},
        // and table 1 entries {1, 2, 4, 5}.
        let mut dir_sy_host = dir_x_host.clone();
        dir_sy_host.slot_views = vec![(0, 52), (0, 60), (1, 1), (1, 2), (1, 4), (1, 5)];
        for hash in ["3e55d5ea47dbcfb1", "58eaf4a171102e0a"] {
            assert_eq!(rr_bypass_fits(hash, &first, &with_s0, &dir_sy_host, false, false), Ok(()));
            assert!(rr_bypass_fits(hash, &first, &with_s0, &dir_sy_host, true, false).is_err());
            assert!(rr_bypass_fits(hash, &first, &with_s0, &dir_sy_host, false, true).is_err());
            let mut every = dir_sy_host.clone();
            every.slot_views = vec![(0, EVERY_ENTRY), (1, EVERY_ENTRY)];
            assert_eq!(rr_bypass_fits(hash, &first, &with_s0, &every, false, false), Ok(()));
            // Rejects USER_GROUP_BASE, missing/ambiguous/comparison s0, and missing t0/60 or t1/4.
            let mut with_base = dir_sy_host.clone();
            with_base.user_data.push(UserData {
                index: 7,
                slot: 0,
                root: RootType::Other(USER_GROUP_BASE),
                dword: 0,
            });
            assert!(rr_bypass_fits(hash, &first, &with_s0, &with_base, false, false).is_err());
            let mut no_sampler = dir_sy_host.clone();
            no_sampler.static_samplers.clear();
            assert!(rr_bypass_fits(hash, &first, &with_s0, &no_sampler, false, false).is_err());
            let mut multi_sampler = dir_sy_host.clone();
            multi_sampler.static_samplers.push(StaticSampler::from_words([0; 4]));
            assert!(rr_bypass_fits(hash, &first, &with_s0, &multi_sampler, false, false).is_err());
            let mut cmp_sampler = dir_sy_host.clone();
            cmp_sampler.static_samplers[0].filter |= 0x80;
            assert!(rr_bypass_fits(hash, &first, &with_s0, &cmp_sampler, false, false).is_err());
            let mut missing_u31 = dir_sy_host.clone();
            missing_u31.slot_views.retain(|&entry| entry != (0, 60));
            assert!(rr_bypass_fits(hash, &first, &with_s0, &missing_u31, false, false).is_err());
            let mut missing_t368 = dir_sy_host.clone();
            missing_t368.slot_views.retain(|&entry| entry != (1, 4));
            assert!(rr_bypass_fits(hash, &first, &with_s0, &missing_t368, false, false).is_err());
        }

        // Directional single-pass/Y linear-visibility injectivity: `v = ((b / 255.0)^2)` is
        // strictly increasing across all 256 byte values in IEEE-754 f32 (both division and
        // reciprocal forms), so raw byte comparison is bit-exact for `v_j != v_f`.
        for b in 0u32..255 {
            let v0 = (b as f32 / 255.0f32).powi(2);
            let v1 = ((b + 1) as f32 / 255.0f32).powi(2);
            assert!(v0 < v1, "non-strict visibility step at {b}: {v0} vs {v1}");
            let r0 = (b as f32 * (1.0f32 / 255.0f32)).powi(2);
            let r1 = ((b + 1) as f32 * (1.0f32 / 255.0f32)).powi(2);
            assert!(r0 < r1, "non-strict reciprocal visibility step at {b}: {r0} vs {r1}");
        }

        // Every lane in an 8x8 group maps `p >> 4` identically to `gid >> 1`, and
        // each 4-lane quad (`first = lane & !3`) maps `(first | k)` to `(p.x & !3) + k, p.y`,
        // producing bit-identical rounded `dx`/`dy` gradients to lane-based `waveReadLaneAt`
        // (including non-power-of-two widths where FMA/factoring would drift by 1-2 ULPs).
        let inv_npot = [1.0f32 / 1920.0f32, 1.0f32 / 1080.0f32];
        for gx in 0u32..16 {
            for gy in 0u32..16 {
                let mut lane_uvs = [[0.0f32; 2]; 64];
                for lane in 0u32..64 {
                    let px = (gx << 3) + (lane & 7);
                    let py = (gy << 3) + (lane >> 3);
                    lane_uvs[lane as usize] = [
                        (px as f32 + 0.5f32) * inv_npot[0],
                        (py as f32 + 0.5f32) * inv_npot[1],
                    ];
                }
                for lane in 0u32..64 {
                    let px = (gx << 3) + (lane & 7);
                    let py = (gy << 3) + (lane >> 3);
                    assert_eq!(px >> 4, gx >> 1);
                    assert_eq!(py >> 4, gy >> 1);
                    let first = (lane & !3) as usize;
                    for k in 0u32..3 {
                        let q = (lane & !3) | k;
                        assert_eq!((gx << 3) + (q & 7), (px & !3) + k);
                        assert_eq!((gy << 3) + (q >> 3), py);
                    }
                    let p0x = px & !3;
                    let uv0 = [(p0x as f32 + 0.5f32) * inv_npot[0], (py as f32 + 0.5f32) * inv_npot[1]];
                    let uv1 = [((p0x + 1) as f32 + 0.5f32) * inv_npot[0], (py as f32 + 0.5f32) * inv_npot[1]];
                    let uv2 = [((p0x + 2) as f32 + 0.5f32) * inv_npot[0], (py as f32 + 0.5f32) * inv_npot[1]];
                    assert_eq!((uv1[0] - uv0[0]).to_bits(), (lane_uvs[first | 1][0] - lane_uvs[first][0]).to_bits());
                    assert_eq!((uv1[1] - uv0[1]).to_bits(), (lane_uvs[first | 1][1] - lane_uvs[first][1]).to_bits());
                    assert_eq!((uv2[0] - uv0[0]).to_bits(), (lane_uvs[first | 2][0] - lane_uvs[first][0]).to_bits());
                    assert_eq!((uv2[1] - uv0[1]).to_bits(), (lane_uvs[first | 2][1] - lane_uvs[first][1]).to_bits());
                }
            }
        }
        // Explicitly pin the p0.x = 4, width = 1920 separate-rounding bit pattern (`0x3a088888`)
        // distinct from FMA (`0x3a08888a`) and factored (`0x3a088889`).
        let uv0_4 = 4.5f32 * inv_npot[0];
        let uv1_4 = 5.5f32 * inv_npot[0];
        assert_eq!((uv1_4 - uv0_4).to_bits(), 0x3a08_8888);
        assert_eq!(5.5f32.mul_add(inv_npot[0], -uv0_4).to_bits(), 0x3a08_888a);
        assert_eq!(inv_npot[0].to_bits(), 0x3a08_8889);

        // Directional single-pass & separable Y logical 64-lane reduction + NaN projected radii.
        const SURV: u32 = 0x100;
        const BIG: u32 = 0x200;
        const KZERO: u32 = 0x400;
        let reduce_single_pass = |lanes: &[u32; 64]| -> bool {
            let mut any_k0 = false;
            let (mut surv_found, mut surv_first_v, mut surv_disagree) = (false, 0u32, false);
            let (mut big_found, mut big_first_v, mut big_disagree) = (false, 0u32, false);
            for &entry in lanes {
                if (entry & SURV) == 0 {
                    continue;
                }
                let v = entry & 255;
                if (entry & KZERO) != 0 {
                    any_k0 = true;
                }
                if !surv_found {
                    surv_found = true;
                    surv_first_v = v;
                } else if v != surv_first_v {
                    surv_disagree = true;
                }
                if (entry & BIG) != 0 {
                    if !big_found {
                        big_found = true;
                        big_first_v = v;
                    } else if v != big_first_v {
                        big_disagree = true;
                    }
                }
            }
            if any_k0 { surv_disagree } else { big_disagree }
        };
        let reduce_separable_y = |lanes: &[u32; 64]| -> bool {
            let (mut found, mut first_v, mut first_big, mut disagree) = (false, 0u32, false, false);
            for &entry in lanes {
                if (entry & SURV) == 0 {
                    continue;
                }
                let v = entry & 255;
                if !found {
                    found = true;
                    first_v = v;
                    first_big = (entry & BIG) != 0;
                    if !first_big {
                        break;
                    }
                } else if v != first_v {
                    disagree = true;
                    break;
                }
            }
            found && first_big && disagree
        };

        // 1. Cross-wave disagreement (lane 0 in wave 0 vs lane 32 in wave 1).
        let mut cross_wave = [0u32; 64];
        cross_wave[0] = SURV | BIG | 10;
        cross_wave[32] = SURV | BIG | 20;
        assert!(reduce_single_pass(&cross_wave));
        assert!(reduce_separable_y(&cross_wave));

        // 2. Late `k == 0` at lane 63 promotes all surviving lanes into single-pass heavy path.
        let mut late_k0 = [0u32; 64];
        late_k0[2] = SURV | 10;
        late_k0[35] = SURV | 20;
        assert!(!reduce_single_pass(&late_k0));
        late_k0[63] = SURV | KZERO | 10;
        assert!(reduce_single_pass(&late_k0));

        // 3. First survivor in second wave (`f = 35`): Y gates on `f`'s radius flag, not lane 60's.
        let mut wave1_first_small = [0u32; 64];
        wave1_first_small[35] = SURV | 10;
        wave1_first_small[60] = SURV | BIG | 25;
        assert!(!reduce_separable_y(&wave1_first_small));
        assert!(!reduce_single_pass(&wave1_first_small));
        let mut wave1_first_big = [0u32; 64];
        wave1_first_big[35] = SURV | BIG | 10;
        wave1_first_big[60] = SURV | 25;
        assert!(reduce_separable_y(&wave1_first_big));
        assert!(!reduce_single_pass(&wave1_first_big));

        // 4. NaN projected radii (`z > 1` -> NaN from `sqrt(1 - z)`): ordered `sy < 0.5` is false
        //    (retains 12-bit packed output), `f32::max` (IEEE-754 maxNum) keeps a finite > 3.0
        //    axis and returns false when both axes are NaN.
        let proj = |z: f32| -> f32 {
            (1.0f32 - z).sqrt()
                * (1.57072878f32 + z * (-0.212114394f32 + z * (0.0742610022f32 - 0.0187292993f32 * z)))
                * 0.636619747f32
        };
        let r = 10.0f32;
        let rx_ok = r * proj(0.0);
        let ry_nan = r * proj(1.0001);
        let sx_ok = rx_ok + 0.25f32 * (r - rx_ok);
        let sy_nan = ry_nan + 0.25f32 * (r - ry_nan);
        assert!(ry_nan.is_nan() && sy_nan.is_nan());
        assert!(!(sy_nan < 0.5f32));
        assert!(sx_ok.max(sy_nan) > 3.0f32);
        assert!(!(ry_nan.max(sy_nan) > 3.0f32));
    }

    #[test]
    fn sun_supersample_parse_defaults_off_and_accepts_opt_in_tokens() {
        for off in ["", "0", "off", "false", "no", "2x", "junk"] {
            assert!(!super::parse_sun_supersample(off), "{off:?}");
        }
        for on in ["1", "on", "ON", "true", "yes", "4x", " 4X "] {
            assert!(super::parse_sun_supersample(on), "{on:?}");
        }
    }

    #[test]
    fn sun_supersample_variants_stay_inactive_when_off_and_override_when_on() {
        use std::fs;
        let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("larp-ss4x-{}-{nonce}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let hash = "1250dc0656b3c091";
        let base_1m = make_dxbc(&[(FourCC::DXIL, &make_dxil_part(5)), (FourCC::PSV0, &make_psv_part(0, u32::MAX))]);
        let base_2m = make_dxbc(&[(FourCC::DXIL, &make_dxil_part(5)), (FourCC::PSV0, &make_psv_part(0, 64))]);
        let ss4x_1m = make_dxbc(&[(FourCC::DXIL, &make_dxil_part(5)), (FourCC::PSV0, &make_psv_part(32, 32))]);
        let ss4x_2m = make_dxbc(&[(FourCC::DXIL, &make_dxil_part(5)), (FourCC::PSV0, &make_psv_part(32, 64))]);
        let primary = dir.join(format!("{hash}.compute.dxil"));
        let primary_2m = primary.with_extension("2m.dxil");
        let opt_1m = primary.with_extension("ss4x.dxil");
        let opt_2m = primary.with_extension("ss4x.2m.dxil");
        fs::write(&primary, &base_1m).unwrap();
        fs::write(&primary_2m, &base_2m).unwrap();
        let fp_no_ss_files = super::fingerprint_of(&super::read_with_options(&dir, false).unwrap());

        fs::write(&opt_1m, &ss4x_1m).unwrap();
        fs::write(&opt_2m, &ss4x_2m).unwrap();
        let off = super::read_with_options(&dir, false).unwrap();
        let key = (hash.to_owned(), "compute");
        assert_eq!(off[&key].unpacked.path, primary);
        assert_eq!(off[&key].unpacked_2m.as_ref().unwrap().path, primary_2m);
        assert_eq!(super::fingerprint_of(&off), fp_no_ss_files);

        let on = super::read_with_options(&dir, true).unwrap();
        assert_eq!(on[&key].unpacked.path, opt_1m);
        assert_eq!(on[&key].unpacked_2m.as_ref().unwrap().path, opt_2m);
        assert_ne!(super::fingerprint_of(&on), fp_no_ss_files);

        // Missing `.ss4x.2m.dxil` does not silently fall back to the 1x `.2m.dxil`.
        fs::remove_file(&opt_2m).unwrap();
        let partial = super::read_with_options(&dir, true).unwrap();
        assert_eq!(partial[&key].unpacked.path, opt_1m);
        assert!(partial[&key].unpacked_2m.is_none());

        let _ = fs::remove_dir_all(&dir);
    }
}
