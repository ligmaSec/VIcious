//! IR to DXIL, one machine instruction at a time (decision 0003).
//!
//! Every register dword is an `i32` (SCC an `i1`); float operations bitcast
//! their operands. Lane masks exist only as the per-lane booleans of
//! structurisation; branches and guards are built from them. A value the
//! emitter cannot express is `Missing` with a reason, and only fails the
//! program when something with an effect (an export, a branch) needs it.

use std::collections::{BTreeMap, HashMap, HashSet};

use super::UserData;
use super::bitcode::{Attr, Bin, Cast, Rmw, Term, V, pred};
use super::container::SigElement;
use super::shader::{Shader, flags};
use crate::ShaderError;
use crate::gfx10::{Dpp, Fields, NULL, Operand};
use crate::io::{Barycentric, Export, Input, Interp, Io, Target};
use crate::ir::{EXEC, Exit, Inst, Program, Reg, Value};
use crate::native::{HwStage, NativeProgram, ResourceType, RootType, StageIo, Usage, UsedResource};
use crate::resource::{Address, CODE, MEMORY, Resources, Role, Site, Source};
use crate::structure::{Atom, Bool, LaneExit, Reordered, Structured};

/// The ray-tracing node test (`image_bvh_intersect_ray`), a child module so
/// it shares the emitter's state.
#[path = "intersect.rs"]
pub(super) mod intersect;
/// Host ray queries in place of structure walks (`emit::sites`), a child module likewise.
#[path = "rayquery.rs"]
mod rayquery;
/// Typed buffer accesses that move 16-bit halves, a child module likewise.
#[path = "halves.rs"]
mod halves;

type Why = &'static str;

/// How an interpolation evaluates an input channel.
#[derive(Debug, Clone, Copy)]
enum Eval {
    /// Loaded with this DXIL interpolation mode (1: constant, P0).
    Mode(u8),
    /// From the vertex values of a constant element: P0 when `p0`, plus
    /// i (P1 - P0), plus j (P2 - P0), weights as floats.
    Weights {
        p0: bool,
        i: Option<V>,
        j: Option<V>,
    },
}

#[derive(Debug, Clone, Copy)]
enum Val {
    I32(V),
    Bit(V),
    Missing(Why),
}

pub(crate) struct Lowered {
    pub dxil: Vec<u8>,
    #[cfg(all(test, windows))]
    pub(super) typed_buffer_accesses: Vec<(String, [i64; 2], Option<i64>)>,
    #[cfg(test)]
    pub(super) shift_audit: super::bitcode::ShiftAudit,
    /// Bit n: immediate sampler n is used for comparisons.
    pub cmp_samplers: u64,
    pub root_cbvs: Vec<u8>,
    pub root_srvs: Vec<u8>,
    pub root_uavs: Vec<u8>,
    /// See [`super::HostShader::half_views`].
    pub half_views: Vec<(u8, u32)>,
    /// See [`super::HostShader::half_accesses`].
    pub half_accesses: u32,
    /// See [`super::HostShader::constant_reads`].
    pub constant_reads: Vec<(u8, u32, u32, u32)>,
    /// See [`super::HostShader::table_cbvs`].
    pub table_cbvs: Vec<(u8, u32)>,
    /// See [`super::HostShader::slot_views`].
    pub slot_views: Vec<(u8, u32)>,
    /// See [`super::HostShader::lds_meetings`].
    pub lds_meetings: [u32; 2],
    pub user_data: Vec<UserData>,
    pub samplers: Vec<[u32; 4]>,
    /// The wave size the shader requires of the host, if any.
    pub wave_size: Option<u32>,
}

pub(crate) struct Parts<'a> {
    pub native: &'a NativeProgram,
    pub p: &'a Program,
    pub st: &'a Structured,
    pub io: &'a Io,
    pub res: &'a Resources,
    pub inputs: Vec<SigElement>,
    pub outputs: Vec<SigElement>,
    pub prims: Vec<SigElement>,
    /// Mesh: what the group id arrives multiplied by.
    pub mesh_stride: u32,
}

enum Stop {
    /// A phi whose incoming value has no DXIL form was read: redo with it missing.
    Retry(Value, Why),
    /// Branches a stripped form left out (by block) with a meeting of the group behind
    /// them: redo with the whole group asked there whether a lane is left ([`Lower::gone`]);
    /// and those behind which lanes may not leave loops on their own ([`Lower::exit`]);
    /// and those of the first where each console wave can answer for itself
    /// ([`Lower::gone`]).
    Ask(Vec<usize>, Vec<usize>, Vec<usize>),
    Fail(ShaderError),
}

pub(crate) fn lower(parts: &Parts) -> Result<Lowered, ShaderError> {
    let _zone = larp_tracy::zone!("shader: lower");
    let mut bad = HashMap::new();
    let (mut ask, mut together, mut wavewise) = (HashSet::new(), HashSet::new(), HashSet::new());
    loop {
        // The kills are counted for the attempt that stands, not for each one tried.
        LIVE_QUADS.set([0; 2]);
        match Lower::new(parts, &bad, &ask, &together, &wavewise).run() {
            Ok(l) => return Ok(l),
            Err(Stop::Retry(v, why)) => {
                if bad.insert(v, why).is_some() {
                    return Err(ShaderError::Unsupported {
                        offset: 0,
                        what: "a phi that does not settle",
                    });
                }
            }
            Err(Stop::Ask(sites, held, own)) => {
                let before = ask.len() + together.len() + wavewise.len();
                ask.extend(sites);
                together.extend(held);
                wavewise.extend(own);
                if ask.len() + together.len() + wavewise.len() == before {
                    return Err(ShaderError::Unsupported {
                        offset: 0,
                        what: "branches left out that do not settle",
                    });
                }
            }
            Err(Stop::Fail(e)) => return Err(e),
        }
    }
}

const TWO_PI: f32 = std::f32::consts::TAU;
/// `s_sendmsg` id of a mesh or NGG stage's output allocation request.
const GS_ALLOC_REQ: u16 = 9;

/// `LARP_MESH_COUNTS=exact` (off by default; ported from Darner's `DARNER_MESH_COUNTS`): a mesh
/// program whose thread 0 requests the group's outputs (`s_sendmsg` GS_ALLOC_REQ) ahead of a
/// barrier every thread passes once declares the counts it requested there
/// ([`Lower::mesh_counts_now`]), not the declared maxima at its start, and culls primitives up
/// front only where the request's own path exported one (the console compiler's fallback for an
/// empty or oversized meshlet: one culled primitive). Each primitive is then written once. Other
/// mesh programs keep the maxima.
///
/// Why: on another vendor's card, indirect mesh draws that declare 128 vertices and 128
/// primitives whatever their meshlet holds, and write every primitive twice, lost the device
/// (a page fault in the driver's memory); exact counts got past it. Device losses with a page
/// fault outside every resource in indirect mesh draws look the same on AMD RDNA 2.
///
/// The value: `exact` (every mesh program), `exact:<hash>,...` (those programs alone) or
/// `exact-except:<hash>,...` (every mesh program but those), hashes as 16 hex digits. Each
/// mesh program's cache key takes whether it is exact ([`super::by_hash::rules_for`]), not the
/// switch's value, so a changed list translates again only the programs it changes.
pub(super) fn mesh_counts_exact(hash: u64) -> bool {
    static ON: std::sync::OnceLock<MeshCounts> = std::sync::OnceLock::new();
    ON.get_or_init(|| parse_mesh_counts(&std::env::var("LARP_MESH_COUNTS").unwrap_or_default())).takes(hash)
}

/// [`mesh_counts_exact`]'s switch, read.
#[derive(Debug, PartialEq)]
enum MeshCounts {
    Maxima,
    Exact,
    Only(Vec<u64>),
    Except(Vec<u64>),
}

impl MeshCounts {
    fn takes(&self, hash: u64) -> bool {
        match self {
            Self::Maxima => false,
            Self::Exact => true,
            Self::Only(l) => l.contains(&hash),
            Self::Except(l) => !l.contains(&hash),
        }
    }
}

fn parse_mesh_counts(value: &str) -> MeshCounts {
    let value = value.trim().to_ascii_lowercase();
    let list = |l: &str| l.split(',').filter_map(|h| u64::from_str_radix(h.trim(), 16).ok()).collect();
    if value == "exact" {
        MeshCounts::Exact
    } else if let Some(l) = value.strip_prefix("exact:") {
        MeshCounts::Only(list(l))
    } else if let Some(l) = value.strip_prefix("exact-except:") {
        MeshCounts::Except(list(l))
    } else {
        MeshCounts::Maxima
    }
}

#[cfg(test)]
#[test]
fn mesh_counts_values() {
    let (a, b) = (0x00a5_896a_6ac7_b7c7, 0xdb87_5f50_a166_bd91);
    assert_eq!(parse_mesh_counts(""), MeshCounts::Maxima);
    assert_eq!(parse_mesh_counts(" Exact "), MeshCounts::Exact);
    assert_eq!(parse_mesh_counts("exact:00a5896a6ac7b7c7, db875f50a166bd91"), MeshCounts::Only(vec![a, b]));
    assert!(parse_mesh_counts("exact-except:db875f50a166bd91").takes(a));
    assert!(!parse_mesh_counts("exact-except:db875f50a166bd91").takes(b));
    assert!(!parse_mesh_counts("exact:00a5896a6ac7b7c7").takes(b));
}

/// A mesh group's shared memory, its outputs' included (D3D12: 28 KiB).
const MESH_GROUP_DWORDS: u32 = 28 * 1024 / 4;

/// A compute thread group's shared memory limit (D3D12: 32 KiB).
const COMPUTE_GROUP_DWORDS: u32 = 32 * 1024 / 4;

/// Maximum number of independent 32-bit half-wave values exchanged together in
/// one `exchange_halves_batch` round (`2 * N` LDS dwords per console wave).
const MAX_EXCHANGE_BATCH: u32 = 8;

/// The f16 bits of inline float constant `c` (240..=248: 0.5, -0.5, 1.0,
/// -1.0, 2.0, -2.0, 4.0, -4.0, 1/(2 pi)).
fn inline_f16(c: u8) -> u32 {
    [
        0x3800, 0xB800, 0x3C00, 0xBC00, 0x4000, 0xC000, 0x4400, 0xC400, 0x3118,
    ][usize::from(c - 240)]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Numeric {
    Unorm,
    Snorm,
    Uscaled,
    Sscaled,
    Uint,
    Sint,
    Float,
}

/// A GFX10 buffer format (the unified format of typed buffer loads): the
/// channel widths from the lowest bits up, and how the channels convert.
/// Formats are numbered in families (`8`, `16`, `8_8`, ...: AMD names
/// list channels from the highest bits), each with its numeric formats in
/// the order unorm, snorm, uscaled, sscaled, uint, sint, float.
fn buffer_format(format: u8) -> Option<(&'static [u32], Numeric)> {
    use Numeric::*;
    const NORM: &[Numeric] = &[Unorm, Snorm, Uscaled, Sscaled, Uint, Sint];
    const ALL: &[Numeric] = &[Unorm, Snorm, Uscaled, Sscaled, Uint, Sint, Float];
    const WIDE: &[Numeric] = &[Uint, Sint, Float];
    // Numbers and order from LLVM's `UfmtGFX10` (`SIDefines.h`); the GFX10
    // buffer formats have no 5_9_9_9. Channel order from Mesa
    // (`ac_formats.c`): R11G11B10_FLOAT is 10_11_11, and 10_10_10_2 has
    // its 2-bit channel in the lowest bits.
    const FAMILIES: [(&[u32], &[Numeric]); 14] = [
        (&[8], NORM),
        (&[16], ALL),
        (&[8, 8], NORM),
        (&[32], WIDE),
        (&[16, 16], ALL),
        (&[11, 11, 10], ALL),     // 10_11_11
        (&[10, 11, 11], ALL),     // 11_11_10
        (&[2, 10, 10, 10], NORM), // 10_10_10_2
        (&[10, 10, 10, 2], NORM), // 2_10_10_10
        (&[8, 8, 8, 8], NORM),
        (&[32, 32], WIDE),
        (&[16, 16, 16, 16], ALL),
        (&[32, 32, 32], WIDE),
        (&[32, 32, 32, 32], WIDE),
    ];
    let mut n = usize::from(format.checked_sub(1)?);
    for (bits, numerics) in FAMILIES {
        if n < numerics.len() {
            return Some((bits, numerics[n]));
        }
        n -= numerics.len();
    }
    None
}

/// How far a float channel of `width` bits (16, or the unsigned 11- and
/// 10-bit floats of the packed formats) shifts up to be a half:
/// the small floats are a half's exponent (5 bits, biased 15) and the top
/// of its mantissa, without the sign, so `legacyF16ToF32` widens them
/// exactly, denormals, infinities and NaNs included.
fn half_shift(width: u32) -> u32 {
    debug_assert!(matches!(width, 10 | 11 | 16), "{width}-bit float");
    if width == 16 { 0 } else { 15 - width }
}

/// Who reads each value of a program, and which descriptors each load's dwords make; built once
/// per lowering for [`Lower::read_as_numbers`], which asks it at every descriptor load. Walking
/// the whole program there instead (every phi until nothing changes, then every descriptor and
/// every instruction) made the question grow with the square of the program's size: over half of
/// all translation time.
struct Readers {
    /// The phis a value is an argument of.
    phis: HashMap<Value, Vec<Value>>,
    /// The instructions that read a value.
    insts: HashMap<Value, Vec<Site>>,
    /// The descriptors built from what a load loads.
    taken: HashMap<Site, HashSet<Site>>,
}

impl Readers {
    fn of(p: &Program, res: &Resources) -> Self {
        let mut r = Readers {
            phis: HashMap::new(),
            insts: HashMap::new(),
            taken: HashMap::new(),
        };
        for (b, block) in p.blocks.iter().enumerate() {
            for phi in &block.phis {
                for &a in &phi.args {
                    r.phis.entry(a).or_default().push(phi.value);
                }
            }
            for (i, at) in block.insts.iter().enumerate() {
                for &(_, v) in &at.reads {
                    r.insts.entry(v).or_default().push((b, i));
                }
            }
        }
        for d in &res.descriptors {
            for leaf in d.source.leaves() {
                if let Source::Loaded { load, .. } | Source::Fetched { load, .. } = leaf {
                    r.taken.entry(*load).or_default().insert(d.site);
                }
            }
        }
        r
    }
}

struct Lower<'a> {
    s: Shader,
    x: &'a Parts<'a>,
    bad: &'a HashMap<Value, Why>,
    lane_fail: HashMap<Value, Why>,
    vals: HashMap<Value, Val>,
    floats: HashMap<Value, V>,
    /// DXIL block per IR block (unreachable: none).
    block: Vec<Option<usize>>,
    cur: usize,
    /// The code of lane booleans by DXIL block, by node of [`Self::reordered`] (`true`)
    /// or of the structurisation's table ([`Self::lowered`]).
    bools: HashMap<(usize, bool, Bool), V>,
    /// The lane booleans as they are lowered ([`Self::boolean`]).
    reordered: Reordered,
    lane_bits: HashMap<Value, V>,
    /// IR phi location by value.
    phi_at: HashMap<Value, (usize, usize)>,
    /// Who reads each value, for [`Self::read_as_numbers`].
    readers: Readers,
    /// Descriptor dwords with no host value (addresses, formats, all of a constant
    /// buffer's): no program reads them as numbers ([`Self::dead`]).
    stale: HashSet<Value>,
    mask_phis: HashMap<Value, V>,
    pending_masks: Vec<(V, usize, usize)>,
    data_phis: Vec<(V, usize, usize)>,
    read_phis: HashSet<Value>,
    params: HashMap<Value, (usize, u32)>,
    user_data: Option<V>,
    user_reads: BTreeMap<u32, UserData>,
    /// Table places the code moves halves through
    /// ([`super::HostShader::half_views`]), as lowered so far, and the
    /// accesses lowered so.
    half_views: std::collections::BTreeSet<(u8, u32)>,
    half_accesses: u32,
    /// Tables' constant views read, by table place
    /// ([`super::HostShader::constant_reads`]): the end of the bytes read
    /// at fixed offsets, and the reads at computed ones.
    constant_reads: BTreeMap<(u8, u32), (u32, u32)>,
    /// Table entries (root parameter, entry) whose word the code takes as
    /// a view's slot alone, as lowered so far: a handle that does not take
    /// a list's word either way ([`Self::listed`]) was made of it; every
    /// entry of a table ([`super::EVERY_ENTRY`]) where one was made at a
    /// place the code does not fix. ([`super::HostShader::slot_views`].)
    slot_entries: std::collections::BTreeSet<(u8, u32)>,
    /// [`Self::places_read_as_halves`], found before the code is lowered.
    halves_only: std::collections::BTreeSet<(u8, u32)>,
    samplers: Vec<[u32; 4]>,
    descriptors: HashMap<(Site, bool), &'a Source>,
    scalar: HashMap<Site, Address>,
    exports: HashMap<Site, &'a Export>,
    interps: HashMap<Site, &'a Interp>,
    handles: HashMap<(usize, Site, u8, bool, (u32, u32)), (V, V)>,
    /// Element strides read from the host's table by heap slot
    /// ([`super::shader::SLOT_STRIDES`]), by block and descriptor load.
    strides: HashMap<(usize, Site, u8), V>,
    /// View shifts read from the host's table by heap slot
    /// ([`super::shader::SLOT_SHIFTS`]), by block and descriptor load.
    shifts: HashMap<(usize, Site, u8), V>,
    /// The handle and first byte of a table's constant view
    /// ([`Self::table_constants`]), by block and descriptor load.
    constants: HashMap<(usize, Site, u8), (V, V)>,
    /// Blocks splitting the edge from one IR block to another.
    edges: HashMap<(usize, usize), usize>,
    /// Per IR block: a `done` export is behind every lane entering it.
    exported: Vec<bool>,
    /// Reverse-postorder index per IR block.
    rpo: Vec<usize>,
    /// DXIL block each IR block ends in (guarded stores split blocks).
    tail: Vec<Option<usize>>,
    /// The program writes UAVs: barriers fence them too.
    writes_uavs: bool,
    /// src0 of the current instruction as DPP fetched it.
    src0: Option<V>,
    /// Compute code that reads other lanes: thread ids follow the host
    /// lanes, so lane n is console lane n.
    console_lanes: bool,
    /// Mesh: the thread index in the group (made in the entry block).
    flat: Option<V>,
    /// Mesh: IR blocks whose `s_barrier` is left out.
    no_barrier: HashSet<usize>,
    /// Mesh with `LARP_MESH_COUNTS=exact` ([`mesh_counts_exact`]): the IR block whose first
    /// `s_barrier` is followed by the output counts, and the shared-memory dword the request
    /// is kept in (the next one: whether the request's own path exported a primitive).
    mesh_counts: Option<(usize, u32)>,
    /// With [`Lower::mesh_counts`]: the IR blocks the allocation request dominates, which the
    /// requesting thread alone runs; their exports are left out.
    alloc_region: HashSet<usize>,
    /// With [`Lower::mesh_counts`], from [`Lower::mesh_counts_now`] on: the vertex and primitive
    /// counts the program declared to the host. A lane's write of a vertex or primitive at or
    /// past them, or a primitive naming a vertex at or past the vertex count, is undefined on the
    /// host (the NVIDIA driver stops the card: Xid 13); the console drops such exports.
    mesh_live: Option<(V, V)>,
    /// A group barrier before every LDS access (a console wave run as two host waves), but where
    /// `lds_left` leaves it out.
    split_lds: bool,
    /// With `split_lds`, LDS accesses in lane branches: per IR block whether every lane runs
    /// it, and where the host waves meet at its start and before its exit ([`lds_meetings`]).
    lds_meet: Option<(Vec<bool>, Vec<Meetings>)>,
    /// With `split_lds`: the meetings left out where no LDS write can lie since the halves last
    /// met ([`lds_left_out`]).
    lds_left: LdsLeft,
    /// With `split_lds`: the LDS meetings made and those left out, for the log.
    lds_counts: [u32; 2],
    /// With `split_lds` and `LARP_LDS_ONE_THREAD`: LDS writes whose meeting is left out, made
    /// by the one thread that made the write before them ([`lds_one_thread`]).
    lds_one: HashSet<(usize, usize)>,
    /// A console wave64 program run as two host waves of 32 that exchange through LDS: the first
    /// of `2 * exchange_width` exchange dwords per console wave, whether the group has no upper
    /// half (32 threads or fewer), and per IR block whether every lane runs it (exchanges need
    /// both halves there).
    exchange: Option<(u32, bool, Vec<bool>)>,
    /// With `exchange`: per IR block whether it is the test of a loop each lane leaves on its
    /// own ([`own_loop_tests`]) that every lane reaches ([`all_lane_blocks`]), where a lane
    /// read takes no shortcut: the console wave's first lane is read there once the loop's
    /// test is taken wave-wide ([`own_latches`]). (A test inside a region only some lanes
    /// run keeps the shortcut it took before: its lane reads never met.)
    own_tests: Vec<bool>,
    /// Number of 32-bit half-wave values each console wave can exchange in one
    /// pair of group barriers (`1..=MAX_EXCHANGE_BATCH`). Defaults to `1` so
    /// shaders without multi-word exchanges keep identical LDS layout.
    exchange_width: u32,
    /// Per IR block: whether multi-word `exchange_halves_batch` is safe without
    /// introducing unequal group-barrier counts across console waves or touching
    /// partial final waves ([`batch_safe_blocks`]).
    batch_blocks: Vec<bool>,
    /// With `exchange`: nothing is exchanged, each host wave acts as a wave
    /// of its own ([`with_local_waves`]).
    local: bool,
    /// The instruction being lowered may read a lane mask as a number under
    /// `local` (a bit count, a first set bit, `v_mbcnt`).
    local_ok: bool,
    /// With `local`: every mask read and lane read is taken per host wave
    /// ([`with_local_waves_any`]).
    local_any: bool,
    /// With `exchange`: VGPR values every lane holds alike ([`lane_uniform`]); a first-lane
    /// read of one needs nothing from the other host wave.
    uniform: HashSet<Value>,
    /// With `exchange` and `by_hash::ALIKE`: what every lane of the console wave holds
    /// alike and where the wave stands together ([`super::alike`]), instead of `uniform`.
    alike: Option<super::alike::Alike>,
    /// With `exchange` and `by_hash::BATCHED_LANE_READS`: LDS dwords for the lane reads of one block
    /// (the first, and how many per console wave), and the reads already fetched with an
    /// earlier one of their block, by IR block and machine offset ([`Self::lane_reads`]).
    batch_slots: Option<(u32, u32)>,
    lane_batch: HashMap<(usize, usize), V>,
    /// With `exchange`: the wave ORs that only steer a loop over each lane's own bits, which
    /// a host wave takes over its own lanes wherever they stand ([`super::own_bits`]).
    own_bits: super::own_bits::OwnBits,
    /// The console lane (0..63) of this thread, made in the entry block.
    clane: Option<V>,
    /// The first exchange dword of this thread's console wave ([`Self::exchange_pair`]).
    pair: Option<V>,
    /// A console wave64 program in host waves of 32: the LDS dword counting the console threads
    /// handed to host waves (`wave_base`), and the base made in the entry block.
    halves: Option<u32>,
    wave_base: Option<V>,
    /// Vertex and mesh outputs holding 16-bit values: row, whether two per
    /// dword, and the row packed after it.
    half_outputs: HashMap<u8, (bool, Option<u8>)>,
    /// `LARP_PACKED_HALVES` ([`packed_halves`]): the console parameters packing two 16-bit rows
    /// per dword that travel as one flat 32-bit element of their own ([`pack_signature`]):
    /// first row -> the element's index in the outputs (vertex, mesh) or inputs (pixel).
    packed: HashMap<u8, usize>,
    /// Packed 16-bit mesh output rows dropped by `LARP_MESH_PRUNE` so `export()`
    /// does not fall back to unpacked half lowering for them.
    pruned_packed: HashSet<u8>,
    /// Whether the unpruned mesh outputs fit [`super::container::MESH_OUTPUT_LIMIT`],
    /// so pruning never expands `max_vertices` / `max_primitives` beyond the unpruned shader.
    unpruned_mesh_fits: Option<bool>,
    /// Why [`Lower::packed`] could not be made: the program is refused.
    packed_refused: Option<Why>,
    /// Pixel programs: the output element each hardware color export slot
    /// (`mrt<n>`) writes ([`color_outputs`]).
    color_outputs: [Option<usize>; 8],
    /// How lane masks become data.
    mask_data: MaskData,
    /// The instruction being lowered may read lane masks as data.
    mask_ok: bool,
    /// Ballots of masks read as data, by low dword: (low, high).
    ballots: HashMap<Value, (V, V)>,
    /// Masks whose ballot is being built: a mask whose lane bit needs its
    /// own value as a number (an opaque mask keyed by a dword it shares
    /// with another) would otherwise recurse until the stack overflows.
    balloting: HashSet<Value>,
    /// Block writing each value.
    def_block: HashMap<Value, usize>,
    /// IR block being lowered.
    cur_ir: usize,
    /// The console instruction being lowered: its block and index there.
    cur_site: (usize, usize),
    /// [`with_console_branches`]: the VGPR values made of scalars ([`scalar_made`]), the number
    /// each was made as (the same in every lane of the console wave), and the joins of such
    /// numbers still to fill (the phi, the IR block and its phi).
    made_of: Made,
    made: HashMap<Value, V>,
    made_phis: Vec<(V, usize, usize)>,
    /// An instruction is being evaluated for every lane, whatever EXEC ([`Self::make`]).
    unguarded: bool,
    /// A test of a loop each lane leaves on its own is taken wave-wide here
    /// ([`Structured::latched`]): the lanes that left walk the loop on outside EXEC, and
    /// their LDS reads stay in the group's memory as [`with_idle_lds_reads`] keeps them.
    latched: bool,
    /// Index of the instruction being lowered in its IR block.
    cur_inst: usize,
    /// With `exchange` and [`with_made`]: the values made of scalars alone and the first-lane
    /// reads they serve ([`super::made`]).
    scalars: super::made::Made,
    /// For the values of `scalars`: what the scalars make, computed by every thread whether or
    /// not its lane is in EXEC (the instruction's result before its guard picks between it
    /// and the register's old value).
    free: HashMap<Value, V>,
    /// The instruction being lowered is one of `scalars`: its VGPR operands are read as what
    /// the scalars make ([`Self::get`]).
    free_on: bool,
    /// The joins of `free` values, filled like the other joins: (phi, IR block, phi index).
    free_phis: Vec<(V, usize, usize)>,
    /// Lane masks (low dwords) written by a compare of `scalars.compares` lowered that way:
    /// `lane_bits` holds the compare's answer for them in every thread.
    free_bits: HashSet<Value>,
    /// Whole-wave sections by block and start index.
    sections: HashMap<usize, HashMap<usize, super::wave::Section>>,
    /// Values written in a section that code outside it reads.
    section_out: HashSet<Value>,
    /// Unwrapped same-block active-EXEC butterfly reductions by `(block, inst)`.
    active_reds: HashMap<(usize, usize), (Value, super::wave::ActiveAction)>,
    /// Butterfly steps made dead by `active_reds`, skipped during lowering.
    active_skip: HashSet<(usize, usize)>,
    /// The program's constant table (the code from the first byte read
    /// through `s_getpc_b64` on): global, first byte, dwords.
    code_table: Option<(V, u32, u32)>,
    /// Loop headers' iteration counters (see [`LOOP_LIMIT`]): the phi by
    /// IR block, and its incoming (value, DXIL block) pairs.
    counters: HashMap<usize, (V, Vec<(V, usize)>)>,
    /// The block a loop stopped by [`LOOP_LIMIT`] leaves the program from.
    abort: Option<usize>,
    /// What is overridden for this one program ([`super::by_hash`]).
    rules: super::by_hash::Rules,
    /// IR blocks in which the lowering put a group barrier.
    meets: Vec<usize>,
    /// The branches a stripped form left out ([`crate::ir::left`]): where the console's
    /// wave leaves (or skips a region) when it has no lane left, and every lane goes on
    /// here. See [`Self::gone`].
    left: Vec<crate::ir::Left>,
    /// Per IR block: the innermost of `left` whose region holds it.
    inner: Vec<Option<usize>>,
    /// Per IR block: the way a wave with no lane left takes at its branch
    /// ([`crate::ir::ways`]).
    ways: Vec<Option<crate::ir::Way>>,
    /// Per branch of `left` asked so far: [`Gone`].
    gone: HashMap<usize, Gone>,
    /// The branches of `left` (by block) where the whole thread group answers together.
    ask: &'a HashSet<usize>,
    /// The branches of `left` (by block) behind which a lane leaves loops only with its
    /// wave ([`Self::exit`]).
    together: &'a HashSet<usize>,
    /// The branches of `ask` where each console wave of the group answers for itself
    /// ([`Self::gone`]).
    wavewise: &'a HashSet<usize>,
    /// Base LDS dword for `gone` group answers and whether per-wave slot indexing is sound
    /// (`true`: `group / wave` wave-aligned dwords; `false`: 1 shared atomic dword).
    gone_slot: Option<(u32, bool)>,
    /// This thread's dword of those (made in the entry block).
    gone_own: Option<V>,
    /// Per IR block: every lane runs it ([`all_lane_blocks`]); with `left` only.
    every: Option<Vec<bool>>,
    /// Each [`Atom::QuadLive`] as its kill's branch takes it ([`Self::quad_live`]), and
    /// those taken as true there.
    quad_live: HashMap<Value, V>,
    quad_live_on: HashSet<Value>,
    /// [`quad_blocks`], made at the first kill.
    quad_whole: Option<Option<Vec<bool>>>,
    /// A pixel lane's position in its quad, once asked ([`Self::quad_position`]).
    quad_pos: Option<V>,
    /// [`all_lane_blocks`], made at a compute program's first sample with derivatives
    /// ([`Self::quad_lanes`]).
    quad_every: Option<Option<Vec<bool>>>,
    /// Loads being lowered behind `gone`: see [`Span`].
    span: Option<Span>,
    /// A guard and "the wave is not gone" together, by DXIL block and guard.
    live_guards: HashMap<(usize, V), V>,
    /// The round mode of 16-bit float results (MODE bits 3:2) each IR block starts with, and
    /// the one in force at the instruction being lowered ([`round16`]).
    round16: Vec<Option<u8>>,
    mode16: Option<u8>,
    /// The queries of the sites with a candidate body, by site ordinal
    /// ([`rayquery::OpenQuery`]).
    ray_queries: HashMap<u32, rayquery::OpenQuery>,
}

/// The round mode of 16-bit float results (MODE bits 3:2: 0 nearest even, 3 toward zero)
/// after `inst`, from `mode` before it (`None`: not known). The title writes that field
/// alone, with a constant (`s_setreg_imm32_b32 hwreg(HW_REG_MODE, 2, 2)`, 0 or 3).
fn round16_after(inst: &Inst, mode: Option<u8>) -> Option<u8> {
    match (inst.name(), &inst.fields) {
        ("s_round_mode", Fields::Sopp { imm }) => Some((imm >> 2 & 3) as u8),
        (
            "s_setreg_imm32_b32" | "s_setreg_b32",
            Fields::Sop {
                src, imm: Some(h), ..
            },
        ) => {
            let (id, off, size) = (h & 0x3F, h >> 6 & 0x1F, (h >> 11 & 0x1F) + 1);
            // (register 1 is MODE; a write that misses bits 3:2 leaves them)
            if id != 1 || off >= 4 || off + size <= 2 {
                return mode;
            }
            match src.first() {
                Some(&Operand::Literal(x)) if off <= 2 && off + size >= 4 => {
                    Some((x >> (2 - off) & 3) as u8)
                }
                _ => None,
            }
        }
        _ => mode,
    }
}

/// The round mode of 16-bit float results each block starts with: nearest even at the
/// program's start, then as the MODE writes on the way set it; `None` where paths that set
/// it differently join (or a write is not a constant). (The start: every program record of
/// the title holds 0xC0 at +0x44, read as its FLOAT_MODE: every rounding to nearest even.)
fn round16(p: &Program) -> Vec<Option<u8>> {
    // None: not reached yet; Some(m): the mode (m None: not known).
    let mut entry: Vec<Option<Option<u8>>> = vec![None; p.blocks.len()];
    entry[0] = Some(Some(0));
    let order = crate::ir::reverse_postorder(&p.blocks);
    loop {
        let mut changed = false;
        for &b in &order {
            let Some(mut m) = entry[b] else { continue };
            for inst in &p.blocks[b].insts {
                m = round16_after(inst, m);
            }
            for s in p.blocks[b].exit.successors() {
                let new = match entry[s] {
                    None => Some(m),
                    Some(old) if old == m => continue,
                    Some(_) => Some(None),
                };
                if entry[s] != new {
                    entry[s] = new;
                    changed = true;
                }
            }
        }
        if !changed {
            return entry.into_iter().map(Option::flatten).collect();
        }
    }
}

/// What a thread knows behind a branch a stripped form left out ([`Lower::gone`]).
#[derive(Debug, Clone, Copy)]
struct Gone {
    /// No lane of the wave (the host wave, or every wave of the group) was left in EXEC
    /// at the branch, and that some was.
    gone: V,
    live: V,
    /// This lane was not in EXEC at the branch (or at one around it), and that it was.
    leaves: V,
    stays: V,
    /// The branch is an early-out and a gone wave ended there, as on the console: behind
    /// it the wave is never gone, and nothing needs keeping from it.
    ended: bool,
}

/// A run of memory loads in a region a stripped form's branch would have skipped
/// ([`Lower::gone`]): lowered into a block of their own that a wave with no lane left
/// does not enter.
struct Span {
    /// The block that branches around the loads, and where both ways join.
    head: usize,
    join: usize,
    /// What the loads wrote, with what a wave that did not run them holds instead: the
    /// register's old value for a VGPR (its lanes keep it), zero for a scalar.
    written: Vec<(Value, V)>,
}

/// Iterations after which a loop is left (per entry into it), unless
/// [`super::loop_limit`] says otherwise. The console runs a loop as long as
/// its data says; data the host has not mirrored yet (a null view reads
/// zeros) can make that four billion iterations, which hangs the host GPU
/// until the driver resets it. A lane that reaches the limit leaves the
/// program as killed (a pixel discards).
// shortcut: a genuine loop of more iterations than this is cut short too.
pub(super) const LOOP_LIMIT: u32 = 1 << 20;

/// Lane masks read as numbers (`s_bcnt1`, `s_ff1`, `v_mbcnt`, scalar
/// compares, bit tests) are ballots of the lanes' booleans, taken where the
/// mask is written: structurisation's `active` masks hold only lanes that
/// reach that block, so the ballot misses none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MaskData {
    /// Compute: host lane n is console lane n (the program declares the
    /// console's wave size), so ballots are the console's masks bit for bit
    /// and any use is exact.
    Console,
    /// Pixel and vertex programs: ballots over the host's wave, whatever its
    /// size. Only uses that mean the same on any wave are allowed: counts,
    /// the first lane, the count below a lane, equality (the HLSL wave
    /// operations the console compiler expands). Lanes taken out of a mask
    /// are host lanes (`s_ff1`, then `v_readlane` at a computed lane). The
    /// lane's own number (`v_mbcnt` of all lanes) stays in the console's wave:
    /// a wave32 program counts 0 to 31, and the host may run it in waves of 64
    /// (RADV does with pixel programs, and neither a pixel nor a vertex
    /// program can declare its wave size), which are then two of its waves.
    Host,
    /// Mesh programs: their lanes and waves (LDS per console wave) are the
    /// console's but no host wave size can be declared.
    None,
}

/// What a value holding a lane mask read as a number stops with.
pub(super) const LANE_MASK: Why = "a lane mask read as data";
/// A mask with lanes outside EXEC where it is written, read as a number where the lanes that
/// run that block are not all of the wave.
pub(super) const MASK_ELSEWHERE: Why = "a lane mask holding lanes elsewhere read as data";

/// Instructions that read a lane mask (not EXEC implicitly, not a lane's
/// bit) as a number.
/// Per IR block: every lane of the wave that started the program runs it – no per-lane branch
/// separates it from the entry (it lies in no lane branch's region: the blocks reachable from
/// the branch that do not post-dominate it). None with an indirect exit (not followed).
pub(super) fn all_lane_blocks(st: &Structured) -> Option<Vec<bool>> {
    let n = st.exits.len();
    let mut all = vec![true; n];
    for (_, region) in lane_regions(st)? {
        for b in (0..n).filter(|&b| region[b]) {
            all[b] = false;
        }
    }
    Some(all)
}

/// Every per-lane branch (by its block) with its region: the blocks reachable from it that do
/// not post-dominate it, which only some lanes run. Not the branches the wave takes together
/// ([`Structured::wide`]), nor those on scalar conditions. None with an indirect exit.
pub(super) fn lane_regions(st: &Structured) -> Option<Vec<(usize, Vec<bool>)>> {
    branch_regions(st, false)
}

/// Blocks every thread of the group reaches: inside no branch's region, wave-wide and uniform
/// ones included (two console waves of one group may take those different ways).
pub(super) fn every_thread_blocks(st: &Structured) -> Option<Vec<bool>> {
    let n = st.exits.len();
    let mut all = vec![true; n];
    for (_, region) in branch_regions(st, true)? {
        for b in (0..n).filter(|&b| region[b]) {
            all[b] = false;
        }
    }
    Some(all)
}

/// Per IR block: whatever the branches decide, a thread that runs to an end passes it exactly
/// once: every way from the entry to an end goes through it (it post-dominates the entry) and
/// no way leads from it back to it (it is on no cycle). None with an indirect exit.
pub(super) fn once_per_thread(st: &Structured) -> Option<Vec<bool>> {
    let n = st.exits.len();
    let mut succ: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (b, e) in st.exits.iter().enumerate() {
        match *e {
            LaneExit::Jump(t) => succ[b].push(t),
            LaneExit::Branch { taken, not_taken, .. } => {
                succ[b].push(taken);
                succ[b].push(not_taken);
            }
            LaneExit::End => {}
            LaneExit::Indirect => return None,
        }
    }
    // the blocks reachable from `from` (not counting `from` unless a way leads back), not
    // going through `cut`
    let reach = |from: usize, cut: Option<usize>| {
        let mut seen = vec![false; n];
        let mut stack: Vec<usize> = succ[from].clone();
        while let Some(b) = stack.pop() {
            if b >= n || seen[b] || Some(b) == cut {
                continue;
            }
            seen[b] = true;
            stack.extend(succ[b].iter().copied());
        }
        seen
    };
    let ends: Vec<usize> = (0..n).filter(|&b| matches!(st.exits[b], LaneExit::End)).collect();
    Some(
        (0..n)
            .map(|b| {
                let on_cycle = reach(b, None)[b];
                // (the entry itself is passed by every thread)
                let post_dominates = b == 0 || {
                    let without = reach(0, Some(b));
                    !ends.iter().any(|&e| e != b && (e == 0 || without[e]))
                };
                !on_cycle && post_dominates
            })
            .collect(),
    )
}

/// [`lane_regions`]; with `every`, of every branch (a wave-wide or uniform one too).
pub(super) fn branch_regions(st: &Structured, every: bool) -> Option<Vec<(usize, Vec<bool>)>> {
    let n = st.exits.len();
    let mut succ: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (b, e) in st.exits.iter().enumerate() {
        match *e {
            LaneExit::Jump(t) => succ[b].push(t),
            LaneExit::Branch { taken, not_taken, .. } => {
                succ[b].push(taken);
                succ[b].push(not_taken);
            }
            LaneExit::End => {}
            LaneExit::Indirect => return None,
        }
    }
    // post-dominators (bitsets; a virtual exit after every End)
    let words = n.div_ceil(64);
    let full = vec![u64::MAX; words];
    let mut pdom: Vec<Vec<u64>> = (0..n).map(|b| if succ[b].is_empty() { let mut v = vec![0; words]; v[b / 64] |= 1 << (b % 64); v } else { full.clone() }).collect();
    let mut changed = true;
    while changed {
        changed = false;
        for b in (0..n).rev() {
            if succ[b].is_empty() {
                continue;
            }
            let mut v = full.clone();
            for &t in &succ[b] {
                for w in 0..words {
                    v[w] &= pdom[t][w];
                }
            }
            v[b / 64] |= 1 << (b % 64);
            if v != pdom[b] {
                pdom[b] = v;
                changed = true;
            }
        }
    }
    let mut regions = Vec::new();
    for (d, e) in st.exits.iter().enumerate() {
        let LaneExit::Branch { when, .. } = *e else { continue };
        if !every && (st.wide.contains(&d) || st.bools.support(when).iter().all(|a| matches!(a, Atom::Uniform(_)))) {
            continue; // a wave-wide or uniform branch: all lanes go the same way
        }
        // blocks reachable from the lane branch that do not post-dominate it
        let own = CONSOLE_BRANCHES.get();
        let mut seen = vec![false; n];
        let mut stack: Vec<usize> = succ[d].clone();
        while let Some(b) = stack.pop() {
            if seen[b] || !(own && b == d) && pdom[d][b / 64] >> (b % 64) & 1 == 1 {
                continue;
            }
            seen[b] = true;
            stack.extend(succ[b].iter().copied());
        }
        // [`with_console_branches`]: a branch that is reached again that way closes a loop the
        // lanes go around on their own, so after the first round its own block holds only the
        // lanes still going around. What else is not whole depends on the side the console's
        // wave takes as soon as one lane asks for it ([`Structured::wave_any`]), carrying the
        // other lanes along masked. If that side stays in the loop (a loop each lane leaves on
        // its own), the lanes that left wait where the loop ends and the wave arrives there
        // whole, once. If it is the side that leaves the loop (lanes that step out and come
        // back: a `continue` with work, a `break` that may yet return), the console runs that
        // side's blocks once per round with every lane, but here only the lanes that asked
        // come, each in its own round: those blocks, as far as they lead back to the
        // branch, are not whole either.
        if own && seen[d] {
            seen[d] = true;
            let reach = |from: usize, inside: Option<&[bool]>, back: bool| {
                let mut r = vec![false; n];
                let mut stack = vec![from];
                while let Some(b) = stack.pop() {
                    if std::mem::replace(&mut r[b], true) || inside.is_some_and(|i| !i[b]) {
                        continue;
                    }
                    if back {
                        stack.extend((0..n).filter(|&q| succ[q].contains(&b)));
                    } else {
                        stack.extend(succ[b].iter().copied());
                    }
                }
                r
            };
            let LaneExit::Branch { taken, not_taken, .. } = *e else { unreachable!() };
            let sides = match st.wave_any.get(d).copied().flatten() {
                Some(true) => vec![taken],
                Some(false) => vec![not_taken],
                None => vec![taken, not_taken],
            };
            let before = reach(d, None, true);
            for side in sides {
                if seen[side] && reach(side, Some(&seen), false)[d] {
                    continue; // the wave's side is the loop itself
                }
                let after = reach(side, None, false);
                for b in 0..n {
                    seen[b] |= after[b] && before[b];
                }
            }
        }
        regions.push((d, seen));
    }
    Some(regions)
}

/// Per IR block: it ends in a per-lane branch that is reached again from itself by way of
/// blocks only some lanes run ([`lane_regions`]), and the lanes it lets go come together again
/// with those that stay (the branch has a post-dominator) – the test of a loop each lane
/// leaves on its own. Every lane runs such a block once ([`all_lane_blocks`] counts it in),
/// but a further round holds only the lanes still going around: the threads of a group pass
/// through it a different number of times, and all of them run on behind the loop. None with
/// an indirect exit.
pub(super) fn own_loop_tests(st: &Structured) -> Option<Vec<bool>> {
    own_loop_tests_with(st, None)
}

/// [`own_loop_tests`], respecting `alike`'s uniformity proofs (`Alike::together`)
/// when `by_hash::ALIKE` is active so branches proven uniform across the whole
/// wave are not misclassified as per-lane loop exits.
pub(super) fn own_loop_tests_with(st: &Structured, alike: Option<&super::alike::Alike>) -> Option<Vec<bool>> {
    let n = st.exits.len();
    let succ = |b: usize| -> Vec<usize> {
        match st.exits[b] {
            LaneExit::Jump(t) => vec![t],
            LaneExit::Branch { taken, not_taken, .. } => vec![taken, not_taken],
            LaneExit::End | LaneExit::Indirect => Vec::new(),
        }
    };
    let mut tests = vec![false; n];
    let mut mark = |d: usize, region: &[bool]| {
        // what the branch leads to: its region, and the blocks the region ends at
        let next: Vec<usize> = (0..n).filter(|&b| b == d || region[b]).flat_map(succ).collect();
        let again = region[d] || next.contains(&d);
        let rejoin = next.iter().any(|&b| b != d && !region[b]);
        tests[d] = again && rejoin;
    };
    match alike {
        Some(a) => {
            for (d, region) in &a.regions {
                if !a.together[*d] {
                    mark(*d, region);
                }
            }
        }
        None => {
            for (d, region) in lane_regions(st)? {
                mark(d, &region);
            }
        }
    }
    Some(tests)
}

/// Per IR block: the lanes of a quad are in it together, all of them or none, so quad reads
/// there see the whole quad. No per-lane branch whose lanes can differ within a quad
/// separates the block from the entry: branches on uniform conditions, those the wave takes
/// together, and those whose condition is made of whole-quad answers ([`Atom::Quad`],
/// [`Atom::QuadLive`]) do not. A kill's way out ([`Atom::QuadLive`]) is not followed: a
/// quad takes it whole, or no lane does ([`Lower::quad_live`]), so it does not keep the
/// lanes of another branch from meeting again. None with an indirect exit.
pub(super) fn quad_blocks(st: &Structured) -> Option<Vec<bool>> {
    let n = st.exits.len();
    let by_quad = |d: usize, when: Bool| {
        st.wide.contains(&d)
            || st.bools.support(when).iter().all(|a| matches!(a, Atom::Uniform(_) | Atom::Quad(_) | Atom::QuadLive(_)))
    };
    let kill = |when: Bool| st.bools.support(when).iter().any(|a| matches!(a, Atom::QuadLive(_)));
    let mut succ: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (b, e) in st.exits.iter().enumerate() {
        match *e {
            LaneExit::Jump(t) => succ[b].push(t),
            // (the way out of a kill: the side the lanes of a quad without a live lane take)
            LaneExit::Branch { when, taken, not_taken } if by_quad(b, when) && kill(when) => {
                let leaves = |t: usize| matches!(st.exits[t], LaneExit::End);
                match (leaves(taken), leaves(not_taken)) {
                    (true, false) => succ[b].push(not_taken),
                    (false, true) => succ[b].push(taken),
                    _ => succ[b].extend([taken, not_taken]),
                }
            }
            LaneExit::Branch { taken, not_taken, .. } => succ[b].extend([taken, not_taken]),
            LaneExit::End => {}
            LaneExit::Indirect => return None,
        }
    }
    // post-dominators (bitsets; a virtual exit after every End)
    let words = n.div_ceil(64);
    let full = vec![u64::MAX; words];
    let mut pdom: Vec<Vec<u64>> = (0..n)
        .map(|b| {
            let mut v = if succ[b].is_empty() { vec![0; words] } else { full.clone() };
            v[b / 64] |= 1 << (b % 64);
            v
        })
        .collect();
    let mut changed = true;
    while changed {
        changed = false;
        for b in (0..n).rev().filter(|&b| !succ[b].is_empty()) {
            let mut v = full.clone();
            for &t in &succ[b] {
                for w in 0..words {
                    v[w] &= pdom[t][w];
                }
            }
            v[b / 64] |= 1 << (b % 64);
            if v != pdom[b] {
                pdom[b] = v;
                changed = true;
            }
        }
    }
    let mut whole = vec![true; n];
    for (d, e) in st.exits.iter().enumerate() {
        let LaneExit::Branch { when, .. } = *e else { continue };
        if by_quad(d, when) {
            continue;
        }
        // the blocks reachable from the branch that do not post-dominate it
        let mut seen = vec![false; n];
        let mut stack = succ[d].clone();
        while let Some(b) = stack.pop() {
            if seen[b] || pdom[d][b / 64] >> (b % 64) & 1 == 1 {
                continue;
            }
            seen[b] = true;
            stack.extend(succ[b].iter().copied());
        }
        for b in (0..n).filter(|&b| seen[b]) {
            whole[b] = false;
        }
    }
    Some(whole)
}

/// Scalars (SGPR values that are not lane masks, and SCC) written where only some lanes run
/// (in the region of a per-lane branch) and read where the others run too: (code offset of
/// the block that writes, of the block that reads). A thread that was not in the region
/// holds another value there than one that was, where the console has one value for the
/// wave; a wave-wide branch, a scalar branch or an exchange that depends on such a value
/// would not be the same in every thread. None with an indirect exit.
pub(super) fn scalar_escapes(p: &Program, st: &Structured) -> Option<Vec<(usize, usize)>> {
    let is_mask = |v: Value| st.masks.contains_key(&v) || st.highs.contains_key(&v);
    let scalar = |r: Reg, v: Value| match r {
        Reg::S(c) => c != EXEC && c != EXEC + 1 && !is_mask(v),
        Reg::Scc => !st.scc_some.contains_key(&v),
        _ => false,
    };
    let mut def: HashMap<Value, usize> = HashMap::new();
    for (b, block) in p.blocks.iter().enumerate() {
        for phi in &block.phis {
            if scalar(phi.reg, phi.value) {
                def.insert(phi.value, b);
            }
        }
        for inst in &block.insts {
            for &(r, w) in &inst.writes {
                if scalar(r, w) {
                    def.insert(w, b);
                }
            }
        }
    }
    let mut out = Vec::new();
    for (_, region) in lane_regions(st)? {
        let inside = |b: usize| region.get(b).copied().unwrap_or(false);
        for (b, block) in p.blocks.iter().enumerate() {
            if inside(b) {
                continue;
            }
            for phi in &block.phis {
                // (a join outside the region takes what the region's edges bring)
                for &q in &block.preds {
                    if inside(q) && scalar(phi.reg, phi.value) {
                        out.push((p.blocks[q].offset, p.blocks[b].offset));
                    }
                }
            }
            for inst in &block.insts {
                for &(_, v) in &inst.reads {
                    if let Some(&d) = def.get(&v)
                        && inside(d)
                    {
                        out.push((p.blocks[d].offset, p.blocks[b].offset));
                    }
                }
            }
        }
    }
    out.sort_unstable();
    out.dedup();
    Some(out)
}

/// The per-lane branches (by block) whose regions hold a block of `needs` (blocks where two
/// host waves must meet, [`take_needs`]): the ones to take wave-wide
/// ([`crate::structure::structure_wide`]) so that every lane runs those blocks. None if one
/// of them is a branch whose wave-wide meaning is not known ([`Structured::wave_any`]).
pub(super) fn branches_around(st: &Structured, needs: &[usize]) -> Option<Vec<usize>> {
    let mut out = Vec::new();
    for (d, region) in lane_regions(st)? {
        if needs.iter().any(|&b| region.get(b).copied().unwrap_or(false)) {
            st.wave_any.get(d).copied().flatten()?;
            out.push(d);
        }
    }
    Some(out)
}

/// [`branches_around`] for the program being emitted: with `by_hash::ALIKE`, the branches
/// at which lanes may part are those [`super::alike`] finds.
#[allow(dead_code)]
pub(super) fn branches_around_of(
    p: &Program,
    st: &Structured,
    res: &crate::resource::Resources,
    needs: &[usize],
) -> Option<Vec<usize>> {
    branches_and_latches(p, st, res, needs).map(|(out, _)| out)
}

/// [`branches_around_of`], and of them every selected test of a loop each lane leaves on its
/// own ([`Structured::latched`]), tracked independently of branch-list deduplication so
/// `Structured::latched` still guards idle LDS reads when `branches_around` selected the
/// latch first.
pub(super) fn branches_and_latches(
    p: &Program,
    st: &Structured,
    res: &crate::resource::Resources,
    needs: &[usize],
) -> Option<(Vec<usize>, Vec<usize>)> {
    let alike = if super::by_hash::current_lowering().alike {
        Some(super::alike::find(p, st, &res.waterfall.reads)?)
    } else {
        None
    };
    let mut out = match &alike {
        Some(a) => a.branches_around(p, st, needs)?,
        None => branches_around(st, needs)?,
    };
    let tests = own_loop_tests_with(st, alike.as_ref())?;
    let mut added = Vec::new();
    for d in own_latches_with(st, &tests, needs) {
        if !out.contains(&d) {
            out.push(d);
        }
        if !added.contains(&d) {
            added.push(d);
        }
    }
    for &d in &out {
        if tests.get(d).copied().unwrap_or(false) && !added.contains(&d) {
            added.push(d);
        }
    }
    Some((out, added))
}

#[cfg(test)]
thread_local! {
    /// Tests: [`own_latches`] finds none (the translation as before fix A).
    pub(super) static NO_OWN_LATCHES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The blocks of `needs` that are the test of a loop each lane leaves on its own
/// ([`own_loop_tests`]) and whose branch has a known wave-wide meaning
/// ([`Structured::wave_any`]): no branch's region holds such a block (it post-dominates
/// itself), but its own branch is what parts the lanes there. Taken wave-wide it is the
/// console's latch (`s_cbranch_execnz`, `vccnz`, SCC of a mask operation): the whole wave
/// goes around while some lane of its 64 is left, the lanes that left carried along with
/// their EXEC bit clear ([`crate::structure::structure_wide`]), so both host waves pass the
/// test, and every meeting in it, equally often.
#[allow(dead_code)]
pub(super) fn own_latches(st: &Structured, needs: &[usize]) -> Vec<usize> {
    let Some(tests) = own_loop_tests(st) else { return Vec::new() };
    own_latches_with(st, &tests, needs)
}

fn own_latches_with(st: &Structured, tests: &[bool], needs: &[usize]) -> Vec<usize> {
    #[cfg(test)]
    if NO_OWN_LATCHES.get() {
        return Vec::new();
    }
    needs
        .iter()
        .copied()
        .filter(|&b| tests.get(b).copied().unwrap_or(false) && st.wave_any.get(b).copied().flatten().is_some())
        .collect()
}

/// Whether a refusal is of code that needs every lane of the wave where it stands (two host
/// waves meeting there), which the other forms of the program may give it.
pub(super) fn needs_every_lane(what: &str) -> bool {
    what.ends_with("where not every lane runs") || what == MASK_ELSEWHERE
}

/// The blocks where the last lowering on this thread wanted every lane and did not have it
/// (its "... where not every lane runs" refusals), which it forgets.
pub(super) fn take_needs() -> Vec<usize> {
    NEEDS.take()
}

thread_local! {
    /// [`take_live_quads`].
    static LIVE_QUADS: std::cell::Cell<[u32; 2]> = const { std::cell::Cell::new([0; 2]) };
}

/// The kills of the lowerings on this thread since the last call whose branch a lane takes
/// by its quad ([`Lower::quad_live`]): those whose quads with no live lane leave there, and
/// those whose lanes all go on (the kill sits where a quad's lanes may be apart).
pub(super) fn take_live_quads() -> [u32; 2] {
    LIVE_QUADS.take()
}

fn need(block: usize) {
    NEEDS.with_borrow_mut(|n| {
        if !n.contains(&block) {
            n.push(block);
        }
    });
}

/// VGPR values that are the same in every lane holding them (`all` is [`all_lane_blocks`]):
/// written by an instruction every arriving lane runs (no guard), lane by lane, from scalars,
/// constants and such values; or loaded from an address made of them. The compiler keeps
/// wave-uniform data in VGPRs and fetches it with `v_readfirstlane`.
/// shortcut: a value joined by a phi counts only where every predecessor is a block all lanes
/// run (no lane branch can have split the arriving lanes); loop-carried values never do.
pub(super) fn lane_uniform(p: &Program, st: &Structured, all: &[bool]) -> HashSet<Value> {
    let is_mask = |v: Value| st.masks.contains_key(&v) || st.highs.contains_key(&v);
    let mut same: HashSet<Value> = HashSet::new();
    for b in crate::ir::reverse_postorder(&p.blocks) {
        let block = &p.blocks[b];
        let whole = block.preds.iter().all(|&q| all.get(q).copied().unwrap_or(false));
        for phi in &block.phis {
            if matches!(phi.reg, Reg::V(_)) && whole && phi.args.iter().all(|a| same.contains(a)) {
                same.insert(phi.value);
            }
        }
        for (i, inst) in block.insts.iter().enumerate() {
            let name = inst.name();
            let ops: Vec<Operand> = match &inst.fields {
                Fields::Valu(v)
                    if v.dpp.is_none()
                        && v.sdwa.is_none()
                        && !name.starts_with("v_mbcnt")
                        && !name.starts_with("v_cmpx")
                        && !name.contains("lane") =>
                {
                    v.src.clone()
                }
                _ => continue,
            };
            if st.guards[b][i].is_some() {
                continue; // lanes outside EXEC keep another value
            }
            let alike = ops.iter().all(|op| match *op {
                Operand::Vector { reg, .. } => {
                    // every dword of the operand the instruction reads from that register on
                    let read: Vec<Value> =
                        inst.reads.iter().filter(|r| matches!(r.0, Reg::V(x) if x >= reg)).map(|r| r.1).collect();
                    !read.is_empty() && read.iter().all(|x| same.contains(x))
                }
                // a scalar is one value; a lane mask is not, unless a compare of such values made it
                Operand::Scalar { code, .. } if code != NULL => {
                    inst.read(Reg::S(code)).is_none_or(|x| !is_mask(x) || same.contains(&x))
                }
                _ => true,
            });
            if alike {
                same.extend(inst.writes.iter().filter(|w| w.0 != Reg::Scc).map(|w| w.1));
            }
        }
    }
    same
}

/// VGPR values made of scalars ([`scalar_made`]).
#[derive(Default)]
struct Made {
    /// The instructions and VGPR joins that make such a value.
    makes: HashSet<Value>,
    /// The instructions among them, by site: evaluated once more in every lane, whatever EXEC.
    evals: HashSet<(usize, usize)>,
    /// `v_readfirstlane_b32` sites that read one where the lanes in EXEC hold it.
    reads: HashSet<(usize, usize)>,
}

/// The compiler computes with scalars in VGPRs (a float operation has no scalar form) and
/// takes the result back with `v_readfirstlane_b32`: every lane in EXEC holds the same number,
/// a function of scalars. Two host waves need not exchange such a read (two or four group
/// barriers): each lane computes the number itself, with the operation's operands replaced by
/// the numbers they were made as, whether it is in EXEC or not (a lane outside EXEC keeps
/// its register, which the value proper still says).
///
/// A value is made of scalars when a plain operation (or a buffer load at such an address)
/// writes it from constants, scalars the whole console wave shares, and such values; or a
/// join brings such values over edges the wave takes together (`all`: the blocks every lane
/// runs). An operand, and the read at the end, must stand where the lanes in EXEC all hold
/// the made number: the write was not masked (every lane that passed it has it), or it was
/// masked by an EXEC that holds every lane of the EXEC here and that no block between the
/// two can have changed (`covers`).
/// `shared` are the scalars that are not the wave's: a waterfall loop's first-lane reads and
/// what a loop over a wave OR's own bits keeps per host wave, with all that derives from them.
// shortcut: with no lane in EXEC the console's first-lane read gives lane 0's register, which
// such a lane does not hold as made; the made number is given all the same. The compiler reads
// a first lane only for values it uses under that EXEC.
fn scalar_made(p: &Program, st: &Structured, all: &[bool], per_lane: &[Value]) -> Made {
    const PLAIN: &[&str] = &[
        "v_mov_b32", "v_add_f32", "v_sub_f32", "v_subrev_f32", "v_mul_f32", "v_mul_legacy_f32",
        "v_rcp_f32", "v_rcp_iflag_f32", "v_rsq_f32", "v_sqrt_f32", "v_max_f32", "v_min_f32",
        "v_fma_f32", "v_mad_f32", "v_mad_legacy_f32", "v_cvt_f32_u32", "v_cvt_f32_i32",
        "v_cvt_u32_f32", "v_cvt_i32_f32", "v_add_nc_u32", "v_sub_nc_u32", "v_subrev_nc_u32",
        "v_mul_lo_u32", "v_mul_hi_u32", "v_lshlrev_b32", "v_lshrrev_b32", "v_ashrrev_i32",
        "v_and_b32", "v_or_b32", "v_xor_b32", "v_not_b32", "v_lshl_add_u32", "v_add3_u32",
        "v_min_u32", "v_max_u32", "v_floor_f32", "v_trunc_f32", "v_rndne_f32", "v_ceil_f32",
        "v_cvt_f32_f16", "v_cvt_f32_ubyte0", "v_cvt_f32_ubyte1", "v_cvt_f32_ubyte2",
        "v_cvt_f32_ubyte3", "v_fma_mix_f32",
    ];
    let n = p.blocks.len();
    let is_mask = |v: Value| st.masks.contains_key(&v) || st.highs.contains_key(&v);
    // scalars that derive from a per-lane or per-host-wave scalar (through scalars: what a
    // VGPR or a lane mask gives back to a scalar is a first lane, a lane or a ballot)
    let scalar = |r: Reg| matches!(r, Reg::Scc) || matches!(r, Reg::S(c) if c != EXEC && c != EXEC + 1);
    let mut tainted: HashSet<Value> = per_lane.iter().copied().collect();
    let mut def: HashMap<Value, usize> = HashMap::new();
    for (b, block) in p.blocks.iter().enumerate() {
        def.extend(block.phis.iter().map(|phi| (phi.value, b)));
        def.extend(block.insts.iter().flat_map(|i| i.writes.iter().map(move |w| (w.1, b))));
    }
    let mut changed = !tainted.is_empty();
    while changed {
        changed = false;
        for block in &p.blocks {
            for phi in &block.phis {
                if scalar(phi.reg) && phi.args.iter().any(|a| tainted.contains(a)) {
                    changed |= tainted.insert(phi.value);
                }
            }
            for inst in &block.insts {
                if inst.reads.iter().any(|r| scalar(r.0) && tainted.contains(&r.1)) {
                    for w in inst.writes.iter().filter(|w| scalar(w.0)) {
                        changed |= tainted.insert(w.1);
                    }
                }
            }
        }
    }
    // The blocks that can run after block `from` before one of `walls` runs again (the walls
    // themselves where reached).
    let onward = |from: usize, walls: &[(usize, usize)]| -> Vec<bool> {
        let mut seen = vec![false; n];
        let mut stack = p.blocks[from].exit.successors();
        while let Some(x) = stack.pop() {
            if !std::mem::replace(&mut seen[x], true) && !walls.iter().any(|w| w.0 == x) {
                stack.extend(p.blocks[x].exit.successors());
            }
        }
        seen
    };
    // Whether the lanes in EXEC at `at` were in EXEC at each of `sites` (the writes a made
    // value comes from; a lane that holds the value passed the one that wrote it last).
    let bools = std::cell::RefCell::new(st.bools.clone());
    let covers = |sites: &[(usize, usize)], at: (usize, usize)| -> bool {
        let here = st.guards[at.0][at.1];
        sites.iter().all(|&(b, i)| {
            let there = st.guards[b][i];
            let Some(g) = there else {
                return true; // no lane passed that write outside EXEC
            };
            // EXEC here is that EXEC or a part of it (as functions of the lanes' mask bits;
            // what holds in every lane that enters this block counts for the lanes here)
            if there != here
                && !here.is_some_and(|h| bools.borrow_mut().implies(h, g))
                && !bools.borrow_mut().implies(st.reach[at.0], g)
            {
                return false;
            }
            if b == at.0 && i < at.1 {
                return true;
            }
            // That function names the same lanes as it did at the write, unless a value it
            // reads was written anew on the way from that write to here. A way that passes
            // another of the writes does not count: the value is then that one's.
            let after = onward(b, sites);
            st.bools.support(g).iter().all(|a| {
                a.values().all(|v| {
                    def.get(&v).is_none_or(|&d| {
                        !after[d] || !(d == at.0 || !sites.iter().any(|w| w.0 == d) && onward(d, sites)[at.0])
                    })
                })
            })
        })
    };
    let sections: Vec<_> = (0..n).map(|b| super::wave::sections(p, b)).collect();
    let mut sites: HashMap<Value, Vec<(usize, usize)>> = HashMap::new();
    let mut out = Made::default();
    let order = crate::ir::reverse_postorder(&p.blocks);
    let mut changed = true;
    while changed {
        changed = false;
        for &b in &order {
            let block = &p.blocks[b];
            for phi in &block.phis {
                if !matches!(phi.reg, Reg::V(_))
                    || sites.contains_key(&phi.value)
                    || !block.preds.iter().all(|&q| all.get(q).copied().unwrap_or(false))
                    || !phi.args.iter().all(|a| sites.contains_key(a))
                {
                    continue;
                }
                let mut from: Vec<(usize, usize)> = phi.args.iter().flat_map(|a| sites[a].clone()).collect();
                from.sort_unstable();
                from.dedup();
                sites.insert(phi.value, from);
                out.makes.insert(phi.value);
                changed = true;
            }
            for (i, inst) in block.insts.iter().enumerate() {
                let name = inst.name();
                if sections[b].iter().any(|(s, sec)| i > *s && i < sec.end) {
                    continue;
                }
                let made_at = |reg: u8, sites: &HashMap<Value, Vec<(usize, usize)>>, covers: &dyn Fn(&[(usize, usize)], (usize, usize)) -> bool| {
                    inst.read(Reg::V(reg)).is_some_and(|y| sites.get(&y).is_some_and(|s| covers(s, (b, i))))
                };
                if name == "v_readfirstlane_b32" {
                    if let Fields::Valu(v) = &inst.fields
                        && let Some(&Operand::Vector { reg, .. }) = v.src.first()
                        && made_at(reg, &sites, &covers)
                    {
                        changed |= out.reads.insert((b, i));
                    }
                    continue;
                }
                if out.evals.contains(&(b, i)) {
                    continue;
                }
                // (scalars: the wave's own, and no lane mask but EXEC)
                if inst.reads.iter().any(|&(r, x)| scalar(r) && (tainted.contains(&x) || is_mask(x)))
                    || inst.writes.iter().any(|w| !matches!(w.0, Reg::V(_)))
                    || inst.writes.is_empty()
                {
                    continue;
                }
                let ok = match &inst.fields {
                    Fields::Valu(v) => {
                        PLAIN.contains(&name)
                            && v.dpp.is_none()
                            && v.sdwa.is_none()
                            && inst.writes.len() == 1
                            && matches!(v.dst, Some(Operand::Vector { dwords: 1, .. }))
                            && v.src.iter().all(|op| match *op {
                                Operand::Vector { reg, dwords } => dwords == 1 && made_at(reg, &sites, &covers),
                                Operand::Scalar { .. } | Operand::Const(_) | Operand::Literal(_) => true,
                                _ => false,
                            })
                    }
                    Fields::Buffer { addr, soffset, offen, idxen, lds, tfe, .. } => {
                        name.starts_with("buffer_load_")
                            && !lds
                            && !tfe
                            && matches!(soffset, Operand::Scalar { .. } | Operand::Const(_))
                            && match *addr {
                                Operand::Vector { reg, dwords } if *offen || *idxen => {
                                    (0..dwords).all(|k| made_at(reg + k, &sites, &covers))
                                }
                                _ => true,
                            }
                    }
                    Fields::Image { addr, .. } => {
                        matches!(name, "image_load" | "image_load_mip")
                            && addr.iter().all(|op| match *op {
                                Operand::Vector { reg, dwords } => (0..dwords).all(|k| made_at(reg + k, &sites, &covers)),
                                _ => false,
                            })
                    }
                    _ => false,
                };
                if ok {
                    for w in &inst.writes {
                        sites.insert(w.1, vec![(b, i)]);
                        out.makes.insert(w.1);
                    }
                    out.evals.insert((b, i));
                    changed = true;
                }
            }
        }
    }
    out
}

/// What a register value holds, for [`wave_local`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wave {
    /// Nothing that depends on how the threads are divided into waves.
    Plain,
    /// The number of the wave's first lane in a mask (`s_ff1`).
    First,
    /// A reduction over the wave's lanes: a count, a sum, a minimum...
    Total(super::wave::Op),
    /// A count or sum over the lanes below this one.
    Prefix,
    /// Derived from what a first-lane atomic returned: the slots the wave reserved.
    Base,
    /// A mix the idiom does not make.
    Mixed,
}

/// Whether a console wave64 program may run with each host wave as a wave of its own
/// ([`with_local_waves`]): its wave-wide values are used only as the allocation idiom uses
/// them, which does not care how the threads are divided into waves. A first-lane number only
/// picks the first lane; a count or sum only goes into that lane's atomic on a shared counter;
/// a prefix only goes onto the base that atomic returned; the first lane does nothing else.
/// Anything else done with them takes one wave to be the whole thread group (a tile's result,
/// say) and is refused, with the offset and what was found.
/// Lane masks read as numbers by other instructions and lane reads outside whole-wave sections
/// are stopped by the lowering itself.
// shortcut: `v_readfirstlane` of a value that differs between lanes is taken as it is (this
// host wave's first lane), and a guarded write of a plain value over a wave-dependent one is
// the only mix of old and new lanes that is looked at.
pub(super) fn wave_local(p: &Program, st: &Structured) -> Result<(), (usize, &'static str)> {
    use super::wave::{Op, Shape};
    const FIRST: Why = "a wave's first-lane number used as data";
    const TOTAL: Why = "a count or sum over the wave used as data";
    const PREFIX: Why = "a count or sum over the lanes below used without a reserved base";
    const MIXED: Why = "a value that depends on the wave on some paths only";
    const EFFECT: Why = "a write by the wave's first lane other than its reservation";
    // by hash ([`super::by_hash::OWN_BARRIERS`]): the reservation may be on a counter in LDS
    let lds_counter = super::by_hash::current_lowering().own_barriers.is_some();
    fn of(kind: &HashMap<Value, Wave>, v: Option<Value>) -> Wave {
        v.and_then(|v| kind.get(&v).copied()).unwrap_or(Wave::Plain)
    }
    fn put(kind: &mut HashMap<Value, Wave>, v: Value, k: Wave) {
        if k == Wave::Plain {
            kind.remove(&v);
        } else {
            kind.insert(v, k);
        }
    }
    let wild = |k: Wave| !matches!(k, Wave::Plain | Wave::Base);
    let why = |k: Wave| match k {
        Wave::First => FIRST,
        Wave::Total(_) => TOTAL,
        Wave::Prefix => PREFIX,
        _ => MIXED,
    };
    // a mask (by its low dword) under which only a wave's first lane runs
    let first_mask = |firsts: &HashSet<Value>, m: Option<Value>| {
        m.and_then(|m| st.masks.get(&m)).is_some_and(|&b| {
            st.bools
                .support(b)
                .iter()
                .any(|a| matches!(a, Atom::Lane(v) if firsts.contains(v)))
        })
    };
    // One instruction outside a section: the kind of what it writes, and whether it is a
    // first lane's reservation.
    let step = |inst: &Inst, kind: &HashMap<Value, Wave>, firsts: &mut HashSet<Value>| -> Result<(Wave, bool), Why> {
        let name = inst.name();
        let val = |op: &Operand| match *op {
            Operand::Vector { reg, .. } => inst.read(Reg::V(reg)),
            Operand::Scalar { code, .. } if code != NULL => inst.read(Reg::S(code)),
            _ => None,
        };
        let ops: Vec<Operand> = match &inst.fields {
            Fields::Valu(v) => v.src.clone(),
            Fields::Sop { dst, src, .. } => {
                let mut o = src.clone();
                if matches!(name, "s_addk_i32" | "s_mulk_i32") {
                    o.extend(dst.iter().copied());
                }
                o
            }
            Fields::Buffer { data, .. } if name.contains("_atomic_") || name.contains("_store_") => {
                data.iter().copied().collect()
            }
            Fields::Ds { data, .. } if name == "ds_add_rtn_u32" && lds_counter => data.clone(),
            _ => Vec::new(),
        };
        let kinds: Vec<Wave> = ops.iter().map(|o| of(kind, val(o))).collect();
        // Everything else it reads (addresses, descriptors, SCC, the high dwords of wide
        // operands) must not depend on the wave. Not EXEC, and not the old value of a VGPR it
        // writes, which only the lanes outside EXEC keep.
        let named: Vec<Value> = ops.iter().filter_map(&val).collect();
        for &(r, v) in &inst.reads {
            let kept = matches!(r, Reg::V(_)) && inst.writes.iter().any(|w| w.0 == r);
            if matches!(r, Reg::S(c) if c == EXEC || c == EXEC + 1) || kept || named.contains(&v) {
                continue;
            }
            let k = of(kind, Some(v));
            if wild(k) {
                return Err(why(k));
            }
        }
        let w = kinds.iter().copied().find(|&k| wild(k)).unwrap_or(Wave::Mixed);
        let sum = |k: Wave| k == Wave::Total(Op::AddU);
        let is_mask = |o: &Operand| {
            val(o).is_some_and(|v| st.masks.contains_key(&v) || st.highs.contains_key(&v))
        };
        let mut reserved = false;
        let out = match (name, &kinds[..]) {
            ("s_ff1_i32_b64" | "s_ff1_i32_b32", _) if ops.first().is_some_and(is_mask) => Wave::First,
            ("s_bcnt1_i32_b64" | "s_bcnt1_i32_b32", _) if ops.first().is_some_and(is_mask) => {
                Wave::Total(Op::AddU)
            }
            // bits of a mask below the lane; with -1 for the mask, the lane's number
            ("v_mbcnt_lo_u32_b32" | "v_mbcnt_hi_u32_b32", [_, b]) => {
                match (matches!(ops[0], Operand::Scalar { .. }), *b) {
                    (_, Wave::Prefix) | (true, Wave::Plain | Wave::Base) => Wave::Prefix,
                    (false, Wave::Plain | Wave::Base) => Wave::Plain,
                    (_, k) => return Err(why(k)),
                }
            }
            // nothing wave-dependent goes in; what derives from a reserved base stays marked
            _ if !kinds.iter().any(|&k| wild(k)) => {
                let derives = matches!(inst.fields, Fields::Valu(_) | Fields::Sop { .. });
                if derives && kinds.contains(&Wave::Base) { Wave::Base } else { Wave::Plain }
            }
            ("v_mov_b32" | "s_mov_b32", [k]) => *k,
            ("v_cmp_eq_i32" | "v_cmp_eq_u32" | "v_cmpx_eq_i32" | "v_cmpx_eq_u32", [a, b]) => {
                // the lane whose own number is the first lane's
                let lane = match (*a, *b) {
                    (Wave::First, k) if !wild(k) => &ops[1],
                    (k, Wave::First) if !wild(k) => &ops[0],
                    _ => return Err(why(w)),
                };
                if !matches!(lane, Operand::Vector { .. }) {
                    return Err(FIRST);
                }
                let mask = match &inst.fields {
                    _ if name.starts_with("v_cmpx") => inst.write(Reg::S(EXEC)),
                    Fields::Valu(v) => match v.dst {
                        Some(Operand::Scalar { code, .. }) => inst.write(Reg::S(code)),
                        _ => None,
                    },
                    _ => None,
                };
                firsts.extend(mask);
                Wave::Plain
            }
            ("v_add_nc_u32" | "s_add_i32", [a, b]) => match (*a, *b) {
                (Wave::Prefix, Wave::Base) | (Wave::Base, Wave::Prefix) => Wave::Base,
                (Wave::Prefix, Wave::Plain | Wave::Prefix) | (Wave::Plain, Wave::Prefix) => Wave::Prefix,
                (x, y) if sum(x) && sum(y) => x,
                _ => return Err(why(w)),
            },
            ("v_sub_nc_u32" | "s_sub_i32", [a, b]) => match (*a, *b) {
                (Wave::Base, Wave::Prefix) => Wave::Base,
                (Wave::Prefix, Wave::Plain) => Wave::Prefix,
                (Wave::Plain, y) if sum(y) && matches!(ops[0], Operand::Const(128)) => y,
                _ => return Err(why(w)),
            },
            ("s_mul_i32" | "v_mul_lo_u32" | "v_mul_u32_u24", [a, b]) => match (*a, *b) {
                (x, Wave::Plain) | (Wave::Plain, x) if sum(x) || x == Wave::Prefix => x,
                _ => return Err(why(w)),
            },
            ("s_lshl_b32", [x, Wave::Plain]) | ("v_lshlrev_b32", [Wave::Plain, x])
                if sum(*x) || *x == Wave::Prefix =>
            {
                *x
            }
            ("v_lshl_add_u32", [Wave::Prefix, Wave::Plain, c]) if !wild(*c) => {
                if *c == Wave::Base { Wave::Base } else { Wave::Prefix }
            }
            // The multiply and the add above in one instruction: a prefix times a plain size,
            // onto the reserved base or not. The compiler makes it where every lane takes the
            // same number of slots (the first lane reserves count * size, each lane takes
            // base + prefix * size; CS_ScanMip0-3 at 0x6b4 / 0x61c).
            ("v_mad_u32_u24", [Wave::Prefix, Wave::Plain, c] | [Wave::Plain, Wave::Prefix, c]) if !wild(*c) => {
                if *c == Wave::Base { Wave::Base } else { Wave::Prefix }
            }
            // the same on a counter in the group's LDS, which every wave of the group shares
            ("ds_add_rtn_u32", [Wave::Total(Op::AddU)]) if lds_counter => {
                if !first_mask(firsts, inst.read(Reg::S(EXEC))) {
                    return Err(TOTAL);
                }
                reserved = true;
                Wave::Base
            }
            // the reservation: the first lane adds its wave's total to a shared counter
            (_, [Wave::Total(op)]) if name.contains("_atomic_") => {
                let want = match op {
                    Op::AddU => "buffer_atomic_add",
                    Op::MinU => "buffer_atomic_umin",
                    Op::MaxU => "buffer_atomic_umax",
                    Op::MinI => "buffer_atomic_smin",
                    Op::MaxI => "buffer_atomic_smax",
                    Op::Or => "buffer_atomic_or",
                    Op::And => "buffer_atomic_and",
                    Op::Xor => "buffer_atomic_xor",
                    _ => "",
                };
                if name != want || !first_mask(firsts, inst.read(Reg::S(EXEC))) {
                    return Err(TOTAL);
                }
                reserved = true;
                Wave::Base
            }
            _ => return Err(why(w)),
        };
        Ok((out, reserved))
    };
    let sections: Vec<_> = (0..p.blocks.len()).map(|b| super::wave::sections(p, b)).collect();
    let order = crate::ir::reverse_postorder(&p.blocks);
    let pass = |kind: &mut HashMap<Value, Wave>, firsts: &mut HashSet<Value>, check: bool| -> Result<(), (usize, Why)> {
        // Values a guarded write made plain in its own lanes only, with the block and the
        // guard: the lanes outside the guard keep a wave-dependent old value.
        let mut own: HashMap<Value, (usize, Bool)> = HashMap::new();
        for &b in &order {
            let block = &p.blocks[b];
            for phi in &block.phis {
                let mut k = Wave::Plain;
                for (n, &a) in phi.args.iter().enumerate() {
                    let x = of(kind, Some(a));
                    k = match (k, x) {
                        _ if n == 0 => x,
                        (k, x) if k == x => k,
                        (Wave::Plain, m @ (Wave::Base | Wave::Prefix))
                        | (m @ (Wave::Base | Wave::Prefix), Wave::Plain) => m,
                        _ => Wave::Mixed,
                    };
                }
                put(kind, phi.value, k);
            }
            for (i, inst) in block.insts.iter().enumerate() {
                // inside a whole-wave section: what the simulation found each value to be
                if let Some((_, sec)) = sections[b].iter().find(|(s, sec)| i > **s && i < sec.end) {
                    for &(_, w) in &inst.writes {
                        let k = match sec.shapes.get(&w) {
                            None => Wave::Mixed,
                            Some(&Shape::K(_)) => Wave::Plain,
                            Some(&Shape::Value(v)) => of(kind, Some(v)),
                            Some(&Shape::Masked(src, _, _)) => of(kind, Some(src)),
                            Some(&Shape::Active(op, src, mask, _)) => match of(kind, Some(src)) {
                                Wave::Plain | Wave::Base => Wave::Total(op),
                                // the first lane's own sum of a total is that total
                                Wave::Total(o) if o == op && first_mask(firsts, Some(mask)) => Wave::Total(op),
                                _ => Wave::Mixed,
                            },
                            Some(&Shape::Prefix(Op::AddU, src, mask, _, _)) => match of(kind, Some(src)) {
                                Wave::Plain | Wave::Base => Wave::Prefix,
                                Wave::Total(Op::AddU) if first_mask(firsts, Some(mask)) => Wave::Prefix,
                                _ => Wave::Mixed,
                            },
                            Some(_) => Wave::Mixed,
                        };
                        put(kind, w, k);
                    }
                    continue;
                }
                let name = inst.name();
                if name.starts_with("s_cbranch") {
                    continue; // with the block's exit, below
                }
                // An instruction under the same guard in the same block reads such a value only
                // in the lanes that hold the plain one (a guard is a function of register
                // values, which one run of a block does not change): plain to it.
                let held: Vec<Value> = match st.guards[b][i] {
                    Some(g) => inst
                        .reads
                        .iter()
                        .map(|r| r.1)
                        .filter(|v| {
                            own.get(v) == Some(&(b, g)) && kind.get(v) == Some(&Wave::Mixed)
                        })
                        .collect(),
                    None => Vec::new(),
                };
                for v in &held {
                    kind.remove(v);
                }
                let stepped = step(inst, kind, firsts);
                for &v in &held {
                    kind.insert(v, Wave::Mixed);
                }
                let (k, reserved) = match stepped {
                    Ok(r) => r,
                    Err(why) if check => return Err((inst.machine.offset, why)),
                    Err(_) => (Wave::Mixed, false),
                };
                // the same test as `Lower::inst`'s `effect`
                let effect = matches!(inst.fields, Fields::Exp { .. })
                    || matches!(inst.fields, Fields::Flat { .. }) && !name.starts_with("global_load_")
                    || name.contains("store")
                    || name.contains("atomic")
                    || matches!(inst.fields, Fields::Ds { .. })
                        && !(name.starts_with("ds_read")
                            || name.starts_with("ds_swizzle")
                            || name.contains("permute"));
                if check && effect && !reserved && first_mask(firsts, inst.read(Reg::S(EXEC))) {
                    return Err((inst.machine.offset, EFFECT));
                }
                let guard = st.guards[b][i];
                for &(r, w) in &inst.writes {
                    let mut kw = match r {
                        // "some lane is counted" keeps the count's kind; any other SCC is one bit of data
                        Reg::Scc if !name.starts_with("s_bcnt1") => {
                            if wild(k) { Wave::Mixed } else { Wave::Plain }
                        }
                        _ => k,
                    };
                    // A guarded write leaves the old value in the lanes outside EXEC: mixed,
                    // but plain to what reads it under the same guard (`own`). The compiler
                    // reuses a register that held a prefix for the record the lanes store
                    // (CS_TemporalResolve2_Opaque_FrameStatistics at 0x2098: v4, the count
                    // below from 0x2060, becomes a copy of the record under the guard of the
                    // store at 0x20a4).
                    if let Some(g) = guard
                        && matches!(r, Reg::V(_))
                        && kw == Wave::Plain
                    {
                        let old = inst.read(r);
                        let was = of(kind, old);
                        if matches!(was, Wave::First | Wave::Total(_) | Wave::Prefix)
                            || was == Wave::Mixed && old.is_some_and(|o| own.contains_key(&o))
                        {
                            kw = Wave::Mixed;
                            own.insert(w, (b, g));
                        }
                    }
                    put(kind, w, kw);
                }
            }
            // a branch on "some lane is counted": fine where the structure made it the lane's
            // own bit (the mask is EXEC under a scalar condition)
            if check
                && let Some(last) = block.insts.last()
                && last.name().starts_with("s_cbranch_scc")
                && let Some(scc) = last.read(Reg::Scc)
                && wild(of(kind, Some(scc)))
            {
                let own = matches!(st.exits[b], LaneExit::Branch { when, .. }
                    if !st.bools.support(when).iter().any(|a| matches!(a, Atom::Uniform(v) if *v == scc)));
                if !own {
                    return Err((last.machine.offset, TOTAL));
                }
            }
        }
        Ok(())
    };
    let mut kind: HashMap<Value, Wave> = HashMap::new();
    let mut firsts: HashSet<Value> = HashSet::new();
    // to a fixpoint (values carried around loops), then once more to say what is wrong
    let mut settled = false;
    for _ in 0..16 {
        let before = (kind.clone(), firsts.len());
        pass(&mut kind, &mut firsts, false)?;
        if (&before.0, before.1) == (&kind, firsts.len()) {
            settled = true;
            break;
        }
    }
    if !settled {
        return Err((0, MIXED));
    }
    pass(&mut kind, &mut firsts, true)
}

/// The mode of a group barrier the translation adds (host waves meeting):
/// a wait for the group with a shared-memory fence.
const MEETING_MODE: u32 = 1 | 8;

/// LDS accesses of a console wave run as two host waves, where some sit in blocks that only
/// some lanes run (`all` is [`all_lane_blocks`]): per IR block, whether the host waves meet (a
/// group barrier) at its start and before its exit. `None` if barriers cannot keep the
/// console's order.
///
/// The console runs the wave's lanes in step, so an LDS write is seen by every later read. Two
/// host waves keep that order if they meet between any two accesses of which one writes. A
/// barrier must be run by every thread, so it cannot stand in a lane branch's region; but
/// every way into and out of such a region passes a block all lanes run, and the waves meet
/// there: before the exit of an all-lane block into a region with LDS accesses, and at the
/// start of an all-lane block entered from one. Accesses in all-lane blocks get their own
/// barrier as before. What that cannot order is a write and a read inside one region (blocks
/// joined without an all-lane block between them): refused.
/// shortcut: two writes in one region are taken not to hit the same dword from both halves.
///
/// `lane`: the lanes' numbers in a thread group that is one console wave ([`half_lane`]). A
/// region that only lanes of one half of the console wave enter (lanes 0..31, or 32..63: one
/// host wave) may then read and write: that host wave runs its lanes in step, as the console
/// runs the wave, and the other half is not there. Only for a region of one block that an
/// all-lane block's branch skips to the block the region ends in (`if (lane < 16) { ... }`):
/// the lanes in it run the same instructions in the same order, and the other half goes
/// straight from the meeting before the region to the meeting after it.
fn lds_meetings(
    p: &crate::ir::Program,
    st: &Structured,
    all: &[bool],
    lane: Option<Value>,
) -> Option<Vec<Meetings>> {
    let n = st.exits.len();
    let succ = |b: usize| -> Vec<usize> {
        match st.exits[b] {
            LaneExit::Jump(t) => vec![t],
            LaneExit::Branch { taken, not_taken, .. } => vec![taken, not_taken],
            LaneExit::End | LaneExit::Indirect => Vec::new(),
        }
    };
    // regions: blocks not every lane runs, joined by the edges between them
    let mut region: Vec<usize> = (0..n).collect();
    fn find(region: &mut [usize], mut b: usize) -> usize {
        while region[b] != b {
            region[b] = region[region[b]];
            b = region[b];
        }
        b
    }
    for b in 0..n {
        for t in succ(b) {
            if !all[b] && !all[t] {
                let (x, y) = (find(&mut region, b), find(&mut region, t));
                region[x] = y;
            }
        }
    }
    // per region: LDS reads, LDS writes
    let mut reads = vec![false; n];
    let mut writes = vec![false; n];
    for (b, block) in p.blocks.iter().enumerate().take(n) {
        if all[b] {
            continue;
        }
        let r = find(&mut region, b);
        for i in &block.insts {
            let name = i.name();
            if !matches!(i.fields, Fields::Ds { .. }) || name.starts_with("ds_swizzle") || name.contains("permute") {
                continue;
            }
            if name.starts_with("ds_read") {
                reads[r] = true;
            } else {
                writes[r] = true;
            }
        }
    }
    let halves = lane.map(|v| half_atoms(p, v));
    let mut memo: HashMap<(Bool, Atom), bool> = HashMap::new();
    for r in (0..n).filter(|&r| reads[r] && writes[r]) {
        // the region's one block, between a branch of an all-lane block and that branch's
        // other way
        let blocks: Vec<usize> = (0..n).filter(|&b| !all[b] && find(&mut region, b) == r).collect();
        let one_half = match (&blocks[..], &halves) {
            (&[b], Some((lower, upper))) => {
                let skipped = match (&p.blocks[b].preds[..], st.exits[b]) {
                    (&[d], LaneExit::Jump(j)) => all[d] && all[j] && succ(d).contains(&j),
                    _ => false,
                };
                let only = |atoms: &[Atom], memo: &mut HashMap<(Bool, Atom), bool>| {
                    atoms.iter().any(|&a| holds_only_with(st, st.reach[b], a, memo))
                };
                skipped && (only(lower, &mut memo) || only(upper, &mut memo))
            }
            _ => false,
        };
        if !one_half {
            return None;
        }
    }
    let mut meet = vec![Meetings::default(); n];
    for b in 0..n {
        for t in succ(b) {
            if all[b] && !all[t] {
                let r = find(&mut region, t);
                meet[b].exit |= reads[r] || writes[r];
                meet[b].exit_writes |= writes[r];
            } else if !all[b] && all[t] {
                let r = find(&mut region, b);
                meet[t].start |= reads[r] || writes[r];
            }
        }
    }
    Some(meet)
}

/// [`lds_meetings`] for one IR block that every lane runs.
#[derive(Clone, Copy, Default)]
struct Meetings {
    /// The host waves meet at its start: it is entered from a region with LDS accesses.
    start: bool,
    /// They meet before its exit: it enters a region with LDS accesses.
    exit: bool,
    /// One of the regions it enters writes LDS.
    exit_writes: bool,
}

/// The LDS meetings of a split program ([`Lower::split_lds`]) that are left out
/// ([`lds_left_out`]).
#[derive(Default)]
struct LdsLeft {
    /// LDS reads in blocks every lane runs, by (IR block, instruction).
    reads: HashSet<(usize, usize)>,
    /// Consecutive provably cross-lane-disjoint LDS writes in blocks every lane
    /// runs, by (IR block, instruction).
    writes: HashSet<(usize, usize)>,
    /// Per IR block: the meetings of [`lds_meetings`] at its start and before its exit.
    start: Vec<bool>,
    exit: Vec<bool>,
}

/// Provable cross-lane address family for a dword-aligned `ds_write*` address.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LdsAddr {
    /// Compile-time constant byte address (identical across all active lanes).
    Const(u32),
    /// Threadgroup-uniform SGPR (user data or `GroupId`, traced through pure
    /// scalar copies/constant additions) plus constant byte offset.
    Uniform(Value, u32),
    /// `(any << shift_k) + const_byte_offset` (`3 <= shift_k <= 16`): lanes can
    /// only touch byte offsets congruent to `const_byte_offset (mod 2^shift_k)`.
    Strided(u32, u32),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LdsWriteKey {
    Const,
    Uniform(Value),
    Strided(u32),
}

/// Dword-aligned `(byte_offset, dwords)` spans written by a pure `ds_write*`
/// instruction (excludes atomics and sub-dword RMW `b8`/`b16` writes).
fn ds_write_byte_ranges(name: &str, offset0: u8, offset1: u8) -> Option<Vec<(u32, u32)>> {
    let rest = name.strip_prefix("ds_write")?;
    let offset = u32::from(offset0) | (u32::from(offset1) << 8);
    let dwords = match rest {
        "_b32" | "2_b32" | "2st64_b32" => 1u32,
        "_b64" | "2_b64" | "2st64_b64" => 2,
        "_b96" => 3,
        "_b128" => 4,
        _ => return None,
    };
    if rest.starts_with('2') {
        let scale = 4 * dwords * if rest.contains("st64") { 64 } else { 1 };
        Some(vec![
            (u32::from(offset0) * scale, dwords),
            (u32::from(offset1) * scale, dwords),
        ])
    } else {
        Some(vec![(offset, dwords)])
    }
}

fn operand_const_u32(op: &Operand) -> Option<u32> {
    match *op {
        Operand::Const(c) => crate::resource::inline(c),
        Operand::Literal(k) => Some(k),
        _ => None,
    }
}

/// Classifies an IR `Value` used as a `ds_write*` address at `(use_b, use_guard)`
/// into a provably cross-lane-disjoint address family, or `None` if aliasing
/// across lanes cannot be ruled out.
fn classify_lds_addr(
    p: &Program,
    st: &Structured,
    all: &[bool],
    defs: &HashMap<Value, (usize, usize)>,
    input_sgprs: &HashSet<Value>,
    use_b: usize,
    use_guard: Option<Bool>,
    v: Value,
    depth: u32,
) -> Option<LdsAddr> {
    if depth == 0 {
        return None;
    }
    let Some(&(db, di)) = defs.get(&v) else {
        return input_sgprs.contains(&v).then_some(LdsAddr::Uniform(v, 0));
    };
    let inst = &p.blocks[db].insts[di];
    let name = inst.name();
    match &inst.fields {
        Fields::Valu(val) => {
            if val.sdwa.is_some()
                || val.dpp.is_some()
                || val.omod != 0
                || val.clamp
                || val.abs != 0
                || val.neg != 0
            {
                return None;
            }
            // EXEC-masked VALU: every lane active at the ds_write must have
            // executed this definition (same block + same guard, or
            // unconditional in an all-lane block).
            let dg = st.guards[db][di];
            let uncond = dg.is_none() || dg == Some(Bool::TRUE);
            if !((db == use_b && dg == use_guard) || (all[db] && uncond)) {
                return None;
            }
            let next_b = db;
            let next_g = dg;
            match name {
                "v_mov_b32" => {
                    let src0 = val.src.first()?;
                    if let Some(k) = operand_const_u32(src0) {
                        return Some(LdsAddr::Const(k));
                    }
                    match *src0 {
                        Operand::Scalar { code, .. } if code < 106 => {
                            let sv = inst.read(Reg::S(code))?;
                            classify_lds_addr(
                                p, st, all, defs, input_sgprs, next_b, next_g, sv, depth - 1,
                            )
                        }
                        Operand::Vector { reg, .. } => {
                            let vv = inst.read(Reg::V(reg))?;
                            classify_lds_addr(
                                p, st, all, defs, input_sgprs, next_b, next_g, vv, depth - 1,
                            )
                        }
                        _ => None,
                    }
                }
                "v_add_nc_u32" | "v_add_u32" | "v_add_co_u32" => {
                    let (s0, s1) = (val.src.first()?, val.src.get(1)?);
                    let (other, k) = match (operand_const_u32(s0), operand_const_u32(s1)) {
                        (Some(a), Some(b)) => return Some(LdsAddr::Const(a.wrapping_add(b))),
                        (Some(k), None) => (s1, k),
                        (None, Some(k)) => (s0, k),
                        (None, None) => return None,
                    };
                    let ov = match *other {
                        Operand::Vector { reg, .. } => inst.read(Reg::V(reg))?,
                        Operand::Scalar { code, .. } if code < 106 => inst.read(Reg::S(code))?,
                        _ => return None,
                    };
                    let base = classify_lds_addr(
                        p, st, all, defs, input_sgprs, next_b, next_g, ov, depth - 1,
                    )?;
                    Some(match base {
                        LdsAddr::Const(c) => LdsAddr::Const(c.wrapping_add(k)),
                        LdsAddr::Uniform(u, off) => LdsAddr::Uniform(u, off.wrapping_add(k)),
                        LdsAddr::Strided(sh, off) => LdsAddr::Strided(sh, off.wrapping_add(k)),
                    })
                }
                "v_lshlrev_b32" => {
                    let (sh_op, val_op) = (val.src.first()?, val.src.get(1)?);
                    let sh = operand_const_u32(sh_op)? & 31;
                    if let Some(c) = operand_const_u32(val_op) {
                        return Some(LdsAddr::Const(c.wrapping_shl(sh)));
                    }
                    (3..=16).contains(&sh).then_some(LdsAddr::Strided(sh, 0))
                }
                "v_lshl_add_u32" | "v_lshl_or_b32" => {
                    let (sh_op, add_op) = (val.src.get(1)?, val.src.get(2)?);
                    let sh = operand_const_u32(sh_op)? & 31;
                    let c = operand_const_u32(add_op)?;
                    if !(3..=16).contains(&sh) {
                        return None;
                    }
                    if name == "v_lshl_or_b32" && c >= (1u32 << sh) {
                        return None;
                    }
                    Some(LdsAddr::Strided(sh, c))
                }
                "v_add_lshl_u32" => {
                    let sh = operand_const_u32(val.src.get(2)?)? & 31;
                    (3..=16).contains(&sh).then_some(LdsAddr::Strided(sh, 0))
                }
                _ => None,
            }
        }
        Fields::Sop { dst, src, imm } => {
            // Only trace pure scalar copies/constant additions back to provably
            // threadgroup-uniform `input_sgprs` (user data / `GroupId`). Never
            // upgrade arbitrary SGPRs (`v_readfirstlane_b32`, ballots, divergent
            // SGPR PHIs, non-uniform `s_load`) to `LdsAddr::Uniform`.
            match name {
                "s_mov_b32" => {
                    let src0 = src.first()?;
                    if let Some(k) = operand_const_u32(src0) {
                        return Some(LdsAddr::Const(k));
                    }
                    if let Operand::Scalar { code, .. } = *src0
                        && code < 106
                    {
                        let sv = inst.read(Reg::S(code))?;
                        return classify_lds_addr(
                            p, st, all, defs, input_sgprs, use_b, use_guard, sv, depth - 1,
                        );
                    }
                    None
                }
                "s_add_u32" | "s_add_i32" => {
                    let (s0, s1) = (src.first()?, src.get(1)?);
                    let (other, k) = match (operand_const_u32(s0), operand_const_u32(s1)) {
                        (Some(a), Some(b)) => return Some(LdsAddr::Const(a.wrapping_add(b))),
                        (Some(k), None) => (s1, k),
                        (None, Some(k)) => (s0, k),
                        (None, None) => return None,
                    };
                    let Operand::Scalar { code, .. } = *other else {
                        return None;
                    };
                    if code >= 106 {
                        return None;
                    }
                    let sv = inst.read(Reg::S(code))?;
                    let base = classify_lds_addr(
                        p, st, all, defs, input_sgprs, use_b, use_guard, sv, depth - 1,
                    )?;
                    Some(match base {
                        LdsAddr::Const(c) => LdsAddr::Const(c.wrapping_add(k)),
                        LdsAddr::Uniform(u, off) => LdsAddr::Uniform(u, off.wrapping_add(k)),
                        LdsAddr::Strided(sh, off) => LdsAddr::Strided(sh, off.wrapping_add(k)),
                    })
                }
                "s_addk_i32" => {
                    let k = ((*imm)? as i16) as i32 as u32;
                    let Some(Operand::Scalar { code, .. }) = dst else {
                        return None;
                    };
                    if *code >= 106 {
                        return None;
                    }
                    let sv = inst.read(Reg::S(*code))?;
                    let base = classify_lds_addr(
                        p, st, all, defs, input_sgprs, use_b, use_guard, sv, depth - 1,
                    )?;
                    Some(match base {
                        LdsAddr::Const(c) => LdsAddr::Const(c.wrapping_add(k)),
                        LdsAddr::Uniform(u, off) => LdsAddr::Uniform(u, off.wrapping_add(k)),
                        LdsAddr::Strided(sh, off) => LdsAddr::Strided(sh, off.wrapping_add(k)),
                    })
                }
                _ => None,
            }
        }
        _ => None,
    }
}

/// Returns the cross-lane-disjoint key and touched dword keys for a pure
/// dword-aligned `ds_write*` instruction, or `None` if it cannot be proven.
fn disjoint_ds_write(
    p: &Program,
    st: &Structured,
    all: &[bool],
    defs: &HashMap<Value, (usize, usize)>,
    input_sgprs: &HashSet<Value>,
    b: usize,
    i: usize,
    inst: &Inst,
) -> Option<(LdsWriteKey, Vec<u32>)> {
    let Fields::Ds {
        addr: Some(Operand::Vector { reg, .. }),
        offset0,
        offset1,
        gds: false,
        ..
    } = inst.fields
    else {
        return None;
    };
    let ranges = ds_write_byte_ranges(inst.name(), offset0, offset1)?;
    if ranges.iter().any(|&(off, _)| off % 4 != 0) {
        return None;
    }
    let addr_v = inst.read(Reg::V(reg))?;
    let addr = classify_lds_addr(
        p,
        st,
        all,
        defs,
        input_sgprs,
        b,
        st.guards[b][i],
        addr_v,
        8,
    )?;
    let mut dwords = Vec::new();
    match addr {
        LdsAddr::Const(base) => {
            if base % 4 != 0 {
                return None;
            }
            for (off, w) in ranges {
                for k in 0..w {
                    dwords.push(base.wrapping_add(off).wrapping_add(4 * k) >> 2);
                }
            }
            Some((LdsWriteKey::Const, dwords))
        }
        LdsAddr::Uniform(sgpr, base) => {
            if base % 4 != 0 {
                return None;
            }
            for (off, w) in ranges {
                let end = base.checked_add(off)?.checked_add(4 * w)?;
                if end >= (1 << 30) {
                    return None;
                }
                for k in 0..w {
                    dwords.push((base + off + 4 * k) >> 2);
                }
            }
            Some((LdsWriteKey::Uniform(sgpr), dwords))
        }
        LdsAddr::Strided(sh, base) => {
            if base % 4 != 0 {
                return None;
            }
            let mod_dwords = 1u32 << (sh - 2);
            for (off, w) in ranges {
                for k in 0..w {
                    let dw = base.wrapping_add(off).wrapping_add(4 * k) >> 2;
                    dwords.push(dw & (mod_dwords - 1));
                }
            }
            Some((LdsWriteKey::Strided(sh), dwords))
        }
    }
}

/// What an instruction is to the order of LDS accesses ([`lds_left_out`]).
#[derive(PartialEq)]
enum LdsUse {
    Read,
    Write,
    /// The program's own `s_barrier`.
    Barrier,
    None,
}

fn lds_use(inst: &Inst) -> LdsUse {
    let name = inst.name();
    match &inst.fields {
        Fields::Ds { .. } if name.starts_with("ds_swizzle") || name.contains("permute") => LdsUse::None,
        // (as `lds_meetings` and `Lower::inst` tell them)
        Fields::Ds { .. } if name.starts_with("ds_read") => LdsUse::Read,
        Fields::Ds { .. } => LdsUse::Write,
        // (a load into LDS, which the lowering refuses: taken to write all the same)
        Fields::Buffer { lds: true, .. } | Fields::Flat { lds: true, .. } => LdsUse::Write,
        Fields::Sopp { .. } if name == "s_barrier" => LdsUse::Barrier,
        _ => LdsUse::None,
    }
}

/// The LDS meetings of a split program left out:
/// a meeting not before a write, where no LDS write lies after the last meeting kept on any way
/// from the program's entry. The two host waves met there, or since the entry neither wrote; no
/// write lies between that meeting and the next one kept either (a write's own meeting, and the
/// one before a region that writes, always stay), so leaving it out joins two stretches between
/// meetings that hold only reads, which need no order between the halves.
///
/// `all`: the blocks every lane runs, where each LDS access gets its meeting (with `meet` `None`,
/// every block, which then holds all the accesses). `meet`: [`lds_meetings`]. The program's
/// `s_barrier` in such a block counts as a meeting kept; the barriers the lowering adds for its
/// own dwords (`group_sync`) do not count.
fn lds_left_out(
    native: &NativeProgram,
    io: &Io,
    p: &Program,
    st: &Structured,
    all: &[bool],
    meet: Option<&[Meetings]>,
) -> LdsLeft {
    let n = p.blocks.len().min(st.exits.len()).min(all.len());
    let none = Meetings::default();
    let meet_at = |b: usize| meet.map_or(none, |m| m.get(b).copied().unwrap_or(none));
    // each access in such a block gets its own meeting ([`Lower::inst`], `lds_barrier`)
    let own = |b: usize| meet.is_none() || all[b];
    // the instructions of a whole-wave section past its first, which `Lower::inst` does not
    // lower (no meeting is made for them)
    let inside: Vec<HashSet<usize>> = (0..n)
        .map(|b| {
            super::wave::sections(p, b).iter().flat_map(|(&start, sec)| start + 1..sec.end).collect()
        })
        .collect();
    let succ = |b: usize| -> Vec<usize> {
        match st.exits[b] {
            LaneExit::Jump(t) => vec![t],
            LaneExit::Branch { taken, not_taken, .. } => vec![taken, not_taken],
            LaneExit::End | LaneExit::Indirect => Vec::new(),
        }
    };
    // SSA definitions & wave-uniform input SGPRs, for disjoint ds_write proofs.
    let mut defs: HashMap<Value, (usize, usize)> = HashMap::new();
    for (b, blk) in p.blocks.iter().enumerate().take(n) {
        for (i, inst) in blk.insts.iter().enumerate() {
            for &(_, v) in &inst.writes {
                defs.insert(v, (b, i));
            }
        }
    }
    // Strictly threadgroup-uniform input SGPRs only: compute user data and
    // `GroupId` (explicitly excluding `GroupInfo`, `MergedWaveInfo`, scratch
    // wave offset, and uninitialized SGPRs).
    let user_sgprs = match &native.io {
        StageIo::Cs(cs) => cs.user_sgprs(),
        _ => 0,
    };
    let input_sgprs: HashSet<Value> = p
        .inputs
        .iter()
        .filter_map(|&(r, v)| {
            let Reg::S(c) = r else { return None };
            match io.inputs.iter().find(|&&(iv, _)| iv == v).map(|&(_, inp)| inp) {
                Some(Input::GroupId(_)) => Some(v),
                Some(_) => None,
                None if c < user_sgprs => Some(v),
                None => None,
            }
        })
        .collect();
    // Through block `b` entered with `dirty` (a write may lie after the last meeting kept): the
    // state at its exit; with `left`, the meetings left out on the way are noted.
    let walk = |b: usize, mut dirty: bool, mut left: Option<&mut LdsLeft>| -> bool {
        let m = meet_at(b);
        let mut write_run: Option<(LdsWriteKey, HashSet<u32>)> = None;
        if m.start {
            if !dirty && let Some(l) = left.as_deref_mut() {
                l.start[b] = true;
            }
            dirty = false;
        }
        for (i, inst) in p.blocks[b].insts.iter().enumerate() {
            let lowered = !inside[b].contains(&i);
            match lds_use(inst) {
                LdsUse::Write if lowered && own(b) => {
                    dirty = true;
                    if let Some(l) = left.as_deref_mut() {
                        match disjoint_ds_write(p, st, all, &defs, &input_sgprs, b, i, inst) {
                            Some((key, dwords)) => {
                                if let Some((run_key, written)) = &mut write_run
                                    && *run_key == key
                                    && dwords.iter().all(|d| !written.contains(d))
                                {
                                    // Straight-line write provably disjoint across all lanes from
                                    // every prior un-barriered write since the last meeting: no
                                    // WAR (first write kept its barrier), no RAW, no WAW.
                                    l.writes.insert((b, i));
                                    written.extend(dwords);
                                } else {
                                    // First write of a run, incompatible base class, or overlap:
                                    // keep this barrier and start a fresh disjoint run.
                                    write_run = Some((key, dwords.into_iter().collect()));
                                }
                            }
                            None => write_run = None,
                        }
                    }
                }
                LdsUse::Write => {
                    dirty = true;
                    write_run = None;
                }
                LdsUse::Read if lowered && own(b) => {
                    if !dirty && let Some(l) = left.as_deref_mut() {
                        l.reads.insert((b, i));
                    }
                    dirty = false;
                    write_run = None;
                }
                LdsUse::Read => write_run = None,
                LdsUse::Barrier if lowered && all[b] => {
                    dirty = false;
                    write_run = None;
                }
                _ => {}
            }
        }
        if m.exit {
            if !dirty && !m.exit_writes && let Some(l) = left.as_deref_mut() {
                l.exit[b] = true;
            }
            dirty = false;
        }
        dirty
    };
    // to the fixpoint: a block's entry is dirty if the exit of a block before it is
    let mut dirty_in = vec![false; n];
    loop {
        let mut changed = false;
        for b in 0..n {
            if !walk(b, dirty_in[b], None) {
                continue;
            }
            for t in succ(b) {
                if t < n && !dirty_in[t] {
                    dirty_in[t] = true;
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }
    let mut left = LdsLeft {
        reads: HashSet::new(),
        writes: HashSet::new(),
        start: vec![false; n],
        exit: vec![false; n],
    };
    for b in 0..n {
        walk(b, dirty_in[b], Some(&mut left));
    }
    left
}

/// The value of the lanes' numbers (0..63) in a console wave64 compute program whose thread
/// group is one console wave in a row (64 x 1 x 1: the thread id's x on entry, `v0`), where
/// `by_hash` asks for it (`by_hash::HALF_WAVE_LDS`).
fn half_lane(p: &Program, native: &crate::native::NativeProgram) -> Option<Value> {
    let StageIo::Cs(cs) = &native.io else { return None };
    if !super::by_hash::current_lowering().halves || !native.wave64 || cs.threads != [64, 1, 1] {
        return None;
    }
    p.inputs.iter().find(|i| i.0 == Reg::V(0)).map(|i| i.1)
}

/// The compares of the lane number `lane` (0..63) with a constant that only lanes of the lower
/// half of the console wave pass (0..31), and those only lanes of the upper half pass, as the
/// atoms of their results.
fn half_atoms(p: &Program, lane: Value) -> (Vec<Atom>, Vec<Atom>) {
    let (mut lower, mut upper) = (Vec::new(), Vec::new());
    for inst in p.blocks.iter().flat_map(|b| &b.insts) {
        let Fields::Valu(v) = &inst.fields else { continue };
        let name = inst.name();
        let Some(rest) = name.strip_prefix("v_cmpx_").or_else(|| name.strip_prefix("v_cmp_")) else { continue };
        let Some(test) = rest.strip_suffix("_u32").or_else(|| rest.strip_suffix("_i32")) else { continue };
        if v.dpp.is_some() || v.sdwa.is_some() {
            continue;
        }
        let k = |o: &Operand| match *o {
            Operand::Const(c) => crate::resource::inline(c).filter(|&k| k < 64),
            Operand::Literal(x) if x < 64 => Some(x),
            _ => None,
        };
        let is_lane = |o: &Operand| matches!(*o, Operand::Vector { reg, .. } if inst.read(Reg::V(reg)) == Some(lane));
        // (the lane's number on the left of the test)
        let (test, k) = match &v.src[..] {
            [a, b] if is_lane(b) => match (k(a), test) {
                (Some(k), "gt") => ("lt", k),
                (Some(k), "lt") => ("gt", k),
                (Some(k), "ge") => ("le", k),
                (Some(k), "le") => ("ge", k),
                (Some(k), "eq") => ("eq", k),
                _ => continue,
            },
            [a, b] if is_lane(a) => match k(b) {
                Some(k) => (test, k),
                None => continue,
            },
            _ => continue,
        };
        let low = match test {
            "lt" if k <= 32 => true,
            "le" if k <= 31 => true,
            "eq" => k <= 31,
            "gt" if k >= 31 => false,
            "ge" if k >= 32 => false,
            _ => continue,
        };
        let atoms = inst.writes.iter().filter(|w| matches!(w.0, Reg::S(_))).map(|w| Atom::Lane(w.1));
        if low { lower.extend(atoms) } else { upper.extend(atoms) }
    }
    (lower, upper)
}

/// Whether `b` holds only in lanes where `a` does.
fn holds_only_with(st: &Structured, b: Bool, a: Atom, memo: &mut HashMap<(Bool, Atom), bool>) -> bool {
    if b == Bool::FALSE {
        return true;
    }
    if let Some(&r) = memo.get(&(b, a)) {
        return r;
    }
    let r = match st.bools.node(b) {
        None => false,
        Some((x, lo, _)) if x == a => lo == Bool::FALSE,
        Some((_, lo, hi)) => holds_only_with(st, lo, a, memo) && holds_only_with(st, hi, a, memo),
    };
    memo.insert((b, a), r);
    r
}

/// `LARP_LDS_ONE_THREAD` (on unless `0`): [`lds_one_thread`].
fn lds_one_thread_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("LARP_LDS_ONE_THREAD").map_or(true, |v| v.trim() != "0"))
}

/// With `split_lds`: the LDS writes (block, instruction) whose meeting may be left out: the
/// LDS access before them in their block is a write, and one thread of the group alone makes
/// both (what a lane needs to run each, its block's `reach` or its guard, holds only where the
/// thread id equals one constant: a group of X x 1 x 1, the id's x in `v0`).
///
/// The invariant: between the last meeting kept and such a write, no other thread of the group
/// runs any LDS access, and that one thread runs its own accesses in order. A chain of such
/// writes ends at anything else (a read, an `s_barrier`, a write that is not a `ds_*` one or not
/// by that thread, the block's end), which resets it, so a chain always starts at a write whose
/// meeting is kept. `lds_left_out` never leaves out a meeting on the strength of a write's own
/// (it counts a write as dirty either way), and the access after a chain keeps its meeting (a
/// read after a write, or a write this rule does not take).
/// The one-lane clear of eae3498e6553afa8: 400 `ds_write2_b32` behind `v0 == 0`, each with a
/// group barrier before.
fn lds_one_thread(p: &Program, st: &Structured, threads: [u32; 3]) -> HashSet<(usize, usize)> {
    let mut out = HashSet::new();
    if threads[1] != 1 || threads[2] != 1 {
        return out;
    }
    let Some(tid) = p.inputs.iter().find(|i| i.0 == Reg::V(0)).map(|i| i.1) else { return out };
    // the lane bits of `v_cmp(x)_eq` of the thread id with a constant
    let mut atoms = Vec::new();
    for inst in p.blocks.iter().flat_map(|b| &b.insts) {
        let Fields::Valu(v) = &inst.fields else { continue };
        if !matches!(inst.name(), "v_cmp_eq_u32" | "v_cmp_eq_i32" | "v_cmpx_eq_u32" | "v_cmpx_eq_i32")
            || v.dpp.is_some()
            || v.sdwa.is_some()
        {
            continue;
        }
        let k = |o: &Operand| match *o {
            Operand::Const(c) => crate::resource::inline(c).is_some(),
            Operand::Literal(_) => true,
            _ => false,
        };
        let is_tid = |o: &Operand| matches!(*o, Operand::Vector { reg, .. } if inst.read(Reg::V(reg)) == Some(tid));
        if matches!(&v.src[..], [a, b] if k(a) && is_tid(b) || is_tid(a) && k(b)) {
            atoms.extend(inst.writes.iter().filter(|w| matches!(w.0, Reg::S(_))).map(|w| Atom::Lane(w.1)));
        }
    }
    if atoms.is_empty() {
        return out;
    }
    let mut memo: HashMap<(Bool, Atom), bool> = HashMap::new();
    let n = p.blocks.len().min(st.reach.len()).min(st.guards.len());
    for b in 0..n {
        // (whole-wave sections lower their instructions together: left alone)
        if !super::wave::sections(p, b).is_empty() {
            continue;
        }
        // the thread (by its atom) of the block's last LDS access, if a write by one thread
        let mut prev: Option<Atom> = None;
        for (i, inst) in p.blocks[b].insts.iter().enumerate() {
            let u = lds_use(inst);
            if u == LdsUse::None {
                continue;
            }
            let conds = [Some(st.reach[b]), st.guards[b].get(i).copied().flatten()];
            let who = (u == LdsUse::Write && matches!(inst.fields, Fields::Ds { .. }))
                .then(|| {
                    atoms.iter().copied().find(|&a| {
                        conds.iter().flatten().any(|&c| holds_only_with(st, c, a, &mut memo))
                    })
                })
                .flatten();
            if who.is_some() && who == prev {
                out.insert((b, i));
            }
            prev = who;
        }
    }
    out
}

/// Masks held as numbers or constant lane sets in guards or lane branches: the lane tests its
/// own bit by its console lane.
fn lane_constant_masks(st: &Structured) -> bool {
    let whens = st.exits.iter().filter_map(|e| match *e {
        LaneExit::Branch { when, .. } => Some(when),
        _ => None,
    });
    let mut work: Vec<Bool> = st.guards.iter().flatten().flatten().copied().chain(whens).collect();
    // Through lane-mask joins too: an edge that brings a number or a constant lane set needs
    // the lane's own bit of it.
    // shortcut: masks only selects read (`v_cndmask_b32`, carries in) are not followed; such
    // a program still stops with "a constant lane mask" or "an opaque lane mask".
    let (mut seen, mut joins) = (HashSet::new(), HashSet::new());
    while let Some(g) = work.pop() {
        if !seen.insert(g) {
            continue;
        }
        for a in st.bools.support(g) {
            match a {
                Atom::Opaque(..) | Atom::Constant(_) => return true,
                Atom::Phi(id) if joins.insert(id) => {
                    if let Some(edges) = st.phi_masks.get(&id) {
                        work.extend(edges.iter().copied());
                    }
                }
                _ => {}
            }
        }
    }
    false
}

/// The widest wave the host GPU runs (0: not known – no host-specific forms); see
/// [`set_host_max_wave`].
static HOST_MAX_WAVE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
/// The narrowest wave the host GPU may compile for (`WaveLaneCountMin`, default 32); see
/// [`set_host_min_wave`].
static HOST_MIN_WAVE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(32);
static HOST_IS_AMD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static HOST_IS_NVIDIA: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static HOST_RDNA2: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Tells the translator whether the host GPU is AMD (`VendorId == 0x1002`),
/// enabling AMD-only workarounds without affecting NVIDIA GPUs.
pub fn set_host_amd(on: bool) {
    HOST_IS_AMD.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// Tells the translator whether the host GPU is NVIDIA (`VendorId == 0x10DE`): the host
/// [`native_f16`] is on by default for.
pub fn set_host_nvidia(on: bool) {
    HOST_IS_NVIDIA.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// Whether a reciprocal a rounding reads soon after is corrected to the correctly rounded
/// value ([`Lower::rcp_quantized`], [`Lower::rcp_rounded`]): by default on hosts that are not
/// AMD, off on AMD; `LARP_RCP_ROUNDED=0|1` overrides.
///
/// Why: on an AMD host under RADV the DXIL divide `1.0 / a` (no fast-math flags, so exact in
/// SPIR-V) is lowered by NIR to `1.0 * rcp(a)`, which ACO emits as the console's own `V_RCP_F32`
/// times 1.0, an exact product: the plain translation already gives the console's result there,
/// and a correction could only move it off by an ULP. Another vendor's divide is its own
/// (NVIDIA's `1/984` is one ULP high), which is what the correction is for.
pub fn rcp_rounded() -> bool {
    match std::env::var("LARP_RCP_ROUNDED").ok().as_deref().map(str::trim) {
        Some("1") => true,
        Some("0") => false,
        _ => !HOST_IS_AMD.load(std::sync::atomic::Ordering::Relaxed),
    }
}

/// Tells the translator whether the host GPU is AMD RDNA 2 (GFX10.3): matched
/// either by PCI device ID (RX 6000 / W6000 / RDNA 2 APUs, including Linux RADV
/// where vkd3d-proton reports byte offset views) or by lacking byte offset views
/// (`D3D12_OPTIONS22`, AMD Windows RDNA 2 drivers).
pub fn set_host_rdna2(on: bool) {
    HOST_RDNA2.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// Whether a pixel shader heap index that is not marked non-uniform is read as one value for the
/// wave (`WaveReadLaneFirst`) before its handle is made ([`super::shader::Shader::heap_handle`]):
/// on by default on [`set_host_amd`] AMD hosts, else off; `LARP_HEAP_FIRST_LANE=0|1` overrides.
///
/// Why:
/// 1. In pixel shaders, [`Lower::helper_reads_own`] wraps non-waterfall `v_readfirstlane_b32`
///    results in `select(isHelperLane(), own, first)`, making helper lanes diverge from live lanes
///    in indices passed to `createHandleFromHeap(..., nonuniform=false)`. On AMD GPUs (RDNA 2/3/4,
///    both RADV/ACO and amdxc64), lowering an unmarked dynamic heap index reads lane 0 of raw
///    `EXEC` (which includes helper lanes in WQM), causing the entire wave to fetch helper lane
///    0's descriptor slot (a buffer `V#` read as a `T#` or null slot 0 -> `TCP` page faults).
///    `WaveReadLaneFirst` skips helper lanes and broadcasts the first live lane's uniform index.
/// 2. AMD's Windows driver for RDNA 2 (amdxc64, GFX10.3) also makes a wrong address from
///    `createHandleFromHeap` with an index loaded per lane inside a pixel program's divergent
///    code (the quad's live lanes, `quad_live`).
/// An index without the non-uniform mark is the same in every live lane by D3D12's rules, so this
/// changes no result where the rules hold.
fn resolve_heap_first_lane(env: Option<&str>, is_amd: bool) -> bool {
    match env.map(str::trim) {
        Some("1") => true,
        Some("0") => false,
        _ => is_amd,
    }
}

#[cfg(test)]
std::thread_local! {
    static TEST_HEAP_FIRST_LANE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

pub fn heap_first_lane() -> bool {
    #[cfg(test)]
    if let Some(forced) = TEST_HEAP_FIRST_LANE.with(std::cell::Cell::get) {
        return forced;
    }
    resolve_heap_first_lane(
        std::env::var("LARP_HEAP_FIRST_LANE").ok().as_deref(),
        HOST_IS_AMD.load(std::sync::atomic::Ordering::Relaxed),
    )
}

/// Programs whose every non-constant heap index is marked non-uniform (`NonUniformResourceIndex`)
/// in [`super::shader::Shader::heap_handle`], by the 16-hex-digit hash the log names them by.
///
/// Why: in these compute programs larp's own lowering gives the lanes of one wave different
/// indices (a scalar joined behind a per-lane branch: the slot index in some lanes, 0 in the
/// others) without the mark, so the index may be read from one lane, ours or the driver's. On
/// RDNA 2 the wave then samples a slot that holds another kind of view: a page fault outside
/// every resource. 3e28ebd6128bd351 is the first-cutscene and damage-effect crash (issue #13,
/// where an RX 6650 XT compiled and ran it marked without the fault; the same program in
/// testers' Radeon GPU Detective captures).
///
/// On by default on [`set_host_rdna2`] AMD hosts with that one program. 3e7c51f5a390d0f0
/// (indirect light, running at the crash in #19) is not in the default: one RX 6800 XT run with
/// it marked (wizard369op/wizardslop issue #1) is all there is, so testers opt in.
/// `LARP_HEAP_NONUNIFORM`: unset, empty or `default` the host's default; `on`/`1` the default
/// list on any host; `off`/`0`/`none` none; or hashes of 16 hex digits (`0x` allowed) separated
/// by commas, which replace the list (`default` among them adds the default list). A value with
/// none of these keeps the default. Marking every index of non-pixel programs made amdxc64 crash
/// on an RX 7800 XT, so it stays a short list.
pub fn heap_nonuniform_programs() -> Vec<u64> {
    const RDNA2: &[u64] = &[0x3e28_ebd6_128b_d351];
    let host = || {
        if HOST_IS_AMD.load(std::sync::atomic::Ordering::Relaxed)
            && HOST_RDNA2.load(std::sync::atomic::Ordering::Relaxed)
        {
            RDNA2.to_vec()
        } else {
            Vec::new()
        }
    };
    let value = std::env::var("LARP_HEAP_NONUNIFORM").unwrap_or_default();
    parse_heap_nonuniform(&value, host(), RDNA2)
}

/// [`heap_nonuniform_programs`] of the value `value`, with `host` the host's default list and
/// `forced` the list `on` gives.
fn parse_heap_nonuniform(value: &str, host: Vec<u64>, forced: &[u64]) -> Vec<u64> {
    let value = value.trim().to_ascii_lowercase();
    match value.as_str() {
        "" | "default" => host,
        "off" | "0" | "none" | "false" | "no" => Vec::new(),
        "on" | "1" | "true" | "yes" => forced.to_vec(),
        list => {
            let mut programs = Vec::new();
            let mut understood = false;
            for token in list.split(',').map(str::trim) {
                if token == "default" {
                    programs.extend(host.iter().copied());
                    understood = true;
                    continue;
                }
                let digits = token.strip_prefix("0x").unwrap_or(token);
                if digits.len() == 16
                    && let Ok(h) = u64::from_str_radix(digits, 16)
                {
                    programs.push(h);
                    understood = true;
                }
            }
            if understood { programs } else { host }
        }
    }
}

#[cfg(test)]
mod heap_nonuniform_tests {
    use super::parse_heap_nonuniform as parse;
    use super::resolve_heap_first_lane;
    const A: u64 = 0x3e28_ebd6_128b_d351;
    const B: u64 = 0x3e7c_51f5_a390_d0f0;

    #[test]
    fn heap_first_lane_defaults_to_all_amd_and_respects_override() {
        assert!(resolve_heap_first_lane(None, true));
        assert!(!resolve_heap_first_lane(None, false));
        assert!(resolve_heap_first_lane(Some("1"), false));
        assert!(!resolve_heap_first_lane(Some("0"), true));
        assert!(resolve_heap_first_lane(Some(" 1 "), false));
        assert!(!resolve_heap_first_lane(Some(" 0 "), true));
        // Unrecognized value falls back to host default.
        assert!(resolve_heap_first_lane(Some("auto"), true));
        assert!(!resolve_heap_first_lane(Some("auto"), false));
    }

    #[test]
    fn default_and_off() {
        assert_eq!(parse("", vec![A], &[A]), vec![A]);
        assert_eq!(parse(" Default ", vec![A], &[A]), vec![A]);
        assert_eq!(parse("", vec![], &[A]), Vec::<u64>::new());
        for off in ["off", "0", "NONE", "false", "no"] {
            assert!(parse(off, vec![A], &[A]).is_empty(), "{off}");
        }
        for on in ["on", "1", "TRUE", "yes"] {
            assert_eq!(parse(on, vec![], &[A]), vec![A], "{on}");
        }
    }

    #[test]
    fn lists_and_junk() {
        assert_eq!(parse("3e28ebd6128bd351,3e7c51f5a390d0f0", vec![A], &[A]), vec![A, B]);
        assert_eq!(parse("0x3E7C51F5A390D0F0", vec![A], &[A]), vec![B]);
        assert_eq!(parse("default, 3e7c51f5a390d0f0", vec![A], &[A]), vec![A, B]);
        // nothing understood: the host's default stays
        assert_eq!(parse("compute", vec![A], &[A]), vec![A]);
        assert_eq!(parse("all", vec![A], &[A]), vec![A]);
        assert_eq!(parse("3e28ebd6", vec![A], &[A]), vec![A]);
    }
}

/// Whether the program being emitted ([`super::by_hash::current_hash`]) is one of
/// [`heap_nonuniform_programs`].
pub(super) fn heap_nonuniform_here() -> bool {
    let hash = super::by_hash::current_hash();
    hash != 0 && heap_nonuniform_programs().contains(&hash)
}

/// Whether the program is being lowered with console lanes in pairs ([`with_lane_pairs`]),
/// where a wave operation in a lane branch is not expected.
pub(super) fn in_lane_pairs() -> bool {
    LANE_PAIRS.get()
}

/// The host GPU's `WaveLaneCountMax`: 32 lets console wave64 compute programs whose cross-lane
/// code stays inside 32-lane halves run in waves of 32 instead of being refused.
pub fn set_host_max_wave(lanes: u32) {
    HOST_MAX_WAVE.store(lanes, std::sync::atomic::Ordering::Relaxed);
}

fn normalize_min_wave(lanes: u32) -> u32 {
    if lanes == 0 { 32 } else { lanes }
}

/// The host GPU's `WaveLaneCountMin` (default 32; 0 resets to 32): values below 32
/// (such as Intel Arc SIMD8/SIMD16) cause compute shaders with LDS to require
/// `WaveSize(32)` so 32-lane console waves are not split across narrower subgroups
/// without barriers.
pub fn set_host_min_wave(lanes: u32) {
    HOST_MIN_WAVE.store(normalize_min_wave(lanes), std::sync::atomic::Ordering::Relaxed);
}

/// The host GPU's narrowest wave width (`WaveLaneCountMin`, default 32).
pub fn host_min_wave() -> u32 {
    let ov = OVERRIDE_MIN_WAVE.get();
    if ov != 0 {
        ov
    } else {
        HOST_MIN_WAVE.load(std::sync::atomic::Ordering::Relaxed)
    }
}

thread_local! {
    /// See [`take_needs`].
    static NEEDS: std::cell::RefCell<Vec<usize>> = const { std::cell::RefCell::new(Vec::new()) };
    /// See [`with_console_branches`].
    static CONSOLE_BRANCHES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// See [`with_local_waves`].
    static LOCAL_WAVES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// See [`with_idle_lds_reads`].
    static IDLE_LDS_READS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// See [`with_local_waves_any`].
    static LOCAL_ANY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// See [`with_made`].
    static MADE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// See [`with_wave_parts`].
    static WAVE_PARTS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Whether `LARP_WAVE_PARTS` is on (unless `0`): the programs of `super::by_hash::WAVE_PARTS` run one console
/// wave per host group (`super::wave_parts`).
pub(super) fn wave_parts_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("LARP_WAVE_PARTS").map_or(true, |v| v.trim() != "0"))
}

// Pool workers recover from failed translations. Restore every nested
// override before the next shader, including during panic unwinding.
fn with_variant<T: Copy + 'static, R>(
    key: &'static std::thread::LocalKey<std::cell::Cell<T>>,
    value: T,
    f: impl FnOnce() -> R,
) -> R {
    struct Restore<T: Copy + 'static>(&'static std::thread::LocalKey<std::cell::Cell<T>>, T);
    impl<T: Copy> Drop for Restore<T> {
        fn drop(&mut self) {
            self.0.set(self.1);
        }
    }
    let _restore = Restore(key, key.replace(value));
    f()
}

#[test]
fn translation_variants_unwind_on_a_reused_worker() {
    with_wave_parts(2, || {
        assert!(std::panic::catch_unwind(|| {
            with_wave_parts(4, || with_constant_buffers(|| panic!("translation failed")));
        }).is_err());
        assert_eq!(WAVE_PARTS.get(), 2);
        assert!(!CONSTANT_BUFFERS.get());
    });
    assert_eq!(WAVE_PARTS.get(), 0);
}

/// Runs `f` with a compute program lowered as one console wave of a console group of `parts`
/// waves, the group's rows split between them (`super::wave_parts`): the thread id's y is
/// the host group's plus its rows times the part the host sets (`USER_WAVE_PART`).
pub(super) fn with_wave_parts<R>(parts: u32, f: impl FnOnce() -> R) -> R {
    with_variant(&WAVE_PARTS, parts, f)
}

/// Runs `f` with console wave64 programs on 32-lane hosts lowered with their first-lane
/// reads of values made of scalars alone given as what the scalars make ([`super::made`]):
/// no wave operation and no exchange between the two host waves for those. Exact; asked for
/// per program (`super::by_hash`), so that every other program's translation stays as it is.
pub(super) fn with_made<R>(f: impl FnOnce() -> R) -> R {
    with_variant(&MADE, true, f)
}

/// Whether [`with_made`] holds on this thread.
pub(super) fn made_on() -> bool {
    MADE.get()
}

/// Runs `f` with the lowering of a program taken as the console runs it
/// ([`super::by_hash::Rule::ConsoleBranches`]): a console wave as two host waves that exchange,
/// with the rules that keep the exchanges (two group barriers each) to the values that do
/// depend on the other half. Those rules are only on here, so every other program is lowered
/// as before.
pub(super) fn with_console_branches<R>(f: impl FnOnce() -> R) -> R {
    with_variant(&CONSOLE_BRANCHES, true, f)
}

/// As [`with_local_waves`], with every other use of a lane mask as a number
/// and every lane read and write taken per host wave too: the program runs
/// as it would on a console of 32-lane waves, lanes numbered 0..31 or
/// 32..63 by half. Right for code that only relies on what HLSL's wave
/// operations promise; a program that takes one wave to be its whole
/// thread group gets per-half results. The last resort for programs that
/// do not translate otherwise.
pub(super) fn with_local_waves_any<R>(f: impl FnOnce() -> R) -> R {
    with_variant(&LOCAL_ANY, true, || with_local_waves(f))
}

/// Runs `f` with (`on`) the LDS reads of lanes outside EXEC kept inside the group's memory:
/// such a lane reads dword 0, where it otherwise reads at whatever its address register
/// holds (the result is dropped either way; `Lower::ds`). For the programs
/// [`super::by_hash::idle_lds_reads`] names, so that every other program is lowered as
/// before.
pub(super) fn with_idle_lds_reads<R>(on: bool, f: impl FnOnce() -> R) -> R {
    with_variant(&IDLE_LDS_READS, on, f)
}

/// Runs `f` with console wave64 programs on 32-lane hosts lowered with each
/// host wave as a wave of its own ("local"): no exchange between the two
/// halves of a console wave, so no barriers and no need for every lane to
/// reach the code. What HLSL's wave operations promise holds for any
/// division of the threads into waves, and the idiom the title's compute
/// programs use them for does not care which wave a thread is in: count or
/// sum over the wave, the first lane reserves that many slots with an atomic
/// add, every lane takes the base (`WaveReadLaneFirst`) plus its prefix.
/// Each lane still gets a slot of its own; only the order differs.
/// Only that idiom's operations are lowered this way: a lane mask read as
/// a number by anything but a bit count, a first-set-bit or `v_mbcnt`, and
/// lane reads and writes outside whole-wave sections, stop the translation.
/// shortcut: where a count or sum goes is not checked. A program that uses
/// a wave-wide result as data for the whole console wave (a tile's maximum,
/// say, with one wave per thread group) gets its half's result. It is used
/// only for programs that do not translate otherwise.
pub(super) fn with_local_waves<R>(f: impl FnOnce() -> R) -> R {
    with_variant(&LOCAL_WAVES, true, f)
}

/// The refusal of a descriptor load that no instruction uses.
pub(super) const ONLY_DATA: &str = "a descriptor read only as data";

thread_local! {
    /// See [`with_measured_descriptors`].
    static MEASURED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Runs `f` with eight-dword descriptor loads no instruction uses taken for 2D images
/// whose size the program reads (Trexies/VIwork c62ce6f6, 5b18c7ed: the title's
/// PS_PuddleDetect programs). Only for programs refused otherwise: a refused load is
/// harmless where nothing needs its dwords, and those programs must keep translating as
/// they did.
pub(super) fn with_measured_descriptors<R>(f: impl FnOnce() -> R) -> R {
    with_variant(&MEASURED, true, f)
}

thread_local! {
    /// See [`with_lane_pairs`].
    static LANE_PAIRS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// See [`with_quad_mask`].
    static QUAD_MASK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// See [`with_constant_buffers`].
    static CONSTANT_BUFFERS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// See [`with_mesh_live_outputs`].
    static MESH_LIVE_OUTPUTS: std::cell::RefCell<Option<super::MeshLiveOutputs>> =
        const { std::cell::RefCell::new(None) };
}

/// Runs `f` with mesh shader whole-element output pruning restricted to `live`
/// ([`super::translate_mesh_pruned`]). Restores any prior value on unwind.
pub(super) fn with_mesh_live_outputs<R>(live: &super::MeshLiveOutputs, f: impl FnOnce() -> R) -> R {
    struct Reset(Option<super::MeshLiveOutputs>);
    impl Drop for Reset {
        fn drop(&mut self) {
            MESH_LIVE_OUTPUTS.with(|c| *c.borrow_mut() = self.0.take());
        }
    }
    let prev = MESH_LIVE_OUTPUTS.with(|c| c.borrow_mut().replace(live.clone()));
    let _reset = Reset(prev);
    f()
}

#[cfg(test)]
pub(super) fn current_mesh_live_outputs() -> Option<super::MeshLiveOutputs> {
    MESH_LIVE_OUTPUTS.with(|c| c.borrow().clone())
}

/// Runs `f` with tables' constant views read as constant buffers
/// ([`super::translate_constant_buffers`], [`Lower::table_constants`]). Every
/// other translation is as before.
pub(super) fn with_constant_buffers<R>(f: impl FnOnce() -> R) -> R {
    with_variant(&CONSTANT_BUFFERS, true, f)
}

/// Runs `f` with pixel programs lowered as their quad mask variant
/// ([`super::translate_quad_masked`]): the program begins by killing the pixel
/// whose bit of the [`super::shader::USER_QUAD_MASK`] dword is clear, reads
/// `SV_Position` for it (declared if the program does not), and is not
/// depth-tested before it runs (a killed pixel must not write depth or
/// stencil). Every other translation is as before.
pub(super) fn with_quad_mask<R>(f: impl FnOnce() -> R) -> R {
    with_variant(&QUAD_MASK, true, f)
}

/// Runs `f` with console wave64 compute programs lowered as for a host of 64-lane waves and
/// then rewritten so that every host thread carries console lanes `n` and `n + 32`
/// ([`super::shader::Shader::pair_lanes`]): a host wave of 32 then is a whole console wave.
/// For the program as the console runs it (every branch on a lane mask taken by the wave,
/// [`crate::structure::structure_wide`]); other programs are refused by the rewrite.
pub(super) fn with_lane_pairs<R>(f: impl FnOnce() -> R) -> R {
    with_variant(&LANE_PAIRS, true, f)
}

/// Whether an instruction of this name samples with implicit derivatives, which the console
/// takes from the lanes of a quad (in a compute program: [`Lower::quad_lanes`]).
fn implicit_derivatives(name: &str) -> bool {
    matches!(name, "image_sample" | "image_sample_o" | "image_sample_cl" | "image_sample_b" | "image_sample_b_cl")
}

/// Whether a `ds_swizzle_b32` of this offset reads within each quad: its 2-bit selectors
/// (`offset & 0xC000 == 0x8000`, `0x8000..=0xBFFF`), or and/or/xor masks (`bit 15 == 0`)
/// that keep a lane's quad bits (2..4) and change only the two below.
fn quad_swizzle(offset: u32) -> bool {
    offset & 0xC000 == 0x8000
        || (offset & 0x8000 == 0 && offset & 0x1C == 0x1C && offset & 0x380 == 0 && offset >> 10 & 0x1F < 4)
}

/// The instructions of `p` (a program of `stage`) that read other lanes as the console's
/// lanes, by kind: a pixel program's reads within its quads (`ds_swizzle` and DPP quad
/// permutations: [`Lower::quad_read`]); a compute program's samples with implicit derivatives
/// ([`Lower::quad_lanes`]); its `ds_bpermute_b32` in a wave of 64 (each half on its own).
pub(super) fn lane_reads(p: &Program, stage: HwStage, wave64: bool) -> [usize; 3] {
    let mut n = [0; 3];
    for inst in p.blocks.iter().flat_map(|b| &b.insts) {
        let name = inst.name();
        match (stage, &inst.fields) {
            (HwStage::Ps, Fields::Ds { offset0, offset1, .. }) if name == "ds_swizzle_b32" => {
                n[0] += usize::from(quad_swizzle(u32::from(*offset0) | u32::from(*offset1) << 8));
            }
            (HwStage::Ps, Fields::Valu(v)) => {
                n[0] += usize::from(matches!(v.dpp, Some(Dpp::Row { ctrl: 0..=0xFF, .. })));
            }
            (HwStage::Cs, _) if implicit_derivatives(name) => n[1] += 1,
            (HwStage::Cs, _) if wave64 && name == "ds_bpermute_b32" => n[2] += 1,
            _ => {}
        }
    }
    n
}

/// Whether a reported maximum host wave width uses the 32-lane lowering forms
/// (`0` means unknown/unset; `1..=32` covers 32-lane and sub-32-lane hosts).
fn max_wave_is_32(lanes: u32) -> bool {
    matches!(lanes, 1..=32)
}

/// Whether lowering uses the forms for an adapter limited to 32 lanes.
pub fn host_uses_wave32() -> bool {
    // (lane pairs: lowered for waves of 64, which the pairing then makes of the host's)
    if LANE_PAIRS.get() {
        return false;
    }
    FORCED_WAVE32.get() || max_wave_is_32(HOST_MAX_WAVE.load(std::sync::atomic::Ordering::Relaxed))
}

thread_local! {
    /// See [`with_forced_wave32`].
    static FORCED_WAVE32: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Per-thread override for [`host_min_wave`] (0: defer to [`HOST_MIN_WAVE`]).
    static OVERRIDE_MIN_WAVE: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Whether `native` may also be translated with the forms for 32-lane waves
/// ([`with_forced_wave32`]) when it does not translate as it is: a console wave64 compute
/// program on a host whose widest waves are 64 lanes, and so (AMD RDNA) runs waves of 32
/// too. Those forms declare the program's wave size (`WaveSize(32)`, or 64 where it still
/// needs them), which only a compute program can; a pixel, vertex or mesh program runs at
/// whatever size the host picks.
pub fn wave32_fallback(native: &NativeProgram) -> bool {
    native.stage == HwStage::Cs
        && native.wave64
        && !host_uses_wave32()
        && HOST_MAX_WAVE.load(std::sync::atomic::Ordering::Relaxed) == 64
}

/// Runs `f` (one program's translation) with the forms for a host of 32-lane waves, on a
/// host whose widest waves are 64 lanes: for a program [`wave32_fallback`] allows that does
/// not translate for 64 lanes. The flag is put back on unwind too, for the pipeline
/// workers catch a translation's panic and go on to the next program.
pub fn with_forced_wave32<R>(f: impl FnOnce() -> R) -> R {
    with_variant(&FORCED_WAVE32, true, f)
}

pub(super) fn reads_mask_as_data(st: &Structured, i: &Inst) -> bool {
    let is_mask = |v: Value| st.masks.contains_key(&v) || st.highs.contains_key(&v);
    let ops: Vec<&Operand> = match &i.fields {
        // A mask operation (its result a mask) is no data use.
        Fields::Sop { .. }
            if i.writes
                .iter()
                .any(|&(r, w)| matches!(r, Reg::S(_)) && is_mask(w)) =>
        {
            return false;
        }
        Fields::Sop { src, .. } => src.iter().collect(),
        Fields::Valu(v)
            if !matches!(i.name(), "v_cndmask_b32") && !i.name().contains("_co_ci_") =>
        {
            v.src.iter().collect()
        }
        _ => return false,
    };
    ops.into_iter().any(|op| match *op {
        Operand::Scalar { code, .. } if code != NULL => i.read(Reg::S(code)).is_some_and(is_mask),
        _ => false,
    })
}

/// The parameters packing 16-bit rows two per dword and where each lays
/// its elements out: (first row, [(dword, register, column, columns)]).
///
/// The console gives every 16-bit element whole dwords. A parameter leads
/// with the first element of its first row, then the first element of its
/// second row. An element that shares a register behind another one (the
/// signature packs a short element into the free columns of an earlier
/// register) is NOT in that row's halves: it follows in the first
/// parameter, in row order, that has whole dwords left.
/// The title's packed pedestrian shaders show both cases: TEXCOORD7 (register 1,
/// columns 2-3, behind the two columns of TEXCOORD0) is exported in dword 3
/// of parameter 0, after TEXCOORD1's two dwords; TEXCOORD6 (register 4,
/// column 3, behind the three columns of TEXCOORD4) in dword 3 of
/// parameter 3, after TEXCOORD5 and TEXCOORD7, while the high half of
/// TEXCOORD4's second dword stays zero.
type PackedLayout = Vec<(u8, Vec<(u8, u8, u8, u8)>)>;

fn packed_layout(elements: &[SigElement], packs: &[(u8, Option<u8>)]) -> PackedLayout {
    let of_row = |r: u8| {
        let mut of: Vec<&SigElement> = elements
            .iter()
            .filter(|e| e.row == Some(u32::from(r)))
            .collect();
        of.sort_by_key(|e| e.col);
        of
    };
    let mut packs = packs.to_vec();
    packs.sort_unstable();
    packs.dedup_by_key(|p| p.0);
    // Per parameter: its first row, the dwords used, the elements.
    let mut layout: Vec<(u8, u8, Vec<(u8, u8, u8, u8)>)> = Vec::new();
    let mut behind = Vec::new();
    for &(a, b) in &packs {
        let mut placed = Vec::new();
        let mut at = 0u8;
        if !of_row(a).is_empty() {
            for r in [Some(a), b].into_iter().flatten() {
                let of = of_row(r);
                let Some((lead, more)) = of.split_first() else {
                    continue;
                };
                placed.push((at, r, lead.col, lead.cols));
                at += lead.cols.div_ceil(2);
                behind.extend(more.iter().map(|e| (r, e.col, e.cols)));
            }
        }
        layout.push((a, at, placed));
    }
    behind.sort_unstable();
    for (r, col, cols) in behind {
        let need = cols.div_ceil(2);
        if let Some(p) = layout.iter_mut().find(|p| p.1 + need <= 4) {
            p.2.push((p.1, r, col, cols));
            p.1 += need;
        }
    }
    layout.into_iter().map(|(a, _, of)| (a, of)).collect()
}

/// Where half `h` (dword h / 2, the high half when odd) of the parameter
/// whose first 16-bit row is `a` comes from: a register and column of
/// `elements`, none for padding ([`packed_layout`]; `packs` lists every
/// parameter packing two 16-bit rows per dword).
fn packed_half(
    elements: &[SigElement],
    packs: &[(u8, Option<u8>)],
    a: u8,
    h: u8,
) -> Option<(u8, u8)> {
    let layout = packed_layout(elements, packs);
    let (_, of) = layout.iter().find(|p| p.0 == a)?;
    of.iter().find_map(|&(dword, row, col, cols)| {
        let k = h.checked_sub(2 * dword)?;
        (k < cols).then_some((row, col + k))
    })
}

#[cfg(test)]
thread_local! {
    static TEST_NATIVE_F16: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// `LARP_NATIVE_F16` on a host with native 16-bit shader operations ([`set_host_native16`]):
/// console 16-bit float results rounded by the host's own conversion to half
/// ([`Lower::f16_native`], native 16-bit types in the module) instead of on the bits; the same
/// results, NaNs' included, in a fraction of the instructions. By default on NVIDIA hosts only
/// ([`set_host_nvidia`]), the one checked over every input: another host's conversion may
/// round toward zero or flush half subnormals, which `Native16BitShaderOpsSupported` does not
/// say; `0|1` overrides.
pub fn native_f16() -> bool {
    #[cfg(test)]
    if let Some(enabled) = TEST_NATIVE_F16.get() {
        return enabled;
    }
    static ON: std::sync::OnceLock<Option<bool>> = std::sync::OnceLock::new();
    let wanted = *ON.get_or_init(|| match std::env::var("LARP_NATIVE_F16").ok().as_deref().map(str::trim) {
        Some("0") => Some(false),
        Some("1") => Some(true),
        _ => None,
    });
    HOST_NATIVE16.load(std::sync::atomic::Ordering::Relaxed)
        && wanted.unwrap_or_else(|| HOST_IS_NVIDIA.load(std::sync::atomic::Ordering::Relaxed))
}

static HOST_NATIVE16: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Tells the translator whether the host device runs native 16-bit shader operations
/// (`D3D12_OPTIONS4.Native16BitShaderOpsSupported`); without them [`native_f16`] is off.
pub fn set_host_native16(on: bool) {
    HOST_NATIVE16.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// `LARP_PACKED_HALVES` (on unless `0`): a console parameter that packs two 16-bit rows per dword travels
/// from the vertex or mesh program to the pixel program as the console's own dwords, in one
/// flat (constant) 32-bit element at the parameter's first register, and the pixel program
/// interpolates the halves itself (`SV_Barycentrics` over the three vertices). Not as two rows
/// of 32-bit floats: a mesh group's outputs take half the room (a group of 48 or more output
/// components runs at half the rate of one of 44 on an NVIDIA RTX 3070). Both stages decide
/// it from the console's metadata of the parameter alone, so they agree. Only on a host with
/// `SV_Barycentrics` ([`set_host_barycentrics`]).
pub fn packed_halves() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    HOST_BARYCENTRICS.load(std::sync::atomic::Ordering::Relaxed)
        && *ON.get_or_init(|| std::env::var("LARP_PACKED_HALVES").map_or(true, |v| v.trim() != "0"))
}

/// Taken as present until the host says (offline translations and tests).
static HOST_BARYCENTRICS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// Tells the translator whether the host device runs `SV_Barycentrics`
/// (`D3D12_OPTIONS3.BarycentricsSupported`); without them [`packed_halves`] is off.
pub fn set_host_barycentrics(on: bool) {
    HOST_BARYCENTRICS.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// The semantic of [`pack_signature`]'s elements (index: the parameter's first row).
pub(super) const PACKED_SEMANTIC: &str = "LARP_PACKED";

/// [`packed_halves`]: takes out of `elements` every element that [`packed_layout`] places in
/// a parameter of `packs`, and adds for each parameter one flat uint element of four columns at
/// its first register. Returns first row -> the new element's index.
///
/// Four, whatever the parameter fills: a pixel program's input must have as many components as
/// the mesh program's output (vkd3d-proton refuses the pipeline otherwise), and neither stage
/// knows what the other fills or reads. Dwords nobody wrote are never read.
fn pack_signature(
    elements: &mut Vec<SigElement>,
    packs: &[(u8, Option<u8>)],
) -> Result<HashMap<u8, usize>, Why> {
    let layout = packed_layout(elements, packs);
    let gone: HashSet<(u32, u8)> = layout
        .iter()
        .flat_map(|p| p.1.iter().map(|&(_, row, col, _)| (u32::from(row), col)))
        .collect();
    let firsts: Vec<u8> = layout.iter().filter(|p| !p.1.is_empty()).map(|p| p.0).collect();
    if firsts.is_empty() {
        return Ok(HashMap::new());
    }
    elements.retain(|e| !e.row.is_some_and(|r| gone.contains(&(r, e.col))));
    // (A first row whose elements are all gone: its register is free for the new element.)
    let mut out = HashMap::new();
    for a in firsts {
        if elements.iter().any(|e| e.row == Some(u32::from(a))) {
            // An element the layout could not place shares the register: refused (the other
            // stage cannot know, so no fallback that it would mirror).
            return Err("a packed 16-bit parameter sharing its register");
        }
        out.insert(a, elements.len());
        elements.push(SigElement {
            name: PACKED_SEMANTIC.into(),
            index: u32::from(a),
            kind: 0,
            comp: 5,
            interp: 1,
            row: Some(u32::from(a)),
            col: 0,
            cols: 4,
            usage: 0,
            half: false,
        });
    }
    Ok(out)
}

#[cfg(test)]
#[test]
fn pack_signature_puts_a_parameter_in_one_flat_element() {
    let e = |name: &str, row: u32, col: u8, cols: u8, half: bool| SigElement {
        name: name.into(),
        index: row,
        kind: 0,
        comp: 9,
        interp: 2,
        row: Some(row),
        col,
        cols,
        usage: 0,
        half,
    };
    // Parameter 2: row 2 (four halves), row 3 (two), and row 3's second element behind them.
    let mut els = vec![
        e("A", 2, 0, 4, true),
        e("B", 3, 0, 2, true),
        e("C", 3, 2, 1, true),
        e("D", 5, 0, 4, false),
    ];
    let packed = pack_signature(&mut els, &[(2, Some(3))]).expect("packed");
    assert_eq!(els.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["D", PACKED_SEMANTIC]);
    let p = &els[packed[&2]];
    assert_eq!((p.row, p.col, p.cols, p.comp, p.interp, p.index), (Some(2), 0, 4, 5, 1, 2));
    // No parameter packs: nothing changes.
    let mut same = vec![e("D", 5, 0, 4, false)];
    assert!(pack_signature(&mut same, &[]).expect("none").is_empty());
    assert_eq!(same.len(), 1);
}

/// The pixel inputs packing two 16-bit rows per dword, as (first row,
/// second row) ([`packed_layout`]).
fn input_packs(io: &StageIo, inputs: &[SigElement]) -> Vec<(u8, Option<u8>)> {
    let StageIo::Ps {
        inputs: entries, ..
    } = io
    else {
        return Vec::new();
    };
    let partners = half_input_partners(io, inputs);
    entries
        .iter()
        .filter(|i| i.fp16 && i.pack2)
        .map(|i| {
            let b = if i.row2 != i.row {
                Some(i.row2)
            } else {
                partners.get(&i.row).copied()
            };
            (i.row, b)
        })
        .collect()
}

/// Vertex or mesh outputs of 16-bit values (see [`Lower::half_outputs`]):
/// a packed row's partner is the next 16-bit row of the signature that no
/// output entry names, taken in row order.
fn half_outputs(io: &StageIo, outputs: &[SigElement]) -> HashMap<u8, (bool, Option<u8>)> {
    let entries = match io {
        StageIo::Vs { outputs, .. } => outputs,
        StageIo::Ms(ms) => &ms.outputs,
        _ => return HashMap::new(),
    };
    let per_vertex = || entries.iter().filter(|o| o.param & 0x80 == 0);
    let mut free: Vec<u8> = outputs
        .iter()
        .filter(|e| e.half && e.kind == 0)
        .filter_map(|e| u8::try_from(e.row?).ok())
        .filter(|&r| !per_vertex().any(|o| o.row == r))
        .collect();
    free.sort_unstable();
    free.dedup();
    let mut halves: Vec<_> = per_vertex().filter(|o| o.fp16).collect();
    halves.sort_by_key(|o| o.row);
    halves
        .into_iter()
        .map(|o| {
            let b = o
                .pack2
                .then(|| free.iter().position(|&r| r > o.row))
                .flatten();
            (o.row, (o.pack2, b.map(|i| free.remove(i))))
        })
        .collect()
}

/// Pixel inputs packing two 16-bit rows per dword whose second row the
/// metadata leaves out (`row2` = `row`): as for outputs
/// ([`half_outputs`]), the next 16-bit row of the signature that no input
/// entry names, taken in row order (rows the metadata does give are taken
/// first).
fn half_input_partners(io: &StageIo, inputs: &[SigElement]) -> HashMap<u8, u8> {
    let StageIo::Ps {
        inputs: entries, ..
    } = io
    else {
        return HashMap::new();
    };
    let packed = || entries.iter().filter(|i| i.fp16 && i.pack2);
    let mut free: Vec<u8> = inputs
        .iter()
        .filter(|e| e.half && e.kind == 0)
        .filter_map(|e| u8::try_from(e.row?).ok())
        .filter(|&r| !entries.iter().any(|i| i.row == r))
        .filter(|&r| !packed().any(|i| i.row2 != i.row && i.row2 == r))
        .collect();
    free.sort_unstable();
    free.dedup();
    let mut missing: Vec<_> = packed().filter(|i| i.row2 == i.row).collect();
    missing.sort_by_key(|i| i.row);
    let mut partners = HashMap::new();
    for i in missing {
        if let Some(k) = free.iter().position(|&r| r > i.row) {
            partners.insert(i.row, free.remove(k));
        }
    }
    partners
}

fn unsupported(offset: usize, what: Why) -> Stop {
    Stop::Fail(ShaderError::Unsupported { offset, what })
}

/// The DXIL signature element each hardware color export slot writes. The
/// console numbers a pixel program's color exports densely across the logical
/// targets `CB_SHADER_MASK` enables (a nonzero nibble per target): with targets
/// 0, 2 and 4 enabled, `mrt0`, `mrt1` and `mrt2` write `SV_Target0`, `2` and
/// `4`. Decided for the whole program, since a compact slot can itself be a
/// valid row.
///
/// The compact mapping is taken only when the exports cover exactly
/// `mrt0..mrtN-1` for the N enabled rows. A program that exports a strict
/// subset of its enabled rows (e.g. the mask enables rows 0 and 2 but only
/// `mrt0` is written) keeps the direct mapping: such slots fit either
/// numbering, and the direct one is what every program used before, so an
/// ambiguous program translates as it always did. Where the enabled rows
/// are `0..N-1` both mappings are the same.
fn color_outputs(stage: &StageIo, outputs: &[SigElement], exports: &[Export]) -> [Option<usize>; 8] {
    let mut direct = [None; 8];
    let StageIo::Ps { cb_shader_mask, .. } = stage else {
        return direct;
    };
    for (id, output) in outputs.iter().enumerate() {
        if output.kind == 16
            && let Some(row @ 0..=7) = output.row
        {
            direct[row as usize].get_or_insert(id);
        }
    }
    let mut compact = [None; 8];
    let mut count = 0;
    for (row, id) in direct.iter().enumerate() {
        if (cb_shader_mask >> (4 * row)) & 0xf != 0 {
            let Some(id) = *id else { return direct };
            compact[count] = Some(id);
            count += 1;
        }
    }
    let mut slots = 0u16;
    for export in exports {
        if let Target::Color(n @ 0..=7) = export.target {
            slots |= 1 << n;
        }
    }
    if slots == (1 << count) - 1 { compact } else { direct }
}

/// Whether the console runs a pixel program's depth and stencil tests
/// before the program (`DB_SHADER_CONTROL` bit 12, DEPTH_BEFORE_SHADER:
/// what HLSL's `[earlydepthstencil]` sets), and the host can be told the
/// same (ShaderFlags ForceEarlyDepthStencil): not for a program that
/// exports depth, a stencil value or a coverage mask (bits 0 to 2 and 8,
/// or such an output), which the host cannot test before it has run.
/// Without it the host tests after the program, and what the program
/// stores through unordered views is stored for pixels the test rejects.
pub(super) fn early_depth(io: &StageIo, outputs: &[SigElement]) -> bool {
    const DEPTH_BEFORE_SHADER: u32 = 1 << 12;
    // Z_EXPORT_ENABLE, STENCIL_TEST_VAL_EXPORT_ENABLE,
    // STENCIL_OP_VAL_EXPORT_ENABLE, MASK_EXPORT_ENABLE.
    const EXPORTS: u32 = 0b111 | 1 << 8;
    let StageIo::Ps { db_shader_control, .. } = io else {
        return false;
    };
    // Coverage, depth, depth less-equal, depth greater-equal, stencil ref.
    db_shader_control & DEPTH_BEFORE_SHADER != 0
        && db_shader_control & EXPORTS == 0
        && !outputs.iter().any(|o| matches!(o.kind, 14 | 17 | 18 | 19 | 20))
}

/// Finds the whole-wave sections of `p` and the SSA values they leave.
fn find_sections(
    p: &Program,
) -> (HashMap<usize, HashMap<usize, super::wave::Section>>, HashSet<Value>) {
    let mut sections: HashMap<usize, HashMap<usize, super::wave::Section>> = HashMap::new();
    let mut section_out: HashSet<Value> = HashSet::new();
    let mut inside: HashMap<Value, (usize, usize, usize)> = HashMap::new();
    for b in 0..p.blocks.len() {
        let found = super::wave::sections(p, b);
        for (&start, sec) in &found {
            for i in start + 1..sec.end {
                for &(_, w) in &p.blocks[b].insts[i].writes {
                    inside.insert(w, (b, start, sec.end));
                }
            }
        }
        if !found.is_empty() {
            sections.insert(b, found);
        }
    }
    if inside.is_empty() {
        return (sections, section_out);
    }
    for (b, block) in p.blocks.iter().enumerate() {
        for phi in &block.phis {
            section_out.extend(phi.args.iter().filter(|a| inside.contains_key(a)));
        }
        for (i, inst) in block.insts.iter().enumerate() {
            for &(_, r) in &inst.reads {
                if let Some(&(sb, start, end)) = inside.get(&r)
                    && !(sb == b && i > start && i < end)
                {
                    section_out.insert(r);
                }
            }
        }
    }
    (sections, section_out)
}

/// Per IR block: whether multi-word `exchange_halves_batch` is safe in block
/// `b` without introducing unequal group-barrier counts across host waves or
/// touching partial final waves.
///
/// Requires `group > 32` and `group.is_multiple_of(64)` (every console wave in
/// the group has both 32-lane host halves), at least one `LaneExit::End`, and
/// `all[b] && every_thread_blocks[b] && once_per_thread[b]` so neither
/// multi-wave scalar branches/loops nor single-wave divergent scalar phis can
/// emit different barrier counts on different host waves.
fn batch_safe_blocks(st: &Structured, all: &[bool], group: u32) -> Vec<bool> {
    let n = st.exits.len();
    if group <= 32 || !group.is_multiple_of(64) {
        return vec![false; n];
    }
    if !st.exits.iter().any(|e| matches!(e, LaneExit::End)) {
        return vec![false; n];
    }
    let (Some(every), Some(once)) = (every_thread_blocks(st), once_per_thread(st)) else {
        return vec![false; n];
    };
    (0..n)
        .map(|b| {
            all.get(b).copied().unwrap_or(false)
                && every.get(b).copied().unwrap_or(false)
                && once.get(b).copied().unwrap_or(false)
        })
        .collect()
}

/// Maximum number of 32-bit half-wave exchange words needed simultaneously by
/// any whole-wave section in a batch-safe block of `p` (`>= 1`).
fn needed_exchange_width(
    p: &Program,
    sections: &HashMap<usize, HashMap<usize, super::wave::Section>>,
    section_out: &HashSet<Value>,
    batch_safe: &[bool],
    group: u32,
) -> u32 {
    use super::wave::{Op, Shape};
    let mut max_words: u32 = 1;
    for (&b, block_sections) in sections {
        if !batch_safe.get(b).copied().unwrap_or(false) {
            continue;
        }
        for (&start, sec) in block_sections {
            let mut words: u32 = 0;
            let mut f64_seen: HashSet<(Value, Value, Value)> = HashSet::new();
            for j in start + 1..sec.end {
                for &(_, w) in &p.blocks[b].insts[j].writes {
                    if !section_out.contains(&w) {
                        continue;
                    }
                    match sec.shapes.get(&w).copied() {
                        Some(Shape::Active(Op::AddH, ..)) => {
                            if group.is_multiple_of(64) {
                                words = words.saturating_add(1);
                            }
                        }
                        Some(Shape::Active(..)) => {
                            words = words.saturating_add(1);
                        }
                        Some(Shape::Prefix(Op::AddU | Op::AddF, ..)) => {
                            words = words.saturating_add(1);
                        }
                        Some(Shape::ActiveF64(lo, hi, mask, _)) => {
                            if f64_seen.insert((lo, hi, mask)) {
                                words = words.saturating_add(2);
                            }
                        }
                        _ => {}
                    }
                }
            }
            max_words = max_words.max(words);
        }
    }
    max_words
}

/// Chooses the per-console-wave exchange batch width (`1..=MAX_EXCHANGE_BATCH`)
/// without pushing compute TGSM (`base_lds_dwords + 2 * width * waves +
/// tail_lds_dwords`) past D3D12's 32 KiB limit ([`COMPUTE_GROUP_DWORDS`]).
/// Falls back to `1` when unbatched (`needed <= 1`) or when LDS headroom is
/// tight, keeping existing LDS layout untouched.
fn choose_exchange_width(
    needed: u32,
    base_lds_dwords: u32,
    tail_lds_dwords: u32,
    waves: u32,
) -> u32 {
    let wanted = needed.clamp(1, MAX_EXCHANGE_BATCH);
    if wanted == 1 || waves == 0 {
        return 1;
    }
    let fixed = base_lds_dwords.saturating_add(tail_lds_dwords);
    if fixed >= COMPUTE_GROUP_DWORDS {
        return 1;
    }
    let avail = COMPUTE_GROUP_DWORDS - fixed;
    let per_wave = 2u32.saturating_mul(waves);
    if per_wave == 0 {
        return 1;
    }
    wanted.min(avail / per_wave).max(1)
}

impl<'a> Lower<'a> {
    fn new(
        x: &'a Parts<'a>,
        bad: &'a HashMap<Value, Why>,
        ask: &'a HashSet<usize>,
        together: &'a HashSet<usize>,
        wavewise: &'a HashSet<usize>,
    ) -> Self {
        let p = x.p;
        let mut phi_at = HashMap::new();
        for (b, block) in p.blocks.iter().enumerate() {
            for (i, phi) in block.phis.iter().enumerate() {
                phi_at.insert(phi.value, (b, i));
            }
        }
        let mut s = Shader::new(x.native.stage == HwStage::Ps);
        s.inputs = x.inputs.clone();
        s.outputs = x.outputs.clone();
        let half_out = half_outputs(&x.native.io, &x.outputs);
        let packed = if !packed_halves() {
            Ok(HashMap::new())
        } else if x.native.stage == HwStage::Ps {
            let packs: Vec<_> = input_packs(&x.native.io, &x.inputs);
            let packed = pack_signature(&mut s.inputs, &packs);
            // Inputs the program never reads leave too: the vertex or mesh program may have
            // packed their parameter, which this program's metadata cannot tell (it names only
            // what it reads).
            let read_rows: HashSet<u8> = x
                .io
                .interps
                .iter()
                .map(|(_, i)| match *i {
                    Interp::Interpolated { attribute, .. }
                    | Interp::Weighted { attribute }
                    | Interp::Vertex { attribute, .. } => attribute.row,
                })
                .collect();
            s.inputs.retain(|e| {
                e.kind != 0
                    || e.name == PACKED_SEMANTIC
                    || e.row.is_some_and(|r| u8::try_from(r).is_ok_and(|r| read_rows.contains(&r)))
            });
            // (Indices after the removal.)
            packed.map(|p| {
                p.into_keys()
                    .filter_map(|a| {
                        let id = s.inputs.iter().position(|e| e.name == PACKED_SEMANTIC && e.index == u32::from(a))?;
                        Some((a, id))
                    })
                    .collect()
            })
        } else if matches!(x.native.stage, HwStage::Vs | HwStage::Ms) {
            let packs: Vec<_> = half_out
                .iter()
                .filter(|(_, (pack2, _))| *pack2)
                .map(|(&a, &(_, b))| (a, b))
                .collect();
            pack_signature(&mut s.outputs, &packs)
        } else {
            Ok(HashMap::new())
        };
        let (mut packed, packed_refused) = match packed {
            Ok(p) => (p, None),
            Err(why) => (HashMap::new(), Some(why)),
        };
        let mut pruned_packed = HashSet::new();
        let mut unpruned_mesh_fits = None;
        let quad_mask = s.pixel && QUAD_MASK.get();
        if quad_mask && !s.inputs.iter().any(|e| e.kind == 3) {
            // (in a row of its own after the program's)
            let row = s.inputs.iter().filter_map(|e| e.row).map(|r| r + 1).max().unwrap_or(0);
            s.inputs.push(SigElement {
                name: "SV_Position".into(),
                index: 0,
                kind: 3,
                comp: 9,
                interp: 4,
                row: Some(row),
                col: 0,
                cols: 4,
                usage: 0,
                half: false,
            });
        }
        if !quad_mask && early_depth(&x.native.io, &x.outputs) {
            s.flags |= flags::EARLY_DEPTH;
        }
        s.ordered_views = super::by_hash::current_lowering().ordered_views;
        let insts = || p.blocks.iter().flat_map(|b| &b.insts);
        let writes_uavs = insts().any(|i| {
            matches!(i.fields, Fields::Image { .. } | Fields::Buffer { .. })
                && (i.name().contains("store") || i.name().contains("atomic"))
        });
        let mut console_lanes = false;
        // LDS accesses get a group barrier each (a console wave split in two host waves)
        let mut split_lds = false;
        // with `split_lds`, LDS accesses in lane branches: the blocks every lane runs, and
        // where the host waves meet around those branches (`lds_meetings`)
        let mut lds_meet: Option<(Vec<bool>, Vec<Meetings>)> = None;
        // with `split_lds`, the meetings left out (`lds_left_out`)
        let mut lds_left = LdsLeft::default();
        // Whole-wave sections and the values they leave (pure IR analysis, needed
        // before LDS sizing so multi-word `exchange_halves_batch` reserves exact slots).
        let (sections, section_out) = find_sections(p);
        // a console wave64 program in two host waves of 32 (`exchange`)
        let mut exchange: Option<(u32, bool, Vec<bool>)> = None;
        let mut own_tests: Vec<bool> = Vec::new();
        let mut exchange_width: u32 = 1;
        let mut batch_blocks: Vec<bool> = Vec::new();
        // a console wave64 program in host waves of 32: the LDS dword of `wave_base`'s counter
        let mut halves: Option<u32> = None;
        // by hash: the blocks every lane runs are those the whole console wave reaches together
        let mut alike: Option<super::alike::Alike> = None;
        let mut batch_slots: Option<(u32, u32)> = None;
        let mut gone_slot: Option<(u32, bool)> = None;
        if let StageIo::Cs(cs) = x.native.io {
            s.threads = Some(cs.threads);
            // (by hash: more than the header's, for code that keeps more there: `LDS_BYTES`)
            s.lds_dwords = super::by_hash::lds_bytes(&x.native.code, &cs) / 4;
            // by hash: the LDS the program's own arrays take, short of what the console allocates
            let own_barriers = super::by_hash::current_lowering().own_barriers;
            if let Some(own) = own_barriers {
                s.lds_dwords = s.lds_dwords.min(own);
            }
            // each host wave on its own, with no barrier but the console's ([`super::by_hash::OWN_BARRIERS`])
            let own_barriers = own_barriers.is_some() && LOCAL_WAVES.get();
            // Code reading other lanes needs the console's wave size and
            // lane order; so do lane masks read as numbers, and LDS shared
            // within one wave, where the console compiler leaves out barriers.
            console_lanes = insts().any(|i| {
                let n = i.name();
                implicit_derivatives(n)
                    || n.starts_with("ds_swizzle")
                    || n.contains("permute")
                    || n.starts_with("v_mbcnt")
                    || matches!(n, "v_readlane_b32" | "v_writelane_b32")
                    || matches!(&i.fields, Fields::Valu(v) if v.dpp.is_some())
                    || reads_mask_as_data(x.st, i)
            }) || lane_constant_masks(x.st)
                // (a branch the wave takes together asks the wave)
                || !x.st.wide.is_empty();
            let orig_lds = s.lds_dwords;
            let mut wave = if x.native.wave64 { 64 } else { 32 };
            let group = cs.threads.iter().product::<u32>();
            let one_wave = group <= wave;
            let needs_gone = group > host_min_wave().min(32)
                && crate::ir::gone_on()
                && !crate::ir::left(p).is_empty();
            // A host whose waves are at most 32 lanes (NVIDIA, Intel Arc) refuses `WaveSize(64)`. A console
            // wave64 program whose cross-lane code stays inside 32-lane halves – DPP rows,
            // `ds_swizzle`, `v_permlane16` / `v_permlanex16`, which the ISA confines there – runs
            // exactly in waves of 32: the thread relabelling makes each host wave one half of a
            // console wave (lanes 32k..32k+31); so does `ds_bpermute`, which permutes within
            // each half of a wave of 64. Not when it crosses halves (`v_mbcnt`,
            // `v_readlane`, `v_writelane`, `ds_permute`, masks as numbers or lane-constant
            // masks), nor when LDS may be shared within the console wave without barriers (a
            // group over 32 threads with LDS): those still need 64-lane waves.
            if wave == 64 && host_uses_wave32() && (console_lanes || one_wave && orig_lds > 0) {
                let crosses = insts().any(|i| {
                    let n = i.name();
                    n.starts_with("v_mbcnt")
                        || matches!(n, "v_readlane_b32" | "v_writelane_b32")
                        || n.starts_with("ds_permute")
                        || reads_mask_as_data(x.st, i)
                }) || lane_constant_masks(x.st)
                    || !x.st.wide.is_empty();
                if !crosses && (s.lds_dwords == 0 || group <= 32) {
                    wave = 32;
                } else {
                    // (Groups of several console waves too: each console wave is two host
                    // waves, which exchange through their own pair of dwords.)
                    // LDS the console shares within its one wave without barriers: split into
                    // two waves of 32, a group barrier before every LDS access keeps their order
                    // – where every thread of the group gets there (no lane branch around it,
                    // no guard), else a barrier would hang the group
                    let lds = |i: &Inst| {
                        matches!(i.fields, Fields::Ds { .. })
                            && !(i.name().starts_with("ds_swizzle") || i.name().contains("permute"))
                    };
                    if super::by_hash::current_lowering().alike {
                        alike = super::alike::find(p, x.st, &x.res.waterfall.reads);
                    }
                    let every = match &alike {
                        Some(a) => Some(a.all.clone()),
                        None => all_lane_blocks(x.st),
                    };
                    if let Some(all) = every {
                        let within = |blocks: &[bool]| {
                            p.blocks.iter().enumerate().all(|(b, blk)| {
                                blk.insts.iter().all(|inst| {
                                    !lds(inst) || blocks.get(b).copied().unwrap_or(false)
                                })
                            })
                        };
                        let split = s.lds_dwords > 0 && group > 32;
                        // A barrier is passed by every thread of the group, each time: not so
                        // in the test of a loop each lane leaves on its own, which the lanes
                        // pass a different number of times ([`own_loop_tests`]) – a thread
                        // that left early would wait at the barrier behind the loop while the
                        // others wait at this one, and from there on the group's barriers are
                        // no longer the same ones for all (CS_SortRayTiles, a1bf269d5b19f025:
                        // its four loops over a thread's share of the tile list, `ds_add_u32`
                        // and `ds_add_rtn_u32` in them; on an RTX 5090 tiles drop out of the
                        // list whenever the host waves of the group go around a different
                        // number of times). For the accesses' barriers such a block counts
                        // with those only some lanes run: the waves meet before the loop and
                        // behind it ([`lds_meetings`]), as the console has no barrier in the
                        // loop either. Where that cannot keep the order (a read and a write
                        // in the loop), a barrier in the loop's test is no answer: the host
                        // waves pass it a different number of times, so they wait at
                        // different barriers, or one waits at a barrier the other never
                        // reaches (the group hangs: Xid 109 CTX SWITCH TIMEOUT). Such a block
                        // counts with those only some lanes run all the way: the branches
                        // around it, the loop's exit among them, are taken wave-wide (`need`,
                        // `structure_wide`), so both waves go around as often as the console
                        // wave does, the lanes that left guarded off as on the console.
                        let tests = own_loop_tests_with(x.st, alike.as_ref()).unwrap_or_default();
                        let once: Vec<bool> = all
                            .iter()
                            .enumerate()
                            .map(|(b, &a)| a && !tests.get(b).copied().unwrap_or(false))
                            .collect();
                        let mut lds_ok = !split || within(&once);
                        let lds_in_tests = p.blocks.iter().enumerate().any(|(b, blk)| {
                            tests.get(b).copied().unwrap_or(false) && blk.insts.iter().any(lds)
                        });
                        if split && !own_barriers && !within(&once) {
                            let lane = half_lane(p, x.native);
                            if let Some(meet) = lds_meetings(p, x.st, &once, lane) {
                                lds_meet = Some((once.clone(), meet));
                                lds_ok = true;
                            } else if !within(&all)
                                && !lds_in_tests
                                && let Some(meet) = lds_meetings(p, x.st, &all, lane)
                            {
                                // Reject fallback plans that place a retained start or exit
                                // meeting on a divergent loop test: host waves traverse that
                                // test a different number of times, causing barrier divergence.
                                let left = lds_left_out(x.native, x.io, p, x.st, &all, Some(&meet));
                                let meet_in_tests = meet.iter().enumerate().any(|(b, m)| {
                                    tests.get(b).copied().unwrap_or(false)
                                        && ((m.start && !left.start[b]) || (m.exit && !left.exit[b]))
                                });
                                if !meet_in_tests {
                                    lds_meet = Some((all.clone(), meet));
                                    lds_ok = true;
                                }
                            }
                        }
                        if !lds_ok && !own_barriers {
                            // (the blocks whose LDS accesses not every lane runs, a loop's
                            // test included: with the branches around them taken wave-wide
                            // they get their barriers)
                            for (b, blk) in p.blocks.iter().enumerate() {
                                if !once.get(b).copied().unwrap_or(false) && blk.insts.iter().any(lds) {
                                    need(b);
                                }
                            }
                        }
                        if lds_ok || own_barriers {
                            wave = 32;
                            split_lds = s.lds_dwords > 0 && group > 32 && !own_barriers;
                            if split_lds {
                                // (over the blocks the accesses' meetings were placed by: with
                                // `lds_meet`, its own, which leave out the tests of loops each
                                // lane leaves on its own)
                                let (blocks, meet) = match &lds_meet {
                                    Some((blocks, meet)) => (&blocks[..], Some(&meet[..])),
                                    None => (&all[..], None),
                                };
                                lds_left = lds_left_out(x.native, x.io, p, x.st, blocks, meet);
                            }
                            if crosses {
                                let waves = group.div_ceil(64);
                                let batch_most = if super::by_hash::current_lowering().batch && group > 32 {
                                    let most = p
                                        .blocks
                                        .iter()
                                        .map(|blk| blk.insts.iter().filter(|i| i.name() == "v_readlane_b32").count())
                                        .max()
                                        .unwrap_or(0) as u32;
                                    if most > 1 { most } else { 0 }
                                } else {
                                    0
                                };
                                let max_wave = HOST_MAX_WAVE.load(std::sync::atomic::Ordering::Relaxed);
                                let gone_wave_ok = max_wave == 0 || wave <= max_wave;
                                let tail_lds_dwords = batch_most.saturating_mul(waves)
                                    + u32::from(wave == 32 && x.native.wave64)
                                    + if needs_gone {
                                        if group.is_multiple_of(wave) && gone_wave_ok {
                                            group / wave
                                        } else {
                                            1
                                        }
                                    } else {
                                        0
                                    };
                                if !own_barriers && group > 32 && !LOCAL_WAVES.get() {
                                    batch_blocks = batch_safe_blocks(x.st, &once, group);
                                    let needed = needed_exchange_width(p, &sections, &section_out, &batch_blocks, group);
                                    exchange_width =
                                        choose_exchange_width(needed, s.lds_dwords, tail_lds_dwords, waves);
                                }
                                // lanes 32..63 are the other host wave: masks, lane reads and lane
                                // numbers go through `2 * exchange_width` exchange dwords past the
                                // program's LDS (none for host waves on their own, which exchange nothing)
                                exchange = Some((s.lds_dwords, group <= 32, once));
                                own_tests = tests.iter().zip(&all).map(|(&t, &a)| t && a).collect();
                                if !own_barriers {
                                    s.lds_dwords += 2 * exchange_width * waves;
                                }
                                // by hash: a dword for each lane read of the block that has
                                // the most, per console wave
                                if batch_most > 0 {
                                    batch_slots = Some((s.lds_dwords, batch_most));
                                    s.lds_dwords += batch_most * waves;
                                }
                            }
                        }
                    }
                }
            } else if wave == 64 && host_uses_wave32() && needs_gone {
                // `gone_slot` requires an explicit host wave size, and a 32-lane host
                // rejects `WaveSize(64)`. Neither `console_lanes` nor single-wave LDS
                // applies here, so 32-lane host waves are safe directly.
                wave = 32;
            }
            if wave == 32 && x.native.wave64 {
                // console threads go to host waves in the order the waves take them (`wave_base`)
                halves = Some(s.lds_dwords);
                s.lds_dwords += 1;
            }
            let max_wave = HOST_MAX_WAVE.load(std::sync::atomic::Ordering::Relaxed);
            // a stripped form: one dword per host wave of a group when the group is a
            // multiple of the enforced host wave size (so `flat_group()` guarantees full,
            // wave-aligned subgroups), or one shared atomic dword when the group size is
            // not wave-aligned (where hardware/Vulkan may form partial or 2D subgroups
            // whose count and flat-id ranges do not match `console_thread() >> log2(wave)`).
            let gone_wave_ok = max_wave == 0 || wave <= max_wave;
            if needs_gone {
                let per_wave = group.is_multiple_of(wave) && gone_wave_ok;
                gone_slot = Some((s.lds_dwords, per_wave));
                s.lds_dwords += if per_wave { group / wave } else { 1 };
            }
            // Sub-32-lane hosts (e.g., Intel Arc Alchemist min=8 / Battlemage min=16) may
            // compile unset compute shaders at SIMD8/SIMD16, splitting a 32-lane console
            // wave across multiple subgroups without barriers. Enforce `WaveSize(32)` when
            // the shader uses LDS; `flat_group()` automatically flattens non-32-multiple
            // X dimensions for Vulkan full-subgroup legality.
            let sub_32_lds = wave == 32
                && s.lds_dwords > 0
                && host_min_wave() < 32
                && (max_wave == 0 || max_wave >= 32);
            if console_lanes
                || one_wave && orig_lds > 0
                || (gone_slot.is_some() && gone_wave_ok)
                || sub_32_lds
            {
                s.wave_size = Some(wave);
            }
        }
        let mut no_barrier = HashSet::new();
        let (mut mesh_counts, mut alloc_region) = (None, HashSet::new());
        if let StageIo::Ms(ms) = &x.native.io {
            s.prims = x.prims.clone();
            if let Some(live) = MESH_LIVE_OUTPUTS.with(|c| c.borrow().clone()) {
                unpruned_mesh_fits = Some(
                    super::container::mesh_output_bytes(
                        &s.outputs,
                        &s.prims,
                        ms.max_vertices,
                        ms.max_primitives,
                    ) <= super::container::MESH_OUTPUT_LIMIT,
                );
                s.outputs.retain(|e| live.keeps_vertex(e));
                s.prims.retain(|e| live.keeps_primitive(e));
                let mut rebuilt = HashMap::new();
                for a in packed.into_keys() {
                    if let Some(id) = s
                        .outputs
                        .iter()
                        .position(|e| e.name == PACKED_SEMANTIC && e.index == u32::from(a))
                    {
                        rebuilt.insert(a, id);
                    } else {
                        pruned_packed.insert(a);
                    }
                }
                packed = rebuilt;
            }
            s.threads = Some([ms.threads, 1, 1]);
            s.lds_dwords = ms.lds_bytes.div_ceil(4);
            s.mesh = Some(super::shader::Mesh {
                max_vertices: ms.max_vertices,
                max_primitives: ms.max_primitives,
                topology: ms.topology,
            });
            // Barriers order the lanes' LDS accesses; the console's
            // allocation request needs them too, but the host does not. One
            // lane sends that request, and what it dominates (the path for
            // counts out of range) runs in that lane alone, so its barrier
            // would hang the host.
            let order = crate::ir::reverse_postorder(&p.blocks);
            let mut index = vec![usize::MAX; p.blocks.len()];
            for (n, &b) in order.iter().enumerate() {
                index[b] = n;
            }
            let idom = crate::ir::idoms(&p.blocks, &order, &index);
            let alloc: Vec<usize> = (0..p.blocks.len())
                .filter(|&b| {
                    p.blocks[b].insts.iter().any(|i| {
                        i.name() == "s_sendmsg"
                            && matches!(i.fields, Fields::Sopp { imm } if imm & 0xF == GS_ALLOC_REQ)
                    })
                })
                .collect();
            for &b in &order {
                let mut d = b;
                let dominated = loop {
                    if alloc.contains(&d) {
                        break true;
                    }
                    if idom[d] == d || idom[d] == usize::MAX {
                        break false;
                    }
                    d = idom[d];
                };
                if ms.lds_bytes == 0 || dominated {
                    no_barrier.insert(b);
                }
                if dominated {
                    alloc_region.insert(b);
                }
            }
            // `LARP_MESH_COUNTS=exact`: the first block after the request that every thread
            // passes once, with a barrier ahead of every export the request does not dominate.
            if mesh_counts_exact(super::by_hash::current_hash())
                && let [a] = alloc[..]
                && s.lds_dwords + 2 <= MESH_GROUP_DWORDS
                && let Some((all, once)) = every_thread_blocks(x.st).zip(once_per_thread(x.st))
            {
                let dominates = |c: usize, mut b: usize| loop {
                    if b == c {
                        break true;
                    }
                    if idom[b] == b || idom[b] == usize::MAX {
                        break false;
                    }
                    b = idom[b];
                };
                let first = |b: usize, name: &str| p.blocks[b].insts.iter().position(|i| i.name() == name);
                let request = first(a, "s_sendmsg").unwrap_or(usize::MAX);
                let site = order
                    .iter()
                    .copied()
                    .filter(|&b| index[b] > index[a] && !alloc_region.contains(&b))
                    .filter(|&b| all.get(b).copied().unwrap_or(false) && once.get(b).copied().unwrap_or(false))
                    .find_map(|c| first(c, "s_barrier").map(|at| (c, at)));
                // Every loop after the counts' barrier: a lane the loop limit stops leaves the
                // program (`abort_block`), and one that leaves before that barrier hangs the
                // group there (0bd4d80ad23b106b lost the device so on NVIDIA).
                let loops_after = |c: usize| {
                    (0..p.blocks.len()).all(|b| {
                        index[b] == usize::MAX
                            || !p.blocks[b].preds.iter().any(|&q| index[q] != usize::MAX && index[q] >= index[b])
                            || dominates(c, b)
                    })
                };
                let fits = site.is_some_and(|(c, at)| {
                    loops_after(c)
                        && (0..p.blocks.len()).all(|b| {
                        p.blocks[b].insts.iter().enumerate().all(|(k, i)| {
                            !matches!(i.fields, Fields::Exp { .. })
                                || if alloc_region.contains(&b) {
                                    b != a || k > request
                                } else {
                                    dominates(c, b) && (b != c || k > at)
                                }
                        })
                    })
                });
                if let (true, Some((c, _))) = (fits, site) {
                    mesh_counts = Some((c, s.lds_dwords));
                    s.lds_dwords += 2;
                }
            }
            if mesh_counts.is_none() {
                alloc_region.clear();
            }
        }
        let own_bits: super::own_bits::OwnBits = match &exchange {
            Some((_, false, _)) if !LOCAL_WAVES.get() => {
                super::own_bits::find(p, x.st)
            }
            _ => Default::default(),
        };
        let made_of = match &exchange {
            Some((_, false, all)) if CONSOLE_BRANCHES.get() && !LOCAL_WAVES.get() => {
                let mut per_lane = x.res.waterfall.reads.clone();
                per_lane.extend(own_bits.totals.iter().chain(&own_bits.alike).copied());
                scalar_made(p, x.st, all, &per_lane)
            }
            _ => Made::default(),
        };
        // a console wave in two host waves that exchange: the first-lane reads that need no
        // exchange ([`with_made`])
        let scalars = match &exchange {
            Some((_, false, all)) if !LOCAL_WAVES.get() && MADE.get() => super::made::find(p, x.st, all),
            _ => Default::default(),
        };
        let lds_one = match s.threads {
            Some(threads) if split_lds && lds_one_thread_on() => lds_one_thread(p, x.st, threads),
            _ => HashSet::new(),
        };
        // A single-thread chain relies on keeping its first meeting.
        // Disjoint writes rely on the same property for their own runs.
        // Use only one proof per block, even where the runs partly overlap.
        if !lds_one.is_empty() && !lds_left.writes.is_empty() {
            let single: HashSet<_> = lds_one.iter().map(|&(b, _)| b).collect();
            lds_left.writes.retain(|(b, _)| !single.contains(b));
        }
        Lower {
            s,
            x,
            bad,
            lane_fail: HashMap::new(),
            vals: HashMap::new(),
            floats: HashMap::new(),
            block: vec![None; p.blocks.len()],
            cur: 0,
            bools: HashMap::new(),
            reordered: Reordered::new(&x.st.bools),
            lane_bits: HashMap::new(),
            phi_at,
            readers: Readers::of(p, x.res),
            mask_phis: HashMap::new(),
            pending_masks: Vec::new(),
            data_phis: Vec::new(),
            read_phis: HashSet::new(),
            stale: HashSet::new(),
            params: x.res.params.iter().map(|&(v, p, d)| (v, (p, d))).collect(),
            user_data: None,
            user_reads: BTreeMap::new(),
            half_views: Default::default(),
            half_accesses: 0,
            constant_reads: BTreeMap::new(),
            slot_entries: Default::default(),
            halves_only: Default::default(),
            samplers: Vec::new(),
            descriptors: x
                .res
                .descriptors
                .iter()
                .map(|d| ((d.site, d.role == Role::Sampler), &d.source))
                .collect(),
            scalar: x.res.scalar.iter().copied().collect(),
            exports: x.io.exports.iter().map(|e| (e.site, e)).collect(),
            interps: {
                let mut m: HashMap<Site, &Interp> = x.io.interps.iter().map(|(s, i)| (*s, i)).collect();
                // A first half whose result is also read as data (an f16 second half keeps
                // the other half of its dst, PS_DeferredTextured): evaluated as the pair it
                // starts. Approximate for those other bits (P0 + i P10 on the console); a
                // first half only the second half reads is gone before lowering.
                for (_, i) in &x.io.interps {
                    if let Interp::Interpolated { first, .. } = i {
                        for s in first {
                            m.entry(*s).or_insert(i);
                        }
                    }
                }
                m
            },
            handles: HashMap::new(),
            strides: HashMap::new(),
            shifts: HashMap::new(),
            constants: HashMap::new(),
            edges: HashMap::new(),
            exported: vec![false; p.blocks.len()],
            rpo: vec![usize::MAX; p.blocks.len()],
            tail: vec![None; p.blocks.len()],
            writes_uavs,
            src0: None,
            console_lanes,
            split_lds,
            lds_meet,
            lds_left,
            lds_counts: [0; 2],
            lds_one,
            local: exchange.is_some() && LOCAL_WAVES.get(),
            local_ok: false,
            local_any: LOCAL_ANY.get(),
            uniform: match &exchange {
                Some((_, false, all)) if !LOCAL_WAVES.get() => lane_uniform(p, x.st, all),
                _ => HashSet::new(),
            },
            alike: if exchange.as_ref().is_some_and(|e| !e.1) && !LOCAL_WAVES.get() { alike } else { None },
            batch_slots: if LOCAL_WAVES.get() { None } else { batch_slots },
            lane_batch: HashMap::new(),
            own_bits,
            exchange,
            own_tests,
            exchange_width,
            batch_blocks,
            clane: None,
            pair: None,
            halves,
            wave_base: None,
            flat: None,
            no_barrier,
            mesh_counts,
            alloc_region,
            mesh_live: None,
            half_outputs: half_out,
            packed,
            pruned_packed,
            unpruned_mesh_fits,
            packed_refused,
            color_outputs: color_outputs(&x.native.io, &x.outputs, &x.io.exports),
            mask_data: match x.native.stage {
                HwStage::Cs => MaskData::Console,
                HwStage::Ps | HwStage::Vs => MaskData::Host,
                _ => MaskData::None,
            },
            mask_ok: false,
            ballots: HashMap::new(),
            balloting: HashSet::new(),
            def_block: p
                .blocks
                .iter()
                .enumerate()
                .flat_map(|(b, block)| {
                    block
                        .insts
                        .iter()
                        .flat_map(move |i| i.writes.iter().map(move |w| (w.1, b)))
                        .chain(block.phis.iter().map(move |phi| (phi.value, b)))
                })
                .collect(),
            cur_ir: 0,
            cur_site: (0, 0),
            made_of,
            made: HashMap::new(),
            made_phis: Vec::new(),
            unguarded: false,
            latched: x.st.latched,
            cur_inst: 0,
            scalars,
            free: HashMap::new(),
            free_on: false,
            free_phis: Vec::new(),
            free_bits: HashSet::new(),
            sections,
            section_out,
            active_reds: HashMap::new(),
            active_skip: HashSet::new(),
            code_table: None,
            counters: HashMap::new(),
            abort: None,
            rules: super::by_hash::current(),
            meets: Vec::new(),
            every: if crate::ir::left(p).is_empty() { None } else { all_lane_blocks(x.st) },
            quad_live: HashMap::new(),
            quad_live_on: HashSet::new(),
            quad_whole: None,
            quad_pos: None,
            quad_every: None,
            left: if crate::ir::gone_on() { crate::ir::left(p) } else { Vec::new() },
            inner: vec![None; p.blocks.len()],
            ways: Vec::new(),
            gone: HashMap::new(),
            ask,
            together,
            wavewise,
            gone_slot,
            gone_own: None,
            span: None,
            live_guards: HashMap::new(),
            round16: round16(p),
            mode16: Some(0),
            ray_queries: HashMap::new(),
        }
    }

    /// The dword of the program's code at byte `byte` (a constant table
    /// the compiler appends to the code), as an internal constant array.
    // shortcut: an index outside the table reads its last dword (the
    // console would read whatever memory follows the code).
    fn code_dword(&mut self, byte: V) -> Result<V, Why> {
        let (g, base, len) = match self.code_table {
            Some(t) => t,
            None => {
                let first = self
                    .x
                    .res
                    .scalar
                    .iter()
                    .map(|s| s.1)
                    .chain(self.x.res.descriptors.iter().flat_map(|d| {
                        d.source.leaves().into_iter().filter_map(|l| match l {
                            Source::Built { address, .. } => Some(*address),
                            _ => None,
                        })
                    }))
                    .filter(|a| a.param == CODE)
                    .map(|a| a.offset & !3)
                    .min()
                    .ok_or("a code table")?;
                // The table is what the compiler appends after the last
                // instruction. An address whose constant part lies lower
                // (the `s_getpc_b64` base with the table's offset in its
                // computed term) took the instructions in as well: 4432
                // and 4592 dwords for 77a7af30c430cd16 and d9978c76c746d809,
                // that now keep 165 and 158. The host keeps the array per
                // thread in local memory (NVIDIA: 17744 and 18384 bytes), and
                // that times the card's resident threads passes 2^32 bytes.
                let code_end = self
                    .x
                    .p
                    .blocks
                    .iter()
                    .flat_map(|b| b.insts.iter())
                    .map(|i| i.machine.offset + 4 * i.machine.words.len())
                    .max()
                    .unwrap_or(0) as u32;
                // (No bytes after the instructions: keep the old table.)
                let first = if (code_end as usize) < self.x.native.code.len() {
                    first.max(code_end & !3)
                } else {
                    first
                };
                let code = &self.x.native.code;
                let words: Vec<u32> = code
                    .get(first as usize..)
                    .ok_or("a code table past the code")?
                    .chunks(4)
                    .map(|c| {
                        let mut w = [0u8; 4];
                        w[..c.len()].copy_from_slice(c);
                        u32::from_le_bytes(w)
                    })
                    .collect();
                if words.is_empty() {
                    return Err("a code table past the code");
                }
                let elems: Vec<V> = words.iter().map(|&w| self.s.m.i32(w)).collect();
                let arr = self.s.m.array(words.len() as u32, self.s.t.i32);
                let init = self.s.m.aggregate(arr, &elems);
                let g = self.s.m.constant_global("code", init);
                let t = (g, first, words.len() as u32);
                self.code_table = Some(t);
                t
            }
        };
        let c = self.cur;
        let k = self.s.m.i32(base);
        let rel = self.s.m.bin(c, Bin::Sub, byte, k);
        let two = self.s.m.i32(2);
        let index = self.s.m.bin(c, Bin::LShr, rel, two);
        let last = self.s.m.i32(len - 1);
        let over = self.s.m.cmp(c, pred::IUGT, index, last);
        let index = self.s.m.select(c, over, last, index);
        let at = self.s.m.element(c, g, index);
        Ok(self.s.m.load(c, at))
    }

    /// A global memory load (`global_load_*`): from the program's constant
    /// table, or from a root SRV at the address the title sets.
    fn flat(&mut self, inst: &Inst, b: usize, i: usize) -> Result<(), Why> {
        let Fields::Flat { dst, .. } = &inst.fields else {
            unreachable!()
        };
        let name = inst.name();
        if self.scalar.get(&(b, i)).is_some_and(|a| a.param == MEMORY) {
            return self.memory_flat(inst, b, i);
        }
        let rest = name
            .strip_prefix("global_load_")
            .ok_or("a global memory write")?;
        let (n, sub) = match rest {
            "dword" => (1, None),
            "dwordx2" => (2, None),
            "dwordx3" => (3, None),
            "dwordx4" => (4, None),
            "ubyte" => (1, Some((8, false))),
            "sbyte" => (1, Some((8, true))),
            "ushort" => (1, Some((16, false))),
            "sshort" => (1, Some((16, true))),
            _ => return Err(name),
        };
        let a = *self
            .scalar
            .get(&(b, i))
            .ok_or("an untracked global address")?;
        let guard = self.guard(b, i)?;
        let Some(Operand::Vector { reg, .. }) = *dst else {
            return Err("a global load result");
        };
        let c = self.cur;
        let mut off = self.s.m.i32(a.offset);
        if let Some(d) = a.dynamic {
            let d = self.i32_of(d)?;
            off = self.s.m.bin(c, Bin::Add, off, d);
        }
        let h = if a.param == CODE {
            None
        } else {
            let src = Source::Built {
                address: a,
                bits: 0,
                words: [0, 0],
            };
            if let Some(bias) = self.root_bias(a.param) {
                off = self.s.m.bin(c, Bin::Add, off, bias);
            }
            Some(self.handle((b, i), &src, false, (11, 0))?)
        };
        let dword = |l: &mut Self, byte: V| -> Result<V, Why> {
            match h {
                None => l.code_dword(byte),
                Some(h) => {
                    let c = l.cur;
                    let (u, mask, al) = (l.s.m.undef(l.s.t.i32), l.s.m.i8(1), l.s.m.i32(4));
                    let r = l.s.op(
                        c,
                        "rawBufferLoad.f32",
                        Attr::ReadOnly,
                        l.s.t.res_ret,
                        139,
                        &[h, byte, u, mask, al],
                    );
                    let x = l.s.m.extract(c, r, 0);
                    Ok(l.as_int(x))
                }
            }
        };
        for k in 0..n {
            let x = match sub {
                None => {
                    let four = self.s.m.i32(4 * k);
                    let at = self.s.m.bin(c, Bin::Add, off, four);
                    dword(self, at)?
                }
                Some((width, signed)) => {
                    // shortcut: the field is taken not to cross a dword.
                    let (not3, three) = (self.s.m.i32(!3), self.s.m.i32(3));
                    let at = self.s.m.bin(c, Bin::And, off, not3);
                    let w = dword(self, at)?;
                    let byte = self.s.m.bin(c, Bin::And, off, three);
                    let sh = self.s.m.bin(c, Bin::Shl, byte, three);
                    let x = self.s.m.bin(c, Bin::LShr, w, sh);
                    let left = self.s.m.i32(32 - width);
                    let x = self.s.m.bin(c, Bin::Shl, x, left);
                    self.s
                        .m
                        .bin(c, if signed { Bin::AShr } else { Bin::LShr }, x, left)
                }
            };
            self.write(inst, Reg::V(reg + k as u8), x, guard);
        }
        Ok(())
    }

    /// Whether block `b` may batch multiple half-wave exchanges into a single
    /// `exchange_halves_batch` round without risking unequal group barriers
    /// across console waves.
    fn can_batch_block(&self, b: usize) -> bool {
        self.exchange_width > 1
            && !self.local
            && self.exchange.as_ref().is_some_and(|e| !e.1)
            && self.batch_blocks.get(b).copied().unwrap_or(false)
    }

    /// Whether evaluating any `Value` in `seeds` can read a `Value` still queued
    /// in `pending_defs`, recursively following `st.highs` and `st.masks` BDD
    /// atoms (`Lower::get` -> `mask_dword` -> `boolean`) with cycle protection.
    fn values_depend_on_pending(
        &self,
        seeds: impl IntoIterator<Item = Value>,
        pending_defs: &HashSet<Value>,
    ) -> bool {
        if pending_defs.is_empty() {
            return false;
        }
        let mut stack: Vec<Value> = seeds.into_iter().collect();
        let mut visited: HashSet<Value> = HashSet::new();
        while let Some(v) = stack.pop() {
            if pending_defs.contains(&v) {
                return true;
            }
            if !visited.insert(v) {
                continue;
            }
            if let Some(&lo) = self.x.st.highs.get(&v)
                && !visited.contains(&lo)
            {
                stack.push(lo);
            }
            if let Some(&m) = self.x.st.masks.get(&v) {
                for atom in self.x.st.bools.support(m) {
                    for dep in atom.values() {
                        if !visited.contains(&dep) {
                            stack.push(dep);
                        }
                    }
                }
            }
        }
        false
    }

    /// Whether lowering `sh` reads any `Value` still queued in `pending_defs`
    /// (directly as an operand or recursively through tracked mask/high dwords).
    fn shape_depends_on_pending(&self, sh: super::wave::Shape, pending_defs: &HashSet<Value>) -> bool {
        use super::wave::Shape;
        match sh {
            Shape::K(_) => false,
            Shape::Value(v) => self.values_depend_on_pending([v], pending_defs),
            Shape::Masked(src, mask, _)
            | Shape::Active(_, src, mask, _)
            | Shape::Prefix(_, src, mask, _, _) => self.values_depend_on_pending([src, mask], pending_defs),
            Shape::ActiveF64(lo, hi, mask, _) => {
                self.values_depend_on_pending([lo, hi, mask], pending_defs)
            }
        }
    }

    /// Lowers a whole-wave section (`start + 1..end`) in block `b`. When
    /// running a console wave64 shader as two 32-lane host waves with
    /// `can_batch_block(b)`, batches independent half-wave exchanges across the
    /// section into `exchange_halves_batch` rounds (`2` group barriers per
    /// round instead of `2K`), flushing early whenever a later output depends
    /// on a queued reduction's result.
    fn lower_section(&mut self, b: usize, start: usize, end: usize) {
        if !self.can_batch_block(b) {
            for j in start + 1..end {
                self.section_inst(b, j, start);
                self.mode16 = round16_after(&self.x.p.blocks[b].insts[j], self.mode16);
            }
            return;
        }
        const UNKNOWN: Why = "a whole-wave section step the simulation does not follow";
        enum Combine {
            Active {
                w: Value,
                op: super::wave::Op,
                float: bool,
                slot: usize,
            },
            Prefix {
                w: Value,
                float: bool,
                local_prefix: V,
                slot: usize,
            },
            HalfSum {
                w: Value,
                mode16: Option<u8>,
                slot: usize,
            },
            ActiveF64 {
                w: Value,
                high: bool,
                slot_lo: usize,
                slot_hi: usize,
            },
        }
        let mut batch_words: Vec<V> = Vec::new();
        let mut combines: Vec<Combine> = Vec::new();
        let mut f64_seen: HashMap<(Value, Value, Value), (usize, usize)> = HashMap::new();
        let mut pending_defs: HashSet<Value> = HashSet::new();
        let flush = |this: &mut Self,
                     batch_words: &mut Vec<V>,
                     combines: &mut Vec<Combine>,
                     f64_seen: &mut HashMap<(Value, Value, Value), (usize, usize)>,
                     pending_defs: &mut HashSet<Value>,
                     restore_mode16: Option<u8>| {
            if combines.is_empty() {
                return;
            }
            let exchanged = this.exchange_halves_batch(this.cur, batch_words);
            let mut f64_combined: HashMap<(usize, usize), (V, V)> = HashMap::new();
            for item in combines.drain(..) {
                match item {
                    Combine::Active { w, op, float, slot } => {
                        let (lo, hi) = exchanged[slot];
                        let r = this.combine_active_halves(op, float, lo, hi);
                        let r = if float { this.as_int(r) } else { r };
                        this.vals.insert(w, Val::I32(r));
                    }
                    Combine::Prefix { w, float, local_prefix, slot } => {
                        let (lo, _) = exchanged[slot];
                        let r = this.combine_prefix_halves(float, local_prefix, lo);
                        let r = if float { this.as_int(r) } else { r };
                        this.vals.insert(w, Val::I32(r));
                    }
                    Combine::HalfSum { w, mode16, slot } => {
                        this.mode16 = mode16;
                        let (lo, hi) = exchanged[slot];
                        let r = this.half_sum_combine(lo, hi);
                        this.vals.insert(w, Val::I32(r));
                    }
                    Combine::ActiveF64 { w, high, slot_lo, slot_hi } => {
                        let (r_lo, r_hi) = *f64_combined.entry((slot_lo, slot_hi)).or_insert_with(|| {
                            let (lo0, lo1) = exchanged[slot_lo];
                            let (hi0, hi1) = exchanged[slot_hi];
                            this.active_f64_sum_combine(lo0, lo1, hi0, hi1)
                        });
                        this.vals.insert(w, Val::I32(if high { r_hi } else { r_lo }));
                    }
                }
            }
            batch_words.clear();
            f64_seen.clear();
            pending_defs.clear();
            this.mode16 = restore_mode16;
        };
        let mut cur_mode16 = self.mode16;
        for j in start + 1..end {
            let mode_at_j = cur_mode16;
            let inst = &self.x.p.blocks[b].insts[j];
            cur_mode16 = round16_after(inst, cur_mode16);
            for &(_, w) in &inst.writes {
                if !self.section_out.contains(&w) {
                    self.vals.insert(w, Val::Missing(UNKNOWN));
                    continue;
                }
                let Some(sh) = self.sections[&b][&start].shapes.get(&w).copied() else {
                    self.vals.insert(w, Val::Missing(UNKNOWN));
                    continue;
                };
                if self.shape_depends_on_pending(sh, &pending_defs) {
                    flush(
                        self,
                        &mut batch_words,
                        &mut combines,
                        &mut f64_seen,
                        &mut pending_defs,
                        mode_at_j,
                    );
                }
                use super::wave::{Op, Shape};
                match sh {
                    Shape::K(_) | Shape::Value(_) | Shape::Masked(..) => {
                        let own = self.own_bits.totals.contains(&w);
                        let val = match self.shape(sh, own) {
                            Ok(x) => Val::I32(x),
                            Err(why) => Val::Missing(why),
                        };
                        self.vals.insert(w, val);
                    }
                    Shape::ActiveF64(lo, hi, mask, high) => {
                        if let Some(&(slot_lo, slot_hi)) = f64_seen.get(&(lo, hi, mask)) {
                            combines.push(Combine::ActiveF64 { w, high, slot_lo, slot_hi });
                            pending_defs.insert(w);
                        } else {
                            match self.active_f64_sum_local(lo, hi, mask) {
                                Ok((r_lo, r_hi)) => {
                                    let slot_lo = batch_words.len();
                                    batch_words.push(r_lo);
                                    let slot_hi = batch_words.len();
                                    batch_words.push(r_hi);
                                    f64_seen.insert((lo, hi, mask), (slot_lo, slot_hi));
                                    combines.push(Combine::ActiveF64 { w, high, slot_lo, slot_hi });
                                    pending_defs.insert(w);
                                }
                                Err(why) => {
                                    self.vals.insert(w, Val::Missing(why));
                                }
                            }
                        }
                    }
                    Shape::Active(Op::AddH, src, mask, ident) => {
                        self.mode16 = mode_at_j;
                        match self.prepare_wave_input(Op::AddH, src, mask, ident, None).and_then(|x| self.half_sum_local(x)) {
                            Ok(mine) => {
                                let slot = batch_words.len();
                                batch_words.push(mine);
                                combines.push(Combine::HalfSum { w, mode16: mode_at_j, slot });
                                pending_defs.insert(w);
                            }
                            Err(why) => {
                                self.vals.insert(w, Val::Missing(why));
                            }
                        }
                    }
                    Shape::Active(op, src, mask, ident) => {
                        match self.prepare_wave_input(op, src, mask, ident, None) {
                            Ok(x) => {
                                let float = matches!(op, Op::AddF | Op::MinF | Op::MaxF);
                                let r = self.wave_active_local(op, x, float);
                                let rb = if float { self.as_int(r) } else { r };
                                let slot = batch_words.len();
                                batch_words.push(rb);
                                combines.push(Combine::Active { w, op, float, slot });
                                pending_defs.insert(w);
                            }
                            Err(why) => {
                                self.vals.insert(w, Val::Missing(why));
                            }
                        }
                    }
                    Shape::Prefix(op, src, mask, ident, inclusive) => {
                        match self.prepare_wave_input(op, src, mask, ident, Some(inclusive)) {
                            Ok(x) => {
                                if !matches!(op, Op::AddU | Op::AddF) {
                                    self.vals.insert(w, Val::Missing("a wave prefix of an operation other than a sum"));
                                    continue;
                                }
                                let float = op == Op::AddF;
                                let (local_prefix, total_bits) = self.wave_prefix_local(x, float, inclusive);
                                let slot = batch_words.len();
                                batch_words.push(total_bits);
                                combines.push(Combine::Prefix { w, float, local_prefix, slot });
                                pending_defs.insert(w);
                            }
                            Err(why) => {
                                self.vals.insert(w, Val::Missing(why));
                            }
                        }
                    }
                }
            }
        }
        flush(
            self,
            &mut batch_words,
            &mut combines,
            &mut f64_seen,
            &mut pending_defs,
            cur_mode16,
        );
        self.mode16 = cur_mode16;
    }

    /// Whether an unwrapped active-EXEC butterfly reduction can be lifted to
    /// DXIL wave intrinsics for the current stage, block, and wave configuration.
    fn can_lift_active_red(
        &self,
        b: usize,
        red: super::wave::ActiveRed,
        every_thread: &mut Option<Option<Vec<bool>>>,
        once: &mut Option<Option<Vec<bool>>>,
    ) -> bool {
        if self.s.pixel || self.s.mesh.is_some() || self.x.native.stage != HwStage::Cs {
            return false;
        }
        let group = self.s.threads.map_or(0, |t| t.iter().product::<u32>());
        // Every console lane simulated by `wave::active_reductions` must be active at entry:
        // a partial Wave64 (e.g. 32 threads) has inactive lanes 32..63 that `v_readlane_b32`
        // / `v_writelane_b32` can still observe despite EXEC.
        let console_wave = if self.x.p.wave64 { 64 } else { 32 };
        if group == 0 || !group.is_multiple_of(console_wave) {
            return false;
        }
        if red.full64 {
            if self.local {
                return false;
            }
            if self.exchange.is_some() {
                // `exchange_halves` emits group barriers, so every thread in the group
                // must reach block `b` together on the same iteration. Compute the
                // whole-group CFG proofs lazily only when a split Wave64 candidate needs them.
                if !self.exchange.as_ref().is_some_and(|e| !e.1) || !self.all_lanes(b) {
                    return false;
                }
                let et = every_thread.get_or_insert_with(|| every_thread_blocks(self.x.st));
                if !et.as_ref().is_some_and(|e| e.get(b).copied().unwrap_or(false)) {
                    return false;
                }
                let op = once.get_or_insert_with(|| once_per_thread(self.x.st));
                op.as_ref().is_some_and(|o| o.get(b).copied().unwrap_or(false))
            } else {
                self.s.wave_size == Some(64)
            }
        } else {
            self.s.wave_size == Some(32)
        }
    }

    /// Finds unwrapped same-block active-EXEC butterfly reductions in all-lane
    /// compute blocks and marks butterfly steps made dead by lifting so
    /// lowering skips them without emitting dead shuffles or barriers.
    fn find_active_reds(&mut self) {
        if self.s.pixel || self.s.mesh.is_some() || self.x.native.stage != HwStage::Cs {
            return;
        }
        let group = self.s.threads.map_or(0, |t| t.iter().product::<u32>());
        let console_wave = if self.x.p.wave64 { 64 } else { 32 };
        if group == 0
            || !group.is_multiple_of(console_wave)
            || !matches!(self.s.wave_size, Some(32 | 64))
        {
            return;
        }
        let Some(all) = all_lane_blocks(self.x.st) else {
            return;
        };
        let tests = own_loop_tests(self.x.st).unwrap_or_default();
        let mut every_thread: Option<Option<Vec<bool>>> = None;
        let mut once: Option<Option<Vec<bool>>> = None;
        let p = self.x.p;
        let mut candidates: Vec<(usize, HashMap<usize, (Value, super::wave::ActiveAction)>)> =
            Vec::new();
        for b in 0..p.blocks.len() {
            if !all.get(b).copied().unwrap_or(false) || tests.get(b).copied().unwrap_or(false) {
                continue;
            }
            let found = super::wave::active_reductions(
                p,
                b,
                &self.x.st.guards[b],
                self.sections.get(&b),
            );
            let eligible: HashMap<usize, (Value, super::wave::ActiveAction)> = found
                .into_iter()
                .filter(|&(_, (_, action))| match action {
                    super::wave::ActiveAction::Reduce(red) => {
                        self.can_lift_active_red(b, red, &mut every_thread, &mut once)
                    }
                    super::wave::ActiveAction::Copy(_) => true,
                })
                .collect();
            if !eligible.is_empty() {
                candidates.push((b, eligible));
            }
        }
        if candidates.is_empty() {
            return;
        }
        let mut uses: HashMap<Value, usize> = HashMap::new();
        for block in &p.blocks {
            for phi in &block.phis {
                for &a in &phi.args {
                    *uses.entry(a).or_insert(0) += 1;
                }
            }
            for inst in &block.insts {
                for &(_, r) in &inst.reads {
                    *uses.entry(r).or_insert(0) += 1;
                }
            }
        }
        let protected = |w: Value| {
            self.scalars.needed.contains(&w)
                || self.x.st.masks.contains_key(&w)
                || self.x.st.highs.contains_key(&w)
                || self.x.st.scc_some.contains_key(&w)
                || self.own_bits.totals.contains(&w)
        };
        for (b, eligible) in candidates {
            let insts = &p.blocks[b].insts;
            let mut changed: HashSet<Value> = HashSet::new();
            let mut j = insts.len();
            while j > 0 {
                j -= 1;
                if self
                    .sections
                    .get(&b)
                    .is_some_and(|m| m.iter().any(|(&s, sec)| j >= s && j <= sec.end))
                {
                    continue;
                }
                let inst = &insts[j];
                if self.made_of.evals.contains(&(b, j)) {
                    continue;
                }
                let all_dead = !inst.writes.is_empty()
                    && inst
                        .writes
                        .iter()
                        .all(|&(_, w)| uses.get(&w).copied().unwrap_or(0) == 0 && !protected(w));
                if all_dead
                    && inst.writes.iter().any(|&(_, w)| changed.contains(&w))
                    && super::wave::is_prunable_active_step(inst)
                {
                    self.active_skip.insert((b, j));
                    for &(_, r) in &inst.reads {
                        if let Some(c) = uses.get_mut(&r) {
                            *c = c.saturating_sub(1);
                            changed.insert(r);
                        }
                    }
                    continue;
                }
                if let Some(&(dst, action)) = eligible.get(&j) {
                    let live_dst = uses.get(&dst).copied().unwrap_or(0) > 0;
                    let ok_writes = !inst.writes.iter().any(|&(_, w)| protected(w))
                        && inst
                            .writes
                            .iter()
                            .all(|&(_, w)| w == dst || uses.get(&w).copied().unwrap_or(0) == 0);
                    if live_dst && ok_writes {
                        self.active_reds.insert((b, j), (dst, action));
                        let needed_src = match action {
                            super::wave::ActiveAction::Reduce(red) => red.src,
                            super::wave::ActiveAction::Copy(src) => src,
                        };
                        *uses.entry(needed_src).or_insert(0) += 1;
                        for &(_, r) in &inst.reads {
                            if let Some(c) = uses.get_mut(&r) {
                                *c = c.saturating_sub(1);
                                changed.insert(r);
                            }
                        }
                    }
                }
            }
        }
    }

    /// Lowers a lifted unwrapped active-EXEC integer/bitwise butterfly
    /// reduction to DXIL `waveActiveOp` / `waveActiveBit`, adding one
    /// `exchange_halves` only when folding across 32-lane halves in
    /// wave64-as-2×32.
    fn emit_active_red(&mut self, red: super::wave::ActiveRed) -> Result<V, Why> {
        use super::wave::Op;
        let c = self.cur;
        let x = self.i32_of(red.src)?;
        self.s.flags |= flags::WAVE_OPS;
        let i32t = self.s.t.i32;
        let r = match red.op {
            Op::Or | Op::And | Op::Xor => {
                let k = self.s.m.i8(match red.op {
                    Op::And => 0,
                    Op::Or => 1,
                    _ => 2,
                });
                self.s
                    .op(c, "waveActiveBit.i32", Attr::NoUnwind, i32t, 120, &[x, k])
            }
            _ => {
                let (code, unsigned) = match red.op {
                    Op::AddU => (0, 1),
                    Op::MinU => (2, 1),
                    Op::MaxU => (3, 1),
                    Op::MinI => (2, 0),
                    _ => (3, 0),
                };
                let (k, u) = (self.s.m.i8(code), self.s.m.i8(unsigned));
                self.s
                    .op(c, "waveActiveOp.i32", Attr::NoUnwind, i32t, 119, &[x, k, u])
            }
        };
        let r = if red.full64 && self.exchange.is_some() {
            let (lo, hi) = self.exchange_halves(c, r);
            let c = self.cur;
            match red.op {
                Op::AddU => self.s.m.bin(c, Bin::Add, lo, hi),
                Op::Or => self.s.m.bin(c, Bin::Or, lo, hi),
                Op::And => self.s.m.bin(c, Bin::And, lo, hi),
                Op::Xor => self.s.m.bin(c, Bin::Xor, lo, hi),
                _ => {
                    // IMax 37, IMin 38, UMax 39, UMin 40
                    let code = match red.op {
                        Op::MinU => 40,
                        Op::MaxU => 39,
                        Op::MinI => 38,
                        _ => 37,
                    };
                    self.s
                        .op(c, "binary.i32", Attr::ReadNone, i32t, code, &[lo, hi])
                }
            }
        } else {
            r
        };
        Ok(r)
    }

    /// An instruction inside a whole-wave section: the values that leave
    /// the section are made from what the simulation found them to be.
    fn section_inst(&mut self, b: usize, i: usize, start: usize) {
        const UNKNOWN: Why = "a whole-wave section step the simulation does not follow";
        let inst = &self.x.p.blocks[b].insts[i];
        for &(_, w) in &inst.writes {
            let val = if self.section_out.contains(&w) {
                let shape = self.sections[&b][&start].shapes.get(&w).copied();
                let own = self.own_bits.totals.contains(&w);
                match shape.ok_or(UNKNOWN).and_then(|sh| self.shape(sh, own)) {
                    Ok(x) => Val::I32(x),
                    Err(why) => Val::Missing(why),
                }
            } else {
                Val::Missing(UNKNOWN)
            };
            self.vals.insert(w, val);
        }
    }

    /// Validates preconditions for a wave reduction/prefix input and returns
    /// the masked lane value `mask ? src : ident`.
    fn prepare_wave_input(
        &mut self,
        op: super::wave::Op,
        src: Value,
        mask: Value,
        ident: u32,
        prefix: Option<bool>,
    ) -> Result<V, Why> {
        use super::wave::Op;
        // Mesh: no host wave size can be declared, so a reduction is over this host wave
        // only. A minimum or maximum is taken that way: the compiler's "next distinct
        // value" loop (the wave's minimum, then the lanes that hold it) serves every
        // lane however the lanes are divided into waves. A sum, a bit reduction or a
        // prefix would be of part of a console wave: still refused.
        if self.mask_data == MaskData::None
            && (prefix.is_some()
                || !matches!(
                    op,
                    Op::MinU | Op::MaxU | Op::MinI | Op::MaxI | Op::MinF | Op::MaxF
                ))
        {
            return Err("a wave reduction in a mesh shader");
        }
        let c = self.cur;
        let &m = self
            .x
            .st
            .masks
            .get(&mask)
            .ok_or("a wave reduction's untracked mask")?;
        let on = self.boolean(m, c)?;
        let x = self.i32_of(src)?;
        let id = self.s.m.i32(ident);
        let x = self.s.m.select(c, on, x, id);
        self.s.flags |= flags::WAVE_OPS;
        Ok(x)
    }

    /// Local (single host wave) active reduction for `op` over masked input `x`.
    fn wave_active_local(&mut self, op: super::wave::Op, x: V, float: bool) -> V {
        use super::wave::Op;
        let c = self.cur;
        let (i32t, f32t) = (self.s.t.i32, self.s.t.f32);
        let arg = if float { self.as_float(x) } else { x };
        let ty = if float { f32t } else { i32t };
        let sfx = if float { "f32" } else { "i32" };
        match op {
            Op::Or | Op::And | Op::Xor => {
                let k = self.s.m.i8(match op {
                    Op::And => 0,
                    Op::Or => 1,
                    _ => 2,
                });
                self.s
                    .op(c, "waveActiveBit.i32", Attr::NoUnwind, i32t, 120, &[arg, k])
            }
            _ => {
                let (code, unsigned) = match op {
                    Op::AddU => (0, 1),
                    Op::AddF => (0, 0),
                    Op::MinU => (2, 1),
                    Op::MaxU => (3, 1),
                    Op::MinI | Op::MinF => (2, 0),
                    _ => (3, 0),
                };
                let (k, u) = (self.s.m.i8(code), self.s.m.i8(unsigned));
                self.s.op(
                    c,
                    &format!("waveActiveOp.{sfx}"),
                    Attr::NoUnwind,
                    ty,
                    119,
                    &[arg, k, u],
                )
            }
        }
    }

    /// Local (single host wave) prefix sum plus half-wave total (as i32 bits)
    /// for combining across two 32-lane halves.
    fn wave_prefix_local(&mut self, x: V, float: bool, inclusive: bool) -> (V, V) {
        let c = self.cur;
        let (i32t, f32t) = (self.s.t.i32, self.s.t.f32);
        let arg = if float { self.as_float(x) } else { x };
        let ty = if float { f32t } else { i32t };
        let sfx = if float { "f32" } else { "i32" };
        let (k0, k1) = (self.s.m.i8(0), self.s.m.i8(1));
        let r = self.s.op(
            c,
            &format!("wavePrefixOp.{sfx}"),
            Attr::NoUnwind,
            ty,
            121,
            &[arg, k0, k1],
        );
        let local_prefix = if inclusive {
            self.s.m.bin(c, Bin::Add, r, arg)
        } else {
            r
        };
        let (k0, ku) = (self.s.m.i8(0), self.s.m.i8(u8::from(!float)));
        let total = self.s.op(
            c,
            &format!("waveActiveOp.{sfx}"),
            Attr::NoUnwind,
            ty,
            119,
            &[arg, k0, ku],
        );
        let tb = if float { self.as_int(total) } else { total };
        (local_prefix, tb)
    }

    /// Combines the two exchanged half-wave reductions (`lo`, `hi` as i32 bits)
    /// into the whole-wave reduction (in `f32` if `float`, else `i32`).
    fn combine_active_halves(&mut self, op: super::wave::Op, float: bool, lo: V, hi: V) -> V {
        use super::wave::Op;
        let c = self.cur;
        let ty = if float { self.s.t.f32 } else { self.s.t.i32 };
        let sfx = if float { "f32" } else { "i32" };
        let (lo, hi) = if float {
            (self.as_float(lo), self.as_float(hi))
        } else {
            (lo, hi)
        };
        match op {
            Op::AddU | Op::AddF => self.s.m.bin(c, Bin::Add, lo, hi),
            Op::Or => self.s.m.bin(c, Bin::Or, lo, hi),
            Op::And => self.s.m.bin(c, Bin::And, lo, hi),
            Op::Xor => self.s.m.bin(c, Bin::Xor, lo, hi),
            _ => {
                // FMax 35, FMin 36, IMax 37, IMin 38, UMax 39, UMin 40
                let code = match op {
                    Op::MaxF => 35,
                    Op::MinF => 36,
                    Op::MinU => 40,
                    Op::MaxU => 39,
                    Op::MinI => 38,
                    _ => 37,
                };
                self.s
                    .op(c, &format!("binary.{sfx}"), Attr::ReadNone, ty, code, &[lo, hi])
            }
        }
    }

    /// Adds the lower half's total (`lo` as i32 bits) to the upper half's
    /// `local_prefix`.
    fn combine_prefix_halves(&mut self, float: bool, local_prefix: V, lo: V) -> V {
        let c = self.cur;
        let lo = if float { self.as_float(lo) } else { lo };
        let cl = self.console_lane();
        let k32 = self.s.m.i32(32);
        let upper = self.s.m.cmp(c, pred::IUGE, cl, k32);
        let zero = if float { self.s.m.f32(0) } else { self.s.m.i32(0) };
        let add = self.s.m.select(c, upper, lo, zero);
        self.s.m.bin(c, Bin::Add, local_prefix, add)
    }

    /// A value a whole-wave section leaves, as DXIL wave operations over the
    /// host's active lanes: the console's result with console lanes; on
    /// another wave size, what the HLSL wave operation the console compiler
    /// expanded gives on that wave.
    ///
    /// `own`: a wave OR that only steers a loop over each lane's own bits
    /// ([`super::own_bits`]); where two host waves cannot exchange their halves' ORs it is
    /// this host wave's.
    fn shape(&mut self, shape: super::wave::Shape, own: bool) -> Result<V, Why> {
        use super::wave::{Op, Shape};
        let (op, src, mask, ident, prefix) = match shape {
            Shape::K(k) => return Ok(self.s.m.i32(k)),
            Shape::Value(v) => return self.i32_of(v),
            Shape::Active(op, src, mask, ident) => (op, src, mask, ident, None),
            Shape::ActiveF64(lo, hi, mask, high) => {
                return self.active_f64_sum(lo, hi, mask, high);
            }
            Shape::Masked(src, mask, ident) => {
                let c = self.cur;
                let &m = self
                    .x
                    .st
                    .masks
                    .get(&mask)
                    .ok_or("a wave reduction's untracked mask")?;
                let on = self.boolean(m, c)?;
                let x = self.i32_of(src)?;
                let id = self.s.m.i32(ident);
                return Ok(self.s.m.select(c, on, x, id));
            }
            Shape::Prefix(op, src, mask, ident, inclusive) => {
                (op, src, mask, ident, Some(inclusive))
            }
        };
        let x = self.prepare_wave_input(op, src, mask, ident, prefix)?;
        if op == Op::AddH {
            return match prefix {
                Some(_) => Err("a wave prefix of an operation other than a sum"),
                None => self.half_sum(x),
            };
        }
        let float = matches!(op, Op::AddF | Op::MinF | Op::MaxF);
        let c = self.cur;
        let (i32t, f32t) = (self.s.t.i32, self.s.t.f32);
        let arg = if float { self.as_float(x) } else { x };
        let ty = if float { f32t } else { i32t };
        let sfx = if float { "f32" } else { "i32" };
        let r = match (op, prefix) {
            (Op::AddU | Op::AddF, Some(inclusive)) => {
                let (k0, k1) = (self.s.m.i8(0), self.s.m.i8(1));
                let r = self.s.op(
                    c,
                    &format!("wavePrefixOp.{sfx}"),
                    Attr::NoUnwind,
                    ty,
                    121,
                    &[arg, k0, k1],
                );
                if inclusive {
                    self.s.m.bin(c, Bin::Add, r, arg)
                } else {
                    r
                }
            }
            (_, Some(_)) => return Err("a wave prefix of an operation other than a sum"),
            (_, None) => self.wave_active_local(op, x, float),
        };
        // two host waves of 32 hold the console's 64 lanes: their results combine
        let r = if self.local || self.exchange.as_ref().is_some_and(|e| e.1) {
            // this host wave's own result (and prefix): each wave on its own, or a group of
            // 32 threads or fewer, which one host wave holds whole (combining with the 0 a
            // missing half "gives" broke AND, MIN and signed MAX)
            r
        } else if own && prefix.is_none() && op == Op::Or && !self.all_lanes(self.cur_ir) {
            // each thread walks the bits of this value and works only at its own, which the
            // host wave's OR holds: the same run as with the console wave's OR
            r
        } else if self.exchange.is_some() {
            if !self.all_lanes(self.cur_ir) {
                need(self.cur_ir);
                return Err("a wave reduction where not every lane runs");
            }
            match prefix {
                Some(_) => {
                    // the upper half adds the lower half's total to its prefix
                    let (k0, ku) = (self.s.m.i8(0), self.s.m.i8(u8::from(!float)));
                    let total = self.s.op(c, &format!("waveActiveOp.{sfx}"), Attr::NoUnwind, ty, 119, &[arg, k0, ku]);
                    let tb = if float { self.as_int(total) } else { total };
                    let (lo, _) = self.exchange_halves(self.cur, tb);
                    self.combine_prefix_halves(float, r, lo)
                }
                None => {
                    let rb = if float { self.as_int(r) } else { r };
                    let (lo, hi) = self.exchange_halves(self.cur, rb);
                    self.combine_active_halves(op, float, lo, hi)
                }
            }
        } else {
            r
        };
        Ok(if float { self.as_int(r) } else { r })
    }

    /// Local (single host wave) 64-bit float `WaveActiveSum` returning `(r_lo, r_hi)`.
    fn active_f64_sum_local(
        &mut self,
        lo: Value,
        hi: Value,
        mask: Value,
    ) -> Result<(V, V), Why> {
        if self.mask_data == MaskData::None {
            return Err("a wave reduction in a mesh shader");
        }
        let c = self.cur;
        let &m = self
            .x
            .st
            .masks
            .get(&mask)
            .ok_or("a wave reduction's untracked mask")?;
        let on = self.boolean(m, c)?;
        let lo = self.i32_of(lo)?;
        let hi = self.i32_of(hi)?;
        let z = self.s.m.i32(0);
        let lo = self.s.m.select(c, on, lo, z);
        let hi = self.s.m.select(c, on, hi, z);
        self.s.flags |= flags::WAVE_OPS | flags::DOUBLES;
        let f64t = self.s.m.double();
        let i32t = self.s.t.i32;
        let split_ty = self
            .s
            .m
            .named_struct("dx.types.splitdouble", vec![i32t, i32t]);
        let arg = self
            .s
            .op(c, "makeDouble.f64", Attr::ReadNone, f64t, 101, &[lo, hi]);
        let (k0, k0b) = (self.s.m.i8(0), self.s.m.i8(0));
        let sum = self
            .s
            .op(c, "waveActiveOp.f64", Attr::NoUnwind, f64t, 119, &[arg, k0, k0b]);
        let split = self
            .s
            .op(c, "splitDouble.f64", Attr::ReadNone, split_ty, 102, &[sum]);
        let r_lo = self.s.m.extract(c, split, 0);
        let r_hi = self.s.m.extract(c, split, 1);
        Ok((r_lo, r_hi))
    }

    /// Combines two exchanged 64-bit float half-sums `(lo0, hi0)` and `(lo1, hi1)`.
    fn active_f64_sum_combine(&mut self, lo0: V, lo1: V, hi0: V, hi1: V) -> (V, V) {
        let c = self.cur;
        let f64t = self.s.m.double();
        let i32t = self.s.t.i32;
        let split_ty = self
            .s
            .m
            .named_struct("dx.types.splitdouble", vec![i32t, i32t]);
        let d0 = self
            .s
            .op(c, "makeDouble.f64", Attr::ReadNone, f64t, 101, &[lo0, hi0]);
        let d1 = self
            .s
            .op(c, "makeDouble.f64", Attr::ReadNone, f64t, 101, &[lo1, hi1]);
        let total = self.s.m.bin(c, Bin::Add, d0, d1);
        let split = self
            .s
            .op(c, "splitDouble.f64", Attr::ReadNone, split_ty, 102, &[total]);
        let r_lo = self.s.m.extract(c, split, 0);
        let r_hi = self.s.m.extract(c, split, 1);
        (r_lo, r_hi)
    }

    /// `WaveActiveSum` of 64-bit floats (`f64(lo, hi)` in active lanes, `+0.0` elsewhere),
    /// returning the low (`!high`) or high (`high`) 32-bit word.
    fn active_f64_sum(
        &mut self,
        lo: Value,
        hi: Value,
        mask: Value,
        high: bool,
    ) -> Result<V, Why> {
        let (mut r_lo, mut r_hi) = self.active_f64_sum_local(lo, hi, mask)?;
        if self.exchange.is_some() {
            if !self.all_lanes(self.cur_ir) {
                need(self.cur_ir);
                return Err("a wave reduction where not every lane runs");
            }
            let ((lo0, lo1), (hi0, hi1)) = if self.can_batch_block(self.cur_ir) {
                let exchanged = self.exchange_halves_batch(self.cur, &[r_lo, r_hi]);
                (exchanged[0], exchanged[1])
            } else {
                (
                    self.exchange_halves(self.cur, r_lo),
                    self.exchange_halves(self.cur, r_hi),
                )
            };
            (r_lo, r_hi) = self.active_f64_sum_combine(lo0, lo1, hi0, hi1);
        }
        Ok(if high { r_hi } else { r_lo })
    }

    /// The sum of two 16-bit floats (the low halves of `a` and `b`) as the console's
    /// `v_add_f16` gives it: added in f32 and rounded to 16 bits as MODE says there
    /// ([`Self::f16_narrow`]).
    fn add_halves(&mut self, a: V, b: V) -> V {
        let c = self.cur;
        let f32t = self.s.t.f32;
        let low = self.s.m.i32(0xFFFF);
        let wide = |l: &mut Self, x: V| {
            let h = l.s.m.bin(c, Bin::And, x, low);
            l.s.op(c, "legacyF16ToF32", Attr::ReadNone, f32t, 131, &[h])
        };
        let (fa, fb) = (wide(self, a), wide(self, b));
        let f = self.s.m.bin(c, Bin::Add, fa, fb);
        self.f16_narrow(f, false)
    }

    /// `WaveActiveSum` of 16-bit floats (`x`: each lane's term in its low half, +0 in the
    /// lanes outside the mask), bit for bit as the console adds it: every addition rounds to
    /// 16 bits, so the order counts, and the compiler's is the balanced tree over the lanes
    /// in their order (lanes 2k and 2k+1, then pairs, ... then the wave's two halves;
    /// [`super::wave::buddies`]). Each lane adds its partner's partial sum, read from the
    /// lane whose number differs in one bit, step by step; two host waves of 32 then exchange
    /// their halves' sums for the last addition. The high half of the result is lane 0's,
    /// which no `v_add_f16` writes. A host wave of 64 lanes adds those of the lanes that run,
    /// the others as their identity ([`Self::half_sum_active`]); two host waves of 32 must
    /// meet, so a thread group that does not fill its waves, a half-wave on its own, is
    /// refused (half a sum is no sum).
    /// Local 32-lane half-wave butterfly for [`Self::half_sum`] when `exchange`
    /// splits a console wave64 across two 32-lane host waves.
    fn half_sum_local(&mut self, x: V) -> Result<V, Why> {
        let threads = self.s.threads.ok_or("a wave sum of 16-bit floats outside compute")?;
        if threads.iter().product::<u32>() % 64 != 0 {
            return Err("a wave sum of 16-bit floats in a wave that is not full");
        }
        if self.local {
            return Err("a wave sum of 16-bit floats in a half-wave");
        }
        if !matches!(self.exchange, Some((_, false, _))) {
            return Err("a wave sum of 16-bit floats on these waves");
        }
        if !self.all_lanes(self.cur_ir) {
            need(self.cur_ir);
            return Err("a wave sum of 16-bit floats where not every lane runs");
        }
        let c = self.cur;
        let i32t = self.s.t.i32;
        let lane = self.s.op(c, "waveGetLaneIndex", Attr::ReadOnly, i32t, 111, &[]);
        let mut sum = x;
        for step in 0..5 {
            let bit = self.s.m.i32(1 << step);
            let partner = self.s.m.bin(c, Bin::Xor, lane, bit);
            let theirs = self.read_lane(sum, partner);
            sum = self.add_halves(sum, theirs);
        }
        let (high, low, zero) = (self.s.m.i32(0xFFFF_0000), self.s.m.i32(0xFFFF), self.s.m.i32(0));
        let first = self.read_lane(x, zero);
        let first = self.s.m.bin(c, Bin::And, first, high);
        let sum = self.s.m.bin(c, Bin::And, sum, low);
        Ok(self.s.m.bin(c, Bin::Or, first, sum))
    }

    /// Combines the two exchanged 16-bit float half-sums (`lo`, `hi`) while
    /// keeping lane 0's high 16 bits from `lo`.
    fn half_sum_combine(&mut self, lo: V, hi: V) -> V {
        let c = self.cur;
        let (high, low) = (self.s.m.i32(0xFFFF_0000), self.s.m.i32(0xFFFF));
        let total = self.add_halves(lo, hi);
        let total = self.s.m.bin(c, Bin::And, total, low);
        let first = self.s.m.bin(c, Bin::And, lo, high);
        self.s.m.bin(c, Bin::Or, first, total)
    }

    fn half_sum(&mut self, x: V) -> Result<V, Why> {
        let threads = self.s.threads.ok_or("a wave sum of 16-bit floats outside compute")?;
        if threads.iter().product::<u32>() % 64 != 0 {
            return Err("a wave sum of 16-bit floats in a wave that is not full");
        }
        if self.local {
            return Err("a wave sum of 16-bit floats in a half-wave");
        }
        // two host waves of 32 that exchange, or one host wave of 64 lanes
        let halves = match (&self.exchange, self.s.wave_size) {
            (Some((_, false, _)), _) => true,
            (None, Some(64)) if self.x.p.wave64 => false,
            _ => return Err("a wave sum of 16-bit floats on these waves"),
        };
        if halves {
            let mine = self.half_sum_local(x)?;
            let (lo, hi) = self.exchange_halves(self.cur, mine);
            return Ok(self.half_sum_combine(lo, hi));
        }
        let every = all_lane_blocks(self.x.st).is_some_and(|all| all.get(self.cur_ir).copied().unwrap_or(false));
        if !every {
            return Ok(self.half_sum_active(x));
        }
        let c = self.cur;
        let i32t = self.s.t.i32;
        let lane = self.s.op(c, "waveGetLaneIndex", Attr::ReadOnly, i32t, 111, &[]);
        let mut sum = x;
        for step in 0..6 {
            let bit = self.s.m.i32(1 << step);
            let partner = self.s.m.bin(c, Bin::Xor, lane, bit);
            let theirs = self.read_lane(sum, partner);
            sum = self.add_halves(sum, theirs);
        }
        let (high, low, zero) = (self.s.m.i32(0xFFFF_0000), self.s.m.i32(0xFFFF), self.s.m.i32(0));
        let first = self.read_lane(x, zero);
        let first = self.s.m.bin(c, Bin::And, first, high);
        let sum = self.s.m.bin(c, Bin::And, sum, low);
        Ok(self.s.m.bin(c, Bin::Or, first, sum))
    }

    /// [`Self::half_sum`] where not every lane reaches the section, on one host wave of 64
    /// lanes: the lanes that reach it are the ones the console has in EXEC (the section sets
    /// EXEC to every lane before its tree), and a lane that is not there contributes its
    /// identity, +0. The tree is the same, over the same lane numbers. On the console every
    /// lane adds at every step, so after step k each lane holds the sum of its aligned block
    /// of 2^(k+1) lanes, also a lane that was not in EXEC; such a lane does not run here. So
    /// at step k the partner block's sum is read from any lane of that block that runs (all
    /// of them hold it), and is +0 when none runs (a sum of identities), never from the one
    /// partner lane alone: that lane may be out while others of its block are in.
    fn half_sum_active(&mut self, x: V) -> V {
        let c = self.cur;
        let i32t = self.s.t.i32;
        let four = self.s.m.named_struct("dx.types.fouri32", vec![i32t; 4]);
        let yes = self.s.m.bool(true);
        let ballot = self.s.op(c, "waveActiveBallot", Attr::NoUnwind, four, 116, &[yes]);
        self.s.flags |= flags::WAVE_OPS;
        let (lo, hi) = (self.s.m.extract(c, ballot, 0), self.s.m.extract(c, ballot, 1));
        let lane = self.s.op(c, "waveGetLaneIndex", Attr::ReadOnly, i32t, 111, &[]);
        let (one, k31, k32, z) = (self.s.m.i32(1), self.s.m.i32(31), self.s.m.i32(32), self.s.m.i32(0));
        let mut sum = x;
        for step in 0..6 {
            let c = self.cur;
            let size = 1u32 << step;
            // the partner block: lanes base..base+size, all in one dword of the ballot
            let bit = self.s.m.i32(size);
            let align = self.s.m.i32(!(size - 1));
            let partner = self.s.m.bin(c, Bin::Xor, lane, bit);
            let base = self.s.m.bin(c, Bin::And, partner, align);
            let upper = self.s.m.cmp(c, pred::IUGE, base, k32);
            let word = self.s.m.select(c, upper, hi, lo);
            let place = self.s.m.bin(c, Bin::And, base, k31);
            let block = self.s.m.bin(c, Bin::LShr, word, place);
            let block = if size == 32 {
                block
            } else {
                let width = self.s.m.i32((1 << size) - 1);
                self.s.m.bin(c, Bin::And, block, width)
            };
            let there = self.s.m.cmp(c, pred::NE, block, z);
            // FirstbitLo (dx.op 32): the block's first lane that runs; none: read this lane
            // (one that is here), the read is not used
            let first = self.s.op(c, "unaryBits.i32", Attr::ReadNone, i32t, 32, &[block]);
            let at = self.s.m.bin(c, Bin::Add, base, first);
            let at = self.s.m.select(c, there, at, lane);
            let theirs = self.read_lane(sum, at);
            let theirs = self.s.m.select(c, there, theirs, z);
            sum = self.add_halves(sum, theirs);
        }
        let (high, low) = (self.s.m.i32(0xFFFF_0000), self.s.m.i32(0xFFFF));
        let c = self.cur;
        // (lane 0 out: read this lane, the read is not used)
        let lane0 = self.s.m.bin(c, Bin::And, lo, one);
        let lane0 = self.s.m.cmp(c, pred::NE, lane0, z);
        let at = self.s.m.select(c, lane0, z, lane);
        let first = self.read_lane(x, at);
        // Lane 0 gives the result's high half; a lane 0 that does not run has the identity
        // there, not whatever its register holds.
        let first = self.s.m.select(c, lane0, first, z);
        let first = self.s.m.bin(c, Bin::And, first, high);
        let sum = self.s.m.bin(c, Bin::And, sum, low);
        self.s.m.bin(c, Bin::Or, first, sum)
    }

    fn run(mut self) -> Result<Lowered, Stop> {
        // Even a single exchange word per half can exceed the remaining
        // space. Refuse that layout before emitting an oversized LDS array.
        if self.x.native.stage == HwStage::Cs && self.s.lds_dwords > COMPUTE_GROUP_DWORDS {
            return Err(unsupported(0, "compute group shared memory exceeds 32 KiB"));
        }
        if let Some(what) = self.packed_refused {
            return Err(Stop::Fail(ShaderError::Unsupported { offset: 0, what }));
        }
        let p = self.x.p;
        self.halves_only = self.places_read_as_halves();
        let order = crate::ir::reverse_postorder(&p.blocks);
        for (n, &b) in order.iter().enumerate() {
            self.rpo[b] = n;
        }
        for (n, &b) in order.iter().enumerate() {
            self.block[b] = Some(if n == 0 {
                self.s.entry
            } else {
                self.s.m.new_block()
            });
        }
        // Loop headers count iterations (`LOOP_LIMIT`), but those of loops
        // that count to a literal (`super::counted`): they end by what
        // the code states.
        let mut counted = None;
        for &b in &order {
            let back = |q: usize| self.block[q].is_some() && self.rpo[b] <= self.rpo[q];
            let header = p.blocks[b].preds.iter().any(|&q| back(q))
                && counted.get_or_insert_with(|| super::counted::Counted::new(p)).passes(b, back).is_none();
            if header {
                let blk = self.block[b].expect("reachable");
                let phi = self.s.m.phi(blk, self.s.t.i32);
                self.counters.insert(b, (phi, Vec::new()));
            }
        }
        if !self.left.is_empty() {
            // the innermost region around each block is that of the branch lowered last
            // (every region lies behind its branch, `ir::unfit`)
            for (k, site) in self.left.iter().enumerate() {
                for b in (0..p.blocks.len()).filter(|&b| site.region[b]) {
                    let later = |o: usize| self.rpo[self.left[o].block] < self.rpo[site.block];
                    if self.rpo[site.block] != usize::MAX && self.inner[b].is_none_or(later) {
                        self.inner[b] = Some(k);
                    }
                }
            }
            self.ways = crate::ir::ways(p);
        }
        self.cur = self.s.entry;
        self.find_active_reds();
        self.inputs()?;
        if self.s.pixel && QUAD_MASK.get() {
            let position = self.s.inputs.iter().position(|e| e.kind == 3).expect("declared in `Lower::new`");
            let mask = self.host_word(RootType::Other(super::shader::USER_QUAD_MASK), 0, 0);
            let entry = self.s.entry;
            self.s.kill_by_quad_mask(entry, position, mask);
        }
        if let Some(mesh) = self.s.mesh {
            self.mesh_prologue(mesh).map_err(|w| unsupported(0, w))?;
            self.block[order[0]] = Some(self.cur);
        }
        for &b in &order {
            self.cur = self.block[b].expect("reachable");
            self.cur_ir = b;
            let preds: Vec<usize> = p.blocks[b]
                .preds
                .iter()
                .copied()
                .filter(|&q| self.block[q].is_some())
                .collect();
            self.exported[b] = !preds.is_empty() && preds.iter().all(|&q| self.exported_out(q));
            for (i, phi) in p.blocks[b].phis.iter().enumerate() {
                let val = match phi.reg {
                    Reg::S(c) if c == EXEC || c == EXEC + 1 => Val::Missing("a lane mask"),
                    _ if self.bad.contains_key(&phi.value) => Val::Missing(self.bad[&phi.value]),
                    Reg::Scc => {
                        let v = self.s.m.phi(self.cur, self.s.t.i1);
                        self.data_phis.push((v, b, i));
                        Val::Bit(v)
                    }
                    _ => {
                        let v = self.s.m.phi(self.cur, self.s.t.i32);
                        self.data_phis.push((v, b, i));
                        Val::I32(v)
                    }
                };
                if self.made_of.makes.contains(&phi.value) {
                    // a join of values made of scalars: the join of their numbers
                    let m = self.s.m.phi(self.cur, self.s.t.i32);
                    self.made_phis.push((m, b, i));
                    self.made.insert(phi.value, m);
                }
                self.vals.insert(phi.value, val);
                // a join of values made of scalars: what the scalars made, joined alike
                if self.scalars.needed.contains(&phi.value) && !self.bad.contains_key(&phi.value) {
                    let v = self.s.m.phi(self.cur, self.s.t.i32);
                    self.free_phis.push((v, b, i));
                    self.free.insert(phi.value, v);
                }
            }
            if self.lds_meet.as_ref().is_some_and(|(_, meet)| meet[b].start) {
                let left = self.lds_left.start.get(b).copied().unwrap_or(false);
                self.lds_counts[usize::from(left)] += 1;
                if !left {
                    self.lds_meeting();
                }
            }
            let mut i = 0;
            self.mode16 = self.round16[b];
            while i < p.blocks[b].insts.len() {
                if self.active_skip.contains(&(b, i)) {
                    for &(_, w) in &p.blocks[b].insts[i].writes {
                        self.vals.insert(w, Val::Missing("a dead butterfly reduction step"));
                    }
                    i += 1;
                    continue;
                }
                if let Some(&(dst, action)) = self.active_reds.get(&(b, i)) {
                    self.close_span();
                    self.cur_inst = i;
                    self.cur_site = (b, i);
                    let res = match action {
                        super::wave::ActiveAction::Reduce(red) => self.emit_active_red(red),
                        super::wave::ActiveAction::Copy(src) => self.i32_of(src),
                    };
                    let val = match res {
                        Ok(x) => Val::I32(x),
                        Err(why) => Val::Missing(why),
                    };
                    for &(_, w) in &p.blocks[b].insts[i].writes {
                        if w == dst {
                            self.vals.insert(w, val);
                        } else {
                            self.vals.insert(
                                w,
                                Val::Missing("an unused secondary result of a lifted wave reduction"),
                            );
                        }
                    }
                    i += 1;
                    continue;
                }
                self.inst(b, i)?;
                self.mode16 = round16_after(&p.blocks[b].insts[i], self.mode16);
                if let Some(end) = self.sections.get(&b).and_then(|s| s.get(&i)).map(|s| s.end) {
                    self.close_span();
                    self.lower_section(b, i, end);
                    i = end;
                    continue;
                }
                i += 1;
            }
            self.close_span();
            self.mask_ok = self.mask_data == MaskData::Console;
            if self.lds_meet.as_ref().is_some_and(|(_, meet)| meet[b].exit) {
                let left = self.lds_left.exit.get(b).copied().unwrap_or(false);
                self.lds_counts[usize::from(left)] += 1;
                if !left {
                    self.lds_meeting();
                }
            }
            self.tail[b] = Some(self.cur);
            self.exit(b)?;
        }
        self.fill_phis()?;
        self.settle_left()?;
        // A join made after the joins were filled would go out with no edge, which the host's
        // converter faults on: the program is refused instead.
        if !(self.pending_masks.is_empty()
            && self.made_phis.is_empty()
            && self.data_phis.is_empty()
            && self.free_phis.is_empty())
        {
            return Err(unsupported(0, "a join made after the joins were filled"));
        }
        if LANE_PAIRS.get() {
            self.s.pair_lanes(MEETING_MODE).map_err(|w| unsupported(0, w))?;
        }
        let user_data = self.user_reads.values().copied().collect();
        self.s.samplers = self.samplers.len() as u32;
        let root_cbvs = self.s.root_cbvs.iter().map(|r| r.0).collect();
        let table_cbvs = self.s.table_cbvs.iter().map(|c| c.0).collect();
        let root_srvs = self.s.root_srvs.iter().map(|r| r.0).collect();
        let root_uavs = self.s.root_uavs.iter().map(|r| r.0).collect();
        let cmp_samplers = self.s.cmp_samplers;
        let wave_size = self.s.wave_size;
        #[cfg(all(test, windows))]
        let typed_buffer_accesses = self.s.m.typed_buffer_accesses()
            .map(|(name, props, mask)| (name.to_owned(), props, mask))
            .collect();
        #[cfg(test)]
        super::bitcode::sim::note_form(super::bitcode::sim::Form {
            wave: wave_size,
            exchange: self.exchange.is_some(),
            local: self.local,
        });
        let dxil = {
            let _zone = larp_tracy::zone!("shader: write DXIL");
            self.s.finish()
        };
        #[cfg(test)]
        let shift_audit = super::bitcode::take_post_opt_shift_audit();
        Ok(Lowered {
            #[cfg(all(test, windows))]
            typed_buffer_accesses,
            #[cfg(test)]
            shift_audit,
            wave_size,
            cmp_samplers,
            root_cbvs,
            root_srvs,
            root_uavs,
            half_views: std::mem::take(&mut self.half_views).into_iter().collect(),
            half_accesses: self.half_accesses,
            lds_meetings: self.lds_counts,
            constant_reads: self.constant_reads.iter().map(|(&(slot, dword), &(end, computed))| (slot, dword, end, computed)).collect(),
            table_cbvs,
            slot_views: std::mem::take(&mut self.slot_entries).into_iter().collect(),
            dxil,
            user_data,
            samplers: self.samplers,
        })
    }

    fn exported_out(&self, b: usize) -> bool {
        self.exported[b] || self.has_done_export(b)
    }

    fn has_done_export(&self, b: usize) -> bool {
        (0..self.x.p.blocks[b].insts.len())
            .any(|i| self.exports.get(&(b, i)).is_some_and(|e| e.done))
    }

    /// Values of the program's input registers.
    fn inputs(&mut self) -> Result<(), Stop> {
        let io_inputs: HashMap<Value, Input> = self.x.io.inputs.iter().copied().collect();
        for &(reg, v) in &self.x.p.inputs {
            let val = match reg {
                Reg::S(_) if self.params.contains_key(&v) => continue, // loaded on first use
                // Most programs only interpolate with them: loaded on first
                // use as a value (`get`).
                Reg::V(_) if matches!(io_inputs.get(&v), Some(Input::Barycentric { .. })) => {
                    continue;
                }
                Reg::S(n) => match io_inputs.get(&v) {
                    Some(&input) => self.input(input),
                    // Above the SGPRs the hardware initializes, a register
                    // holds what the last wave left, so no program depends
                    // on it: a read the paths only seem to allow (a branch
                    // past the write, taken only with one past the read)
                    // reads zero, as VGPRs do.
                    None if n <= 105 && self.x.io.initialized_sgprs.is_some_and(|k| n >= k) => {
                        Val::I32(self.s.m.i32(0))
                    }
                    // A scalar parked in a VGPR lane (`ir::unspill`), read where the
                    // paths only seem to allow it before any save: the lane of a VGPR
                    // nobody wrote, and VGPRs nobody set read as zero.
                    None if n >= crate::ir::PARKED => Val::I32(self.s.m.i32(0)),
                    None => Val::Missing("a hardware SGPR input"),
                },
                Reg::Scc => Val::Missing("SCC on entry"),
                Reg::V(_) => match io_inputs.get(&v) {
                    Some(&input) => self.input(input),
                    // Registers no one set read as zero (the validator
                    // refuses reads of undef).
                    None => Val::I32(self.s.m.i32(0)),
                },
            };
            self.vals.insert(v, val);
        }
        Ok(())
    }

    fn input(&mut self, input: Input) -> Val {
        let (kind, col) = match input {
            Input::VertexId => (1, 0),
            Input::InstanceId => (2, 0),
            Input::Position(c) => (3, c),
            Input::Attribute { row, channel } => {
                return match self.find_input(row, channel) {
                    Some((id, col)) => self.load_input(id, col),
                    None => Val::Missing("a vertex input the signature lacks"),
                };
            }
            Input::Barycentric { kind, index } => return self.barycentric(kind, index),
            Input::PrimitiveId => return Val::Missing("the primitive id"),
            // The console code tests it against 0 (`v_cmp_ne_u32`), as the
            // host's value can be.
            Input::FrontFace => (13, 0),
            Input::ThreadIdInGroup(1) if WAVE_PARTS.get() > 1 => {
                let Val::I32(y) = self.thread_id(1) else { unreachable!() };
                let parts = WAVE_PARTS.get();
                let part = self.host_word(RootType::Other(super::shader::USER_WAVE_PART), 0, parts);
                let rows = self.s.threads.expect("compute")[1];
                let rows = self.s.m.i32(rows);
                let first = self.s.m.bin(self.s.entry, Bin::Mul, part, rows);
                return Val::I32(self.s.m.bin(self.s.entry, Bin::Add, y, first));
            }
            Input::ThreadIdInGroup(c) => return self.thread_id(c),
            Input::GroupId(c) => {
                let id = self.compute_id("groupId.i32", 94, c);
                if !self.one_dimensional() {
                    return id;
                }
                let Val::I32(id) = id else { unreachable!() };
                let base = self.host_word(RootType::Other(super::shader::USER_GROUP_BASE), 0, 0);
                return Val::I32(self.s.m.bin(self.s.entry, Bin::Add, id, base));
            }
            Input::GroupInfo => return Val::Missing("the thread-group info SGPR"),
            Input::MeshGroup => {
                let Val::I32(g) = self.compute_id("groupId.i32", 94, 0) else {
                    unreachable!()
                };
                let n = self.s.m.i32(self.x.mesh_stride);
                return Val::I32(self.s.m.bin(self.s.entry, Bin::Mul, g, n));
            }
            Input::MergedWaveInfo => {
                // shortcut: only the wave index (bits 24-27) is set; the
                // console's other bits (lane counts) are read by no program.
                let f = self.mesh_thread();
                let shift = self.s.m.i32(self.wave().trailing_zeros());
                let w = self.s.m.bin(self.s.entry, Bin::LShr, f, shift);
                let k24 = self.s.m.i32(24);
                return Val::I32(self.s.m.bin(self.s.entry, Bin::Shl, w, k24));
            }
            _ => return Val::Missing("a pixel system input"),
        };
        let free = self
            .s
            .inputs
            .iter()
            .filter_map(|e| e.row)
            .map(|r| r + 1)
            .max()
            .unwrap_or(0);
        let id = match self.s.inputs.iter().position(|e| e.kind == kind) {
            Some(id) => {
                if kind != 3 {
                    self.s.inputs[id].row.get_or_insert(free);
                }
                id
            }
            None if kind >= 3 => return Val::Missing("a pixel system input the signature lacks"),
            None => {
                // The console signature leaves out vertex and instance ids; PC
                // gives them a row after the others.
                let row = self
                    .s
                    .inputs
                    .iter()
                    .filter_map(|e| e.row)
                    .map(|r| r + 1)
                    .max()
                    .unwrap_or(0);
                self.s.inputs.push(SigElement {
                    name: ["", "SV_VertexID", "SV_InstanceID"][kind as usize].into(),
                    index: 0,
                    kind,
                    comp: 5,
                    interp: 0,
                    row: Some(row),
                    col: 0,
                    cols: 1,
                    usage: 0,
                    half: false,
                });
                self.s.inputs.len() - 1
            }
        };
        self.load_input(id, col)
    }

    /// A component of a compute thread or group id, read in the entry block.
    /// Whether the program is a compute program that reads its group's
    /// number in x alone, with room for a dword of the host's among its user data
    /// (the host's root signature holds 64 dwords, views included).
    fn one_dimensional(&self) -> bool {
        const MOST: u32 = 20;
        let reads = |c| self.x.io.inputs.iter().any(|i| i.1 == Input::GroupId(c));
        let words = self.x.native.layout.iter().map(|e| u32::from(e.user_data) + e.sgprs).max().unwrap_or(0);
        matches!(self.x.native.io, StageIo::Cs(_)) && reads(0) && !reads(1) && !reads(2) && words <= MOST && !crate::spill::is_spilled(self.x.native)
    }

    fn compute_id(&mut self, name: &str, opcode: u32, c: u8) -> Val {
        let (entry, c) = (self.s.entry, self.s.m.i32(u32::from(c)));
        Val::I32(
            self.s
                .op(entry, name, Attr::ReadNone, self.s.t.i32, opcode, &[c]),
        )
    }

    fn find_input(&self, row: u8, channel: u8) -> Option<(usize, u8)> {
        self.s.inputs.iter().enumerate().find_map(|(id, e)| {
            let r = e.row?;
            // `then`, not `then_some`: the channel is only past `col` when
            // the condition holds.
            (r == u32::from(row) && channel >= e.col && channel < e.col + e.cols)
                .then(|| (id, channel - e.col))
        })
    }

    fn load_input(&mut self, id: usize, col: u8) -> Val {
        if self.s.inputs[id].half {
            // shortcut: 16-bit vertex inputs (the fetch routine's) are not
            // unpacked; pixel inputs are (`interp`).
            return Val::Missing("a 16-bit input");
        }
        self.load_any_input(id, col)
    }

    /// An input element's channel as declared (16-bit ones as 32-bit floats).
    fn load_any_input(&mut self, id: usize, col: u8) -> Val {
        let e = &mut self.s.inputs[id];
        e.usage |= 1 << col;
        let (int, bit) = (e.comp != 9, e.comp == 1);
        let ty = if bit {
            self.s.t.i1
        } else if int {
            self.s.t.i32
        } else {
            self.s.t.f32
        };
        let suffix = if bit {
            ".i1"
        } else if int {
            ".i32"
        } else {
            ".f32"
        };
        let entry = self.s.entry;
        let args = [
            self.s.m.i32(id as u32),
            self.s.m.i32(0),
            self.s.m.i8(col),
            self.s.m.undef(self.s.t.i32),
        ];
        let v = self.s.op(
            entry,
            &format!("loadInput{suffix}"),
            Attr::ReadNone,
            ty,
            4,
            &args,
        );
        if bit {
            let z = self.s.m.cast(entry, Cast::ZExt, v, self.s.t.i32);
            Val::I32(z)
        } else if int {
            Val::I32(v)
        } else {
            Val::I32(self.s.m.cast(entry, Cast::Bitcast, v, self.s.t.i32))
        }
    }

    /// The DXIL form of an IR value.
    fn get(&mut self, v: Value) -> Result<Val, Why> {
        if self.phi_at.contains_key(&v) {
            self.read_phis.insert(v);
        }
        // an operand of an instruction that makes a value of scalars: what the scalars made
        // of it, which is the register's value in every lane that runs the instruction
        if self.free_on
            && let Some(&f) = self.free.get(&v)
        {
            return Ok(Val::I32(f));
        }
        let is_mask = self.x.st.masks.contains_key(&v) || self.x.st.highs.contains_key(&v);
        match self.vals.get(&v) {
            Some(&Val::Missing(_)) | None if self.mask_ok && is_mask => {
                return self.mask_dword(v).map(Val::I32);
            }
            Some(&Val::Missing(w)) => return Err(w),
            Some(&val) => return Ok(val),
            None => {}
        }
        if let Some(&(param, dword)) = self.params.get(&v) {
            let val = self.user(param, dword);
            self.vals.insert(v, val);
            return Ok(val);
        }
        if let Some(loaded) = self.lazy_barycentric(v) {
            loaded?;
            return Ok(self.vals[&v]);
        }
        Err("a value defined after its use")
    }

    /// Loads `v` if it is a barycentric input VGPR not loaded yet (see
    /// `inputs`): `None` if it is not one.
    fn lazy_barycentric(&mut self, v: Value) -> Option<Result<(), Why>> {
        let (kind, index) = self.x.io.inputs.iter().find_map(|&(w, i)| match i {
            Input::Barycentric { kind, index } if w == v => Some((kind, index)),
            _ => None,
        })?;
        let val = self.barycentric(kind, index);
        self.vals.insert(v, val);
        Some(match val {
            Val::Missing(w) => Err(w),
            _ => Ok(()),
        })
    }

    /// Barycentric `index` (0 i, 1 j) of `kind` as a value: a channel of
    /// `SV_Barycentrics` declared with the same interpolation mode.
    ///
    /// GFX10 interpolates P0 + i (P1 - P0) + j (P2 - P0), so i and j are
    /// the weights of vertices 1 and 2. The host's weights (x, y, z) are
    /// those of vertices 0, 1 and 2, vertex 0 being the provoking vertex,
    /// which is the console's P0 (`v_interp_mov` P0 is lowered to a flat
    /// input): i is y and j is z.
    /// shortcut: triangles only; on lines and points the console's i and j
    /// are not checked against the host's weights.
    fn barycentric(&mut self, kind: Barycentric, index: u8) -> Val {
        let Some(mode) = interp_mode(kind) else {
            return Val::Missing("pull-model barycentrics");
        };
        if index > 1 {
            return Val::Missing("pull-model barycentrics");
        }
        // One element per interpolation mode (the console's own, if its
        // signature declares one): DXIL allows two.
        let bary = |e: &SigElement| e.kind == 28;
        let id = match self
            .s
            .inputs
            .iter()
            .position(|e| bary(e) && (e.interp == mode || e.usage == 0))
        {
            Some(id) => id,
            None => {
                let index = self.s.inputs.iter().filter(|e| bary(e)).count() as u32;
                if index >= 2 {
                    return Val::Missing("barycentrics of a third interpolation mode");
                }
                // A system value the validator wants unpacked (packing
                // location -1), like other non-packed system values.
                self.s.inputs.push(SigElement {
                    name: "SV_Barycentrics".into(),
                    index,
                    kind: 28,
                    comp: 9,
                    interp: mode,
                    row: None,
                    col: 0,
                    cols: 3,
                    usage: 0,
                    half: false,
                });
                self.s.inputs.len() - 1
            }
        };
        let e = &mut self.s.inputs[id];
        if e.col != 0 || e.cols < 3 {
            return Val::Missing("a console barycentrics element without i and j");
        }
        e.row = None;
        e.interp = mode;
        self.s.flags |= flags::BARYCENTRICS;
        self.load_any_input(id, index + 1)
    }

    fn i32_of(&mut self, v: Value) -> Result<V, Why> {
        match self.get(v)? {
            Val::I32(x) => Ok(x),
            Val::Bit(x) => Ok(self.s.m.cast(self.cur, Cast::ZExt, x, self.s.t.i32)),
            Val::Missing(w) => Err(w),
        }
    }

    /// A user-data dword: a root parameter's value.
    fn user(&mut self, param: usize, dword: u32) -> Val {
        let rp = self.x.native.layout[param];
        match rp.root {
            RootType::ResourceHeap | RootType::SamplerHeap => return Val::I32(self.s.m.i32(0)),
            RootType::Constants | RootType::Table => {}
            _ => return Val::Missing("a root descriptor"),
        }
        let index = u32::from(rp.user_data) + dword - self.user_first();
        self.user_reads.insert(
            index,
            UserData {
                index,
                slot: rp.slot,
                root: rp.root,
                dword,
            },
        );
        Val::I32(self.user_at(index))
    }

    /// The user-data index that is dword 0 of the host's user data: 0, or
    /// 16 for a program with a spilled user-data table, whose parameters
    /// all sit at 16 and above. (The host's root signature has 64 dwords:
    /// a builder stage with constants up to index 45, eight root views,
    /// their biases and the memory directory would not fit with 16 dwords
    /// nothing reads in front.)
    fn user_first(&self) -> u32 {
        if crate::spill::is_spilled(self.x.native) {
            16
        } else {
            0
        }
    }

    /// A user-data dword no register of the console's holds: one the host
    /// computes when it binds (`root` says what, an `Other` code of
    /// `shader.rs`), placed after the layout's own dwords.
    fn host_word(&mut self, root: RootType, slot: u8, dword: u32) -> V {
        let known = self
            .user_reads
            .values()
            .find(|u| u.root == root && u.slot == slot && u.dword == dword)
            .map(|u| u.index);
        let index = match known {
            Some(index) => index,
            None => {
                let first = self.user_first();
                let layout = &self.x.native.layout;
                let mut index = layout
                    .iter()
                    .map(|e| u32::from(e.user_data) + e.sgprs)
                    .max()
                    .unwrap_or(0)
                    .saturating_sub(first);
                while self.user_reads.contains_key(&index) {
                    index += 1;
                }
                self.user_reads.insert(
                    index,
                    UserData {
                        index,
                        slot,
                        root,
                        dword,
                    },
                );
                index
            }
        };
        self.user_at(index)
    }

    /// User-data dword `index`, loaded in the entry block.
    fn user_at(&mut self, index: u32) -> V {
        self.s.user_data = self.s.user_data.max(index + 1);
        let h = match self.user_data {
            Some(h) => h,
            None => {
                let h = self.s.user_data_handle();
                self.user_data = Some(h);
                h
            }
        };
        let entry = self.s.entry;
        let row = self.s.m.i32(index / 4);
        let r = self.s.op(
            entry,
            "cbufferLoadLegacy.i32",
            Attr::ReadOnly,
            self.s.t.cbuf_ret,
            59,
            &[h, row],
        );
        self.s.m.extract(entry, r, index % 4)
    }

    /// Whether some instruction computes with `v` (scalar or vector
    /// arithmetic), rather than only naming it in a descriptor operand,
    /// moving it (at most `depth` moves are followed) or comparing it: a
    /// waterfall loop keeps a descriptor's dwords per lane, reads the first
    /// lane's back and compares the lanes' with them.
    fn computed_with(&self, v: Value, depth: u32) -> bool {
        self.x.p.blocks.iter().flat_map(|b| &b.insts).any(|i| {
            if !i.reads.iter().any(|r| r.1 == v) {
                return false;
            }
            let name = i.name();
            let moves = matches!(
                name,
                "s_mov_b32"
                    | "s_mov_b64"
                    | "v_mov_b32"
                    | "v_readfirstlane_b32"
                    | "v_readlane_b32"
                    | "v_writelane_b32"
                    | "v_cndmask_b32"
            );
            match &i.fields {
                Fields::Sop { .. } | Fields::Valu(_) if moves => {
                    depth > 0 && i.writes.iter().any(|w| self.computed_with(w.1, depth - 1))
                }
                Fields::Sop { .. } | Fields::Valu(_) => {
                    !(name.starts_with("v_cmp") || name.starts_with("s_cmp"))
                }
                _ => false,
            }
        })
    }

    /// The title address (low dword, bits from 32 up) of the buffer view
    /// whose descriptor the scalar load at `site` reads from the start of
    /// a table entry, as the host tells it when it binds (`shader.rs`
    /// `USER_VIEW_ADDRESS`); none for anything else. (The console's
    /// descriptor holds more in the second dword, the stride from bit 16
    /// up; code that takes the address masks those away.)
    fn view_address(&mut self, site: Site) -> Option<(V, V)> {
        use super::shader::USER_VIEW_ADDRESS;
        let a = self.scalar.get(&site).copied()?;
        let rp = *self.x.native.layout.get(a.param)?;
        if rp.root != RootType::Table || a.dynamic.is_some() || a.offset % 32 != 0 {
            return None;
        }
        let dword = a.offset / 4;
        let used = self
            .x
            .native
            .used
            .iter()
            .filter(|u| {
                u.root == RootType::Table
                    && u.user_data == rp.user_data
                    && u.table_offset_dwords <= dword
            })
            .max_by_key(|u| u.table_offset_dwords)?;
        if used.dwords != 4 || !matches!(used.kind, ResourceType::Srv | ResourceType::Uav) {
            return None;
        }
        let lo = self.host_word(RootType::Other(USER_VIEW_ADDRESS), rp.slot, dword);
        let hi = self.host_word(RootType::Other(USER_VIEW_ADDRESS + 1), rp.slot, dword);
        Some((lo, hi))
    }

    /// For a program of `by_hash::COUNTED_VIEWS`: the used-resource entry of the buffer view
    /// whose four dwords the scalar load at `site` reads from the start of a table entry, a
    /// shader resource view with a stride; none for anything else and for every other program.
    fn counted_view(&self, site: Site, count: u32) -> Option<&'a UsedResource> {
        if !super::by_hash::current_lowering().counted || count != 4 {
            return None;
        }
        let a = self.scalar.get(&site)?;
        if a.dynamic.is_some() || a.offset % 4 != 0 {
            return None;
        }
        let src = Source::Loaded {
            load: site,
            first: 0,
        };
        self.used_kind(&src).filter(|u| {
            u.kind == ResourceType::Srv
                && u.dwords == 4
                && u.stride > 0
                && u.table_offset_dwords == a.offset / 4
        })
    }

    /// `lo`, `hi` plus the instruction's byte offset `off`, with the carry.
    fn address_plus(&mut self, lo: V, hi: V, off: i32) -> (V, V) {
        if off == 0 {
            return (lo, hi);
        }
        let c = self.cur;
        let i32t = self.s.t.i32;
        let k = self.s.m.i32(off as u32);
        let sum = self.s.m.bin(c, Bin::Add, lo, k);
        // Up: a carry when the sum wrapped below `lo`. Down: a borrow when
        // it wrapped above.
        let wrapped = self
            .s
            .m
            .cmp(c, if off > 0 { pred::IULT } else { pred::IUGT }, sum, lo);
        let one = self.s.m.cast(c, Cast::ZExt, wrapped, i32t);
        let hi = self.s.m.bin(c, if off > 0 { Bin::Add } else { Bin::Sub }, hi, one);
        (sum, hi)
    }

    const MEMORY_PAGE_BYTES: u32 = 1 << 16;

    /// Title memory at the 40-bit address `lo`, `hi` (`shader.rs`
    /// `SLOT_MEMORY`): the handle of the raw view of the host copy holding
    /// it and the byte in that view. A page without a copy reads zeros
    /// (and drops writes) through the null view at the first slot, and its
    /// number is left for the host, for lanes that run (`guard`). Ends in a
    /// block of its own (`self.cur`), after the note.
    fn memory(&mut self, lo: V, hi: V, guard: Option<V>) -> (V, V) {
        use super::shader::{MEMORY_FAULTS, MEMORY_PAGES, SLOT_FAULTS, SLOT_MEMORY, USER_MEMORY_BASE};
        let c = self.cur;
        let (i32t, res) = (self.s.t.i32, self.s.t.res_ret);
        let k = |l: &mut Self, v: u32| l.s.m.i32(v);
        let (k16, k8) = (k(self, 16), k(self, 0xFF));
        let low = self.s.m.bin(c, Bin::LShr, lo, k16);
        let high = self.s.m.bin(c, Bin::And, hi, k8);
        let high = self.s.m.bin(c, Bin::Shl, high, k16);
        let page = self.s.m.bin(c, Bin::Or, low, high);
        // Inside the directory whatever the address (lanes that do not run
        // compute one too); its last entry is never filled.
        let last = k(self, MEMORY_PAGES - 1);
        let page = self
            .s
            .op(c, "binary.i32", Attr::ReadNone, i32t, 40, &[page, last]);
        let k3 = k(self, 3);
        let at = self.s.m.bin(c, Bin::Shl, page, k3);
        let directory = self.s.root_srv_handle(SLOT_MEMORY);
        let (iu, both, align) = (self.s.m.undef(i32t), self.s.m.i8(3), k(self, 4));
        let entry = self.s.op(
            c,
            "rawBufferLoad.f32",
            Attr::ReadOnly,
            res,
            139,
            &[directory, at, iu, both, align],
        );
        let (copy, start) = (self.s.m.extract(c, entry, 0), self.s.m.extract(c, entry, 1));
        let (copy, start) = (self.as_int(copy), self.as_int(start));
        // A page without a copy: its number, at a place by the number, for
        // lanes that run. Only those store: the faults are in the PC's
        // memory, and a store by every access (to the sink, dword 0, which
        // the host never reads) was a write over the bus for each node a
        // walk read. What the host reads (dwords 1 on) is the same.
        let zero = k(self, 0);
        let mut missing = self.s.m.cmp(c, pred::EQ, copy, zero);
        if let Some(g) = guard {
            missing = self.s.m.bin(c, Bin::And, missing, g);
        }
        let places = k(self, MEMORY_FAULTS - 1);
        let place = self.s.m.bin(c, Bin::URem, page, places);
        let one = k(self, 1);
        let place = self.s.m.bin(c, Bin::Add, place, one);
        let k2 = k(self, 2);
        let place = self.s.m.bin(c, Bin::Shl, place, k2);
        let faults = self.s.root_uav_handle(SLOT_FAULTS);
        let void = self.s.t.void;
        let mask = self.s.m.i8(1);
        let at = self.begin_guarded(Some(missing));
        self.s.op(
            self.cur,
            "rawBufferStore.i32",
            Attr::NoUnwind,
            void,
            140,
            &[faults, place, iu, page, iu, iu, iu, mask, align],
        );
        self.end_guarded(at, &[]);
        // Callers go on in the block after the store (`self.cur`).
        let c = self.cur;
        let base = self.host_word(RootType::Other(USER_MEMORY_BASE), 0, 0);
        let slot = self.s.m.bin(c, Bin::Add, base, copy);
        let h = self.s.heap_handle(c, slot, false, true, (11 | 0x1000, 0));
        let k64k = k(self, Self::MEMORY_PAGE_BYTES - 1);
        let within = self.s.m.bin(c, Bin::And, lo, k64k);
        let byte = self.s.m.bin(c, Bin::Add, start, within);
        (h, byte)
    }

    /// Accesses a group of one to four aligned dwords. DXIL needs a
    /// constant component mask, so give each possible split its own pair
    /// of RAW operations. Only the crossing path looks up a second page.
    fn memory_group(
        &mut self,
        lo: V,
        hi: V,
        guard: Option<V>,
        count: u8,
        mut access: impl FnMut(&mut Self, V, V, std::ops::Range<u8>) -> Vec<V>,
    ) -> Vec<V> {
        let (handle, byte) = self.memory(lo, hi, guard);
        if count == 1 {
            return access(self, handle, byte, 0..count);
        }

        let c = self.cur;
        let page_mask = self.s.m.i32(Self::MEMORY_PAGE_BYTES - 1);
        let within = self.s.m.bin(c, Bin::And, lo, page_mask);
        let fast = self.s.m.new_block();
        let split = self.s.m.new_block();
        let join = self.s.m.new_block();
        let last_start = self.s.m.i32(Self::MEMORY_PAGE_BYTES - 4 * u32::from(count));
        let fits = self.s.m.cmp(c, pred::IULE, within, last_start);
        self.s.m.terminate(c, Term::CondBr(fits, fast, split));

        self.cur = fast;
        let words = access(self, handle, byte, 0..count);
        let mut paths = vec![(self.cur, words)];
        self.s.m.terminate(self.cur, Term::Br(join));

        self.cur = split;
        // The last dword is on the second page. Keep the high word from
        // the full addition and clear the offset to address its start.
        let (last_lo, next_hi) = self.address_plus(lo, hi, 4 * i32::from(count - 1));
        let page_start = self.s.m.i32(!(Self::MEMORY_PAGE_BYTES - 1));
        let next_lo = self.s.m.bin(self.cur, Bin::And, last_lo, page_start);
        let (next_handle, next_byte) = self.memory(next_lo, next_hi, guard);

        for first in (1..count).rev() {
            let next_case = if first > 1 {
                let c = self.cur;
                let last_start = self.s.m.i32(Self::MEMORY_PAGE_BYTES - 4 * u32::from(first));
                let fits = self.s.m.cmp(c, pred::IULE, within, last_start);
                let here = self.s.m.new_block();
                let next_case = self.s.m.new_block();
                self.s.m.terminate(c, Term::CondBr(fits, here, next_case));
                self.cur = here;
                Some(next_case)
            } else {
                None
            };
            let mut words = access(self, handle, byte, 0..first);
            words.extend(access(self, next_handle, next_byte, first..count));
            paths.push((self.cur, words));
            self.s.m.terminate(self.cur, Term::Br(join));
            if let Some(next_case) = next_case {
                self.cur = next_case;
            }
        }

        self.cur = join;
        (0..paths[0].1.len())
            .map(|k| {
                let result = self.s.m.phi(join, self.s.t.i32);
                self.s.m.set_phi(
                    result,
                    paths.iter().map(|(block, words)| (words[k], *block)).collect(),
                );
                result
            })
            .collect()
    }

    fn memory_load(&mut self, lo: V, hi: V, guard: Option<V>, count: u8) -> Vec<V> {
        let iu = self.s.m.undef(self.s.t.i32);
        let align = self.s.m.i32(4);
        self.memory_group(lo, hi, guard, count, |l, handle, byte, words| {
            let count = words.end - words.start;
            let mask = l.s.m.i8((1u8 << count) - 1);
            let c = l.cur;
            let r = l.s.op(
                c,
                "rawBufferLoad.f32",
                Attr::ReadOnly,
                l.s.t.res_ret,
                139,
                &[handle, byte, iu, mask, align],
            );
            (0..count)
                .map(|k| {
                    let x = l.s.m.extract(c, r, u32::from(k));
                    l.as_int(x)
                })
                .collect()
        })
    }

    /// `global_load_*`, `global_store_*` and `global_atomic_*` on title
    /// memory by address (`resource::MEMORY`): the address is the VGPR
    /// pair, each lane its own.
    fn memory_flat(&mut self, inst: &Inst, b: usize, i: usize) -> Result<(), Why> {
        let Fields::Flat {
            dst,
            addr,
            data,
            saddr,
            offset,
            lds,
            cache,
        } = &inst.fields
        else {
            unreachable!()
        };
        if *lds || !matches!(saddr, None | Some(Operand::Scalar { code: NULL, .. })) {
            return Err("a global address with a scalar base");
        }
        let Some(Operand::Vector { reg: areg, .. }) = *addr else {
            return Err("a global address not in VGPRs");
        };
        let word = |l: &mut Self, k: u8| -> Result<V, Why> {
            let v = inst.read(Reg::V(areg + k)).ok_or("a global address")?;
            l.i32_of(v)
        };
        let (lo, hi) = (word(self, 0)?, word(self, 1)?);
        let (lo, hi) = self.address_plus(lo, hi, i32::from(*offset));
        let guard = self.guard(b, i)?;
        let (i32t, res, void) = (self.s.t.i32, self.s.t.res_ret, self.s.t.void);
        let iu = self.s.m.undef(i32t);
        let align = self.s.m.i32(4);
        let name = inst.name();
        let count = |rest: &str| match rest {
            "dword" => Ok(1u8),
            "dwordx2" => Ok(2),
            "dwordx3" => Ok(3),
            "dwordx4" => Ok(4),
            _ => Err(name),
        };
        if let Some(rest) = name.strip_prefix("global_load_") {
            let n = count(rest)?;
            let Some(Operand::Vector { reg, .. }) = *dst else {
                return Err("a global load result");
            };
            let words = self.memory_load(lo, hi, guard, n);
            for (k, x) in (0..n).zip(words) {
                self.write(inst, Reg::V(reg + k), x, guard);
            }
            return Ok(());
        }
        if let Some(rest) = name.strip_prefix("global_store_") {
            let n = count(rest)?;
            let d = data.as_ref().ok_or("global store data")?;
            let vals = self.vgprs(inst, d, n)?;
            let at = self.begin_guarded(guard);
            self.memory_group(lo, hi, None, n, |l, handle, byte, words| {
                let mask = l.s.m.i8((1u8 << (words.end - words.start)) - 1);
                let mut args = vec![handle, byte, iu];
                args.extend(&vals[usize::from(words.start)..usize::from(words.end)]);
                args.resize(3 + 4, iu);
                args.extend([mask, align]);
                l.s.op(l.cur, "rawBufferStore.i32", Attr::NoUnwind, void, 140, &args);
                Vec::new()
            });
            self.end_guarded(at, &[]);
            return Ok(());
        }
        let Some(op) = name.strip_prefix("global_atomic_") else {
            return Err(name);
        };
        let d = data.as_ref().ok_or("global atomic data")?;
        let v = self.vgprs(inst, d, 1)?[0];
        // With `glc` the value from before comes back, in the result
        // register the instruction names.
        let back = match (*dst, cache.glc) {
            (Some(Operand::Vector { reg, .. }), true) => Some(reg),
            _ => None,
        };
        let old = match back.and_then(|reg| inst.read(Reg::V(reg))) {
            Some(x) => self.i32_of(x)?,
            None => self.s.m.i32(0),
        };
        let (h, byte) = self.memory(lo, hi, guard);
        let c = self.cur;
        // DXIL's atomic operations: add 0, and 1, or 2, xor 3, signed
        // minimum 4 and maximum 5, unsigned 6 and 7, exchange 8.
        let simple = match op {
            "add" => Some((0, v)),
            "sub" => {
                let zero = self.s.m.i32(0);
                Some((0, self.s.m.bin(c, Bin::Sub, zero, v)))
            }
            "and" => Some((1, v)),
            "or" => Some((2, v)),
            "xor" => Some((3, v)),
            "smin" => Some((4, v)),
            "smax" => Some((5, v)),
            "umin" => Some((6, v)),
            "umax" => Some((7, v)),
            "swap" => Some((8, v)),
            "fmin" | "fmax" => None,
            _ => return Err(name),
        };
        let at = self.begin_guarded(guard);
        let was = match simple {
            Some((code, x)) => {
                let code = self.s.m.i32(code);
                self.s.op(
                    self.cur,
                    "atomicBinOp.i32",
                    Attr::NoUnwind,
                    i32t,
                    78,
                    &[h, code, byte, iu, iu, x],
                )
            }
            None => {
                // A float minimum or maximum has no atomic operation on
                // the host: the dword is exchanged for the smaller (larger)
                // of itself and the value until no other thread got in
                // between. Each failed pass means another one's succeeded;
                // the limit only keeps a broken card from hanging.
                let head = self.cur;
                let mask = self.s.m.i8(1);
                let first = self.s.op(
                    head,
                    "rawBufferLoad.f32",
                    Attr::ReadOnly,
                    res,
                    139,
                    &[h, byte, iu, mask, align],
                );
                let first = self.s.m.extract(head, first, 0);
                let first = self.as_int(first);
                let (pass, done) = (self.s.m.new_block(), self.s.m.new_block());
                self.s.m.terminate(head, Term::Br(pass));
                self.cur = pass;
                let seen = self.s.m.phi(pass, i32t);
                let n = self.s.m.phi(pass, i32t);
                let (f32t, fv) = (self.s.t.f32, self.as_float(v));
                let fseen = self.as_float(seen);
                // `dx.op.binary`: FMax 35, FMin 36.
                let pick = if op == "fmin" { 36 } else { 35 };
                let wanted = self
                    .s
                    .op(pass, "binary.f32", Attr::ReadNone, f32t, pick, &[fseen, fv]);
                let wanted = self.as_int(wanted);
                let found = self.s.op(
                    pass,
                    "atomicCompareExchange.i32",
                    Attr::NoUnwind,
                    i32t,
                    79,
                    &[h, byte, iu, iu, seen, wanted],
                );
                let one = self.s.m.i32(1);
                let n1 = self.s.m.bin(pass, Bin::Add, n, one);
                let lost = self.s.m.cmp(pass, pred::NE, found, seen);
                let limit = self.s.m.i32(1 << 16);
                let more = self.s.m.cmp(pass, pred::IULT, n1, limit);
                let again = self.s.m.bin(pass, Bin::And, lost, more);
                self.s.m.terminate(pass, Term::CondBr(again, pass, done));
                let zero = self.s.m.i32(0);
                self.s.m.set_phi(seen, vec![(first, head), (found, pass)]);
                self.s.m.set_phi(n, vec![(zero, head), (n1, pass)]);
                self.cur = done;
                found
            }
        };
        let was = self.end_guarded(at, &[(was, old)])[0];
        if let Some(reg) = back {
            self.write(inst, Reg::V(reg), was, None);
        }
        Ok(())
    }

    /// `s_load_dword*` from title memory by address (`resource::MEMORY`):
    /// the SGPR pair plus the instruction's offsets.
    fn memory_smem(&mut self, inst: &Inst) -> Result<(), Why> {
        let Fields::Smem {
            data: Some(Operand::Scalar { code, .. }),
            base: Operand::Scalar { code: base, .. },
            offset,
            soffset,
            ..
        } = inst.fields
        else {
            return Err("a scalar load from memory");
        };
        let count = match inst.name().strip_prefix("s_load_dword") {
            Some("") => 1u8,
            Some("x2") => 2,
            Some("x4") => 4,
            Some("x8") => 8,
            Some("x16") => 16,
            _ => return Err("a scalar memory access by address"),
        };
        let word = |l: &mut Self, k: u8| -> Result<V, Why> {
            let v = inst.read(Reg::S(base + k)).ok_or("an address not in SGPRs")?;
            l.i32_of(v)
        };
        let (mut lo, mut hi) = (word(self, 0)?, word(self, 1)?);
        let c = self.cur;
        let i32t = self.s.t.i32;
        if !matches!(soffset, Operand::Scalar { code: NULL, .. }) {
            // An offset register counts up from the address.
            let so = self.operand(inst, &soffset)?;
            let sum = self.s.m.bin(c, Bin::Add, lo, so);
            let carry = self.s.m.cmp(c, pred::IULT, sum, lo);
            let carry = self.s.m.cast(c, Cast::ZExt, carry, i32t);
            hi = self.s.m.bin(c, Bin::Add, hi, carry);
            lo = sum;
        }
        for first in (0..count).step_by(4) {
            let n = (count - first).min(4);
            let (lo, hi) = self.address_plus(lo, hi, offset + 4 * i32::from(first));
            let words = self.memory_load(lo, hi, None, n);
            for (k, x) in (0..n).zip(words) {
                self.write(inst, Reg::S(code + first + k), x, None);
            }
        }
        Ok(())
    }

    /// A dword of a lane mask as a number: the ballot of the lanes' bits,
    /// taken in the block that writes the mask (see [`MaskData`]).
    fn mask_dword(&mut self, v: Value) -> Result<V, Why> {
        let (lo, high) = match self.x.st.highs.get(&v) {
            Some(&lo) => (lo, true),
            None => (v, false),
        };
        let &m = self.x.st.masks.get(&lo).ok_or(LANE_MASK)?;
        // A mask that holds lanes outside EXEC where it is written (the complement of one,
        // say) is the ballot of the lanes that are there: all of them, where two exchanging
        // host waves know every lane runs that block.
        let made = self.def_block.get(&lo).copied();
        let whole = self.exchange.is_some() && !self.local && made.is_none_or(|b| self.all_lanes(b));
        if !self.x.st.active.contains(&lo) && !whole {
            if self.exchange.is_some() && !self.local {
                need(made.unwrap_or(0));
            }
            return Err(MASK_ELSEWHERE);
        }
        let (x, y) = match self.ballots.get(&lo) {
            Some(&xy) => xy,
            None => {
                let at = match self.def_block.get(&lo) {
                    // Program inputs (EXEC on entry).
                    None => self.s.entry,
                    Some(&b) if b == self.cur_ir => self.cur,
                    Some(&b) => self.tail[b].ok_or("a lane mask written after its use")?,
                };
                if !self.balloting.insert(lo) {
                    return Err("a lane mask whose lanes depend on its own value");
                }
                let bit = self.boolean(m, at);
                self.balloting.remove(&lo);
                let bit = bit?;
                let i32t = self.s.t.i32;
                let four = self.s.m.named_struct("dx.types.fouri32", vec![i32t; 4]);
                let r = self
                    .s
                    .op(at, "waveActiveBallot", Attr::NoUnwind, four, 116, &[bit]);
                self.s.flags |= flags::WAVE_OPS;
                let mut xy = (self.s.m.extract(at, r, 0), self.s.m.extract(at, r, 1));
                if self.exchange.is_some() {
                    // a host wave's ballot is its half's 32 bits: the halves exchange them
                    let b = self.def_block.get(&lo).copied();
                    if self.local {
                        if !self.local_ok && !self.local_any {
                            return Err("a lane mask read as data in a half-wave");
                        }
                    } else if !self.exchange.as_ref().is_some_and(|e| e.1) && !b.is_none_or(|b| self.all_lanes(b)) {
                        // (a group of 32 or fewer has no other half to exchange with)
                        need(b.unwrap_or(0));
                        return Err("a lane mask exchanged where not every lane runs");
                    }
                    xy = self.exchange_halves(at, xy.0);
                }
                self.ballots.insert(lo, xy);
                xy
            }
        };
        Ok(if high { y } else { x })
    }

    // ---- operands ----

    fn operand(&mut self, inst: &Inst, op: &Operand) -> Result<V, Why> {
        match *op {
            Operand::Scalar { code: NULL, .. } => Ok(self.s.m.i32(0)),
            Operand::Scalar { code, .. } => {
                let v = inst.read(Reg::S(code)).ok_or("an unread operand")?;
                self.i32_of(v)
            }
            Operand::Vector { reg, .. } => {
                let v = inst.read(Reg::V(reg)).ok_or("an unread operand")?;
                self.i32_of(v)
            }
            Operand::Const(c) => crate::resource::inline(c)
                .map(|x| self.s.m.i32(x))
                .ok_or("a special operand (vccz, execz, scc, lds_direct)"),
            Operand::Literal(x) => Ok(self.s.m.i32(x)),
            Operand::Attr { .. } => Err("an attribute operand"),
        }
    }

    /// An operand read as f16 data: GFX10 puts an inline f16 constant in
    /// the low half of the operand (upstream PR #637, checked there against
    /// the instruction encodings; the half-and-half reading taken from PR
    /// #458 gave the high half the constant too).
    fn f16_operand(&mut self, inst: &Inst, op: &Operand) -> Result<V, Why> {
        match *op {
            Operand::Const(c @ 240..=248) => Ok(self.s.m.i32(inline_f16(c))),
            _ => self.operand(inst, op),
        }
    }

    fn as_float(&mut self, x: V) -> V {
        self.s.m.cast(self.cur, Cast::Bitcast, x, self.s.t.f32)
    }

    fn as_int(&mut self, f: V) -> V {
        self.s.m.cast(self.cur, Cast::Bitcast, f, self.s.t.i32)
    }

    /// The SDWA operand selection of source `k`: a byte or word of the
    /// dword, zero- or sign-extended (none: the whole dword).
    fn sdwa_src(inst: &Inst, k: usize) -> Option<(u8, bool)> {
        let Fields::Valu(v) = &inst.fields else {
            return None;
        };
        let s = v.sdwa?;
        let sel = *s.src_sel.get(k)?;
        let sext = s.sext >> k & 1 != 0;
        (sel < 6).then_some((sel, sext))
    }

    /// Bits `sel` (0-3 a byte, 4-5 a word) of `x`, extended.
    fn select_bits(&mut self, x: V, sel: u8, sext: bool) -> V {
        let c = self.cur;
        let (width, at) = if sel < 4 {
            (8, 8 * sel)
        } else {
            (16, 16 * (sel - 4))
        };
        let left = self.s.m.i32(u32::from(32 - width - at));
        let t = self.s.m.bin(c, Bin::Shl, x, left);
        let right = self.s.m.i32(32 - u32::from(width));
        let op = if sext { Bin::AShr } else { Bin::LShr };
        self.s.m.bin(c, op, t, right)
    }

    /// A float source with its abs/neg modifiers.
    fn fsrc(&mut self, inst: &Inst, k: usize) -> Result<V, Why> {
        let Fields::Valu(v) = &inst.fields else {
            unreachable!()
        };
        let op = *v.src.get(k).ok_or("a missing operand")?;
        let selected = Self::sdwa_src(inst, k);
        let mut f = match op {
            _ if selected.is_some() => {
                let (sel, sext) = selected.expect("checked");
                let x = self.operand(inst, &op)?;
                let x = self.select_bits(x, sel, sext);
                self.as_float(x)
            }
            _ if k == 0 && self.src0.is_some() => {
                let x = self.src0.expect("checked");
                self.as_float(x)
            }
            Operand::Vector { reg, .. } | Operand::Scalar { code: reg, .. }
                if !matches!(op, Operand::Scalar { code: NULL, .. }) =>
            {
                let r = if matches!(op, Operand::Vector { .. }) {
                    Reg::V(reg)
                } else {
                    Reg::S(reg)
                };
                let val = inst.read(r).ok_or("an unread operand")?;
                match self.floats.get(&val) {
                    Some(&f) => f,
                    None => {
                        let x = self.i32_of(val)?;
                        self.as_float(x)
                    }
                }
            }
            _ => {
                let x = self.operand(inst, &op)?;
                self.as_float(x)
            }
        };
        if v.abs >> k & 1 != 0 {
            f = self.unary(6, f);
        }
        if v.neg >> k & 1 != 0 {
            let z = self.s.m.f32(0x8000_0000);
            f = self.s.m.bin(self.cur, Bin::Sub, z, f);
        }
        Ok(f)
    }

    /// Whether [`Self::fsrc`] reads sources `j` and `k` of `inst` as one value: the
    /// same operand with the same selection and modifiers, neither replaced by
    /// another lane's value ([`Self::src0`]).
    fn same_fsrc(&self, inst: &Inst, j: usize, k: usize) -> bool {
        let Fields::Valu(v) = &inst.fields else {
            return false;
        };
        let replaced = |i: usize| i == 0 && self.src0.is_some();
        let modifiers = |i: usize| (v.abs >> i & 1, v.neg >> i & 1);
        v.src.get(j).is_some()
            && v.src.get(j) == v.src.get(k)
            && !replaced(j)
            && !replaced(k)
            && Self::sdwa_src(inst, j) == Self::sdwa_src(inst, k)
            && modifiers(j) == modifiers(k)
    }

    /// Source `k` as bits, with any SDWA selection and bitwise `abs`/`neg`
    /// modifiers (sign-bit moves that preserve denormals and NaN payloads).
    fn modified_src_bits(&mut self, inst: &Inst, k: usize) -> Result<V, Why> {
        let Fields::Valu(v) = &inst.fields else {
            unreachable!()
        };
        let op = v.src.get(k).ok_or("a missing operand")?;
        let mut x = self.src_bits(inst, k, op)?;
        let c = self.cur;
        if v.abs >> k & 1 != 0 {
            let m = self.s.m.i32(0x7FFF_FFFF);
            x = self.s.m.bin(c, Bin::And, x, m);
        }
        if v.neg >> k & 1 != 0 {
            let m = self.s.m.i32(0x8000_0000);
            x = self.s.m.bin(c, Bin::Xor, x, m);
        }
        Ok(x)
    }

    fn src(&mut self, inst: &Inst, k: usize) -> Result<V, Why> {
        let Fields::Valu(v) = &inst.fields else {
            unreachable!()
        };
        let op = v.src.get(k).ok_or("a missing operand")?;
        if v.abs >> k & 1 != 0 || v.neg >> k & 1 != 0 {
            return Err("integer operand modifiers");
        }
        self.src_bits(inst, k, op)
    }

    fn src_bits(&mut self, inst: &Inst, k: usize, op: &Operand) -> Result<V, Why> {
        match self.src0 {
            Some(x) if k == 0 => Ok(x),
            _ => {
                let x = self.operand(inst, op)?;
                Ok(match Self::sdwa_src(inst, k) {
                    Some((sel, sext)) => self.select_bits(x, sel, sext),
                    None => x,
                })
            }
        }
    }

    fn unary(&mut self, op: u32, f: V) -> V {
        self.s.op(
            self.cur,
            "unary.f32",
            Attr::ReadNone,
            self.s.t.f32,
            op,
            &[f],
        )
    }

    fn binary(&mut self, op: u32, a: V, b: V) -> V {
        self.s.op(
            self.cur,
            "binary.f32",
            Attr::ReadNone,
            self.s.t.f32,
            op,
            &[a, b],
        )
    }

    /// The hardware's maximum (`max`) or minimum of two floats: as DXIL's
    /// FMax/FMin, but -0 orders below +0 (RDNA2 ISA, `v_max_f32`), where
    /// the compare and select DXIL specifies gives either zero.
    fn max_min(&mut self, max: bool, a: V, b: V) -> V {
        let c = self.cur;
        let r = self.binary(if max { 35 } else { 36 }, a, b);
        // When either operand is a known non-zero, non-NaN f32 constant,
        // `(bits(a) | bits(b)) & 0x7FFF_FFFF == 0` is impossible, so plain
        // FMax/FMin is bit-exact.
        let non_zero = |v: V| {
            self.s.m.f32_bits(v).is_some_and(|bits| {
                let x = f32::from_bits(bits);
                !x.is_nan() && (bits & 0x7FFF_FFFF) != 0
            })
        };
        if non_zero(a) || non_zero(b) {
            return r;
        }
        let (ia, ib) = (self.as_int(a), self.as_int(b));
        let either = self.s.m.bin(c, Bin::Or, ia, ib);
        let magnitude = self.s.m.i32(0x7FFF_FFFF);
        let either = self.s.m.bin(c, Bin::And, either, magnitude);
        let zero = self.s.m.i32(0);
        let zeros = self.s.m.cmp(c, pred::EQ, either, zero);
        // Of two zeros, +0 unless both are -0 (max), -0 unless neither (min).
        let op = if max { Bin::And } else { Bin::Or };
        let sign = self.s.m.bin(c, op, ia, ib);
        let signed = self.as_float(sign);
        self.s.m.select(c, zeros, signed, r)
    }

    fn fmad(&mut self, a: V, b: V, c: V) -> V {
        self.s.op(
            self.cur,
            "tertiary.f32",
            Attr::ReadNone,
            self.s.t.f32,
            46,
            &[a, b, c],
        )
    }

    /// Whether a rounding to a whole number ([`RCP_QUANTIZERS`]) reads the reciprocal `inst`
    /// writes after at most [`RCP_QUANT_DEPTH`] float multiplies or adds ([`RCP_CARRIERS`]);
    /// moves, selects and phis count none. Only there is a quotient one ULP off a whole step
    /// off (the title's `ceil(w * rcp(w / 2))`); elsewhere it stays one ULP, which is not worth
    /// [`Self::rcp_rounded`]'s cost in every shader.
    // shortcut: not followed, so left one ULP off where the host is: float compares
    // (`x * rcp(y) >= k` steps as `ceil` does), two carriers or more before the rounding, a
    // clamp (`v_med3_f32`) before it, the reciprocal as `v_mac`/`v_fmac`'s accumulator, and a
    // select with a modifier on either input.
    fn rcp_quantized(&self, inst: &Inst) -> bool {
        let p = self.x.p;
        let r = &self.readers;
        let mut best: HashMap<Value, u32> = HashMap::new();
        let mut work: Vec<(Value, u32)> =
            inst.writes.iter().filter(|w| matches!(w.0, Reg::V(_))).map(|w| (w.1, 0)).collect();
        while let Some((val, depth)) = work.pop() {
            if best.get(&val).is_some_and(|&d| d <= depth) {
                continue;
            }
            best.insert(val, depth);
            for &phi in r.phis.get(&val).into_iter().flatten() {
                work.push((phi, depth));
            }
            for &(b, i) in r.insts.get(&val).into_iter().flatten() {
                let u = &p.blocks[b].insts[i];
                let operands = crate::ir::operand_reads(p, u);
                let regs: Vec<Reg> = u
                    .reads
                    .iter()
                    .filter(|rd| rd.1 == val && operands.contains(&rd.0))
                    .map(|rd| rd.0)
                    .collect();
                if regs.is_empty() {
                    continue;
                }
                if RCP_QUANTIZERS.contains(&u.name()) {
                    return true;
                }
                let next = if is_type_neutral_passthrough(u, &regs) {
                    depth
                } else if RCP_CARRIERS.contains(&u.name()) && depth < RCP_QUANT_DEPTH {
                    depth + 1
                } else {
                    continue;
                };
                for &(wr, w) in &u.writes {
                    if matches!(wr, Reg::V(_) | Reg::S(_)) {
                        work.push((w, next));
                    }
                }
            }
        }
        false
    }

    /// `r`, the host's quotient `1 / a` (within a few ULP), moved to the reciprocal rounded
    /// to nearest. With `a = ma * 2^i` and `r = mr * 2^j` (24-bit mantissas, the hidden bit
    /// set), `ma * mr` is near 2^46 or 2^47, both multiples of 2^32, so its low 32 bits
    /// taken as signed are `d`, the product's distance from that power of two, exactly. One
    /// ULP of `r` moves `d` by `ma`, so `d / ma` (taken as `d` times `r` scaled to `1 / ma`,
    /// powers of two only) estimates how many ULPs `r` is off; `r` steps back by that, rounded,
    /// and one check then takes the last step: `r` is the rounded reciprocal where
    /// `|2d| < ma` (never equal: `1 / a` is not a midpoint). The estimate is within a ULP even
    /// when `r` sits across a power of two from the answer. `a` outside exponents 1..=251
    /// (zero, denormals, infinities, NaN, and those whose reciprocal is near or below the
    /// smallest normal, where the host may flush it) keeps the quotient as it is
    /// ([`rcp_rounded_bits`] is the same on the CPU).
    fn rcp_rounded(&mut self, a: V, r: V) -> V {
        let c = self.cur;
        let k = |l: &mut Self, v: u32| l.s.m.i32(v);
        let ab = self.as_int(a);
        let r0 = self.as_int(r);
        let (frac, hidden) = (k(self, 0x7F_FFFF), k(self, 0x80_0000));
        let (zero, one, k23, k255) = (k(self, 0), k(self, 1), k(self, 23), k(self, 255));
        let ma = self.s.m.bin(c, Bin::And, ab, frac);
        let ma = self.s.m.bin(c, Bin::Or, ma, hidden);
        let e = self.s.m.bin(c, Bin::LShr, ab, k23);
        let e = self.s.m.bin(c, Bin::And, e, k255);
        let e1 = self.s.m.bin(c, Bin::Sub, e, one);
        let top = k(self, RCP_EXP_MAX - 1);
        let normal = self.s.m.cmp(c, pred::IULE, e1, top);
        let mr = self.s.m.bin(c, Bin::And, r0, frac);
        let mr = self.s.m.bin(c, Bin::Or, mr, hidden);
        let d = self.s.m.bin(c, Bin::Mul, ma, mr);
        // `1 / ma` = |r| * 2^(e - 127) * 2^-23; `a`'s exponent bits as a float are 2^(e - 127)
        let (abs, exp) = (k(self, 0x7FFF_FFFF), k(self, 0x7F80_0000));
        let inv = self.s.m.bin(c, Bin::And, r0, abs);
        let inv = self.as_float(inv);
        let scale = self.s.m.bin(c, Bin::And, ab, exp);
        let scale = self.as_float(scale);
        let inv = self.s.m.bin(c, Bin::Mul, inv, scale);
        let ulp = self.s.m.f32(0x3400_0000);
        let inv = self.s.m.bin(c, Bin::Mul, inv, ulp);
        let df = self.s.m.cast(c, Cast::SiToFp, d, self.s.t.f32);
        let off = self.s.m.bin(c, Bin::Mul, df, inv);
        let off = self.unary(26, off);
        let off = self.s.m.cast(c, Cast::FpToSi, off, self.s.t.i32);
        let rb = self.s.m.bin(c, Bin::Sub, r0, off);
        let mr = self.s.m.bin(c, Bin::And, rb, frac);
        let mr = self.s.m.bin(c, Bin::Or, mr, hidden);
        let d = self.s.m.bin(c, Bin::Mul, ma, mr);
        let d2 = self.s.m.bin(c, Bin::Shl, d, one);
        let nma = self.s.m.bin(c, Bin::Sub, zero, ma);
        let high = self.s.m.cmp(c, pred::SGT, d2, ma);
        let down = self.s.m.select(c, high, one, zero);
        let rb = self.s.m.bin(c, Bin::Sub, rb, down);
        let low = self.s.m.cmp(c, pred::SLT, d2, nma);
        let up = self.s.m.select(c, low, one, zero);
        let rb = self.s.m.bin(c, Bin::Add, rb, up);
        let rb = self.s.m.select(c, normal, rb, r0);
        self.as_float(rb)
    }


    /// `f` narrowed to an f16 in the low bits as the console's 16-bit float results are:
    /// rounded as MODE's field for them says at this point ([`round16`]), toward zero
    /// where the program set that (the title does around its 16-bit interpolation), else
    /// to nearest even ([`Self::f16_bits`]). (`f` is an f32 result of halves here;
    /// rounding it again to 16 bits gives the rounding of the exact result, 24 bits being
    /// more than twice 11 and two.) `exact` is true when `f` is already a half, an
    /// infinity, or a NaN ([`super::f16native::EXACT_KINDS`]).
    // shortcut: rounding toward +-infinity, or a mode not known at this point (paths that
    // set it differently join, or a write of a register), rounds to nearest even; the
    // title has neither.
    fn f16_narrow(&mut self, f: V, exact: bool) -> V {
        let rtz = self.mode16 == Some(3);
        self.f16_bits(f, rtz, exact)
    }

    /// `f` as an f16 in the low bits, rounded toward zero (`rtz`) or to nearest even:
    /// use the host conversion when enabled and supported. Otherwise
    /// `LARP_F16_NATIVE` selects the short or original software sequence.
    fn f16_bits(&mut self, f: V, rtz: bool, exact: bool) -> V {
        if native_f16() {
            self.f16_native(f, rtz)
        } else if super::f16native::f16_native() == super::f16native::F16Native::Live {
            self.f16_short(f, rtz, exact)
        } else {
            self.f16_emulated(f, rtz)
        }
    }

    /// [`Self::f16_emulated`]'s result by a shorter sequence of operations D3D fixes
    /// exactly (integers, bit casts, `Round_ne`/`Round_z` to an integer, `fptoui` of an
    /// integer under 2^11): the normal halves as there; below the smallest normal half
    /// `fptoui(round(|x| * 2^24))`, the product made exactly by adding 24 to the exponent
    /// field; the NaN as there. `exact` (the f32 is a half, an infinity or a NaN): no
    /// rounding. Ported from `skuza-oss/vodka` (`8c65543`, GPL-3.0-or-later).
    fn f16_short(&mut self, f: V, rtz: bool, exact: bool) -> V {
        let c = self.cur;
        let x = self.as_int(f);
        let k = |l: &mut Self, v: u32| l.s.m.i32(v);
        let (k13, k16) = (k(self, 13), k(self, 16));
        let t = self.s.m.bin(c, Bin::LShr, x, k16);
        let m = k(self, 0x8000);
        let sign = self.s.m.bin(c, Bin::And, t, m);
        let m = k(self, 0x7FFF_FFFF);
        let a = self.s.m.bin(c, Bin::And, x, m);
        // Normal halves: the exponent rebased, the mantissa rounded (not for exact ones).
        let bias = k(self, 0x3800_0000);
        let rebased = self.s.m.bin(c, Bin::Sub, a, bias);
        let normal = if exact || rtz {
            self.s.m.bin(c, Bin::LShr, rebased, k13)
        } else {
            let one = k(self, 1);
            let lsb = self.s.m.bin(c, Bin::LShr, rebased, k13);
            let lsb = self.s.m.bin(c, Bin::And, lsb, one);
            let half = k(self, 0xFFF);
            let up = self.s.m.bin(c, Bin::Add, rebased, half);
            let up = self.s.m.bin(c, Bin::Add, up, lsb);
            self.s.m.bin(c, Bin::LShr, up, k13)
        };
        let inf = k(self, 0x7C00);
        let over = self.s.m.cmp(c, pred::IUGE, normal, inf);
        let infinity = k(self, 0x7F80_0000);
        let normal = if rtz && !exact {
            // An overflow is the largest half toward zero; an infinity stays one.
            let big = k(self, 0x7BFF);
            let normal = self.s.m.select(c, over, big, normal);
            let is_inf = self.s.m.cmp(c, pred::EQ, a, infinity);
            self.s.m.select(c, is_inf, inf, normal)
        } else {
            // (to nearest an infinity is past the largest half too)
            self.s.m.select(c, over, inf, normal)
        };
        // Below the smallest normal half: |x| * 2^24 (exact: the exponent field moved up by
        // 24), rounded to an integer, is the half's bits; an f32 denormal gives 0.
        // Gate the scaled bits to 0 whenever `a >= min_normal` so `fptoui` never sees an
        // out-of-range/negative/NaN float (SPIR-V `OpConvertFToU` overflow is UB).
        let min_normal = k(self, 0x3880_0000);
        let small = self.s.m.cmp(c, pred::IULT, a, min_normal);
        let scale = k(self, 0x0C00_0000);
        let scaled = self.s.m.bin(c, Bin::Add, a, scale);
        let zero = k(self, 0);
        let scaled = self.s.m.select(c, small, scaled, zero);
        let scaled = self.as_float(scaled);
        let scaled = if exact {
            scaled
        } else {
            self.unary(if rtz { 29 } else { 26 }, scaled)
        };
        let den = self.s.m.cast(c, Cast::FpToUi, scaled, self.s.t.i32);
        let r = self.s.m.select(c, small, den, normal);
        // NaN: the top of its payload, quieted (as the emulation, as RDNA2 converts).
        let is_nan = self.s.m.cmp(c, pred::IUGT, a, infinity);
        let payload = self.s.m.bin(c, Bin::LShr, a, k13);
        let (low10, quiet) = (k(self, 0x3FF), k(self, 0x7E00));
        let payload = self.s.m.bin(c, Bin::And, payload, low10);
        let nan = self.s.m.bin(c, Bin::Or, payload, quiet);
        let r = self.s.m.select(c, is_nan, nan, r);
        self.s.m.bin(c, Bin::Or, r, sign)
    }

    /// `f` as an f16 in the low bits, rounded toward zero (`rtz`) or to nearest even, on
    /// the bits: the host's own conversion rounds as it likes (D3D lets `f32tof16` round
    /// toward zero; NVIDIA's, AMD's and WARP's do). f32 denormals read as zero (they round
    /// to a zero either way); an overflow is infinity to nearest, the largest half toward
    /// zero; a NaN keeps the top of its payload, quieted (as RDNA2 converts).
    fn f16_emulated(&mut self, f: V, rtz: bool) -> V {
        let c = self.cur;
        let x = self.as_int(f);
        let k = |l: &mut Self, v: u32| l.s.m.i32(v);
        let (k13, k16, k31) = (k(self, 13), k(self, 16), k(self, 31));
        let t = self.s.m.bin(c, Bin::LShr, x, k16);
        let m = k(self, 0x8000);
        let sign = self.s.m.bin(c, Bin::And, t, m);
        let m = k(self, 0x7FFF_FFFF);
        let a = self.s.m.bin(c, Bin::And, x, m);
        // Normal halves: the exponent rebased, the mantissa rounded.
        let bias = k(self, 0x3800_0000);
        let rebased = self.s.m.bin(c, Bin::Sub, a, bias);
        let normal = if rtz {
            self.s.m.bin(c, Bin::LShr, rebased, k13)
        } else {
            let one = k(self, 1);
            let lsb = self.s.m.bin(c, Bin::LShr, rebased, k13);
            let lsb = self.s.m.bin(c, Bin::And, lsb, one);
            let half = k(self, 0xFFF);
            let up = self.s.m.bin(c, Bin::Add, rebased, half);
            let up = self.s.m.bin(c, Bin::Add, up, lsb);
            self.s.m.bin(c, Bin::LShr, up, k13)
        };
        let (inf, big) = (k(self, 0x7C00), k(self, if rtz { 0x7BFF } else { 0x7C00 }));
        let over = self.s.m.cmp(c, pred::IUGE, normal, inf);
        let normal = self.s.m.select(c, over, big, normal);
        let infinity = k(self, 0x7F80_0000);
        let is_inf = self.s.m.cmp(c, pred::EQ, a, infinity);
        let normal = self.s.m.select(c, is_inf, inf, normal);
        // Denormal halves: the mantissa shifted into units of 2^-24.
        let k23 = k(self, 23);
        let e = self.s.m.bin(c, Bin::LShr, a, k23);
        let k126 = k(self, 126);
        let s = self.s.m.bin(c, Bin::Sub, k126, e);
        let far = self.s.m.cmp(c, pred::IUGT, s, k31);
        let s = self.s.m.select(c, far, k31, s);
        let (frac, hidden, zero) = (k(self, 0x7F_FFFF), k(self, 0x80_0000), k(self, 0));
        let mant = self.s.m.bin(c, Bin::And, a, frac);
        let mant = self.s.m.bin(c, Bin::Or, mant, hidden);
        let f32_denormal = self.s.m.cmp(c, pred::EQ, e, zero);
        let mant = self.s.m.select(c, f32_denormal, zero, mant);
        let q = self.s.m.bin(c, Bin::LShr, mant, s);
        let den = if rtz {
            q
        } else {
            let one = k(self, 1);
            let s1 = self.s.m.bin(c, Bin::Sub, s, one);
            let half = self.s.m.bin(c, Bin::LShr, mant, s1);
            let half = self.s.m.bin(c, Bin::And, half, one);
            let below = self.s.m.bin(c, Bin::Shl, one, s1);
            let below = self.s.m.bin(c, Bin::Sub, below, one);
            let rest = self.s.m.bin(c, Bin::And, mant, below);
            let rest = self.s.m.cmp(c, pred::NE, rest, zero);
            let rest = self.s.m.cast(c, Cast::ZExt, rest, self.s.t.i32);
            let lsb = self.s.m.bin(c, Bin::And, q, one);
            let tie = self.s.m.bin(c, Bin::Or, rest, lsb);
            let up = self.s.m.bin(c, Bin::And, half, tie);
            self.s.m.bin(c, Bin::Add, q, up)
        };
        let min_normal = k(self, 0x3880_0000);
        let small = self.s.m.cmp(c, pred::IULT, a, min_normal);
        let r = self.s.m.select(c, small, den, normal);
        let is_nan = self.s.m.cmp(c, pred::IUGT, a, infinity);
        let payload = self.s.m.bin(c, Bin::LShr, a, k13);
        let (low10, quiet) = (k(self, 0x3FF), k(self, 0x7E00));
        let payload = self.s.m.bin(c, Bin::And, payload, low10);
        let nan = self.s.m.bin(c, Bin::Or, payload, quiet);
        let r = self.s.m.select(c, is_nan, nan, r);
        self.s.m.bin(c, Bin::Or, r, sign)
    }

    /// [`Self::f16_bits`] by the host's `fptrunc` to half (`LARP_NATIVE_F16`, [`native_f16`]):
    /// the same bits. A NaN's are made as the software's (the top of its payload, quieted, and
    /// its sign; NVIDIA's own gives 0x7FFF), as the bits may be read as integers. Toward zero
    /// on the bits: where the half is larger in magnitude than `f` (not a NaN), one step toward
    /// zero. (Compared on the bits: a float compare of `fpext(fptrunc x)` with `x` the driver
    /// may fold.)
    fn f16_native(&mut self, f: V, rtz: bool) -> V {
        let c = self.cur;
        self.s.flags |= flags::NATIVE_LOW_PRECISION;
        let (half, i16t, i32t) = (self.s.m.half(), self.s.m.int(16), self.s.t.i32);
        let f = if self.s.m.type_of(f) == self.s.t.f32 { f } else { self.as_float(f) };
        let h = self.s.m.cast(c, Cast::FpTrunc, f, half);
        let hb = self.s.m.cast(c, Cast::Bitcast, h, i16t);
        let hb = self.s.m.cast(c, Cast::ZExt, hb, i32t);
        let x = self.as_int(f);
        let m = self.s.m.i32(0x7FFF_FFFF);
        let ax = self.s.m.bin(c, Bin::And, x, m);
        let infinity = self.s.m.i32(0x7F80_0000);
        let r = if rtz {
            let back = self.s.m.cast(c, Cast::FpExt, h, self.s.t.f32);
            let back = self.as_int(back);
            let aback = self.s.m.bin(c, Bin::And, back, m);
            let not_nan = self.s.m.cmp(c, pred::IULE, ax, infinity);
            let above = self.s.m.cmp(c, pred::IUGT, aback, ax);
            let step = self.s.m.bin(c, Bin::And, not_nan, above);
            let step = self.s.m.cast(c, Cast::ZExt, step, i32t);
            self.s.m.bin(c, Bin::Sub, hb, step)
        } else {
            hb
        };
        // A NaN as `f16_bits` makes it.
        let k = |l: &mut Self, v: u32| l.s.m.i32(v);
        let (k13, k16) = (k(self, 13), k(self, 16));
        let is_nan = self.s.m.cmp(c, pred::IUGT, ax, infinity);
        let payload = self.s.m.bin(c, Bin::LShr, ax, k13);
        let (low10, quiet, sign) = (k(self, 0x3FF), k(self, 0x7E00), k(self, 0x8000));
        let payload = self.s.m.bin(c, Bin::And, payload, low10);
        let nan = self.s.m.bin(c, Bin::Or, payload, quiet);
        let top = self.s.m.bin(c, Bin::LShr, x, k16);
        let top = self.s.m.bin(c, Bin::And, top, sign);
        let nan = self.s.m.bin(c, Bin::Or, nan, top);
        self.s.m.select(c, is_nan, nan, r)
    }

    /// `(a >> off[4:0]) & ((1 << width) - 1)`, sign-extended from the field's
    /// top bit when `signed`; widths from 32 on take every bit. A signed
    /// field that runs past bit 31 extends from bit 31, as the hardware
    /// does: the shift is arithmetic then.
    fn bfe(&mut self, a: V, off: V, width: V, signed: bool) -> V {
        let c = self.cur;
        let (k31, k32, zero, one, ones) = (
            self.s.m.i32(31),
            self.s.m.i32(32),
            self.s.m.i32(0),
            self.s.m.i32(1),
            self.s.m.i32(u32::MAX),
        );
        let off = self.s.m.bin(c, Bin::And, off, k31);
        let shift = if signed { Bin::AShr } else { Bin::LShr };
        let shifted = self.s.m.bin(c, shift, a, off);
        let full = self.s.m.cmp(c, pred::IUGE, width, k32);
        let w = self.s.m.bin(c, Bin::And, width, k31);
        let mask = self.s.m.bin(c, Bin::Shl, one, w);
        let mask = self.s.m.bin(c, Bin::Sub, mask, one);
        let mask = self.s.m.select(c, full, ones, mask);
        let r = self.s.m.bin(c, Bin::And, shifted, mask);
        if !signed {
            return r;
        }
        // Sign-extend a field narrower than 32 bits (none for width 0).
        let left = self.s.m.bin(c, Bin::Sub, k32, w);
        let left = self.s.m.bin(c, Bin::And, left, k31);
        let t = self.s.m.bin(c, Bin::Shl, r, left);
        let t = self.s.m.bin(c, Bin::AShr, t, left);
        let is0 = self.s.m.cmp(c, pred::EQ, w, zero);
        let keep = self.s.m.bin(c, Bin::Or, full, is0);
        self.s.m.select(c, keep, r, t)
    }

    /// Whether an f32 value is NaN, tested in integer arithmetic so host
    /// drivers (such as NVIDIA) do not fold `fcmp uno` away under fast-math.
    fn is_nan_f32(&mut self, f: V) -> V {
        let c = self.cur;
        let bits = self.as_int(f);
        let mask = self.s.m.i32(0x7FFF_FFFF);
        let abs = self.s.m.bin(c, Bin::And, bits, mask);
        let inf = self.s.m.i32(0x7F80_0000);
        self.s.m.cmp(c, pred::IUGT, abs, inf)
    }

    /// The median of three. With a NaN among them the hardware gives the
    /// minimum of the three instead (the host's minimum skips NaNs, so that
    /// is the smallest number among them).
    fn med3(&mut self, a: V, b: V, third: V) -> V {
        let c = self.cur;
        let lo = self.binary(36, a, b);
        let hi = self.binary(35, a, b);
        let t = self.binary(36, hi, third);
        let median = self.binary(35, lo, t);
        let least = self.binary(36, lo, third);
        let nan_a = self.is_nan_f32(a);
        let nan_b = self.is_nan_f32(b);
        let nan_3 = self.is_nan_f32(third);
        let nan_ab = self.s.m.bin(c, Bin::Or, nan_a, nan_b);
        let nan = self.s.m.bin(c, Bin::Or, nan_ab, nan_3);
        self.s.m.select(c, nan, least, median)
    }

    /// `a - floor(a)`, which on the hardware never reaches 1.0: where it
    /// would round to it (a tiny negative `a`), the result is `below_one`,
    /// the largest value under 1.0 in the operation's width. Hosts differ
    /// here (some give 1.0). Comparing against a `threshold` distinct from
    /// `below_one` prevents drivers (observed on NVIDIA) from folding
    /// `r > k ? k : r` into `minNum` (`FMNMX`) and swallowing NaN.
    fn fract(&mut self, a: V, threshold: f32, below_one: f32) -> V {
        let c = self.cur;
        let r = self.unary(22, a);
        let limit = self.s.m.f32(threshold.to_bits());
        let k = self.s.m.f32(below_one.to_bits());
        let over = self.s.m.cmp(c, pred::OGE, r, limit);
        self.s.m.select(c, over, k, r)
    }

    /// Sine, or cosine, of an angle in turns, as the hardware takes it. The
    /// whole turns are taken off first (`x - round_even(x)`, exact, within
    /// half a turn), so a large angle keeps its fraction; scaling to radians
    /// first rounds it away. A zero passes unreduced (the sine of -0 is -0).
    /// The sine of a half turn and the cosine of a quarter turn are exactly
    /// +0 on the hardware, where the host's function of the rounded angle
    /// gives about 1e-7. Infinities and NaN give NaN.
    /// shortcut: below 2^-12 turns the hardware scales by a slightly
    /// different constant than 2π (a last-place difference).
    fn trig_turns(&mut self, x: V, cosine: bool) -> V {
        let c = self.cur;
        let zero = self.s.m.f32(0);
        let whole = self.unary(26, x);
        let part = self.s.m.bin(c, Bin::Sub, x, whole);
        let is_zero = self.s.m.cmp(c, pred::OEQ, x, zero);
        let part = self.s.m.select(c, is_zero, x, part);
        let k = self.s.m.f32(TWO_PI.to_bits());
        let angle = self.s.m.bin(c, Bin::Mul, part, k);
        let r = self.unary(if cosine { 12 } else { 13 }, angle);
        let at = if cosine { 0.25f32 } else { 0.5 };
        let at = self.s.m.f32(at.to_bits());
        let size = self.unary(6, part);
        let exact = self.s.m.cmp(c, pred::OEQ, size, at);
        self.s.m.select(c, exact, zero, r)
    }

    /// The high dword of a 32 × 32-bit product.
    fn mul_hi(&mut self, a: V, b: V, signed: bool) -> V {
        let c = self.cur;
        let i64t = self.s.m.int(64);
        let ext = if signed { Cast::SExt } else { Cast::ZExt };
        let a = self.s.m.cast(c, ext, a, i64t);
        let b = self.s.m.cast(c, ext, b, i64t);
        let m = self.s.m.bin(c, Bin::Mul, a, b);
        let k32 = self.s.m.int_const(i64t, 32);
        let hi = self.s.m.bin(c, Bin::LShr, m, k32);
        self.s.flags |= flags::INT64;
        self.s.m.cast(c, Cast::Trunc, hi, self.s.t.i32)
    }

    /// `0 × anything = 0`, as in D3D9: the product of sources 0 and 1 of `inst`, `a`
    /// and `b` as [`Self::fsrc`] reads them.
    ///
    /// A source multiplied by itself is the plain product, which gives the same bits for
    /// every value: the legacy rule gives +0 where `x == 0` holds (±0, and a denormal
    /// where the host's compare flushes it), and there `x × x` is +0 too (a denormal's
    /// square is below half the least denormal, so +0 to nearest whether the host
    /// flushes or not); everywhere else the legacy product is the plain one.
    fn legacy_mul(&mut self, inst: &Inst, a: V, b: V) -> V {
        let c = self.cur;
        if self.same_fsrc(inst, 0, 1) {
            return self.s.m.bin(c, Bin::Mul, a, a);
        }
        let ka = self.s.m.f32_bits(a);
        let kb = self.s.m.f32_bits(b);
        // `±0 * anything = +0` (even `Inf` or `NaN`).
        if ka.is_some_and(|bits| bits & 0x7FFF_FFFF == 0)
            || kb.is_some_and(|bits| bits & 0x7FFF_FFFF == 0)
        {
            return self.s.m.f32(0);
        }
        // When both operands are normal finite non-zero constants, neither can be
        // zero (even under FTZ), so plain `fmul` is exact (preserving `-0.0`
        // underflow sign).
        // When one operand is a normal finite non-zero constant, `OEQ(K, 0.0)` is
        // unconditionally false, so test only the other operand (`dyn_v`) for zero
        // and emit `select(OEQ(dyn_v, 0.0), +0.0, fmul(a, b))`. This saves one
        // `OEQ` and one `Or` vs the generic path while keeping plain `fmul(a, b)`
        // (preserving `-0.0` underflow sign, `NaN`, and `±Inf`).
        let is_normal = |bits: u32| f32::from_bits(bits).is_normal();
        let a_norm = ka.is_some_and(is_normal);
        let b_norm = kb.is_some_and(is_normal);
        let m = self.s.m.bin(c, Bin::Mul, a, b);
        if a_norm && b_norm {
            return m;
        }
        let zero = self.s.m.f32(0);
        if a_norm || b_norm {
            let dyn_v = if a_norm { b } else { a };
            let dz = self.s.m.cmp(c, pred::OEQ, dyn_v, zero);
            return self.s.m.select(c, dz, zero, m);
        }
        let az = self.s.m.cmp(c, pred::OEQ, a, zero);
        let bz = self.s.m.cmp(c, pred::OEQ, b, zero);
        let z = self.s.m.bin(c, Bin::Or, az, bz);
        self.s.m.select(c, z, zero, m)
    }

    // ---- lane booleans ----

    /// The code of lane boolean `b` in DXIL block `at`, made from its form in
    /// [`Reordered`] (where a nested guard is its parent's and one atom more), or as
    /// the structurisation has it once that table is full.
    fn boolean(&mut self, b: Bool, at: usize) -> Result<V, Why> {
        let st = self.x.st;
        match self.reordered.import(&st.bools, b) {
            Some(r) => self.lowered(r, true, at),
            None => self.lowered(b, false, at),
        }
    }

    /// The code of `b`, a node of [`Self::reordered`] (`reordered`) or of the
    /// structurisation's table, node by node: a node's code is made once per block.
    fn lowered(&mut self, b: Bool, reordered: bool, at: usize) -> Result<V, Why> {
        if b == Bool::TRUE || b == Bool::FALSE {
            return Ok(self.s.m.bool(b == Bool::TRUE));
        }
        if let Some(&v) = self.bools.get(&(at, reordered, b)) {
            return Ok(v);
        }
        let node = if reordered {
            self.reordered.node(b)
        } else {
            self.x.st.bools.node(b)
        };
        let (atom, lo, hi) = node.expect("not a constant");
        let a = self.atom(atom, at)?;
        let m = &mut self.s.m;
        let v = match (lo, hi) {
            (Bool::FALSE, Bool::TRUE) => a,
            (Bool::TRUE, Bool::FALSE) => {
                let t = m.bool(true);
                m.bin(at, Bin::Xor, a, t)
            }
            (Bool::FALSE, h) => {
                let h = self.lowered(h, reordered, at)?;
                self.s.m.bin(at, Bin::And, a, h)
            }
            (l, Bool::TRUE) => {
                let l = self.lowered(l, reordered, at)?;
                self.s.m.bin(at, Bin::Or, a, l)
            }
            (l, h) => {
                let l = self.lowered(l, reordered, at)?;
                let h = self.lowered(h, reordered, at)?;
                self.s.m.select(at, a, h, l)
            }
        };
        self.bools.insert((at, reordered, b), v);
        Ok(v)
    }

    fn atom(&mut self, atom: Atom, at: usize) -> Result<V, Why> {
        match atom {
            Atom::Lane(v) => self.lane_bits.get(&v).copied().ok_or_else(|| {
                self.lane_fail
                    .get(&v)
                    .copied()
                    .unwrap_or("a lane mask from a carry")
            }),
            Atom::Uniform(v) => match self.get(v)? {
                Val::Bit(x) => Ok(x),
                Val::I32(x) => {
                    let z = self.s.m.i32(0);
                    Ok(self.s.m.cmp(at, pred::NE, x, z))
                }
                Val::Missing(w) => Err(w),
            },
            Atom::Phi(id) => {
                if let Some(&v) = self.mask_phis.get(&id) {
                    return Ok(v);
                }
                let &(b, i) = self
                    .phi_at
                    .get(&id)
                    .ok_or("a lane-mask join without a phi")?;
                let blk = self.block[b].ok_or("an unreachable join")?;
                let v = self.s.m.phi(blk, self.s.t.i1);
                self.mask_phis.insert(id, v);
                self.pending_masks.push((v, b, i));
                Ok(v)
            }
            // shortcut: "some lane of the quad is set" is taken as true: the
            // lanes it adds only feed derivatives, and exports keep their own
            // masks. Wrong if such a section had a side effect.
            Atom::Quad(_) => Ok(self.s.m.bool(true)),
            Atom::QuadLive(v) => self.quad_live(v),
            // With console lanes, a mask held as a number is the console's:
            // the lane tests its own bit, lanes 32-63 in the high dword the
            // use reads. A dword with no number refuses the program.
            Atom::Opaque(lo, hi) if self.console_lanes => {
                let word = |l: &mut Self, v: Value| match l.get(v)? {
                    Val::I32(x) => Ok(x),
                    _ => Err("an opaque lane mask"),
                };
                let lo = word(self, lo)?;
                let hi = if self.x.native.wave64 { Some(word(self, hi)?) } else { None };
                Ok(self.lane_bit(at, lo, hi))
            }
            Atom::Constant(k) if self.console_lanes => {
                let lo = self.s.m.i32(k as u32);
                let hi = self.s.m.i32((k >> 32) as u32);
                Ok(self.lane_bit(at, lo, Some(hi)))
            }
            Atom::Opaque(..) => Err("an opaque lane mask"),
            Atom::Constant(_) => Err("a constant lane mask"),
        }
    }

    /// A console wave64 program in host waves of 32: the first console thread of this host wave
    /// (0, 32, 64, ...). A GPU need not give a host wave consecutive thread indices (NVIDIA's
    /// 8 x 8 groups), so each wave takes the next 32 from an LDS counter instead: every thread
    /// zeroes it, the group meets, each wave's first lane adds 32 and the wave takes what it
    /// found. Branch-free, in the entry block, which every thread runs.
    fn wave_base(&mut self) -> Option<V> {
        let slot = self.halves?;
        if let Some(v) = self.wave_base {
            return Some(v);
        }
        let (e, i32t) = (self.s.entry, self.s.t.i32);
        let lds = self.s.lds();
        let k = self.s.m.i32(slot);
        let ptr = self.s.m.element(e, lds, k);
        let zero = self.s.m.i32(0);
        self.s.m.store(e, ptr, zero);
        self.group_sync(e);
        let lane = self.s.op(e, "waveGetLaneIndex", Attr::ReadOnly, i32t, 111, &[]);
        let first = self.s.m.cmp(e, pred::EQ, lane, zero);
        let k32 = self.s.m.i32(32);
        let add = self.s.m.select(e, first, k32, zero);
        let ptr = self.s.m.element(e, lds, k);
        let old = self.s.m.atomic(e, Rmw::Add, ptr, add);
        let base = self.s.op(e, "waveReadLaneFirst.i32", Attr::NoUnwind, i32t, 118, &[old]);
        self.s.flags |= flags::WAVE_OPS;
        self.wave_base = Some(base);
        Some(base)
    }

    /// The console thread index of this thread in the group: `wave_base` plus the host lane
    /// (host waves of 32), else the wave's first thread index rounded down plus the lane.
    fn console_thread(&mut self) -> V {
        let (e, i32t) = (self.s.entry, self.s.t.i32);
        let lane = self.s.op(e, "waveGetLaneIndex", Attr::ReadOnly, i32t, 111, &[]);
        if let Some(base) = self.wave_base() {
            return self.s.m.bin(e, Bin::Add, base, lane);
        }
        let flat = self.s.op(e, "flattenedThreadIdInGroup.i32", Attr::ReadNone, i32t, 96, &[]);
        let first = self.s.op(e, "waveReadLaneFirst.i32", Attr::NoUnwind, i32t, 118, &[flat]);
        let wave = self.s.wave_size.unwrap_or(32);
        let mask = self.s.m.i32(!(wave - 1));
        let base = self.s.m.bin(e, Bin::And, first, mask);
        self.s.m.bin(e, Bin::Add, base, lane)
    }

    /// This thread's console lane (0..63): its relabelled thread index (`thread_id`), whose host
    /// wave holds a 32-aligned run of console lanes. Without `exchange`: the host lane.
    fn console_lane(&mut self) -> V {
        if self.exchange.is_none() {
            return self.lane_index();
        }
        if let Some(v) = self.clane {
            return v;
        }
        let (e, i32t) = (self.s.entry, self.s.t.i32);
        let f = self.console_thread();
        let _ = i32t;
        let k63 = self.s.m.i32(63);
        let cl = self.s.m.bin(e, Bin::And, f, k63);
        self.s.flags |= flags::WAVE_OPS;
        self.clane = Some(cl);
        cl
    }

    /// A group barrier with an LDS fence in `block`.
    fn group_sync(&mut self, block: usize) {
        self.meets.push(self.ir_block(block));
        let mode = self.s.m.i32(MEETING_MODE);
        let void = self.s.t.void;
        self.s.op(block, "barrier", Attr::NoDuplicate, void, 80, &[mode]);
    }

    /// The IR block whose lowering made DXIL block `block`: the block being lowered, or an
    /// earlier one whose last DXIL block it is (a mask exchanged where it was written).
    fn ir_block(&self, block: usize) -> usize {
        if block == self.cur {
            return self.cur_ir;
        }
        (0..self.tail.len())
            .find(|&b| self.tail[b] == Some(block) || self.block[b] == Some(block))
            .unwrap_or(self.cur_ir)
    }

    /// `exchange`: each host wave gives `mine` (the same in all its lanes) for its half; both get
    /// (lower half's, upper half's). A group with no upper half gets 0 for it.
    fn exchange_halves(&mut self, at: usize, mine: V) -> (V, V) {
        self.exchange_halves_batch(at, &[mine])[0]
    }

    /// `exchange`: batched version of [`Self::exchange_halves`]. Exchanges all
    /// `mines` (each uniform across the 32-lane host wave) in chunks of up to
    /// `self.exchange_width`, reducing `2N` group barriers to
    /// `2 * ceil(N / self.exchange_width)`.
    fn exchange_halves_batch(&mut self, at: usize, mines: &[V]) -> Vec<(V, V)> {
        if mines.is_empty() {
            return Vec::new();
        }
        let Some((slot, small)) = self.exchange.as_ref().map(|(a, b, _)| (*a, *b)) else {
            let z = self.s.m.i32(0);
            return mines.iter().map(|&m| (m, z)).collect();
        };
        if small {
            let z = self.s.m.i32(0);
            return mines.iter().map(|&m| (m, z)).collect();
        }
        if self.local {
            // each host wave on its own: its half holds `mine`, the other nothing
            let cl = self.console_lane();
            let (k32, z) = (self.s.m.i32(32), self.s.m.i32(0));
            let upper = self.s.m.cmp(at, pred::IUGE, cl, k32);
            return mines
                .iter()
                .map(|&mine| {
                    let lo = self.s.m.select(at, upper, z, mine);
                    let hi = self.s.m.select(at, upper, mine, z);
                    (lo, hi)
                })
                .collect();
        }
        // the `2 * exchange_width` dwords of this thread's console wave
        let pair = self.exchange_pair(slot);
        let cl = self.console_lane();
        let five = self.s.m.i32(5);
        let half = self.s.m.bin(at, Bin::LShr, cl, five);
        let store_base = self.s.m.bin(at, Bin::Add, pair, half);
        let lds = self.s.lds();
        let width = self.exchange_width.max(1) as usize;
        let mut out = Vec::with_capacity(mines.len());
        for chunk in mines.chunks(width) {
            for (k, &mine) in chunk.iter().enumerate() {
                let index = if k == 0 {
                    store_base
                } else {
                    let off = self.s.m.i32((2 * k) as u32);
                    self.s.m.bin(at, Bin::Add, store_base, off)
                };
                let ptr = self.s.m.element(at, lds, index);
                self.s.m.store(at, ptr, mine);
            }
            self.group_sync(at);
            for k in 0..chunk.len() {
                let base_k = if k == 0 {
                    pair
                } else {
                    let off = self.s.m.i32((2 * k) as u32);
                    self.s.m.bin(at, Bin::Add, pair, off)
                };
                let one = self.s.m.i32(1);
                let k1 = self.s.m.bin(at, Bin::Add, base_k, one);
                let p0 = self.s.m.element(at, lds, base_k);
                let p1 = self.s.m.element(at, lds, k1);
                let lo = self.s.m.load(at, p0);
                let hi = self.s.m.load(at, p1);
                out.push((lo, hi));
            }
            // the slots are written again only after every thread read them
            self.group_sync(at);
        }
        out
    }

    /// The first of the `2 * exchange_width` exchange dwords of this thread's
    /// console wave (made in the entry block): a group of several console waves
    /// has a slice for each.
    fn exchange_pair(&mut self, slot: u32) -> V {
        if let Some(v) = self.pair {
            return v;
        }
        let e = self.s.entry;
        let thread = self.console_thread();
        let six = self.s.m.i32(6);
        let wave = self.s.m.bin(e, Bin::LShr, thread, six);
        let offset = if self.exchange_width <= 1 {
            let one = self.s.m.i32(1);
            self.s.m.bin(e, Bin::Shl, wave, one)
        } else {
            let stride = self.s.m.i32(2 * self.exchange_width);
            self.s.m.bin(e, Bin::Mul, wave, stride)
        };
        let base = self.s.m.i32(slot);
        let v = self.s.m.bin(e, Bin::Add, base, offset);
        self.pair = Some(v);
        v
    }

    /// The console's decision of the branch closing IR block `b`, which the wave takes
    /// together ([`Structured::wide`]): `when` is the lane's own bit, and the branch is taken
    /// when some lane's `when` holds (`execnz`, `vccnz`, SCC of a mask operation set) or
    /// when every lane's does (`execz`, `vccz`, that SCC clear), [`Structured::wave_any`].
    /// Each host wave asks its lanes and the halves exchange the answers, so both go the
    /// same way and can meet again inside the branch.
    /// SCC of a mask operation as data ([`Structured::scc_some`]): whether some lane of the
    /// console wave has its bit of the result, asked where the operation stands. The lanes
    /// that are elsewhere have no bit (the result is ANDed with EXEC or is EXEC), so with
    /// the console's waves the host wave's answer is the console's; two host waves of 32
    /// exchange theirs, which needs every lane there.
    fn scc_some(&mut self, scc: Value) -> Result<V, Why> {
        let &m = self.x.st.scc_some.get(&scc).ok_or(LANE_MASK)?;
        // (not for a console wave cut into host waves that do not exchange)
        if !self.console_lanes || self.local || self.exchange.is_none() && self.halves.is_some() {
            return Err(LANE_MASK);
        }
        let made = self.def_block.get(&scc).copied();
        let at = match made {
            None => self.s.entry,
            Some(b) if b == self.cur_ir => self.cur,
            Some(b) => self.tail[b].ok_or("a lane mask written after its use")?,
        };
        let bit = self.boolean(m, at)?;
        let (i1t, i32t) = (self.s.t.i1, self.s.t.i32);
        let some = self.s.op(at, "waveAnyTrue", Attr::NoUnwind, i1t, 113, &[bit]);
        self.s.flags |= flags::WAVE_OPS;
        if !self.exchange.as_ref().is_some_and(|e| !e.1) {
            return Ok(some);
        }
        if !made.is_none_or(|b| self.all_lanes(b)) {
            need(made.unwrap_or(0));
            return Err("a lane mask exchanged where not every lane runs");
        }
        let some = self.s.m.cast(at, Cast::ZExt, some, i32t);
        let (lo, hi) = self.exchange_halves(at, some);
        let both = self.s.m.bin(at, Bin::Or, lo, hi);
        let z = self.s.m.i32(0);
        Ok(self.s.m.cmp(at, pred::NE, both, z))
    }

    fn wave_wide(&mut self, b: usize, when: Bool) -> Result<V, Why> {
        const WHY: Why = "a wave-wide branch where not every lane runs";
        let any = self.x.st.wave_any.get(b).copied().flatten().ok_or("a wave-wide branch on a scalar condition")?;
        if self.exchange.is_none() && self.halves.is_none() && self.console_lanes && self.mask_data == MaskData::Console {
            // The host's waves are the console's: the wave's own answer. The lanes that are
            // elsewhere have no bit set, as on the console, so "some lane" needs no one but
            // the lanes here, and "every lane's bit is clear" is true of the others anyway.
            let c = self.cur;
            let mine = self.boolean(when, c)?;
            let i1t = self.s.t.i1;
            self.s.flags |= flags::WAVE_OPS;
            let (name, code) = if any { ("waveAnyTrue", 113) } else { ("waveAllTrue", 114) };
            return Ok(self.s.op(c, name, Attr::NoUnwind, i1t, code, &[mine]));
        }
        if self.local || !self.exchange.as_ref().is_some_and(|e| !e.1) {
            return Err(WHY);
        }
        if !self.all_lanes(b) {
            need(b);
            return Err(WHY);
        }
        let c = self.cur;
        let mine = self.boolean(when, c)?;
        // what the halves exchange is "some lane speaks against" either way (for `any`:
        // some lane's `when` holds; else: some lane's does not), so a half with no lane says
        // nothing
        let set = if any {
            mine
        } else {
            let t = self.s.m.bool(true);
            self.s.m.bin(c, Bin::Xor, mine, t)
        };
        let (i1t, i32t) = (self.s.t.i1, self.s.t.i32);
        let some = self.s.op(c, "waveAnyTrue", Attr::NoUnwind, i1t, 113, &[set]);
        self.s.flags |= flags::WAVE_OPS;
        let some = self.s.m.cast(c, Cast::ZExt, some, i32t);
        let (lo, hi) = self.exchange_halves(c, some);
        let c = self.cur;
        let both = self.s.m.bin(c, Bin::Or, lo, hi);
        let z = self.s.m.i32(0);
        Ok(self.s.m.cmp(c, if any { pred::NE } else { pred::EQ }, both, z))
    }

    /// Whether every lane runs IR block `b` (always true without `exchange`).
    fn all_lanes(&self, b: usize) -> bool {
        self.exchange.as_ref().is_none_or(|(_, _, all)| all.get(b).copied().unwrap_or(false))
    }

    /// This lane's bit of the mask `lo`, `hi` (wave64), by its console lane: with a console
    /// wave cut into host waves of 32 (`halves`), a host wave's lanes are 32 of the console's
    /// (`console_thread`), not 0..31.
    fn lane_bit(&mut self, at: usize, lo: V, hi: Option<V>) -> V {
        self.s.flags |= flags::WAVE_OPS;
        let lane = if self.exchange.is_some() {
            self.console_lane()
        } else if self.halves.is_some() {
            let f = self.console_thread();
            let k63 = self.s.m.i32(63);
            self.s.m.bin(self.s.entry, Bin::And, f, k63)
        } else {
            self.s.op(at, "waveGetLaneIndex", Attr::ReadOnly, self.s.t.i32, 111, &[])
        };
        let (k31, k32, one, z) = (
            self.s.m.i32(31),
            self.s.m.i32(32),
            self.s.m.i32(1),
            self.s.m.i32(0),
        );
        let word = match hi {
            Some(hi) => {
                let low = self.s.m.cmp(at, pred::IULT, lane, k32);
                self.s.m.select(at, low, lo, hi)
            }
            None => lo,
        };
        let sh = self.s.m.bin(at, Bin::And, lane, k31);
        let t = self.s.m.bin(at, Bin::LShr, word, sh);
        let t = self.s.m.bin(at, Bin::And, t, one);
        self.s.m.cmp(at, pred::NE, t, z)
    }

    fn guard(&mut self, b: usize, i: usize) -> Result<Option<V>, Why> {
        if self.unguarded {
            return Ok(None);
        }
        let g = match self.x.st.guards[b][i] {
            None => None,
            Some(g) => Some(self.boolean(g, self.cur)?),
        };
        // Behind a branch a stripped form left out, a lane that was not in EXEC there
        // writes and stores nothing, whatever the guard says: no instruction of the region
        // runs such a lane on the console (`settle_left`), and here it may have come by a
        // way (`ir::ways`, the scalars of a wave that skipped its loads) that the guard's
        // path conditions do not describe.
        let Some(Gone { stays, .. }) = self.gone(b)? else {
            return Ok(g);
        };
        let Some(g) = g else { return Ok(Some(stays)) };
        if let Some(&both) = self.live_guards.get(&(self.cur, g)) {
            return Ok(Some(both));
        }
        let both = self.s.m.bin(self.cur, Bin::And, g, stays);
        self.live_guards.insert((self.cur, g), both);
        Ok(Some(both))
    }

    /// Whether this thread's wave is gone in IR block `b`, and its lane ([`Gone`]): `None`
    /// where no branch left out by a stripped form lies before `b` ([`crate::ir::left`]).
    ///
    /// The console's wave takes such a branch when none of its lanes is left in EXEC and
    /// then runs nothing of the region behind it. Here every lane goes on, so that the
    /// group's barriers in the region are reached by all of its threads; and what the
    /// console does not run must not happen. At an early-out a gone wave ends where every
    /// lane of its host wave stands at the branch together ([`Gone::ended`]). Else it walks
    /// the region inert: its memory loads are skipped ([`Span`]), its writes and stores
    /// are held off lane by lane ([`Self::guard`]), and its loops are left at their next
    /// test ([`Self::exit`]). The wave's scalars are then not the console's (the loads give
    /// zero), which nothing sees: no instruction of the region runs a lane that was not in
    /// EXEC at the branch, and none after it reads a scalar the region wrote
    /// ([`Self::settle_left`], `ir::without_skips`).
    ///
    /// Who answers "no lane is left":
    /// - the host wave, by a ballot of its lanes, where the region holds no meeting of the
    ///   group. Nothing the wave does or leaves undone there reaches another wave, and its
    ///   own lanes are all masked, so it may go its own way through the region whether or
    ///   not the other half of its console wave has lanes.
    /// - where the region holds a meeting (an exchange between the halves of a console
    ///   wave, a barrier before an LDS access, the title's own barrier), each host wave puts
    ///   its ballot in its dword of group memory, the group meets, and every thread reads
    ///   back; the group meets again before the dwords are written anew. In a group of one
    ///   console wave that answer is the console's own test. In a group of several, each
    ///   console wave reads its own two dwords where it ends at the branch (the threads that
    ///   have not ended meet without it, as on the console) or where every meeting of the
    ///   region lies on every way through it and in none of its loops (an inert wave meets
    ///   as often as a live one); elsewhere every thread reads all of them, and a console
    ///   wave with no lane left walks the region as before while another wave of its group
    ///   has one: that case is not exact.
    ///
    /// A branch nested in the region of another is gone where its own answer says so or
    /// the outer one's did.
    fn gone(&mut self, b: usize) -> Result<Option<Gone>, Why> {
        let Some(k) = self.inner.get(b).copied().flatten() else {
            return Ok(None);
        };
        self.gone_site(k)
    }

    /// [`Self::gone`] behind branch `k` of `left`.
    fn gone_site(&mut self, k: usize) -> Result<Option<Gone>, Why> {
        if let Some(&r) = self.gone.get(&k) {
            return Ok(Some(r));
        }
        let site = self.left[k].block;
        let around = self.gone(site)?;
        let at = self.tail[site].ok_or("a branch left out that is lowered after its region")?;
        let &left = self.x.st.left.get(&site).ok_or("a branch left out without its lane mask")?;
        let mut leaves = self.boolean(left, at)?;
        if let Some(around) = around {
            leaves = self.s.m.bin(at, Bin::Or, leaves, around.leaves);
        }
        let t = self.s.m.bool(true);
        let stays = self.s.m.bin(at, Bin::Xor, leaves, t);
        let i1t = self.s.t.i1;
        let mut some = self.s.op(at, "waveAnyTrue", Attr::NoUnwind, i1t, 113, &[stays]);
        self.s.flags |= flags::WAVE_OPS;
        // At an early-out a gone wave ends, as the console's does, and walks nothing of the
        // region. Every lane of the host wave must be at the branch together for its answer
        // to speak for all of them. (A branch whose block closes a loop keeps its iteration
        // test: no end there.)
        let whole = self.every.as_ref().is_some_and(|e| e[site]);
        let ends = self.left[k].ends
            && whole
            && !self.s.pixel
            && matches!(self.s.m.term(at), Some(Term::Br(_)));
        let wave_bits = self.s.wave_size.unwrap_or(32);
        let group = self.s.threads.map_or(0, |t| t.iter().product::<u32>());
        // Each console wave answers for itself (its two host waves' dwords) where its
        // going differs from the group's in nothing another wave meets: it ends there,
        // or the region's meetings are on every way through it ([`Self::settle_left`]).
        // Else every host wave of the group answers together.
        // On a 64-lane host wave, `some` already covers the entire console wave, so no
        // LDS round-trip is needed when `console` holds.
        let console = group > 64 && group.is_multiple_of(64) && (ends || self.wavewise.contains(&site));
        if self.ask.contains(&site)
            && let Some((slot, per_wave)) = self.gone_slot
            && !(per_wave && wave_bits == 64 && console)
        {
            if !whole {
                need(site);
                return Err("a branch left out before a meeting where not every lane runs");
            }
            let i32t = self.s.t.i32;
            let lds = self.s.lds();
            let mine = self.s.m.cast(at, Cast::ZExt, some, i32t);
            let z = self.s.m.i32(0);
            let all = if per_wave {
                let own = match self.gone_own {
                    Some(v) => v,
                    None => {
                        // (host waves of `wave_bits` hold threads `wave_bits*k..` of the group)
                        let e = self.s.entry;
                        let thread = self.console_thread();
                        let shift = self.s.m.i32(wave_bits.trailing_zeros());
                        let wave = self.s.m.bin(e, Bin::LShr, thread, shift);
                        let base = self.s.m.i32(slot);
                        let v = self.s.m.bin(e, Bin::Add, base, wave);
                        self.gone_own = Some(v);
                        v
                    }
                };
                let ptr = self.s.m.element(at, lds, own);
                self.s.m.store(at, ptr, mine);
                self.group_sync(at);
                let mut all = z;
                if console {
                    // (the console wave's host waves are 2c and 2c + 1)
                    let base = self.s.m.i32(slot);
                    let wave = self.s.m.bin(at, Bin::Sub, own, base);
                    let one = self.s.m.i32(1);
                    let other = self.s.m.bin(at, Bin::Xor, wave, one);
                    let other = self.s.m.bin(at, Bin::Add, base, other);
                    for k in [own, other] {
                        let ptr = self.s.m.element(at, lds, k);
                        let x = self.s.m.load(at, ptr);
                        all = self.s.m.bin(at, Bin::Or, all, x);
                    }
                } else {
                    for w in 0..(group / wave_bits) {
                        let k = self.s.m.i32(slot + w);
                        let ptr = self.s.m.element(at, lds, k);
                        let x = self.s.m.load(at, ptr);
                        all = self.s.m.bin(at, Bin::Or, all, x);
                    }
                }
                // the dwords are written again only after every thread read them
                self.group_sync(at);
                all
            } else {
                // Non-wave-aligned group size: hardware/Vulkan cannot guarantee full,
                // wave-aligned subgroups or an exact subgroup count, so reduce across the
                // group through one shared LDS dword with atomics instead of indexing by wave.
                let k = self.s.m.i32(slot);
                let ptr = self.s.m.element(at, lds, k);
                self.s.m.atomic(at, Rmw::And, ptr, z);
                self.group_sync(at);
                self.s.m.atomic(at, Rmw::Or, ptr, mine);
                self.group_sync(at);
                let all = self.s.m.load(at, ptr);
                // the dword is cleared again only after every thread read it
                self.group_sync(at);
                all
            };
            some = self.s.m.cmp(at, pred::NE, all, z);
        }
        let mut gone = self.s.m.bin(at, Bin::Xor, some, t);
        // A wave gone at a branch around this one is gone here, whoever answered there.
        if let Some(around) = around
            && !around.ended
        {
            gone = self.s.m.bin(at, Bin::Or, gone, around.gone);
        }
        let live = self.s.m.bin(at, Bin::Xor, gone, t);
        // The end: it misses no meeting where the host wave answered (its region holds
        // none, and an early-out's region runs to the end of the program), where the group
        // did (every thread of the group ends) or where a console wave did (the threads of
        // the group that have not ended meet without it, as on the console).
        if ends && let Some(Term::Br(next)) = self.s.m.term(at) {
            let end = self.s.m.new_block();
            self.s.m.terminate(end, Term::Ret);
            self.s.m.terminate(at, Term::CondBr(gone, end, next));
            let f = self.s.m.bool(false);
            let r = Gone { gone: f, live: t, leaves, stays, ended: true };
            self.gone.insert(k, r);
            return Ok(Some(r));
        }
        let r = Gone { gone, live, leaves, stays, ended: false };
        self.gone.insert(k, r);
        Ok(Some(r))
    }

    /// Opens a [`Span`] at the current block unless one is open: `live` is "the wave is
    /// not gone".
    fn open_span(&mut self, live: V) {
        if self.span.is_some() {
            return;
        }
        let (then, join) = (self.s.m.new_block(), self.s.m.new_block());
        self.s.m.terminate(self.cur, Term::CondBr(live, then, join));
        self.span = Some(Span { head: self.cur, join, written: Vec::new() });
        self.cur = then;
    }

    /// Ends the open [`Span`], if any: what its loads wrote is, from here on, what they
    /// loaded or what a wave that skipped them holds.
    fn close_span(&mut self) {
        let Some(span) = self.span.take() else { return };
        let tail = self.cur;
        self.s.m.terminate(tail, Term::Br(span.join));
        self.cur = span.join;
        for (v, other) in span.written {
            let inside = match self.vals.get(&v) {
                Some(&Val::I32(x)) | Some(&Val::Bit(x)) => x,
                _ => continue,
            };
            let ty = self.s.m.type_of(inside);
            let phi = self.s.m.phi(span.join, ty);
            self.s.m.set_phi(phi, vec![(inside, tail), (other, span.head)]);
            let val = match self.vals[&v] {
                Val::Bit(_) => Val::Bit(phi),
                _ => Val::I32(phi),
            };
            self.vals.insert(v, val);
            // (a float made of it inside the span is not there on the other way)
            self.floats.remove(&v);
        }
    }

    /// One memory load behind [`Self::gone`], lowered by `lower` inside the open [`Span`].
    fn spanned(
        &mut self,
        inst: &Inst,
        live: V,
        lower: impl FnOnce(&mut Self) -> Result<(), Why>,
    ) -> Result<(), Why> {
        self.open_span(live);
        // What a wave that skips the load holds in each register it writes.
        let mut others = Vec::new();
        for &(reg, new) in &inst.writes {
            let old = match reg {
                Reg::V(_) => inst.read(reg),
                _ => None,
            };
            let span = self.span.as_ref().expect("open");
            let kept = old.and_then(|old| {
                span.written.iter().find(|w| w.0 == old).map(|w| w.1).or(match self.vals.get(&old) {
                    Some(&Val::I32(x)) => Some(x),
                    _ => None,
                })
            });
            others.push((new, reg, kept));
        }
        let meets = self.meets.len();
        let r = lower(self);
        if self.meets.len() != meets {
            return Err("a meeting inside a load that a wave with no lane left skips");
        }
        for (new, reg, kept) in others {
            let other = match (self.vals.get(&new), reg) {
                (Some(Val::Bit(_)), _) => self.s.m.bool(false),
                (Some(Val::I32(_)), _) => kept.unwrap_or_else(|| self.s.m.i32(0)),
                _ => continue,
            };
            if let Some(span) = self.span.as_mut() {
                span.written.push((new, other));
            }
        }
        r
    }

    /// After lowering: the branches left out by a stripped form whose answer the lowering
    /// used and took from the host wave alone, though the region behind them holds a
    /// meeting of the group ([`Self::gone`]). They are lowered again with the group's
    /// answer; a branch whose region the argument of `gone` does not cover stops the form.
    fn settle_left(&mut self) -> Result<(), Stop> {
        if self.left.is_empty() {
            return Ok(());
        }
        let p = self.x.p;
        let offset = |b: usize| p.blocks[b].insts.last().map_or(p.blocks[b].offset, |i| i.machine.offset);
        for site in &self.left {
            // No lane wakes in the region that was not in EXEC at the branch (what a
            // whole-wave section does to every lane is not seen outside it), and the
            // region hands on no such lane.
            let woken = self.x.st.revived.iter().any(|&(x, i)| {
                site.region[x]
                    && !self.sections.get(&x).is_some_and(|s| s.iter().any(|(start, sec)| i >= *start && i < sec.end))
            });
            if woken || self.x.st.leaks.contains(&site.block) {
                return Err(unsupported(offset(site.block), "a branch left out whose region wakes lanes it had masked"));
            }
        }
        let mut more: Vec<usize> = Vec::new();
        loop {
            let before = more.len();
            for (k, site) in self.left.iter().enumerate() {
                if !self.gone.contains_key(&k) || self.ask.contains(&site.block) || more.contains(&site.block) {
                    continue;
                }
                // (a branch that will ask the group meets it where it stands)
                let meets = self.meets.iter().chain(&more).any(|&m| site.region[m]);
                if meets {
                    more.push(site.block);
                }
            }
            if more.len() == before {
                break;
            }
        }
        // Lanes left loops on their own behind a branch whose region holds a meeting they
        // might then miss, or reach more than once: again, with the wave.
        let held: Vec<usize> = (0..self.left.len())
            .filter(|&k| self.gone.contains_key(&k) && self.alone(k) && !self.steady(k, &more))
            .map(|k| self.left[k].block)
            .collect();
        if !more.is_empty() || !held.is_empty() {
            return Err(Stop::Ask(more, held, Vec::new()));
        }
        // Branches that ask the group where each console wave may answer for itself: every
        // meeting of the region (its own included) lies on every way through it and in
        // none of its loops, so a console wave gone there, walking the region inert by the
        // ways of its own registers, meets the group as often as one that is not.
        let group = self.s.threads.map_or(0, |t| t.iter().product::<u32>());
        let own: Vec<usize> = (0..self.left.len())
            .filter(|&k| {
                let site = self.left[k].block;
                group > 64
                    && group.is_multiple_of(64)
                    && self.gone.contains_key(&k)
                    && self.ask.contains(&site)
                    && !self.wavewise.contains(&site)
                    && self.steady(k, &[])
            })
            .map(|k| self.left[k].block)
            .collect();
        if own.is_empty() { Ok(()) } else { Err(Stop::Ask(Vec::new(), Vec::new(), own)) }
    }

    /// Whether a lane that was out of EXEC at branch `k` of `left` takes the ways out of
    /// the region's loops on its own ([`Self::exit`]), rather than with its wave when the
    /// wave is gone: where the program has no cross-lane code (no ballot or lane read
    /// could count the lane in by a mask evaluated on the way it took) and every meeting
    /// in the region is passed exactly once whatever the way ([`Self::steady`]).
    fn alone(&self, k: usize) -> bool {
        !self.console_lanes && !self.together.contains(&self.left[k].block)
    }

    /// Whether every meeting in the region of branch `k` of `left` (those the lowering made,
    /// and those the branches of `more` will make where they stand) lies on every way
    /// through the region and in none of its loops.
    fn steady(&self, k: usize, more: &[usize]) -> bool {
        let p = self.x.p;
        let n = p.blocks.len();
        let site = &self.left[k];
        let Exit::Jump(first) = p.blocks[site.block].exit else {
            return false;
        };
        let meets: Vec<usize> = self.meets.iter().chain(more).copied().filter(|&m| site.region[m]).collect();
        meets.iter().all(|&m| {
            // in a loop of the region: the meeting's block reaches itself
            let mut seen = vec![false; n];
            let mut stack = p.blocks[m].exit.successors();
            while let Some(x) = stack.pop() {
                if x == m {
                    return false;
                }
                if seen[x] || !site.region[x] {
                    continue;
                }
                seen[x] = true;
                stack.extend(p.blocks[x].exit.successors());
            }
            // missed by some way: the region's end is reached without the block
            let mut seen = vec![false; n];
            let mut stack = vec![first];
            while let Some(x) = stack.pop() {
                if x == m || seen[x] {
                    continue;
                }
                if !site.region[x] || p.blocks[x].exit.successors().is_empty() {
                    return false;
                }
                seen[x] = true;
                stack.extend(p.blocks[x].exit.successors());
            }
            true
        })
    }

    // ---- results ----

    fn set(&mut self, v: Option<Value>, val: Val) {
        if let Some(v) = v {
            self.vals.insert(v, val);
        }
    }

    /// Writes VGPR `reg` (or the SGPR of a lane read), under `guard`.
    fn write(&mut self, inst: &Inst, reg: Reg, x: V, guard: Option<V>) {
        let x = match (Self::sdwa_dst(inst), reg) {
            (Some((sel, unused)), Reg::V(_)) => self.place_bits(inst, reg, x, sel, unused),
            _ => x,
        };
        self.write_placed(inst, reg, x, guard);
    }

    /// [`Self::write`] of a dword already placed (SDWA applied).
    fn write_placed(&mut self, inst: &Inst, reg: Reg, x: V, guard: Option<V>) {
        let Some(new) = inst.write(reg) else { return };
        // (the register's old value is the register's, not what the scalars made)
        let free = std::mem::replace(&mut self.free_on, false);
        if free && matches!(reg, Reg::V(_)) {
            self.free.insert(new, x);
        }
        let x = match (guard, reg) {
            (Some(g), Reg::V(_)) => {
                let old = self.kept(inst, reg, false);
                self.s.m.select(self.cur, g, x, old)
            }
            _ => x,
        };
        self.free_on = free;
        self.vals.insert(new, Val::I32(x));
    }

    /// What the lanes outside a guard keep in VGPR `reg`, as `inst` reads it: its value as
    /// an i32, or as an f32 (`float`); zero where it has no DXIL form (the validator
    /// refuses reads of undef).
    fn kept(&mut self, inst: &Inst, reg: Reg, float: bool) -> V {
        let o = inst.read(reg);
        let read = o.is_some_and(|o| self.read_phis.contains(&o));
        let old = match o.map(|o| if float { self.float_of(o) } else { self.i32_of(o) }) {
            Some(Ok(o)) => o,
            _ if float => self.s.m.f32(0),
            _ => self.s.m.i32(0),
        };
        // What lanes outside the guard keep is zero where it has no DXIL form, so keeping
        // a join does not make it read: an edge that brings it no value gives those lanes
        // zero either way ([`Self::live_edges`]).
        if let Some(o) = o.filter(|_| !read) {
            self.read_phis.remove(&o);
        }
        old
    }

    /// The SDWA destination selection: a byte or word, and what the other
    /// bits get (0 zeros, 1 the sign above the field, 2 the old bits).
    fn sdwa_dst(inst: &Inst) -> Option<(u8, u8)> {
        let Fields::Valu(v) = &inst.fields else {
            return None;
        };
        let s = v.sdwa?;
        (s.dst_sel < 6).then_some((s.dst_sel, s.dst_unused))
    }

    /// The low byte or word of `x` placed at `sel` in VGPR `reg`.
    fn place_bits(&mut self, inst: &Inst, reg: Reg, x: V, sel: u8, unused: u8) -> V {
        let c = self.cur;
        let (width, at) = if sel < 4 {
            (8u32, 8 * u32::from(sel))
        } else {
            (16, 16 * u32::from(sel - 4))
        };
        let left = self.s.m.i32(32 - width);
        let t = self.s.m.bin(c, Bin::Shl, x, left);
        let right = self.s.m.i32(32 - width - at);
        if unused == 1 {
            // Bits below the field shift in as zeros.
            return self.s.m.bin(c, Bin::AShr, t, right);
        }
        let field = self.s.m.bin(c, Bin::LShr, t, right);
        if unused != 2 {
            return field;
        }
        let old = match inst.read(reg).map(|o| self.i32_of(o)) {
            Some(Ok(o)) => o,
            _ => self.s.m.i32(0),
        };
        let keep = self.s.m.i32(!((((1u64 << width) - 1) as u32) << at));
        let old = self.s.m.bin(c, Bin::And, old, keep);
        self.s.m.bin(c, Bin::Or, old, field)
    }

    fn write_f(&mut self, inst: &Inst, f: V, guard: Option<V>) -> Result<(), Why> {
        let Fields::Valu(v) = &inst.fields else {
            unreachable!()
        };
        let mut f = f;
        match v.omod {
            0 => {}
            k => {
                let factor = [1.0f32, 2.0, 4.0, 0.5][usize::from(k)];
                let c = self.s.m.f32(factor.to_bits());
                f = self.s.m.bin(self.cur, Bin::Mul, f, c);
            }
        }
        if v.clamp {
            f = self.unary(7, f);
        }
        let Some(Operand::Vector { reg, .. }) = v.dst else {
            return Err("a float result outside a VGPR");
        };
        let reg = Reg::V(reg);
        match (guard, Self::sdwa_dst(inst), inst.write(reg)) {
            // The register's new value as a float too, which its float reads take as it is.
            (None, None, Some(new)) => {
                let x = self.as_int(f);
                self.write(inst, reg, x, None);
                self.floats.insert(new, f);
            }
            // Under a guard, the pick between the result and the old value is made on
            // floats, and the next float read takes it without a cast back. The bits are
            // the same as those of a pick between i32s: a bitcast is one-to-one on 32
            // bits and a select moves bits without looking at them. Its i32 form goes
            // when nothing reads it (`opt::DEAD`).
            (Some(g), None, Some(new)) => {
                // (the register's old value is the register's, not what the scalars made)
                let free = std::mem::replace(&mut self.free_on, false);
                if free {
                    let x = self.as_int(f);
                    self.free.insert(new, x);
                }
                let old = self.kept(inst, reg, true);
                let picked = self.s.m.select(self.cur, g, f, old);
                let x = self.as_int(picked);
                self.free_on = free;
                self.vals.insert(new, Val::I32(x));
                self.floats.insert(new, picked);
            }
            _ => {
                let x = self.as_int(f);
                self.write(inst, reg, x, guard);
            }
        }
        Ok(())
    }

    fn write_i(&mut self, inst: &Inst, x: V, guard: Option<V>) -> Result<(), Why> {
        let Fields::Valu(v) = &inst.fields else {
            unreachable!()
        };
        if v.clamp || v.omod != 0 {
            return Err("integer output modifiers");
        }
        match v.dst {
            Some(Operand::Vector { reg, .. }) => self.write(inst, Reg::V(reg), x, guard),
            Some(Operand::Scalar { code, .. }) => self.write(inst, Reg::S(code), x, None),
            _ => return Err("a result without a register"),
        }
        Ok(())
    }

    /// Starts code only the lanes where `guard` holds run (a store under a
    /// lane guard): returns where it started and the join block.
    fn begin_guarded(&mut self, guard: Option<V>) -> Option<(usize, usize)> {
        let g = guard?;
        let (then, join) = (self.s.m.new_block(), self.s.m.new_block());
        self.s.m.terminate(self.cur, Term::CondBr(g, then, join));
        let head = self.cur;
        self.cur = then;
        Some((head, join))
    }

    /// Ends guarded code; each (value inside, value outside) becomes a phi.
    fn end_guarded(&mut self, at: Option<(usize, usize)>, values: &[(V, V)]) -> Vec<V> {
        let Some((head, join)) = at else {
            return values.iter().map(|v| v.0).collect();
        };
        let then = self.cur;
        self.s.m.terminate(then, Term::Br(join));
        self.cur = join;
        values
            .iter()
            .map(|&(inside, outside)| {
                let ty = self.s.m.type_of(inside);
                let phi = self.s.m.phi(join, ty);
                self.s.m.set_phi(phi, vec![(inside, then), (outside, head)]);
                phi
            })
            .collect()
    }

    /// Code that depends on the lane layout: wave operations, and in compute
    /// the console's wave size (lanes are thread ids in group order there).
    /// Pixel lanes match only within a quad.
    fn cross_lane(&mut self, quad: bool) -> Result<(), Why> {
        if self.s.mesh.is_some() {
            // shortcut: no wave size for mesh shaders in SM 6.6, so host
            // lanes cannot follow the console's; emulate through group-shared
            // memory if mesh programs turn out to need these.
            return Err("a cross-lane operation in a mesh shader");
        }
        if self.s.threads.is_none() && !(quad && self.s.pixel) {
            return Err("a cross-lane operation outside compute");
        }
        debug_assert!(self.s.threads.is_none() || self.console_lanes);
        self.s.flags |= flags::WAVE_OPS;
        Ok(())
    }

    /// Component `c` of the thread id in the group. With console lanes, the
    /// thread is relabelled so that its host lane is its console lane: the
    /// flat id is the wave's first lane's, rounded down to the wave size,
    /// plus the lane index. (A bijection while each host wave holds a
    /// wave-aligned run of flat ids, as the console's waves do.)
    fn thread_id(&mut self, c: u8) -> Val {
        if !self.console_lanes && !self.s.flat_group() {
            return self.compute_id("threadIdInGroup.i32", 95, c);
        }
        let [x, y, _] = self.s.threads.expect("compute");
        let e = self.s.entry;
        let i32t = self.s.t.i32;
        if !self.console_lanes {
            // The group is declared as one row (`Shader::host_threads`): the
            // thread's place in the console's group is its flat index's.
            let f = self.s.op(e, "flattenedThreadIdInGroup.i32", Attr::ReadNone, i32t, 96, &[]);
            let (xk, yk, xy) = (self.s.m.i32(x), self.s.m.i32(y), self.s.m.i32(x * y));
            return Val::I32(match c {
                0 => self.s.m.bin(e, Bin::URem, f, xk),
                1 => {
                    let t = self.s.m.bin(e, Bin::UDiv, f, xk);
                    self.s.m.bin(e, Bin::URem, t, yk)
                }
                _ => self.s.m.bin(e, Bin::UDiv, f, xy),
            });
        }
        if self.halves.is_some() {
            let f = self.console_thread();
            self.s.flags |= flags::WAVE_OPS;
            let (xk, yk, xy) = (self.s.m.i32(x), self.s.m.i32(y), self.s.m.i32(x * y));
            return Val::I32(match c {
                0 => self.s.m.bin(e, Bin::URem, f, xk),
                1 => {
                    let t = self.s.m.bin(e, Bin::UDiv, f, xk);
                    self.s.m.bin(e, Bin::URem, t, yk)
                }
                _ => self.s.m.bin(e, Bin::UDiv, f, xy),
            });
        }
        let flat = self.s.op(
            e,
            "flattenedThreadIdInGroup.i32",
            Attr::ReadNone,
            i32t,
            96,
            &[],
        );
        let first = self.s.op(
            e,
            "waveReadLaneFirst.i32",
            Attr::NoUnwind,
            i32t,
            118,
            &[flat],
        );
        let wave = self.s.wave_size.expect("set with console lanes");
        let mask = self.s.m.i32(!(wave - 1));
        let base = self.s.m.bin(e, Bin::And, first, mask);
        let lane = self.lane_index();
        let f = self.s.m.bin(e, Bin::Add, base, lane);
        self.s.flags |= flags::WAVE_OPS;
        let (xk, yk, xy) = (self.s.m.i32(x), self.s.m.i32(y), self.s.m.i32(x * y));
        Val::I32(match c {
            0 => self.s.m.bin(e, Bin::URem, f, xk),
            1 => {
                let t = self.s.m.bin(e, Bin::UDiv, f, xk);
                self.s.m.bin(e, Bin::URem, t, yk)
            }
            _ => self.s.m.bin(e, Bin::UDiv, f, xy),
        })
    }

    /// Mesh: the counts and the primitives no lane exports. The console's
    /// counts come from one lane's allocation request, which DXIL cannot
    /// express (one call, dominating every output write).
    // shortcut: the counts are the declared maxima and each lane first culls
    // its primitive (all indices 0, zero area), so primitives past the
    // program's count are culled and vertices past it unused; this costs
    // the host the unused vertex and primitive slots. Pass the program's own
    // counts if that shows in frame time.
    fn mesh_prologue(&mut self, mut mesh: super::shader::Mesh) -> Result<(), Why> {
        let threads = self.s.threads.expect("mesh")[0];
        if mesh.topology != 2 {
            return Err("a mesh shader not drawing triangles");
        }
        if threads > 128 || mesh.max_vertices > 256 || mesh.max_primitives > 256 {
            return Err("a mesh shader beyond the host's limits");
        }
        // D3D12 caps the outputs of the declared maxima at 32 KiB. Lane n
        // writes only vertex n and primitive n, so maxima past the lanes are
        // never reached: they come down to the lane count when the outputs
        // do not fit.
        use super::container::{MESH_OUTPUT_LIMIT, mesh_output_bytes};
        let (outputs, prims) = (&self.s.outputs, &self.s.prims);
        let fits = |m: super::shader::Mesh| {
            mesh_output_bytes(outputs, prims, m.max_vertices, m.max_primitives) <= MESH_OUTPUT_LIMIT
        };
        if !self.unpruned_mesh_fits.unwrap_or_else(|| fits(mesh)) {
            mesh.max_vertices = mesh.max_vertices.min(threads);
            mesh.max_primitives = mesh.max_primitives.min(threads);
            // shortcut: outputs past the cap even at the lane count are
            // still emitted with the lower maxima (drivers take them);
            // refuse them here if one hangs.
            self.s.mesh = Some(mesh);
        }
        if self.mesh_counts.is_some() {
            // (both after the barrier that follows the request: `mesh_counts_now`)
            return Ok(());
        }
        let e = self.s.entry;
        let void = self.s.t.void;
        let (v, p) = (
            self.s.m.i32(mesh.max_vertices),
            self.s.m.i32(mesh.max_primitives),
        );
        self.s
            .op(e, "setMeshOutputCounts", Attr::NoUnwind, void, 168, &[v, p]);
        let flat = self.mesh_thread();
        let z = self.s.m.i32(0);
        // Every primitive of the declared count starts culled, also those
        // past the lanes (a count of 256 with 128 lanes): lane n culls
        // primitives n, n + lanes, ... The host draws all it was promised,
        // and one never written has whatever indices its memory held: long
        // triangles over the whole target, each pixel of them shaded.
        let passes = mesh.max_primitives.div_ceil(threads.max(1));
        for pass in 0..passes {
            let index = if pass == 0 {
                flat
            } else {
                let past = self.s.m.i32(pass * threads);
                self.s.m.bin(self.cur, Bin::Add, flat, past)
            };
            let guard = ((pass + 1) * threads > mesh.max_primitives)
                .then(|| self.s.m.cmp(self.cur, pred::IULT, index, p));
            let at = self.begin_guarded(guard);
            self.s.op(
                self.cur,
                "emitIndices",
                Attr::NoUnwind,
                void,
                169,
                &[index, z, z, z],
            );
            self.end_guarded(at, &[]);
        }
        Ok(())
    }

    /// `LARP_MESH_COUNTS=exact`: the requesting thread keeps its request (m0: vertices in
    /// bits 0-11, primitives from bit 12) and, as yet, no export of its own path.
    fn mesh_request(&mut self, inst: &Inst) -> Result<(), Why> {
        let Some((_, base)) = self.mesh_counts else {
            return Ok(());
        };
        let m0 = self.i32_of(inst.read(Reg::S(crate::ir::M0)).ok_or("M0")?)?;
        let lds = self.s.lds();
        let c = self.cur;
        let (at, flag, z) = (self.s.m.i32(base), self.s.m.i32(base + 1), self.s.m.i32(0));
        let at = self.s.m.element(c, lds, at);
        self.s.m.store(c, at, m0);
        let flag = self.s.m.element(c, lds, flag);
        self.s.m.store(c, flag, z);
        Ok(())
    }

    /// `LARP_MESH_COUNTS=exact`, after the group barrier past the request: the requested
    /// counts (within the declared maxima), and where the request's own path exported, every
    /// primitive of them culled first (that path's culled primitive, left out there).
    fn mesh_counts_now(&mut self) {
        let (Some((_, base)), Some(mesh)) = (self.mesh_counts, self.s.mesh) else {
            return;
        };
        let threads = self.s.threads.expect("mesh")[0];
        let lds = self.s.lds();
        let c = self.cur;
        let at = self.s.m.i32(base);
        let at = self.s.m.element(c, lds, at);
        let word = self.s.m.load(c, at);
        let (mask, twelve) = (self.s.m.i32(0xFFF), self.s.m.i32(12));
        let v = self.s.m.bin(c, Bin::And, word, mask);
        let p = self.s.m.bin(c, Bin::LShr, word, twelve);
        let p = self.s.m.bin(c, Bin::And, p, mask);
        let mut within = |x: V, max: u32| {
            let max = self.s.m.i32(max);
            let below = self.s.m.cmp(c, pred::IULT, x, max);
            self.s.m.select(c, below, x, max)
        };
        let (v, p) = (within(v, mesh.max_vertices), within(p, mesh.max_primitives));
        // No vertices, no primitives: the culled primitives below and the fallback for an
        // index past the vertex count name vertex 0, which a count of 0 leaves undefined.
        let z = self.s.m.i32(0);
        let none = self.s.m.cmp(c, pred::EQ, v, z);
        let p = self.s.m.select(c, none, z, p);
        let void = self.s.t.void;
        self.s
            .op(c, "setMeshOutputCounts", Attr::NoUnwind, void, 168, &[v, p]);
        self.mesh_live = Some((v, p));
        let flag = self.s.m.i32(base + 1);
        let flag = self.s.m.element(c, lds, flag);
        let flag = self.s.m.load(c, flag);
        let z = self.s.m.i32(0);
        let exported = self.s.m.cmp(c, pred::NE, flag, z);
        let flat = self.mesh_thread();
        for pass in 0..mesh.max_primitives.div_ceil(threads.max(1)) {
            let c = self.cur;
            let index = if pass == 0 {
                flat
            } else {
                let past = self.s.m.i32(pass * threads);
                self.s.m.bin(c, Bin::Add, flat, past)
            };
            let inside = self.s.m.cmp(c, pred::IULT, index, p);
            let guard = self.s.m.bin(c, Bin::And, exported, inside);
            let at = self.begin_guarded(Some(guard));
            self.s
                .op(self.cur, "emitIndices", Attr::NoUnwind, void, 169, &[index, z, z, z]);
            self.end_guarded(at, &[]);
        }
    }

    /// Mesh: the thread's index in the group, which is its vertex and
    /// primitive index.
    fn mesh_thread(&mut self) -> V {
        if let Some(f) = self.flat {
            return f;
        }
        let e = self.s.entry;
        let f = self.s.op(
            e,
            "flattenedThreadIdInGroup.i32",
            Attr::ReadNone,
            self.s.t.i32,
            96,
            &[],
        );
        self.flat = Some(f);
        f
    }

    /// The console wave size.
    fn wave(&self) -> u32 {
        if self.x.native.wave64 { 64 } else { 32 }
    }

    fn lane_index(&mut self) -> V {
        if self.s.mesh.is_some() {
            // The console's lane: mesh code reads no other lanes, so host
            // waves need not match the console's.
            let f = self.mesh_thread();
            let m = self.s.m.i32(self.wave() - 1);
            return self.s.m.bin(self.s.entry, Bin::And, f, m);
        }
        self.s.op(
            self.cur,
            "waveGetLaneIndex",
            Attr::ReadOnly,
            self.s.t.i32,
            111,
            &[],
        )
    }

    /// `x` of lane `src` (in this lane's quad) through quad reads, whose
    /// lane must be a constant.
    fn quad_pick(&mut self, x: V, src: V) -> V {
        self.s.flags |= flags::WAVE_OPS;
        let c = self.cur;
        let three = self.s.m.i32(3);
        let q = self.s.m.bin(c, Bin::And, src, three);
        let mut r = x;
        for n in 0..4 {
            let kn = self.s.m.i32(n);
            let read = self.s.op(
                c,
                "quadReadLaneAt.i32",
                Attr::NoUnwind,
                self.s.t.i32,
                122,
                &[x, kn],
            );
            let is = self.s.m.cmp(c, pred::EQ, q, kn);
            r = self.s.m.select(c, is, read, r);
        }
        r
    }

    /// A pixel program's read of `x` across its quad: the lane at quad position `p` takes `x`
    /// of quad position `pick[p]`, the same pattern in every quad. On the console a cross-lane
    /// read takes its source lane's value whether or not that lane is a helper lane; the
    /// host's quad operations read helper lanes as any other, where a wave read of a helper
    /// lane (`WaveReadLaneAt`) has no defined value. A pattern that is one lane for the
    /// whole quad is a quad read of that lane; one that is a fixed exchange (across x,
    /// across y, the diagonal) is that quad operation; any other takes, by this lane's
    /// position, its own value or that of one such exchange.
    fn quad_read(&mut self, x: V, pick: [u32; 4]) -> V {
        self.s.flags |= flags::WAVE_OPS;
        let c = self.cur;
        let i32t = self.s.t.i32;
        if pick.iter().all(|&q| q == pick[0]) {
            let k = self.s.m.i32(pick[0]);
            return self.s.op(c, "quadReadLaneAt.i32", Attr::NoUnwind, i32t, 122, &[x, k]);
        }
        // the exchange each position reads through: 0 its own lane, 1 across x, 2 across y,
        // 3 the diagonal
        let by: [u32; 4] = std::array::from_fn(|p| pick[p] ^ p as u32);
        let mut across = [None; 4];
        across[0] = Some(x);
        for &d in &by {
            if across[d as usize].is_none() {
                let op = self.s.m.i8(d as u8 - 1);
                across[d as usize] = Some(self.s.op(c, "quadOp.i32", Attr::NoUnwind, i32t, 123, &[x, op]));
            }
        }
        let read = |d: u32| across[d as usize].expect("made above");
        if by.iter().all(|&d| d == by[0]) {
            return read(by[0]);
        }
        let pos = self.quad_position();
        let mut r = read(by[0]);
        for p in 1..4u32 {
            if by[p as usize] != by[0] {
                let kp = self.s.m.i32(p);
                let is = self.s.m.cmp(c, pred::EQ, pos, kp);
                r = self.s.m.select(c, is, read(by[p as usize]), r);
            }
        }
        r
    }

    /// `x`, the value of the VGPR value `v`, in lanes 0, 1 and 2 of this lane's quad (lanes
    /// 4k..4k+3: a program with such samples keeps the console's lanes, [`implicit_derivatives`]),
    /// for a compute program's sample with derivatives.
    ///
    /// The console's sampler takes them from the registers of the quad's lanes, those outside
    /// EXEC there included, which hold what they last wrote; a host lane that is not at the
    /// read has no value to give. So the lanes are read where every lane of the host wave is:
    /// here if every lane runs this block, else where `v` was made if every lane runs that
    /// block (a lane outside EXEC here holds `v` from there, as on the console, unless what it
    /// ran since wrote that register).
    /// shortcut: where neither holds they are read here, a lane that is not here as the host
    /// gives it.
    fn quad_lanes(&mut self, v: Value, x: V) -> [V; 3] {
        self.s.flags |= flags::WAVE_OPS;
        let every = self.quad_every.get_or_insert_with(|| all_lane_blocks(self.x.st)).clone();
        let runs = |b: usize| every.as_ref().is_some_and(|e| e.get(b).copied().unwrap_or(false));
        let mut at = if runs(self.cur_ir) {
            self.cur
        } else {
            match self.def_block.get(&v) {
                // (a program input: there on entry)
                None => self.s.entry,
                Some(&d) if runs(d) => self.tail[d].unwrap_or(self.cur),
                Some(_) => self.cur,
            }
        };
        let i32t = self.s.t.i32;
        // read earlier: the value as made there (`x` may be made here of it)
        let x = if at == self.cur {
            x
        } else {
            match self.vals.get(&v) {
                Some(&Val::I32(y)) => y,
                Some(&Val::Bit(b)) => self.s.m.cast(at, Cast::ZExt, b, i32t),
                _ => {
                    at = self.cur;
                    x
                }
            }
        };
        let lane = self.s.op(at, "waveGetLaneIndex", Attr::ReadOnly, i32t, 111, &[]);
        let not3 = self.s.m.i32(!3);
        let first = self.s.m.bin(at, Bin::And, lane, not3);
        let mut r = [x; 3];
        for (k, slot) in r.iter_mut().enumerate() {
            let src = if k == 0 {
                first
            } else {
                let kk = self.s.m.i32(k as u32);
                self.s.m.bin(at, Bin::Or, first, kk)
            };
            *slot = self.s.op(at, "waveReadLaneAt.i32", Attr::NoUnwind, i32t, 117, &[x, src]);
        }
        r
    }

    /// This pixel lane's position in its quad (0 top left, 1 top right, 2 bottom left, 3
    /// bottom right): the quad lane whose lane index is this lane's, asked at the program's
    /// entry, where every lane of the quad is.
    fn quad_position(&mut self) -> V {
        if let Some(p) = self.quad_pos {
            return p;
        }
        let e = self.s.entry;
        let i32t = self.s.t.i32;
        let lane = self.s.op(e, "waveGetLaneIndex", Attr::ReadOnly, i32t, 111, &[]);
        let mut pos = self.s.m.i32(0);
        for n in 1..4 {
            let kn = self.s.m.i32(n);
            let theirs = self.s.op(e, "quadReadLaneAt.i32", Attr::NoUnwind, i32t, 122, &[lane, kn]);
            let is = self.s.m.cmp(e, pred::EQ, theirs, lane);
            pos = self.s.m.select(e, is, kn, pos);
        }
        self.quad_pos = Some(pos);
        pos
    }

    /// [`Atom::QuadLive`] of the live mask `v`: whether some lane of this lane's quad is
    /// live, the lane's condition for going on past the kill that wrote `v`.
    ///
    /// Taken at the kill's branch, in the block that writes `v`, where the lanes of a quad
    /// are there together ([`quad_blocks`]): this lane's live bit, asked of the four lanes
    /// of the quad. A host helper lane counts as not live (the console's live mask starts
    /// as EXEC before whole-quad mode, without its helpers). The lanes of a quad with a
    /// live lane go on, as in the console's whole-quad mode; those of the other quads leave
    /// there, as they are out of the console's EXEC from there on.
    ///
    /// Everywhere else it is true: a lane past the kill's branch has gone on there, so it
    /// holds, and other lanes do not ask (it stands in what the lanes past it know). Where
    /// a quad's lanes may be apart at the kill (in a per-lane branch), a lane cannot ask
    /// the others: there every lane goes on, the killed ones until the export, which
    /// discards them (approximate: the lanes of a quad without a live lane run on where the
    /// console's are out of EXEC).
    fn quad_live(&mut self, v: Value) -> Result<V, Why> {
        if let Some(&q) = self.quad_live.get(&v) {
            return Ok(q);
        }
        let t = self.s.m.bool(true);
        let at = self.def_block.get(&v).copied();
        if !self.s.pixel || at != Some(self.cur_ir) {
            return Ok(t);
        }
        let whole = self.quad_whole.get_or_insert_with(|| quad_blocks(self.x.st));
        let live = self.x.st.masks.get(&v).copied();
        let (true, Some(live)) = (whole.as_ref().is_some_and(|w| w[self.cur_ir]), live) else {
            if self.quad_live_on.insert(v) {
                LIVE_QUADS.with(|n| n.set([n.get()[0], n.get()[1] + 1]));
            }
            return Ok(t);
        };
        let c = self.cur;
        let own = self.boolean(live, c)?;
        self.s.flags |= flags::WAVE_OPS;
        let helper = self.s.op(c, "isHelperLane.i1", Attr::ReadOnly, self.s.t.i1, 221, &[]);
        let not_helper = self.s.m.bin(c, Bin::Xor, helper, t);
        let own = self.s.m.bin(c, Bin::And, own, not_helper);
        let own = self.s.m.cast(c, Cast::ZExt, own, self.s.t.i32);
        let mut any = own;
        for n in 0..4 {
            let kn = self.s.m.i32(n);
            let read = self.s.op(c, "quadReadLaneAt.i32", Attr::NoUnwind, self.s.t.i32, 122, &[own, kn]);
            any = self.s.m.bin(c, Bin::Or, any, read);
        }
        let z = self.s.m.i32(0);
        let q = self.s.m.cmp(c, pred::NE, any, z);
        LIVE_QUADS.with(|n| n.set([n.get()[0] + 1, n.get()[1]]));
        self.quad_live.insert(v, q);
        Ok(q)
    }

    /// [from larp/main 9d5ce7a8] `v_readfirstlane_b32`'s result `first` of `own` in a pixel
    /// shader: a helper lane takes its own value instead.
    ///
    /// On the console, whole-quad mode puts helper lanes in EXEC, so a waterfall loop (read the
    /// first lane's value, run the lanes with that value, take them out of EXEC) serves helper
    /// lanes too. On the host, wave operations leave helper lanes out: once only helper lanes
    /// are left in such a loop, `WaveReadLaneFirst` reads no lane, no lane matches, and the loop
    /// runs to [`LOOP_LIMIT`] in every such lane: draws of 0.3 to 1.3 s each, then DEVICE_HUNG.
    /// With its own value a helper lane matches in the first pass and leaves; what a helper lane
    /// computes only feeds derivatives, and its stores are dropped.
    fn helper_reads_own(&mut self, own: V, first: V) -> V {
        if !self.s.pixel {
            return first;
        }
        let c = self.cur;
        let helper = self.s.op(c, "isHelperLane.i1", Attr::ReadOnly, self.s.t.i1, 221, &[]);
        self.s.m.select(c, helper, own, first)
    }

    /// `x` in the first lane of this host wave where `guard` holds, and whether it has such a
    /// lane: the console reads the first lane of EXEC, and a lane that got here with EXEC clear
    /// (a guard, not a branch) is not one. With none, `x` of the wave's first lane here.
    fn first_lane(&mut self, x: V, guard: Option<V>) -> (V, V) {
        let c = self.cur;
        let i32t = self.s.t.i32;
        self.s.flags |= flags::WAVE_OPS;
        let first = self.s.op(c, "waveReadLaneFirst.i32", Attr::NoUnwind, i32t, 118, &[x]);
        let Some(g) = guard else {
            return (first, self.s.m.bool(true));
        };
        let four = self.s.m.named_struct("dx.types.fouri32", vec![i32t; 4]);
        let r = self.s.op(c, "waveActiveBallot", Attr::NoUnwind, four, 116, &[g]);
        let (lo, hi) = (self.s.m.extract(c, r, 0), self.s.m.extract(c, r, 1));
        let (z, k32) = (self.s.m.i32(0), self.s.m.i32(32));
        // FirstbitLo (dx.op 32): the lowest set bit
        let flo = self.s.op(c, "unaryBits.i32", Attr::ReadNone, i32t, 32, &[lo]);
        let fhi = self.s.op(c, "unaryBits.i32", Attr::ReadNone, i32t, 32, &[hi]);
        let fhi = self.s.m.bin(c, Bin::Add, fhi, k32);
        let in_lo = self.s.m.cmp(c, pred::NE, lo, z);
        let in_hi = self.s.m.cmp(c, pred::NE, hi, z);
        let any = self.s.m.bin(c, Bin::Or, in_lo, in_hi);
        let lane = self.s.m.select(c, in_lo, flo, fhi);
        // no lane in EXEC: read this lane (one that is here); the read is not used
        // (lane pairs: lane 0, which is here as every lane is, so that the lane read is one
        // value for the wave)
        let me = if LANE_PAIRS.get() { z } else { self.s.op(c, "waveGetLaneIndex", Attr::ReadOnly, i32t, 111, &[]) };
        let lane = self.s.m.select(c, any, lane, me);
        let at = self.read_lane(x, lane);
        (self.s.m.select(c, any, at, first), any)
    }

    fn read_lane(&mut self, x: V, lane: V) -> V {
        self.s.op(
            self.cur,
            "waveReadLaneAt.i32",
            Attr::NoUnwind,
            self.s.t.i32,
            117,
            &[x, lane],
        )
    }

    /// `by_hash::BATCHED_LANE_READS`: the lane read `inst` (`x` of console lane `lane`) of a console
    /// wave run as two host waves, in a block every lane runs. As one read alone: the lane
    /// that holds the value stores it to LDS, the group meets, every lane loads it, and the
    /// group meets again before the dword is written anew. The reads that follow it in the
    /// block, of the same lane and of values that already stand (SSA: the same then as where
    /// the read is), are fetched with it, each through a dword of its own, between the same
    /// two barriers; they take their value from here when their turn comes.
    fn lane_reads(&mut self, inst: &Inst, x: V, lane: V) -> V {
        let b = self.cur_ir;
        if let Some(&r) = self.lane_batch.get(&(b, inst.machine.offset)) {
            return r;
        }
        let (first, per) = self.batch_slots.expect("checked by the caller");
        let insts = &self.x.p.blocks[b].insts;
        let at = insts.iter().position(|q| std::ptr::eq(q, inst)).unwrap_or(insts.len());
        let mut batch: Vec<(usize, V)> = vec![(inst.machine.offset, x)];
        let src0 = self.src0.take();
        for (j, q) in insts.iter().enumerate().skip(at + 1) {
            if batch.len() as u32 == per {
                break;
            }
            let in_section = self.sections.get(&b).is_some_and(|m| m.iter().any(|(&s, sec)| j >= s && j <= sec.end));
            if q.name() != "v_readlane_b32"
                || in_section
                || self.active_skip.contains(&(b, j))
                || self.active_reds.contains_key(&(b, j))
            {
                continue;
            }
            // (a value written between here and the read does not stand yet)
            if let (Ok(xq), Ok(lq)) = (self.src(q, 0), self.src(q, 1))
                && lq == lane
            {
                batch.push((q.machine.offset, xq));
            }
        }
        self.src0 = src0;
        // this console wave's dwords
        let e = self.s.entry;
        let thread = self.console_thread();
        let six = self.s.m.i32(6);
        let wave = self.s.m.bin(e, Bin::LShr, thread, six);
        let n = self.s.m.i32(per);
        let skip = self.s.m.bin(e, Bin::Mul, wave, n);
        let k0 = self.s.m.i32(first);
        let base = self.s.m.bin(e, Bin::Add, k0, skip);
        let cl = self.console_lane();
        let is = self.s.m.cmp(self.cur, pred::EQ, cl, lane);
        let lds = self.s.lds();
        let guarded = self.begin_guarded(Some(is));
        for (k, &(_, v)) in batch.iter().enumerate() {
            let kk = self.s.m.i32(k as u32);
            let index = self.s.m.bin(self.cur, Bin::Add, base, kk);
            let ptr = self.s.m.element(self.cur, lds, index);
            self.s.m.store(self.cur, ptr, v);
        }
        self.end_guarded(guarded, &[]);
        let c = self.cur;
        self.group_sync(c);
        let mut mine = x;
        for (k, &(offset, _)) in batch.iter().enumerate() {
            let kk = self.s.m.i32(k as u32);
            let index = self.s.m.bin(c, Bin::Add, base, kk);
            let ptr = self.s.m.element(c, lds, index);
            let r = self.s.m.load(c, ptr);
            self.lane_batch.insert((b, offset), r);
            if k == 0 {
                mine = r;
            }
        }
        // the dwords are written again only after every thread read them
        self.group_sync(c);
        mine
    }

    /// The float value of a register value.
    fn float_of(&mut self, v: Value) -> Result<V, Why> {
        if let Some(&f) = self.floats.get(&v) {
            return Ok(f);
        }
        let x = self.i32_of(v)?;
        Ok(self.as_float(x))
    }

    /// The values of VGPRs `reg..reg + n` as `inst` reads them.
    fn vgprs(&mut self, inst: &Inst, op: &Operand, n: u8) -> Result<Vec<V>, Why> {
        let Operand::Vector { reg, .. } = *op else {
            return Err("a vector operand");
        };
        (0..n)
            .map(|k| {
                let v = inst.read(Reg::V(reg + k)).ok_or("an unread operand")?;
                self.i32_of(v)
            })
            .collect()
    }

    /// LDS (thread-group shared memory) and `ds_swizzle`.
    fn ds(&mut self, inst: &Inst, b: usize, i: usize) -> Result<(), Why> {
        let Fields::Ds {
            dst,
            addr,
            data,
            offset0,
            offset1,
            gds,
        } = &inst.fields
        else {
            unreachable!()
        };
        if *gds {
            return Err("GDS");
        }
        let name = inst.name();
        let guard = self.guard(b, i)?;
        let c = self.cur;
        let offset = u32::from(*offset0) | u32::from(*offset1) << 8;
        let dst_reg = match dst {
            Some(Operand::Vector { reg, .. }) => Some(*reg),
            _ => None,
        };
        if name == "ds_swizzle_b32" {
            // Bit 15 clear: bitmask (and/or/xor) mode; 0x8000..=0xBFFF: quad-permute mode;
            // rotate/FFT encodings (0xC000..=0xFFFF) are not modelled.
            super::wave::ds_swizzle_lane(offset, 0).ok_or("an unsupported ds_swizzle_b32 mode")?;
            let quad = quad_swizzle(offset);
            // Mesh: host quads are threads 4n..4n+3 of a 1D group, as the
            // console's, so quad-local swizzles read through quad operations.
            let mesh_quad = self.s.mesh.is_some() && quad;
            if !mesh_quad {
                self.cross_lane(quad)?;
            }
            // The source sits in the address field.
            let x = self.vgprs(inst, addr.as_ref().ok_or("a swizzle source")?, 1)?[0];
            // A source lane outside EXEC gives 0. The guard is each lane's own EXEC bit, so
            // this is right where every lane of the wave is at this instruction; a lane that
            // left through a branch is read as the host gives it, as before.
            let x = match guard {
                Some(g) if self.rules.swizzle_exec => {
                    let z = self.s.m.i32(0);
                    self.s.m.select(c, g, x, z)
                }
                _ => x,
            };
            if self.s.pixel && quad {
                // the quad position each position reads: the 2-bit selectors, or the
                // and/or/xor masks on the two low bits (the others keep the quad)
                let pick: [u32; 4] = std::array::from_fn(|p| {
                    let p = p as u32;
                    if offset & 0x8000 != 0 {
                        offset >> (2 * p) & 3
                    } else {
                        let (and, or, xor) = (offset & 3, offset >> 5 & 3, offset >> 10 & 3);
                        ((p & and) | or) ^ xor
                    }
                });
                let r = self.quad_read(x, pick);
                let reg = dst_reg.ok_or("a swizzle result")?;
                self.write(inst, Reg::V(reg), r, guard);
                return Ok(());
            }
            let lane = self.lane_index();
            let k = |l: &mut Self, v: u32| l.s.m.i32(v);
            let src = if offset & 0x8000 != 0 {
                let (three, one) = (k(self, 3), k(self, 1));
                let sel = self.s.m.bin(c, Bin::And, lane, three);
                let sh = self.s.m.bin(c, Bin::Shl, sel, one);
                let pattern = k(self, offset & 0xFF);
                let pick = self.s.m.bin(c, Bin::LShr, pattern, sh);
                let pick = self.s.m.bin(c, Bin::And, pick, three);
                let not3 = k(self, !3);
                let base = self.s.m.bin(c, Bin::And, lane, not3);
                self.s.m.bin(c, Bin::Or, base, pick)
            } else {
                let and = k(self, offset & 0x1F | !0x1F);
                let or = k(self, offset >> 5 & 0x1F);
                let xor = k(self, offset >> 10 & 0x1F);
                let t = self.s.m.bin(c, Bin::And, lane, and);
                let t = self.s.m.bin(c, Bin::Or, t, or);
                self.s.m.bin(c, Bin::Xor, t, xor)
            };
            let r = if mesh_quad {
                self.quad_pick(x, src)
            } else {
                self.read_lane(x, src)
            };
            let reg = dst_reg.ok_or("a swizzle result")?;
            self.write(inst, Reg::V(reg), r, guard);
            return Ok(());
        }
        if name == "ds_bpermute_b32" {
            // Backward permute: no LDS is touched. Each lane takes the data
            // register of the lane its address names, (address + offset) / 4
            // within its 32-lane half (a wave of 64 permutes as two waves of
            // 32: lane (own lane & 32) | (index & 31)); a source lane outside
            // EXEC gives 0. (the title's checkerboard shadow-mask generators
            // read their neighbours' samples with it; without them every
            // shadowed light was multiplied by an empty mask.)
            // shortcut: a source lane that is not at this instruction on the
            // host (it left through a branch, not a guard) is read as the
            // host gives it; the console reads 0.
            self.cross_lane(false)?;
            let at = self.vgprs(inst, addr.as_ref().ok_or("a permute address")?, 1)?[0];
            let x = self.vgprs(inst, data.first().ok_or("a permute source")?, 1)?[0];
            let o = self.s.m.i32(offset);
            let at = self.s.m.bin(c, Bin::Add, at, o);
            let two = self.s.m.i32(2);
            let src = self.s.m.bin(c, Bin::LShr, at, two);
            let k31 = self.s.m.i32(31);
            let mut src = self.s.m.bin(c, Bin::And, src, k31);
            if self.wave() == 64 {
                // the half this lane is in: on host waves of 64 lanes the host lane's bit 5;
                // on host waves of 32 each host wave is one half, whose lanes are 0..31
                let lane = self.lane_index();
                let k32 = self.s.m.i32(32);
                let half = self.s.m.bin(c, Bin::And, lane, k32);
                src = self.s.m.bin(c, Bin::Or, src, half);
            }
            let x = match guard {
                Some(g) => {
                    let z = self.s.m.i32(0);
                    self.s.m.select(c, g, x, z)
                }
                None => x,
            };
            let r = self.read_lane(x, src);
            let reg = dst_reg.ok_or("a permute result")?;
            self.write(inst, Reg::V(reg), r, guard);
            return Ok(());
        }
        if self.s.lds_dwords == 0 {
            return Err("LDS the program does not allocate");
        }
        let a = self.vgprs(inst, addr.as_ref().ok_or("an LDS address")?, 1)?[0];
        // A read is a load every lane that gets here makes, whose result a lane outside EXEC
        // drops (`write`): such a lane's address register holds whatever it last got (a
        // texel's float bits in CS_ScanMip0 at 0x424), and the load would follow it out of
        // the group's memory. A console wave run as two host waves has its skips left out so
        // that every lane walks to the barriers, which puts many lanes there outside EXEC:
        // for the programs named ([`with_idle_lds_reads`]) they read dword 0 instead.
        let idle = match guard {
            Some(g) if (IDLE_LDS_READS.get() || self.latched) && name.starts_with("ds_read") => Some(g),
            _ => None,
        };
        // shortcut: LDS addresses are taken as dword-aligned and in bounds
        // (out-of-bounds console accesses read 0 and drop writes).
        let dword = |l: &mut Self, bytes: u32| -> V {
            let c = l.cur;
            let o = l.s.m.i32(bytes);
            let at = l.s.m.bin(c, Bin::Add, a, o);
            let two = l.s.m.i32(2);
            let mut index = l.s.m.bin(c, Bin::LShr, at, two);
            if let Some(g) = idle {
                let z = l.s.m.i32(0);
                index = l.s.m.select(c, g, index, z);
            }
            let lds = l.s.lds();
            l.s.m.element(c, lds, index)
        };
        let width = |n: &str| match n.rsplit('_').next() {
            Some("b64") => 2,
            Some("b96") => 3,
            Some("b128") => 4,
            _ => 1,
        };
        // (byte offset, dwords) per element; read2/write2 scale their two
        // offsets by the element size (×64 for st64).
        let pair = |n: &str| -> Vec<(u32, u32)> {
            let w = width(n);
            let scale = 4 * w * if n.contains("st64") { 64 } else { 1 };
            vec![
                (u32::from(*offset0) * scale, w),
                (u32::from(*offset1) * scale, w),
            ]
        };
        // Bytes and halves: the dword holding them, and their bit position
        // in it (naturally aligned, so they never straddle dwords).
        // `_d16` reads fill a register's low half (`_d16_hi` its high half)
        // and keep the other; `_d16_hi` writes take the data's high half.
        let base = name.trim_end_matches("_hi").trim_end_matches("_d16");
        let sub = match base {
            "ds_read_u8" | "ds_read_i8" | "ds_write_b8" => Some(8u32),
            "ds_read_u16" | "ds_read_i16" | "ds_write_b16" => Some(16),
            _ => None,
        };
        let sub = sub.filter(|_| {
            base == name
                || name.ends_with("_d16") && base.starts_with("ds_read")
                || name.ends_with("_d16_hi")
        });
        if let Some(bits) = sub {
            let p = dword(self, offset);
            let o = self.s.m.i32(offset);
            let at = self.s.m.bin(c, Bin::Add, a, o);
            let three = self.s.m.i32(3);
            let byte = self.s.m.bin(c, Bin::And, at, three);
            let sh = self.s.m.bin(c, Bin::Shl, byte, three);
            let mask = self.s.m.i32((1u32 << bits) - 1);
            if name.starts_with("ds_read") {
                let reg = dst_reg.ok_or("an LDS read result")?;
                let w = self.s.m.load(c, p);
                let x = self.s.m.bin(c, Bin::LShr, w, sh);
                let x = if base.contains("_i") {
                    let k = self.s.m.i32(32 - bits);
                    let x = self.s.m.bin(c, Bin::Shl, x, k);
                    self.s.m.bin(c, Bin::AShr, x, k)
                } else {
                    self.s.m.bin(c, Bin::And, x, mask)
                };
                let x = if base == name {
                    x
                } else {
                    let old = match inst.read(Reg::V(reg)) {
                        Some(v) => self.i32_of(v)?,
                        None => self.s.m.i32(0),
                    };
                    let half = self.s.m.i32(0xFFFF);
                    let x = self.s.m.bin(c, Bin::And, x, half);
                    let (x, keep) = if name.ends_with("_hi") {
                        let k16 = self.s.m.i32(16);
                        (self.s.m.bin(c, Bin::Shl, x, k16), half)
                    } else {
                        (x, self.s.m.i32(0xFFFF_0000))
                    };
                    let old = self.s.m.bin(c, Bin::And, old, keep);
                    self.s.m.bin(c, Bin::Or, old, x)
                };
                self.write(inst, Reg::V(reg), x, guard);
            } else {
                // Clear, then set: two atomics, so lanes writing other
                // bytes of the dword keep theirs.
                let mut x = self.vgprs(inst, data.first().ok_or("an LDS write")?, 1)?[0];
                if name != base {
                    // The data's high half.
                    let k16 = self.s.m.i32(16);
                    x = self.s.m.bin(c, Bin::LShr, x, k16);
                }
                let x = self.s.m.bin(c, Bin::And, x, mask);
                let x = self.s.m.bin(c, Bin::Shl, x, sh);
                let m = self.s.m.bin(c, Bin::Shl, mask, sh);
                let ones = self.s.m.i32(u32::MAX);
                let keep = self.s.m.bin(c, Bin::Xor, m, ones);
                use super::bitcode::Rmw;
                let at = self.begin_guarded(guard);
                self.s.m.atomic(self.cur, Rmw::And, p, keep);
                self.s.m.atomic(self.cur, Rmw::Or, p, x);
                self.end_guarded(at, &[]);
            }
            return Ok(());
        }
        if let Some(rest) = name.strip_prefix("ds_read") {
            let elements = if rest.starts_with('2') {
                pair(name)
            } else if matches!(rest, "_b32" | "_b64" | "_b96" | "_b128") {
                vec![(offset, width(name))]
            } else {
                return Err("an LDS read of bytes or halves");
            };
            let reg = dst_reg.ok_or("an LDS read result")?;
            let mut n = 0;
            for (off, w) in elements {
                for k in 0..w {
                    let p = dword(self, off + 4 * k);
                    let x = self.s.m.load(self.cur, p);
                    self.write(inst, Reg::V(reg + n), x, guard);
                    n += 1;
                }
            }
            return Ok(());
        }
        if let Some(rest) = name.strip_prefix("ds_write") {
            let elements = if rest.starts_with('2') {
                pair(name)
            } else if matches!(rest, "_b32" | "_b64" | "_b96" | "_b128") {
                vec![(offset, width(name))]
            } else {
                return Err("an LDS write of bytes or halves");
            };
            let mut stores = Vec::new();
            for (e, (off, w)) in elements.into_iter().enumerate() {
                let vals = self.vgprs(inst, data.get(e).ok_or("an LDS write")?, w as u8)?;
                for (k, x) in vals.into_iter().enumerate() {
                    stores.push((off + 4 * k as u32, x));
                }
            }
            let at = self.begin_guarded(guard);
            for (off, x) in stores {
                let p = dword(self, off);
                self.s.m.store(self.cur, p, x);
            }
            self.end_guarded(at, &[]);
            return Ok(());
        }
        // Atomics: the old value returns with `_rtn`.
        let op = name
            .strip_prefix("ds_")
            .map(|n| n.replace("_rtn", ""))
            .ok_or("an LDS operation")?;
        use super::bitcode::Rmw;
        let rmw = match op.as_str() {
            "add_u32" => Some(Rmw::Add),
            "sub_u32" => Some(Rmw::Sub),
            "and_b32" => Some(Rmw::And),
            "or_b32" => Some(Rmw::Or),
            "xor_b32" => Some(Rmw::Xor),
            "min_i32" => Some(Rmw::Min),
            "max_i32" => Some(Rmw::Max),
            "min_u32" => Some(Rmw::UMin),
            "max_u32" => Some(Rmw::UMax),
            "wrxchg_b32" => Some(Rmw::Xchg),
            "cmpst_b32" | "max_f32" | "min_f32" => None,
            _ => return Err("an LDS operation"),
        };
        let v0 = self.vgprs(inst, data.first().ok_or("an LDS atomic")?, 1)?[0];
        let v1 = match data.get(1) {
            Some(d) => Some(self.vgprs(inst, d, 1)?[0]),
            None => None,
        };
        let old_reg = dst_reg.and_then(|r| inst.read(Reg::V(r)).map(|v| (r, v)));
        let outside = match old_reg {
            Some((_, v)) => self.i32_of(v).unwrap_or(self.s.m.i32(0)),
            None => self.s.m.i32(0),
        };
        let p = dword(self, offset);
        if let Some(max) = match op.as_str() {
            "max_f32" => Some(true),
            "min_f32" => Some(false),
            _ => None,
        } {
            let at = self.begin_guarded(guard);
            let r = self.lds_float_min_max(p, v0, max);
            let r = self.end_guarded(at, &[(r, outside)])[0];
            if let Some(reg) = dst_reg {
                self.write(inst, Reg::V(reg), r, None);
            }
            return Ok(());
        }
        let at = self.begin_guarded(guard);
        let r = match rmw {
            Some(Rmw::Add) if super::by_hash::current_lowering().exchanged_adds => self.lds_exchanged_add(p, v0),
            Some(op) => self.s.m.atomic(self.cur, op, p, v0),
            // Compare with data0, store data1.
            None => self
                .s
                .m
                .cmpxchg(self.cur, p, v0, v1.ok_or("an LDS compare")?),
        };
        let r = self.end_guarded(at, &[(r, outside)])[0];
        if let Some(reg) = dst_reg {
            self.write(inst, Reg::V(reg), r, None);
        }
        Ok(())
    }

    /// `ds_add_u32` on the LDS dword at `p` with `data`, as a compare-exchange
    /// loop (`by_hash::EXCHANGED_ADDS`): the dword's value is read, and the sum
    /// is stored if the dword still holds it, else the loop goes round with
    /// what it holds. The value the sum was made from returns, as an atomic
    /// add's old value does.
    fn lds_exchanged_add(&mut self, p: V, data: V) -> V {
        let pre = self.cur;
        let init = self.s.m.load(pre, p);
        let (lp, exit) = (self.s.m.new_block(), self.s.m.new_block());
        self.s.m.terminate(pre, Term::Br(lp));
        let i32t = self.s.t.i32;
        let old = self.s.m.phi(lp, i32t);
        let new = self.s.m.bin(lp, Bin::Add, old, data);
        let prev = self.s.m.cmpxchg(lp, p, old, new);
        let done = self.s.m.cmp(lp, pred::EQ, prev, old);
        self.s.m.set_phi(old, vec![(init, pre), (prev, lp)]);
        self.s.m.terminate(lp, Term::CondBr(done, exit, lp));
        self.cur = exit;
        old
    }

    /// `ds_max_f32` (`max`) or `ds_min_f32` on the LDS dword at `p` with
    /// the float bits `data`; the old bits return.
    ///
    /// DXIL has no float atomics on group-shared memory, so this is a
    /// compare-exchange loop around [`Lower::lds_float_pick`], which gives
    /// what RDNA2 writes (measured on gfx1036, reported on the pull
    /// request): an sNaN, data first, then memory, is written quieted;
    /// otherwise a NaN loses to a number (two quiet NaNs give the data);
    /// numbers compare as floats with -0 below +0.
    // shortcut: f32 denormals compare as kept; with the console's MODE
    // flushing them they would order as ±0 first (MODE is not modelled).
    fn lds_float_min_max(&mut self, p: V, data: V, max: bool) -> V {
        let pre = self.cur;
        let init = self.s.m.load(pre, p);
        let (lp, exit) = (self.s.m.new_block(), self.s.m.new_block());
        self.s.m.terminate(pre, Term::Br(lp));
        let i32t = self.s.t.i32;
        let old = self.s.m.phi(lp, i32t);
        self.cur = lp;
        let new = self.lds_float_pick(old, data, max);
        let prev = self.s.m.cmpxchg(lp, p, old, new);
        let done = self.s.m.cmp(lp, pred::EQ, prev, old);
        self.s.m.set_phi(old, vec![(init, pre), (prev, lp)]);
        self.s.m.terminate(lp, Term::CondBr(done, exit, lp));
        self.cur = exit;
        old
    }

    /// What `ds_max_f32` (`max`) or `ds_min_f32` writes over the dword
    /// `mem` with `data` (float bits; see [`Lower::lds_float_min_max`]).
    fn lds_float_pick(&mut self, mem: V, data: V, max: bool) -> V {
        let c = self.cur;
        let k = |l: &mut Self, v: u32| l.s.m.i32(v);
        let (abs_mask, inf, quiet, zero) = (
            k(self, 0x7FFF_FFFF),
            k(self, 0x7F80_0000),
            k(self, 0x40_0000),
            k(self, 0),
        );
        let nan = |l: &mut Self, x: V| {
            let m = l.s.m.bin(c, Bin::And, x, abs_mask);
            l.s.m.cmp(c, pred::IUGT, m, inf)
        };
        let snan = |l: &mut Self, x: V| {
            let n = nan(l, x);
            let q = l.s.m.bin(c, Bin::And, x, quiet);
            let sig = l.s.m.cmp(c, pred::EQ, q, zero);
            l.s.m.bin(c, Bin::And, n, sig)
        };
        // A total order of the numbers as signed integers, -0 below +0:
        // negative floats' magnitude bits reversed.
        let key = |l: &mut Self, x: V| {
            let k31 = l.s.m.i32(31);
            let sign = l.s.m.bin(c, Bin::AShr, x, k31);
            let flip = l.s.m.bin(c, Bin::And, sign, abs_mask);
            l.s.m.bin(c, Bin::Xor, x, flip)
        };
        let (dk, mk) = (key(self, data), key(self, mem));
        let take = self
            .s
            .m
            .cmp(c, if max { pred::SGT } else { pred::SLT }, dk, mk);
        let r = self.s.m.select(c, take, data, mem);
        let (dn, mn) = (nan(self, data), nan(self, mem));
        // One NaN: the number; two quiet NaNs: the data.
        let r = self.s.m.select(c, mn, data, r);
        let both = self.s.m.bin(c, Bin::And, dn, mn);
        let only_data = {
            let t = self.s.m.bool(true);
            let not_both = self.s.m.bin(c, Bin::Xor, both, t);
            self.s.m.bin(c, Bin::And, dn, not_both)
        };
        let r = self.s.m.select(c, only_data, mem, r);
        // Signalling NaNs win, quieted: the data's first.
        let qm = self.s.m.bin(c, Bin::Or, mem, quiet);
        let sm = snan(self, mem);
        let r = self.s.m.select(c, sm, qm, r);
        let qd = self.s.m.bin(c, Bin::Or, data, quiet);
        let sd = snan(self, data);
        self.s.m.select(c, sd, qd, r)
    }

    // ---- instructions ----
    // ---- instructions ----

    fn inst(&mut self, b: usize, i: usize) -> Result<(), Stop> {
        let inst: &'a Inst = &self.x.p.blocks[b].insts[i];
        let offset = inst.machine.offset;
        self.cur_inst = i;
        let name = inst.name();
        self.cur_site = (b, i);
        self.local_ok = name.starts_with("s_bcnt1_i32_")
            || name.starts_with("s_ff1_i32_")
            || name.starts_with("v_mbcnt_");
        self.mask_ok = match self.mask_data {
            MaskData::Console => true,
            MaskData::Host => {
                name.starts_with("s_bcnt1_i32_")
                    || name.starts_with("s_ff1_i32_")
                    || name.starts_with("v_mbcnt_")
                    || matches!(
                        name,
                        "s_cmp_eq_u32" | "s_cmp_lg_u32" | "s_cmp_eq_u64" | "s_cmp_lg_u64"
                    )
            }
            // Mesh: only "do all lanes hold the first lane's value?" (`uniform_test`), which
            // each host wave answers for itself.
            MaskData::None => self.uniform_test(inst),
        };
        let effect = matches!(inst.fields, Fields::Exp { .. })
            || matches!(inst.fields, Fields::Flat { .. }) && !name.starts_with("global_load_")
            || name.contains("store")
            || name.contains("atomic")
            || name == "s_barrier"
            || matches!(inst.fields, Fields::Ds { .. })
                && !(name.starts_with("ds_read")
                    || name.starts_with("ds_swizzle")
                    || name.contains("permute"));
        // Memory loads behind a branch a stripped form left out: skipped by a wave with no
        // lane left (`gone`), runs of them together. Stores and atomics are held off by
        // their guard; lane shuffles through the LDS instructions touch no memory.
        let load = !self.left.is_empty()
            && !effect
            && match &inst.fields {
                Fields::Smem { .. } | Fields::Buffer { .. } | Fields::Image { .. } => true,
                Fields::Flat { .. } => name.starts_with("global_load_"),
                Fields::Ds { .. } => name.starts_with("ds_read"),
                _ => false,
            };
        let live = if load {
            self.gone(b).map_err(|why| unsupported(offset, why))?.filter(|g| !g.ended).map(|g| g.live)
        } else {
            None
        };
        let mut lds_barrier = self.split_lds
            && matches!(inst.fields, Fields::Ds { .. })
            && !(name.starts_with("ds_swizzle") || name.contains("permute"))
            && self.lds_meet.as_ref().is_none_or(|(all, _)| all[b]);
        if lds_barrier {
            // (not before a read where no write lies since they met, or a
            // consecutive provably cross-lane-disjoint write, `lds_left_out`)
            let left = self.lds_left.reads.contains(&(b, i)) || self.lds_left.writes.contains(&(b, i));
            self.lds_counts[usize::from(left)] += 1;
            lds_barrier = !left;
        }
        if lds_barrier && self.lds_one.contains(&(b, i)) {
            // (nor before a write by the one thread that made the write before it,
            // `lds_one_thread`)
            self.lds_counts[0] -= 1;
            self.lds_counts[1] += 1;
            lds_barrier = false;
        }
        if live.is_none() || lds_barrier {
            self.close_span();
        }
        if lds_barrier {
            // the two host waves of a console wave meet before each LDS access: what the other
            // half wrote is visible, and what it still reads is not overwritten
            self.meets.push(b);
            let mode = self.s.m.i32(MEETING_MODE);
            let void = self.s.t.void;
            self.s.op(self.cur, "barrier", Attr::NoDuplicate, void, 80, &[mode]);
        }
        if let Some(live) = live {
            let r = match &inst.fields {
                Fields::Image { .. } if name.starts_with("image_bvh") => {
                    self.spanned(inst, live, |l| l.bvh(inst, b, i)).map_err(|why| unsupported(offset, why))?;
                    return Ok(());
                }
                Fields::Smem { .. } => self.spanned(inst, live, |l| l.smem(inst, (b, i))),
                Fields::Image { .. } => self.spanned(inst, live, |l| l.image(inst, b, i)),
                Fields::Buffer { .. } => self.spanned(inst, live, |l| l.buffer(inst, b, i)),
                Fields::Ds { .. } => self.spanned(inst, live, |l| l.ds(inst, b, i)),
                _ => self.spanned(inst, live, |l| l.flat(inst, b, i)),
            };
            if let Err(why) = r {
                for &(_, v) in &inst.writes {
                    self.vals.insert(v, Val::Missing(why));
                    self.floats.remove(&v);
                }
            }
            return Ok(());
        }
        if let Some(s) = super::sites::Synthetic::of(&inst.machine) {
            return self.synthetic(inst, b, i, s).map_err(|why| unsupported(offset, why));
        }
        // (`LARP_MESH_COUNTS=exact`: the output counts follow the block's first barrier)
        let counts_here = name == "s_barrier"
            && matches!(self.mesh_counts, Some((at, _)) if at == b)
            && self.x.p.blocks[b].insts.iter().position(|i| i.name() == "s_barrier") == Some(i);
        let r = match &inst.fields {
            _ if self.made_of.evals.contains(&(b, i)) => self.make(inst, b, i),
            Fields::Sop { .. } => self.sop(inst),
            Fields::Sopp { imm } if name == "s_sendmsg" && *imm & 0xF == GS_ALLOC_REQ => self.mesh_request(inst),
            Fields::Sopp { .. } if name == "s_barrier" && self.no_barrier.contains(&b) => Ok(()),
            Fields::Sopp { .. } if name == "s_barrier" => {
                // Thread-group sync with a shared-memory fence, and a UAV
                // fence when the program writes UAVs (the waits before an
                // s_barrier make those writes visible on the console).
                // Every one waits for the group (bit 0). A wait that some
                // thread of the group never reaches is undefined on the
                // host, and NVIDIA's waits for every thread; the console's
                // barrier is the wave's, and a wave that ended is not
                // waited for.
                let mode = if self.writes_uavs { 1 | 2 | 8 } else { 1 | 8 };
                self.meets.push(b);
                let mode = self.s.m.i32(mode);
                let void = self.s.t.void;
                self.s
                    .op(self.cur, "barrier", Attr::NoDuplicate, void, 80, &[mode]);
                Ok(())
            }
            Fields::Sopp { .. } => Ok(()),
            Fields::Smem { .. } => self.smem(inst, (b, i)),
            Fields::Valu(_) if name.starts_with("v_interp_") => self.interp(inst, (b, i)),
            Fields::Valu(_) => self.valu(inst, b, i),
            Fields::Vintrp { .. } => self.interp(inst, (b, i)),
            // The ray and node test. A failure is a refusal at once: an
            // instruction without a side effect otherwise only stops the
            // program where its results are needed, and two trace programs
            // came out without their test that way.
            Fields::Image { .. } if name.starts_with("image_bvh") => {
                return self
                    .bvh(inst, b, i)
                    .map_err(|why| unsupported(offset, why));
            }
            Fields::Image { .. } => self.image(inst, b, i),
            Fields::Buffer { .. } => self.buffer(inst, b, i),
            Fields::Exp { .. } => self.export(b, i),
            Fields::Ds { .. } => self.ds(inst, b, i),
            Fields::Flat { .. } if name.starts_with("global_") => self.flat(inst, b, i),
            Fields::Flat { .. } => Err("flat memory"),
        };
        if counts_here && r.is_ok() {
            // a group barrier of its own, whatever became of the title's (left out, fences
            // only, or waves ordered by other means): the request in shared memory is seen
            let (mode, void) = (self.s.m.i32(1 | 8), self.s.t.void);
            self.s.op(self.cur, "barrier", Attr::NoDuplicate, void, 80, &[mode]);
            self.mesh_counts_now();
        }
        match r {
            Ok(()) => Ok(()),
            Err(why) if effect => Err(unsupported(offset, why)),
            Err(why) => {
                for &(_, v) in &inst.writes {
                    self.vals.insert(v, Val::Missing(why));
                    self.floats.remove(&v);
                }
                Ok(())
            }
        }
    }

    /// An instruction that makes a value of scalars ([`scalar_made`]): evaluated in every
    /// lane, whatever EXEC, on the numbers its VGPR operands were made as. The result is the
    /// same in every lane of the console wave (`made`); the register takes it in the lanes in
    /// EXEC, which hold exactly those operands, and keeps its value in the others.
    fn make(&mut self, inst: &'a Inst, b: usize, i: usize) -> Result<(), Why> {
        let guard = self.guard(b, i)?;
        let operands: Vec<u8> = match &inst.fields {
            Fields::Valu(v) => v
                .src
                .iter()
                .filter_map(|op| match *op {
                    Operand::Vector { reg, .. } => Some(reg),
                    _ => None,
                })
                .collect(),
            Fields::Buffer { addr: Operand::Vector { reg, dwords }, offen, idxen, .. } if *offen || *idxen => {
                (*reg..*reg + *dwords).collect()
            }
            Fields::Image { addr, .. } => addr
                .iter()
                .flat_map(|op| match *op {
                    Operand::Vector { reg, dwords } => reg..reg + dwords,
                    _ => 0..0,
                })
                .collect(),
            _ => Vec::new(),
        };
        let mut own = Vec::new();
        for reg in operands {
            if let Some(y) = inst.read(Reg::V(reg))
                && let Some(&m) = self.made.get(&y)
                && !own.iter().any(|o: &(Value, Option<Val>, Option<V>)| o.0 == y)
            {
                own.push((y, self.vals.insert(y, Val::I32(m)), self.floats.remove(&y)));
            }
        }
        self.unguarded = true;
        let r = match &inst.fields {
            Fields::Valu(_) => self.valu(inst, b, i),
            Fields::Image { .. } => self.image(inst, b, i),
            _ => self.buffer(inst, b, i),
        };
        self.unguarded = false;
        for (y, val, float) in own {
            match val {
                Some(val) => self.vals.insert(y, val),
                None => self.vals.remove(&y),
            };
            match float {
                Some(float) => self.floats.insert(y, float),
                None => self.floats.remove(&y),
            };
        }
        r?;
        for &(reg, w) in &inst.writes {
            let Some(&Val::I32(x)) = self.vals.get(&w) else {
                return Err("a value made of scalars without a number");
            };
            self.made.insert(w, x);
            if let Some(g) = guard {
                let o = inst.read(reg);
                let read = o.is_some_and(|o| self.read_phis.contains(&o));
                let old = match o.map(|o| self.i32_of(o)) {
                    Some(Ok(o)) => o,
                    _ => self.s.m.i32(0),
                };
                // (keeping a join does not make it read, as in `write_placed`)
                if let Some(o) = o.filter(|_| !read) {
                    self.read_phis.remove(&o);
                }
                let v = self.s.m.select(self.cur, g, x, old);
                self.vals.insert(w, Val::I32(v));
                self.floats.remove(&w);
            }
        }
        Ok(())
    }

    /// The two host waves of a console wave meet (a group barrier with a shared-memory
    /// fence): LDS writes before are seen by reads after.
    fn lds_meeting(&mut self) {
        self.meets.push(self.cur_ir);
        let mode = self.s.m.i32(MEETING_MODE);
        let void = self.s.t.void;
        self.s.op(self.cur, "barrier", Attr::NoDuplicate, void, 80, &[mode]);
    }

    /// Whether `v` is a register no program reads as a number: a descriptor dword without
    /// a host value ([`Self::stale`]), a lane mask's dword (outside compute, where a ballot
    /// gives the mask as data), or a join of only such values. Compiled code joins numbers
    /// with numbers: where one of these meets numbers at a join, the register is dead on
    /// that path (a variable set in one arm of a branch, its use behind a flag kept in a
    /// VGPR).
    fn dead(&self, v: Value, seen: &mut Vec<Value>) -> bool {
        if self.stale.contains(&v) {
            return true;
        }
        let st = self.x.st;
        if self.mask_data != MaskData::Console
            && (st.masks.contains_key(&v) || st.highs.contains_key(&v))
        {
            return true;
        }
        let Some(&(b, i)) = self.phi_at.get(&v) else {
            return false;
        };
        if seen.contains(&v) {
            return true;
        }
        seen.push(v);
        self.x.p.blocks[b].phis[i]
            .args
            .iter()
            .all(|&a| self.dead(a, seen))
    }

    /// `s_bcnt1_i32_b*` of the lanes that differ from the first lane's value:
    /// `v_readfirstlane_b32 s, v`, `v_cmp_eq_u32 m, s, v`, `s_xor_b* d, m, exec`. The
    /// compiler tests a value for being the same in the whole wave this way, to take a
    /// scalar path; both paths give each lane the same result, so the lanes of a host
    /// wave may ask it of their own first lane, whatever the wave's size.
    fn uniform_test(&self, inst: &Inst) -> bool {
        let p = self.x.p;
        let writer = |v: Value| -> Option<&'a Inst> {
            let b = *self.def_block.get(&v)?;
            p.blocks[b]
                .insts
                .iter()
                .find(|i| i.writes.iter().any(|w| w.1 == v))
        };
        let scalar = |i: &Inst, op: &Operand| match *op {
            Operand::Scalar { code, .. } if code != NULL && code != EXEC => i.read(Reg::S(code)),
            _ => None,
        };
        if !inst.name().starts_with("s_bcnt1_i32_") {
            return false;
        }
        let Fields::Sop { src, .. } = &inst.fields else {
            return false;
        };
        let Some(xor) = src.first().and_then(|o| scalar(inst, o)).and_then(writer) else {
            return false;
        };
        let Fields::Sop { src, .. } = &xor.fields else {
            return false;
        };
        if !matches!(xor.name(), "s_xor_b64" | "s_xor_b32")
            || !src
                .iter()
                .any(|o| matches!(o, Operand::Scalar { code: EXEC, .. }))
        {
            return false;
        }
        let Some(cmp) = src.iter().find_map(|o| scalar(xor, o)).and_then(writer) else {
            return false;
        };
        let Fields::Valu(f) = &cmp.fields else {
            return false;
        };
        if !matches!(cmp.name(), "v_cmp_eq_u32" | "v_cmp_eq_i32") || f.sdwa.is_some() || f.dpp.is_some() {
            return false;
        }
        let lanes = f.src.iter().find_map(|o| match *o {
            Operand::Vector { reg, .. } => cmp.read(Reg::V(reg)),
            _ => None,
        });
        let first = f.src.iter().find_map(|o| scalar(cmp, o)).and_then(writer);
        lanes.is_some()
            && first.is_some_and(|fl| {
                fl.name() == "v_readfirstlane_b32"
                    && matches!(&fl.fields, Fields::Valu(g)
                        if matches!(g.src.first(), Some(&Operand::Vector { reg, .. })
                            if fl.read(Reg::V(reg)) == lanes))
            })
    }

    fn is_mask(&self, v: Option<Value>) -> bool {
        v.is_some_and(|v| self.x.st.masks.contains_key(&v))
    }

    fn sop(&mut self, inst: &Inst) -> Result<(), Why> {
        let Fields::Sop { dst, src, imm } = &inst.fields else {
            unreachable!()
        };
        let name = inst.name();
        let scc = inst.write(Reg::Scc);
        let dst_code = match dst {
            Some(Operand::Scalar { code, .. }) => Some(*code),
            _ => None,
        };
        let lo = dst_code.and_then(|c| inst.write(Reg::S(c)));
        if inst.write(Reg::S(EXEC)).is_some() || self.is_mask(lo) {
            return Err(LANE_MASK);
        }
        if matches!(
            name,
            "s_setreg_imm32_b32" | "s_setreg_b32" | "s_swappc_b64" | "s_version"
        ) || name.starts_with("s_waitcnt")
        {
            // shortcut: of the float MODE register only the round mode of 16-bit results
            // is followed ([`round16`]); s_swappc_b64 is the vertex fetch call, whose
            // results arrive as inputs.
            return Err("a register the emitter does not model");
        }
        if name == "s_getpc_b64" {
            // The address of the next instruction is no number the host has: tables in
            // the code are read by their tracked address. As a number the counter is
            // that instruction's offset in the code, so an address paths join before
            // one load is the byte in the code, whichever table each path took
            // (resource tracking gives such a join as the computed term, with no base).
            let z = self.s.m.i32(0);
            let at = self.s.m.i32(inst.machine.offset as u32 + 4);
            let hi = dst_code.and_then(|c| inst.write(Reg::S(c + 1)));
            self.set(lo, Val::I32(at));
            self.set(hi, Val::I32(z));
            return Ok(());
        }
        let c = self.cur;
        let src32 = |l: &mut Self, k: usize| -> Result<V, Why> {
            // SOPK arithmetic reads its destination as the first source.
            if k == 0 && matches!(name, "s_addk_i32" | "s_mulk_i32") {
                let d = dst.as_ref().ok_or("a missing operand")?;
                return l.operand(inst, d);
            }
            let op = src.get(k).ok_or("a missing operand")?;
            l.operand(inst, op)
        };
        let sext16 = |l: &mut Self| l.s.m.i32(i32::from(imm.unwrap_or(0) as i16) as u32);
        // Dword `h` of 64-bit source `k` (inline constants sign-extend).
        let half = |l: &mut Self, k: usize, h: u8| -> Result<V, Why> {
            match src.get(k) {
                Some(&Operand::Scalar { code, .. }) if code != NULL => {
                    let v = inst.read(Reg::S(code + h)).ok_or("an unread operand")?;
                    l.i32_of(v)
                }
                Some(op) if h == 0 => l.operand(inst, op),
                Some(Operand::Const(k)) => {
                    let x = crate::resource::inline(*k).ok_or("a special operand")?;
                    Ok(l.s.m.i32(if (x as i32) < 0 { u32::MAX } else { 0 }))
                }
                _ => Ok(l.s.m.i32(0)),
            }
        };
        if let Some(op) = name.strip_prefix("s_bitcmp") {
            // SCC is whether bit src1 (mod 32, or mod 64 for the 64-bit form)
            // of src0 is clear (bitcmp0) or set (bitcmp1).
            let (bit, k31) = (src32(self, 1)?, self.s.m.i32(31));
            let idx = self.s.m.bin(c, Bin::And, bit, k31);
            let word = if op.ends_with("_b64") {
                let (a, b) = (half(self, 0, 0)?, half(self, 0, 1)?);
                let k32 = self.s.m.i32(32);
                let upper = self.s.m.bin(c, Bin::And, bit, k32);
                let z = self.s.m.i32(0);
                let upper = self.s.m.cmp(c, pred::NE, upper, z);
                self.s.m.select(c, upper, b, a)
            } else {
                src32(self, 0)?
            };
            let shifted = self.s.m.bin(c, Bin::LShr, word, idx);
            let one = self.s.m.i32(1);
            let tested = self.s.m.bin(c, Bin::And, shifted, one);
            let want = self.s.m.i32(u32::from(op.starts_with('1')));
            let r = self.s.m.cmp(c, pred::EQ, tested, want);
            self.set(scc, Val::Bit(r));
            return Ok(());
        }
        if let Some(op) = name.strip_prefix("s_cmp_").filter(|o| o.ends_with("_u64")) {
            // eq and lg only: both dwords.
            let mut r = None;
            for h in 0..2 {
                let (a, b) = (half(self, 0, h)?, half(self, 1, h)?);
                let e = self.s.m.cmp(c, pred::EQ, a, b);
                r = Some(match r {
                    Some(x) => self.s.m.bin(c, Bin::And, x, e),
                    None => e,
                });
            }
            let mut r = r.expect("two dwords");
            if op.starts_with("lg") {
                let t = self.s.m.bool(true);
                r = self.s.m.bin(c, Bin::Xor, r, t);
            }
            self.set(scc, Val::Bit(r));
            return Ok(());
        }
        if let Some(op) = name.strip_prefix("s_cmp_").or(name.strip_prefix("s_cmpk_")) {
            let (a, b) = if name.starts_with("s_cmpk_") {
                let b = if op.ends_with("_i32") {
                    sext16(self)
                } else {
                    self.s.m.i32(u32::from(imm.unwrap_or(0)))
                };
                (src32(self, 0)?, b)
            } else {
                if op.ends_with("64") {
                    return Err("a 64-bit scalar compare");
                }
                (src32(self, 0)?, src32(self, 1)?)
            };
            let signed = op.ends_with("_i32");
            let p = match &op[..2] {
                "eq" => pred::EQ,
                "lg" => pred::NE,
                "gt" if signed => pred::SGT,
                "ge" if signed => pred::SGE,
                "lt" if signed => pred::SLT,
                "le" if signed => pred::SLE,
                "gt" => pred::IUGT,
                "ge" => pred::IUGE,
                "lt" => pred::IULT,
                "le" => pred::IULE,
                _ => return Err("a scalar compare"),
            };
            let r = self.s.m.cmp(c, p, a, b);
            self.set(scc, Val::Bit(r));
            return Ok(());
        }
        let wide = name.ends_with("_b64") || name.ends_with("_u64") || name.ends_with("_i64");
        if wide {
            let hi = dst_code.and_then(|c| inst.write(Reg::S(c + 1)));
            let nonzero = |l: &mut Self, a: V, b: V| {
                let o = l.s.m.bin(c, Bin::Or, a, b);
                let z = l.s.m.i32(0);
                l.s.m.cmp(c, pred::NE, o, z)
            };
            return match name {
                "s_bcnt0_i32_b64" | "s_bcnt1_i32_b64" => {
                    let (a, b) = (half(self, 0, 0)?, half(self, 0, 1)?);
                    let i32t = self.s.t.i32;
                    let na = self
                        .s
                        .op(c, "unaryBits.i32", Attr::ReadNone, i32t, 31, &[a]);
                    let nb = self
                        .s
                        .op(c, "unaryBits.i32", Attr::ReadNone, i32t, 31, &[b]);
                    let ones = self.s.m.bin(c, Bin::Add, na, nb);
                    let r = if name == "s_bcnt0_i32_b64" {
                        let width = self.s.m.i32(64);
                        self.s.m.bin(c, Bin::Sub, width, ones)
                    } else {
                        ones
                    };
                    self.set(lo, Val::I32(r));
                    let z = self.s.m.i32(0);
                    let s = self.s.m.cmp(c, pred::NE, r, z);
                    self.set(scc, Val::Bit(s));
                    Ok(())
                }
                "s_ff1_i32_b64" => {
                    // The lowest set bit; -1 for none (as DXIL's first bit low).
                    let (a, b) = (half(self, 0, 0)?, half(self, 0, 1)?);
                    let i32t = self.s.t.i32;
                    let fa = self
                        .s
                        .op(c, "unaryBits.i32", Attr::ReadNone, i32t, 32, &[a]);
                    let fb = self
                        .s
                        .op(c, "unaryBits.i32", Attr::ReadNone, i32t, 32, &[b]);
                    let (z, k32) = (self.s.m.i32(0), self.s.m.i32(32));
                    let fb32 = self.s.m.bin(c, Bin::Add, fb, k32);
                    let none = self.s.m.cmp(c, pred::EQ, b, z);
                    let fb = self.s.m.select(c, none, fb, fb32);
                    let low = self.s.m.cmp(c, pred::NE, a, z);
                    let r = self.s.m.select(c, low, fa, fb);
                    self.set(lo, Val::I32(r));
                    Ok(())
                }
                "s_and_b64" | "s_or_b64" | "s_xor_b64" | "s_andn2_b64" | "s_orn2_b64"
                | "s_nand_b64" | "s_nor_b64" | "s_xnor_b64" | "s_not_b64" => {
                    let ones = self.s.m.i32(u32::MAX);
                    let mut r = Vec::new();
                    for h in 0..2u8 {
                        let a = half(self, 0, h)?;
                        let x = if name == "s_not_b64" {
                            self.s.m.bin(c, Bin::Xor, a, ones)
                        } else {
                            let mut b = half(self, 1, h)?;
                            if name.contains("n2") {
                                b = self.s.m.bin(c, Bin::Xor, b, ones);
                            }
                            let op = match &name[2..5] {
                                "and" | "nan" => Bin::And,
                                "or_" | "orn" | "nor" => Bin::Or,
                                _ => Bin::Xor,
                            };
                            let x = self.s.m.bin(c, op, a, b);
                            if matches!(name, "s_nand_b64" | "s_nor_b64" | "s_xnor_b64") {
                                self.s.m.bin(c, Bin::Xor, x, ones)
                            } else {
                                x
                            }
                        };
                        r.push(x);
                    }
                    self.set(lo, Val::I32(r[0]));
                    self.set(hi, Val::I32(r[1]));
                    let s = nonzero(self, r[0], r[1]);
                    self.set(scc, Val::Bit(s));
                    Ok(())
                }
                "s_lshl_b64" | "s_lshr_b64" | "s_ashr_i64" => {
                    let (a, b) = (half(self, 0, 0)?, half(self, 0, 1)?);
                    let n = src32(self, 1)?;
                    let i64t = self.s.m.int(64);
                    self.s.flags |= flags::INT64;
                    let a = self.s.m.cast(c, Cast::ZExt, a, i64t);
                    let b = self.s.m.cast(c, Cast::ZExt, b, i64t);
                    let k32 = self.s.m.int_const(i64t, 32);
                    let b = self.s.m.bin(c, Bin::Shl, b, k32);
                    let x = self.s.m.bin(c, Bin::Or, a, b);
                    let k63 = self.s.m.i32(63);
                    let n = self.s.m.bin(c, Bin::And, n, k63);
                    let n = self.s.m.cast(c, Cast::ZExt, n, i64t);
                    let op = match name {
                        "s_lshl_b64" => Bin::Shl,
                        "s_lshr_b64" => Bin::LShr,
                        _ => Bin::AShr,
                    };
                    let r = self.s.m.bin(c, op, x, n);
                    let rl = self.s.m.cast(c, Cast::Trunc, r, self.s.t.i32);
                    let rh = self.s.m.bin(c, Bin::LShr, r, k32);
                    let rh = self.s.m.cast(c, Cast::Trunc, rh, self.s.t.i32);
                    self.set(lo, Val::I32(rl));
                    self.set(hi, Val::I32(rh));
                    let s = nonzero(self, rl, rh);
                    self.set(scc, Val::Bit(s));
                    Ok(())
                }
                "s_mov_b64" => {
                    // Each half by itself: two numbers that travel as a pair (two scalars
                    // parked in neighbouring VGPR lanes, say) need not both have a value.
                    for (h, v) in [(0, lo), (1, hi)] {
                        let val = match half(self, 0, h) {
                            Ok(a) => Val::I32(a),
                            Err(why) => Val::Missing(why),
                        };
                        self.set(v, val);
                    }
                    Ok(())
                }
                "s_cselect_b64" => {
                    let cond = self.scc_in(inst)?;
                    for (h, v) in [(0, lo), (1, hi)] {
                        let (a, b) = (half(self, 0, h)?, half(self, 1, h)?);
                        let r = self.s.m.select(c, cond, a, b);
                        self.set(v, Val::I32(r));
                    }
                    Ok(())
                }
                _ => Err(name),
            };
        }
        let m = &mut self.s.m;
        let _ = m;
        let (r, carry): (V, Option<V>) = match name {
            "s_mov_b32" => (src32(self, 0)?, None),
            "s_movk_i32" => (sext16(self), None),
            "s_cselect_b32" => {
                let cond = self.scc_in(inst)?;
                let (a, b) = (src32(self, 0)?, src32(self, 1)?);
                (self.s.m.select(c, cond, a, b), None)
            }
            "s_sext_i32_i8" | "s_sext_i32_i16" => {
                let a = src32(self, 0)?;
                let sel = if name == "s_sext_i32_i8" { 0 } else { 4 };
                (self.select_bits(a, sel, true), None)
            }
            "s_brev_b32" => {
                let a = src32(self, 0)?;
                let r = self
                    .s
                    .op(c, "unary.i32", Attr::ReadNone, self.s.t.i32, 30, &[a]);
                (r, None)
            }
            "s_not_b32" => {
                let a = src32(self, 0)?;
                let ones = self.s.m.i32(u32::MAX);
                (self.s.m.bin(c, Bin::Xor, a, ones), None)
            }
            "s_add_u32" | "s_add_i32" | "s_addk_i32" => {
                let a = src32(self, 0)?;
                let b = if name == "s_addk_i32" {
                    sext16(self)
                } else {
                    src32(self, 1)?
                };
                let r = self.s.m.bin(c, Bin::Add, a, b);
                let carry = if name == "s_add_u32" {
                    self.s.m.cmp(c, pred::IULT, r, a)
                } else {
                    // Signed overflow: both operands' signs differ from the result's.
                    let x = self.s.m.bin(c, Bin::Xor, a, r);
                    let y = self.s.m.bin(c, Bin::Xor, b, r);
                    self.sign_set(c, x, y)
                };
                (r, Some(carry))
            }
            "s_sub_u32" | "s_sub_i32" => {
                let (a, b) = (src32(self, 0)?, src32(self, 1)?);
                let r = self.s.m.bin(c, Bin::Sub, a, b);
                let carry = if name == "s_sub_u32" {
                    self.s.m.cmp(c, pred::IULT, a, b)
                } else {
                    // Signed overflow: the operands' signs differ and the
                    // result's differs from the first's.
                    let x = self.s.m.bin(c, Bin::Xor, a, b);
                    let y = self.s.m.bin(c, Bin::Xor, a, r);
                    self.sign_set(c, x, y)
                };
                (r, Some(carry))
            }
            "s_addc_u32" | "s_subb_u32" => {
                let (a, b) = (src32(self, 0)?, src32(self, 1)?);
                let cin = self.scc_in(inst)?;
                let (r, carry) = self.add_sub_carry(c, name == "s_addc_u32", a, b, Some(cin));
                (r, Some(carry))
            }
            "s_mul_i32" | "s_mulk_i32" => {
                let a = src32(self, 0)?;
                let b = if name == "s_mulk_i32" {
                    sext16(self)
                } else {
                    src32(self, 1)?
                };
                (self.s.m.bin(c, Bin::Mul, a, b), None)
            }
            "s_mul_hi_u32" | "s_mul_hi_i32" => {
                let (a, b) = (src32(self, 0)?, src32(self, 1)?);
                (self.mul_hi(a, b, name.ends_with("i32")), None)
            }
            "s_flbit_i32_b32" | "s_flbit_i32" => {
                // The first bit from the top (differing from the sign for
                // the signed form), -1 for none: DXIL's first-bit-high.
                let a = src32(self, 0)?;
                let op = if name == "s_flbit_i32_b32" { 33 } else { 34 };
                let r = self
                    .s
                    .op(c, "unaryBits.i32", Attr::ReadNone, self.s.t.i32, op, &[a]);
                (r, None)
            }
            "s_bcnt0_i32_b32" => {
                let a = src32(self, 0)?;
                let ones = self
                    .s
                    .op(c, "unaryBits.i32", Attr::ReadNone, self.s.t.i32, 31, &[a]);
                let width = self.s.m.i32(32);
                (self.s.m.bin(c, Bin::Sub, width, ones), None)
            }
            "s_ff1_i32_b32" | "s_bcnt1_i32_b32" => {
                // First set bit (-1 for zero, as DXIL's), or the bit count.
                let a = src32(self, 0)?;
                let op = if name == "s_ff1_i32_b32" { 32 } else { 31 };
                let r = self
                    .s
                    .op(c, "unaryBits.i32", Attr::ReadNone, self.s.t.i32, op, &[a]);
                (r, None)
            }
            "s_bfe_u32" | "s_bfe_i32" => {
                // src1: offset in bits 0-4, width in bits 16-22.
                let (a, b) = (src32(self, 0)?, src32(self, 1)?);
                let (k16, k127) = (self.s.m.i32(16), self.s.m.i32(0x7F));
                let w = self.s.m.bin(c, Bin::LShr, b, k16);
                let w = self.s.m.bin(c, Bin::And, w, k127);
                (self.bfe(a, b, w, name == "s_bfe_i32"), None)
            }
            "s_and_b32" | "s_or_b32" | "s_xor_b32" | "s_andn2_b32" | "s_orn2_b32"
            | "s_nand_b32" | "s_nor_b32" | "s_xnor_b32" => {
                let (a, mut b) = (src32(self, 0)?, src32(self, 1)?);
                let ones = self.s.m.i32(u32::MAX);
                if name.contains("n2") {
                    b = self.s.m.bin(c, Bin::Xor, b, ones);
                }
                let op = match &name[2..5] {
                    "and" | "nan" => Bin::And,
                    "or_" | "orn" | "nor" => Bin::Or,
                    _ => Bin::Xor,
                };
                let mut r = self.s.m.bin(c, op, a, b);
                if matches!(name, "s_nand_b32" | "s_nor_b32" | "s_xnor_b32") {
                    r = self.s.m.bin(c, Bin::Xor, r, ones);
                }
                (r, None)
            }
            "s_lshl_b32" | "s_lshr_b32" | "s_ashr_i32" => {
                let (a, b) = (src32(self, 0)?, src32(self, 1)?);
                let k31 = self.s.m.i32(31);
                let b = self.s.m.bin(c, Bin::And, b, k31);
                let op = match name {
                    "s_lshl_b32" => Bin::Shl,
                    "s_lshr_b32" => Bin::LShr,
                    _ => Bin::AShr,
                };
                (self.s.m.bin(c, op, a, b), None)
            }
            "s_lshl1_add_u32" | "s_lshl2_add_u32" | "s_lshl3_add_u32" | "s_lshl4_add_u32" => {
                let (a, b) = (src32(self, 0)?, src32(self, 1)?);
                let shift = u32::from(name.as_bytes()[6] - b'0');
                let k = self.s.m.i32(shift);
                let t = self.s.m.bin(c, Bin::Shl, a, k);
                let r = self.s.m.bin(c, Bin::Add, t, b);
                // SCC is the 32-bit unsigned carry-out of `(a << shift) + b`:
                // either non-zero bits were shifted out of `a`, or `t + b` wrapped.
                let hi_shift = self.s.m.i32(32 - shift);
                let hi = self.s.m.bin(c, Bin::LShr, a, hi_shift);
                let z = self.s.m.i32(0);
                let shift_ov = self.s.m.cmp(c, pred::NE, hi, z);
                let add_ov = self.s.m.cmp(c, pred::IULT, r, t);
                let carry = self.s.m.bin(c, Bin::Or, shift_ov, add_ov);
                (r, Some(carry))
            }
            "s_min_u32" | "s_max_u32" | "s_min_i32" | "s_max_i32" => {
                let (a, b) = (src32(self, 0)?, src32(self, 1)?);
                let p = match name {
                    "s_min_u32" => pred::IULT,
                    "s_max_u32" => pred::IUGT,
                    "s_min_i32" => pred::SLT,
                    _ => pred::SGT,
                };
                let t = self.s.m.cmp(c, p, a, b);
                // SCC is 1 iff src0 won the comparison (`src0 < src1` or `src0 > src1`).
                (self.s.m.select(c, t, a, b), Some(t))
            }
            "s_abs_i32" => {
                let a = src32(self, 0)?;
                let z = self.s.m.i32(0);
                let neg = self.s.m.cmp(c, pred::SLT, a, z);
                let n = self.s.m.bin(c, Bin::Sub, z, a);
                (self.s.m.select(c, neg, n, a), None)
            }
            "s_bitset0_b32" | "s_bitset1_b32" => {
                // Sets (clears) bit src[4:0] of the destination it reads.
                let old = self.operand(inst, dst.as_ref().ok_or("a missing operand")?)?;
                let a = src32(self, 0)?;
                let (k31, one) = (self.s.m.i32(31), self.s.m.i32(1));
                let a = self.s.m.bin(c, Bin::And, a, k31);
                let bit = self.s.m.bin(c, Bin::Shl, one, a);
                if name == "s_bitset1_b32" {
                    (self.s.m.bin(c, Bin::Or, old, bit), None)
                } else {
                    let ones = self.s.m.i32(u32::MAX);
                    let nb = self.s.m.bin(c, Bin::Xor, bit, ones);
                    (self.s.m.bin(c, Bin::And, old, nb), None)
                }
            }
            "s_bfm_b32" => {
                let (a, b) = (src32(self, 0)?, src32(self, 1)?);
                let k31 = self.s.m.i32(31);
                let one = self.s.m.i32(1);
                let a = self.s.m.bin(c, Bin::And, a, k31);
                let b = self.s.m.bin(c, Bin::And, b, k31);
                let m = self.s.m.bin(c, Bin::Shl, one, a);
                let m = self.s.m.bin(c, Bin::Sub, m, one);
                (self.s.m.bin(c, Bin::Shl, m, b), None)
            }
            _ => return Err(name),
        };
        self.set(lo, Val::I32(r));
        if let Some(scc) = scc {
            let val = match carry {
                Some(k) => Val::Bit(k),
                None if matches!(
                    name,
                    "s_mov_b32"
                        | "s_movk_i32"
                        | "s_cselect_b32"
                        | "s_brev_b32"
                        | "s_mul_i32"
                        | "s_mulk_i32"
                ) =>
                {
                    return Ok(());
                }
                None => {
                    let z = self.s.m.i32(0);
                    Val::Bit(self.s.m.cmp(c, pred::NE, r, z))
                }
            };
            self.vals.insert(scc, val);
        }
        Ok(())
    }

    /// Whether the sign bit of `x & y` is set: the signed overflow test of
    /// `s_add_i32` and `s_sub_i32`, given the operand and result signs XORed.
    fn sign_set(&mut self, c: usize, x: V, y: V) -> V {
        let t = self.s.m.bin(c, Bin::And, x, y);
        let z = self.s.m.i32(0);
        self.s.m.cmp(c, pred::SLT, t, z)
    }

    /// `a + b (+ cin)` or `a - b (- cin)` with the carry (borrow) out, as the
    /// scalar and vector add-with-carry instructions set it.
    fn add_sub_carry(&mut self, c: usize, add: bool, a: V, b: V, cin: Option<V>) -> (V, V) {
        let op = if add { Bin::Add } else { Bin::Sub };
        let mut r = self.s.m.bin(c, op, a, b);
        // Without a carry in: a + b wraps below a; a - b borrows when a < b.
        let mut carry = if add {
            self.s.m.cmp(c, pred::IULT, r, a)
        } else {
            self.s.m.cmp(c, pred::IULT, a, b)
        };
        if let Some(cin) = cin {
            let one = self.s.m.cast(c, Cast::ZExt, cin, self.s.t.i32);
            let t = r;
            r = self.s.m.bin(c, op, t, one);
            // The carry in carries on when the partial result is all ones
            // (add) or zero (sub).
            let edge = self.s.m.i32(if add { u32::MAX } else { 0 });
            let at_edge = self.s.m.cmp(c, pred::EQ, t, edge);
            let more = self.s.m.bin(c, Bin::And, cin, at_edge);
            carry = self.s.m.bin(c, Bin::Or, carry, more);
        }
        (r, carry)
    }

    fn scc_in(&mut self, inst: &Inst) -> Result<V, Why> {
        let v = inst.read(Reg::Scc).ok_or("an unread SCC")?;
        match self.get(v)? {
            Val::Bit(x) => Ok(x),
            _ => Err("SCC without a value"),
        }
    }

    fn smem(&mut self, inst: &Inst, site: Site) -> Result<(), Why> {
        let Fields::Smem {
            data,
            offset,
            soffset,
            ..
        } = &inst.fields
        else {
            unreachable!()
        };
        let name = inst.name();
        if let Some(a) = self.scalar.get(&site).copied().filter(|a| a.param == CODE) {
            return self.code_smem(inst, a);
        }
        if self.scalar.get(&site).is_some_and(|a| a.param == MEMORY) {
            return self.memory_smem(inst);
        }
        let Some(rest) = name.strip_prefix("s_buffer_load_dword") else {
            return self.descriptor_data(inst, site);
        };
        let count = match rest {
            "" => 1,
            "x2" => 2,
            "x4" => 4,
            "x8" => 8,
            "x16" => 16,
            _ => return Err("a scalar buffer load"),
        };
        let Some(Operand::Scalar { code, .. }) = *data else {
            return Err("a scalar buffer load");
        };
        let src = self
            .descriptors
            .get(&(site, false))
            .copied()
            .ok_or("an untracked descriptor")?;
        let kind = self.used_kind(src);
        let c = self.cur;
        let (base, extra) = self.built_offset(src)?;
        let offset = &((*offset as u32).wrapping_add(base) as i32);
        let mut addr = self.s.m.i32(*offset as u32);
        if let Some(x) = extra {
            addr = self.s.m.bin(c, Bin::Add, addr, x);
        }
        if !matches!(soffset, Operand::Scalar { code: NULL, .. }) {
            let so = self.operand(inst, soffset)?;
            addr = self.s.m.bin(c, Bin::Add, addr, so);
        }
        if matches!(src, Source::Built { address, .. } if address.param == CODE) {
            // A descriptor built around a table in the code.
            for k in 0..count {
                let off = self.s.m.i32(4 * k);
                let a = self.s.m.bin(c, Bin::Add, addr, off);
                let x = self.code_dword(a)?;
                self.write(inst, Reg::S(code + k as u8), x, None);
            }
            return Ok(());
        }
        // A buffer the program picks from the view heap by an index it
        // computes (`ResourceHeap`) has no used-resource entry, and the
        // heap holds a buffer view there, not a constant buffer: read as
        // raw bytes, as a table's SRV is below. Read as a constant buffer
        // (the host's validation: "Descriptor Type in Heap: SRV, Register
        // Type: CBV", heap index 17) the loads gave nothing:
        // the title's meshlet culling (BatchCullMeshlets,
        // BatchCullPreSkinnedMeshlets, BatchCullBatchCSMeshlets) reads its
        // batch records, mesh headers and instance transforms this way, so
        // it passed no meshlet and every indirect mesh draw ran empty.
        // The host's table of strides by heap slot tells a buffer view
        // (not 0) and a constant view ([`super::shader::VIEW_CONSTANT`])
        // from anything else, which reads zeros; only the load that fits
        // the slot runs.
        let picked = match kind {
            None => self.slot_word(src)?,
            Some(_) => None,
        };
        if let Some(word) = picked {
            let bits = self.s.m.i32(super::shader::VIEW_STRIDE_BITS);
            let stride = self.s.m.bin(self.cur, Bin::And, word, bits);
            let zero = self.s.m.i32(0);
            let is_buffer = self.s.m.cmp(self.cur, pred::NE, stride, zero);
            let at = self.begin_guarded(Some(is_buffer));
            let h = self.handle(site, src, false, (11, 0))?;
            // The bytes the host's raw view begins early by (`view_shift`).
            let shift = self.view_shift(src)?;
            let mut raw = Vec::new();
            for k in 0..count {
                let b = self.cur;
                let off = self.s.m.i32(4 * k);
                let a = self.s.m.bin(b, Bin::Add, addr, off);
                let a = match shift {
                    Some(shift) => self.shifted(a, shift),
                    None => a,
                };
                let mask = self.s.m.i8(1);
                let (u, al) = (self.s.m.undef(self.s.t.i32), self.s.m.i32(4));
                let r = self.s.op(
                    b,
                    "rawBufferLoad.f32",
                    Attr::ReadOnly,
                    self.s.t.res_ret,
                    139,
                    &[h, a, u, mask, al],
                );
                let x = self.s.m.extract(b, r, 0);
                let x = self.as_int(x);
                raw.push((x, zero));
            }
            let raw = self.end_guarded(at, &raw);
            let constant = self.s.m.i32(super::shader::VIEW_CONSTANT);
            let other = self.s.m.cmp(self.cur, pred::EQ, word, constant);
            let at = self.begin_guarded(Some(other));
            let h = self.handle(site, src, false, (13, 0x1_0000))?;
            let mut both = Vec::new();
            for (k, &r) in raw.iter().enumerate() {
                let b = self.cur;
                let off = self.s.m.i32(4 * k as u32);
                let a = self.s.m.bin(b, Bin::Add, addr, off);
                let x = self.cbuffer_dword(h, a);
                both.push((x, r));
            }
            let both = self.end_guarded(at, &both);
            for (k, x) in both.into_iter().enumerate() {
                self.write(inst, Reg::S(code + k as u8), x, None);
            }
            return Ok(());
        }
        if matches!(kind, Some(u) if u.kind == ResourceType::Srv) {
            // The console's range check gives zero for the bytes past the
            // title's view; the whole-heap form of a table entry
            // (`BYTES_IN_HEAP`) keeps the view's start but not its end. For
            // the programs `by_hash::BOUNDED_SCALAR_READS` names (the mirror
            // makeup's blur reads seven weight pairs, by a count from its
            // constants, from a view of two), a read at an offset the code
            // computes takes its entry as a slot alone: the host binds a raw
            // view with the title's bounds, and D3D12 gives zero past it, also
            // for single dwords of a wider load across its end. A read at an
            // offset fixed in the code keeps the heap form: such offsets lie
            // in the layout the title declared for the view. Every other
            // program keeps the heap form.
            if super::by_hash::current_lowering().bounded_scalar_reads
                && !matches!(addr, V::Const(_))
            {
                self.note_slot(src);
            }
            let h = self.handle(site, src, false, (11, 0))?;
            // The bytes the host's raw view begins early by (`view_shift`).
            let shift = self.view_shift(src)?;
            for k in 0..count {
                let off = self.s.m.i32(4 * k);
                let a = self.s.m.bin(c, Bin::Add, addr, off);
                let a = match shift {
                    Some(shift) => self.shifted(a, shift),
                    None => a,
                };
                let mask = self.s.m.i8(1);
                let (u, al) = (self.s.m.undef(self.s.t.i32), self.s.m.i32(4));
                let r = self.s.op(
                    c,
                    "rawBufferLoad.f32",
                    Attr::ReadOnly,
                    self.s.t.res_ret,
                    139,
                    &[h, a, u, mask, al],
                );
                let x = self.s.m.extract(c, r, 0);
                let x = self.as_int(x);
                self.write(inst, Reg::S(code + k as u8), x, None);
            }
            return Ok(());
        }
        let constant = match addr {
            V::Const(_)
                if matches!(soffset, Operand::Scalar { code: NULL, .. }) && extra.is_none() =>
            {
                Some(*offset as u32)
            }
            _ => None,
        };
        // A table's constant view: its bytes where they lie
        // ([`Self::table_constants`]).
        let end = constant.map(|base| base.saturating_add(4 * count));
        if let Some((h, at)) = self.table_constants(src, end)? {
            self.note_constants(src, end);
            let mut rows: HashMap<u32, V> = HashMap::new();
            for k in 0..count {
                let x = match (constant, at) {
                    (Some(base), _) => {
                        let byte = base + 4 * k;
                        let row = match rows.get(&(byte >> 4)) {
                            Some(&r) => r,
                            None => {
                                let r = match at {
                                    Some(at) => self.constants_row(h, at, byte >> 4),
                                    None => self.cbuffer_row(h, byte >> 4),
                                };
                                rows.insert(byte >> 4, r);
                                r
                            }
                        };
                        let x = self.s.m.extract(c, row, (byte >> 2) & 3);
                        // (A constant buffer's row is integers already.)
                        if at.is_some() { self.as_int(x) } else { x }
                    }
                    (None, Some(at)) => {
                        let off = self.s.m.i32(4 * k);
                        let a = self.s.m.bin(c, Bin::Add, addr, off);
                        self.constants_dword(h, at, a)
                    }
                    (None, None) => unreachable!("a constant buffer is read at fixed offsets only"),
                };
                self.write(inst, Reg::S(code + k as u8), x, None);
            }
            return Ok(());
        }
        let h = self.handle(site, src, false, (13, 0x1_0000))?;
        let mut rows: HashMap<u32, V> = HashMap::new();
        for k in 0..count {
            let x = match constant {
                Some(base) => {
                    let byte = base + 4 * k;
                    let row = match rows.get(&(byte >> 4)) {
                        Some(&r) => r,
                        None => {
                            let r = self.cbuffer_row(h, byte >> 4);
                            rows.insert(byte >> 4, r);
                            r
                        }
                    };
                    self.s.m.extract(c, row, (byte >> 2) & 3)
                }
                None => {
                    let off = self.s.m.i32(4 * k);
                    let a = self.s.m.bin(c, Bin::Add, addr, off);
                    self.cbuffer_dword(h, a)
                }
            };
            self.write(inst, Reg::S(code + k as u8), x, None);
        }
        Ok(())
    }

    /// A descriptor load (`s_load_dword*` from a table or heap) whose dwords
    /// the code also reads as numbers: the console compiler computes sizes
    /// from descriptor bits (an image's width, height, depth, levels; a
    /// buffer's record count) instead of querying them. Those fields are
    /// rebuilt from the host view's dimensions in the GFX10 layout (image
    /// dword 1 bits 30-31 and dword 2 bits 0-13 width - 1, dword 2 bits
    /// 14-29 height - 1, dword 3 identity swizzle, last level at 16, type at
    /// 28, dword 4 depth or layers - 1; buffer dword 2 the record count).
    // shortcut: the base level reads 0 (the host view starts at its own
    // level 0, so sizes the code shifts by it come out right) and the other
    // dwords (addresses, formats, tiling) have no host value: reading them
    // stops the program.
    fn descriptor_data(&mut self, inst: &Inst, site: Site) -> Result<(), Why> {
        const OTHER: Why = "a descriptor's address or format read as data";
        let Fields::Smem {
            data: Some(Operand::Scalar { code, .. }),
            ..
        } = inst.fields
        else {
            return Err("a scalar memory read as data");
        };
        let count = match inst.name().strip_prefix("s_load_dword") {
            Some("") => 1u32,
            Some("x2") => 2,
            Some("x4") => 4,
            Some("x8") => 8,
            Some("x16") => 16,
            _ => return Err("a scalar memory read as data"),
        };
        // How the program uses the descriptor tells the view's kind: an image or buffer
        // instruction before a scalar buffer load, which reads any buffer.
        let x = self.x;
        let uses = |of: Site| {
            x.res
                .descriptors
                .iter()
                .filter(|d| d.role == Role::Resource)
                .filter_map(move |d| {
                    d.source.leaves().into_iter().find_map(|l| match *l {
                        Source::Loaded { load, first } if load == of => Some((d.site, first)),
                        _ => None,
                    })
                })
        };
        let by_scalar_load = |u: &(Site, u8)| {
            matches!(x.p.blocks[u.0.0].insts[u.0.1].fields, Fields::Smem { .. })
        };
        let use_of = |of: Site| uses(of).find(|u| !by_scalar_load(u)).or_else(|| uses(of).next());
        // The console compiler loads a descriptor again wherever it needs it, and for a
        // size it reads the dwords of a load that nothing uses as a descriptor (a texture
        // picked from the heap by an index held per lane: one load for its width, one for
        // its base level, one for each read of the image). Another load of as many dwords
        // from the same address reads the same descriptor, so what uses that one tells
        // this one's kind. The handle is still made from this load's own operands, which
        // hold here.
        let address = self.scalar.get(&site).copied();
        let twin = || {
            let a = address?;
            let same = |s: Site| x.p.blocks[s.0].insts[s.1].name() == inst.name();
            x.res
                .scalar
                .iter()
                .filter(|(s, b)| *s != site && *b == a && same(*s))
                .find_map(|(s, _)| use_of(*s))
        };
        let use_at = use_of(site).or_else(twin);
        let (first, src, props, image, uav, used) = if let Some((at, first)) = use_at {
            let src = Source::Loaded { load: site, first };
            let used = self.used_kind(&src);
            let ui: &Inst = &self.x.p.blocks[at.0].insts[at.1];
            let un = ui.name();
            let uav = un.contains("store")
                || un.contains("atomic")
                || used.is_some_and(|u| u.kind == ResourceType::Uav);
            let u = if uav { 0x1000 } else { 0 };
            let (props, image) = match &ui.fields {
                // A ray-tracing structure in a buffer of the host: read raw.
                Fields::Image { .. } if un.starts_with("image_bvh") => ((11, 0), None),
                Fields::Image { dim, .. } => {
                    let kind = match dim {
                        0 => 1,
                        1 => 2,
                        2 => 4,
                        4 => 6,
                        5 => 7,
                        _ => return Err("an image dimension (cube or MSAA)"),
                    };
                    ((kind | u, 0x409), Some(kind))
                }
                Fields::Buffer { .. } => {
                    // Raw for every untyped access, as the use's handle is
                    // (`buffer`): the size below is the raw view's bytes
                    // over the entry's stride.
                    let props = if un.starts_with("buffer_load_format")
                        || un.starts_with("buffer_store_format")
                    {
                        // Unsigned integers where the use moves halves, as
                        // the use's handle is (`buffer`).
                        let halves = self.half_place(&src, ui).is_some();
                        (10 | u, if halves { 0x405 } else { 0x409 })
                    } else {
                        (11 | u, 0)
                    };
                    if used.is_some_and(|u| u.kind == ResourceType::Cbv) {
                        self.stale.extend(inst.writes.iter().map(|w| w.1));
                        return Err("a constant buffer's descriptor read as data");
                    }
                    (props, None)
                }
                // Read by scalar buffer loads alone: the raw view `smem` reads it through.
                Fields::Smem { .. } if used.is_some_and(|u| u.kind == ResourceType::Srv) => {
                    ((11, 0), None)
                }
                // A constant buffer: nothing of its descriptor is a number.
                Fields::Smem { .. } => {
                    self.stale.extend(inst.writes.iter().map(|w| w.1));
                    return Err("a constant buffer's descriptor read as data");
                }
                _ => return Err("a scalar memory read as data"),
            };
            (first, src, props, image, uav, used)
        } else if let Some(used) = self.counted_view(site, count) {
            // A buffer view the program only counts (`by_hash::COUNTED_VIEWS`): a raw view of
            // it, as a used one is read, whose size in bytes over the entry's stride is the
            // record count below. A null view has none, as the console's has none.
            let src = Source::Loaded {
                load: site,
                first: 0,
            };
            (0, src, (11, 0), None, false, Some(used))
        } else {
            // A descriptor kept per lane in VGPRs (`Resources::lane_copied`): the code only
            // copies its dwords and compares them, lane against first lane, and every load
            // that reaches those lanes reads one address. Each dword stands in as its place
            // in the table, so the lanes compare equal as they do on the console.
            if self.x.res.lane_copied.contains(&site)
                && let Some(a) = self.scalar.get(&site).copied()
            {
                for k in 0..count {
                    let x = self.s.m.i32(a.offset / 4 + k);
                    self.write(inst, Reg::S(code + k as u8), x, None);
                }
                return Ok(());
            }
            // A sampler's descriptor: no program reads its dwords as numbers, so where one
            // meets numbers at a join the register is dead on that path (`dead`), as a
            // descriptor's address or format is.
            let sampler = x.res.descriptors.iter().any(|d| {
                d.role == Role::Sampler
                    && d.source.leaves().into_iter().any(
                        |l| matches!(*l, Source::Loaded { load, .. } if load == site),
                    )
            });
            if sampler {
                self.stale.extend(inst.writes.iter().map(|w| w.1));
                return Err("a sampler's descriptor read as data");
            }
            // A buffer view the code only takes the address of, to walk
            // the memory behind it (a ray-tracing structure): the address
            // from the host, the other dwords have no value.
            if count <= 4
                && let Some((lo, hi)) = self.view_address(site)
            {
                for k in 0..count {
                    let reg = Reg::S(code + k as u8);
                    match k {
                        0 => self.write(inst, reg, lo, None),
                        1 => self.write(inst, reg, hi, None),
                        _ => {
                            if let Some(v) = inst.write(reg) {
                                self.vals.insert(v, Val::Missing(OTHER));
                                self.stale.insert(v);
                            }
                        }
                    }
                }
                return Ok(());
            }
            // An image the program only measures (it reads the size bits of a descriptor
            // nothing samples): eight dwords are an image descriptor, taken here as 2D. Only
            // for programs refused otherwise ([`with_measured_descriptors`]).
            // shortcut: a 3D or array image would report depth or layers 1.
            let src = Source::Loaded {
                load: site,
                first: 0,
            };
            let used = self.used_kind(&src);
            if !MEASURED.get() || count != 8 || used.is_some_and(|u| u.kind != ResourceType::Srv)
            {
                return Err(ONLY_DATA);
            }
            (0, src, (2, 0x409), Some(2), false, used)
        };
        // Every descriptor load comes through here, and most only hand the
        // descriptor to the instructions that read through it. Nothing is
        // asked of the view then: no handle of it, no measure, and its
        // entry stays what those instructions make of it.
        if !self.read_as_numbers(site, inst) {
            for w in &inst.writes {
                self.vals.insert(w.1, Val::Missing(OTHER));
                self.stale.insert(w.1);
            }
            return Ok(());
        }
        // Measured: the entry is a view of the host's with a size.
        self.note_slot(&src);
        let (h, measured_slot) = self.handle_with_slot(site, &src, false, props)?;
        let c = self.cur;
        let i32t = self.s.t.i32;
        let dims = self.s.m.named_struct("dx.types.Dimensions", vec![i32t; 4]);
        let mip = if image.is_some() && !uav {
            self.s.m.i32(0)
        } else {
            self.s.m.undef(i32t)
        };
        let d = self
            .s
            .op(c, "getDimensions", Attr::ReadOnly, dims, 72, &[h, mip]);
        let field = |l: &mut Self, k: u32| l.s.m.extract(c, d, k);
        let words: Vec<(u32, V)> = match image {
            Some(kind) => {
                let one = self.s.m.i32(1);
                let w = field(self, 0);
                let (height, depth) = match kind {
                    1 => (one, one),
                    2 => (field(self, 1), one),
                    6 => (one, field(self, 1)),
                    _ => (field(self, 1), field(self, 2)),
                };
                let levels = if uav { one } else { field(self, 3) };
                let less = |l: &mut Self, x: V| l.s.m.bin(c, Bin::Sub, x, one);
                let (w, height, depth, levels) = (
                    less(self, w),
                    less(self, height),
                    less(self, depth),
                    less(self, levels),
                );
                let k = |l: &mut Self, v: u32| l.s.m.i32(v);
                let (k30, k2, k14, k16, mask) = (
                    k(self, 30),
                    k(self, 2),
                    k(self, 14),
                    k(self, 16),
                    k(self, 0x3FFF),
                );
                let d1 = self.s.m.bin(c, Bin::Shl, w, k30);
                let hi = self.s.m.bin(c, Bin::LShr, w, k2);
                let hi = self.s.m.bin(c, Bin::And, hi, mask);
                let ht = self.s.m.bin(c, Bin::Shl, height, k14);
                let d2 = self.s.m.bin(c, Bin::Or, hi, ht);
                let ty = [0, 8, 9, 0, 10, 0, 12, 13][kind as usize];
                let base = k(self, 0xFAC | ty << 28);
                let last = self.s.m.bin(c, Bin::Shl, levels, k16);
                let d3 = self.s.m.bin(c, Bin::Or, base, last);
                vec![(1, d1), (2, d2), (3, d3), (4, depth)]
            }
            None => {
                // A raw view counts bytes; the descriptor's record count is in elements.
                let mut n = field(self, 0);
                // Not the bytes a host raw view begins early by (`view_shift`),
                // nor the extra tail elements a host typed view reaches past
                // its declared count (`typed_tail_shift` using the exact
                // effective heap slot passed to `createHandleFromHeap`; a null
                // view counts none).
                let adjust = match props.0 & 0xFF {
                    11 => self.view_shift(&src)?,
                    10 => measured_slot.map(|slot| self.typed_tail_shift(&src, slot)),
                    _ => None,
                };
                if let Some(shift) = adjust {
                    let i32t = self.s.t.i32;
                    let most = self.s.op(c, "binary.i32", Attr::ReadNone, i32t, 39, &[n, shift]);
                    n = self.s.m.bin(c, Bin::Sub, most, shift);
                }
                let stride = used.map_or(0, |u| u.stride);
                let n = if props.0 & 0xFF == 11 && stride > 1 {
                    let k = self.s.m.i32(stride);
                    self.s.m.bin(c, Bin::UDiv, n, k)
                } else {
                    n
                };
                let mut words = vec![(2, n)];
                // Its address too, where the code computes with it and the
                // host can tell it.
                let computed = (0..2u8).any(|k| {
                    inst.write(Reg::S(code + first + k))
                        .is_some_and(|v| self.computed_with(v, 6))
                });
                if first == 0
                    && computed
                    && let Some((lo, hi)) = self.view_address(site)
                {
                    words.extend([(0, lo), (1, hi)]);
                }
                words
            }
        };
        for k in 0..count {
            let rel = k.wrapping_sub(u32::from(first));
            match words.iter().find(|w| w.0 == rel) {
                Some(&(_, x)) => self.write(inst, Reg::S(code + k as u8), x, None),
                None => {
                    if let Some(v) = inst.write(Reg::S(code + k as u8)) {
                        self.vals.insert(v, Val::Missing(OTHER));
                        self.stale.insert(v);
                    }
                }
            }
        }
        Ok(())
    }

    /// `s_load_dword*` from the program's constant table.
    fn code_smem(&mut self, inst: &Inst, a: Address) -> Result<(), Why> {
        let Fields::Smem {
            data: Some(Operand::Scalar { code, .. }),
            ..
        } = inst.fields
        else {
            return Err("a scalar load");
        };
        let count = match inst.name().strip_prefix("s_load_dword") {
            Some("") => 1u32,
            Some("x2") => 2,
            Some("x4") => 4,
            Some("x8") => 8,
            Some("x16") => 16,
            _ => return Err("a scalar load from the code"),
        };
        let c = self.cur;
        let mut addr = self.s.m.i32(a.offset);
        if let Some(value) = a.dynamic {
            let mut d = self.i32_of(value)?;
            // A term held per lane reached the address through
            // `v_readfirstlane_b32`: the first lane's.
            let per_lane = self.def_block.get(&value).is_some_and(|&b| {
                let writes = |i: &Inst| i.writes.iter().any(|w| w.1 == value && matches!(w.0, Reg::V(_)));
                self.x.p.blocks[b].insts.iter().any(writes)
            });
            if per_lane {
                self.s.flags |= flags::WAVE_OPS;
                let i32t = self.s.t.i32;
                d = self.s.op(c, "waveReadLaneFirst.i32", Attr::NoUnwind, i32t, 118, &[d]);
            }
            addr = self.s.m.bin(c, Bin::Add, addr, d);
        }
        for k in 0..count {
            let off = self.s.m.i32(4 * k);
            let at = self.s.m.bin(c, Bin::Add, addr, off);
            let x = self.code_dword(at)?;
            self.write(inst, Reg::S(code + k as u8), x, None);
        }
        Ok(())
    }

    /// Row `row` (16 bytes, four integers) of a constant buffer.
    fn cbuffer_row(&mut self, h: V, row: u32) -> V {
        let ri = self.s.m.i32(row);
        self.s.op(self.cur, "cbufferLoadLegacy.i32", Attr::ReadOnly, self.s.t.cbuf_ret, 59, &[h, ri])
    }

    /// The dword at a computed byte address of a constant buffer.
    fn cbuffer_dword(&mut self, h: V, a: V) -> V {
        let c = self.cur;
        let four = self.s.m.i32(4);
        let ri = self.s.m.bin(c, Bin::LShr, a, four);
        let r = self.s.op(
            c,
            "cbufferLoadLegacy.i32",
            Attr::ReadOnly,
            self.s.t.cbuf_ret,
            59,
            &[h, ri],
        );
        let two = self.s.m.i32(2);
        let three = self.s.m.i32(3);
        let comp = self.s.m.bin(c, Bin::LShr, a, two);
        let comp = self.s.m.bin(c, Bin::And, comp, three);
        let mut x = self.s.m.extract(c, r, 0);
        for j in 1..4 {
            let e = self.s.m.extract(c, r, j);
            let jc = self.s.m.i32(j);
            let is = self.s.m.cmp(c, pred::EQ, comp, jc);
            x = self.s.m.select(c, is, e, x);
        }
        x
    }

    /// `channels` channels of the element at byte `off` of raw buffer `h`,
    /// converted from the GFX10 buffer format `format` as the hardware's
    /// typed loads do (channels past the format's read 0, 0, 0, 1).
    // shortcut: the descriptor's channel swizzle is taken as the identity
    // (it is for raw views and the descriptors code builds), elements of 4
    // bytes or more as dword-aligned. Normalized codes of up to 16 bits give
    // the nearest float ([`Self::norm_quotient`]), not the host's quotient.
    fn format_load(&mut self, h: V, off: V, format: u8, channels: u32) -> Result<Vec<V>, Why> {
        let (bits, numeric) = buffer_format(format).ok_or("a buffer format")?;
        let c = self.cur;
        let total: u32 = bits.iter().sum();
        let (u, align) = (self.s.m.undef(self.s.t.i32), self.s.m.i32(4));
        let load = |l: &mut Self, at: V, n: u32| -> Vec<V> {
            let mask = l.s.m.i8((1u8 << n) - 1);
            let r = l.s.op(
                c,
                "rawBufferLoad.f32",
                Attr::ReadOnly,
                l.s.t.res_ret,
                139,
                &[h, at, u, mask, align],
            );
            (0..n)
                .map(|k| {
                    let x = l.s.m.extract(c, r, k);
                    l.as_int(x)
                })
                .collect()
        };
        let words = if total < 32 {
            // A byte or half inside the dword that holds it.
            let (not3, three) = (self.s.m.i32(!3), self.s.m.i32(3));
            let at = self.s.m.bin(c, Bin::And, off, not3);
            let w = load(self, at, 1)[0];
            let byte = self.s.m.bin(c, Bin::And, off, three);
            let sh = self.s.m.bin(c, Bin::Shl, byte, three);
            vec![self.s.m.bin(c, Bin::LShr, w, sh)]
        } else {
            load(self, off, total / 32)
        };
        let float = |l: &mut Self, f: V| l.as_int(f);
        let mut out = Vec::new();
        let mut at = 0;
        for &w in bits {
            let word = words[(at / 32) as usize];
            let field = if w == 32 {
                word
            } else {
                let sh = self.s.m.i32(at % 32);
                let t = self.s.m.bin(c, Bin::LShr, word, sh);
                let m = self.s.m.i32((1 << w) - 1);
                self.s.m.bin(c, Bin::And, t, m)
            };
            at += w;
            // Sign-extended from the field's top bit.
            let signed = |l: &mut Self| {
                if w == 32 {
                    return field;
                }
                let k = l.s.m.i32(32 - w);
                let t = l.s.m.bin(c, Bin::Shl, field, k);
                l.s.m.bin(c, Bin::AShr, t, k)
            };
            let f32t = self.s.t.f32;
            // A normalized format's ends are exactly 1.0 and -1.0, and every
            // code between gives the float nearest its quotient, as the
            // console's buffer unit converts it: the host's division is not
            // exact (AMD gave some codes one ulp off), and titles truncate
            // `x * (2^n - 1)` back to the code (a material index in a vertex
            // colour's alpha). (VIctory da82e444, by cool_fox 9a6c829d6.)
            let x = match numeric {
                Numeric::Unorm => {
                    let top = (1u64 << w) - 1;
                    let q = if w <= 16 {
                        let q = self.norm_quotient(field, w);
                        self.as_float(q)
                    } else {
                        let f = self.s.m.cast(c, Cast::UiToFp, field, f32t);
                        let max = self.s.m.f32((top as f32).to_bits());
                        self.s.m.bin(c, Bin::SDiv, f, max)
                    };
                    let (high, one) = (self.s.m.i32(top as u32), self.s.m.f32(1.0f32.to_bits()));
                    let at_top = self.s.m.cmp(c, pred::EQ, field, high);
                    let q = self.s.m.select(c, at_top, one, q);
                    float(self, q)
                }
                Numeric::Snorm => {
                    let s = signed(self);
                    let top = (1u32 << (w - 1)) - 1;
                    let q = if w <= 17 {
                        // The magnitude's quotient, signed (codes at and
                        // below -top are -1.0 below).
                        let (zero, sign) = (self.s.m.i32(0), self.s.m.i32(0x8000_0000));
                        let neg = self.s.m.cmp(c, pred::SLT, s, zero);
                        let minus = self.s.m.bin(c, Bin::Sub, zero, s);
                        let m = self.s.m.select(c, neg, minus, s);
                        let q = self.norm_quotient(m, w - 1);
                        let sign = self.s.m.select(c, neg, sign, zero);
                        let q = self.s.m.bin(c, Bin::Or, q, sign);
                        self.as_float(q)
                    } else {
                        let f = self.s.m.cast(c, Cast::SiToFp, s, f32t);
                        let max = self.s.m.f32((top as f32).to_bits());
                        self.s.m.bin(c, Bin::SDiv, f, max)
                    };
                    // The lowest value is -1.0 too, as is the one above it.
                    let (high, one) = (self.s.m.i32(top), self.s.m.f32(1.0f32.to_bits()));
                    let at_top = self.s.m.cmp(c, pred::SGE, s, high);
                    let q = self.s.m.select(c, at_top, one, q);
                    let low = self.s.m.i32(top.wrapping_neg());
                    let minus_one = self.s.m.f32((-1.0f32).to_bits());
                    let at_bottom = self.s.m.cmp(c, pred::SLE, s, low);
                    let q = self.s.m.select(c, at_bottom, minus_one, q);
                    float(self, q)
                }
                Numeric::Uscaled => {
                    let f = self.s.m.cast(c, Cast::UiToFp, field, f32t);
                    float(self, f)
                }
                Numeric::Sscaled => {
                    let s = signed(self);
                    let f = self.s.m.cast(c, Cast::SiToFp, s, f32t);
                    float(self, f)
                }
                Numeric::Uint => field,
                Numeric::Sint => signed(self),
                Numeric::Float if w == 32 => field,
                Numeric::Float => {
                    let h = match half_shift(w) {
                        0 => field,
                        k => {
                            let sh = self.s.m.i32(k);
                            self.s.m.bin(c, Bin::Shl, field, sh)
                        }
                    };
                    let f = self
                        .s
                        .op(c, "legacyF16ToF32", Attr::ReadNone, f32t, 131, &[h]);
                    float(self, f)
                }
            };
            out.push(x);
        }
        let one = match numeric {
            Numeric::Uint | Numeric::Sint => 1,
            _ => 1.0f32.to_bits(),
        };
        for k in out.len() as u32..channels {
            out.push(self.s.m.i32(if k == 3 { one } else { 0 }));
        }
        out.truncate(channels as usize);
        Ok(out)
    }

    /// The bits of the float nearest to `a / d`, `d = 2^w - 1`, for codes
    /// `0 <= a < d` and `w <= 16`: what the console's buffer unit gives for
    /// a normalized code. The host's division is not exact (the RX 6700 XT
    /// returns 8-bit codes one ulp high and some 16-bit codes one ulp low),
    /// and titles truncate `x * d` back to the code (a material index in a
    /// vertex colour's alpha), which a quotient one ulp low turns into the
    /// code below. (VIctory da82e444, by cool_fox 9a6c829d6.)
    ///
    /// `Q = floor(a * 2^32 / d) = a * K + floor(a * r / d)` with `K =
    /// floor(2^32 / d)` and `r = 2^32 mod d` (no division when `r` is 1:
    /// widths dividing 32). `a / d` is never exact for `0 < a < d` (`d`
    /// odd, `r` coprime to it), so `Q` rounds to 24 bits up exactly when
    /// its highest dropped bit is set, and the result is that integer (at
    /// most 2^24, so its conversion is exact on any host) scaled by a power
    /// of two; `Q` itself when it fits, the quotient's further bits then
    /// lying below half an ulp. That holds for every code of every width but
    /// 11 and 12 (checked for all codes of widths 2 to 16, `buffer_tests`),
    /// which take [`Self::exact_norm`]. The host's conversion of a larger
    /// integer is not relied on: WARP rounds those above 2^31 otherwise.
    fn norm_quotient(&mut self, a: V, w: u32) -> V {
        if matches!(w, 11 | 12) {
            return self.exact_norm(a, w);
        }
        let c = self.cur;
        let d = (1u64 << w) - 1;
        let (kk, r) = ((1u64 << 32) / d, (1u64 << 32) % d);
        let k = |l: &mut Self, v: u64| l.s.m.i32(v as u32);
        let (one, kv) = (k(self, 1), k(self, kk));
        let mut q = self.s.m.bin(c, Bin::Mul, a, kv);
        if r != 1 {
            let (rv, dv) = (k(self, r), k(self, d));
            let t = self.s.m.bin(c, Bin::Mul, a, rv);
            let more = self.s.m.bin(c, Bin::UDiv, t, dv);
            q = self.s.m.bin(c, Bin::Add, q, more);
        }
        // The bits to drop (1 to 8) from the exponent of `q >> 8`, which
        // converts exactly (fewer than 25 bits); none when `q` fits.
        let k8 = k(self, 8);
        let top = self.s.m.bin(c, Bin::LShr, q, k8);
        let top = self.s.m.cast(c, Cast::UiToFp, top, self.s.t.f32);
        let top = self.as_int(top);
        let k23 = k(self, 23);
        let e = self.s.m.bin(c, Bin::LShr, top, k23);
        let bias = k(self, 127 + 15);
        let shift = self.s.m.bin(c, Bin::Sub, e, bias);
        let (zero, b24) = (k(self, 0), k(self, 1 << 24));
        let fits = self.s.m.cmp(c, pred::IULT, q, b24);
        let shift = self.s.m.select(c, fits, zero, shift);
        // Rounded up when the highest dropped bit is set: `a / d` is never
        // exact, so a dropped half is more than half, never a tie.
        let up = self.s.m.bin(c, Bin::Shl, q, one);
        let up = self.s.m.bin(c, Bin::LShr, up, shift);
        let up = self.s.m.bin(c, Bin::And, up, one);
        let m = self.s.m.bin(c, Bin::LShr, q, shift);
        let m = self.s.m.bin(c, Bin::Add, m, up);
        // At most 2^24: exact as a float, and so its scale by 2^(shift - 32).
        let f = self.s.m.cast(c, Cast::UiToFp, m, self.s.t.f32);
        let b95 = k(self, 127 - 32);
        let scale = self.s.m.bin(c, Bin::Add, shift, b95);
        let scale = self.s.m.bin(c, Bin::Shl, scale, k23);
        let scale = self.as_float(scale);
        let f = self.s.m.bin(c, Bin::Mul, f, scale);
        self.as_int(f)
    }

    /// [`Self::norm_quotient`] in integers only, for any width up to 16: `Q`
    /// as there, 8 more bits when that leaves fewer than 25 (codes of wide
    /// formats near 0), then rounded to 24 bits to nearest even with the
    /// remainder as sticky bit, and assembled as float bits.
    fn exact_norm(&mut self, a: V, w: u32) -> V {
        let c = self.cur;
        let d = (1u64 << w) - 1;
        let (kk, r) = ((1u64 << 32) / d, (1u64 << 32) % d);
        let k = |l: &mut Self, v: u64| l.s.m.i32(v as u32);
        let (one, zero, dv, k8) = (k(self, 1), k(self, 0), k(self, d), k(self, 8));
        let kv = k(self, kk);
        let mut q = self.s.m.bin(c, Bin::Mul, a, kv);
        let mut rem = a;
        if r != 1 {
            let rv = k(self, r);
            let t = self.s.m.bin(c, Bin::Mul, a, rv);
            let more = self.s.m.bin(c, Bin::UDiv, t, dv);
            q = self.s.m.bin(c, Bin::Add, q, more);
            rem = self.s.m.bin(c, Bin::URem, t, dv);
        }
        // The exponent's bias less the 32 (or 40) fraction bits of `q`; the
        // shift below is added.
        let mut bias = k(self, 127 + 23 - 32);
        if kk < 1 << 24 {
            // Fewer than 25 bits for the smallest codes: 8 more.
            let t = self.s.m.bin(c, Bin::Shl, rem, k8);
            let more = self.s.m.bin(c, Bin::UDiv, t, dv);
            let rest = self.s.m.bin(c, Bin::URem, t, dv);
            let wide = self.s.m.bin(c, Bin::Shl, q, k8);
            let wide = self.s.m.bin(c, Bin::Or, wide, more);
            let limit = k(self, 1 << 24);
            let small = self.s.m.cmp(c, pred::IULT, q, limit);
            q = self.s.m.select(c, small, wide, q);
            rem = self.s.m.select(c, small, rest, rem);
            let b40 = k(self, 127 + 23 - 40);
            bias = self.s.m.select(c, small, b40, bias);
        }
        // Bits to drop: the bit length less 24, 1 to 8.
        let mut shift = one;
        for bit in 25..32 {
            let at = k(self, 1 << bit);
            let ge = self.s.m.cmp(c, pred::IUGE, q, at);
            let add = self.s.m.select(c, ge, one, zero);
            shift = self.s.m.bin(c, Bin::Add, shift, add);
        }
        let mant = self.s.m.bin(c, Bin::LShr, q, shift);
        let below = self.s.m.bin(c, Bin::Sub, shift, one);
        let half = self.s.m.bin(c, Bin::LShr, q, below);
        let half = self.s.m.bin(c, Bin::And, half, one);
        let low = self.s.m.bin(c, Bin::Shl, one, below);
        let low = self.s.m.bin(c, Bin::Sub, low, one);
        let low = self.s.m.bin(c, Bin::And, q, low);
        let rest = self.s.m.bin(c, Bin::Or, low, rem);
        let sticky = self.s.m.cmp(c, pred::NE, rest, zero);
        let odd = self.s.m.bin(c, Bin::And, mant, one);
        let tie = self.s.m.select(c, sticky, one, odd);
        let up = self.s.m.bin(c, Bin::And, half, tie);
        let mant = self.s.m.bin(c, Bin::Add, mant, up);
        // Rounding up to 2^24 moves to the next exponent.
        let k24 = k(self, 24);
        let carry = self.s.m.bin(c, Bin::LShr, mant, k24);
        let mant = self.s.m.bin(c, Bin::LShr, mant, carry);
        let e = self.s.m.bin(c, Bin::Add, bias, shift);
        let e = self.s.m.bin(c, Bin::Add, e, carry);
        let k23 = k(self, 23);
        let e = self.s.m.bin(c, Bin::Shl, e, k23);
        let fraction = k(self, 0x7F_FFFF);
        let m = self.s.m.bin(c, Bin::And, mant, fraction);
        let bits = self.s.m.bin(c, Bin::Or, e, m);
        let is_zero = self.s.m.cmp(c, pred::EQ, a, zero);
        self.s.m.select(c, is_zero, zero, bits)
    }

    /// The byte offset a buffer descriptor built around a root descriptor adds
    /// (constant and computed parts); none for other descriptors.
    fn built_offset(&mut self, src: &Source) -> Result<(u32, Option<V>), Why> {
        match src {
            Source::Built { address, .. } => {
                let mut x = match address.dynamic {
                    Some(v) => Some(self.i32_of(v)?),
                    None => None,
                };
                if let Some(bias) = self.root_bias(address.param) {
                    x = Some(match x {
                        Some(d) => self.s.m.bin(self.cur, Bin::Add, d, bias),
                        None => bias,
                    });
                }
                Ok((address.offset, x))
            }
            _ => Ok((0, None)),
        }
    }

    /// For a root view the host binds as a raw view that may begin before
    /// the title's address (`shader.rs` `USER_VIEW_BIAS`): the bytes to add
    /// to offsets through it. Every root UAV, and the root SRVs of programs
    /// with a spilled user-data table (the others keep the views they
    /// have).
    fn root_bias(&mut self, param: usize) -> Option<V> {
        use super::shader::USER_VIEW_BIAS;
        let rp = *self.x.native.layout.get(param)?;
        if rp.root != RootType::Descriptor {
            return None;
        }
        let kind = self
            .x
            .native
            .used
            .iter()
            .find(|u| u.user_data == rp.user_data)
            .map(|u| u.kind);
        let biased = match kind {
            Some(ResourceType::Uav) => true,
            Some(ResourceType::Srv) => crate::spill::is_spilled(self.x.native),
            _ => false,
        };
        biased.then(|| self.host_word(RootType::Other(USER_VIEW_BIAS), rp.slot, 0))
    }

    /// The used-resource entry a descriptor loaded from a table falls in.
    fn used_kind(&self, src: &Source) -> Option<&'a UsedResource> {
        if let Source::Phi { args, .. } | Source::Select { args, .. } | Source::Lanes { args, .. } =
            src
        {
            return self.used_kind(args.first()?);
        }
        if let Source::LanePhi { args, .. } = src {
            return args.iter().flatten().find_map(|a| self.used_kind(a));
        }
        if let Source::Built { address, .. } = src {
            let rp = self.x.native.layout.get(address.param)?;
            return self
                .x
                .native
                .used
                .iter()
                .find(|u| u.root == RootType::Descriptor && u.user_data == rp.user_data);
        }
        let (Source::Loaded { load, first } | Source::Fetched { load, first }) = src else {
            return None;
        };
        let a = self.scalar.get(load)?;
        let rp = self.x.native.layout.get(a.param)?;
        if rp.root != RootType::Table {
            return None;
        }
        let dword = (a.offset / 4) + u32::from(*first);
        self.x
            .native
            .used
            .iter()
            .filter(|u| {
                u.root == RootType::Table
                    && u.user_data == rp.user_data
                    && u.table_offset_dwords <= dword
            })
            .max_by_key(|u| u.table_offset_dwords)
    }

    /// A handle for the descriptor `src` read at `site`.
    fn handle(
        &mut self,
        site: Site,
        src: &Source,
        sampler: bool,
        props: (u32, u32),
    ) -> Result<V, Why> {
        self.handle_with_slot(site, src, sampler, props).map(|(h, _)| h)
    }

    /// Like [`Self::handle`], also returning the effective heap slot index passed
    /// to `createHandleFromHeap` when the handle comes from a descriptor heap.
    fn handle_with_slot(
        &mut self,
        site: Site,
        src: &Source,
        sampler: bool,
        props: (u32, u32),
    ) -> Result<(V, Option<V>), Why> {
        match src {
            Source::Loaded { load, first } => {
                let key = (self.cur, *load, *first, sampler, props);
                if let Some(&(h, slot)) = self.handles.get(&key) {
                    return Ok((h, Some(slot)));
                }
                let index = self.heap_index(*load, *first, sampler)?;
                let index = self.listed(src, index, sampler, props);
                // A waterfall loop's load at the first lane's offset reads
                // each lane's own entry (see `resource::Waterfall`).
                let per_lane = self.x.res.waterfall.loads.contains(load);
                let (h, slot) = self
                    .s
                    .heap_handle_at(self.cur, index, sampler, per_lane, props);
                self.handles.insert(key, (h, slot));
                Ok((h, Some(slot)))
            }
            Source::Constant(words) if sampler => {
                let words: [u32; 4] = words
                    .get(..4)
                    .and_then(|w| w.try_into().ok())
                    .ok_or("a sampler constant")?;
                // Keyed by the words and the comparison: one sampler used with
                // and without comparison is two static samplers, each of the
                // kind its operations need (#250).
                let cmp = props.0 & 0x8000 != 0;
                let cmps = self.s.cmp_samplers;
                let found = (0..self.samplers.len())
                    .position(|n| self.samplers[n] == words && (cmps >> n & 1 != 0) == cmp);
                let n = match found {
                    Some(n) => n,
                    None => {
                        let n = self.samplers.len();
                        if n >= 64 {
                            return Err("more than 64 immediate samplers");
                        }
                        self.samplers.push(words);
                        if cmp {
                            self.s.cmp_samplers |= 1 << n;
                        }
                        n
                    }
                };
                Ok((self.s.sampler_handle(self.cur, n as u32), None))
            }
            Source::Constant(_) => Err("a constant resource descriptor"),
            Source::Built { address, .. } => {
                let rp = *self
                    .x
                    .native
                    .layout
                    .get(address.param)
                    .ok_or("a descriptor built around a table in the code")?;
                let kind = self
                    .x
                    .native
                    .used
                    .iter()
                    .find(|u| u.user_data == rp.user_data)
                    .map(|u| u.kind);
                let h = match (rp.root, kind, props.0) {
                    (RootType::Descriptor, Some(ResourceType::Cbv) | None, 13) => {
                        self.s.root_cbv_handle(rp.slot)
                    }
                    (RootType::Descriptor, Some(ResourceType::Srv), 11) => {
                        self.s.root_srv_handle(rp.slot)
                    }
                    // A root UAV: a raw buffer whether the access reads
                    // (11) or writes (11 with the UAV bit). Indexed
                    // accesses reach here as raw ones at index times the
                    // entry's stride (`buffer`).
                    (RootType::Descriptor, Some(ResourceType::Uav), 11 | 0x100b) => {
                        self.s.root_uav_handle(rp.slot)
                    }
                    (RootType::Descriptor, Some(ResourceType::Srv), 0x100b) => {
                        return Err("a write through a root SRV");
                    }
                    _ => return Err("a typed root view"),
                };
                Ok((h, None))
            }
            Source::Phi { block, args } => {
                let _ = site;
                let phi = self.descriptor_phi(*block, args, sampler, 8)?;
                let phi = self.listed(src, phi, sampler, props);
                let (h, slot) = self.s.heap_handle_at(self.cur, phi, sampler, false, props);
                Ok((h, Some(slot)))
            }
            Source::Select { scc, args } => {
                let index = self.select_index(*scc, args, sampler)?;
                let index = self.listed(src, index, sampler, props);
                let (h, slot) = self.s.heap_handle_at(self.cur, index, sampler, false, props);
                Ok((h, Some(slot)))
            }
            Source::Fetched { .. } | Source::Lanes { .. } | Source::LanePhi { .. } => {
                // A descriptor each lane has its own of (a waterfall loop
                // reads it from the first active lane): each lane's heap
                // index, non-uniform.
                let index = self.lane_heap_index(src, sampler)?;
                let index = self.listed(src, index, sampler, props);
                let (h, slot) = self.s.heap_handle_at(self.cur, index, sampler, true, props);
                Ok((h, Some(slot)))
            }
        }
    }

    /// The heap slot of the view handle with `props` that `index`, the
    /// word of `src`, makes, in the current block. A raw handle of a shader
    /// view read through a table's list takes the word either way
    /// ([`Self::in_heap`]): the heap view's slot where the word names bytes
    /// in it, and the view's shift ([`Self::view_shift`]) is then their
    /// offset. Every other handle takes the word as a slot, and what `src`
    /// may name of a table is noted for the host
    /// ([`super::HostShader::slot_views`]).
    fn listed(&mut self, src: &Source, index: V, sampler: bool, props: (u32, u32)) -> V {
        if sampler {
            return index;
        }
        if props != (11, 0) {
            self.note_slot(src);
            return index;
        }
        if self.through_tables(src, false) { self.in_heap(index).1 } else { index }
    }

    /// Whether the dwords the descriptor load `inst` at `site` writes are
    /// read as numbers: as an operand of an instruction that does not take
    /// them as its descriptor (the uses of [`crate::resource::Descriptor`]),
    /// directly or through phis. A copy or a spill of them counts: what
    /// reads the copy is not followed.
    fn read_as_numbers(&self, site: Site, inst: &Inst) -> bool {
        let p = self.x.p;
        let r = &self.readers;
        // What the load writes, and every phi that merges one of those (the least set closed
        // under that).
        let mut values: HashSet<Value> = inst.writes.iter().map(|w| w.1).collect();
        let mut work: Vec<Value> = values.iter().copied().collect();
        while let Some(v) = work.pop() {
            for &phi in r.phis.get(&v).into_iter().flatten() {
                if values.insert(phi) {
                    work.push(phi);
                }
            }
        }
        let none = HashSet::new();
        let takes = r.taken.get(&site).unwrap_or(&none);
        values.iter().flat_map(|v| r.insts.get(v).into_iter().flatten()).any(|&(b, i)| {
            let at = &p.blocks[b].insts[i];
            !takes.contains(&(b, i)) && {
                let operands = crate::ir::operand_reads(p, at);
                at.reads.iter().any(|r| values.contains(&r.1) && operands.contains(&r.0))
            }
        })
    }

    /// The word of what `src` names is taken as a view's slot alone (a
    /// handle that is no raw shader view's, a measure of the view). For
    /// [`super::HostShader::slot_views`]: the table entry the code loads
    /// from a fixed place; every entry of the table where the place is not
    /// fixed (an offset the code computes, a lane's own entry).
    fn note_slot(&mut self, src: &Source) {
        for leaf in src.leaves() {
            let (Source::Loaded { load, first } | Source::Fetched { load, first }) = leaf else {
                continue;
            };
            let Some(a) = self.scalar.get(load) else {
                continue;
            };
            let Some(rp) = self.x.native.layout.get(a.param) else {
                continue;
            };
            if rp.root != RootType::Table {
                continue;
            }
            let fixed = matches!(leaf, Source::Loaded { .. })
                && a.dynamic.is_none()
                && !self.x.res.waterfall.loads.contains(load);
            let entry = if fixed { (a.offset / 4 + u32::from(*first)) / 8 } else { super::EVERY_ENTRY };
            self.slot_entries.insert((rp.slot, entry));
        }
    }

    /// A table list's word `entry` read either way, in the current block:
    /// whether its top bit says the bytes lie in the heap view
    /// ([`super::shader::CONSTANTS_IN_HEAP`],
    /// [`super::shader::BYTES_IN_HEAP`]); the heap slot of the raw view to
    /// read them through, the heap view's then and else the word; and the
    /// byte at which they begin in the heap view (the low 28 bits, in units
    /// of 16 bytes), which means nothing otherwise.
    fn in_heap(&mut self, entry: V) -> (V, V, V) {
        let c = self.cur;
        let zero = self.s.m.i32(0);
        let top = self.s.m.i32(31);
        let flag = self.s.m.bin(c, Bin::LShr, entry, top);
        let in_heap = self.s.m.cmp(c, pred::NE, flag, zero);
        let heap_view = self.s.m.i32(super::shader::heap_view_slot());
        let slot = self.s.m.select(c, in_heap, heap_view, entry);
        // (The shift drops the flag: offsets are below 2^32 bytes.)
        let four = self.s.m.i32(4);
        let offset = self.s.m.bin(c, Bin::Shl, entry, four);
        (in_heap, slot, offset)
    }

    /// Whether a descriptor `src` picks from is loaded through a root
    /// parameter of type `Table` (`all`: every one of them).
    fn through_tables(&self, src: &Source, all: bool) -> bool {
        let mut leaves = Vec::new();
        fn walk<'s>(src: &'s Source, leaves: &mut Vec<&'s Source>) {
            match src {
                Source::Phi { args, .. } | Source::Select { args, .. } | Source::Lanes { args, .. } => {
                    args.iter().for_each(|a| walk(a, leaves));
                }
                Source::LanePhi { args, .. } => args.iter().flatten().for_each(|a| walk(a, leaves)),
                _ => leaves.push(src),
            }
        }
        walk(src, &mut leaves);
        let tabled = |leaf: &&Source| match leaf {
            Source::Loaded { load, .. } | Source::Fetched { load, .. } => self
                .scalar
                .get(load)
                .and_then(|a| self.x.native.layout.get(a.param))
                .is_some_and(|p| p.root == RootType::Table),
            _ => false,
        };
        if all {
            !leaves.is_empty() && leaves.iter().all(tabled)
        } else {
            leaves.iter().any(tabled)
        }
    }

    /// The constants of the constant view `src` names in a descriptor
    /// table, in the current block: the handle of a raw buffer view that
    /// holds them and the byte in it at which they begin (a multiple of
    /// 16). None for a constant view that is not a table's (a root view, a
    /// descriptor the program picks from the view heap by an index it
    /// computes): those are constant buffer views of the host.
    ///
    /// The console code reads constants with scalar loads from the address
    /// in the view's descriptor; here the dword the stage's lists hold for
    /// a table's constant view ([`super::shader::SLOT_TABLES`]) says where
    /// its bytes lie. With the top bit set
    /// ([`super::shader::CONSTANTS_IN_HEAP`]) they are in title memory the
    /// card reads in place: the low 28 bits are their offset, in units of 16
    /// bytes, in the raw view of that memory at view-heap slot
    /// [`super::shader::heap_view_slot`]. Otherwise the dword is the heap
    /// slot of a raw view that begins at the constants.
    ///
    /// With [`with_constant_buffers`], a read whose bytes end at `end`
    /// (fixed in the code, within a constant buffer's 64 KiB) of a view the
    /// code loads from a fixed place in its table: the handle of the
    /// constant buffer the host binds for that place
    /// ([`super::HostShader::table_cbvs`]) and no byte: the buffer begins
    /// at the constants. Reads at offsets the code computes stay raw loads
    /// (a constant buffer has an end, the view in title memory has none),
    /// as do the views past [`super::TABLE_CBVS_MOST`].
    fn table_constants(&mut self, src: &Source, end: Option<u32>) -> Result<Option<(V, Option<V>)>, Why> {
        if !self.through_tables(src, false) {
            return Ok(None);
        }
        if !self.through_tables(src, true) {
            return Err("a constant view chosen between a table's and another descriptor");
        }
        if CONSTANT_BUFFERS.get()
            && end.is_some_and(|end| end <= 0x1_0000)
            && let Source::Loaded { load, .. } = src
            && !self.x.res.waterfall.loads.contains(load)
            && let Some(place) = self.table_place(src)
            && let Some(h) = self.s.table_cbv_handle(place)
        {
            return Ok(Some((h, None)));
        }
        let (entry, per_lane) = match src {
            Source::Loaded { load, first } => {
                let key = (self.cur, *load, *first);
                if let Some(&(h, at)) = self.constants.get(&key) {
                    return Ok(Some((h, Some(at))));
                }
                let entry = self.heap_index(*load, *first, false)?;
                // A waterfall loop's load at the first lane's offset reads
                // each lane's own entry (see `resource::Waterfall`).
                (entry, self.x.res.waterfall.loads.contains(load))
            }
            Source::Phi { block, args } => (self.descriptor_phi(*block, args, false, 8)?, false),
            Source::Select { scc, args } => (self.select_index(*scc, args, false)?, false),
            Source::Fetched { .. } | Source::Lanes { .. } | Source::LanePhi { .. } => {
                (self.lane_heap_index(src, false)?, true)
            }
            Source::Built { .. } | Source::Constant(_) => return Ok(None),
        };
        let c = self.cur;
        let zero = self.s.m.i32(0);
        let (in_heap, slot, offset) = self.in_heap(entry);
        let at = self.s.m.select(c, in_heap, offset, zero);
        let h = self.s.heap_handle(c, slot, false, per_lane, (11, 0));
        if let Source::Loaded { load, first } = src {
            self.constants.insert((c, *load, *first), (h, at));
        }
        Ok(Some((h, Some(at))))
    }

    /// The 16 bytes of row `row` of the constants at byte `at` of raw
    /// buffer `h` ([`Self::table_constants`]), as the load's result: four
    /// floats to read as integers.
    fn constants_row(&mut self, h: V, at: V, row: u32) -> V {
        let c = self.cur;
        let k = self.s.m.i32(row << 4);
        let byte = self.s.m.bin(c, Bin::Add, at, k);
        let iu = self.s.m.undef(self.s.t.i32);
        let mask = self.s.m.i8(15);
        let align = self.s.m.i32(4);
        self.s.op(
            c,
            "rawBufferLoad.f32",
            Attr::ReadOnly,
            self.s.t.res_ret,
            139,
            &[h, byte, iu, mask, align],
        )
    }

    /// The dword at the computed byte `a` (taken down to a dword's start,
    /// as a constant buffer's rows are read) of the constants at byte `at`
    /// of raw buffer `h` ([`Self::table_constants`]).
    fn constants_dword(&mut self, h: V, at: V, a: V) -> V {
        let c = self.cur;
        let whole = self.s.m.i32(!3);
        let a = self.s.m.bin(c, Bin::And, a, whole);
        let byte = self.s.m.bin(c, Bin::Add, at, a);
        let iu = self.s.m.undef(self.s.t.i32);
        let mask = self.s.m.i8(1);
        let align = self.s.m.i32(4);
        let r = self.s.op(
            c,
            "rawBufferLoad.f32",
            Attr::ReadOnly,
            self.s.t.res_ret,
            139,
            &[h, byte, iu, mask, align],
        );
        let x = self.s.m.extract(c, r, 0);
        self.as_int(x)
    }

    /// A read of the table's constant view `src` names, for
    /// [`super::HostShader::constant_reads`]: of its bytes up to `end`, or
    /// (`None`) at an offset the code computes. A view the code does not
    /// load from a fixed place in its table is not noted.
    fn note_constants(&mut self, src: &Source, end: Option<u32>) {
        let Some(place) = self.table_place(src) else {
            return;
        };
        let e = self.constant_reads.entry(place).or_insert((0, 0));
        match end {
            Some(end) => e.0 = e.0.max(end),
            None => e.1 += 1,
        }
    }

    /// The heap index of a descriptor chosen by SCC (uniform) between two
    /// loaded ones, in the current block.
    fn select_index(&mut self, scc: Value, args: &[Source], sampler: bool) -> Result<V, Why> {
        let [
            Source::Loaded { load: a, first: fa },
            Source::Loaded { load: b, first: fb },
        ] = args[..]
        else {
            return Err("a descriptor chosen by a condition");
        };
        let cond = match self.get(scc)? {
            Val::Bit(x) => x,
            _ => return Err("SCC without a value"),
        };
        let set = self.heap_index(a, fa, sampler)?;
        let clear = self.heap_index(b, fb, sampler)?;
        Ok(self.s.m.select(self.cur, cond, set, clear))
    }

    /// The heap index a descriptor phi picks. Each predecessor computes its
    /// heap index at its end and the join picks one with a phi; a
    /// predecessor whose descriptor is itself chosen by control flow (a
    /// phi of an earlier join, which dominates it) gives that join's phi,
    /// at most `depth` joins deep.
    fn descriptor_phi(
        &mut self,
        block: usize,
        args: &[Source],
        sampler: bool,
        depth: u32,
    ) -> Result<V, Why> {
        const WHY: Why = "a descriptor chosen by control flow";
        let p = self.x.p;
        let mut incoming = Vec::new();
        for (&q, arg) in p.blocks[block].preds.iter().zip(args) {
            if self.block[q].is_none() {
                continue;
            }
            let tail = self.tail[q].ok_or(WHY)?;
            let at = self.edges.get(&(q, block)).copied().unwrap_or(tail);
            let index = match arg {
                Source::Loaded { load, first } => {
                    let here = std::mem::replace(&mut self.cur, at);
                    let index = self.heap_index(*load, *first, sampler);
                    self.cur = here;
                    index?
                }
                Source::Phi { block: inner, args: inner_args } if depth > 0 => {
                    self.descriptor_phi(*inner, inner_args, sampler, depth - 1)?
                }
                _ => return Err(WHY),
            };
            incoming.push((index, at));
        }
        let join = self.block[block].ok_or(WHY)?;
        let phi = self.s.m.phi(join, self.s.t.i32);
        self.s.m.set_phi(phi, incoming);
        Ok(phi)
    }

    /// By hash ([`super::by_hash::CHOSEN_SAMPLERS`]): for a sampler `src` that control flow picks
    /// from immediate samplers (a phi whose every edge gives one), a handle for each sampler it
    /// can be, in the current block, and the number among them of the one the lanes came by: a
    /// phi at the join of each edge's number, its incoming values placed as in
    /// [`Self::descriptor_phi`]. `None` for any other sampler, or with the list off.
    fn chosen_samplers(
        &mut self,
        site: Site,
        src: &Source,
        props: (u32, u32),
    ) -> Result<Option<(Vec<V>, V)>, Why> {
        const WHY: Why = "a descriptor chosen by control flow";
        let Source::Phi { block, args } = src else {
            return Ok(None);
        };
        if !super::by_hash::current_lowering().chosen_samplers
            || !args.iter().all(|a| matches!(a, Source::Constant(w) if w.len() >= 4))
        {
            return Ok(None);
        }
        let p = self.x.p;
        let mut kinds: Vec<&Source> = Vec::new();
        let mut handles = Vec::new();
        let mut incoming = Vec::new();
        for (&q, arg) in p.blocks[*block].preds.iter().zip(args) {
            if self.block[q].is_none() {
                continue;
            }
            let tail = self.tail[q].ok_or(WHY)?;
            let at = self.edges.get(&(q, *block)).copied().unwrap_or(tail);
            let n = match kinds.iter().position(|k| *k == arg) {
                Some(n) => n,
                None => {
                    handles.push(self.handle(site, arg, true, props)?);
                    kinds.push(arg);
                    kinds.len() - 1
                }
            };
            incoming.push((self.s.m.i32(n as u32), at));
        }
        if handles.is_empty() {
            return Err(WHY);
        }
        let join = self.block[*block].ok_or(WHY)?;
        let phi = self.s.m.phi(join, self.s.t.i32);
        self.s.m.set_phi(phi, incoming);
        Ok(Some((handles, phi)))
    }

    /// The bytes per element of the buffer view `src` names, if the program
    /// picks it from the view heap at an index it computes (root type
    /// `ResourceHeap`): read from the host's table by heap slot in the
    /// current block, without the bits that say more of the view
    /// ([`super::shader::VIEW_STRIDE_BITS`]).
    fn slot_stride(&mut self, src: &Source) -> Result<Option<V>, Why> {
        let word = self.slot_word(src)?;
        Ok(word.map(|word| {
            let bits = self.s.m.i32(super::shader::VIEW_STRIDE_BITS);
            self.s.m.bin(self.cur, Bin::And, word, bits)
        }))
    }

    /// Whether the typed buffer view `src` names is one of an integer format,
    /// and whether a signed one ([`super::shader::VIEW_INTEGER`]), as
    /// [`Self::slot_stride`] reads the host's table (`None`: a view the
    /// program does not pick from the heap).
    fn integer_view(&mut self, src: &Source) -> Result<Option<(V, V)>, Why> {
        let Some(word) = self.slot_word(src)? else {
            return Ok(None);
        };
        let c = self.cur;
        let zero = self.s.m.i32(0);
        let [int, signed] = [super::shader::VIEW_INTEGER, super::shader::VIEW_SIGNED].map(|bit| {
            let bit = self.s.m.i32(bit);
            let x = self.s.m.bin(c, Bin::And, word, bit);
            self.s.m.cmp(c, pred::NE, x, zero)
        });
        Ok(Some((int, signed)))
    }

    /// The host's dword for the buffer view `src` names, if the program
    /// picks it from the view heap: its stride and kind
    /// ([`super::shader::SLOT_STRIDES`]), in the current block.
    fn slot_word(&mut self, src: &Source) -> Result<Option<V>, Why> {
        let Source::Loaded { load, first } = src else {
            return Ok(None);
        };
        let heap = self
            .scalar
            .get(load)
            .and_then(|a| self.x.native.layout.get(a.param))
            .is_some_and(|p| p.root == RootType::ResourceHeap);
        if !heap {
            return Ok(None);
        }
        let key = (self.cur, *load, *first);
        if let Some(&v) = self.strides.get(&key) {
            return Ok(Some(v));
        }
        let c = self.cur;
        let slot = self.heap_index(*load, *first, false)?;
        // Inside the table whatever the index (lanes that do not run
        // compute one too): a root view has no bounds of its own.
        let last = self.s.m.i32(super::shader::SLOT_STRIDES_COUNT - 1);
        let i32t = self.s.t.i32;
        let slot = self.s.op(c, "binary.i32", Attr::ReadNone, i32t, 40, &[slot, last]);
        let two = self.s.m.i32(2);
        let byte = self.s.m.bin(c, Bin::Shl, slot, two);
        let h = self.s.root_srv_handle(super::shader::SLOT_STRIDES);
        let iu = self.s.m.undef(self.s.t.i32);
        let mask = self.s.m.i8(1);
        let align = self.s.m.i32(4);
        let r = self.s.op(
            c,
            "rawBufferLoad.f32",
            Attr::ReadOnly,
            self.s.t.res_ret,
            139,
            &[h, byte, iu, mask, align],
        );
        let f = self.s.m.extract(c, r, 0);
        let v = self.as_int(f);
        self.strides.insert(key, v);
        Ok(Some(v))
    }

    /// The bytes by which the raw view of the buffer descriptor `src` begins
    /// before the console's view (`shader.rs` `SLOT_SHIFTS`), for a
    /// descriptor from a table or the view heap: read from the host's table
    /// by the heap slot the handle is made from, in the current block. None
    /// for root views (their bias is [`Self::root_bias`]) and constant
    /// descriptors.
    fn view_shift(&mut self, src: &Source) -> Result<Option<V>, Why> {
        let index = match src {
            Source::Built { .. } | Source::Constant(_) => return Ok(None),
            Source::Loaded { load, first } => {
                let key = (self.cur, *load, *first);
                if let Some(&v) = self.shifts.get(&key) {
                    return Ok(Some(v));
                }
                let index = self.heap_index(*load, *first, false)?;
                let v = self.listed_shift(src, index);
                self.shifts.insert(key, v);
                return Ok(Some(v));
            }
            Source::Phi { block, args } => self.descriptor_phi(*block, args, false, 8)?,
            Source::Select { scc, args } => self.select_index(*scc, args, false)?,
            Source::Fetched { .. } | Source::Lanes { .. } | Source::LanePhi { .. } => {
                self.lane_heap_index(src, false)?
            }
        };
        Ok(Some(self.listed_shift(src, index)))
    }

    /// Extra trailing elements an extended typed buffer view reaches past its
    /// declared `NumElements` (`shader.rs` `SLOT_SHIFTS` high halfword shifted
    /// by `SHIFT_TYPED_TAIL_SHIFT`), subtracted from typed `GetDimensions`.
    ///
    /// Takes the exact effective heap `slot` passed to `createHandleFromHeap`
    /// (including any pixel-shader `WaveReadLaneFirst` and heap-limit clamp) so
    /// helper lanes and live lanes always subtract the measured descriptor's own
    /// tail count.
    fn typed_tail_shift(&mut self, src: &Source, slot: V) -> V {
        let raw = self.shift_at(slot);
        let k = self.s.m.i32(super::shader::SHIFT_TYPED_TAIL_SHIFT);
        let tail = self.s.m.bin(self.cur, Bin::LShr, raw, k);
        if !self.through_tables(src, false) {
            return tail;
        }
        let (in_heap, _, _) = self.in_heap(slot);
        let zero = self.s.m.i32(0);
        self.s.m.select(self.cur, in_heap, zero, tail)
    }

    /// [`Self::view_shift`] of `index`, the word of `src`: of a view read
    /// through a table's list, the offset of its bytes in the heap view
    /// where the word names them there ([`Self::in_heap`]), as the raw
    /// handle of [`Self::listed`] is then the heap view's. Otherwise the
    /// slot's raw leading byte shift (`SLOT_SHIFTS & SHIFT_RAW_MASK`),
    /// masking off typed-tail and structure metadata bits.
    fn listed_shift(&mut self, src: &Source, index: V) -> V {
        let mask = self.s.m.i32(super::shader::SHIFT_RAW_MASK);
        let raw = self.shift_at(index);
        let shift = self.s.m.bin(self.cur, Bin::And, raw, mask);
        if !self.through_tables(src, false) {
            return shift;
        }
        let (in_heap, _, offset) = self.in_heap(index);
        self.s.m.select(self.cur, in_heap, offset, shift)
    }

    /// The dword of the host's table of view shifts at heap slot `index`
    /// (`shader.rs` `SLOT_SHIFTS`), in the current block.
    fn shift_at(&mut self, index: V) -> V {
        let c = self.cur;
        // Inside the table whatever the index: a root view has no bounds of
        // its own (the heap's slots all lie below its end).
        let last = self.s.m.i32(super::shader::SLOT_STRIDES_COUNT - 1);
        let i32t = self.s.t.i32;
        let slot = self.s.op(c, "binary.i32", Attr::ReadNone, i32t, 40, &[index, last]);
        let two = self.s.m.i32(2);
        let byte = self.s.m.bin(c, Bin::Shl, slot, two);
        let h = self.s.root_srv_handle(super::shader::SLOT_SHIFTS);
        let iu = self.s.m.undef(self.s.t.i32);
        let mask = self.s.m.i8(1);
        let align = self.s.m.i32(4);
        let r = self.s.op(
            c,
            "rawBufferLoad.f32",
            Attr::ReadOnly,
            self.s.t.res_ret,
            139,
            &[h, byte, iu, mask, align],
        );
        let f = self.s.m.extract(c, r, 0);
        self.as_int(f)
    }

    /// The byte offset `off` through a raw view that begins `shift` bytes
    /// early, in the current block: `off + shift`, or `off` itself where the
    /// sum passes 2^32. An offset of 2^32 - 4, say (an element below index
    /// 0), lies outside the console's view and outside the host's, and must
    /// not wrap onto the bytes the host's view has before the console's.
    fn shifted(&mut self, off: V, shift: V) -> V {
        let c = self.cur;
        let biased = self.s.m.bin(c, Bin::Add, off, shift);
        let wrapped = self.s.m.cmp(c, pred::IULT, biased, shift);
        self.s.m.select(c, wrapped, off, biased)
    }

    /// The heap index of a descriptor that may differ between lanes,
    /// computed in the current block (or, chosen by control flow, at the
    /// join).
    fn lane_heap_index(&mut self, src: &Source, sampler: bool) -> Result<V, Why> {
        match src {
            Source::Loaded { load, first } => self.heap_index(*load, *first, sampler),
            Source::Fetched { load, first } => self.fetched_index(*load, *first, sampler),
            Source::Lanes { mask, args } | Source::Select { scc: mask, args } => {
                let [a, b] = &args[..] else {
                    return Err("a descriptor chosen per lane");
                };
                let cond = if matches!(src, Source::Lanes { .. }) {
                    let &m = self
                        .x
                        .st
                        .masks
                        .get(mask)
                        .ok_or("a descriptor chosen per lane by an untracked mask")?;
                    self.boolean(m, self.cur)?
                } else {
                    match self.get(*mask)? {
                        Val::Bit(x) => x,
                        _ => return Err("SCC without a value"),
                    }
                };
                let set = self.lane_heap_index(a, sampler)?;
                let clear = self.lane_heap_index(b, sampler)?;
                Ok(self.s.m.select(self.cur, cond, set, clear))
            }
            Source::LanePhi { block, args } => {
                // Each predecessor computes its heap index at its end (what
                // it reads is there: the dwords are, on that edge); the join
                // picks the one of the edge the lane came by. An edge no
                // lane reading it takes gives index 0.
                let join =
                    self.block[*block].ok_or("a per-lane descriptor chosen by control flow")?;
                let mut incoming = Vec::new();
                for (&q, arg) in self.x.p.blocks[*block].preds.iter().zip(args) {
                    if self.block[q].is_none() {
                        continue;
                    }
                    let tail =
                        self.tail[q].ok_or("a per-lane descriptor joined from a later block")?;
                    let at = self.edges.get(&(q, *block)).copied().unwrap_or(tail);
                    let index = match arg {
                        Some(arg) => {
                            let here = std::mem::replace(&mut self.cur, at);
                            let index = self.lane_heap_index(arg, sampler);
                            self.cur = here;
                            index?
                        }
                        None => self.s.m.i32(0),
                    };
                    incoming.push((index, at));
                }
                let phi = self.s.m.phi(join, self.s.t.i32);
                self.s.m.set_phi(phi, incoming);
                Ok(phi)
            }
            _ => Err("a per-lane descriptor from neither a heap load nor a choice of them"),
        }
    }

    /// The heap index of the descriptor at dword `first` of what the global
    /// load at `load` reads, in each lane: its address (base plus offsets)
    /// over the descriptor size.
    fn fetched_index(&mut self, load: Site, first: u8, sampler: bool) -> Result<V, Why> {
        const WHY: Why = "a per-lane descriptor load";
        let a = *self
            .scalar
            .get(&load)
            .ok_or("an untracked descriptor load")?;
        let root = match self.x.native.layout.get(a.param).map(|p| p.root) {
            Some(root @ (RootType::Table | RootType::ResourceHeap | RootType::SamplerHeap)) => root,
            _ => return Err("a descriptor outside the heaps"),
        };
        let li: &Inst = &self.x.p.blocks[load.0].insts[load.1];
        let Fields::Flat {
            addr: Some(Operand::Vector { reg, .. }),
            saddr,
            offset,
            ..
        } = li.fields
        else {
            return Err(WHY);
        };
        let c = self.cur;
        // The low dword of the address: SGPR base plus VGPR offset, or the
        // VGPR pair's low half (heap addresses fit in 32 bits).
        let mut at = self.i32_of(li.read(Reg::V(reg)).ok_or(WHY)?)?;
        if let Some(Operand::Scalar { code, .. }) = saddr
            && code != NULL
        {
            let base = self.i32_of(li.read(Reg::S(code)).ok_or(WHY)?)?;
            at = self.s.m.bin(c, Bin::Add, base, at);
        }
        let k = self
            .s
            .m
            .i32((offset as i32 as u32).wrapping_add(4 * u32::from(first)));
        at = self.s.m.bin(c, Bin::Add, at, k);
        Ok(self.heap_slot(root, at, sampler))
    }

    /// The heap index of the descriptor at dword `first` of what the scalar
    /// load at `load` reads, computed in the current block.
    fn heap_index(&mut self, load: Site, first: u8, sampler: bool) -> Result<V, Why> {
        let a = *self
            .scalar
            .get(&load)
            .ok_or("an untracked descriptor load")?;
        let root = match self.x.native.layout.get(a.param).map(|p| p.root) {
            Some(root @ (RootType::Table | RootType::ResourceHeap | RootType::SamplerHeap)) => root,
            _ => return Err("a descriptor outside the heaps"),
        };
        let li: &Inst = &self.x.p.blocks[load.0].insts[load.1];
        let Fields::Smem {
            base,
            offset,
            soffset,
            ..
        } = &li.fields
        else {
            return Err("a descriptor load");
        };
        let Operand::Scalar { code, .. } = *base else {
            return Err("a descriptor load");
        };
        let c = self.cur;
        let base = li.read(Reg::S(code)).ok_or("a descriptor load")?;
        let mut addr = self.i32_of(base)?;
        let k = self
            .s
            .m
            .i32((*offset as u32).wrapping_add(4 * u32::from(first)));
        addr = self.s.m.bin(c, Bin::Add, addr, k);
        if !matches!(soffset, Operand::Scalar { code: NULL, .. }) {
            let so = self.operand(li, soffset)?;
            addr = self.s.m.bin(c, Bin::Add, addr, so);
        }
        Ok(self.heap_slot(root, addr, sampler))
    }

    /// The heap index of the descriptor at byte `addr` of what a root
    /// parameter of type `root` points at, in the current block: `addr`
    /// over the descriptor size. A view table's descriptor is the slot in
    /// dword `addr / 32` of the stage's lists
    /// ([`super::shader::SLOT_TABLES`]), and an index the program computes
    /// into the view heap stops at the end of the title's slots
    /// ([`super::shader::view_title_limit`], a null slot).
    fn heap_slot(&mut self, root: RootType, addr: V, sampler: bool) -> V {
        let c = self.cur;
        let shift = self.s.m.i32(if sampler { 4 } else { 5 });
        let index = self.s.m.bin(c, Bin::LShr, addr, shift);
        if sampler {
            return index;
        }
        let i32t = self.s.t.i32;
        match root {
            RootType::Table => {
                let two = self.s.m.i32(2);
                let byte = self.s.m.bin(c, Bin::Shl, index, two);
                let h = self.s.root_srv_handle(super::shader::SLOT_TABLES);
                let iu = self.s.m.undef(i32t);
                let mask = self.s.m.i8(1);
                let align = self.s.m.i32(4);
                let r = self.s.op(
                    c,
                    "rawBufferLoad.f32",
                    Attr::ReadOnly,
                    self.s.t.res_ret,
                    139,
                    &[h, byte, iu, mask, align],
                );
                let f = self.s.m.extract(c, r, 0);
                self.as_int(f)
            }
            RootType::ResourceHeap => match super::shader::view_title_limit() {
                0 => index,
                limit => {
                    // (`dx.op.binary` UMin, as `Shader::heap_handle` clamps)
                    let end = self.s.m.i32(limit);
                    self.s.op(c, "binary.i32", Attr::ReadNone, i32t, 40, &[index, end])
                }
            },
            _ => index,
        }
    }

    fn valu(&mut self, inst: &Inst, b: usize, i: usize) -> Result<(), Why> {
        let Fields::Valu(v) = &inst.fields else {
            unreachable!()
        };
        let name = inst.name();
        if self.x.res.waterfall.compares.contains(&(b, i)) {
            // The first lane's dwords of a waterfall loop are each lane's
            // own (see `resource::Waterfall`).
            self.lane(inst, Some(true));
            return Ok(());
        }
        if let Some(rest) = name.strip_prefix("v_cmp_").or(name.strip_prefix("v_cmpx_")) {
            // A compare a select among values made of scalars reads ([`super::made`]): from
            // what the scalars make of its operands, so that every thread has its answer
            // (the same answer as from the registers in every lane that runs it).
            let free = self.scalars.compares.contains(&(b, i))
                && super::made::operands(self.x.p, inst)
                    .into_iter()
                    .filter(|r| matches!(r, Reg::V(_)))
                    .all(|r| inst.read(r).is_some_and(|x| self.free.contains_key(&x)));
            self.free_on = free;
            let r = if v.dpp.is_some() {
                Err("a compare with DPP")
            } else {
                self.compare(inst, rest)
            };
            self.free_on = false;
            if free
                && r.is_ok()
                && let Some(Operand::Scalar { code, .. }) = v.dst
                && let Some(lo) = inst.write(Reg::S(code))
            {
                self.free_bits.insert(lo);
            }
            if let Err(why) = r {
                for &(_, w) in &inst.writes {
                    self.lane_fail.insert(w, why);
                }
            }
            return r;
        }
        let mut guard = self.guard(b, i)?;
        if let Some(d) = v.dpp {
            let (x, enable) = self.dpp(inst, d)?;
            guard = match (guard, enable) {
                (Some(g), Some(e)) => Some(self.s.m.bin(self.cur, Bin::And, g, e)),
                (g, e) => g.or(e),
            };
            self.src0 = Some(x);
        }
        // A value made of scalars alone ([`super::made`]): computed from what the scalars
        // made of its operands, so that every thread has it, not only the lanes of EXEC.
        self.free_on = match inst.writes.as_slice() {
            &[(Reg::V(_), w)] if self.scalars.needed.contains(&w) => super::made::operands(self.x.p, inst)
                .into_iter()
                .filter(|r| matches!(r, Reg::V(_)))
                .all(|r| inst.read(r).is_some_and(|x| self.free.contains_key(&x))),
            _ => false,
        };
        let r = self.valu_op(inst, guard);
        self.free_on = false;
        self.src0 = None;
        r
    }

    /// DPP: src0 as read from another lane, and which lanes write their
    /// result (none: all).
    fn dpp(&mut self, inst: &Inst, dpp: Dpp) -> Result<(V, Option<V>), Why> {
        let Fields::Valu(v) = &inst.fields else {
            unreachable!()
        };
        let Some(&Operand::Vector { reg, .. }) = v.src.first() else {
            return Err("a DPP operand");
        };
        let x = self.i32_of(inst.read(Reg::V(reg)).ok_or("a DPP operand")?)?;
        // Quad permutations and DPP8 stay in groups the pixel layout shares.
        let quad = matches!(dpp, Dpp::Row { ctrl: 0..=0xFF, .. });
        let mesh_quad = self.s.mesh.is_some() && quad;
        if !mesh_quad {
            self.cross_lane(quad)?;
        }
        // A pixel program's quad permutation goes through quad operations ([`Self::quad_read`]).
        let pixel_quad: Option<[u32; 4]> = match dpp {
            Dpp::Row { ctrl: ctrl @ 0..=0xFF, .. } if self.s.pixel => {
                Some(std::array::from_fn(|p| u32::from(ctrl) >> (2 * p) & 3))
            }
            _ => None,
        };
        if let (Some(pick), Dpp::Row { row_mask: 0xF, bank_mask: 0xF, .. }) = (pixel_quad, dpp) {
            return Ok((self.quad_read(x, pick), None));
        }
        let c = self.cur;
        let lane = self.lane_index();
        let k = |l: &mut Self, n: u32| l.s.m.i32(n);
        let (sixteen_mask, low) = (k(self, !15), k(self, 15));
        let row = self.s.m.bin(c, Bin::And, lane, sixteen_mask);
        let pos = self.s.m.bin(c, Bin::And, lane, low);
        // Source lane, and whether it lies in the row.
        let (src, inside, masks, zero) = match dpp {
            Dpp::Lanes { sel, .. } => {
                let (seven, not7, three) = (k(self, 7), k(self, !7), k(self, 3));
                let p = self.s.m.bin(c, Bin::And, lane, seven);
                let sh = self.s.m.bin(c, Bin::Mul, p, three);
                let sel = k(self, sel);
                let pick = self.s.m.bin(c, Bin::LShr, sel, sh);
                let pick = self.s.m.bin(c, Bin::And, pick, seven);
                let base = self.s.m.bin(c, Bin::And, lane, not7);
                (self.s.m.bin(c, Bin::Or, base, pick), None, None, false)
            }
            Dpp::Row {
                ctrl,
                row_mask,
                bank_mask,
                bound_ctrl,
                ..
            } => {
                let n = u32::from(ctrl & 15);
                let (src, inside) = match ctrl {
                    0..=0xFF => {
                        let (three, one, not3) = (k(self, 3), k(self, 1), k(self, !3));
                        let p = self.s.m.bin(c, Bin::And, lane, three);
                        let sh = self.s.m.bin(c, Bin::Shl, p, one);
                        let perm = k(self, u32::from(ctrl));
                        let pick = self.s.m.bin(c, Bin::LShr, perm, sh);
                        let pick = self.s.m.bin(c, Bin::And, pick, three);
                        let base = self.s.m.bin(c, Bin::And, lane, not3);
                        (self.s.m.bin(c, Bin::Or, base, pick), None)
                    }
                    0x101..=0x10F | 0x111..=0x11F => {
                        let nn = k(self, n);
                        let left = ctrl < 0x110;
                        let (op, p) = if left {
                            (Bin::Add, pred::IULT)
                        } else {
                            (Bin::Sub, pred::IUGE)
                        };
                        let s = self.s.m.bin(c, op, lane, nn);
                        // Left: pos + n < 16; right: pos >= n.
                        let bound = if left { k(self, 16 - n) } else { nn };
                        (s, Some(self.s.m.cmp(c, p, pos, bound)))
                    }
                    0x121..=0x12F => {
                        let nn = k(self, n);
                        let t = self.s.m.bin(c, Bin::Sub, pos, nn);
                        let t = self.s.m.bin(c, Bin::And, t, low);
                        (self.s.m.bin(c, Bin::Or, row, t), None)
                    }
                    0x140 | 0x141 => {
                        let m = k(self, if ctrl == 0x140 { 15 } else { 7 });
                        let t = self.s.m.bin(c, Bin::Xor, lane, m);
                        (t, None)
                    }
                    0x150..=0x15F => {
                        let nn = k(self, n);
                        (self.s.m.bin(c, Bin::Or, row, nn), None)
                    }
                    0x160..=0x16F => {
                        let nn = k(self, n);
                        (self.s.m.bin(c, Bin::Xor, lane, nn), None)
                    }
                    _ => return Err("a DPP lane pattern"),
                };
                let masks = (row_mask != 0xF || bank_mask != 0xF).then_some((row_mask, bank_mask));
                (src, inside, masks, bound_ctrl)
            }
        };
        let mut r = if let Some(pick) = pixel_quad {
            self.quad_read(x, pick)
        } else if mesh_quad {
            self.quad_pick(x, src)
        } else {
            self.read_lane(x, src)
        };
        let mut enable = None;
        if let Some(inside) = inside {
            if zero {
                let z = k(self, 0);
                r = self.s.m.select(c, inside, r, z);
            } else {
                enable = Some(inside);
            }
        }
        if let Some((rows, banks)) = masks {
            // Row (16 lanes) and bank (4 lanes of a row) write masks.
            let (four, two, three) = (k(self, 4), k(self, 2), k(self, 3));
            let ri = self.s.m.bin(c, Bin::LShr, lane, four);
            let ri = self.s.m.bin(c, Bin::And, ri, three);
            let bi = self.s.m.bin(c, Bin::LShr, lane, two);
            let bi = self.s.m.bin(c, Bin::And, bi, three);
            let (rm, bm) = (k(self, u32::from(rows)), k(self, u32::from(banks)));
            let rb = self.s.m.bin(c, Bin::LShr, rm, ri);
            let bb = self.s.m.bin(c, Bin::LShr, bm, bi);
            let both = self.s.m.bin(c, Bin::And, rb, bb);
            let (one, z) = (k(self, 1), k(self, 0));
            let both = self.s.m.bin(c, Bin::And, both, one);
            let on = self.s.m.cmp(c, pred::NE, both, z);
            enable = Some(match enable {
                Some(e) => self.s.m.bin(c, Bin::And, e, on),
                None => on,
            });
        }
        Ok((r, enable))
    }

    fn valu_op(&mut self, inst: &Inst, guard: Option<V>) -> Result<(), Why> {
        let Fields::Valu(v) = &inst.fields else {
            unreachable!()
        };
        let name = inst.name();
        let c = self.cur;
        let f = |l: &mut Self, k| l.fsrc(inst, k);
        let s = |l: &mut Self, k| l.src(inst, k);
        let float = |l: &mut Self, r: V| l.write_f(inst, r, guard);
        let int = |l: &mut Self, r: V| l.write_i(inst, r, guard);
        if let Some(r) = self.valu16(inst, name, guard) {
            return r;
        }
        if let Some(op) = name.strip_prefix("v_pk_") {
            return self.packed16(inst, op, guard);
        }
        match name {
            "v_mad_u64_u32" => {
                // a * b + c, c and the result 64 bits wide; the carry out
                // of the sum is this lane's bit of the mask it names.
                let (a, b) = (s(self, 0)?, s(self, 1)?);
                let x = self.src64(inst, 2)?;
                let i64t = self.s.m.int(64);
                self.s.flags |= flags::INT64;
                let a = self.s.m.cast(c, Cast::ZExt, a, i64t);
                let b = self.s.m.cast(c, Cast::ZExt, b, i64t);
                let product = self.s.m.bin(c, Bin::Mul, a, b);
                let r = self.s.m.bin(c, Bin::Add, product, x);
                let carry = self.s.m.cmp(c, pred::IULT, r, x);
                let Some(Operand::Vector { reg, .. }) = v.dst else {
                    return Err("a 64-bit result");
                };
                let (lo, hi) = self.split64(r);
                self.write(inst, Reg::V(reg), lo, guard);
                self.write(inst, Reg::V(reg + 1), hi, guard);
                if let Some(Operand::Scalar { code, .. }) = v.carry
                    && let Some(w) = inst.write(Reg::S(code))
                {
                    self.lane_bits.insert(w, carry);
                }
                for &(_, w) in &inst.writes {
                    self.vals
                        .entry(w)
                        .or_insert(Val::Missing("a lane mask read as data"));
                }
                Ok(())
            }
            "v_lshlrev_b64" | "v_lshrrev_b64" | "v_ashrrev_i64" => {
                let n = s(self, 0)?;
                let x = self.src64(inst, 1)?;
                let i64t = self.s.m.int(64);
                let k63 = self.s.m.i32(63);
                let n = self.s.m.bin(c, Bin::And, n, k63);
                let n = self.s.m.cast(c, Cast::ZExt, n, i64t);
                let op = match name {
                    "v_lshlrev_b64" => Bin::Shl,
                    "v_lshrrev_b64" => Bin::LShr,
                    _ => Bin::AShr,
                };
                let r = self.s.m.bin(c, op, x, n);
                let Some(Operand::Vector { reg, .. }) = v.dst else {
                    return Err("a 64-bit result");
                };
                let (lo, hi) = self.split64(r);
                self.write(inst, Reg::V(reg), lo, guard);
                self.write(inst, Reg::V(reg + 1), hi, guard);
                Ok(())
            }
            "v_cubeid_f32" | "v_cubesc_f32" | "v_cubetc_f32" | "v_cubema_f32" => {
                // Cube-map face coordinates (AMD's ISA): the major axis is z
                // when |z| >= |x| and |z| >= |y|, else y when |y| >= |x|,
                // else x.
                let (x, y, z) = (f(self, 0)?, f(self, 1)?, f(self, 2)?);
                let (ax, ay, az) = (self.unary(6, x), self.unary(6, y), self.unary(6, z));
                let zx = self.s.m.cmp(c, pred::OGE, az, ax);
                let zy = self.s.m.cmp(c, pred::OGE, az, ay);
                let zmaj = self.s.m.bin(c, Bin::And, zx, zy);
                let ymaj = self.s.m.cmp(c, pred::OGE, ay, ax);
                let zero = self.s.m.f32(0);
                let neg = |l: &mut Self, v: V| l.s.m.cmp(c, pred::OLT, v, zero);
                let minus = |l: &mut Self, v: V| {
                    let z = l.s.m.f32(0x8000_0000);
                    l.s.m.bin(c, Bin::Sub, z, v)
                };
                let pick = |l: &mut Self, zv: V, yv: V, xv: V| {
                    let t = l.s.m.select(c, ymaj, yv, xv);
                    l.s.m.select(c, zmaj, zv, t)
                };
                let r = match name {
                    "v_cubeid_f32" => {
                        let k = |l: &mut Self, v: f32| l.s.m.f32(v.to_bits());
                        let (nz, ny, nx) = (neg(self, z), neg(self, y), neg(self, x));
                        let (f5, f4, f3, f2, f1, f0) = (
                            k(self, 5.0),
                            k(self, 4.0),
                            k(self, 3.0),
                            k(self, 2.0),
                            k(self, 1.0),
                            k(self, 0.0),
                        );
                        let zf = self.s.m.select(c, nz, f5, f4);
                        let yf = self.s.m.select(c, ny, f3, f2);
                        let xf = self.s.m.select(c, nx, f1, f0);
                        pick(self, zf, yf, xf)
                    }
                    "v_cubesc_f32" => {
                        let (nz, nx) = (neg(self, z), neg(self, x));
                        let (mx, mz) = (minus(self, x), minus(self, z));
                        let zf = self.s.m.select(c, nz, mx, x);
                        let xf = self.s.m.select(c, nx, z, mz);
                        pick(self, zf, x, xf)
                    }
                    "v_cubetc_f32" => {
                        let ny = neg(self, y);
                        let (my, mz) = (minus(self, y), minus(self, z));
                        let yf = self.s.m.select(c, ny, mz, z);
                        pick(self, my, yf, my)
                    }
                    _ => {
                        let t = pick(self, z, y, x);
                        let two = self.s.m.f32(2.0f32.to_bits());
                        self.s.m.bin(c, Bin::Mul, t, two)
                    }
                };
                float(self, r)
            }
            "v_movrels_b32" | "v_movreld_b32" | "v_movrelsd_b32" => {
                // M0 indexes the source (movrels), the destination (movreld)
                // or both, from the encoded register up to the program's
                // VGPR count (the registers the instruction reads or writes).
                let m0 = self.i32_of(inst.read(Reg::S(crate::ir::M0)).ok_or("M0")?)?;
                let (
                    Some(&Operand::Vector { reg: sreg, .. }),
                    Some(Operand::Vector { reg: dreg, .. }),
                ) = (v.src.first(), v.dst)
                else {
                    return Err("an M0-relative move");
                };
                let indexed_src = name != "v_movreld_b32";
                let value = if indexed_src {
                    let mut r = self.s.m.i32(0);
                    for k in 0..=255u8.saturating_sub(sreg) {
                        let Some(x) = inst.read(Reg::V(sreg + k)) else {
                            break;
                        };
                        let x = self.i32_of(x)?;
                        let kk = self.s.m.i32(u32::from(k));
                        let is = self.s.m.cmp(c, pred::EQ, m0, kk);
                        r = self.s.m.select(c, is, x, r);
                    }
                    r
                } else {
                    s(self, 0)?
                };
                if name == "v_movrels_b32" {
                    return int(self, value);
                }
                for k in 0..=255u8.saturating_sub(dreg) {
                    let Some(_) = inst.write(Reg::V(dreg + k)) else {
                        break;
                    };
                    let old = match inst.read(Reg::V(dreg + k)) {
                        Some(o) => self.i32_of(o)?,
                        None => self.s.m.i32(0),
                    };
                    let kk = self.s.m.i32(u32::from(k));
                    let is = self.s.m.cmp(c, pred::EQ, m0, kk);
                    let x = self.s.m.select(c, is, value, old);
                    self.write_placed(inst, Reg::V(dreg + k), x, guard);
                }
                Ok(())
            }
            "v_swap_b32" => {
                let (
                    Some(&Operand::Vector { reg: sreg, .. }),
                    Some(Operand::Vector { reg: dreg, .. }),
                ) = (v.src.first(), v.dst)
                else {
                    return Err("v_swap_b32");
                };
                let a = self.i32_of(inst.read(Reg::V(dreg)).ok_or("v_swap_b32")?)?;
                let b = self.i32_of(inst.read(Reg::V(sreg)).ok_or("v_swap_b32")?)?;
                self.write_placed(inst, Reg::V(dreg), b, guard);
                if dreg != sreg {
                    self.write_placed(inst, Reg::V(sreg), a, guard);
                }
                Ok(())
            }
            "v_ffbh_u32" | "v_ffbh_i32" => {
                // Counted from the top bit, -1 when none (DXIL's too).
                let a = s(self, 0)?;
                let op = if name == "v_ffbh_u32" { 33 } else { 34 };
                let r = self
                    .s
                    .op(c, "unaryBits.i32", Attr::ReadNone, self.s.t.i32, op, &[a]);
                int(self, r)
            }
            "v_mov_b32" => {
                let a = self.modified_src_bits(inst, 0)?;
                if v.clamp || v.omod != 0 {
                    let a = self.as_float(a);
                    return float(self, a);
                }
                int(self, a)
            }
            "v_add_f32" | "v_sub_f32" | "v_subrev_f32" | "v_mul_f32" | "v_mul_legacy_f32"
            | "v_max_f32" | "v_min_f32" => {
                let (a, bb) = (f(self, 0)?, f(self, 1)?);
                let r = match name {
                    "v_add_f32" => self.s.m.bin(c, Bin::Add, a, bb),
                    "v_sub_f32" => self.s.m.bin(c, Bin::Sub, a, bb),
                    "v_subrev_f32" => self.s.m.bin(c, Bin::Sub, bb, a),
                    "v_mul_f32" => self.s.m.bin(c, Bin::Mul, a, bb),
                    "v_mul_legacy_f32" => self.legacy_mul(inst, a, bb),
                    "v_max_f32" => self.max_min(true, a, bb),
                    _ => self.max_min(false, a, bb),
                };
                float(self, r)
            }
            "v_fma_f32" | "v_fmaak_f32" | "v_fmamk_f32" => {
                // shortcut: DXIL has no fused f32 multiply-add; FMad lets the driver fuse.
                let (a, bb, cc) = (f(self, 0)?, f(self, 1)?, f(self, 2)?);
                let r = self.fmad(a, bb, cc);
                float(self, r)
            }
            "v_div_scale_f32" => {
                // RDNA2 ISA: src0 = value to scale, src1 = denominator, src2 = numerator.
                let (a, den, num) = (f(self, 0)?, f(self, 1)?, f(self, 2)?);
                let (ai, ni, di) = (self.as_int(a), self.as_int(num), self.as_int(den));
                let (k23, k255, kabs) = (
                    self.s.m.i32(23),
                    self.s.m.i32(0xFF),
                    self.s.m.i32(0x7FFF_FFFF),
                );
                let (zero, k23_exp, k232_exp, k96) = (
                    self.s.m.i32(0),
                    self.s.m.i32(23),
                    self.s.m.i32(232),
                    self.s.m.i32(96),
                );
                let exp_of = |l: &mut Self, x: V| {
                    let s = l.s.m.bin(c, Bin::LShr, x, k23);
                    l.s.m.bin(c, Bin::And, s, k255)
                };
                let (e1, e2) = (exp_of(self, ni), exp_of(self, di));
                let n_abs = self.s.m.bin(c, Bin::And, ni, kabs);
                let d_abs = self.s.m.bin(c, Bin::And, di, kabs);
                let z1 = self.s.m.cmp(c, pred::EQ, n_abs, zero);
                let z2 = self.s.m.cmp(c, pred::EQ, d_abs, zero);
                let any_zero = self.s.m.bin(c, Bin::Or, z1, z2);
                let special = {
                    let s1 = self.s.m.cmp(c, pred::EQ, e1, k255);
                    let s2 = self.s.m.cmp(c, pred::EQ, e2, k255);
                    let a12 = self.s.m.bin(c, Bin::Or, s1, s2);
                    self.s.m.bin(c, Bin::Or, a12, any_zero)
                };
                let is_den = self.s.m.cmp(c, pred::EQ, ai, di);
                let diff = self.s.m.bin(c, Bin::Sub, e2, e1);
                let den_tiny = self.s.m.cmp(c, pred::IULE, e2, k23_exp);
                let den_huge = self.s.m.cmp(c, pred::IUGE, e2, k232_exp);
                let num_tiny_exp = self.s.m.cmp(c, pred::IULE, e1, k23_exp);
                let num_huge = self.s.m.cmp(c, pred::IUGE, e1, k232_exp);
                let num_gap = self.s.m.cmp(c, pred::SGE, diff, k96);
                let not_den_huge = {
                    let t = self.s.m.bool(true);
                    self.s.m.bin(c, Bin::Xor, den_huge, t)
                };
                let num_gap = self.s.m.bin(c, Bin::And, num_gap, not_den_huge);
                let num_tiny = self.s.m.bin(c, Bin::Or, num_tiny_exp, num_gap);
                let up_raw = self.s.m.select(c, is_den, den_tiny, num_tiny);
                let dn_raw = self.s.m.select(c, is_den, den_huge, num_huge);
                let not_special = {
                    let t = self.s.m.bool(true);
                    self.s.m.bin(c, Bin::Xor, special, t)
                };
                let up = self.s.m.bin(c, Bin::And, up_raw, not_special);
                let dn = self.s.m.bin(c, Bin::And, dn_raw, not_special);
                let uncancelled = {
                    let x_tiny = self.s.m.bin(c, Bin::Xor, den_tiny, num_tiny);
                    let x_huge = self.s.m.bin(c, Bin::Xor, den_huge, num_huge);
                    self.s.m.bin(c, Bin::Or, x_tiny, x_huge)
                };
                let flag_raw = self.s.m.select(c, is_den, uncancelled, up_raw);
                let flag = self.s.m.bin(c, Bin::And, flag_raw, not_special);
                let k_up = self.s.m.f32(0x5F80_0000);
                let k_dn = self.s.m.f32(0x1F80_0000);
                let a_up = self.s.m.bin(c, Bin::Mul, a, k_up);
                let a_dn = self.s.m.bin(c, Bin::Mul, a, k_dn);
                let r = self.s.m.select(c, dn, a_dn, a);
                let r = self.s.m.select(c, up, a_up, r);
                let qnan = self.s.m.f32(0x7FC0_0000);
                let r = self.s.m.select(c, any_zero, qnan, r);
                float(self, r)?;
                if let Some(Operand::Scalar { code, .. }) = v.carry
                    && let Some(w) = inst.write(Reg::S(code))
                {
                    self.lane_bits.insert(w, flag);
                }
                for &(_, w) in &inst.writes {
                    self.vals
                        .entry(w)
                        .or_insert(Val::Missing("a lane mask read as data"));
                }
                Ok(())
            }
            "v_div_fmas_f32" => {
                let (a, bb, cc) = (f(self, 0)?, f(self, 1)?, f(self, 2)?);
                let m = inst
                    .read(Reg::S(crate::ir::VCC))
                    .and_then(|v| self.x.st.masks.get(&v).copied())
                    .ok_or("v_div_fmas_f32 without VCC")?;
                let vcc = self.boolean(m, c)?;
                let tmp = self.fmad(a, bb, cc);
                let ci = self.as_int(cc);
                let (k23, k255, k128) = (self.s.m.i32(23), self.s.m.i32(0xFF), self.s.m.i32(128));
                let sh = self.s.m.bin(c, Bin::LShr, ci, k23);
                let exp = self.s.m.bin(c, Bin::And, sh, k255);
                let exp_ge = self.s.m.cmp(c, pred::IUGE, exp, k128);
                let (k_up, k_dn) = (self.s.m.f32(0x5F80_0000), self.s.m.f32(0x1F80_0000));
                let scale = self.s.m.select(c, exp_ge, k_up, k_dn);
                let scaled = self.s.m.bin(c, Bin::Mul, tmp, scale);
                let r = self.s.m.select(c, vcc, scaled, tmp);
                float(self, r)
            }
            "v_div_fixup_f32" => {
                let (q, den, num) = (f(self, 0)?, f(self, 1)?, f(self, 2)?);
                let (qi, di, ni) = (self.as_int(q), self.as_int(den), self.as_int(num));
                let (ksign, kabs, kinf) = (
                    self.s.m.i32(0x8000_0000),
                    self.s.m.i32(0x7FFF_FFFF),
                    self.s.m.i32(0x7F80_0000),
                );
                let (kqnan_bit, kneg_qnan, zero) = (
                    self.s.m.i32(0x0040_0000),
                    self.s.m.i32(0xFFC0_0000),
                    self.s.m.i32(0),
                );
                let sign = {
                    let x = self.s.m.bin(c, Bin::Xor, ni, di);
                    self.s.m.bin(c, Bin::And, x, ksign)
                };
                let q_abs = self.s.m.bin(c, Bin::And, qi, kabs);
                let d_abs = self.s.m.bin(c, Bin::And, di, kabs);
                let n_abs = self.s.m.bin(c, Bin::And, ni, kabs);
                let q_nan = self.s.m.cmp(c, pred::IUGT, q_abs, kinf);
                let d_nan = self.s.m.cmp(c, pred::IUGT, d_abs, kinf);
                let n_nan = self.s.m.cmp(c, pred::IUGT, n_abs, kinf);
                let d_inf = self.s.m.cmp(c, pred::EQ, d_abs, kinf);
                let n_inf = self.s.m.cmp(c, pred::EQ, n_abs, kinf);
                let d_zero = self.s.m.cmp(c, pred::EQ, d_abs, zero);
                let n_zero = self.s.m.cmp(c, pred::EQ, n_abs, zero);
                let both_inf = self.s.m.bin(c, Bin::And, n_inf, d_inf);
                let both_zero = self.s.m.bin(c, Bin::And, n_zero, d_zero);
                let invalid = self.s.m.bin(c, Bin::Or, both_inf, both_zero);
                let make_inf = self.s.m.bin(c, Bin::Or, n_inf, d_zero);
                let make_zero = self.s.m.bin(c, Bin::Or, d_inf, n_zero);
                let signed_q = self.s.m.bin(c, Bin::Or, sign, q_abs);
                let signed_inf = self.s.m.bin(c, Bin::Or, sign, kinf);
                let n_qnan = self.s.m.bin(c, Bin::Or, ni, kqnan_bit);
                let d_qnan = self.s.m.bin(c, Bin::Or, di, kqnan_bit);
                // Priority (highest to lowest): n_nan, d_nan, invalid (0/0 or
                // Inf/Inf), make_inf (n_inf or d_zero), make_zero (d_inf or
                // n_zero), q_nan (overflowed quotient -> signed Inf), signed_q.
                // `q_nan` must stay below `make_zero` because `v_div_scale_f32`
                // and `v_fma_f32(-Inf, 0, 1)` produce qNaN on `0 / x` and `x / Inf`.
                let r = self.s.m.select(c, q_nan, signed_inf, signed_q);
                let r = self.s.m.select(c, make_zero, sign, r);
                let r = self.s.m.select(c, make_inf, signed_inf, r);
                let r = self.s.m.select(c, invalid, kneg_qnan, r);
                let r = self.s.m.select(c, d_nan, d_qnan, r);
                let r = self.s.m.select(c, n_nan, n_qnan, r);
                let rf = self.as_float(r);
                float(self, rf)
            }
            "v_fmac_f32" | "v_mac_f32" | "v_mac_legacy_f32" => {
                let (a, bb) = (f(self, 0)?, f(self, 1)?);
                let Some(Operand::Vector { reg, .. }) = v.dst else {
                    return Err("an accumulator");
                };
                let acc = inst.read(Reg::V(reg)).ok_or("an accumulator")?;
                let acc = match self.floats.get(&acc) {
                    Some(&x) => x,
                    None => {
                        let x = self.i32_of(acc)?;
                        self.as_float(x)
                    }
                };
                // `v_mac_f32` and `v_mad*_f32` MUST NOT be fused to `FMad`: on
                // RDNA 2 they are double-rounded (bit-exact with `v_mul_f32` +
                // `v_add_f32`), and fusing them breaks 1-ULP `SV_Position.z`
                // invariance when Z-prepass uses `v_mad`/`v_mac` and G-buffer
                // uses `v_mul` + `v_add`.
                let r = match name {
                    "v_fmac_f32" => self.fmad(a, bb, acc),
                    "v_mac_f32" => {
                        let m = self.s.m.bin(c, Bin::Mul, a, bb);
                        self.s.m.bin(c, Bin::Add, m, acc)
                    }
                    _ => {
                        let m = self.legacy_mul(inst, a, bb);
                        self.s.m.bin(c, Bin::Add, m, acc)
                    }
                };
                float(self, r)
            }
            "v_mad_f32" | "v_madak_f32" | "v_madmk_f32" | "v_mad_legacy_f32" => {
                let (a, bb, cc) = (f(self, 0)?, f(self, 1)?, f(self, 2)?);
                let m = if name == "v_mad_legacy_f32" {
                    self.legacy_mul(inst, a, bb)
                } else {
                    self.s.m.bin(c, Bin::Mul, a, bb)
                };
                let r = self.s.m.bin(c, Bin::Add, m, cc);
                float(self, r)
            }
            "v_max3_f32" | "v_min3_f32" | "v_med3_f32" => {
                let (a, bb, cc) = (f(self, 0)?, f(self, 1)?, f(self, 2)?);
                let r = match name {
                    "v_max3_f32" => {
                        let t = self.max_min(true, a, bb);
                        self.max_min(true, t, cc)
                    }
                    "v_min3_f32" => {
                        let t = self.max_min(false, a, bb);
                        self.max_min(false, t, cc)
                    }
                    _ => self.med3(a, bb, cc),
                };
                float(self, r)
            }
            "v_rcp_f32" | "v_rcp_iflag_f32" => {
                // The host's f32 divide is not exact (D3D allows 2.5 ULP; NVIDIA's `1/x` is
                // off by one ULP for some x). Where a rounding to a whole number reads the
                // reciprocal soon after ([`Self::rcp_quantized`]) that ULP can be a
                // whole step: the title takes `ceil(w * rcp(w / 2))` for a scale of 2, which
                // one ULP high makes 3 (1/984 at a 1968 wide render). There the quotient is
                // corrected to the rounded reciprocal ([`Self::rcp_rounded`]); about 1 in 90
                // of the title's reciprocals. `v_rcp_iflag_f32` is left as it is: its common use
                // is the unsigned divide's estimate, which the divide corrects itself (its
                // `rcp -> mul -> cvt_u32` would match the walk and pay for nothing).
                let a = f(self, 0)?;
                let one = self.s.m.f32(1.0f32.to_bits());
                let r = self.s.m.bin(c, Bin::SDiv, one, a);
                let r = if inst.name() == "v_rcp_f32" && rcp_rounded() && self.rcp_quantized(inst) {
                    self.rcp_rounded(a, r)
                } else {
                    r
                };
                float(self, r)
            }
            "v_rsq_f32" | "v_sqrt_f32" | "v_log_f32" | "v_exp_f32" | "v_fract_f32"
            | "v_trunc_f32" | "v_floor_f32" | "v_ceil_f32" | "v_rndne_f32" | "v_sin_f32"
            | "v_cos_f32" => {
                let a = f(self, 0)?;
                let op = match name {
                    "v_rsq_f32" => 25,
                    "v_sqrt_f32" => 24,
                    "v_log_f32" => 23,
                    "v_exp_f32" => 21,
                    "v_fract_f32" => 22,
                    "v_trunc_f32" => 29,
                    "v_floor_f32" => 27,
                    "v_ceil_f32" => 28,
                    "v_rndne_f32" => 26,
                    "v_sin_f32" => 13,
                    _ => 12,
                };
                let r = match op {
                    12 | 13 => self.trig_turns(a, op == 12),
                    22 => self.fract(a, 1.0, f32::from_bits(0x3F7F_FFFF)),
                    _ => self.unary(op, a),
                };
                float(self, r)
            }
            "v_cvt_i32_f32" | "v_cvt_u32_f32" | "v_cvt_flr_i32_f32" | "v_cvt_rpi_i32_f32" => {
                let mut a = f(self, 0)?;
                if name == "v_cvt_rpi_i32_f32" {
                    // Floor the exact `x + 0.5`: an f32 addition first rounds
                    // values just below 0.5 (e.g. 0.49999997) up to 1.0 and
                    // shifts odd integers in [2^23, 2^24) by +1.
                    let down = self.unary(27, a);
                    let frac = self.s.m.bin(c, Bin::Sub, a, down);
                    let h = self.s.m.f32(0.5f32.to_bits());
                    let up = self.s.m.cmp(c, pred::OGE, frac, h);
                    let one = self.s.m.f32(1.0f32.to_bits());
                    let next = self.s.m.bin(c, Bin::Add, down, one);
                    a = self.s.m.select(c, up, next, down);
                } else if name == "v_cvt_flr_i32_f32" {
                    a = self.unary(27, a);
                }
                // D3D's conversions saturate and give 0 for NaN, as the
                // hardware does (checked on the RX 6700 XT and WARP).
                let op = if name == "v_cvt_u32_f32" {
                    Cast::FpToUi
                } else {
                    Cast::FpToSi
                };
                let r = self.s.m.cast(c, op, a, self.s.t.i32);
                int(self, r)
            }
            "v_permlane16_b32" | "v_permlanex16_b32" => {
                // Each lane reads src0 of a lane of its own 32-lane half,
                // picked by nibble (lane & 15) of {src2, src1}: within its
                // own row of 16 (`v_permlane16`) or the other row of its
                // half (`v_permlanex16`). The pick stays inside a half, so a
                // console wave of 64 run as two host waves of 32 needs no
                // exchange.
                // shortcut: a source lane with EXEC clear is read as the host
                // gives it (the console keeps vdst unless op_sel's fetch
                // inactive bit is set).
                self.cross_lane(false)?;
                let x = s(self, 0)?;
                let (s1, s2) = (s(self, 1)?, s(self, 2)?);
                let i32t = self.s.t.i32;
                let lane = self.s.op(c, "waveGetLaneIndex", Attr::ReadOnly, i32t, 111, &[]);
                let [k15, k8, k7, k2, k16, not31, not15] =
                    [15, 8, 7, 2, 16, !31, !15].map(|x| self.s.m.i32(x));
                let low = self.s.m.bin(c, Bin::And, lane, k15);
                // nibble `low` of the 64-bit selector: src1 holds lanes 0-7
                let hi_word = self.s.m.cmp(c, pred::IUGE, low, k8);
                let word = self.s.m.select(c, hi_word, s2, s1);
                let n = self.s.m.bin(c, Bin::And, low, k7);
                let sh = self.s.m.bin(c, Bin::Shl, n, k2);
                let pick = self.s.m.bin(c, Bin::LShr, word, sh);
                let pick = self.s.m.bin(c, Bin::And, pick, k15);
                let row = if name == "v_permlanex16_b32" {
                    // the other row of this half
                    let half = self.s.m.bin(c, Bin::And, lane, not31);
                    let other = self.s.m.bin(c, Bin::And, lane, k16);
                    let other = self.s.m.bin(c, Bin::Xor, other, k16);
                    self.s.m.bin(c, Bin::Or, half, other)
                } else {
                    self.s.m.bin(c, Bin::And, lane, not15)
                };
                let from = self.s.m.bin(c, Bin::Or, row, pick);
                let r = self.read_lane(x, from);
                int(self, r)
            }
            "v_cvt_f32_f64" => {
                let (lo, hi) = self.f64_pair(inst, 0)?;
                let bits = self.f64_to_f32_bits(lo, hi);
                let r = self.as_float(bits);
                float(self, r)
            }
            "v_cvt_f32_i32" | "v_cvt_f32_u32" | "v_cvt_f32_ubyte0" | "v_cvt_f32_ubyte1"
            | "v_cvt_f32_ubyte2" | "v_cvt_f32_ubyte3" => {
                let mut a = s(self, 0)?;
                if let Some(n) = name.strip_prefix("v_cvt_f32_ubyte") {
                    let sh = self.s.m.i32(8 * u32::from(n.as_bytes()[0] - b'0'));
                    let ff = self.s.m.i32(0xff);
                    a = self.s.m.bin(c, Bin::LShr, a, sh);
                    a = self.s.m.bin(c, Bin::And, a, ff);
                }
                let op = if name == "v_cvt_f32_i32" {
                    Cast::SiToFp
                } else {
                    Cast::UiToFp
                };
                let r = self.s.m.cast(c, op, a, self.s.t.f32);
                float(self, r)
            }
            "v_fma_mix_f32" | "v_fma_mixlo_f16" | "v_fma_mixhi_f16" => {
                // Each source is f32, or with op_sel_hi the low (op_sel: high)
                // f16 half; neg_hi is the absolute value here.
                let mut xs = Vec::new();
                for i in 0..3 {
                    let op = v.src.get(i).ok_or("a missing operand")?;
                    let mut x = if v.opsel_hi >> i & 1 != 0 {
                        let x = self.f16_operand(inst, op)?;
                        let h = if v.opsel >> i & 1 != 0 {
                            let k16 = self.s.m.i32(16);
                            self.s.m.bin(c, Bin::LShr, x, k16)
                        } else {
                            x
                        };
                        self.s
                            .op(c, "legacyF16ToF32", Attr::ReadNone, self.s.t.f32, 131, &[h])
                    } else {
                        let x = self.operand(inst, op)?;
                        self.as_float(x)
                    };
                    if v.neg_hi >> i & 1 != 0 {
                        x = self.unary(6, x);
                    }
                    if v.neg >> i & 1 != 0 {
                        let z = self.s.m.f32(0x8000_0000);
                        x = self.s.m.bin(c, Bin::Sub, z, x);
                    }
                    xs.push(x);
                }
                let mut r = self.fmad(xs[0], xs[1], xs[2]);
                if name == "v_fma_mix_f32" {
                    return float(self, r);
                }
                if v.clamp {
                    r = self.unary(7, r);
                }
                // The f16 result goes to one half; the other half stays.
                let Some(Operand::Vector { reg, .. }) = v.dst else {
                    return Err("a mixed-precision result");
                };
                // An old value with none of its own (a first interpolation half the second
                // half recomputes) keeps zero, as in `write_half`.
                let old = match inst.read(Reg::V(reg)).map(|o| self.i32_of(o)) {
                    Some(Ok(o)) => o,
                    _ => self.s.m.i32(0),
                };
                let h = self.f16_narrow(r, false);
                let (keep, h) = if name == "v_fma_mixhi_f16" {
                    let k16 = self.s.m.i32(16);
                    (0xFFFF, self.s.m.bin(c, Bin::Shl, h, k16))
                } else {
                    (0xFFFF_0000, h)
                };
                let keep = self.s.m.i32(keep);
                let old = self.s.m.bin(c, Bin::And, old, keep);
                let x = self.s.m.bin(c, Bin::Or, old, h);
                self.write(inst, Reg::V(reg), x, guard);
                Ok(())
            }
            "v_cvt_pkrtz_f16_f32" => {
                let (a, bb) = (f(self, 0)?, f(self, 1)?);
                // (toward zero whatever MODE says)
                let lo = self.f16_bits(a, true, false);
                let hi = self.f16_bits(bb, true, false);
                let sh = self.s.m.i32(16);
                let hi = self.s.m.bin(c, Bin::Shl, hi, sh);
                let r = self.s.m.bin(c, Bin::Or, lo, hi);
                int(self, r)
            }
            "v_cvt_f16_f32" if v.opsel == 0 => {
                // Rounded as MODE says (nearest even by default) into the low half
                // ([`Self::f16_narrow`]).
                let a = f(self, 0)?;
                let r = self.f16_narrow(a, false);
                let Some(Operand::Vector { reg, .. }) = v.dst else {
                    return Err("a 16-bit result outside a VGPR");
                };
                let r = self.low_half(inst, reg, r);
                int(self, r)
            }
            "v_pack_b32_f16" => {
                // Two f16 sources (op_sel: their high halves; abs and neg on
                // the sign bit) into the low and high half.
                let mut halves = Vec::new();
                for k in 0..2 {
                    let op = v.src.get(k).ok_or("a missing operand")?;
                    let mut x = self.f16_operand(inst, op)?;
                    if v.opsel >> k & 1 != 0 {
                        let k16 = self.s.m.i32(16);
                        x = self.s.m.bin(c, Bin::LShr, x, k16);
                    }
                    let mask = if v.abs >> k & 1 != 0 { 0x7FFF } else { 0xFFFF };
                    let mask = self.s.m.i32(mask);
                    x = self.s.m.bin(c, Bin::And, x, mask);
                    if v.neg >> k & 1 != 0 {
                        let sign = self.s.m.i32(0x8000);
                        x = self.s.m.bin(c, Bin::Xor, x, sign);
                    }
                    halves.push(x);
                }
                let k16 = self.s.m.i32(16);
                let hi = self.s.m.bin(c, Bin::Shl, halves[1], k16);
                let r = self.s.m.bin(c, Bin::Or, halves[0], hi);
                int(self, r)
            }
            "v_cvt_f32_f16" if v.opsel == 0 => {
                let a = s(self, 0)?;
                let r = self
                    .s
                    .op(c, "legacyF16ToF32", Attr::ReadNone, self.s.t.f32, 131, &[a]);
                float(self, r)
            }
            "v_cndmask_b32" => {
                let mask = match v.src.get(2) {
                    Some(&Operand::Scalar { code, .. }) => inst.read(Reg::S(code)),
                    _ => None,
                };
                const UNTRACKED: Why = "a select on an untracked mask";
                // a select among values made of scalars: on the compare's answer, which every
                // thread has, not on the lane's bit of the mask (clear outside EXEC)
                let answer = match mask {
                    Some(m) if self.free_on && self.free_bits.contains(&m) => self.lane_bits.get(&m).copied(),
                    _ => None,
                };
                if answer.is_none() {
                    self.free_on = false;
                }
                let cond = match mask.and_then(|m| self.x.st.masks.get(&m).copied()) {
                    _ if answer.is_some() => answer.expect("checked"),
                    Some(m) => self.boolean(m, c)?,
                    // A mask the code holds as a number (a constant bit
                    // pattern: every other lane, every other pair...):
                    // this lane's bit of it. Exact where host lanes are
                    // the console's.
                    None if self.mask_data == MaskData::Console => {
                        // Each host wave taken as a wave of its own has no
                        // console lane numbers to pick the bits by.
                        if self.local {
                            return Err("a constant lane mask in a half-wave");
                        }
                        let m = mask.ok_or(UNTRACKED)?;
                        let lo = self.i32_of(m).map_err(|_| UNTRACKED)?;
                        // wave64: the register after it holds lanes 32-63.
                        let high = match v.src.get(2) {
                            Some(&Operand::Scalar { code, .. }) if self.x.native.wave64 => {
                                Some(inst.read(Reg::S(code + 1)).ok_or(UNTRACKED)?)
                            }
                            _ => None,
                        };
                        let hi = match high {
                            Some(h) => Some(self.i32_of(h).map_err(|_| UNTRACKED)?),
                            None => None,
                        };
                        self.cross_lane(false)?;
                        self.lane_bit(c, lo, hi)
                    }
                    None => return Err(UNTRACKED),
                };
                // Sign-bit moves on the bits a select passes through
                // (a host `fabs`/`fneg` may flush a denormal or quiet an sNaN).
                let (a, bb) = (self.modified_src_bits(inst, 0)?, self.modified_src_bits(inst, 1)?);
                let r = self.s.m.select(c, cond, bb, a);
                int(self, r)
            }
            "v_add_co_u32" | "v_sub_co_u32" | "v_subrev_co_u32" | "v_add_co_ci_u32"
            | "v_sub_co_ci_u32" | "v_subrev_co_ci_u32" => {
                // The carry (borrow) out is a lane mask: this lane's bit.
                let (mut a, mut bb) = (s(self, 0)?, s(self, 1)?);
                if name.contains("subrev") {
                    std::mem::swap(&mut a, &mut bb);
                }
                let cin = if name.ends_with("_ci_u32") {
                    let m = match v.src.get(2) {
                        Some(&Operand::Scalar { code, .. }) => inst.read(Reg::S(code)),
                        _ => None,
                    };
                    let m = m
                        .and_then(|m| self.x.st.masks.get(&m).copied())
                        .ok_or("a carry-in from an untracked mask")?;
                    Some(self.boolean(m, c)?)
                } else {
                    None
                };
                let (r, carry) = self.add_sub_carry(c, name.starts_with("v_add"), a, bb, cin);
                int(self, r)?;
                if let Some(Operand::Scalar { code, .. }) = v.carry
                    && let Some(w) = inst.write(Reg::S(code))
                {
                    self.lane_bits.insert(w, carry);
                }
                for &(_, w) in &inst.writes {
                    self.vals
                        .entry(w)
                        .or_insert(Val::Missing("a lane mask read as data"));
                }
                Ok(())
            }
            "v_readlane_b32" => {
                let (a, lane) = (s(self, 0)?, s(self, 1)?);
                // A computed lane in a pixel or vertex program is a host lane
                // (from a mask or `v_mbcnt`); a constant one is the console's.
                if self.mask_data == MaskData::Host && !matches!(lane, V::Const(_)) {
                    self.s.flags |= flags::WAVE_OPS;
                } else {
                    self.cross_lane(false)?;
                }
                if let Some(slot) = self.exchange.as_ref().map(|e| e.0) {
                    if self.local && self.local_any {
                        // this host wave's lane of that number (lanes 32..63 are 0..31 here)
                        let k31 = self.s.m.i32(31);
                        let here = self.s.m.bin(self.cur, Bin::And, lane, k31);
                        let r = self.read_lane(a, here);
                        return int(self, r);
                    }
                    if self.local {
                        return Err("a lane read in a half-wave");
                    }
                    if self.exchange.as_ref().is_some_and(|e| e.1) {
                        // a group of 32 or fewer: the lane is in this host wave
                        let r = self.read_lane(a, lane);
                        return int(self, r);
                    }
                    // the lane that holds it may be in the other host wave: it gives it through LDS
                    if !self.all_lanes(self.cur_ir) {
                        need(self.cur_ir);
                        return Err("a lane read where not every lane runs");
                    }
                    if self.batch_slots.is_some() {
                        let r = self.lane_reads(inst, a, lane);
                        return int(self, r);
                    }
                    let cl = self.console_lane();
                    let is = self.s.m.cmp(self.cur, pred::EQ, cl, lane);
                    let k = self.exchange_pair(slot);
                    let at = self.begin_guarded(Some(is));
                    let lds = self.s.lds();
                    let ptr = self.s.m.element(self.cur, lds, k);
                    self.s.m.store(self.cur, ptr, a);
                    self.end_guarded(at, &[]);
                    let c2 = self.cur;
                    self.group_sync(c2);
                    let ptr = self.s.m.element(c2, lds, k);
                    let r = self.s.m.load(c2, ptr);
                    self.group_sync(c2);
                    return int(self, r);
                }
                let r = self.read_lane(a, lane);
                int(self, r)
            }
            "v_writelane_b32" => {
                // The lane given takes the scalar; the others keep their value.
                let (a, lane) = (s(self, 0)?, s(self, 1)?);
                let Some(Operand::Vector { reg, .. }) = v.dst else {
                    return Err("a lane write");
                };
                let old = match inst.read(Reg::V(reg)) {
                    Some(o) => self.i32_of(o)?,
                    None => self.s.m.i32(0),
                };
                self.cross_lane(false)?;
                if self.local && !self.local_any {
                    return Err("a lane write in a half-wave");
                }
                let me = self.console_lane();
                let is = self.s.m.cmp(c, pred::EQ, me, lane);
                let r = self.s.m.select(c, is, a, old);
                int(self, r)
            }
            "v_readfirstlane_b32"
                if inst
                    .writes
                    .first()
                    .is_some_and(|w| self.x.res.waterfall.reads.contains(&w.1)) =>
            {
                // A waterfall loop's read of a descriptor dword: the lane's own.
                let a = s(self, 0)?;
                int(self, a)
            }
            "v_readfirstlane_b32"
                if matches!(v.src.first(), Some(&Operand::Vector { reg, .. })
                    if inst.read(Reg::V(reg)).is_some_and(|x| self.own_bits.alike.contains(&x))) =>
            {
                // The bits a loop over a wave OR has still to visit (`own_bits`): every lane of
                // the host wave holds the same, so the first lane's is the lane's own.
                let a = s(self, 0)?;
                int(self, a)
            }
            "v_readfirstlane_b32"
                if self.made_of.reads.contains(&self.cur_site)
                    && matches!(v.src.first(), Some(&Operand::Vector { reg, .. })
                        if inst.read(Reg::V(reg)).is_some_and(|x| self.made.contains_key(&x))) =>
            {
                // A value made of scalars, which the lanes in EXEC hold: the number it was made
                // as, which every lane of the console wave computed for itself.
                let Some(&Operand::Vector { reg, .. }) = v.src.first() else { unreachable!() };
                let m = inst.read(Reg::V(reg)).and_then(|x| self.made.get(&x).copied()).expect("checked");
                int(self, m)
            }
            "v_readfirstlane_b32"
                if self.scalars.reads.contains(&(self.cur_ir, self.cur_inst))
                    && matches!(v.src.first(), Some(&Operand::Vector { reg, .. })
                        if inst.read(Reg::V(reg)).is_some_and(|x| self.free.contains_key(&x))) =>
            {
                // A value made of scalars alone, which every lane of EXEC holds: what this
                // thread's scalars make of it, with no wave operation ([`super::made`]).
                let Some(&Operand::Vector { reg, .. }) = v.src.first() else {
                    unreachable!()
                };
                let made = inst.read(Reg::V(reg)).and_then(|x| self.free.get(&x).copied()).expect("checked");
                int(self, made)
            }
            "v_readfirstlane_b32" => {
                let a = s(self, 0)?;
                // two host waves that exchange: the console's first lane may be in the other
                // one, unless every lane holds the same value
                let alike = match v.src.first() {
                    Some(&Operand::Vector { reg, .. }) => inst.read(Reg::V(reg)).is_some_and(|x| match &self.alike {
                        Some(al) => al.holds(x, self.cur_ir),
                        None => self.uniform.contains(&x),
                    }),
                    _ => true,
                };
                if alike && self.alike.is_some() {
                    // Every lane of the console wave holds the same there (`alike`), inside
                    // EXEC or not: the first lane's value is this lane's own. No other lane
                    // is asked, so it does not matter which lanes the host runs together.
                    return int(self, a);
                }
                let (mine, any) = self.first_lane(a, guard);
                let halves = self.exchange.as_ref().is_some_and(|e| !e.1) && !self.local;
                let r = if halves && !alike {
                    if !self.all_lanes(self.cur_ir) {
                        if self.own_tests.get(self.cur_ir).copied().unwrap_or(false) {
                            // (in the test of a loop each lane leaves on its own the halves
                            // part: the loop's exit is to be taken wave-wide, `need`)
                            need(self.cur_ir);
                            return Err("a lane read where not every lane runs");
                        }
                        // shortcut: this takes the host wave's own first lane, exact when
                        // the value is the same in every lane of the console wave (the
                        // ray-tracing builder's scans read a sum of scalars this way, inside
                        // a loop whose exit is per console wave).
                        return int(self, mine);
                    }
                    let c = self.cur;
                    if guard.is_none() && super::shader_opt() & super::bitcode::opt::FIRST != 0 {
                        // Every lane is in EXEC: the console's first lane is
                        // lane 0, which the lower half of every console wave
                        // has. No half needs to ask the other whether it has
                        // a lane (an exchange of the constant 1: two group
                        // barriers), and the lower half's value is the answer.
                        let (lo, _) = self.exchange_halves(c, mine);
                        lo
                    } else {
                        let i32t = self.s.t.i32;
                        let has = self.s.m.cast(c, Cast::ZExt, any, i32t);
                        let (lo_has, hi_has) = self.exchange_halves(c, has);
                        let (lo, hi) = self.exchange_halves(c, mine);
                        let z = self.s.m.i32(0);
                        let in_lo = self.s.m.cmp(c, pred::NE, lo_has, z);
                        let in_hi = self.s.m.cmp(c, pred::NE, hi_has, z);
                        // neither half has a lane in EXEC: the console reads lane 0
                        let hi = self.s.m.select(c, in_hi, hi, lo);
                        self.s.m.select(c, in_lo, lo, hi)
                    }
                } else {
                    mine
                };
                let r = self.helper_reads_own(a, r);
                int(self, r)
            }
            _ => {
                let r = self.integer(inst, name)?;
                int(self, r)
            }
        }
    }

    /// A 64-bit source (a register pair; inline constants sign-extend).
    fn src64(&mut self, inst: &Inst, k: usize) -> Result<V, Why> {
        let Fields::Valu(v) = &inst.fields else {
            unreachable!()
        };
        if v.abs >> k & 1 != 0 || v.neg >> k & 1 != 0 || v.sdwa.is_some() || v.dpp.is_some() {
            return Err("64-bit operand modifiers");
        }
        let c = self.cur;
        let i64t = self.s.m.int(64);
        self.s.flags |= flags::INT64;
        let op = *v.src.get(k).ok_or("a missing operand")?;
        let pair = |l: &mut Self, r: Reg, r1: Reg| -> Result<V, Why> {
            let lo = l.i32_of(inst.read(r).ok_or("an unread operand")?)?;
            let hi = l.i32_of(inst.read(r1).ok_or("an unread operand")?)?;
            Ok(l.join64(lo, hi))
        };
        match op {
            Operand::Vector { reg, .. } => pair(self, Reg::V(reg), Reg::V(reg + 1)),
            Operand::Scalar { code, .. } if code != NULL => {
                pair(self, Reg::S(code), Reg::S(code + 1))
            }
            Operand::Const(k @ 128..=208) => {
                let x = crate::resource::inline(k).ok_or("a special operand")?;
                Ok(self.s.m.int_const(i64t, i64::from(x as i32)))
            }
            _ => {
                // Literals and the null register: zero-extended.
                let x = self.operand(inst, &op)?;
                Ok(self.s.m.cast(c, Cast::ZExt, x, i64t))
            }
        }
    }

    /// Reads an IEEE-754 binary64 operand as `(lo, hi)` 32-bit words, applying
    /// `abs` and `neg` input modifiers on operand `k`.
    fn f64_pair(&mut self, inst: &Inst, k: usize) -> Result<(V, V), Why> {
        let Fields::Valu(v) = &inst.fields else {
            unreachable!()
        };
        if v.sdwa.is_some() || v.dpp.is_some() {
            return Err("64-bit operand modifiers");
        }
        let op = *v.src.get(k).ok_or("a missing operand")?;
        let pair = |l: &mut Self, r: Reg, r1: Reg| -> Result<(V, V), Why> {
            let lo = l.i32_of(inst.read(r).ok_or("an unread operand")?)?;
            let hi = l.i32_of(inst.read(r1).ok_or("an unread operand")?)?;
            Ok((lo, hi))
        };
        let (lo, mut hi) = match op {
            Operand::Vector { reg, .. } => pair(self, Reg::V(reg), Reg::V(reg + 1))?,
            Operand::Scalar { code, .. } if code != NULL => {
                pair(self, Reg::S(code), Reg::S(code + 1))?
            }
            Operand::Const(128) => (self.s.m.i32(0), self.s.m.i32(0)),
            Operand::Const(c @ 240..=248) => {
                const INLINE_F64: [f64; 9] = [
                    0.5,
                    -0.5,
                    1.0,
                    -1.0,
                    2.0,
                    -2.0,
                    4.0,
                    -4.0,
                    1.0 / std::f64::consts::TAU,
                ];
                let bits = INLINE_F64[(c - 240) as usize].to_bits();
                (self.s.m.i32(bits as u32), self.s.m.i32((bits >> 32) as u32))
            }
            // GFX10 places a 32-bit literal in the high 32 bits of a 64-bit float operand.
            Operand::Literal(x) => (self.s.m.i32(0), self.s.m.i32(x)),
            _ => return Err("a 64-bit float operand"),
        };
        let c = self.cur;
        if v.abs >> k & 1 != 0 {
            let mask = self.s.m.i32(0x7FFF_FFFF);
            hi = self.s.m.bin(c, Bin::And, hi, mask);
        }
        if v.neg >> k & 1 != 0 {
            let sign = self.s.m.i32(0x8000_0000);
            hi = self.s.m.bin(c, Bin::Xor, hi, sign);
        }
        Ok((lo, hi))
    }

    /// Converts IEEE-754 binary64 `(lo, hi)` to binary32 bits with round-to-nearest-even,
    /// without requiring host `DOUBLES` (`f64`) support.
    fn f64_to_f32_bits(&mut self, lo: V, hi: V) -> V {
        let c = self.cur;
        let k0 = self.s.m.i32(0);
        let k1 = self.s.m.i32(1);
        let sign_mask = self.s.m.i32(0x8000_0000);
        let sign = self.s.m.bin(c, Bin::And, hi, sign_mask);

        let k20 = self.s.m.i32(20);
        let k7ff = self.s.m.i32(0x7FF);
        let exp64 = self.s.m.bin(c, Bin::LShr, hi, k20);
        let exp64 = self.s.m.bin(c, Bin::And, exp64, k7ff);

        let frac_mask = self.s.m.i32(0x000F_FFFF);
        let frac_hi = self.s.m.bin(c, Bin::And, hi, frac_mask);
        let frac_any = self.s.m.bin(c, Bin::Or, frac_hi, lo);
        let frac_nz = self.s.m.cmp(c, pred::NE, frac_any, k0);

        let k3 = self.s.m.i32(3);
        let k29 = self.s.m.i32(29);
        let m23_hi = self.s.m.bin(c, Bin::Shl, frac_hi, k3);
        let m23_lo = self.s.m.bin(c, Bin::LShr, lo, k29);
        let m23 = self.s.m.bin(c, Bin::Or, m23_hi, m23_lo);

        let rem_mask = self.s.m.i32(0x1FFF_FFFF);
        let rem = self.s.m.bin(c, Bin::And, lo, rem_mask);
        let half_rem = self.s.m.i32(0x1000_0000);
        let gt_half = self.s.m.cmp(c, pred::IUGT, rem, half_rem);
        let eq_half = self.s.m.cmp(c, pred::EQ, rem, half_rem);
        let m23_odd_bit = self.s.m.bin(c, Bin::And, m23, k1);
        let m23_odd = self.s.m.cmp(c, pred::NE, m23_odd_bit, k0);
        let tie_up = self.s.m.bin(c, Bin::And, eq_half, m23_odd);
        let norm_round = self.s.m.bin(c, Bin::Or, gt_half, tie_up);
        let norm_inc = self.s.m.select(c, norm_round, k1, k0);

        // Normal range: exp64 in [897, 1150] -> exp32 in [1, 254].
        let k896 = self.s.m.i32(896);
        let k23 = self.s.m.i32(23);
        let exp32 = self.s.m.bin(c, Bin::Sub, exp64, k896);
        let exp32_sh = self.s.m.bin(c, Bin::Shl, exp32, k23);
        let norm_body = self.s.m.bin(c, Bin::Add, exp32_sh, m23);
        let norm_body = self.s.m.bin(c, Bin::Add, norm_body, norm_inc);
        let norm_res = self.s.m.bin(c, Bin::Or, sign, norm_body);

        // Subnormal range: exp64 in [874, 896] -> shift in [1, 23].
        let k897 = self.s.m.i32(897);
        let k32 = self.s.m.i32(32);
        let k31 = self.s.m.i32(31);
        let imp = self.s.m.i32(0x0080_0000);
        let sig24 = self.s.m.bin(c, Bin::Or, imp, m23);
        let raw_shift = self.s.m.bin(c, Bin::Sub, k897, exp64);
        // Clamp shift to [1, 23] so shifts never produce poison outside the subnormal branch.
        let lt1 = self.s.m.cmp(c, pred::IULT, raw_shift, k1);
        let shift = self.s.m.select(c, lt1, k1, raw_shift);
        let gt23 = self.s.m.cmp(c, pred::IUGT, shift, k23);
        let shift = self.s.m.select(c, gt23, k23, shift);
        let sub_m = self.s.m.bin(c, Bin::LShr, sig24, shift);
        let inv_shift = self.s.m.bin(c, Bin::Sub, k32, shift);
        let lost = self.s.m.bin(c, Bin::Shl, sig24, inv_shift);
        let round_bit = self.s.m.bin(c, Bin::LShr, lost, k31);
        let round_on = self.s.m.cmp(c, pred::NE, round_bit, k0);
        let low31 = self.s.m.i32(0x7FFF_FFFF);
        let lost_lo = self.s.m.bin(c, Bin::And, lost, low31);
        let sticky = self.s.m.bin(c, Bin::Or, lost_lo, rem);
        let sticky_on = self.s.m.cmp(c, pred::NE, sticky, k0);
        let sub_odd_bit = self.s.m.bin(c, Bin::And, sub_m, k1);
        let sub_odd = self.s.m.cmp(c, pred::NE, sub_odd_bit, k0);
        let sub_tie = self.s.m.bin(c, Bin::Or, sticky_on, sub_odd);
        let sub_round = self.s.m.bin(c, Bin::And, round_on, sub_tie);
        let sub_inc = self.s.m.select(c, sub_round, k1, k0);
        let sub_body = self.s.m.bin(c, Bin::Add, sub_m, sub_inc);
        let sub_res = self.s.m.bin(c, Bin::Or, sign, sub_body);

        // Underflow range: exp64 < 874. Only exp64 == 873 with non-zero fraction rounds up to min subnormal (1).
        let k873 = self.s.m.i32(873);
        let eq873 = self.s.m.cmp(c, pred::EQ, exp64, k873);
        let round_min = self.s.m.bin(c, Bin::And, eq873, frac_nz);
        let min_bit = self.s.m.select(c, round_min, k1, k0);
        let under_res = self.s.m.bin(c, Bin::Or, sign, min_bit);

        // Overflow / Inf / NaN: exp64 >= 1151.
        let is_exp_all = self.s.m.cmp(c, pred::EQ, exp64, k7ff);
        let is_nan = self.s.m.bin(c, Bin::And, is_exp_all, frac_nz);
        let inf_bits = self.s.m.i32(0x7F80_0000);
        let qnan_bits = self.s.m.i32(0x7FC0_0000);
        let nan_body = self.s.m.bin(c, Bin::Or, qnan_bits, m23);
        let over_body = self.s.m.select(c, is_nan, nan_body, inf_bits);
        let over_res = self.s.m.bin(c, Bin::Or, sign, over_body);

        // Select final result by exponent range.
        let k874 = self.s.m.i32(874);
        let k1151 = self.s.m.i32(1151);
        let is_under = self.s.m.cmp(c, pred::IULT, exp64, k874);
        let is_sub = self.s.m.cmp(c, pred::IULT, exp64, k897);
        let is_over = self.s.m.cmp(c, pred::IUGE, exp64, k1151);
        let r = self.s.m.select(c, is_over, over_res, norm_res);
        let r = self.s.m.select(c, is_sub, sub_res, r);
        self.s.m.select(c, is_under, under_res, r)
    }

    fn join64(&mut self, lo: V, hi: V) -> V {
        let c = self.cur;
        let ty = self.s.m.int(64);
        let lo = self.s.m.cast(c, Cast::ZExt, lo, ty);
        let hi = self.s.m.cast(c, Cast::ZExt, hi, ty);
        let shift = self.s.m.int_const(ty, 32);
        let hi = self.s.m.bin(c, Bin::Shl, hi, shift);
        self.s.m.bin(c, Bin::Or, lo, hi)
    }

    /// The low and high dwords of an i64.
    fn split64(&mut self, x: V) -> (V, V) {
        let c = self.cur;
        let i64t = self.s.m.int(64);
        let k32 = self.s.m.int_const(i64t, 32);
        let lo = self.s.m.cast(c, Cast::Trunc, x, self.s.t.i32);
        let hi = self.s.m.bin(c, Bin::LShr, x, k32);
        let hi = self.s.m.cast(c, Cast::Trunc, hi, self.s.t.i32);
        (lo, hi)
    }

    /// Source `k` of a 16-bit operation in the low 16 bits (the rest 0):
    /// op_sel (or an SDWA word select) picks the high half; inline float
    /// constants are f16 values here.
    fn half_src(&mut self, inst: &Inst, k: usize) -> Result<V, Why> {
        let Fields::Valu(v) = &inst.fields else {
            unreachable!()
        };
        let op = *v.src.get(k).ok_or("a missing operand")?;
        let mut high = v.opsel >> k & 1 != 0;
        if let Some(sd) = v.sdwa {
            match sd.src_sel.get(k).copied().unwrap_or(6) {
                4 => {}
                5 => high = true,
                6 => {}
                _ => return Err("a byte select on a 16-bit operation"),
            }
        }
        let x = match self.src0 {
            Some(x) if k == 0 => x,
            _ => self.f16_operand(inst, &op)?,
        };
        let c = self.cur;
        let x = if high {
            let k16 = self.s.m.i32(16);
            self.s.m.bin(c, Bin::LShr, x, k16)
        } else {
            x
        };
        let m = self.s.m.i32(0xFFFF);
        Ok(self.s.m.bin(c, Bin::And, x, m))
    }

    /// An f16 source as an f32 (exact), with its abs/neg modifiers.
    fn half_fsrc(&mut self, inst: &Inst, k: usize) -> Result<V, Why> {
        let Fields::Valu(v) = &inst.fields else {
            unreachable!()
        };
        let h = self.half_src(inst, k)?;
        let f32t = self.s.t.f32;
        let mut f = self
            .s
            .op(self.cur, "legacyF16ToF32", Attr::ReadNone, f32t, 131, &[h]);
        if v.abs >> k & 1 != 0 {
            f = self.unary(6, f);
        }
        if v.neg >> k & 1 != 0 {
            let z = self.s.m.f32(0x8000_0000);
            f = self.s.m.bin(self.cur, Bin::Sub, z, f);
        }
        Ok(f)
    }

    /// Writes a 16-bit result (low bits of `x`) into the destination's low
    /// half, or its high half with op_sel bit 3 (or an SDWA WORD_1 select);
    /// the other half is kept (GFX10).
    fn write_half(&mut self, inst: &Inst, x: V, guard: Option<V>) -> Result<(), Why> {
        let Fields::Valu(v) = &inst.fields else {
            unreachable!()
        };
        let Some(Operand::Vector { reg, .. }) = v.dst else {
            return Err("a 16-bit result outside a VGPR");
        };
        let mut high = v.opsel >> 3 & 1 != 0;
        // SDWA: the word written, the other one kept (preserve) or zero
        // (pad; a sign extension above the high word adds nothing).
        let mut keep = true;
        if let Some(sd) = v.sdwa {
            match (sd.dst_sel, sd.dst_unused) {
                (4, 2) => {}
                (5, 2) => high = true,
                (4 | 6, _) => keep = false,
                (5, _) => (high, keep) = (true, false),
                _ => return Err("an SDWA destination of a 16-bit operation"),
            }
        }
        let c = self.cur;
        let old = match inst.read(Reg::V(reg)).map(|o| self.i32_of(o)) {
            Some(Ok(o)) if keep => o,
            _ => self.s.m.i32(0),
        };
        let (k16, low) = (self.s.m.i32(16), self.s.m.i32(0xFFFF));
        let x = self.s.m.bin(c, Bin::And, x, low);
        let r = if high {
            let o = self.s.m.bin(c, Bin::And, old, low);
            let x = self.s.m.bin(c, Bin::Shl, x, k16);
            self.s.m.bin(c, Bin::Or, o, x)
        } else {
            let keep = self.s.m.i32(0xFFFF_0000);
            let o = self.s.m.bin(c, Bin::And, old, keep);
            self.s.m.bin(c, Bin::Or, o, x)
        };
        self.write_placed(inst, Reg::V(reg), r, guard);
        Ok(())
    }

    /// 16-bit operations, computed in f32 or i32: f16 sums, differences and
    /// products are exact there and round once to f16 (f32 has the 2 x 11 +
    /// 2 bits that make double rounding harmless); `None` if `name` is none.
    fn valu16(&mut self, inst: &Inst, name: &str, guard: Option<V>) -> Option<Result<(), Why>> {
        const FLOAT2: &[&str] = &[
            "v_add_f16",
            "v_sub_f16",
            "v_subrev_f16",
            "v_mul_f16",
            "v_max_f16",
            "v_min_f16",
        ];
        const FLOAT3: &[&str] = &[
            "v_fma_f16",
            "v_mad_f16",
            "v_fmac_f16",
            "v_mac_f16",
            "v_max3_f16",
            "v_min3_f16",
            "v_med3_f16",
        ];
        const FLOAT1: &[&str] = &[
            "v_rcp_f16",
            "v_sqrt_f16",
            "v_rsq_f16",
            "v_log_f16",
            "v_exp_f16",
            "v_fract_f16",
            "v_trunc_f16",
            "v_floor_f16",
            "v_ceil_f16",
            "v_rndne_f16",
            "v_sin_f16",
            "v_cos_f16",
            "v_cvt_f16_u16",
            "v_cvt_f16_i16",
        ];
        const INT: &[&str] = &[
            "v_add_nc_u16",
            "v_sub_nc_u16",
            "v_subrev_nc_u16",
            "v_mul_lo_u16",
            "v_lshlrev_b16",
            "v_lshrrev_b16",
            "v_ashrrev_i16",
            "v_max_u16",
            "v_max_i16",
            "v_min_u16",
            "v_min_i16",
            "v_cvt_u16_f16",
            "v_cvt_i16_f16",
            "v_cvt_norm_i16_f16",
            "v_cvt_norm_u16_f16",
        ];
        let all = [FLOAT1, FLOAT2, FLOAT3, INT];
        if !all.iter().any(|l| l.contains(&name))
            && !matches!(name, "v_cvt_f16_f32" | "v_cvt_f32_f16")
        {
            return None;
        }
        Some(self.valu16_op(inst, name, guard, FLOAT1, FLOAT2, FLOAT3))
    }

    /// A 16-bit float result `f` (computed in f32): the instruction's output
    /// modifier (`omod`: x2, x4, /2) and `clamp` (to [0, 1]) applied, in that
    /// order, before the one rounding to 16 bits; then written to the
    /// destination half op_sel bit 3 (or SDWA) selects, the other half kept
    /// ([`Self::write_half`]).
    fn finish_f16(&mut self, inst: &Inst, mut f: V, guard: Option<V>) -> Result<(), Why> {
        let mut omod = 0;
        if let Fields::Valu(v) = &inst.fields {
            omod = v.omod;
            if v.omod != 0 {
                let factor = [1.0f32, 2.0, 4.0, 0.5][usize::from(v.omod)];
                let factor = self.s.m.f32(factor.to_bits());
                f = self.s.m.bin(self.cur, Bin::Mul, f, factor);
            }
            if v.clamp {
                f = self.unary(7, f);
            }
        }
        // Rounded as MODE says ([`Self::f16_narrow`]); operations whose result is already a
        // half (and not scaled by `omod`) skip rounding in the short form.
        let exact = omod == 0 && super::f16native::EXACT_KINDS.contains(&inst.name());
        let h = self.f16_narrow(f, exact);
        self.write_half(inst, h, guard)
    }

    #[allow(clippy::too_many_arguments)]
    fn valu16_op(
        &mut self,
        inst: &Inst,
        name: &str,
        guard: Option<V>,
        float1: &[&str],
        float2: &[&str],
        float3: &[&str],
    ) -> Result<(), Why> {
        let Fields::Valu(v) = &inst.fields else {
            unreachable!()
        };
        let c = self.cur;
        let i32t = self.s.t.i32;
        let f32t = self.s.t.f32;
        if name == "v_cvt_f32_f16" {
            let f = self.half_fsrc(inst, 0)?;
            return self.write_f(inst, f, guard);
        }
        if name == "v_cvt_f16_f32" {
            let f = self.fsrc(inst, 0)?;
            return self.finish_f16(inst, f, guard);
        }
        if float2.contains(&name) {
            let (a, b) = (self.half_fsrc(inst, 0)?, self.half_fsrc(inst, 1)?);
            let r = match name {
                "v_add_f16" => self.s.m.bin(c, Bin::Add, a, b),
                "v_sub_f16" => self.s.m.bin(c, Bin::Sub, a, b),
                "v_subrev_f16" => self.s.m.bin(c, Bin::Sub, b, a),
                "v_mul_f16" => self.s.m.bin(c, Bin::Mul, a, b),
                "v_max_f16" => self.max_min(true, a, b),
                _ => self.max_min(false, a, b),
            };
            return self.finish_f16(inst, r, guard);
        }
        if float3.contains(&name) {
            let (a, b) = (self.half_fsrc(inst, 0)?, self.half_fsrc(inst, 1)?);
            let acc = if matches!(name, "v_fmac_f16" | "v_mac_f16") {
                // The accumulator is the destination's half that is written.
                let Some(Operand::Vector { reg, .. }) = v.dst else {
                    return Err("an accumulator");
                };
                let x = self.i32_of(inst.read(Reg::V(reg)).ok_or("an accumulator")?)?;
                let x = if v.opsel >> 3 & 1 != 0 {
                    let k16 = self.s.m.i32(16);
                    self.s.m.bin(c, Bin::LShr, x, k16)
                } else {
                    x
                };
                let m = self.s.m.i32(0xFFFF);
                let x = self.s.m.bin(c, Bin::And, x, m);
                self.s
                    .op(c, "legacyF16ToF32", Attr::ReadNone, f32t, 131, &[x])
            } else {
                self.half_fsrc(inst, 2)?
            };
            let r = match name {
                // shortcut: fused f16 multiply-adds as FMad in f32 (the
                // product is exact; the sum rounds twice).
                "v_fma_f16" | "v_fmac_f16" | "v_mad_f16" | "v_mac_f16" => self.fmad(a, b, acc),
                "v_max3_f16" => {
                    let t = self.max_min(true, a, b);
                    self.max_min(true, t, acc)
                }
                "v_min3_f16" => {
                    let t = self.max_min(false, a, b);
                    self.max_min(false, t, acc)
                }
                _ => self.med3(a, b, acc),
            };
            return self.finish_f16(inst, r, guard);
        }
        if float1.contains(&name) {
            let r = match name {
                "v_cvt_f16_u16" | "v_cvt_f16_i16" => {
                    let mut x = self.half_src(inst, 0)?;
                    let op = if name == "v_cvt_f16_i16" {
                        let k16 = self.s.m.i32(16);
                        let t = self.s.m.bin(c, Bin::Shl, x, k16);
                        x = self.s.m.bin(c, Bin::AShr, t, k16);
                        Cast::SiToFp
                    } else {
                        Cast::UiToFp
                    };
                    self.s.m.cast(c, op, x, f32t)
                }
                "v_rcp_f16" => {
                    let a = self.half_fsrc(inst, 0)?;
                    let one = self.s.m.f32(1.0f32.to_bits());
                    self.s.m.bin(c, Bin::SDiv, one, a)
                }
                _ => {
                    let a = self.half_fsrc(inst, 0)?;
                    let op = match name {
                        "v_sqrt_f16" => 24,
                        "v_rsq_f16" => 25,
                        "v_log_f16" => 23,
                        "v_exp_f16" => 21,
                        "v_fract_f16" => 22,
                        "v_trunc_f16" => 29,
                        "v_floor_f16" => 27,
                        "v_ceil_f16" => 28,
                        "v_rndne_f16" => 26,
                        "v_sin_f16" => 13,
                        _ => 12,
                    };
                    match op {
                        12 | 13 => self.trig_turns(a, op == 12),
                        // Any f16 in (-2^-11, 0) has fract >= 1 - 2^-12; clamp to 0x3bff (1 - 2^-11).
                        22 => self.fract(a, 1.0 - 1.0 / 4096.0, 1.0 - 1.0 / 2048.0),
                        _ => self.unary(op, a),
                    }
                }
            };
            return self.finish_f16(inst, r, guard);
        }
        if matches!(name, "v_cvt_u16_f16" | "v_cvt_i16_f16") {
            if v.clamp || v.omod != 0 {
                return Err("modifiers on a 16-bit integer operation");
            }
            // Toward zero, saturating at the 16-bit range (infinities
            // included); NaN gives 0. Clamped in f32 first, where every
            // f16 is exact, so the conversion never leaves i32's range
            // (upstream PR #384's arithmetic; the source's abs and neg
            // modifiers are applied by `half_fsrc`, as before).
            let a = self.half_fsrc(inst, 0)?;
            let (lo, hi) = if name == "v_cvt_u16_f16" {
                (0.0f32, 65535.0f32)
            } else {
                (-32768.0, 32767.0)
            };
            let (lo, hi) = (self.s.m.f32(lo.to_bits()), self.s.m.f32(hi.to_bits()));
            let t = self.binary(35, a, lo);
            let t = self.binary(36, t, hi);
            let r = self.s.m.cast(c, Cast::FpToSi, t, i32t);
            let nan = self.s.m.cmp(c, pred::UNO, a, a);
            let z = self.s.m.i32(0);
            let r = self.s.m.select(c, nan, z, r);
            return self.write_half(inst, r, guard);
        }
        if matches!(name, "v_cvt_norm_i16_f16" | "v_cvt_norm_u16_f16") {
            if v.clamp || v.omod != 0 {
                return Err("modifiers on a 16-bit integer operation");
            }
            let r = self.cvt_norm16(inst, name == "v_cvt_norm_i16_f16")?;
            return self.write_half(inst, r, guard);
        }
        // 16-bit integers: computed on the low halves, the low 16 bits kept.
        if v.clamp || v.omod != 0 || v.abs != 0 || v.neg != 0 {
            return Err("modifiers on a 16-bit integer operation");
        }
        let r = {
            let (mut a, mut b) = (self.half_src(inst, 0)?, self.half_src(inst, 1)?);
            let k16 = self.s.m.i32(16);
            let sext = |l: &mut Self, x: V| {
                let t = l.s.m.bin(c, Bin::Shl, x, k16);
                l.s.m.bin(c, Bin::AShr, t, k16)
            };
            if name.ends_with("_i16") {
                a = sext(self, a);
                b = sext(self, b);
            }
            let k15 = self.s.m.i32(15);
            match name {
                "v_add_nc_u16" => self.s.m.bin(c, Bin::Add, a, b),
                "v_sub_nc_u16" => self.s.m.bin(c, Bin::Sub, a, b),
                "v_subrev_nc_u16" => self.s.m.bin(c, Bin::Sub, b, a),
                "v_mul_lo_u16" => self.s.m.bin(c, Bin::Mul, a, b),
                "v_lshlrev_b16" | "v_lshrrev_b16" | "v_ashrrev_i16" => {
                    // src0 is the shift (4 bits), src1 the value.
                    let sh = self.s.m.bin(c, Bin::And, a, k15);
                    let x = if name == "v_ashrrev_i16" {
                        sext(self, b)
                    } else {
                        b
                    };
                    let op = match name {
                        "v_lshlrev_b16" => Bin::Shl,
                        "v_lshrrev_b16" => Bin::LShr,
                        _ => Bin::AShr,
                    };
                    self.s.m.bin(c, op, x, sh)
                }
                _ => {
                    let p = match name {
                        "v_max_u16" => pred::IUGT,
                        "v_min_u16" => pred::IULT,
                        "v_max_i16" => pred::SGT,
                        _ => pred::SLT,
                    };
                    let t = self.s.m.cmp(c, p, a, b);
                    self.s.m.select(c, t, a, b)
                }
            }
        };
        self.write_half(inst, r, guard)
    }

    /// `v_cvt_norm_i16_f16` / `v_cvt_norm_u16_f16`: the f16 source (with its
    /// abs/neg modifiers) clamped to [-1, 1] or [0, 1], times 32767 or 65535,
    /// rounded to nearest even once from the exact product; NaN gives 0.
    /// Worked on the f16's bits in integers, because in f32 the product
    /// (up to 26 significant bits) would round before the rounding to an
    /// integer.
    fn cvt_norm16(&mut self, inst: &Inst, signed: bool) -> Result<V, Why> {
        let Fields::Valu(v) = &inst.fields else {
            unreachable!()
        };
        let c = self.cur;
        let k = |l: &mut Self, x: u32| l.s.m.i32(x);
        let mut h = self.half_src(inst, 0)?;
        if v.abs & 1 != 0 {
            let m = k(self, 0x7FFF);
            h = self.s.m.bin(c, Bin::And, h, m);
        }
        if v.neg & 1 != 0 {
            let m = k(self, 0x8000);
            h = self.s.m.bin(c, Bin::Xor, h, m);
        }
        let scale = if signed { 0x7FFF } else { 0xFFFF };
        let (k0, k1, k10) = (k(self, 0), k(self, 1), k(self, 10));
        let mag_mask = k(self, 0x7FFF);
        let mag = self.s.m.bin(c, Bin::And, h, mag_mask);
        let k15 = k(self, 15);
        let neg = self.s.m.bin(c, Bin::LShr, h, k15);
        let neg = self.s.m.cmp(c, pred::NE, neg, k0);
        // |x| < 1: x = m * 2^-s with m < 2^11 and 11 <= s <= 24.
        let exp = self.s.m.bin(c, Bin::LShr, mag, k10);
        let man_mask = k(self, 0x3FF);
        let man = self.s.m.bin(c, Bin::And, mag, man_mask);
        let implicit = k(self, 0x400);
        let normal = self.s.m.bin(c, Bin::Or, man, implicit);
        let sub = self.s.m.cmp(c, pred::EQ, exp, k0);
        let m = self.s.m.select(c, sub, man, normal);
        let k25 = k(self, 25);
        let s_norm = self.s.m.bin(c, Bin::Sub, k25, exp);
        let k24 = k(self, 24);
        let sh = self.s.m.select(c, sub, k24, s_norm);
        let ks = k(self, scale);
        let p = self.s.m.bin(c, Bin::Mul, m, ks);
        let q = self.s.m.bin(c, Bin::LShr, p, sh);
        let one_s = self.s.m.bin(c, Bin::Shl, k1, sh);
        let low_mask = self.s.m.bin(c, Bin::Sub, one_s, k1);
        let rem = self.s.m.bin(c, Bin::And, p, low_mask);
        let half = self.s.m.bin(c, Bin::LShr, one_s, k1);
        let above = self.s.m.cmp(c, pred::IUGT, rem, half);
        let tie = self.s.m.cmp(c, pred::EQ, rem, half);
        let odd = self.s.m.bin(c, Bin::And, q, k1);
        let odd = self.s.m.cmp(c, pred::NE, odd, k0);
        let tie_up = self.s.m.bin(c, Bin::And, tie, odd);
        let up = self.s.m.bin(c, Bin::Or, above, tie_up);
        let r = self.s.m.select(c, up, k1, k0);
        let r = self.s.m.bin(c, Bin::Add, q, r);
        // |x| >= 1 (and infinity) saturates; NaN gives 0.
        let one_h = k(self, 0x3C00);
        let big = self.s.m.cmp(c, pred::IUGE, mag, one_h);
        let r = self.s.m.select(c, big, ks, r);
        let inf = k(self, 0x7C00);
        let nan = self.s.m.cmp(c, pred::IUGT, mag, inf);
        let r = self.s.m.select(c, nan, k0, r);
        let r = if signed {
            let n = self.s.m.bin(c, Bin::Sub, k0, r);
            self.s.m.select(c, neg, n, r)
        } else {
            self.s.m.select(c, neg, k0, r)
        };
        let m16 = k(self, 0xFFFF);
        Ok(self.s.m.bin(c, Bin::And, r, m16))
    }

    /// Half `high` of source `k` of a packed (VOP3P) operation, in the low
    /// 16 bits: op_sel picks the half the low result reads, op_sel_hi the
    /// half the high result reads. Packed integer instructions see the f32
    /// bits of an inline float constant.
    fn packed_src(&mut self, inst: &Inst, k: usize, high: bool, float: bool) -> Result<V, Why> {
        let Fields::Valu(v) = &inst.fields else {
            unreachable!()
        };
        let op = *v.src.get(k).ok_or("a missing operand")?;
        let sel = if high { v.opsel_hi } else { v.opsel } >> k & 1 != 0;
        let x = if float {
            self.f16_operand(inst, &op)?
        } else {
            self.operand(inst, &op)?
        };
        let c = self.cur;
        let x = if sel {
            let k16 = self.s.m.i32(16);
            self.s.m.bin(c, Bin::LShr, x, k16)
        } else {
            x
        };
        let m = self.s.m.i32(0xFFFF);
        Ok(self.s.m.bin(c, Bin::And, x, m))
    }

    /// Packed 16-bit operations (`v_pk_*`): each half computed as the
    /// 16-bit operation does, f16 through f32 as in [`Self::valu16`].
    fn packed16(&mut self, inst: &Inst, op: &str, guard: Option<V>) -> Result<(), Why> {
        let Fields::Valu(v) = &inst.fields else {
            unreachable!()
        };
        let float = op.ends_with("_f16");
        let n = match op {
            "fma_f16" | "mad_u16" | "mad_i16" => 3,
            "add_f16" | "mul_f16" | "min_f16" | "max_f16" | "add_u16" | "sub_u16" | "add_i16"
            | "sub_i16" | "mul_lo_u16" | "lshlrev_b16" | "lshrrev_b16" | "ashrrev_i16"
            | "max_u16" | "min_u16" | "max_i16" | "min_i16" => 2,
            _ => return Err("a packed 16-bit operation"),
        };
        if v.omod != 0 || !float && (v.clamp || v.neg != 0 || v.neg_hi != 0) {
            return Err("modifiers on a packed integer operation");
        }
        let c = self.cur;
        let f32t = self.s.t.f32;
        let mut halves = Vec::new();
        for high in [false, true] {
            let mut xs = Vec::new();
            for k in 0..n {
                let h = self.packed_src(inst, k, high, float)?;
                if float {
                    let mut f = self
                        .s
                        .op(c, "legacyF16ToF32", Attr::ReadNone, f32t, 131, &[h]);
                    let neg = if high { v.neg_hi } else { v.neg };
                    if neg >> k & 1 != 0 {
                        let z = self.s.m.f32(0x8000_0000);
                        f = self.s.m.bin(c, Bin::Sub, z, f);
                    }
                    xs.push(f);
                } else {
                    xs.push(h);
                }
            }
            let r = if float {
                let mut f = match op {
                    "add_f16" => self.s.m.bin(c, Bin::Add, xs[0], xs[1]),
                    "mul_f16" => self.s.m.bin(c, Bin::Mul, xs[0], xs[1]),
                    "min_f16" => self.max_min(false, xs[0], xs[1]),
                    "max_f16" => self.max_min(true, xs[0], xs[1]),
                    // shortcut: FMad in f32, as v_fma_f16.
                    _ => self.fmad(xs[0], xs[1], xs[2]),
                };
                if v.clamp {
                    f = self.unary(7, f);
                }
                let kind = match op {
                    "max_f16" => "v_pk_max_f16",
                    "min_f16" => "v_pk_min_f16",
                    _ => "",
                };
                let exact = super::f16native::EXACT_KINDS.contains(&kind);
                self.f16_narrow(f, exact)
            } else {
                let k16 = self.s.m.i32(16);
                let sext = |l: &mut Self, x: V| {
                    let t = l.s.m.bin(c, Bin::Shl, x, k16);
                    l.s.m.bin(c, Bin::AShr, t, k16)
                };
                if op.ends_with("_i16") {
                    for x in &mut xs {
                        *x = sext(self, *x);
                    }
                }
                let k15 = self.s.m.i32(15);
                match op {
                    "add_u16" | "add_i16" => self.s.m.bin(c, Bin::Add, xs[0], xs[1]),
                    "sub_u16" | "sub_i16" => self.s.m.bin(c, Bin::Sub, xs[0], xs[1]),
                    "mul_lo_u16" => self.s.m.bin(c, Bin::Mul, xs[0], xs[1]),
                    "mad_u16" | "mad_i16" => {
                        let m = self.s.m.bin(c, Bin::Mul, xs[0], xs[1]);
                        self.s.m.bin(c, Bin::Add, m, xs[2])
                    }
                    "lshlrev_b16" | "lshrrev_b16" | "ashrrev_i16" => {
                        let sh = self.s.m.bin(c, Bin::And, xs[0], k15);
                        let o = match op {
                            "lshlrev_b16" => Bin::Shl,
                            "lshrrev_b16" => Bin::LShr,
                            _ => Bin::AShr,
                        };
                        let x = if op == "ashrrev_i16" {
                            sext(self, xs[1])
                        } else {
                            xs[1]
                        };
                        self.s.m.bin(c, o, x, sh)
                    }
                    _ => {
                        let p = match op {
                            "max_u16" => pred::IUGT,
                            "min_u16" => pred::IULT,
                            "max_i16" => pred::SGT,
                            _ => pred::SLT,
                        };
                        let t = self.s.m.cmp(c, p, xs[0], xs[1]);
                        self.s.m.select(c, t, xs[0], xs[1])
                    }
                }
            };
            let m = self.s.m.i32(0xFFFF);
            halves.push(self.s.m.bin(c, Bin::And, r, m));
        }
        let k16 = self.s.m.i32(16);
        let hi = self.s.m.bin(c, Bin::Shl, halves[1], k16);
        let r = self.s.m.bin(c, Bin::Or, halves[0], hi);
        let Some(Operand::Vector { reg, .. }) = v.dst else {
            return Err("a packed result outside a VGPR");
        };
        self.write(inst, Reg::V(reg), r, guard);
        Ok(())
    }

    fn integer(&mut self, inst: &Inst, name: &'static str) -> Result<V, Why> {
        let c = self.cur;
        let s = |l: &mut Self, k| l.src(inst, k);
        let k = |l: &mut Self, x: u32| l.s.m.i32(x);
        let m31 = |l: &mut Self, x: V| {
            let k31 = l.s.m.i32(31);
            l.s.m.bin(c, Bin::And, x, k31)
        };
        Ok(match name {
            "v_and_b32" | "v_or_b32" | "v_xor_b32" | "v_add_nc_u32" | "v_sub_nc_u32"
            | "v_subrev_nc_u32" | "v_mul_lo_u32" => {
                let (a, b) = (s(self, 0)?, s(self, 1)?);
                let (op, a, b) = match name {
                    "v_and_b32" => (Bin::And, a, b),
                    "v_or_b32" => (Bin::Or, a, b),
                    "v_xor_b32" => (Bin::Xor, a, b),
                    "v_add_nc_u32" => (Bin::Add, a, b),
                    "v_sub_nc_u32" => (Bin::Sub, a, b),
                    "v_subrev_nc_u32" => (Bin::Sub, b, a),
                    _ => (Bin::Mul, a, b),
                };
                self.s.m.bin(c, op, a, b)
            }
            "v_xnor_b32" => {
                let (a, b) = (s(self, 0)?, s(self, 1)?);
                let x = self.s.m.bin(c, Bin::Xor, a, b);
                let ones = k(self, u32::MAX);
                self.s.m.bin(c, Bin::Xor, x, ones)
            }
            "v_not_b32" => {
                let a = s(self, 0)?;
                let ones = k(self, u32::MAX);
                self.s.m.bin(c, Bin::Xor, a, ones)
            }
            "v_lshlrev_b32" | "v_lshrrev_b32" | "v_ashrrev_i32" => {
                let (sh, a) = (s(self, 0)?, s(self, 1)?);
                let sh = m31(self, sh);
                let op = match name {
                    "v_lshlrev_b32" => Bin::Shl,
                    "v_lshrrev_b32" => Bin::LShr,
                    _ => Bin::AShr,
                };
                self.s.m.bin(c, op, a, sh)
            }
            "v_lshl_add_u32" | "v_lshl_or_b32" | "v_add_lshl_u32" | "v_and_or_b32"
            | "v_or3_b32" | "v_xad_u32" | "v_add3_u32" | "v_xor3_b32" => {
                let (a, b, d) = (s(self, 0)?, s(self, 1)?, s(self, 2)?);
                match name {
                    "v_lshl_add_u32" | "v_lshl_or_b32" => {
                        let b = m31(self, b);
                        let t = self.s.m.bin(c, Bin::Shl, a, b);
                        let op = if name == "v_lshl_add_u32" {
                            Bin::Add
                        } else {
                            Bin::Or
                        };
                        self.s.m.bin(c, op, t, d)
                    }
                    "v_add_lshl_u32" => {
                        let t = self.s.m.bin(c, Bin::Add, a, b);
                        let d = m31(self, d);
                        self.s.m.bin(c, Bin::Shl, t, d)
                    }
                    _ => {
                        let (o1, o2) = match name {
                            "v_and_or_b32" => (Bin::And, Bin::Or),
                            "v_or3_b32" => (Bin::Or, Bin::Or),
                            "v_xad_u32" => (Bin::Xor, Bin::Add),
                            "v_add3_u32" => (Bin::Add, Bin::Add),
                            _ => (Bin::Xor, Bin::Xor),
                        };
                        let t = self.s.m.bin(c, o1, a, b);
                        self.s.m.bin(c, o2, t, d)
                    }
                }
            }
            "v_mul_u32_u24" | "v_mul_i32_i24" => {
                let (a, b) = (s(self, 0)?, s(self, 1)?);
                let (sh, op) = (
                    k(self, 8),
                    if name == "v_mul_i32_i24" {
                        Bin::AShr
                    } else {
                        Bin::LShr
                    },
                );
                let a = self.s.m.bin(c, Bin::Shl, a, sh);
                let a = self.s.m.bin(c, op, a, sh);
                let b = self.s.m.bin(c, Bin::Shl, b, sh);
                let b = self.s.m.bin(c, op, b, sh);
                self.s.m.bin(c, Bin::Mul, a, b)
            }
            "v_bfe_u32" | "v_bfe_i32" => {
                let (a, off, w) = (s(self, 0)?, s(self, 1)?, s(self, 2)?);
                let w = m31(self, w);
                self.bfe(a, off, w, name == "v_bfe_i32")
            }
            "v_bfi_b32" => {
                let (m, a, b) = (s(self, 0)?, s(self, 1)?, s(self, 2)?);
                let ones = k(self, u32::MAX);
                let nm = self.s.m.bin(c, Bin::Xor, m, ones);
                let x = self.s.m.bin(c, Bin::And, m, a);
                let y = self.s.m.bin(c, Bin::And, nm, b);
                self.s.m.bin(c, Bin::Or, x, y)
            }
            "v_max_i32" | "v_min_i32" | "v_max_u32" | "v_min_u32" => {
                let (a, b) = (s(self, 0)?, s(self, 1)?);
                let p = match name {
                    "v_max_i32" => pred::SGT,
                    "v_min_i32" => pred::SLT,
                    "v_max_u32" => pred::IUGT,
                    _ => pred::IULT,
                };
                let t = self.s.m.cmp(c, p, a, b);
                self.s.m.select(c, t, a, b)
            }
            "v_mul_hi_u32" | "v_mul_hi_i32" => {
                let (a, b) = (s(self, 0)?, s(self, 1)?);
                self.mul_hi(a, b, name == "v_mul_hi_i32")
            }
            "v_alignbit_b32" | "v_alignbyte_b32" => {
                // The low dword of {a, b} >> shift.
                let (a, b, sh) = (s(self, 0)?, s(self, 1)?, s(self, 2)?);
                let sh = if name == "v_alignbyte_b32" {
                    let three = k(self, 3);
                    let t = self.s.m.bin(c, Bin::And, sh, three);
                    let k3 = k(self, 3);
                    self.s.m.bin(c, Bin::Shl, t, k3)
                } else {
                    m31(self, sh)
                };
                let k32 = k(self, 32);
                let lo = self.s.m.bin(c, Bin::LShr, b, sh);
                let left = self.s.m.bin(c, Bin::Sub, k32, sh);
                let left = m31(self, left);
                let hi = self.s.m.bin(c, Bin::Shl, a, left);
                let zero = k(self, 0);
                let none = self.s.m.cmp(c, pred::EQ, sh, zero);
                let hi = self.s.m.select(c, none, zero, hi);
                self.s.m.bin(c, Bin::Or, lo, hi)
            }
            "v_bfrev_b32" => {
                let a = s(self, 0)?;
                self.s
                    .op(c, "unary.i32", Attr::ReadNone, self.s.t.i32, 30, &[a])
            }
            "v_bcnt_u32_b32" => {
                let (a, b) = (s(self, 0)?, s(self, 1)?);
                let n = self
                    .s
                    .op(c, "unaryBits.i32", Attr::ReadNone, self.s.t.i32, 31, &[a]);
                self.s.m.bin(c, Bin::Add, n, b)
            }
            "v_mad_u32_u24" | "v_mad_i32_i24" => {
                let (a, b, d) = (s(self, 0)?, s(self, 1)?, s(self, 2)?);
                let (sh, op) = (
                    k(self, 8),
                    if name == "v_mad_i32_i24" {
                        Bin::AShr
                    } else {
                        Bin::LShr
                    },
                );
                let a = self.s.m.bin(c, Bin::Shl, a, sh);
                let a = self.s.m.bin(c, op, a, sh);
                let b = self.s.m.bin(c, Bin::Shl, b, sh);
                let b = self.s.m.bin(c, op, b, sh);
                let m = self.s.m.bin(c, Bin::Mul, a, b);
                self.s.m.bin(c, Bin::Add, m, d)
            }
            "v_min3_i32" | "v_max3_i32" | "v_min3_u32" | "v_max3_u32" | "v_med3_i32"
            | "v_med3_u32" => {
                let (a, b, d) = (s(self, 0)?, s(self, 1)?, s(self, 2)?);
                let signed = name.ends_with("i32");
                let (lt, gt) = if signed {
                    (pred::SLT, pred::SGT)
                } else {
                    (pred::IULT, pred::IUGT)
                };
                let pick = |l: &mut Self, p, x, y| {
                    let t = l.s.m.cmp(c, p, x, y);
                    l.s.m.select(c, t, x, y)
                };
                match &name[2..6] {
                    "min3" => {
                        let t = pick(self, lt, a, b);
                        pick(self, lt, t, d)
                    }
                    "max3" => {
                        let t = pick(self, gt, a, b);
                        pick(self, gt, t, d)
                    }
                    _ => {
                        let lo = pick(self, lt, a, b);
                        let hi = pick(self, gt, a, b);
                        let t = pick(self, lt, hi, d);
                        pick(self, gt, lo, t)
                    }
                }
            }
            "v_perm_b32" => {
                // Byte i of the result is byte S of {src0, src1} (src1 the
                // low dword) for selector byte S below 8; 8-11 repeat the
                // sign of bytes 1 and 3 of src1, then of src0; 12 is 0x00,
                // higher 0xFF.
                let Fields::Valu(v) = &inst.fields else {
                    unreachable!()
                };
                let sel = match v.src.get(2) {
                    Some(&Operand::Literal(x)) => x,
                    Some(&Operand::Const(k)) => crate::resource::inline(k).ok_or(name)?,
                    _ => {
                        // A computed selector: each byte picked at run time.
                        let (a, b, sv) = (s(self, 0)?, s(self, 1)?, s(self, 2)?);
                        let mut r = k(self, 0);
                        for i in 0..4u32 {
                            let (sh, ff) = (k(self, 8 * i), k(self, 0xFF));
                            let sel = self.s.m.bin(c, Bin::LShr, sv, sh);
                            let sel = self.s.m.bin(c, Bin::And, sel, ff);
                            // Select a dword and a byte within it.
                            // Later selects handle codes 8 and above.
                            let four = k(self, 4);
                            let zero = k(self, 0);
                            let high = self.s.m.bin(c, Bin::And, sel, four);
                            let high = self.s.m.cmp(c, pred::NE, high, zero);
                            let word = self.s.m.select(c, high, a, b);
                            let three = k(self, 3);
                            let index = self.s.m.bin(c, Bin::And, sel, three);
                            let bits = self.s.m.bin(c, Bin::Shl, index, three);
                            let x = self.s.m.bin(c, Bin::LShr, word, bits);
                            let mut byte = self.s.m.bin(c, Bin::And, x, ff);
                            // 8-11: the sign of bytes 1, 3 of src1, then of src0.
                            for (n, src, bit) in [(8, b, 15), (9, b, 31), (10, a, 15), (11, a, 31)]
                            {
                                let left = k(self, 31 - bit);
                                let t = self.s.m.bin(c, Bin::Shl, src, left);
                                let k31 = k(self, 31);
                                let t = self.s.m.bin(c, Bin::AShr, t, k31);
                                let t = self.s.m.bin(c, Bin::And, t, ff);
                                let kn = k(self, n);
                                let is = self.s.m.cmp(c, pred::EQ, sel, kn);
                                byte = self.s.m.select(c, is, t, byte);
                            }
                            let (k12, z) = (k(self, 12), k(self, 0));
                            let is12 = self.s.m.cmp(c, pred::EQ, sel, k12);
                            byte = self.s.m.select(c, is12, z, byte);
                            let above = self.s.m.cmp(c, pred::IUGT, sel, k12);
                            byte = self.s.m.select(c, above, ff, byte);
                            let at = k(self, 8 * i);
                            let byte = self.s.m.bin(c, Bin::Shl, byte, at);
                            r = self.s.m.bin(c, Bin::Or, r, byte);
                        }
                        return Ok(r);
                    }
                };
                let (a, b) = (s(self, 0)?, s(self, 1)?);
                let mut r = k(self, 0);
                for i in 0..4 {
                    let pick = sel >> (8 * i) & 0xFF;
                    let byte = match pick {
                        0..=7 => {
                            let (src, n) = if pick < 4 { (b, pick) } else { (a, pick - 4) };
                            let sh = k(self, 8 * n);
                            let t = self.s.m.bin(c, Bin::LShr, src, sh);
                            let ff = k(self, 0xFF);
                            self.s.m.bin(c, Bin::And, t, ff)
                        }
                        8..=11 => {
                            let src = if pick < 10 { b } else { a };
                            let bit = if pick % 2 == 0 { 15 } else { 31 };
                            let left = k(self, 31 - bit);
                            let t = self.s.m.bin(c, Bin::Shl, src, left);
                            let k31 = k(self, 31);
                            let t = self.s.m.bin(c, Bin::AShr, t, k31);
                            let ff = k(self, 0xFF);
                            self.s.m.bin(c, Bin::And, t, ff)
                        }
                        12 => continue,
                        _ => k(self, 0xFF),
                    };
                    let at = k(self, 8 * i);
                    let byte = self.s.m.bin(c, Bin::Shl, byte, at);
                    r = self.s.m.bin(c, Bin::Or, r, byte);
                }
                r
            }
            "v_bfm_b32" => {
                // ((1 << src0[4:0]) - 1) << src1[4:0]
                let (a, b) = (s(self, 0)?, s(self, 1)?);
                let one = k(self, 1);
                let (a, b) = (m31(self, a), m31(self, b));
                let m = self.s.m.bin(c, Bin::Shl, one, a);
                let m = self.s.m.bin(c, Bin::Sub, m, one);
                self.s.m.bin(c, Bin::Shl, m, b)
            }
            "v_cvt_pk_u8_f32" => {
                // src0 rounded to nearest even and saturated to a byte, into
                // byte src1[1:0] of src2.
                let f = self.fsrc(inst, 0)?;
                let (b, d) = (s(self, 1)?, s(self, 2)?);
                let f = self.unary(26, f);
                let (zero, max) = (self.s.m.f32(0), self.s.m.f32(255.0f32.to_bits()));
                let f = self.binary(35, f, zero);
                let f = self.binary(36, f, max);
                let x = self.s.m.cast(c, Cast::FpToUi, f, self.s.t.i32);
                let (three, k3) = (k(self, 3), k(self, 3));
                let sh = self.s.m.bin(c, Bin::And, b, three);
                let sh = self.s.m.bin(c, Bin::Shl, sh, k3);
                let x = self.s.m.bin(c, Bin::Shl, x, sh);
                let ff = k(self, 0xFF);
                let hole = self.s.m.bin(c, Bin::Shl, ff, sh);
                let ones = k(self, u32::MAX);
                let hole = self.s.m.bin(c, Bin::Xor, hole, ones);
                let d = self.s.m.bin(c, Bin::And, d, hole);
                self.s.m.bin(c, Bin::Or, d, x)
            }
            "v_ffbl_b32" => {
                // -1 for zero, as DXIL's first-bit-low.
                let a = s(self, 0)?;
                self.s
                    .op(c, "unaryBits.i32", Attr::ReadNone, self.s.t.i32, 32, &[a])
            }
            "v_mbcnt_lo_u32_b32" | "v_mbcnt_hi_u32_b32" => {
                // Bits of the mask's low (high) half below this lane, plus src1:
                // with an all-ones mask, the lane index.
                let (a, b) = (s(self, 0)?, s(self, 1)?);
                // Mesh lanes are the console's by construction; pixel and
                // vertex lanes are the host's, as their masks are.
                let mut every_lane = false;
                if self.mask_data == MaskData::Host {
                    // Host lanes: the mask must be one (a ballot) or all lanes.
                    let Fields::Valu(v) = &inst.fields else {
                        unreachable!()
                    };
                    let host = match v.src.first() {
                        Some(&Operand::Const(193)) => {
                            every_lane = true;
                            true
                        }
                        Some(&Operand::Scalar { code, .. }) => {
                            inst.read(Reg::S(code)).is_some_and(|m| {
                                self.x.st.masks.contains_key(&m) || self.x.st.highs.contains_key(&m)
                            })
                        }
                        _ => false,
                    };
                    if !host {
                        return Err("v_mbcnt of a mask that is no ballot (console lane layout)");
                    }
                    self.s.flags |= flags::WAVE_OPS;
                } else if self.s.mesh.is_none() {
                    self.cross_lane(false)?;
                }
                let mut lane = self.console_lane();
                if every_lane && !self.x.native.wave64 {
                    // The lane's own number in a wave32 program is 0 to 31, and a
                    // host wave of 64 is two of its waves: lanes 32 to 63 are 0 to
                    // 31 of the second. Left as the host's lane, the count below
                    // stopped at 32 in the whole upper half of a host wave. A pixel
                    // program dithers with the number (the glass program
                    // `b37565055f2f7d3b` adds a frame counter to it at 0x574c and
                    // takes the sum's low three bits as the corner of the light
                    // grid's cell it reads): on RADV, whose pixel waves are 64
                    // lanes, the upper half of each wave, 4 rows of every 8, read
                    // one corner in every pixel, another each frame, and windows
                    // showed bands that flickered. Nothing changes in a host wave
                    // of 32.
                    lane = m31(self, lane);
                }
                let below = if name == "v_mbcnt_lo_u32_b32" {
                    lane
                } else {
                    let (k32, z) = (k(self, 32), k(self, 0));
                    let t = self.s.m.bin(c, Bin::Sub, lane, k32);
                    let low = self.s.m.cmp(c, pred::IULT, lane, k32);
                    self.s.m.select(c, low, z, t)
                };
                // (1 << below) - 1, all ones from 32 on.
                let (one, k32, ones) = (k(self, 1), k(self, 32), k(self, u32::MAX));
                let sh = m31(self, below);
                let m = self.s.m.bin(c, Bin::Shl, one, sh);
                let m = self.s.m.bin(c, Bin::Sub, m, one);
                let full = self.s.m.cmp(c, pred::IUGE, below, k32);
                let m = self.s.m.select(c, full, ones, m);
                let x = self.s.m.bin(c, Bin::And, a, m);
                let n = self
                    .s
                    .op(c, "unaryBits.i32", Attr::ReadNone, self.s.t.i32, 31, &[x]);
                self.s.m.bin(c, Bin::Add, n, b)
            }
            _ => return Err(name),
        })
    }

    fn compare(&mut self, inst: &Inst, rest: &str) -> Result<(), Why> {
        let (op, ty) = rest.rsplit_once('_').ok_or("a compare")?;
        let c = self.cur;
        let r = match ty {
            "f32" | "f16" if op == "class" => {
                // Bit k of src1 tests class k: signalling NaN, quiet NaN,
                // -inf, -normal, -denormal, -0, +0, +denormal, +normal, +inf.
                let f16 = ty == "f16";
                let x = if f16 {
                    let Fields::Valu(v) = &inst.fields else {
                        unreachable!()
                    };
                    let mut h = self.half_src(inst, 0)?;
                    if v.abs & 1 != 0 {
                        let m = self.s.m.i32(0x7FFF);
                        h = self.s.m.bin(c, Bin::And, h, m);
                    }
                    if v.neg & 1 != 0 {
                        let s = self.s.m.i32(0x8000);
                        h = self.s.m.bin(c, Bin::Xor, h, s);
                    }
                    h
                } else {
                    let x = self.fsrc(inst, 0)?;
                    self.as_int(x)
                };
                let mask = self.src(inst, 1)?;
                let k = |l: &mut Self, v: u32| l.s.m.i32(v);
                let (exp_sh, sign_sh, exp_mask, mant_mask, quiet_bit) = if f16 {
                    (10, 15, 0x1F, 0x03FF, 0x0200)
                } else {
                    (23, 31, 0xFF, 0x7F_FFFF, 0x40_0000)
                };
                let (k_exp, k_sign, k_emax, mant, quiet) = (
                    k(self, exp_sh),
                    k(self, sign_sh),
                    k(self, exp_mask),
                    k(self, mant_mask),
                    k(self, quiet_bit),
                );
                let e = self.s.m.bin(c, Bin::LShr, x, k_exp);
                let e = self.s.m.bin(c, Bin::And, e, k_emax);
                let m = self.s.m.bin(c, Bin::And, x, mant);
                let neg = self.s.m.bin(c, Bin::LShr, x, k_sign);
                let zero = k(self, 0);
                let (e0, emax) = (
                    self.s.m.cmp(c, pred::EQ, e, zero),
                    self.s.m.cmp(c, pred::EQ, e, k_emax),
                );
                let m0 = self.s.m.cmp(c, pred::EQ, m, zero);
                let q = self.s.m.bin(c, Bin::And, x, quiet);
                let q = self.s.m.cmp(c, pred::NE, q, zero);
                // Positive classes 6-9; negative ones are 11 minus those.
                let (normal, inf, zero_c, denorm) =
                    (k(self, 8), k(self, 9), k(self, 6), k(self, 7));
                let t = self.s.m.select(c, m0, zero_c, denorm);
                let t = self.s.m.select(c, e0, t, normal);
                let t = self.s.m.select(c, emax, inf, t);
                let eleven = k(self, 11);
                let mirrored = self.s.m.bin(c, Bin::Sub, eleven, t);
                let is_neg = self.s.m.cmp(c, pred::NE, neg, zero);
                let t = self.s.m.select(c, is_neg, mirrored, t);
                let (one, snan) = (k(self, 1), k(self, 0));
                let nan_class = self.s.m.select(c, q, one, snan);
                let yes = self.s.m.bool(true);
                let nan = self.s.m.bin(c, Bin::Xor, m0, yes);
                let nan = self.s.m.bin(c, Bin::And, nan, emax);
                let t = self.s.m.select(c, nan, nan_class, t);
                let bit = self.s.m.bin(c, Bin::LShr, mask, t);
                let bit = self.s.m.bin(c, Bin::And, bit, one);
                self.s.m.cmp(c, pred::NE, bit, zero)
            }
            "f32" | "f16" => {
                // Always false or true, NaNs included: constants, as for the
                // integer compares. As `fcmp false`/`fcmp true`, which DXC
                // never emits, WARP removes its device at the first dispatch.
                if op == "f" || op == "tru" {
                    self.lane(inst, Some(op == "tru"));
                    return Ok(());
                }
                let (a, b) = if ty == "f16" {
                    (self.half_fsrc(inst, 0)?, self.half_fsrc(inst, 1)?)
                } else {
                    (self.fsrc(inst, 0)?, self.fsrc(inst, 1)?)
                };
                if op == "lg" {
                    // Ordered and not equal, false for a NaN, as `olt | ogt`.
                    // `fcmp one` means the same, but the AMD D3D12 driver
                    // runs it as unordered (true for a NaN) where NVIDIA
                    // and WARP do not; olt and ogt agree on all three.
                    let lt = self.s.m.cmp(c, pred::OLT, a, b);
                    let gt = self.s.m.cmp(c, pred::OGT, a, b);
                    self.s.m.bin(c, Bin::Or, lt, gt)
                } else {
                    let p = match op {
                        "lt" => pred::OLT,
                        "eq" => pred::OEQ,
                        "le" => pred::OLE,
                        "gt" => pred::OGT,
                        "ge" => pred::OGE,
                        "o" => pred::ORD,
                        "u" => pred::UNO,
                        "nge" => pred::ULT,
                        "nlg" => pred::UEQ,
                        "ngt" => pred::ULE,
                        "nle" => pred::UGT,
                        "neq" => pred::UNE,
                        "nlt" => pred::UGE,
                        _ => return Err(inst.name()),
                    };
                    self.s.m.cmp(c, p, a, b)
                }
            }
            "u64" | "i64" => {
                let (a, b) = (self.src64(inst, 0)?, self.src64(inst, 1)?);
                let signed = ty == "i64";
                let p = match op {
                    "eq" => pred::EQ,
                    "ne" | "lg" => pred::NE,
                    "lt" if signed => pred::SLT,
                    "le" if signed => pred::SLE,
                    "gt" if signed => pred::SGT,
                    "ge" if signed => pred::SGE,
                    "lt" => pred::IULT,
                    "le" => pred::IULE,
                    "gt" => pred::IUGT,
                    "ge" => pred::IUGE,
                    _ => return Err("a 64-bit compare"),
                };
                self.s.m.cmp(c, p, a, b)
            }
            "u32" | "i32" | "u16" | "i16" => {
                let (a, b) = if ty.ends_with("16") {
                    let (mut a, mut b) = (self.half_src(inst, 0)?, self.half_src(inst, 1)?);
                    if ty == "i16" {
                        let k16 = self.s.m.i32(16);
                        for x in [&mut a, &mut b] {
                            let t = self.s.m.bin(c, Bin::Shl, *x, k16);
                            *x = self.s.m.bin(c, Bin::AShr, t, k16);
                        }
                    }
                    (a, b)
                } else {
                    (self.src(inst, 0)?, self.src(inst, 1)?)
                };
                let signed = ty == "i32" || ty == "i16";
                let p = match op {
                    "eq" => pred::EQ,
                    "ne" | "lg" => pred::NE,
                    "lt" if signed => pred::SLT,
                    "le" if signed => pred::SLE,
                    "gt" if signed => pred::SGT,
                    "ge" if signed => pred::SGE,
                    "lt" => pred::IULT,
                    "le" => pred::IULE,
                    "gt" => pred::IUGT,
                    "ge" => pred::IUGE,
                    "f" | "t" => {
                        self.lane(inst, Some(op == "t"));
                        return Ok(());
                    }
                    _ => return Err("an integer compare"),
                };
                self.s.m.cmp(c, p, a, b)
            }
            _ => return Err(inst.name()),
        };
        self.lane_bits_for(inst, r);
        Ok(())
    }

    fn lane(&mut self, inst: &Inst, value: Option<bool>) {
        let b = self.s.m.bool(value == Some(true));
        self.lane_bits_for(inst, b);
    }

    fn lane_bits_for(&mut self, inst: &Inst, r: V) {
        let Fields::Valu(v) = &inst.fields else {
            return;
        };
        let code = if inst.name().starts_with("v_cmpx") {
            Some(EXEC)
        } else {
            match v.dst {
                Some(Operand::Scalar { code, .. }) => Some(code),
                _ => None,
            }
        };
        if let Some(lo) = code.and_then(|c| inst.write(Reg::S(c))) {
            self.lane_bits.insert(lo, r);
        }
        for &(_, w) in &inst.writes {
            self.vals
                .entry(w)
                .or_insert(Val::Missing("a lane mask read as data"));
        }
    }

    fn interp(&mut self, inst: &Inst, site: Site) -> Result<(), Why> {
        let Some(&interp) = self.interps.get(&site) else {
            return Err("the first half of an interpolation");
        };
        let name = inst.name();
        let (dst, src) = match &inst.fields {
            Fields::Vintrp { dst, src, .. } => (*dst, Some(*src)),
            Fields::Valu(v) => {
                if v.abs != 0 || v.neg != 0 {
                    return Err("interpolation operand modifiers");
                }
                (v.dst.ok_or("an interpolation")?, v.src.get(1).copied())
            }
            _ => unreachable!(),
        };
        let Operand::Vector { reg, .. } = dst else {
            return Err("an interpolation");
        };
        // A float operand of the instruction.
        let float = |l: &mut Self, op: Option<Operand>| -> Result<V, Why> {
            let x = l.operand(inst, &op.ok_or("an interpolation operand")?)?;
            Ok(l.as_float(x))
        };
        // What the result adds to the evaluated channel (a second half's
        // first half, when the halves evaluate on their own).
        let mut add = None;
        let (attribute, eval) = match *interp {
            Interp::Interpolated {
                attribute,
                barycentric,
                ..
            } => {
                let mode = interp_mode(barycentric).ok_or("pull-model interpolation")?;
                // (A packed parameter is constant on the host: weighed here too.)
                let eval = if self.per_vertex(attribute.row) || self.packed.contains_key(&attribute.row) {
                    // The element is read per vertex elsewhere, so it is
                    // constant: weigh its vertices with SV_Barycentrics.
                    let mut ij = [None; 2];
                    for (index, w) in ij.iter_mut().enumerate() {
                        let x = match self.barycentric(barycentric, index as u8) {
                            Val::I32(x) => x,
                            Val::Missing(w) => return Err(w),
                            Val::Bit(_) => unreachable!(),
                        };
                        *w = Some(self.as_float(x));
                    }
                    Eval::Weights {
                        p0: true,
                        i: ij[0],
                        j: ij[1],
                    }
                } else {
                    Eval::Mode(mode)
                };
                (attribute, eval)
            }
            // P0, the provoking vertex: a flat (nointerpolation) input.
            Interp::Vertex {
                attribute,
                vertex: 2,
            } => (attribute, Eval::Mode(1)),
            // P10 and P20: what the first and second halves weigh, P1 - P0
            // and P2 - P0, which is what the hardware holds for an
            // attribute the program also interpolates.
            Interp::Vertex { attribute, vertex } if self.interpolated(attribute.row) => {
                let one = Some(self.s.m.f32(1f32.to_bits()));
                let (i, j) = if vertex == 0 {
                    (one, None)
                } else {
                    (None, one)
                };
                (attribute, Eval::Weights { p0: false, i, j })
            }
            Interp::Vertex { .. } => return Err("a non-provoking vertex value"),
            // A half of an interpolation with computed i or j: P0 + i P10,
            // or the old dst (f16: the third operand) + j P20.
            Interp::Weighted { attribute } if name.starts_with("v_interp_p1") => {
                let i = Some(float(self, src)?);
                (
                    attribute,
                    Eval::Weights {
                        p0: true,
                        i,
                        j: None,
                    },
                )
            }
            Interp::Weighted { attribute } => {
                let old = match &inst.fields {
                    Fields::Valu(v) => v.src.get(2).copied(),
                    _ => Some(dst),
                };
                add = Some(float(self, old)?);
                let j = Some(float(self, src)?);
                (
                    attribute,
                    Eval::Weights {
                        p0: false,
                        i: None,
                        j,
                    },
                )
            }
        };
        let packing = match &self.x.native.io {
            StageIo::Ps { inputs, .. } => inputs
                .iter()
                .find(|i| i.row == attribute.row && i.fp16)
                .map(|i| {
                    let packs = if i.pack2 {
                        input_packs(&self.x.native.io, &self.s.inputs)
                    } else {
                        Vec::new()
                    };
                    (i.pack2, packs)
                }),
            _ => None,
        };
        let f16 = name.ends_with("_f16");
        // The evaluated channel plus `add`, as a float.
        let total = |l: &mut Self, row: u8, ch: u8| -> Result<V, Why> {
            let x = l.eval_channel(row, ch, eval)?;
            let x = l.as_float(x);
            Ok(match add {
                Some(a) => l.s.m.bin(l.cur, Bin::Add, a, x),
                None => x,
            })
        };
        let x = match packing {
            // `LARP_PACKED_HALVES`: the console's dword at each vertex, the half taken and
            // weighed here.
            Some((true, _)) if self.packed.contains_key(&attribute.row) => {
                let id = self.packed[&attribute.row];
                let ch = attribute.channel;
                if ch >= self.s.inputs[id].cols {
                    return Err("a packed 16-bit parameter's dword past its element");
                }
                let whole = name != "v_interp_p1ll_f16" && !f16;
                if whole && matches!(eval, Eval::Mode(1)) {
                    // The whole dword of a flat input: both halves, as the console holds them.
                    match self.load_any_input(id, ch) {
                        Val::I32(x) => x,
                        _ => return Err("a packed input"),
                    }
                } else if whole {
                    return Err("32-bit interpolation of a 16-bit input");
                } else {
                    let high = attribute.high;
                    let half_at = |l: &mut Self, k: u8| -> V {
                        let v = l.vertex_input(id, ch, k);
                        let c = l.cur;
                        let x = l.as_int(v);
                        let x = if high {
                            let k16 = l.s.m.i32(16);
                            l.s.m.bin(c, Bin::LShr, x, k16)
                        } else {
                            x
                        };
                        let mask = l.s.m.i32(0xFFFF);
                        let x = l.s.m.bin(c, Bin::And, x, mask);
                        let f32t = l.s.t.f32;
                        l.s.op(c, "legacyF16ToF32", Attr::ReadNone, f32t, 131, &[x])
                    };
                    let f = match eval {
                        Eval::Mode(1) => half_at(self, 0),
                        Eval::Mode(_) => return Err("a packed 16-bit parameter interpolated by the hardware"),
                        Eval::Weights { p0, i, j } => {
                            let v0 = half_at(self, 0);
                            let mut acc = p0.then_some(v0);
                            for (k, w) in [(1, i), (2, j)] {
                                let Some(w) = w else { continue };
                                let vk = half_at(self, k);
                                let c = self.cur;
                                let d = self.s.m.bin(c, Bin::Sub, vk, v0);
                                acc = Some(match acc {
                                    Some(a) => self.fmad(w, d, a),
                                    None => self.s.m.bin(c, Bin::Mul, w, d),
                                });
                            }
                            acc.ok_or("an interpolation")?
                        }
                    };
                    let f = match add {
                        Some(a) => self.s.m.bin(self.cur, Bin::Add, a, f),
                        None => f,
                    };
                    // `v_interp_p1ll_f16`: an f32 result from 16-bit vertex values; `v_interp_p2_f16`
                    // a 16-bit VALU result (as below).
                    if f16 && name != "v_interp_p1ll_f16" {
                        return self.finish_f16(inst, f, None);
                    }
                    self.as_int(f)
                }
            }
            None if f16 || attribute.high => return Err("a 16-bit read of a 32-bit input"),
            None => {
                let x = total(self, attribute.row, attribute.channel)?;
                self.as_int(x)
            }
            Some((pack2, packs)) => {
                // 16-bit values: one in the low half of each dword, or two
                // per dword (`packed_half`); the host's are 32-bit floats.
                let half = |l: &mut Self, h: u8| -> Result<Option<V>, Why> {
                    let src = if pack2 {
                        packed_half(&l.s.inputs, &packs, attribute.row, h)
                    } else {
                        h.is_multiple_of(2).then_some((attribute.row, h / 2))
                    };
                    match src {
                        Some((row, ch)) => total(l, row, ch).map(Some),
                        None => Ok(None),
                    }
                };
                let to_f16 = |l: &mut Self, f: V| l.f16_narrow(f, false);
                let h = 2 * attribute.channel + u8::from(attribute.high);
                let c = self.cur;
                if name == "v_interp_p1ll_f16" {
                    // An f32 result from 16-bit vertex values.
                    let f = half(self, h)?.ok_or("a packed input half no element holds")?;
                    self.as_int(f)
                } else if f16 {
                    // `v_interp_p2_f16` is a 16-bit VALU result like any other:
                    // omod, clamp, and the half op_sel bit 3 names
                    // ([`Self::finish_f16`]). A pixel interpolates in every
                    // lane (no guard, as below).
                    let f = half(self, h)?.ok_or("a packed input half no element holds")?;
                    return self.finish_f16(inst, f, None);
                } else if matches!(eval, Eval::Mode(1)) {
                    // The whole dword of a flat input: both halves.
                    let h = 2 * attribute.channel;
                    let z = self.s.m.i32(0);
                    let lo = match half(self, h)? {
                        Some(f) => to_f16(self, f),
                        None => z,
                    };
                    let hi = match half(self, h + 1)? {
                        Some(f) => to_f16(self, f),
                        None => z,
                    };
                    let k16 = self.s.m.i32(16);
                    let hi = self.s.m.bin(c, Bin::Shl, hi, k16);
                    self.s.m.bin(c, Bin::Or, lo, hi)
                } else {
                    return Err("32-bit interpolation of a 16-bit input");
                }
            }
        };
        // A pixel interpolates in every lane; guards only hide inactive ones.
        self.write(inst, Reg::V(reg), x, None);
        Ok(())
    }

    /// Whether the program reads attribute row `row` per vertex (an
    /// interpolation with computed barycentrics, or P10 or P20): then its
    /// element is declared constant and read with `attributeAtVertex`.
    fn per_vertex(&self, row: u8) -> bool {
        self.x.io.interps.iter().any(|(_, i)| match *i {
            Interp::Weighted { attribute } => attribute.row == row,
            Interp::Vertex { attribute, vertex } => {
                attribute.row == row && vertex != 2 && self.interpolated(row)
            }
            Interp::Interpolated { .. } => false,
        })
    }

    /// Whether the program interpolates attribute row `row` (so the
    /// hardware holds P1 - P0 and P2 - P0 for it).
    fn interpolated(&self, row: u8) -> bool {
        self.x.io.interps.iter().any(|(_, i)| match *i {
            Interp::Interpolated { attribute, .. } | Interp::Weighted { attribute } => {
                attribute.row == row
            }
            Interp::Vertex { .. } => false,
        })
    }

    /// Channel `ch` of input row `row` evaluated as `eval` says, as raw bits.
    fn eval_channel(&mut self, row: u8, ch: u8, eval: Eval) -> Result<V, Why> {
        let (id, col) = self
            .find_input(row, ch)
            .ok_or("an input the signature lacks")?;
        let mode = match eval {
            Eval::Mode(mode) => mode,
            Eval::Weights { .. } => 1,
        };
        let e = &mut self.s.inputs[id];
        if e.interp != mode && e.usage != 0 {
            return Err("one input interpolated two ways");
        }
        e.interp = mode;
        let Eval::Weights { p0, i, j } = eval else {
            return match self.load_any_input(id, col) {
                Val::I32(x) => Ok(x),
                _ => Err("an input"),
            };
        };
        let v0 = self.vertex_input(id, col, 0);
        let c = self.cur;
        let mut acc = p0.then_some(v0);
        for (k, w) in [(1, i), (2, j)] {
            let Some(w) = w else { continue };
            let vk = self.vertex_input(id, col, k);
            let d = self.s.m.bin(c, Bin::Sub, vk, v0);
            acc = Some(match acc {
                Some(a) => self.fmad(w, d, a),
                None => self.s.m.bin(c, Bin::Mul, w, d),
            });
        }
        let acc = acc.ok_or("an interpolation")?;
        Ok(self.as_int(acc))
    }

    /// Vertex `k` (0 the provoking vertex, as `barycentric` orders them)
    /// of a constant input element's channel, as a float.
    fn vertex_input(&mut self, id: usize, col: u8, k: u8) -> V {
        let e = &mut self.s.inputs[id];
        e.usage |= 1 << col;
        let int = e.comp != 9;
        let (ty, suffix) = if int {
            (self.s.t.i32, ".i32")
        } else {
            (self.s.t.f32, ".f32")
        };
        self.s.flags |= flags::BARYCENTRICS;
        let entry = self.s.entry;
        let args = [
            self.s.m.i32(id as u32),
            self.s.m.i32(0),
            self.s.m.i8(col),
            self.s.m.i8(k),
        ];
        let v = self.s.op(
            entry,
            &format!("attributeAtVertex{suffix}"),
            Attr::ReadNone,
            ty,
            137,
            &args,
        );
        if int {
            self.s.m.cast(entry, Cast::Bitcast, v, self.s.t.f32)
        } else {
            v
        }
    }

    /// `x` (an f16 in the low bits) as the low half of VGPR `reg`: 16-bit
    /// results keep the register's high half (GFX10).
    fn low_half(&mut self, inst: &Inst, reg: u8, x: V) -> V {
        let c = self.cur;
        let old = match inst.read(Reg::V(reg)).map(|o| self.i32_of(o)) {
            Some(Ok(o)) => o,
            _ => self.s.m.i32(0),
        };
        let (high, low) = (self.s.m.i32(0xFFFF_0000), self.s.m.i32(0xFFFF));
        let old = self.s.m.bin(c, Bin::And, old, high);
        let x = self.s.m.bin(c, Bin::And, x, low);
        self.s.m.bin(c, Bin::Or, old, x)
    }

    fn image(&mut self, inst: &Inst, b: usize, i: usize) -> Result<(), Why> {
        let Fields::Image {
            data,
            addr,
            dmask,
            dim,
            unorm,
            a16,
            d16,
            tfe,
            lwe,
            ..
        } = &inst.fields
        else {
            unreachable!()
        };
        if *tfe || *lwe {
            return Err("an image access with tfe or lwe");
        }
        let name = inst.name();
        // A load or sample with no channel enabled returns the first.
        let dmask = if *dmask == 0 { &1 } else { dmask };
        let site = (b, i);
        let guard = self.guard(b, i)?;
        let c = self.cur;
        let (kind, coords) = match dim {
            0 => (1, 1),
            1 => (2, 2),
            2 => (4, 3),
            // Sampled (face coordinates and face, see `cube_direction`) or
            // sized only.
            3 if name.starts_with("image_sample")
                || name.starts_with("image_gather")
                || name == "image_get_resinfo" =>
            {
                (5, 3)
            }
            4 => (6, 2),
            5 => (7, 3),
            _ => return Err("an image dimension (cube loads or MSAA)"),
        };
        // Address VGPRs in order.
        let mut regs = Vec::new();
        for a in addr {
            if let Operand::Vector { reg, dwords } = *a {
                regs.extend((0..dwords).map(|k| reg + k));
            }
        }
        // Full 32-bit address VGPR at `reg_idx` (offset, bias, z-compare).
        let addr_u32 = |l: &mut Self, reg_idx: usize| -> Result<V, Why> {
            let r = *regs.get(reg_idx).ok_or("an image address")?;
            let v = inst.read(Reg::V(r)).ok_or("an image address")?;
            l.i32_of(v)
        };
        // With a16, two 16-bit components per VGPR starting at `base_reg`, low half first.
        let addr_packed = |l: &mut Self, base_reg: usize, k: usize| -> Result<V, Why> {
            let x = addr_u32(l, base_reg + if *a16 { k / 2 } else { k })?;
            if !*a16 {
                return Ok(x);
            }
            let c = l.cur;
            let (sh, mask) = (l.s.m.i32(16 * (k as u32 % 2)), l.s.m.i32(0xFFFF));
            let x = l.s.m.bin(c, Bin::LShr, x, sh);
            Ok(l.s.m.bin(c, Bin::And, x, mask))
        };
        let addr_val = |l: &mut Self, k: usize| -> Result<V, Why> { addr_packed(l, 0, k) };
        let src = self
            .descriptors
            .get(&(site, false))
            .copied()
            .ok_or("an untracked image")?;
        let store = name.starts_with("image_store");
        let uav = store
            || self
                .used_kind(src)
                .is_some_and(|u| u.kind == ResourceType::Uav);
        let props = (kind | if uav { 0x1000 } else { 0 }, 0x409);
        if let Some(op) = name.strip_prefix("image_atomic_") {
            // GLC returns the old value. DXIL implements subtraction by adding
            // the two's complement of the operand at the same width.
            let code = match op {
                "add" | "sub" => 0,
                "and" => 1,
                "or" => 2,
                "xor" => 3,
                "smin" => 4,
                "smax" => 5,
                "umin" => 6,
                "umax" => 7,
                "swap" => 8,
                "cmpswap" => u32::MAX,
                _ => return Err(name),
            };
            let Fields::Image { cache, .. } = &inst.fields else {
                unreachable!()
            };
            if *d16 || *a16 {
                return Err("a 16-bit image atomic");
            }
            // Compare-exchange consumes a replacement followed by a comparand.
            let compare = code == u32::MAX;
            let wide = match (compare, *dmask) {
                (false, 1) | (true, 3) => false,
                (false, 3) | (true, 15) => true,
                _ => return Err("an image atomic data mask"),
            };
            let iu = self.s.m.undef(self.s.t.i32);
            let mut cs = vec![iu; 3];
            for (k, slot) in cs.iter_mut().enumerate().take(coords) {
                *slot = addr_val(self, k)?;
            }
            let Operand::Vector { reg, .. } = *data else {
                return Err("image atomic data");
            };
            let width = if wide { 2 } else { 1 };
            let vals = self.vgprs(inst, data, if compare { 2 * width } else { width })?;
            let (ty, component) = if wide {
                self.s.flags |= flags::INT64 | flags::ATOMIC_TYPED64 | flags::ATOMIC_HEAP64;
                (self.s.m.int(64), 0x107) // one uint64_t in an R32G32_UINT view
            } else {
                (self.s.t.i32, 0x105)
            };
            let original = if wide {
                self.join64(vals[0], vals[1])
            } else {
                vals[0]
            };
            let value = if op == "sub" {
                let zero = self.s.m.int_const(ty, 0);
                self.s.m.bin(c, Bin::Sub, zero, original)
            } else {
                original
            };
            let h = self.handle(site, src, false, (kind | 0x1000, component))?;
            let mut args = vec![h];
            let (intrinsic, opcode) = if compare {
                let comparand = if wide {
                    self.join64(vals[2], vals[3])
                } else {
                    vals[1]
                };
                args.extend(cs);
                args.extend([comparand, value]);
                let intrinsic = if wide {
                    "atomicCompareExchange.i64"
                } else {
                    "atomicCompareExchange.i32"
                };
                (intrinsic, 79)
            } else {
                args.push(self.s.m.i32(code));
                args.extend(cs);
                args.push(value);
                (
                    if wide {
                        "atomicBinOp.i64"
                    } else {
                        "atomicBinOp.i32"
                    },
                    78,
                )
            };
            let at = self.begin_guarded(guard);
            let r = self
                .s
                .op(self.cur, intrinsic, Attr::NoUnwind, ty, opcode, &args);
            if cache.glc {
                let old = self.end_guarded(at, &[(r, original)])[0];
                if wide {
                    let (lo, hi) = self.split64(old);
                    self.write(inst, Reg::V(reg), lo, None);
                    self.write(inst, Reg::V(reg + 1), hi, None);
                } else {
                    self.write(inst, Reg::V(reg), old, None);
                }
            } else {
                self.end_guarded(at, &[]);
            }
            return Ok(());
        }
        if store {
            if name != "image_store" {
                return Err("an image store to a mip level");
            }
            // shortcut: stores are taken to write all four channels of a
            // float format (the console converts by the view's format).
            if *dmask != 0xF {
                return Err("an image store of some channels");
            }
            let iu = self.s.m.undef(self.s.t.i32);
            let mut cs = vec![iu; 3];
            for (k, slot) in cs.iter_mut().enumerate().take(coords) {
                *slot = addr_val(self, k)?;
            }
            let Operand::Vector { reg, .. } = *data else {
                return Err("image store data");
            };
            let mut vals = Vec::new();
            for k in 0..4u8 {
                // d16: two f16 channels per VGPR, low half first.
                let r = if *d16 { k / 2 } else { k };
                let v = inst.read(Reg::V(reg + r)).ok_or("image store data")?;
                vals.push(if *d16 {
                    let mut x = self.i32_of(v)?;
                    if k % 2 == 1 {
                        let k16 = self.s.m.i32(16);
                        x = self.s.m.bin(self.cur, Bin::LShr, x, k16);
                    }
                    let f32t = self.s.t.f32;
                    self.s
                        .op(self.cur, "legacyF16ToF32", Attr::ReadNone, f32t, 131, &[x])
                } else {
                    self.float_of(v)?
                });
            }
            let h = self.handle(site, src, false, props)?;
            let at = self.begin_guarded(guard);
            let mut args = vec![h];
            args.extend(cs);
            args.extend(vals);
            args.push(self.s.m.i8(0xF));
            let void = self.s.t.void;
            self.s.op(
                self.cur,
                "textureStore.f32",
                Attr::NoUnwind,
                void,
                67,
                &args,
            );
            self.end_guarded(at, &[]);
            return Ok(());
        }
        let has_cl = name.ends_with("_cl");
        let (op, sample) = match name {
            "image_sample" | "image_sample_o" | "image_sample_cl" => (60, true),
            "image_sample_lz" | "image_sample_l" | "image_sample_lz_o" => (62, true),
            "image_sample_b" | "image_sample_b_cl" => (61, true),
            "image_sample_c_lz" => (65, true),
            "image_sample_d" | "image_sample_d_cl" => (63, true),
            "image_get_lod" if self.s.pixel => (81, true),
            // Implicit derivatives: pixel shaders only.
            "image_sample_c" if self.s.pixel => (64, true),
            "image_sample_c_cl" if self.s.pixel => (64, true),
            "image_gather4" | "image_gather4_lz" | "image_gather4_lz_o" | "image_gather4_l" | "image_gather4_l_o" => (73, true),
            "image_load" | "image_load_mip" => (66, false),
            "image_get_resinfo" => (72, false),
            _ => return Err(name),
        };
        if op == 72 {
            // Width, height, depth or layers, levels (per dmask) of the level
            // in the first address: DXIL's dimensions; a channel DXIL leaves
            // out reads 1 (UAVs: one level).
            let h = self.handle(site, src, false, props)?;
            let mip = if uav {
                self.s.m.undef(self.s.t.i32)
            } else {
                addr_val(self, 0)?
            };
            let i32t = self.s.t.i32;
            let dims = self.s.m.named_struct("dx.types.Dimensions", vec![i32t; 4]);
            let d = self
                .s
                .op(c, "getDimensions", Attr::ReadOnly, dims, 72, &[h, mip]);
            let one = self.s.m.i32(1);
            let present = match kind {
                1 => [true, false, false, true],
                2 | 5 | 6 => [true, true, false, true],
                _ => [true, true, true, true],
            };
            let Operand::Vector { reg, .. } = *data else {
                return Err("an image result");
            };
            for (k, ch) in (0..4u32).filter(|ch| dmask >> ch & 1 != 0).enumerate() {
                let x = if ch == 3 && uav || !present[ch as usize] {
                    one
                } else {
                    self.s.m.extract(c, d, ch)
                };
                self.write(inst, Reg::V(reg + k as u8), x, guard);
            }
            return Ok(());
        }
        if uav && op != 66 {
            return Err("sampling a UAV");
        }
        let h = self.handle(site, src, false, props)?;
        let fu = self.s.m.undef(self.s.t.f32);
        let iu = self.s.m.undef(self.s.t.i32);
        // A gather at a named level, done as four texel reads (below).
        let mut gathered: Option<[V; 4]> = None;
        // The results to take the channels from: one, or one per sampler a branch chooses
        // between, with the number of the chosen one (`chosen_samplers`).
        let mut chosen = None;
        let rs = if sample {
            let ss = self
                .descriptors
                .get(&(site, true))
                .copied()
                .ok_or("an untracked sampler")?;
            // Comparison: the reference value is the first address after
            // the bias, and the sampler is a comparison sampler.
            let cmp = matches!(op, 64 | 65);
            if cmp && (*a16 || dmask.count_ones() != 1) {
                return Err("a comparison sample of 16-bit coordinates or several channels");
            }
            let sprops = (14 | if cmp { 0x8000 } else { 0 }, 0);
            let shs = match self.chosen_samplers(site, ss, sprops)? {
                Some((handles, edge)) => {
                    chosen = Some(edge);
                    handles
                }
                None => vec![self.handle(site, ss, true, sprops)?],
            };
            let sh = shs[0];
            // Texel offsets (`_o`) come first: x in bits 0-5, y in 8-13,
            // signed (programmable offsets: gathers only).
            let offset_word = name.ends_with("_o");
            let first = usize::from(offset_word)
                + usize::from(name.starts_with("image_sample_b"))
                + usize::from(cmp);
            // Coordinates the size divides (not the array slice); explicit
            // gradients (x then y) come before the coordinates.
            let spatial = coords - usize::from(kind == 6 || kind == 7);
            // A cube's gradients are the two of its face coordinates.
            let grads = if kind == 5 { 2 } else { spatial };
            // On GFX10.3, `a16` packs coordinates and LOD/clamp, not gradients;
            // 16-bit gradients use the separate `_g16` opcodes (not lowered here).
            let deriv_regs = if op == 63 { grads } else { 0 };
            let coord_base = first + 2 * deriv_regs;
            // With a16, sampling coordinates, LOD and clamp are f16.
            let to_float = |l: &mut Self, x: V| {
                if *a16 {
                    let f = l.s.t.f32;
                    l.s.op(l.cur, "legacyF16ToF32", Attr::ReadNone, f, 131, &[x])
                } else {
                    l.as_float(x)
                }
            };
            if kind == 5 && (*unorm || op == 81) {
                return Err("a cube sample with texel coordinates or a level query");
            }
            // The coordinates the host's sampler takes, of the coordinate VGPRs' values `raw`
            // (from `coord_base`): the f16 halves under a16, a cube's direction, texel
            // coordinates divided by the size of level 0.
            // A level query (`image_get_lod`, op 81) takes only spatial
            // coordinates — no array slice VGPR is read by the shader.
            let read_coords = if op == 81 { spatial } else { coords };
            let make_coords = |l: &mut Self, raw: &[V]| -> Vec<V> {
                let mut cs = vec![fu; 4];
                for (k, slot) in cs.iter_mut().enumerate().take(read_coords) {
                    let mut x = raw[if *a16 { k / 2 } else { k }];
                    if *a16 {
                        let c = l.cur;
                        let (sh, mask) = (l.s.m.i32(16 * (k as u32 % 2)), l.s.m.i32(0xFFFF));
                        let t = l.s.m.bin(c, Bin::LShr, x, sh);
                        x = l.s.m.bin(c, Bin::And, t, mask);
                    }
                    *slot = to_float(l, x);
                }
                if kind == 5 {
                    let dir = l.cube_direction(cs[0], cs[1], cs[2]);
                    cs[..3].copy_from_slice(&dir);
                }
                if *unorm {
                    // Texel coordinates: divided by the size of level 0.
                    let i32t = l.s.t.i32;
                    let dims = l.s.m.named_struct("dx.types.Dimensions", vec![i32t; 4]);
                    let z = l.s.m.i32(0);
                    let d = l.s.op(c, "getDimensions", Attr::ReadOnly, dims, 72, &[h, z]);
                    for (k, slot) in cs.iter_mut().enumerate().take(spatial) {
                        let n = l.s.m.extract(c, d, k as u32);
                        let n = l.s.m.cast(c, Cast::UiToFp, n, l.s.t.f32);
                        *slot = l.s.m.bin(c, Bin::SDiv, *slot, n);
                    }
                }
                cs
            };
            let coord_regs = if *a16 { read_coords.div_ceil(2) } else { read_coords };
            let raw = (0..coord_regs)
                .map(|j| addr_u32(self, coord_base + j))
                .collect::<Result<Vec<_>, _>>()?;
            let mut cs = make_coords(self, &raw);
            if op == 81 && shs.len() > 1 {
                return Err("a level query with a sampler chosen by control flow");
            }
            if op == 81 {
                // The clamped then the unclamped level of detail.
                let Operand::Vector { reg, .. } = *data else {
                    return Err("an image result");
                };
                // Only the spatial coordinates: an array's layer must be
                // undef (DXIL validation).
                for slot in cs.iter_mut().skip(spatial) {
                    *slot = fu;
                }
                let f32t = self.s.t.f32;
                for (k, ch) in (0..2u32).filter(|ch| dmask >> ch & 1 != 0).enumerate() {
                    let clamped = self.s.m.bool(ch == 0);
                    let lod = self.s.op(
                        c,
                        "calculateLOD.f32",
                        Attr::ReadOnly,
                        f32t,
                        81,
                        &[h, sh, cs[0], cs[1], cs[2], clamped],
                    );
                    let x = self.as_int(lod);
                    self.write(inst, Reg::V(reg + k as u8), x, guard);
                }
                return Ok(());
            }
            let offsets = if kind == 5 {
                0
            } else {
                (coords - usize::from(kind == 6 || kind == 7)).min(3)
            };
            let zero = self.s.m.i32(0);
            let mut os = vec![iu; 3];
            for o in os.iter_mut().take(offsets) {
                *o = zero;
            }
            if offset_word && offsets > 0 {
                // The offset word is always 32-bit (6-bit signed X/Y/Z in bits
                // 0..5, 8..13, 16..21), even under `a16`. DXIL `sample*` ops
                // require immediate constant offsets in -8..=7; fold constant
                // words in range directly, and keep dynamic extraction for
                // programmable gathers / out-of-range offsets.
                let w = addr_u32(self, 0)?;
                let folded = self.s.m.int_value(w).and_then(|w| {
                    let w = w as u32;
                    let fields: Vec<i32> = (0..offsets)
                        .map(|k| {
                            let x = (w >> (8 * k) & 0x3F) as i32;
                            if x >= 32 { x - 64 } else { x }
                        })
                        .collect();
                    fields.iter().all(|&f| (-8..=7).contains(&f)).then_some(fields)
                });
                if let Some(fields) = folded {
                    for (o, f) in os.iter_mut().zip(fields) {
                        *o = self.s.m.i32(f as u32);
                    }
                } else {
                    for (k, at) in [(0, 26), (1, 18), (2, 10)].into_iter().take(offsets) {
                        // Bits at..at+5 sign-extended: shift up, then down.
                        let left = self.s.m.i32(at);
                        let t = self.s.m.bin(c, Bin::Shl, w, left);
                        let k26 = self.s.m.i32(26);
                        os[k] = self.s.m.bin(c, Bin::AShr, t, k26);
                    }
                }
            }
            // A point sampler of the console with its truncation bit clear (word 0, bit 27) rounds
            // the scaled coordinate to nearest-even on a grid of a texel, then drops the fraction
            // (Mesa's RADV reads the bit so, commit 58f25098); the host's (D3D's) truncates. PC
            // RDNA2 (gfx1036) point samples read back a grid of 1/256 of a texel, D3D's 8 subtexel
            // bits: (5 - 1/128) / 32 reads texel 4 there, which a 1/64 grid would round to 5. On
            // NVIDIA, u = n * (1 / w) a few ULPs above an edge reads the texel before it, where the
            // console rounds to the one after.
            //
            // For the programs `by_hash::ROUNDED_POINT_SAMPLES` names (each entry says which of its
            // samples read at edges and what the texel before breaks), the coordinates move up by
            // 1/512 of a texel of the level the host reads, half that grid step. That moves only
            // coordinates within 1/512 of a texel below an edge, which a rounding grid of 1/256 or
            // coarser sends to the texel after it; a coordinate further below reads what it read
            // before. Every other program truncates as the host does. Unnormalised coordinates,
            // implicit levels, gathers, and samplers from the heap or chosen by control flow are
            // left alone.
            if op == 62
                && super::by_hash::current_lowering().rounded_points
                && !*unorm
                && kind != 5
                && let Source::Constant(w) = ss
                && let [w0, w1, w2, w3, ..] = w[..]
                && point_rounds(w0, w2)
            {
                let (i32t, f32t) = (self.s.t.i32, self.s.t.f32);
                let dims = self.s.m.named_struct("dx.types.Dimensions", vec![i32t; 4]);
                let zero = self.s.m.i32(0);
                let sampler = super::StaticSampler::from_words([w0, w1, w2, w3]);
                // The level the host's sampler reads: the named one (0 for `_lz`) plus the
                // sampler's bias, within the sampler's levels, rounded half up (D3D's point mip
                // filter), within the view's. It is level 0, with nothing to compute, when the
                // sampler's levels are 0 to 0 (as without a mip filter) or for `_lz` with no
                // bias up and no least level above 0.
                let named_level = name == "image_sample_l";
                let mip = if sampler.max_lod == 0.0 && sampler.min_lod == 0.0
                    || !named_level && sampler.mip_lod_bias <= 0.0 && sampler.min_lod == 0.0
                {
                    zero
                } else {
                    let bias = self.s.m.f32(sampler.mip_lod_bias.to_bits());
                    let biased = if named_level {
                        let lod = addr_packed(self, coord_base, coords)?;
                        let lod = to_float(self, lod);
                        self.s.m.bin(c, Bin::Add, lod, bias)
                    } else {
                        bias
                    };
                    let hi = self.s.m.f32(sampler.max_lod.to_bits());
                    let lo = self.s.m.f32(sampler.min_lod.to_bits());
                    let lod = self.binary(36, biased, hi); // min
                    let lod = self.binary(35, lod, lo); // max
                    let half = self.s.m.f32(0.5f32.to_bits());
                    let lod = self.s.m.bin(c, Bin::Add, lod, half);
                    // The sampler's bounds are nonnegative, so conversion floors the level.
                    let mip = self.s.m.cast(c, Cast::FpToUi, lod, i32t);
                    let base = self.s.op(c, "getDimensions", Attr::ReadOnly, dims, 72, &[h, zero]);
                    let levels = self.s.m.extract(c, base, 3);
                    let one = self.s.m.i32(1);
                    let last = self.s.m.bin(c, Bin::Sub, levels, one);
                    self.s.op(c, "binary.i32", Attr::ReadNone, i32t, 40, &[mip, last]) // UMin
                };
                let d = self.s.op(c, "getDimensions", Attr::ReadOnly, dims, 72, &[h, mip]);
                let step = self.s.m.f32((1.0f32 / 512.0).to_bits());
                for (k, slot) in cs.iter_mut().enumerate().take(spatial) {
                    let n = self.s.m.extract(c, d, k as u32);
                    let n = self.s.m.cast(c, Cast::UiToFp, n, f32t);
                    let by = self.s.m.bin(c, Bin::SDiv, step, n);
                    *slot = self.s.m.bin(c, Bin::Add, *slot, by);
                }
            }
            let mut args = vec![h, sh];
            args.extend(&cs);
            let clamp = if has_cl {
                let x = addr_packed(self, coord_base, coords)?;
                to_float(self, x)
            } else {
                fu
            };
            // With a16 the bias is an f16 in the low half of its word (the word is whole, the
            // value is not).
            let read_bias = |l: &mut Self| -> Result<V, Why> {
                let bias = addr_u32(l, usize::from(offset_word))?;
                Ok(if *a16 {
                    let low = l.s.m.i32(0xFFFF);
                    let bias = l.s.m.bin(c, Bin::And, bias, low);
                    to_float(l, bias)
                } else {
                    l.as_float(bias)
                })
            };
            // The operation and its opcode, or none where the reads are made here (a gather at a
            // level).
            let call: Option<(&'static str, u32)> = match op {
                // A compute program: the console runs it in whole-quad mode and its sampler takes
                // the derivatives from the lanes of each quad (lanes 4k..4k+3, in the order top
                // left, top right, bottom left, bottom right). The host's compute programs have
                // no screen derivatives (the validator refuses `sample` there), so the sample is
                // made by gradients: across x lane 1's coordinates less lane 0's, across y lane
                // 2's less lane 0's, the same for the four lanes of the quad ([`Self::quad_lanes`]),
                // of the coordinates the host's sampler takes (a cube's direction, not the array
                // layer). A bias scales both gradients by 2^bias: the level they select is the
                // one the bias moves to, and their ratio (anisotropy) is kept.
                60 | 61 if self.s.threads.is_some() && self.s.mesh.is_none() => {
                    self.cross_lane(false)?;
                    let bias = if op == 61 { Some(read_bias(self)?) } else { None };
                    let mut lanes: [Vec<V>; 3] = Default::default();
                    for (j, &x) in raw.iter().enumerate() {
                        let r = *regs.get(coord_base + j).ok_or("an image address")?;
                        let v = inst.read(Reg::V(r)).ok_or("an image address")?;
                        let q = self.quad_lanes(v, x);
                        for (l, x) in lanes.iter_mut().zip(q) {
                            l.push(x);
                        }
                    }
                    let [c0, c1, c2] = lanes.map(|raw| make_coords(self, &raw));
                    let scale = bias.map(|b| self.unary(21, b)); // 2^bias (Exp is base 2)
                    let mut g = vec![fu; 6];
                    for k in 0..if kind == 5 { 3 } else { spatial } {
                        let mut dx = self.s.m.bin(c, Bin::Sub, c1[k], c0[k]);
                        let mut dy = self.s.m.bin(c, Bin::Sub, c2[k], c0[k]);
                        if let Some(s) = scale {
                            dx = self.s.m.bin(c, Bin::Mul, dx, s);
                            dy = self.s.m.bin(c, Bin::Mul, dy, s);
                        }
                        g[k] = dx;
                        g[3 + k] = dy;
                    }
                    args.extend(&os);
                    args.extend(g);
                    args.push(clamp);
                    Some(("sampleGrad.f32", 63))
                }
                // A vertex or mesh program has no derivatives.
                // shortcut: such a sample reads level 0 (a bias: that level).
                60 if !self.s.pixel => {
                    let lod = self.s.m.f32(0);
                    let lod = if has_cl {
                        self.binary(35, lod, clamp) // maximum
                    } else {
                        lod
                    };
                    args.extend(&os);
                    args.push(lod);
                    Some(("sampleLevel.f32", 62))
                }
                60 => {
                    args.extend(&os);
                    args.push(clamp);
                    Some(("sample.f32", 60))
                }
                61 => {
                    let bias = read_bias(self)?;
                    args.extend(&os);
                    if self.s.pixel {
                        args.extend([bias, clamp]);
                        Some(("sampleBias.f32", 61))
                    } else {
                        // As above: the bias is the level.
                        let lod = if has_cl {
                            self.binary(35, bias, clamp) // maximum
                        } else {
                            bias
                        };
                        args.push(lod);
                        Some(("sampleLevel.f32", 62))
                    }
                }
                63 if kind == 5 => {
                    // A cube with explicit gradients: the host wants them
                    // as changes of the direction, the console gives the
                    // changes of the face coordinates (the face is one
                    // unit wide). The level they select is taken from the
                    // longer of the two, in texels, and sampled directly.
                    // shortcut: no anisotropic filtering for these samples
                    // (the longer axis alone decides the level).
                    let mut len = [fu; 2];
                    for (axis, slot) in len.iter_mut().enumerate() {
                        let mut sum = self.s.m.f32(0);
                        for k in 0..2 {
                            let x = addr_u32(self, first + axis * deriv_regs + k)?;
                            let x = self.as_float(x);
                            let sq = self.s.m.bin(c, Bin::Mul, x, x);
                            sum = self.s.m.bin(c, Bin::Add, sum, sq);
                        }
                        *slot = self.unary(24, sum); // square root
                    }
                    let longer = self.binary(35, len[0], len[1]); // maximum
                    let i32t = self.s.t.i32;
                    let dims = self.s.m.named_struct("dx.types.Dimensions", vec![i32t; 4]);
                    let z = self.s.m.i32(0);
                    let d = self
                        .s
                        .op(c, "getDimensions", Attr::ReadOnly, dims, 72, &[h, z]);
                    let width = self.s.m.extract(c, d, 0);
                    let width = self.s.m.cast(c, Cast::UiToFp, width, self.s.t.f32);
                    let texels = self.s.m.bin(c, Bin::Mul, longer, width);
                    // DXIL unary opcode 23 (`Log`) is base-2 log (`log2`); a
                    // length of 0 gives minus infinity, which the sampler
                    // clamps to level 0.
                    let lod = self.unary(23, texels);
                    // SampleLevel takes no clamp, so the instruction's least
                    // level (`_cl`), which the other samples hand to the
                    // host's sampler, is applied to the level here.
                    let lod = if has_cl {
                        self.binary(35, lod, clamp) // maximum
                    } else {
                        lod
                    };
                    args.extend(&os);
                    args.push(lod);
                    Some(("sampleLevel.f32", 62))
                }
                63 => {
                    let mut g = vec![fu; 6];
                    for k in 0..spatial {
                        let x = addr_u32(self, first + k)?;
                        g[k] = self.as_float(x);
                        let y = addr_u32(self, first + deriv_regs + k)?;
                        g[3 + k] = self.as_float(y);
                    }
                    args.extend(&os);
                    args.extend(g);
                    args.push(clamp);
                    Some(("sampleGrad.f32", 63))
                }
                64 | 65 => {
                    let reference = addr_u32(self, first - 1)?;
                    let reference = self.as_float(reference);
                    args.extend(&os);
                    args.push(reference);
                    let name = if op == 64 {
                        args.push(clamp);
                        "sampleCmp.f32"
                    } else {
                        "sampleCmpLevelZero.f32"
                    };
                    Some((name, op))
                }
                62 => {
                    let lod = if name == "image_sample_l" {
                        let x = addr_packed(self, coord_base, coords)?;
                        to_float(self, x)
                    } else {
                        self.s.m.f32(0)
                    };
                    args.extend(&os);
                    args.push(lod);
                    Some(("sampleLevel.f32", 62))
                }
                _ => {
                    if name == "image_gather4" {
                        return Err("a gather with implicit level");
                    }
                    if dmask.count_ones() != 1 {
                        return Err("a gather of several channels");
                    }
                    if matches!(name, "image_gather4_l" | "image_gather4_l_o")
                        && coords == 2
                        && spatial == 2
                    {
                        // The host's gather has no level: it read level 0
                        // where the title names one (the depth pyramid its
                        // occlusion tests read: most of the world was
                        // culled against the wrong depths). The four texels
                        // are read at the level instead, in the gather's
                        // order: (u0,v1) (u1,v1) (u1,v0) (u0,v0).
                        // With an offset too (`image_gather4_l_o`): the
                        // offset is in texels of that level.
                        // The title's meshlet culling takes a 4x4 block of
                        // the pyramid as one gather and three offset ones
                        // ((2,0), (0,2), (2,2)); the three read level 0,
                        // two texels beside the first one's place, so a
                        // meshlet three or four texels wide was tested
                        // against a quarter of what it covers.
                        // shortcut: the level is rounded to a whole one and
                        // coordinates past the edge are clamped, whatever
                        // the sampler says.
                        let lod = addr_packed(self, coord_base, coords)?;
                        let lod = to_float(self, lod);
                        let (i32t, f32t) = (self.s.t.i32, self.s.t.f32);
                        let zero = self.s.m.f32(0);
                        let lod = self.binary(35, lod, zero); // maximum
                        let lod = self.unary(26, lod); // round to nearest
                        let mip = self.s.m.cast(c, Cast::FpToUi, lod, i32t);
                        let dims = self.s.m.named_struct("dx.types.Dimensions", vec![i32t; 4]);
                        // Clamp `mip` to `MipLevels - 1`: unlike hardware `image_gather4_l`,
                        // `getDimensions` and `textureLoad` return zero when `mip >= MipLevels`.
                        let izero = self.s.m.i32(0);
                        let ione = self.s.m.i32(1);
                        let d0 = self
                            .s
                            .op(c, "getDimensions", Attr::ReadOnly, dims, 72, &[h, izero]);
                        let levels = self.s.m.extract(c, d0, 3);
                        let levels = self
                            .s
                            .op(c, "binary.i32", Attr::ReadNone, i32t, 39, &[levels, ione]); // umax
                        let max_mip = self.s.m.bin(c, Bin::Sub, levels, ione);
                        let mip = self
                            .s
                            .op(c, "binary.i32", Attr::ReadNone, i32t, 40, &[mip, max_mip]); // umin
                        let d = self
                            .s
                            .op(c, "getDimensions", Attr::ReadOnly, dims, 72, &[h, mip]);
                        let half = self.s.m.f32(0.5f32.to_bits());
                        let one = self.s.m.f32(1.0f32.to_bits());
                        let (mut lo, mut hi) = ([iu; 2], [iu; 2]);
                        for k in 0..2 {
                            let n = self.s.m.extract(c, d, k as u32);
                            let n = self.s.m.cast(c, Cast::UiToFp, n, f32t);
                            let last = self.s.m.bin(c, Bin::Sub, n, one);
                            let t = self.s.m.bin(c, Bin::Mul, cs[k], n);
                            let t = self.s.m.bin(c, Bin::Sub, t, half);
                            let first = self.unary(27, t); // round down
                            // The offset word's field (0 without one).
                            let by = self.s.m.cast(c, Cast::SiToFp, os[k], f32t);
                            let first = self.s.m.bin(c, Bin::Add, first, by);
                            let next = self.s.m.bin(c, Bin::Add, first, one);
                            for (slot, x) in [(&mut lo[k], first), (&mut hi[k], next)] {
                                let x = self.binary(35, x, zero); // maximum
                                let x = self.binary(36, x, last); // minimum
                                *slot = self.s.m.cast(c, Cast::FpToSi, x, i32t);
                            }
                        }
                        let ch = dmask.trailing_zeros();
                        let mut g = [fu; 4];
                        let texels = [(lo[0], hi[1]), (hi[0], hi[1]), (hi[0], lo[1]), (lo[0], lo[1])];
                        for (slot, (x, y)) in g.iter_mut().zip(texels) {
                            let r = self.s.op(
                                c,
                                "textureLoad.f32",
                                Attr::ReadOnly,
                                self.s.t.res_ret,
                                66,
                                &[h, mip, x, y, iu, iu, iu, iu],
                            );
                            *slot = self.s.m.extract(c, r, ch);
                        }
                        gathered = Some(g);
                        None
                    } else {
                        args.extend(&os[..2]);
                        args.push(self.s.m.i32(dmask.trailing_zeros()));
                        Some(("textureGather.f32", 73))
                    }
                }
            };
            match call {
                Some((op_name, opcode)) => {
                    let mut rs = Vec::new();
                    for &sh in &shs {
                        args[1] = sh;
                        rs.push(self.s.op(c, op_name, Attr::ReadOnly, self.s.t.res_ret, opcode, &args));
                    }
                    rs
                }
                None => Vec::new(),
            }
        } else {
            let mut cs = vec![iu; 3];
            for (k, slot) in cs.iter_mut().enumerate().take(coords) {
                *slot = addr_val(self, k)?;
            }
            let mip = if name == "image_load_mip" {
                addr_val(self, coords)?
            } else if uav {
                // Our declarations have four channels.
                self.s.flags |= flags::TYPED_UAV_LOADS;
                iu
            } else {
                self.s.m.i32(0)
            };
            let mut args = vec![h, mip];
            args.extend(&cs);
            args.extend([iu, iu, iu]);
            vec![self.s.op(
                c,
                "textureLoad.f32",
                Attr::ReadOnly,
                self.s.t.res_ret,
                66,
                &args,
            )]
        };
        let Operand::Vector { reg, .. } = *data else {
            return Err("an image result");
        };
        let channels: Vec<u32> = if op == 73 {
            vec![0, 1, 2, 3]
        } else {
            (0..4).filter(|ch| dmask >> ch & 1 != 0).collect()
        };
        let mut xs = Vec::new();
        for ch in channels {
            let x = match gathered {
                Some(g) => g[ch as usize],
                None => {
                    // The channel of the last result, or of the result the number picks.
                    let (&last, rest) = rs.split_last().ok_or("an image access without a result")?;
                    let mut x = self.s.m.extract(c, last, ch);
                    if let Some(edge) = chosen {
                        for (k, &r) in rest.iter().enumerate().rev() {
                            let y = self.s.m.extract(c, r, ch);
                            let k = self.s.m.i32(k as u32);
                            let is = self.s.m.cmp(c, pred::EQ, edge, k);
                            x = self.s.m.select(c, is, y, x);
                        }
                    }
                    x
                }
            };
            xs.push(if *d16 {
                // shortcut: d16 results are taken as floats, rounded to nearest even by
                // the memory unit (not by MODE, untested); integer formats would keep 16 bits.
                self.f16_bits(x, false, false)
            } else {
                self.as_int(x)
            });
        }
        if *d16 {
            // Two channels per VGPR, low half first (an odd last high half 0).
            let k16 = self.s.m.i32(16);
            xs = xs
                .chunks(2)
                .map(|p| match *p {
                    [lo, hi] => {
                        let hi = self.s.m.bin(c, Bin::Shl, hi, k16);
                        self.s.m.bin(c, Bin::Or, lo, hi)
                    }
                    _ => p[0],
                })
                .collect();
        }
        for (k, x) in xs.into_iter().enumerate() {
            self.write(inst, Reg::V(reg + k as u8), x, guard);
        }
        Ok(())
    }

    /// The direction a cube sample's face coordinates stand for: the
    /// console takes s and t in [1, 2] (`v_cubesc`/`v_cubetc` over
    /// `|v_cubema|`, plus 1.5) and the face id (`v_cubeid`), which the
    /// host's cube sampling turns back into the same texel.
    // shortcut: the view is taken as a cube, not a cube array (whose face
    // operand adds 8 × the slice).
    fn cube_direction(&mut self, s: V, t: V, face: V) -> [V; 3] {
        let c = self.cur;
        let k = |l: &mut Self, v: f32| l.s.m.f32(v.to_bits());
        let (two, three) = (k(self, 2.0), k(self, 3.0));
        let u = self.s.m.bin(c, Bin::Mul, s, two);
        let u = self.s.m.bin(c, Bin::Sub, u, three);
        let v = self.s.m.bin(c, Bin::Mul, t, two);
        let v = self.s.m.bin(c, Bin::Sub, v, three);
        let z = self.s.m.f32(0x8000_0000);
        let (nu, nv) = (
            self.s.m.bin(c, Bin::Sub, z, u),
            self.s.m.bin(c, Bin::Sub, z, v),
        );
        let (one, mone) = (k(self, 1.0), k(self, -1.0));
        let f = self.s.m.cast(c, Cast::FpToUi, face, self.s.t.i32);
        // Per face +x, -x, +y, -y, +z, -z.
        let table = [
            [one, mone, u, u, u, nu],
            [nv, nv, one, mone, nv, nv],
            [nu, u, v, nv, one, mone],
        ];
        table.map(|row| {
            let mut r = row[0];
            for (n, &x) in row.iter().enumerate().skip(1) {
                let kn = self.s.m.i32(n as u32);
                let is = self.s.m.cmp(c, pred::EQ, f, kn);
                r = self.s.m.select(c, is, x, r);
            }
            r
        })
    }

    fn buffer(&mut self, inst: &Inst, b: usize, i: usize) -> Result<(), Why> {
        let Fields::Buffer {
            data,
            addr,
            soffset,
            offset,
            offen,
            idxen,
            format,
            lds,
            tfe,
            ..
        } = &inst.fields
        else {
            unreachable!()
        };
        let name = inst.name();
        if name == "buffer_gl0_inv" || name == "buffer_gl1_inv" {
            // The host has no console buffer cache to invalidate.
            return Ok(());
        }
        if *lds || *tfe {
            return Err("a buffer access to LDS or with tfe");
        }
        if format.is_some() && !name.starts_with("tbuffer_load_format_") {
            return Err(name);
        }
        let site = (b, i);
        let guard = self.guard(b, i)?;
        let c = self.cur;
        let store = name.starts_with("buffer_store_");
        // DXIL atomic operations: add, and, or, xor, signed and unsigned
        // min and max, exchange; compare-exchange apart.
        let atomic = match name.strip_prefix("buffer_atomic_") {
            None => None,
            Some("add") => Some(0),
            Some("and") => Some(1),
            Some("or") => Some(2),
            Some("xor") => Some(3),
            Some("smin") => Some(4),
            Some("smax") => Some(5),
            Some("umin") => Some(6),
            Some("umax") => Some(7),
            Some("swap") => Some(8),
            Some("cmpswap") => Some(u32::MAX),
            Some(_) => return Err(name),
        };
        // Byte and 16-bit accesses: bits, and whether a load sign-extends.
        let narrow = match name {
            "buffer_load_ubyte" | "buffer_store_byte" => Some((8, false)),
            "buffer_load_sbyte" => Some((8, true)),
            "buffer_load_ushort" | "buffer_store_short" => Some((16, false)),
            "buffer_load_sshort" => Some((16, true)),
            _ => None,
        };
        // d16: two 16-bit channels per VGPR, low half first.
        let d16 = name.starts_with("buffer_") && name.contains("_format_d16_");
        let plain = name.replace("_format_d16_", "_format_");
        let (typed, count) = match plain
            .strip_prefix("buffer_load_")
            .or(plain.strip_prefix("buffer_store_"))
            .or(plain.strip_prefix("tbuffer_load_"))
        {
            _ if atomic.is_some() || narrow.is_some() => (false, 1),
            Some("dword") => (false, 1),
            Some("dwordx2") => (false, 2),
            Some("dwordx3") => (false, 3),
            Some("dwordx4") => (false, 4),
            Some("format_x") => (true, 1),
            Some("format_xy") => (true, 2),
            Some("format_xyz") => (true, 3),
            Some("format_xyzw") => (true, 4),
            _ => return Err(name),
        };
        let Operand::Vector { reg: areg, .. } = *addr else {
            return Err("a buffer address");
        };
        let vaddr = |l: &mut Self, k: u8| -> Result<V, Why> {
            let v = inst.read(Reg::V(areg + k)).ok_or("a buffer address")?;
            l.i32_of(v)
        };
        let index = if *idxen { Some(vaddr(self, 0)?) } else { None };
        let mut off = self.s.m.i32(u32::from(*offset));
        if *offen {
            let o = vaddr(self, u8::from(*idxen))?;
            off = self.s.m.bin(c, Bin::Add, off, o);
        }
        if !matches!(
            soffset,
            Operand::Scalar { code: NULL, .. } | Operand::Const(128)
        ) {
            let so = self.operand(inst, soffset)?;
            off = self.s.m.bin(c, Bin::Add, off, so);
        }
        let src = self
            .descriptors
            .get(&(site, false))
            .copied()
            .ok_or("an untracked buffer")?;
        let used = self.used_kind(src);
        let scalar_uint = typed && !d16 && used.is_some_and(|u| {
            u.kind == ResourceType::Uav
                && super::by_hash::current_lowering().uint_buffer == Some((u.user_data, u.table_offset_dwords))
                && self.table_place(src).is_some_and(|(_, dword)| dword == u.table_offset_dwords)
        });
        // Sixteen bits a channel through a view loaded from a fixed place of
        // a table, where every access through that place moves halves: the
        // bits go as they are, as unsigned integers through an unsigned
        // handle, and the host is told the place, where it shows a 16-bit
        // float or signed view as its unsigned twin
        // ([`super::HostShader::half_views`]).
        let half = if typed { self.half_place(src, inst) } else { None };
        let halves = half.is_some();
        let (base, extra) = self.built_offset(src)?;
        if base != 0 {
            let b = self.s.m.i32(base);
            off = self.s.m.bin(c, Bin::Add, off, b);
        }
        if let Some(x) = extra {
            off = self.s.m.bin(c, Bin::Add, off, x);
        }
        // A buffer the program picks from the view heap by an index it
        // computes: no used-resource entry gives its stride, the host's
        // table by heap slot does; the access becomes a raw one at the
        // element's byte. (Also tells the host this shader reads such
        // buffers.)
        let mut index = index;
        if let Some(stride) = self.slot_stride(src)?
            && let Some(element) = index
            && !typed
            && used.is_none()
        {
            let at = self.s.m.bin(c, Bin::Mul, element, stride);
            off = self.s.m.bin(c, Bin::Add, at, off);
            index = None;
        }
        // A structured buffer by its used-resource entry's stride: raw
        // bytes too. The host makes its buffer views raw (a raw read
        // through a structured view gives zeros on NVIDIA), and one kind
        // of view can then serve every shader that reads the buffer.
        if let (Some(element), Some(u)) = (index, used)
            && !typed
            && u.kind != ResourceType::Cbv
            && u.stride >= 4
            && u.stride.is_multiple_of(4)
        {
            let k = self.s.m.i32(u.stride);
            let at = self.s.m.bin(c, Bin::Mul, element, k);
            off = self.s.m.bin(c, Bin::Add, at, off);
            index = None;
        }
        if used.is_some_and(|u| u.kind == ResourceType::Cbv) && !typed {
            // A constant buffer read per lane (a dynamically indexed array).
            // shortcut: the console's CBV descriptor is taken to have a 16-byte
            // stride, as the vector loads of whole rows suggest.
            let byte = match index {
                Some(i) => {
                    let sixteen = self.s.m.i32(16);
                    let rows = self.s.m.bin(c, Bin::Mul, i, sixteen);
                    self.s.m.bin(c, Bin::Add, rows, off)
                }
                None => off,
            };
            let Some(Operand::Vector { reg, .. }) = *data else {
                return Err("a buffer result");
            };
            // A table's constant view: its bytes where they lie
            // ([`Self::table_constants`]).
            // (No end: the offset is computed, so these stay raw loads.)
            let placed = match self.table_constants(src, None)? {
                Some((h, Some(at))) => Some((h, at)),
                Some((_, None)) => unreachable!("a constant buffer is read at fixed offsets only"),
                None => None,
            };
            if placed.is_some() {
                self.note_constants(src, None);
            }
            let h = match placed {
                Some((h, _)) => h,
                None => self.handle(site, src, false, (13, 0x1_0000))?,
            };
            for k in 0..count {
                let four = self.s.m.i32(4 * k);
                let a = self.s.m.bin(c, Bin::Add, byte, four);
                let x = match placed {
                    Some((_, at)) => self.constants_dword(h, at, a),
                    None => self.cbuffer_dword(h, a),
                };
                self.write(inst, Reg::V(reg + k as u8), x, guard);
            }
            return Ok(());
        }
        let uav = store || atomic.is_some() || used.is_some_and(|u| u.kind == ResourceType::Uav);
        let u = if uav { 0x1000 } else { 0 };
        let iu = self.s.m.undef(self.s.t.i32);
        // A raw buffer (stride 1) by index: the index is the byte.
        if !typed
            && let Some(element) = index
            && used.is_some_and(|u| u.stride == 1)
        {
            off = self.s.m.bin(c, Bin::Add, element, off);
            index = None;
        }
        // Every access through a raw handle (all but typed ones through a
        // format view) reads and writes at its byte plus the bytes the
        // host's raw view begins before the console's view
        // (`shader.rs` `SLOT_SHIFTS`). One kind of view, raw, then serves
        // every access to an untyped buffer. (An access still by index has
        // no stride the code or the host knows, and stops below.)
        if (!typed || format.is_some())
            && index.is_none()
            && let Some(shift) = self.view_shift(src)?
        {
            off = self.shifted(off, shift);
        }
        if let Some((bits, signed)) = narrow {
            // Below a dword: raw buffers are read and written in dwords on
            // 4 bytes, so the dword that holds the value is read and
            // shifted, or changed with two atomic operations that touch
            // only the value's own bits (other lanes may write the rest of
            // the dword at the same time). A 16-bit value at a dword's
            // last byte continues in the next dword.
            let byte = match index {
                None => off,
                Some(_) => return Err("a byte or 16-bit buffer access by index"),
            };
            let h = self.handle(site, src, false, (11 | u, 0))?;
            let k3 = self.s.m.i32(3);
            let within = self.s.m.bin(c, Bin::And, byte, k3);
            let aligned = self.s.m.bin(c, Bin::Sub, byte, within);
            let shift = self.s.m.bin(c, Bin::Shl, within, k3);
            let four = self.s.m.i32(4);
            let next = self.s.m.bin(c, Bin::Add, aligned, four);
            let ones = self.s.m.i32(if bits == 8 { 0xff } else { 0xffff });
            let zero = self.s.m.i32(0);
            let k8 = self.s.m.i32(8);
            let straddles = self.s.m.cmp(c, pred::EQ, within, k3);
            if !store {
                let mask = self.s.m.i8(1);
                let align = self.s.m.i32(4);
                let dword = |l: &mut Self, at: V| {
                    let r = l.s.op(
                        c,
                        "rawBufferLoad.f32",
                        Attr::ReadOnly,
                        l.s.t.res_ret,
                        139,
                        &[h, at, iu, mask, align],
                    );
                    let f = l.s.m.extract(c, r, 0);
                    l.as_int(f)
                };
                let low = dword(self, aligned);
                let mut x = self.s.m.bin(c, Bin::LShr, low, shift);
                if bits == 16 {
                    let high = dword(self, next);
                    let high = self.s.m.bin(c, Bin::Shl, high, k8);
                    let high = self.s.m.select(c, straddles, high, zero);
                    x = self.s.m.bin(c, Bin::Or, x, high);
                }
                x = self.s.m.bin(c, Bin::And, x, ones);
                if signed {
                    let up = self.s.m.i32(32 - bits);
                    x = self.s.m.bin(c, Bin::Shl, x, up);
                    x = self.s.m.bin(c, Bin::AShr, x, up);
                }
                let Some(Operand::Vector { reg, .. }) = *data else {
                    return Err("a buffer result");
                };
                self.write(inst, Reg::V(reg), x, guard);
                return Ok(());
            }
            let d = data.as_ref().ok_or("buffer store data")?;
            let v = self.vgprs(inst, d, 1)?[0];
            let v = self.s.m.bin(c, Bin::And, v, ones);
            let all = self.s.m.i32(u32::MAX);
            let clear = self.s.m.bin(c, Bin::Shl, ones, shift);
            let keep = self.s.m.bin(c, Bin::Xor, clear, all);
            let set = self.s.m.bin(c, Bin::Shl, v, shift);
            let keep_next = self.s.m.i32(0xffff_ff00);
            let set_next = self.s.m.bin(c, Bin::LShr, v, k8);
            let (and, or) = (self.s.m.i32(1), self.s.m.i32(2));
            let i32t = self.s.t.i32;
            let at = self.begin_guarded(guard);
            for (op, x) in [(and, keep), (or, set)] {
                let args = [h, op, aligned, iu, iu, x];
                self.s
                    .op(self.cur, "atomicBinOp.i32", Attr::NoUnwind, i32t, 78, &args);
            }
            if bits == 16 {
                let second = self.begin_guarded(Some(straddles));
                for (op, x) in [(and, keep_next), (or, set_next)] {
                    let args = [h, op, next, iu, iu, x];
                    self.s
                        .op(self.cur, "atomicBinOp.i32", Attr::NoUnwind, i32t, 78, &args);
                }
                self.end_guarded(second, &[]);
            }
            self.end_guarded(at, &[]);
            return Ok(());
        }
        if let Some(op) = atomic {
            let d = data.as_ref().ok_or("buffer atomic data")?;
            let vals = self.vgprs(inst, d, if op == u32::MAX { 2 } else { 1 })?;
            let (h, coords) = match index {
                Some(_) => return Err("a structured buffer of unknown stride"),
                None => (self.handle(site, src, false, (11 | u, 0))?, [off, iu, iu]),
            };
            let Operand::Vector { reg, .. } = *d else {
                return Err("buffer atomic data");
            };
            let returns = matches!(inst.fields, Fields::Buffer { cache, .. } if cache.glc);
            let old = match inst.read(Reg::V(reg)) {
                Some(v) if returns => self.i32_of(v)?,
                _ => self.s.m.i32(0),
            };
            let at = self.begin_guarded(guard);
            let i32t = self.s.t.i32;
            let r = if op == u32::MAX {
                // cmpswap: data is (new, compare).
                let mut args = vec![h];
                args.extend(coords);
                args.extend([vals[1], vals[0]]);
                self.s.op(
                    self.cur,
                    "atomicCompareExchange.i32",
                    Attr::NoUnwind,
                    i32t,
                    79,
                    &args,
                )
            } else {
                let mut args = vec![h, self.s.m.i32(op)];
                args.extend(coords);
                args.push(vals[0]);
                self.s
                    .op(self.cur, "atomicBinOp.i32", Attr::NoUnwind, i32t, 78, &args)
            };
            let r = self.end_guarded(at, &[(r, old)])[0];
            if returns {
                self.write(inst, Reg::V(reg), r, None);
            }
            return Ok(());
        }
        if store {
            let regs = if d16 { count.div_ceil(2) } else { count };
            let mut vals =
                self.vgprs(inst, data.as_ref().ok_or("buffer store data")?, regs as u8)?;
            if d16 {
                // Moving halves (`halves`), each 16 bits as they are.
                // Otherwise d16 data is taken as f16, widened for the 32-bit
                // float store; through a view of an integer format the
                // program picks from the heap, as the host's table of
                // strides marks it ([`Self::integer_view`]), it is a 16-bit
                // integer, zero- or sign-extended (VIctory 4243a96a, by
                // cool_fox 9a6c829d6: the face network keeps its tensors in
                // UINT views). The handle stays a float one, whose bits the
                // drivers pass.
                // shortcut: a view a table holds at a place not every access
                // through which moves halves, or that the program picks from
                // a table at run time, is still taken as one of floats.
                let integer = if typed && !halves { self.integer_view(src)? } else { None };
                let mut wide = Vec::new();
                for k in 0..count {
                    let mut x = vals[(k / 2) as usize];
                    if k % 2 == 1 {
                        let k16 = self.s.m.i32(16);
                        x = self.s.m.bin(c, Bin::LShr, x, k16);
                    }
                    if halves {
                        let low = self.s.m.i32(0xffff);
                        wide.push(self.s.m.bin(c, Bin::And, x, low));
                        continue;
                    }
                    let f32t = self.s.t.f32;
                    let f = self
                        .s
                        .op(c, "legacyF16ToF32", Attr::ReadNone, f32t, 131, &[x]);
                    let mut w = self.as_int(f);
                    if let Some((int, signed)) = integer {
                        let (k16, low) = (self.s.m.i32(16), self.s.m.i32(0xFFFF));
                        let zero_ext = self.s.m.bin(c, Bin::And, x, low);
                        let up = self.s.m.bin(c, Bin::Shl, x, k16);
                        let sign_ext = self.s.m.bin(c, Bin::AShr, up, k16);
                        let n = self.s.m.select(c, signed, sign_ext, zero_ext);
                        w = self.s.m.select(c, int, n, w);
                    }
                    wide.push(w);
                }
                vals = wide;
            }
            let mut args = Vec::new();
            let (op, name) = if typed {
                // shortcut: typed stores are taken to write all four channels
                // of a float format.
                if count != 4 || *offen || *offset != 0 {
                    return Err("a typed buffer store of some channels or at an offset");
                }
                if scalar_uint {
                    // DXIL requires a full typed-store mask even for a scalar UAV.
                    args.push(self.handle(site, src, false, (10 | u, 0x105))?);
                    args.extend([index.unwrap_or(self.s.m.i32(0)), iu]);
                    args.extend(vals);
                    (69, "bufferStore.i32")
                } else if let Some(place) = half {
                    // Four unsigned integers.
                    self.half_views.insert(place);
                    self.half_accesses += 1;
                    args.push(self.handle(site, src, false, (10 | u, 0x405))?);
                    args.extend([index.unwrap_or(self.s.m.i32(0)), iu]);
                    args.extend(vals);
                    (69, "bufferStore.i32")
                } else {
                    args.push(self.handle(site, src, false, (10 | u, 0x409))?);
                    args.extend([index.unwrap_or(self.s.m.i32(0)), iu]);
                    for x in vals {
                        args.push(self.as_float(x));
                    }
                    (69, "bufferStore.f32")
                }
            } else {
                match index {
                    Some(_) => return Err("a structured buffer of unknown stride"),
                    None => {
                        args.push(self.handle(site, src, false, (11 | u, 0))?);
                        args.extend([off, iu]);
                    }
                }
                args.extend(&vals);
                args.resize(3 + 4, iu);
                (140, "rawBufferStore.i32")
            };
            args.push(self.s.m.i8(if typed { 0xF } else { (1u8 << count) - 1 }));
            if !typed {
                args.push(self.s.m.i32(4));
            }
            let at = self.begin_guarded(guard);
            let void = self.s.t.void;
            self.s.op(self.cur, name, Attr::NoUnwind, void, op, &args);
            self.end_guarded(at, &[]);
            return Ok(());
        }
        if let Some(f) = *format {
            if index.is_some() {
                return Err("a typed-format load by index");
            }
            let h = self.handle(site, src, false, (11 | u, 0))?;
            let Some(Operand::Vector { reg, .. }) = *data else {
                return Err("a buffer result");
            };
            for (k, x) in self.format_load(h, off, f, count)?.into_iter().enumerate() {
                self.write(inst, Reg::V(reg + k as u8), x, guard);
            }
            return Ok(());
        }
        let r = if typed {
            if *offen || matches!(off, V::Inst(_)) || *offset != 0 {
                return Err("a typed buffer load at an offset");
            }
            if uav {
                self.s.flags |= flags::TYPED_UAV_LOADS;
            }
            let index = index.unwrap_or(self.s.m.i32(0));
            if scalar_uint || halves {
                if !scalar_uint && let Some(place) = half {
                    self.half_views.insert(place);
                    self.half_accesses += 1;
                }
                let kind = if scalar_uint { 0x105 } else { 0x405 };
                let h = self.handle(site, src, false, (10 | u, kind))?;
                let i32t = self.s.t.i32;
                let ret = self.s.m.named_struct("dx.types.ResRet.i32", vec![i32t; 5]);
                self.s.op(c, "bufferLoad.i32", Attr::ReadOnly, ret, 68, &[h, index, iu])
            } else {
                let h = self.handle(site, src, false, (10 | u, 0x409))?;
                self.s.op(
                    c,
                    "bufferLoad.f32",
                    Attr::ReadOnly,
                    self.s.t.res_ret,
                    68,
                    &[h, index, iu],
                )
            }
        } else {
            let mask = self.s.m.i8((1u8 << count) - 1);
            let align = self.s.m.i32(4);
            match index {
                Some(_) => return Err("a structured buffer of unknown stride"),
                None => {
                    let h = self.handle(site, src, false, (11 | u, 0))?;
                    self.s.op(
                        c,
                        "rawBufferLoad.f32",
                        Attr::ReadOnly,
                        self.s.t.res_ret,
                        139,
                        &[h, off, iu, mask, align],
                    )
                }
            }
        };
        let Some(Operand::Vector { reg, .. }) = *data else {
            return Err("a buffer result");
        };
        if d16 {
            // Two f16 channels per VGPR (an odd last high half 0); moving
            // halves (`halves`), the 16 bits of each as they are, and so
            // the low 16 bits of each through an integer view the program
            // picks from the heap (see the stores above).
            let integer = if typed && !halves { self.integer_view(src)? } else { None };
            let k16 = self.s.m.i32(16);
            for k in 0..count.div_ceil(2) {
                let mut x = None;
                for ch in (2 * k..(2 * k + 2).min(count)).rev() {
                    let f = self.s.m.extract(c, r, ch);
                    let h = if halves {
                        let low = self.s.m.i32(0xffff);
                        self.s.m.bin(c, Bin::And, f, low)
                    } else {
                        // (rounded to nearest even by the memory unit, as image d16 data)
                        let h = self.f16_bits(f, false, false);
                        match integer {
                            Some((int, _)) => {
                                let bits = self.as_int(f);
                                let low = self.s.m.i32(0xffff);
                                let low = self.s.m.bin(c, Bin::And, bits, low);
                                self.s.m.select(c, int, low, h)
                            }
                            None => h,
                        }
                    };
                    x = Some(match x {
                        Some(hi) => {
                            let hi = self.s.m.bin(c, Bin::Shl, hi, k16);
                            self.s.m.bin(c, Bin::Or, h, hi)
                        }
                        None => h,
                    });
                }
                self.write(inst, Reg::V(reg + k as u8), x.expect("a channel"), guard);
            }
            return Ok(());
        }
        for k in 0..count {
            let x = self.s.m.extract(c, r, k);
            let x = if scalar_uint || halves { x } else { self.as_int(x) };
            self.write(inst, Reg::V(reg + k as u8), x, guard);
        }
        Ok(())
    }

    fn export(&mut self, b: usize, i: usize) -> Result<(), Why> {
        let e = *self
            .exports
            .get(&(b, i))
            .ok_or("an export I/O raising did not see")?;
        if e.compressed {
            return Err("a compressed export");
        }
        if self.alloc_region.contains(&b) {
            // `LARP_MESH_COUNTS=exact`: the request's own path, ahead of the counts; its
            // primitive is culled with the rest after them (`mesh_counts_now`)
            if e.target == Target::Primitive
                && let Some((_, base)) = self.mesh_counts
            {
                let lds = self.s.lds();
                let (c, one, flag) = (self.cur, self.s.m.i32(1), self.s.m.i32(base + 1));
                let flag = self.s.m.element(c, lds, flag);
                self.s.m.store(c, flag, one);
            }
            return Ok(());
        }
        let guard = self.guard(b, i)?;
        let mesh = self.s.mesh.is_some();
        let c = self.cur;
        if let Some(g) = guard
            && !mesh
        {
            // Also a pixel's export before its last one under the EXEC of the last one: the
            // lanes outside that EXEC are discarded, which the last one does as well (killed
            // lanes that went on with their quad, [`crate::structure::live_quad_sources`],
            // get to them).
            let before_done = || {
                (i + 1..self.x.p.blocks[b].insts.len()).any(|k| {
                    self.exports.get(&(b, k)).is_some_and(|d| d.done)
                        && self.x.st.guards[b][k] == self.x.st.guards[b][i]
                })
            };
            if !(self.s.pixel && (e.done || before_done())) {
                return Err("a conditional export");
            }
            let t = self.s.m.bool(true);
            let kill = self.s.m.bin(c, Bin::Xor, g, t);
            self.s
                .op(c, "discard", Attr::NoUnwind, self.s.t.void, 82, &[kill]);
        }
        if mesh && e.target == Target::Primitive {
            return self.emit_indices(e, guard);
        }
        let param_row = |usage: Usage, row: u8| match usage {
            // The 2020 compiler leaves a mesh program's first entry zeroed
            // (usage "position"): its row is the one no other entry names.
            Usage::Other(0) if mesh => self.unnamed_row(),
            _ => Some(row),
        };
        // (output element, channel) per exported channel; per-primitive
        // outputs are elements of `prims`.
        let mut stores = Vec::new();
        let primitive = matches!(e.target, Target::PrimitiveParam { .. });
        let outputs = if primitive {
            &self.s.prims
        } else {
            &self.s.outputs
        };
        let by_kind = |kind: u8| outputs.iter().position(|o| o.kind == kind);
        // 16-bit vertex outputs: the halves each dword carries, as (output
        // element, channel, high half) per channel.
        let halves = match e.target {
            Target::Param { usage, row } => {
                param_row(usage, row).and_then(|r| self.half_outputs.get(&r).map(|&h| (r, h)))
            }
            _ => None,
        };
        // `LARP_PACKED_HALVES`: the console's dwords as they are, in the parameter's element.
        let packed = halves.and_then(|(row, (pack2, _))| pack2.then(|| self.packed.get(&row).copied()).flatten());
        let pruned_packed = halves.is_some_and(|(row, (pack2, _))| pack2 && self.pruned_packed.contains(&row));
        let halves = if packed.is_some() || pruned_packed { None } else { halves };
        if let Some(id) = packed {
            let cols = outputs[id].cols;
            for ch in 0..4u8 {
                if let Some(value) = e.values[usize::from(ch)] {
                    if ch >= cols {
                        return Err("a packed 16-bit parameter's dword past its element");
                    }
                    stores.push((id, ch, value, None));
                }
            }
        }
        if let Some((row, (pack2, _))) = halves {
            let packs: Vec<(u8, Option<u8>)> = self
                .half_outputs
                .iter()
                .filter(|(_, h)| h.0)
                .map(|(&r, h)| (r, h.1))
                .collect();
            for ch in 0..4u8 {
                let Some(value) = e.values[usize::from(ch)] else {
                    continue;
                };
                for high in [false, true] {
                    let h = 2 * ch + u8::from(high);
                    let src = if pack2 {
                        packed_half(&self.x.outputs, &packs, row, h)
                    } else {
                        (!high).then_some((row, ch))
                    };
                    let found = src.and_then(|(r, c)| {
                        outputs.iter().position(|o| {
                            o.row == Some(u32::from(r)) && c >= o.col && c < o.col + o.cols
                        })
                    });
                    if let Some(id) = found {
                        let col = src.expect("found").1 - outputs[id].col;
                        stores.push((id, col, value, Some(high)));
                    }
                }
            }
        }
        for ch in 0..4u8 {
            let Some(value) = e.values[usize::from(ch)] else {
                continue;
            };
            if halves.is_some() || packed.is_some() || pruned_packed {
                break;
            }
            let found = match e.target {
                Target::Color(n) => self
                    .color_outputs
                    .get(usize::from(n))
                    .copied()
                    .flatten()
                    .map(|id| (id, ch)),
                Target::Position(0) => by_kind(3).map(|id| (id, ch)),
                Target::Depth => match ch {
                    0 => by_kind(17)
                        .or(by_kind(18))
                        .or(by_kind(19))
                        .map(|id| (id, 0)),
                    1 => by_kind(20).map(|id| (id, 0)),
                    2 => by_kind(14).map(|id| (id, 0)),
                    _ => None,
                },
                Target::Param { usage, row } | Target::PrimitiveParam { usage, row } => {
                    let row = param_row(usage, row);
                    outputs
                        .iter()
                        .position(|o| {
                            row.is_some_and(|r| o.row == Some(u32::from(r)))
                                && ch >= o.col
                                && ch < o.col + o.cols
                        })
                        .map(|id| (id, ch - outputs[id].col))
                }
                Target::Null | Target::Unread => None,
                Target::Position(n @ 1..=2) => {
                    // shortcut: without the misc vector (point size, render
                    // target or viewport index) pos1 and pos2 carry the clip
                    // then cull distances, in semantic order.
                    if outputs.iter().any(|o| matches!(o.kind, 4 | 5)) {
                        return Err("render-target or viewport index exports");
                    }
                    let mut dists: Vec<usize> = (0..outputs.len())
                        .filter(|&i| matches!(outputs[i].kind, 6 | 7))
                        .collect();
                    dists.sort_by_key(|&i| (outputs[i].kind, outputs[i].index));
                    let flat: Vec<(usize, u8)> = dists
                        .iter()
                        .flat_map(|&i| (0..outputs[i].cols).map(move |c| (i, c)))
                        .collect();
                    // Channels past the distances the signature declares are
                    // ones the clipper does not enable (`PA_CL_VS_OUT_CNTL`).
                    let k = usize::from(n - 1) * 4 + usize::from(ch);
                    flat.get(k).copied()
                }
                Target::Position(_) => return Err("clip, cull or point-size exports"),
                Target::Primitive => return Err("a primitive export"),
            };
            if let Some((id, col)) = found {
                stores.push((id, col, value, None));
            }
        }
        if stores.is_empty() {
            return Ok(());
        }
        fn elements<'l>(l: &'l mut Lower, primitive: bool) -> &'l mut Vec<SigElement> {
            if primitive {
                &mut l.s.prims
            } else {
                &mut l.s.outputs
            }
        }
        if stores
            .iter()
            .any(|s| s.3.is_none() && elements(self, primitive)[s.0].half)
        {
            return Err("a 16-bit output the stage data does not mark");
        }
        // A mesh lane writes its own vertex or primitive, where it exports.
        let at = if mesh {
            let flat = self.mesh_thread();
            let limit = if let Some(m) = self.s.mesh {
                if primitive {
                    m.max_primitives
                } else {
                    m.max_vertices
                }
            } else {
                0
            };
            let threads = self.s.threads.map(|t| t[0]).unwrap_or(u32::MAX);
            let live = self.mesh_live.map(|(v, p)| if primitive { p } else { v });
            let mesh_guard = if let Some(lim) = live {
                let in_bounds = self.s.m.cmp(self.cur, pred::IULT, flat, lim);
                match guard {
                    Some(g) => Some(self.s.m.bin(self.cur, Bin::And, g, in_bounds)),
                    None => Some(in_bounds),
                }
            } else if limit > 0 && threads > limit {
                let lim = self.s.m.i32(limit);
                let in_bounds = self.s.m.cmp(self.cur, pred::IULT, flat, lim);
                match guard {
                    Some(g) => Some(self.s.m.bin(self.cur, Bin::And, g, in_bounds)),
                    None => Some(in_bounds),
                }
            } else {
                guard
            };
            self.begin_guarded(mesh_guard)
        } else {
            None
        };
        let (name, opcode) = match (mesh, primitive) {
            (false, _) => ("storeOutput", 5),
            (true, false) => ("storeVertexOutput", 171),
            (true, true) => ("storePrimitiveOutput", 172),
        };
        for (id, col, value, half) in stores {
            let mut x = self.i32_of(value)?;
            if let Some(high) = half {
                // An f16 half, declared a 32-bit float on the host.
                let c = self.cur;
                if high {
                    let k16 = self.s.m.i32(16);
                    x = self.s.m.bin(c, Bin::LShr, x, k16);
                }
                let f32t = self.s.t.f32;
                let f = self
                    .s
                    .op(c, "legacyF16ToF32", Attr::ReadNone, f32t, 131, &[x]);
                x = self.as_int(f);
            }
            let el = &mut elements(self, primitive)[id];
            el.usage |= 1 << col;
            let (suffix, x) = match el.comp {
                9 if half.is_some() => (".f32", self.as_float(x)),
                9 => {
                    let f = match self.floats.get(&value) {
                        Some(&f) => f,
                        None => self.as_float(x),
                    };
                    (".f32", f)
                }
                _ => (".i32", x),
            };
            let mut args = vec![
                self.s.m.i32(id as u32),
                self.s.m.i32(0),
                self.s.m.i8(col),
                x,
            ];
            if mesh {
                args.push(self.mesh_thread());
            }
            let void = self.s.t.void;
            self.s.op(
                self.cur,
                &format!("{name}{suffix}"),
                Attr::NoUnwind,
                void,
                opcode,
                &args,
            );
        }
        self.end_guarded(at, &[]);
        Ok(())
    }

    /// Mesh: `exp prim` as the lane's primitive. Bit 31 culls it (all
    /// indices 0: no area).
    fn emit_indices(&mut self, e: &Export, guard: Option<V>) -> Result<(), Why> {
        let v = e.values[0].ok_or("a primitive export without its indices")?;
        let x = self.i32_of(v)?;
        let flat = self.mesh_thread();
        let guard = if let Some((_, p)) = self.mesh_live {
            let in_bounds = self.s.m.cmp(self.cur, pred::IULT, flat, p);
            match guard {
                Some(g) => Some(self.s.m.bin(self.cur, Bin::And, g, in_bounds)),
                None => Some(in_bounds),
            }
        } else if let Some(mesh) = self.s.mesh {
            let threads = self.s.threads.map(|t| t[0]).unwrap_or(u32::MAX);
            if threads > mesh.max_primitives {
                let p = self.s.m.i32(mesh.max_primitives);
                let in_bounds = self.s.m.cmp(self.cur, pred::IULT, flat, p);
                match guard {
                    Some(g) => Some(self.s.m.bin(self.cur, Bin::And, g, in_bounds)),
                    None => Some(in_bounds),
                }
            } else {
                guard
            }
        } else {
            guard
        };
        let at = self.begin_guarded(guard);
        let c = self.cur;
        let z = self.s.m.i32(0);
        let mut culled = self.s.m.cmp(c, pred::SLT, x, z);
        // A primitive that names a vertex past the declared count, or one
        // no lane writes (lane n writes vertex n alone), is culled too: the
        // host would read a vertex nothing set, at any position.
        let written = self.s.mesh.map(|m| {
            m.max_vertices
                .min(self.s.threads.map_or(u32::MAX, |t| t[0]))
        });
        let mut indices = [z; 3];
        for (k, slot) in indices.iter_mut().enumerate() {
            let (shift, mask) = (self.s.m.i32(10 * k as u32), self.s.m.i32(super::corner_index_mask()));
            let i = self.s.m.bin(c, Bin::LShr, x, shift);
            let i = self.s.m.bin(c, Bin::And, i, mask);
            if let Some(n) = written {
                let n = self.s.m.i32(n);
                let past = self.s.m.cmp(c, pred::IUGE, i, n);
                culled = self.s.m.bin(c, Bin::Or, culled, past);
            }
            if let Some((v, _)) = self.mesh_live {
                let past = self.s.m.cmp(c, pred::IUGE, i, v);
                culled = self.s.m.bin(c, Bin::Or, culled, past);
            }
            *slot = i;
        }
        let mut args = vec![flat];
        for i in indices {
            args.push(self.s.m.select(c, culled, z, i));
        }
        let void = self.s.t.void;
        self.s
            .op(c, "emitIndices", Attr::NoUnwind, void, 169, &args);
        self.end_guarded(at, &[]);
        Ok(())
    }

    /// The per-vertex arbitrary row no mesh output entry names but one
    /// (the 2020 compiler's zeroed entry).
    fn unnamed_row(&self) -> Option<u8> {
        let StageIo::Ms(ms) = &self.x.native.io else {
            return None;
        };
        let named = |r: u32| {
            ms.outputs
                .iter()
                .any(|o| o.param & 0x80 == 0 && o.usage != Usage::Other(0) && u32::from(o.row) == r)
        };
        // (The title's signature: `LARP_PACKED_HALVES` takes rows out of the host's.)
        let free: std::collections::BTreeSet<u32> = self
            .x
            .outputs
            .iter()
            .filter(|o| o.kind == 0)
            .filter_map(|o| o.row)
            .filter(|&r| !named(r))
            .collect();
        match free.into_iter().collect::<Vec<_>>()[..] {
            [r] => u8::try_from(r).ok(),
            _ => None,
        }
    }

    fn exit(&mut self, b: usize) -> Result<(), Stop> {
        let offset = self.x.p.blocks[b]
            .insts
            .last()
            .map_or(self.x.p.blocks[b].offset, |i| i.machine.offset);
        let term = match self.x.st.exits[b] {
            LaneExit::Jump(t) if self.counters.contains_key(&t) && self.rpo[t] <= self.rpo[b] => {
                let ok = self.count_iteration(t, pred::IULT);
                let abort = self.abort_block();
                Term::CondBr(ok, self.block[t].expect("reachable"), abort)
            }
            LaneExit::Jump(t) => {
                self.enter_loop(b, t, self.cur);
                Term::Br(self.block[t].expect("reachable"))
            }
            LaneExit::Branch {
                when,
                taken,
                not_taken,
            } => {
                // A negated condition branches the other way round.
                let (cond, taken, not_taken) = match self.x.st.bools.node(when) {
                    _ if self.x.st.wide.contains(&b) => {
                        let c = self.wave_wide(b, when).map_err(|w| unsupported(offset, w))?;
                        (c, taken, not_taken)
                    }
                    Some((atom, Bool::TRUE, Bool::FALSE)) => {
                        let a = self
                            .atom(atom, self.cur)
                            .map_err(|w| unsupported(offset, w))?;
                        (a, not_taken, taken)
                    }
                    _ => {
                        let c = self
                            .boolean(when, self.cur)
                            .map_err(|w| unsupported(offset, w))?;
                        (c, taken, not_taken)
                    }
                };
                // Behind a branch a stripped form left out, a wave with no lane left takes
                // the way out of the loop (`ir::ways`), whatever the branch tests. Only in
                // the loops of the region: one around the branch itself goes on.
                // (The branch whose region holds the loop, the innermost such around `b`: a
                // branch nested in the loop's body may hold the loop's test but not its
                // header, and a wave gone at the outer one is gone there too.)
                let way = self.ways.get(b).copied().flatten();
                let site = way.and_then(|w| {
                    (0..self.left.len())
                        .filter(|&k| self.left[k].region[b] && self.left[k].region[w.header])
                        .filter(|&k| self.rpo[self.left[k].block] != usize::MAX)
                        .max_by_key(|&k| self.rpo[self.left[k].block])
                });
                let g = match site {
                    Some(k) => self.gone_site(k).map_err(|w| unsupported(offset, w))?,
                    None => None,
                };
                // (a wave gone at an early-out ended there)
                let g = g.filter(|g| !g.ended || site.is_some_and(|k| self.alone(k)));
                let cond = match (way, site, g) {
                    (Some(way), Some(k), Some(g)) => {
                        // Each lane that was out of EXEC at the branch goes that way on
                        // its own where no one can tell (`alone`): a loop kept going by a
                        // mask ("no lane has found its end yet") has no end for a lane in
                        // no mask. Else the wave goes when it is gone.
                        let alone = self.alone(k);
                        // A way against the lane's own mask bit takes it into code whose
                        // masks count it in from then on: only where nothing reads masks
                        // but guards, and nothing follows the region.
                        if way.against && !(alone && self.left[k].ends) {
                            return Err(unsupported(offset, "a loop a lane outside its masks cannot leave by them"));
                        }
                        let out = if alone { g.leaves } else { g.gone };
                        // A scalar test: its SCC is then what sends the lane that way, for
                        // whatever else reads it (the path conditions of the blocks behind
                        // the branch say so of every lane that comes that way).
                        if let Some((Atom::Uniform(scc), lo, hi)) = self.x.st.bools.node(when)
                            && matches!((lo, hi), (Bool::FALSE, Bool::TRUE) | (Bool::TRUE, Bool::FALSE))
                            && self.def_block.get(&scc) == Some(&b)
                            && !self.phi_at.contains_key(&scc)
                            && let Some(&Val::Bit(x)) = self.vals.get(&scc)
                        {
                            // (`when` is the atom, or its opposite; `taken` here is where
                            // the lane goes when the lowered condition holds)
                            let set = (hi == Bool::TRUE) == (way.to == match self.x.st.exits[b] {
                                LaneExit::Branch { taken, .. } => taken,
                                _ => way.to,
                            });
                            let forced = self.s.m.bool(set);
                            let v = self.s.m.select(self.cur, out, forced, x);
                            self.vals.insert(scc, Val::Bit(v));
                        }
                        if way.to == taken {
                            self.s.m.bin(self.cur, Bin::Or, cond, out)
                        } else {
                            let t = self.s.m.bool(true);
                            let stay = self.s.m.bin(self.cur, Bin::Xor, out, t);
                            self.s.m.bin(self.cur, Bin::And, cond, stay)
                        }
                    }
                    _ => cond,
                };
                // A back edge is taken only below the iteration limit.
                let back =
                    |l: &Self, to: usize| l.counters.contains_key(&to) && l.rpo[to] <= l.rpo[b];
                // (No `xor` of a compare: a loop exit testing one hung the
                // AMD driver.)
                let cond = if back(self, taken) {
                    let ok = self.count_iteration(taken, pred::IULT);
                    self.s.m.bin(self.cur, Bin::And, cond, ok)
                } else if back(self, not_taken) {
                    let stop = self.count_iteration(not_taken, pred::IUGE);
                    self.s.m.bin(self.cur, Bin::Or, cond, stop)
                } else {
                    cond
                };
                // Critical edges get a block of their own, so loops have
                // dedicated exits and preheaders as DXC emits them.
                let (t, f) = (self.edge(b, taken), self.edge(b, not_taken));
                for (to, via) in [(taken, t), (not_taken, f)] {
                    if !back(self, to) {
                        // From an edge block, or from here.
                        let from = if Some(via) == self.block[to] {
                            self.cur
                        } else {
                            via
                        };
                        self.enter_loop(b, to, from);
                    }
                }
                Term::CondBr(cond, t, f)
            }
            LaneExit::End => {
                if self.s.pixel && !self.exported[b] && !self.has_done_export(b) {
                    // A lane leaving without its final export was killed.
                    let t = self.s.m.bool(true);
                    self.s
                        .op(self.cur, "discard", Attr::NoUnwind, self.s.t.void, 82, &[t]);
                }
                Term::Ret
            }
            LaneExit::Indirect => return Err(unsupported(offset, "an indirect jump")),
        };
        let _ = Exit::End;
        if super::loop_report() {
            // (a back edge with the loop report ends in a later block: `count_iteration`)
            self.tail[b] = Some(self.cur);
        }
        self.s.m.terminate(self.cur, term);
        Ok(())
    }

    /// A forward edge into loop header `to` (from DXIL block `via`) starts
    /// its count at 0.
    fn enter_loop(&mut self, _from: usize, to: usize, via: usize) {
        if let Some((_, incoming)) = self.counters.get_mut(&to) {
            let z = self.s.m.i32(0);
            incoming.push((z, via));
        }
    }

    /// A back edge to header `to` (a back edge keeps its block, no
    /// critical-edge block): the count goes up; the result compares it with
    /// [`LOOP_LIMIT`] by `p` (below: go on; at or above: stop).
    fn count_iteration(&mut self, to: usize, p: u8) -> V {
        let c = self.cur;
        let (phi, _) = self.counters[&to];
        let one = self.s.m.i32(1);
        let next = self.s.m.bin(c, Bin::Add, phi, one);
        // Per stage unless the switch names one: a loop that never meets its
        // exit (a count read from a buffer the host has not got yet, say)
        // runs to the limit in every lane. A million iterations a pixel
        // hung the GPU for seconds a draw until Windows reset it
        // (PS_Textured_Eight).
        // shortcut: a pixel loop past 128 iterations, a vertex or mesh loop
        // past 256 or a compute loop past 4,096 is cut short. (They were
        // 1,024, 4,096 and 65,536: the opening cutscene then lost the card
        // 14-25 frames in, in a minimap or shadow mesh draw; with every
        // loop cut at 64 it ran 90 frames. Raise them again once shaders
        // stop reading data that is not there yet.)
        let limit = match super::loop_limit() {
            LOOP_LIMIT if self.s.pixel => 1 << 7,
            LOOP_LIMIT if self.s.mesh.is_some() || self.s.threads.is_none() => 1 << 8,
            LOOP_LIMIT => 1 << 12,
            named => named,
        };
        let limit = self.s.m.i32(limit);
        let over = self.s.m.cmp(c, p, next, limit);
        if super::loop_report() {
            // The loop report: the lanes the limit stops here say which
            // program and loop, in a block only they run. The back edge
            // then leaves from the block after it (`self.cur`).
            let stop = if p == pred::IUGE { over } else { self.s.m.cmp(c, pred::IUGE, next, limit) };
            let at = self.begin_guarded(Some(stop));
            let offset = self.x.p.blocks[to].offset as u32;
            self.s.report_loop(self.cur, super::by_hash::current_hash(), offset);
            self.end_guarded(at, &[]);
        }
        self.counters
            .get_mut(&to)
            .expect("header")
            .1
            .push((next, self.cur));
        over
    }

    /// The block a lane stopped by [`LOOP_LIMIT`] leaves through.
    fn abort_block(&mut self) -> usize {
        if let Some(a) = self.abort {
            return a;
        }
        let a = self.s.m.new_block();
        if self.s.pixel {
            let t = self.s.m.bool(true);
            self.s
                .op(a, "discard", Attr::NoUnwind, self.s.t.void, 82, &[t]);
        }
        self.s.m.terminate(a, Term::Ret);
        self.abort = Some(a);
        a
    }

    /// The DXIL block a branch from IR block `from` to `to` goes to.
    fn edge(&mut self, from: usize, to: usize) -> usize {
        let target = self.block[to].expect("reachable");
        let preds = self.x.p.blocks[to]
            .preds
            .iter()
            .filter(|&&q| self.block[q].is_some())
            .count();
        // Back edges stay as they are: the exiting block is the latch.
        if preds < 2 || self.rpo[to] <= self.rpo[from] {
            return target;
        }
        let e = self.s.m.new_block();
        self.s.m.terminate(e, Term::Br(target));
        self.edges.insert((from, to), e);
        e
    }

    /// The incoming edges (phi, predecessor index) over which a join's value can reach a
    /// read. A join that only another read join consumes is read too (else a value with no
    /// DXIL form reaching a read through two joins would become zero), but only over edges
    /// a lane can take on its way there: each step back adds the branch a lane took on that
    /// edge, and a contradiction (a lane that skipped an arm is not one that ran it) leaves
    /// the edge dead. A back edge forgets the branches (the loop redefines their
    /// conditions); so does a loop's exit, taken at the iteration limit too. A branch the
    /// whole wave takes together (`wide`), and the way out a wave with no lane left takes
    /// behind a branch a stripped form left out ([`Self::exit`]), say nothing of the lane's
    /// own condition. Fewer conditions are weaker, so keeping only the last few stays sound.
    /// (Between a join and the edge into the join that reads it, a lane crosses no back edge
    /// of a loop holding the first join, whose value dominates that edge, so a condition
    /// names the same values on both edges; the control flow is reducible.) An edge the
    /// program's own rules name for the join's register (`by_hash::Unread`) is dead.
    fn live_edges(&self) -> HashSet<(Value, usize)> {
        const MAX_KNOWN: usize = 4;
        let (p, st) = (self.x.p, self.x.st);
        let mut work: Vec<(Value, Vec<(Bool, bool)>)> =
            self.read_phis.iter().map(|&v| (v, Vec::new())).collect();
        let mut live = HashSet::new();
        let mut seen = HashMap::<Value, Vec<Vec<(Bool, bool)>>>::new();
        while let Some((v, known)) = work.pop() {
            let Some(&(b, i)) = self.phi_at.get(&v) else {
                continue;
            };
            let done = seen.entry(v).or_default();
            // Known of fewer lanes than before: nothing new is live.
            if done.iter().any(|d| d.iter().all(|c| known.contains(c))) {
                continue;
            }
            done.push(known.clone());
            for (n, &q) in p.blocks[b].preds.iter().enumerate() {
                if self.tail[q].is_none() {
                    continue;
                }
                let (join, from) = (p.blocks[b].offset, p.blocks[q].offset);
                let reg = p.blocks[b].phis[i].reg;
                if self
                    .rules
                    .unread
                    .iter()
                    .any(|u| u.join == join && u.from == from && u.regs.contains(&reg))
                {
                    continue;
                }
                let mut k = Vec::new();
                let way = self.ways.get(q).copied().flatten().is_some_and(|w| w.to == b);
                // Forward edges out of a block that is no loop's latch.
                if let LaneExit::Branch {
                    when,
                    taken,
                    not_taken,
                } = st.exits[q]
                    && taken != not_taken
                    && self.rpo[taken] > self.rpo[q]
                    && self.rpo[not_taken] > self.rpo[q]
                    && !st.wide.contains(&q)
                    && !way
                {
                    k.clone_from(&known);
                    k.push((when, taken == b));
                    k.drain(..k.len().saturating_sub(MAX_KNOWN));
                    if !st.bools.meet(&k) {
                        continue;
                    }
                } else if self.rpo[q] < self.rpo[b] {
                    k.clone_from(&known);
                }
                live.insert((v, n));
                let arg = p.blocks[b].phis[i].args[n];
                if self.phi_at.contains_key(&arg) {
                    work.push((arg, k));
                }
            }
        }
        live
    }

    fn fill_phis(&mut self) -> Result<(), Stop> {
        // What an edge brings to a join of one kind may ask for a join of another (a mask
        // joined with numbers comes as its ballot, which asks for the mask's own join), so
        // rounds until none is left without its edges.
        let mut zeroed = Vec::new();
        let mut marked = None;
        loop {
            self.fill_round(&mut zeroed, &mut marked)?;
            if self.pending_masks.is_empty()
                && self.made_phis.is_empty()
                && self.data_phis.is_empty()
                && self.free_phis.is_empty()
            {
                break;
            }
        }
        // A join first read while the joins were filled (a mask's ballot, an SCC test): an
        // edge taken for dead may be live.
        if marked.is_some_and(|n| n != self.read_phis.len()) {
            let live = self.live_edges();
            if let Some(&(v, _, why)) = zeroed.iter().find(|z| live.contains(&(z.0, z.1))) {
                return Err(Stop::Retry(v, why));
            }
        }
        for (phi, incoming) in std::mem::take(&mut self.counters).into_values() {
            self.s.m.set_phi(phi, incoming);
        }
        Ok(())
    }

    /// One round of [`Self::fill_phis`]: the joins made so far get their edges. `zeroed`
    /// gathers the edges taken for dead (join, edge, what the value lacked), `marked` the
    /// number of read joins when the first round judged them.
    fn fill_round(
        &mut self,
        zeroed: &mut Vec<(Value, usize, Why)>,
        marked: &mut Option<usize>,
    ) -> Result<(), Stop> {
        let p = self.x.p;
        // Lane-mask joins first (what an edge brings may ask for more joins,
        // of masks and of numbers): each edge's mask as the structure
        // tracked it, a constant or a scalar-built one included.
        let st = self.x.st;
        while let Some((v, b, i)) = self.pending_masks.pop() {
            let phi = &p.blocks[b].phis[i];
            let offset = p.blocks[b].offset;
            let args = st
                .phi_masks
                .get(&phi.value)
                .ok_or_else(|| unsupported(offset, "a lane-mask join of an untracked mask"))?;
            let mut incoming = Vec::new();
            for (n, &q) in p.blocks[b].preds.iter().enumerate() {
                let Some(qb) = self.tail[q] else { continue };
                let qb = self.edges.get(&(q, b)).copied().unwrap_or(qb);
                let mut x = self.boolean(args[n], qb).map_err(|w| unsupported(offset, w))?;
                // EXEC as a region hands it on behind a branch a stripped form left out:
                // without the lanes that were out of EXEC at the branch (it holds none of
                // them on the console, `settle_left`; here such a lane may have come by a
                // way the mask's path conditions do not describe).
                if matches!(phi.reg, Reg::S(c) if c == EXEC || c == EXEC + 1)
                    && let Some(k) = self.inner[q]
                    && !self.left[k].region[b]
                    && let Some(g) = self.gone(q).map_err(|w| unsupported(offset, w))?
                {
                    x = self.s.m.bin(qb, Bin::And, x, g.stays);
                }
                incoming.push((x, qb));
            }
            self.s.m.set_phi(v, incoming);
        }
        for (m, b, i) in std::mem::take(&mut self.made_phis) {
            let phi = &p.blocks[b].phis[i];
            let mut incoming = Vec::new();
            for (n, &q) in p.blocks[b].preds.iter().enumerate() {
                let Some(qb) = self.tail[q] else { continue };
                let qb = self.edges.get(&(q, b)).copied().unwrap_or(qb);
                let x = self.made.get(&phi.args[n]).copied().ok_or_else(|| {
                    unsupported(p.blocks[b].offset, "a join of values made of scalars without a number")
                })?;
                incoming.push((x, qb));
            }
            self.s.m.set_phi(m, incoming);
        }
        // The edges over which a join is read ([`Self::live_edges`]); what the others bring
        // is never read.
        let live = self.live_edges();
        marked.get_or_insert(self.read_phis.len());
        for (v, b, i) in std::mem::take(&mut self.data_phis) {
            let phi = &p.blocks[b].phis[i];
            let bit = phi.reg == Reg::Scc;
            // A join of numbers with dead registers (`dead`): the paths that bring those
            // never read the result, so they bring zero. Not for a join that is itself a
            // lane mask (a ballot gives that one as data).
            let st = self.x.st;
            let numbers = !bit
                && !st.masks.contains_key(&phi.value)
                && !st.highs.contains_key(&phi.value)
                && phi
                    .args
                    .iter()
                    .any(|a| matches!(self.vals.get(a), Some(Val::I32(_))));
            let mut incoming = Vec::new();
            for (n, &q) in p.blocks[b].preds.iter().enumerate() {
                let Some(qb) = self.tail[q] else { continue };
                let qb = self.edges.get(&(q, b)).copied().unwrap_or(qb);
                let arg = phi.args[n];
                let read = live.contains(&(phi.value, n));
                if read && !self.vals.contains_key(&arg) {
                    let _ = self.lazy_barycentric(arg);
                    // A root parameter nothing read before the join (user
                    // data is loaded on first use, in the entry block).
                    if !self.vals.contains_key(&arg)
                        && let Some(&(param, dword)) = self.params.get(&arg)
                    {
                        let val = self.user(param, dword);
                        self.vals.insert(arg, val);
                    }
                }
                let x = match (self.vals.get(&arg).copied(), bit) {
                    (Some(Val::I32(x)), false) | (Some(Val::Bit(x)), true) => x,
                    (Some(Val::Missing(_)) | None, false)
                        if numbers && self.dead(arg, &mut Vec::new()) =>
                    {
                        self.s.m.i32(0)
                    }
                    // A lane mask joined with numbers (a traversal that keeps its lanes' masks on
                    // a stack with its node numbers): the mask comes as the number it is, the
                    // ballot of its lanes where it is written.
                    (Some(Val::Missing(_)) | None, false)
                        if read
                            && self.mask_data == MaskData::Console
                            && (st.masks.contains_key(&arg) || st.highs.contains_key(&arg)) =>
                    {
                        match self.mask_dword(arg) {
                            Ok(x) => x,
                            Err(why) => return Err(Stop::Retry(phi.value, why)),
                        }
                    }
                    // SCC of a mask operation ("some lane is left") joined with a scalar test:
                    // the compiler branches around code that sets SCC and tests SCC after it,
                    // the skip bringing "no lane" along. As data it is "some lane of the wave
                    // has the bit" - right only if the wave took that skip together, as the
                    // console does: a lane that skipped alone would bring "some lane" where the
                    // console has the skipped code's SCC. So the branch must be one the wave
                    // takes together; else its region is named for `emit`'s retry to widen it.
                    (Some(Val::Missing(_)) | None, true)
                        if read
                            && self.mask_data == MaskData::Console
                            && st.scc_some.contains_key(&arg) =>
                    {
                        let per_lane = !st.wide.contains(&q)
                            && matches!(st.exits[q], LaneExit::Branch { when, .. }
                                if !st.bools.support(when).iter().all(|a| matches!(a, Atom::Uniform(_))));
                        if per_lane {
                            for &other in p.blocks[b].preds.iter().filter(|&&o| o != q) {
                                need(other);
                            }
                            return Err(Stop::Retry(phi.value, LANE_MASK));
                        }
                        match self.scc_some(arg) {
                            Ok(x) => x,
                            Err(why) => return Err(Stop::Retry(phi.value, why)),
                        }
                    }
                    (Some(Val::Bit(_)), false) if read => {
                        return Err(Stop::Retry(phi.value, "an SCC joined with SGPR values"));
                    }
                    (Some(Val::Missing(why)), _) if read => {
                        return Err(Stop::Retry(phi.value, why));
                    }
                    _ if read => {
                        return Err(Stop::Retry(phi.value, "a join of mismatched values"));
                    }
                    (val, _) => {
                        zeroed.push((
                            phi.value,
                            n,
                            match (val, bit) {
                                (Some(Val::Missing(why)), _) => why,
                                (Some(Val::Bit(_)), false) => "an SCC joined with SGPR values",
                                _ => "a join of mismatched values",
                            },
                        ));
                        if bit {
                            self.s.m.bool(false)
                        } else {
                            self.s.m.i32(0)
                        }
                    }
                };
                incoming.push((x, qb));
            }
            self.s.m.set_phi(v, incoming);
        }
        for (v, b, i) in std::mem::take(&mut self.free_phis) {
            let phi = &p.blocks[b].phis[i];
            let mut incoming = Vec::new();
            for (n, &q) in p.blocks[b].preds.iter().enumerate() {
                let Some(qb) = self.tail[q] else { continue };
                let qb = self.edges.get(&(q, b)).copied().unwrap_or(qb);
                let Some(&x) = self.free.get(&phi.args[n]) else {
                    return Err(unsupported(p.blocks[b].offset, "a join of values made of scalars that did not lower"));
                };
                incoming.push((x, qb));
            }
            self.s.m.set_phi(v, incoming);
        }
        Ok(())
    }
}

/// The DXIL interpolation mode of a kind of barycentrics (none for the
/// pull model).
fn interp_mode(kind: Barycentric) -> Option<u8> {
    Some(match kind {
        Barycentric::PerspectiveCenter => 2,
        Barycentric::PerspectiveCentroid => 3,
        Barycentric::PerspectiveSample => 6,
        Barycentric::LinearCenter => 4,
        Barycentric::LinearCentroid => 5,
        Barycentric::LinearSample => 7,
        Barycentric::PerspectivePullModel => return None,
    })
}

fn operand_has_reg(op: Operand, r: Reg) -> bool {
    match (op, r) {
        (Operand::Vector { reg, dwords }, Reg::V(v)) => {
            v >= reg && v < reg.saturating_add(dwords)
        }
        (Operand::Scalar { code, dwords }, Reg::S(s)) => {
            s >= code && s < code.saturating_add(dwords)
        }
        _ => false,
    }
}

/// Whether `u` copies, selects, or applies type-neutral bitwise/lane-shuffle
/// ops to `regs` without implying either float or integer interpretation on its
/// own.
fn is_type_neutral_passthrough(u: &Inst, regs: &[Reg]) -> bool {
    let name = u.name();
    match &u.fields {
        Fields::Valu(v) => {
            if v.abs != 0 || v.neg != 0 || v.neg_hi != 0 || v.clamp || v.omod != 0 {
                return false;
            }
            if matches!(
                name,
                "v_readlane_b32" | "v_permlane16_b32" | "v_permlanex16_b32"
            ) {
                return v.src.first().is_some_and(|&s0| {
                    regs.iter().all(|&r| operand_has_reg(s0, r))
                }) && !v.src.iter().skip(1).any(|&s| {
                    regs.iter().any(|&r| operand_has_reg(s, r))
                });
            }
            matches!(
                name,
                "v_mov_b32"
                    | "v_cndmask_b32"
                    | "v_readfirstlane_b32"
                    | "v_and_b32"
                    | "v_or_b32"
                    | "v_xor_b32"
                    | "v_not_b32"
                    | "v_or3_b32"
                    | "v_xor3_b32"
                    | "v_and_or_b32"
                    | "v_bfi_b32"
            )
        }
        Fields::Sop { .. } => matches!(
            name,
            "s_mov_b32"
                | "s_cmov_b32"
                | "s_cselect_b32"
                | "s_and_b32"
                | "s_andn2_b32"
                | "s_or_b32"
                | "s_orn2_b32"
                | "s_xor_b32"
                | "s_xnor_b32"
                | "s_nand_b32"
                | "s_nor_b32"
                | "s_not_b32"
        ),
        Fields::Ds { addr, data, .. } => {
            matches!(name, "ds_swizzle_b32" | "ds_bpermute_b32")
                && regs.iter().all(|&r| {
                    data.iter().any(|&d| operand_has_reg(d, r))
                        && !addr.is_some_and(|a| operand_has_reg(a, r))
                })
        }
        _ => false,
    }
}

/// The largest exponent field [`Lower::rcp_rounded`] corrects: above it the reciprocal is
/// near or below the smallest normal, where a host that flushes denormals may return zero.
const RCP_EXP_MAX: u32 = 251;

/// Roundings to a whole number: a reciprocal they read soon after is corrected
/// ([`Lower::rcp_quantized`]).
const RCP_QUANTIZERS: &[&str] = &[
    "v_ceil_f32",
    "v_floor_f32",
    "v_trunc_f32",
    "v_rndne_f32",
    "v_fract_f32",
    "v_cvt_u32_f32",
    "v_cvt_i32_f32",
    "v_cvt_flr_i32_f32",
    "v_cvt_rpi_i32_f32",
];

/// The most [`RCP_CARRIERS`] a reciprocal may pass through to a rounding and be corrected.
const RCP_QUANT_DEPTH: u32 = 1;

/// Float operations a reciprocal's error carries through on its way to a rounding.
const RCP_CARRIERS: &[&str] = &[
    "v_mul_f32",
    "v_mul_legacy_f32",
    "v_mac_f32",
    "v_mac_legacy_f32",
    "v_fmac_f32",
    "v_fmac_legacy_f32",
    "v_mad_f32",
    "v_madak_f32",
    "v_madmk_f32",
    "v_mad_legacy_f32",
    "v_fma_f32",
    "v_fmaak_f32",
    "v_fmamk_f32",
    "v_fma_legacy_f32",
    "v_add_f32",
    "v_sub_f32",
    "v_subrev_f32",
    "v_min_f32",
    "v_max_f32",
];

/// [`Lower::rcp_rounded`] on bits: `r` (near `1 / a`) moved to the rounded reciprocal.
#[cfg(test)]
fn rcp_rounded_bits(a: u32, r: u32) -> u32 {
    let e = a >> 23 & 0xFF;
    if !(1..=RCP_EXP_MAX).contains(&e) {
        return r;
    }
    let ma = a & 0x7F_FFFF | 0x80_0000;
    let d = ma.wrapping_mul(r & 0x7F_FFFF | 0x80_0000) as i32;
    let inv = f32::from_bits(r & 0x7FFF_FFFF)
        * f32::from_bits(a & 0x7F80_0000)
        * f32::from_bits(0x3400_0000);
    let off = (d as f32 * inv).round_ties_even() as i32;
    let rb = r.wrapping_sub(off as u32);
    let d2 = (ma.wrapping_mul(rb & 0x7F_FFFF | 0x80_0000) << 1) as i32;
    let t = ma as i32;
    rb.wrapping_sub(u32::from(d2 > t)).wrapping_add(u32::from(d2 < -t))
}

/// Symbol and named-struct strings of a DXIL bitcode stream ([`dxil_records`]).
#[cfg(test)]
fn dxil_names(dxil: &[u8]) -> Vec<String> {
    let mut names = Vec::new();
    dxil_records(dxil, |blk, code, ops| {
        if blk == Some(14) && code == 1 && ops.len() > 1 {
            // VALUE_SYMTAB_BLOCK: [val_id, chars...]
            names.push(ops[1..].iter().map(|&c| c as u8 as char).collect());
        } else if blk == Some(17) && code == 19 && !ops.is_empty() {
            // TYPE_BLOCK STRUCT_NAME: [chars...]
            names.push(ops.iter().map(|&c| c as u8 as char).collect());
        }
    });
    names
}

#[cfg(test)]
/// Calls `record` with the enclosing block's id, the code and the operands of
/// every record of a DXIL bitcode stream produced by `emit::bitcode::Module`
/// (unabbreviated LLVM 3.7 records).
fn dxil_records(dxil: &[u8], mut record: impl FnMut(Option<u64>, u64, &[u64])) {
    // Bitcode begins at the `BC\xc0\xde` magic inside the DXIL part.
    let start = dxil
        .windows(4)
        .position(|w| w == b"BC\xc0\xde")
        .expect("BC magic in DXIL");
    let bc = &dxil[start + 4..];
    struct Bits<'a> {
        data: &'a [u8],
        pos: usize,
    }
    impl Bits<'_> {
        fn read(&mut self, n: usize) -> u64 {
            let mut v = 0u64;
            for i in 0..n {
                let byte = self.data[self.pos / 8];
                let bit = (byte >> (self.pos % 8)) & 1;
                v |= u64::from(bit) << i;
                self.pos += 1;
            }
            v
        }
        fn vbr(&mut self, width: usize) -> u64 {
            let mask = (1u64 << (width - 1)) - 1;
            let mut v = 0u64;
            let mut shift = 0;
            loop {
                let chunk = self.read(width);
                v |= (chunk & mask) << shift;
                if chunk >> (width - 1) == 0 {
                    return v;
                }
                shift += width - 1;
            }
        }
        fn align32(&mut self) {
            let rem = self.pos % 32;
            if rem != 0 {
                self.pos += 32 - rem;
            }
        }
    }
    let mut b = Bits { data: bc, pos: 0 };
    let mut stack: Vec<(u64, usize)> = Vec::new();
    while b.pos + 2 <= bc.len() * 8 {
        let width = stack.last().map_or(2, |s| s.1);
        let abbrev = b.read(width);
        match abbrev {
            0 => {
                b.align32();
                if stack.pop().is_none() {
                    break;
                }
            }
            1 => {
                let id = b.vbr(8);
                let new_width = b.vbr(4) as usize;
                b.align32();
                let _len_words = b.read(32);
                stack.push((id, new_width));
            }
            3 => {
                let code = b.vbr(6);
                let n = b.vbr(6) as usize;
                let mut ops = Vec::with_capacity(n);
                for _ in 0..n {
                    ops.push(b.vbr(6));
                }
                record(stack.last().map(|s| s.0), code, &ops);
            }
            _ => break,
        }
    }
}

/// Synthetic console compute programs for the lowering's tests: root constants in s0-s3
/// (moved to v1-v4), a UAV table at s4 and an SRV table at s6.
#[cfg(test)]
mod test_cs {
    use crate::native::{
        ComputeIo, HwStage, NativeProgram, ResourceType, RootParam, RootType, StageIo, UsedResource,
    };
    use crate::{io, ir, resource, structure};

    const S_ENDPGM: u32 = 0xBF81_0000;

    pub(super) const fn s_mov_b32(sdst: u8, src0: u8) -> u32 {
        0xBE80_0000 | (sdst as u32) << 16 | 0x03 << 8 | src0 as u32
    }

    const fn s_load_dwordx4(dst: u8, base: u8) -> [u32; 2] {
        [0x3D << 26 | 0x02 << 18 | (dst as u32) << 6 | (base as u32 >> 1), 125 << 25]
    }

    const fn s_load_dwordx8(dst: u8, base: u8) -> [u32; 2] {
        [0x3D << 26 | 0x03 << 18 | (dst as u32) << 6 | (base as u32 >> 1), 125 << 25]
    }

    pub(super) const fn vop1(op: u16, vdst: u8, src0: u16) -> u32 {
        0x7E00_0000 | (vdst as u32) << 17 | (op as u32) << 9 | (src0 as u32 & 0x1FF)
    }

    pub(super) const fn vop2(op: u8, vdst: u8, vsrc1: u8, src0: u16) -> u32 {
        (op as u32) << 25 | (vdst as u32) << 17 | (vsrc1 as u32) << 9 | (src0 as u32 & 0x1FF)
    }

    const fn image_load_2d(vdata: u8, vaddr: u8, srsrc: u8, dmask: u8) -> [u32; 2] {
        [
            0x3C << 26 | (dmask as u32 & 0xF) << 8 | 1 << 3,
            ((srsrc as u32 >> 2) & 0x1F) << 16 | (vdata as u32) << 8 | vaddr as u32,
        ]
    }

    const fn buffer_store_dword(vdata: u8, srsrc: u8, byte_off: u16) -> [u32; 2] {
        [
            0x38 << 26 | 0x1C << 18 | (byte_off as u32 & 0xFFF),
            0x80 << 24 | ((srsrc as u32 >> 2) & 0x1F) << 16 | (vdata as u32) << 8,
        ]
    }

    /// A compute program running `body` on v1-v4 (root constants) and an image load into v5,
    /// then storing v0; its DXIL.
    pub(super) fn emit_cs(body: &[u32]) -> Vec<u8> {
        lower_cs(body).expect("lower")
    }

    /// [`emit_cs`], or why the lowering refused the program.
    pub(super) fn lower_cs(body: &[u32]) -> Result<Vec<u8>, crate::ShaderError> {
        // s0..s3: root constants -> v1..v4; s4: UAV table -> s[8:11]; s6: SRV table -> s[16:23]
        let mut words = vec![s_mov_b32(5, 0x80), s_mov_b32(7, 0x80)];
        words.extend_from_slice(&s_load_dwordx4(8, 4));
        words.extend_from_slice(&s_load_dwordx8(16, 6));
        for i in 0..4u8 {
            words.push(vop1(0x001, i + 1, u16::from(i)));
        }
        words.extend_from_slice(&image_load_2d(5, 1, 16, 1));
        words.extend_from_slice(body);
        words.extend_from_slice(&buffer_store_dword(0, 8, 0));
        words.push(S_ENDPGM);
        let table = |user_data, slot| RootParam {
            root: RootType::Table,
            table_offset_dwords: 0,
            sgprs: 1,
            base_register: 0,
            user_data,
            slot,
        };
        let used = |kind, dwords, user_data, slot| UsedResource {
            kind,
            root: RootType::Table,
            table_offset_dwords: 0,
            lower_bound: 0,
            stride: 0,
            dwords,
            user_data,
            slot,
        };
        let native = NativeProgram {
            stage: HwStage::Cs,
            wave64: false,
            vgprs: 8,
            layout: vec![
                RootParam {
                    root: RootType::Constants,
                    table_offset_dwords: 0,
                    sgprs: 4,
                    base_register: 0,
                    user_data: 0,
                    slot: 0,
                },
                table(4, 1),
                table(6, 2),
            ],
            used: vec![used(ResourceType::Uav, 4, 4, 1), used(ResourceType::Srv, 8, 6, 2)],
            io: StageIo::Cs(ComputeIo {
                rsrc2: 7 << 1,
                threads: [1, 1, 1],
            }),
            code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
        };
        let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
        let st = structure::structure(&p).expect("structure");
        let res = resource::track(&p, &native.layout, native.stage, Some(&st)).expect("resource::track");
        let stage_io = io::raise(&p, &native).expect("io::raise");
        let lowered = super::lower(&super::Parts {
            native: &native,
            p: &p,
            st: &st,
            io: &stage_io,
            res: &res,
            inputs: Vec::new(),
            outputs: Vec::new(),
            prims: Vec::new(),
            mesh_stride: 0,
        })?;
        Ok(lowered.dxil)
    }
}

#[cfg(test)]
mod rcp_tests {
    use super::test_cs::{emit_cs, vop1, vop2};
    use super::{dxil_records, rcp_rounded_bits};

    /// The rounded reciprocal, through f64: rounding twice is exact here (53 bits are more
    /// than twice 24 and two).
    fn rounded(a: f32) -> u32 {
        ((1.0 / f64::from(a)) as f32).to_bits()
    }

    #[test]
    fn a_quotient_a_few_ulps_off_is_moved_to_the_rounded_reciprocal() {
        // The widths that went wrong (984: a 1968 wide render) and their neighbours, powers
        // of two and their neighbours (where the reciprocal's ULP changes), the ends of the
        // range, and a spread of others.
        let mut values = vec![984.0f32, 992.0, 1000.0, 1.0, 2.0, 0.5, 3.0, 0.1, -7.3];
        values.extend([1.0f32.next_up(), 2.0f32.next_down(), 2.0f32.next_up()]);
        values.extend([f32::MIN_POSITIVE, f32::MIN_POSITIVE * 1.5, 2.0f32.powi(124) * 1.7]);
        let mut x = 0x1234_5678u32;
        for _ in 0..20_000 {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            let e = 1 + x % 251;
            values.push(f32::from_bits(x & 0x807F_FFFF | e << 23));
        }
        for a in values {
            let want = rounded(a);
            // Every normal quotient within 2.5 ULP of `1 / a`, the ULP taken at `1 / a`
            // (below a power of two that is half the one above, so up to 5 bit steps).
            let exact = 1.0 / f64::from(a);
            let ulp = f64::from_bits(exact.abs().to_bits() >> 52 << 52) / f64::from(1 << 23);
            for off in -6i32..=6 {
                let r = want.wrapping_add_signed(off);
                let err = (f64::from(f32::from_bits(r)) - exact).abs();
                if r & 0x7F80_0000 != 0 && err <= 2.5 * ulp {
                    assert_eq!(rcp_rounded_bits(a.to_bits(), r), want, "1/{a:e}, {off} off");
                }
            }
        }
        assert_eq!(rcp_rounded_bits(984.0f32.to_bits(), 0x3A85_3409), 0x3A85_3408);
        assert_eq!(rcp_rounded_bits(2.0f32.to_bits(), 0x3EFF_FFFB), 0x3F00_0000);
    }

    #[test]
    fn zero_denormals_infinities_and_nans_keep_the_quotient() {
        for a in [0.0f32, -0.0, 1e-40, f32::INFINITY, f32::NAN, 2.0f32.powi(125), f32::MAX] {
            let r = (1.0 / a).to_bits();
            assert_eq!(rcp_rounded_bits(a.to_bits(), r), r, "1/{a:e}");
        }
        // Just past the gate a quotient a step off stays off (its reciprocal is inexact).
        let a = 1.5 * 2.0f32.powi(125);
        let r = rounded(a) + 1;
        assert_eq!(rcp_rounded_bits(a.to_bits(), r), r, "1/{a:e}, one off");
    }

    /// Binary operations in the emitted function (FUNCTION_BLOCK `INST_BINOP` records): the
    /// reciprocal correction ([`super::Lower::rcp_rounded`]) adds about twenty (its compares,
    /// casts and selects are other records).
    fn binops(dxil: &[u8]) -> usize {
        let mut n = 0;
        dxil_records(dxil, |blk, code, _| n += usize::from(blk == Some(12) && code == 2));
        n
    }

    #[test]
    fn a_reciprocal_is_corrected_only_where_a_rounding_reads_it_soon() {
        const V: u16 = 256;
        let rcp = |op| vop1(op, 6, V + 1); // v6 = rcp(v1)
        let mul = vop2(0x08, 6, 2, V + 6); // v6 = v6 * v2
        let ceil = vop1(0x22, 0, V + 6); // v0 = ceil(v6)
        let mov = vop1(0x01, 0, V + 6); // v0 = v6
        let ceiled = binops(&emit_cs(&[rcp(0x2A), mul, ceil]));
        let plain = binops(&emit_cs(&[rcp(0x2A), mul, mov]));
        let far = binops(&emit_cs(&[rcp(0x2A), mul, mul, ceil]));
        let iflag = binops(&emit_cs(&[rcp(0x2B), mul, ceil]));
        // v6 = v6 * v2 + 0.5 (the literal follows the instruction)
        let mk = vop2(0x21, 6, 2, V + 6);
        let madak = binops(&emit_cs(&[rcp(0x2A), mk, 0x3F00_0000, ceil]));
        let madak_plain = binops(&emit_cs(&[rcp(0x2A), mk, 0x3F00_0000, mov]));
        // vcc = v1 > v2; v6 = vcc ? v7 : v6 around the multiply: the shape at the bug site
        let cmp = 0x7C00_0000 | 0x04 << 17 | 2 << 9 | u32::from(V + 1);
        let sel = vop2(0x01, 6, 7, V + 6);
        let selected = binops(&emit_cs(&[cmp, rcp(0x2A), sel, mul, sel, ceil]));
        let sel_plain = binops(&emit_cs(&[cmp, rcp(0x2A), sel, mul, sel, mov]));
        // The correction's own binary operations: the estimate and the check.
        const CORRECTION: usize = 21;
        assert_eq!(ceiled - plain, CORRECTION, "ceil(x * rcp(y)): {ceiled} vs {plain} binops");
        assert_eq!(selected - sel_plain, CORRECTION, "rcp, select, mul, select, ceil");
        assert!(far <= plain + 2, "two multiplies before the ceil: {far} vs {plain}");
        assert!(iflag <= plain + 2, "v_rcp_iflag_f32: {iflag} vs {plain}");
        let k = madak - madak_plain;
        assert_eq!(k, CORRECTION, "ceil(x * rcp(y) + k): {madak} vs {madak_plain}");
    }
}

/// SCC of the signed scalar adds (`s_add_i32`, `s_sub_i32`, `s_addk_i32`): their signed
/// overflow (GFX10 ISA), which a later instruction may read like any other SCC.
#[cfg(test)]
mod scalar_scc_tests {
    use super::test_cs::{lower_cs, vop1};

    const fn sop2(opcode: u32, dst: u32, src0: u32, src1: u32) -> u32 {
        0x8000_0000 | opcode << 23 | dst << 16 | src1 << 8 | src0
    }

    const fn sopk(opcode: u32, dst: u32, imm: u16) -> u32 {
        0xB000_0000 | opcode << 23 | dst << 16 | imm as u32
    }

    /// `make` sets SCC; `s_cselect_b32 s5, 1, 0` reads it and v0 = s5 is stored.
    fn assert_translates(what: &str, make: &[u32]) {
        const S_CSELECT_B32: u32 = 0x0a;
        let mut body = make.to_vec();
        // 129: the inline constant 1, 128: 0.
        body.push(sop2(S_CSELECT_B32, 5, 129, 128));
        body.push(vop1(0x01, 0, 5));
        if let Err(e) = lower_cs(&body) {
            panic!("{what} followed by a read of its SCC: {e}");
        }
    }

    #[test]
    fn signed_scalar_add_sets_scc() {
        const S_ADD_I32: u32 = 0x02;
        assert_translates("s_add_i32", &[sop2(S_ADD_I32, 4, 0, 1)]);
    }

    #[test]
    fn signed_scalar_sub_sets_scc() {
        const S_SUB_I32: u32 = 0x03;
        assert_translates("s_sub_i32", &[sop2(S_SUB_I32, 4, 0, 1)]);
    }

    #[test]
    fn signed_scalar_addk_sets_scc() {
        const S_ADDK_I32: u32 = 0x0f;
        // s_mov_b32 s4, s0; s_addk_i32 s4, 0x8000
        assert_translates("s_addk_i32", &[0xBE80_0300 | 4 << 16, sopk(S_ADDK_I32, 4, 0x8000)]);
    }

    /// The emitted test, `((a ^ r) & (b ^ r)) < 0` for an add and `((a ^ b) & (a ^ r)) < 0`
    /// for a subtraction (`r` the wrapped result), against Rust's own overflow on the values
    /// around the edges.
    #[test]
    fn overflow_rule_matches_wrapping_arithmetic() {
        let edges = [
            0,
            1,
            2,
            -1,
            -2,
            i32::MAX,
            i32::MAX - 1,
            i32::MIN,
            i32::MIN + 1,
            0x4000_0000,
            -0x4000_0000,
            -0x8000,
            0x7FFF,
        ];
        for a in edges {
            for b in edges {
                let r = a.wrapping_add(b);
                assert_eq!((a ^ r) & (b ^ r) < 0, a.checked_add(b).is_none(), "{a} + {b}");
                let r = a.wrapping_sub(b);
                assert_eq!((a ^ b) & (a ^ r) < 0, a.checked_sub(b).is_none(), "{a} - {b}");
            }
        }
    }
}


/// `v_interp_p2_f16` is a 16-bit VALU result like the others: its output
/// modifier, its clamp and the destination half op_sel bit 3 selects all
/// reach the translation ([`Lower::finish_f16`]). Before, all three were
/// dropped and the low half was written whatever the instruction said.
#[cfg(test)]
mod color_output_tests {
    use super::*;

    fn routes(rows: &[u32], cb_shader_mask: u32, slots: &[u8]) -> [Option<usize>; 8] {
        let stage = StageIo::Ps {
            inputs: vec![],
            input_addr: 0,
            db_shader_control: 0,
            cb_shader_mask,
            patches: vec![],
        };
        // A non-color element first, so that an element id cannot be taken for a row.
        let output = |kind, row: Option<u32>| SigElement {
            name: String::new(),
            index: row.unwrap_or(0),
            kind,
            comp: 9,
            interp: 0,
            row,
            col: 0,
            cols: 4,
            usage: 0,
            half: false,
        };
        let outputs: Vec<_> = std::iter::once(output(17, None))
            .chain(rows.iter().map(|&row| output(16, Some(row))))
            .collect();
        let exports: Vec<_> = slots
            .iter()
            .copied()
            .map(Target::Color)
            .chain([Target::Depth, Target::Null])
            .map(|target| Export {
                site: (0, 0),
                target,
                values: [None; 4],
                compressed: false,
                done: false,
            })
            .collect();
        color_outputs(&stage, &outputs, &exports)
    }

    #[test]
    fn compact_and_direct_exports_for_every_target_mask() {
        for mask in 0u16..256 {
            // The signature and the exports in reverse order: only the hardware slot
            // and the logical target's row decide the routing.
            let rows: Vec<u32> = (0..8).rev().filter(|r| mask & (1 << r) != 0).collect();
            let channels = rows.iter().fold(0, |m, r| m | (0x5 << (4 * r)));
            let count = rows.len();
            let dense: Vec<_> = (0..count as u8).rev().collect();
            let direct: Vec<_> = rows.iter().map(|&row| row as u8).collect();
            let compact_routes = routes(&rows, channels, &dense);
            let direct_routes = routes(&rows, channels, &direct);
            for (n, &row) in rows.iter().rev().enumerate() {
                assert_eq!(compact_routes[n], Some(count - n), "compact {mask:#x}");
                assert_eq!(direct_routes[row as usize], Some(count - n), "direct {mask:#x}");
            }
        }
    }

    /// The decoration bake's shape (`280967ad158cee0b`): targets 0, 2 and 4 enabled,
    /// exported as `mrt0`, `mrt1` and `mrt2`.
    #[test]
    fn sparse_targets_take_the_compact_slots() {
        let map = routes(&[0, 2, 4], 0xf0f0f, &[0, 1, 2]);
        assert_eq!(map, [Some(1), Some(2), Some(3), None, None, None, None, None]);
    }

    #[test]
    fn ambiguous_exports_keep_direct_rows() {
        let rows = [0, 2, 4];
        for (mask, slots) in [(0xf0f0f, &[0, 2][..]), (0xf000f0f, &[0, 1, 2])] {
            let map = routes(&rows, mask, slots);
            assert_eq!(map, [Some(1), None, Some(2), None, Some(3), None, None, None]);
        }
        // A dual-source program: two output semantics for one blended attachment.
        assert_eq!(&routes(&[0, 1], 0xf, &[0, 1])[..2], &[Some(1), Some(2)]);
    }

    #[test]
    fn repeated_exports_and_declared_but_disabled_rows() {
        let map = routes(&[0, 1, 2, 3, 4], 0xf0f0f, &[2, 0, 1, 2]);
        assert_eq!(&map[..3], &[Some(1), Some(3), Some(5)]);
    }
}

#[cfg(test)]
mod f16_interp_tests {
    use super::super::f16native::{F16Native, with_f16_native};
    use super::dxil_names;
    use crate::native::{HwStage, NativeProgram, PsInput, StageIo, Usage};
    use crate::{io, ir, resource, structure};

    const S_ENDPGM: u32 = 0xBF81_0000;

    /// VOP3 `op vdst, src0, src1, src2` with its clamp, op_sel and omod fields.
    const fn vop3(op: u16, vdst: u8, src: [u16; 3], clamp: bool, opsel: u8, omod: u8) -> [u32; 2] {
        [
            0x35 << 26
                | (op as u32 & 0x3FF) << 16
                | (clamp as u32) << 15
                | (opsel as u32 & 0xF) << 11
                | vdst as u32,
            (omod as u32 & 3) << 27
                | (src[2] as u32 & 0x1FF) << 18
                | (src[1] as u32 & 0x1FF) << 9
                | (src[0] as u32 & 0x1FF),
        ]
    }

    /// A pixel program interpolating the 16-bit attribute 0.x into v2 with the
    /// loaded perspective-center i and j (v0, v1), then exporting v2:
    ///
    /// ```text
    /// v_interp_p1ll_f16 v2, attr0.x, v0
    /// v_interp_p2_f16   v2, attr0.x, v1, v2   ; clamp, op_sel, omod as given
    /// exp mrt0 v2, v2, v2, v2 done vm
    /// ```
    fn emit_ps(clamp: bool, opsel: u8, omod: u8) -> Vec<u8> {
        let mut words = Vec::new();
        words.extend_from_slice(&vop3(0x342, 2, [0, 256, 0], false, 0, 0));
        words.extend_from_slice(&vop3(0x35a, 2, [0, 256 + 1, 256 + 2], clamp, opsel, omod));
        words.extend_from_slice(&[0x3E << 26 | 1 << 12 | 1 << 11 | 0xF, 0x0202_0202]);
        words.push(S_ENDPGM);
        let native = NativeProgram {
            stage: HwStage::Ps,
            wave64: false,
            vgprs: 8,
            layout: Vec::new(),
            used: Vec::new(),
            io: StageIo::Ps {
                inputs: vec![PsInput {
                    usage: Usage::Generic,
                    row: 0,
                    mask: 0xF,
                    attr: 0,
                    flat: false,
                    fp16: true,
                    pack2: false,
                    row2: 0,
                }],
                // PERSP_CENTER_ENA: i and j in v0 and v1.
                input_addr: 1 << 1,
                db_shader_control: 0,
                cb_shader_mask: 0xf,
                patches: Vec::new(),
            },
            code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
        };
        let element = |name: &str, kind: u8, half: bool| super::SigElement {
            name: name.into(),
            index: 0,
            kind,
            comp: 9,
            interp: 0,
            row: Some(0),
            col: 0,
            cols: 4,
            usage: 0,
            half,
        };
        let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
        let st = structure::structure(&p).expect("structure");
        let res =
            resource::track(&p, &native.layout, native.stage, Some(&st)).expect("resource::track");
        let stage_io = io::raise(&p, &native).expect("io::raise");
        let lowered = super::lower(&super::Parts {
            native: &native,
            p: &p,
            st: &st,
            io: &stage_io,
            res: &res,
            inputs: vec![element("TEXCOORD", 0, true)],
            outputs: vec![element("SV_Target", 16, false)],
            prims: Vec::new(),
            mesh_stride: 0,
        })
        .expect("lower");
        lowered.dxil
    }

    #[test]
    fn interp_p2_f16_obeys_high_half_omod_and_clamp() {
        let plain = emit_ps(false, 0, 0);
        // op_sel[3]: the result goes to the destination's high half.
        let high = emit_ps(false, 8, 0);
        // omod 1 (x2), 2 (x4) and 3 (/2).
        let scaled = [1, 2, 3].map(|omod| emit_ps(false, 0, omod));
        let clamped = emit_ps(true, 0, 0);
        let all = emit_ps(true, 8, 1);

        let mut forms = vec![&plain, &high, &clamped, &all];
        forms.extend(&scaled);
        for (i, a) in forms.iter().enumerate() {
            for b in &forms[i + 1..] {
                assert!(a != b, "two forms of v_interp_p2_f16 translated alike");
            }
        }
        // The clamp is the host's saturate (`dx.op.unary.f32` opcode 7); `f16_short`
        // calls `dx.op.unary.f32` with opcode 26 (`Round_ne`), so check opcode 7 specifically.
        let saturates = |dxil: &[u8]| {
            super::float_fold_tests::call_opcodes(dxil, "dx.op.unary.f32").contains(&7)
        };
        assert!(!saturates(&plain));
        assert!(!saturates(&high));
        assert!(scaled.iter().all(|s| !saturates(s)));
        assert!(saturates(&clamped));
        assert!(saturates(&all));
        // Emulation mode also keeps plain free of any `dx.op.unary.f32` call.
        let plain_off = with_f16_native(F16Native::Off, || emit_ps(false, 0, 0));
        assert!(!dxil_names(&plain_off).iter().any(|n| n == "dx.op.unary.f32"));
    }
}

#[cfg(test)]
mod cube_least_level_tests {
    use crate::native::{
        ComputeIo, HwStage, NativeProgram, ResourceType, RootParam, RootType, StageIo, UsedResource,
    };
    use crate::{io, ir, resource, structure};

    /// The compute shader samples a cube with zero gradients in v5..v8, then stores
    /// the sampled value. v9..v12 supply the coordinates and optional least level.
    fn sample_dxil(sample: [u32; 2], level_source: u32, wave64: bool) -> Vec<u8> {
        let root = |user_data, slot| RootParam {
            root: RootType::Table,
            table_offset_dwords: 0,
            sgprs: 1,
            base_register: 0,
            user_data,
            slot,
        };
        let range = |kind, table_offset_dwords, dwords, user_data, slot| UsedResource {
            kind,
            root: RootType::Table,
            table_offset_dwords,
            lower_bound: 0,
            stride: 0,
            dwords,
            user_data,
            slot,
        };
        // Keep both least levels in both programs. Only the source of v12 changes.
        let select_level = 0x7E18_0300 | level_source; // v_mov_b32 v12, v13/v14
        let words = [
            0xBE84_0300u32, // s_mov_b32 s4, s0
            0xBE85_0380,    // s_mov_b32 s5, 0
            0xBE86_0301,    // s_mov_b32 s6, s1
            0xBE87_0380,    // s_mov_b32 s7, 0
            0xF40C_0202,
            0xFA00_0000, // s_load_dwordx8 s[8:15], s[4:5], 0
            0xF408_0403,
            0xFA00_0000, // s_load_dwordx4 s[16:19], s[6:7], 0
            0xF408_0502,
            0xFA00_0040, // s_load_dwordx4 s[20:23], s[4:5], 64
            0x7E0A_0280, // v_mov_b32 v5, 0
            0x7E0C_0280, // v_mov_b32 v6, 0
            0x7E0E_0280, // v_mov_b32 v7, 0
            0x7E10_0280, // v_mov_b32 v8, 0
            0x7E12_02FF,
            1.5f32.to_bits(), // v9: coordinates
            0x7E14_02FF,
            1.5f32.to_bits(), // v10: second coordinate
            0x7E16_02FF,
            2.0f32.to_bits(), // v11: face
            0x7E1A_02FF,
            1.0f32.to_bits(), // v13: low least level
            0x7E1C_02FF,
            4.0f32.to_bits(), // v14: high least level
            select_level,
            sample[0],
            sample[1],
            0xE070_0000,
            0x8005_0400, // buffer_store_dword v4, off, s[20:23], 0
            0xBF81_0000, // s_endpgm
        ];
        let native = NativeProgram {
            stage: HwStage::Cs,
            wave64,
            vgprs: 16,
            layout: vec![root(0, 0), root(1, 1)],
            used: vec![
                range(ResourceType::Srv, 0, 8, 0, 0),
                range(ResourceType::Sampler, 0, 4, 1, 1),
                range(ResourceType::Uav, 16, 4, 0, 0),
            ],
            io: StageIo::Cs(ComputeIo {
                rsrc2: 2 << 1,
                threads: [1, 1, 1],
            }),
            code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
        };
        let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
        let st = structure::structure(&p).expect("structure");
        let res =
            resource::track(&p, &native.layout, native.stage, Some(&st)).expect("resource::track");
        let stage_io = io::raise(&p, &native).expect("io::raise");
        #[allow(unused_mut)]
        let mut l = super::lower(&super::Parts {
            native: &native,
            p: &p,
            st: &st,
            io: &stage_io,
            res: &res,
            inputs: Vec::new(),
            outputs: Vec::new(),
            prims: Vec::new(),
            mesh_stride: 0,
        })
        .expect("lower");
        #[cfg(windows)]
        if let Ok(mut v) = crate::emit::validator::Validator::load(
            crate::emit::validator::Validator::default_path().as_deref(),
        ) {
            v.validate(&mut l.dxil).expect("DXIL validation failed");
        }
        l.dxil
    }

    const SAMPLE_D: u32 = 0xF088_0118;
    const SAMPLE_D_CL: u32 = 0xF08C_0118;
    const SAMPLE_D_2D: u32 = 0xF088_0108;
    const A32: u32 = 0x0082_0405;
    const A16: u32 = A32 | (1 << 30);

    /// Calls in the emitted function (FUNCTION_BLOCK `INST_CALL` records).
    fn calls(dxil: &[u8]) -> usize {
        let mut n = 0;
        super::dxil_records(dxil, |blk, code, _| n += usize::from(blk == Some(12) && code == 34));
        n
    }

    #[test]
    fn a_cube_sample_with_gradients_applies_its_least_level() {
        for wave64 in [false, true] {
            let sample = |opcode, source| sample_dxil([opcode, A32], source, wave64);
            assert!(
                sample(SAMPLE_D, 13) == sample(SAMPLE_D, 14),
                "plain sample, wave64={wave64}"
            );
            assert!(
                sample(SAMPLE_D_CL, 13) != sample(SAMPLE_D_CL, 14),
                "ignored clamp, wave64={wave64}"
            );
            // The least level is one more maximum (`dx.op.binary` 35) in front of the
            // SampleLevel; every other call is the plain sample's.
            let (plain, clamped) = (calls(&sample(SAMPLE_D, 13)), calls(&sample(SAMPLE_D_CL, 13)));
            assert_eq!(clamped, plain + 1, "calls with and without _cl, wave64={wave64}");
        }
    }

    /// On GFX10.3, `image_sample_d` with `a16` keeps 32-bit gradients (4 VGPRs
    /// for 2D/cube) and packs only coordinates and clamp as f16.
    #[test]
    fn a16_sample_d_keeps_32bit_gradients() {
        let lower_sample = |opcode: u32, w1: u32, v9: u32, v10: u32, wave64: bool| -> Vec<u8> {
            let root = |user_data, slot| RootParam {
                root: RootType::Table,
                table_offset_dwords: 0,
                sgprs: 1,
                base_register: 0,
                user_data,
                slot,
            };
            let range = |kind, table_offset_dwords, dwords, user_data, slot| UsedResource {
                kind,
                root: RootType::Table,
                table_offset_dwords,
                lower_bound: 0,
                stride: 0,
                dwords,
                user_data,
                slot,
            };
            let words = [
                0xBE84_0300u32, // s_mov_b32 s4, s0
                0xBE85_0380,    // s_mov_b32 s5, 0
                0xBE86_0301,    // s_mov_b32 s6, s1
                0xBE87_0380,    // s_mov_b32 s7, 0
                0xF40C_0202,
                0xFA00_0000, // s_load_dwordx8 s[8:15], s[4:5], 0
                0xF408_0403,
                0xFA00_0000, // s_load_dwordx4 s[16:19], s[6:7], 0
                0xF408_0502,
                0xFA00_0040, // s_load_dwordx4 s[20:23], s[4:5], 64
                0x7E0A_0300, // v_mov_b32 v5, v0 (non-constant 32-bit gradient)
                0x7E0C_0300, // v_mov_b32 v6, v0
                0x7E0E_0300, // v_mov_b32 v7, v0
                0x7E10_0300, // v_mov_b32 v8, v0
                0x7E12_02FF,
                v9, // v9: packed (s, t) under a16
                0x7E14_02FF,
                v10, // v10: packed (face, clamp) under a16
                0x7E16_02FF,
                2.0f32.to_bits(), // v11: face under a32
                0x7E18_02FF,
                1.0f32.to_bits(), // v12: clamp under a32
                opcode,
                w1,
                0xE070_0000,
                0x8005_0400, // buffer_store_dword v4, off, s[20:23], 0
                0xBF81_0000, // s_endpgm
            ];
            let native = NativeProgram {
                stage: HwStage::Cs,
                wave64,
                vgprs: 16,
                layout: vec![root(0, 0), root(1, 1)],
                used: vec![
                    range(ResourceType::Srv, 0, 8, 0, 0),
                    range(ResourceType::Sampler, 0, 4, 1, 1),
                    range(ResourceType::Uav, 16, 4, 0, 0),
                ],
                io: StageIo::Cs(ComputeIo {
                    rsrc2: 2 << 1,
                    threads: [1, 1, 1],
                }),
                code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
            };
            let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
            let st = structure::structure(&p).expect("structure");
            let res = resource::track(&p, &native.layout, native.stage, Some(&st))
                .expect("resource::track");
            let stage_io = io::raise(&p, &native).expect("io::raise");
            super::lower(&super::Parts {
                native: &native,
                p: &p,
                st: &st,
                io: &stage_io,
                res: &res,
                inputs: Vec::new(),
                outputs: Vec::new(),
                prims: Vec::new(),
                mesh_stride: 0,
            })
            .expect("lower")
            .dxil
        };

        // Four distinct f16 halves so none are deduplicated by CSE.
        let v9_a = 0x3C00_3800; // (0.5, 1.0)
        let v9_b = 0x3E00_3800; // (0.5, 1.5)
        let v10_lo = 0x4200_4000; // (2.0, 3.0)
        let v10_hi = 0x4400_4000; // (2.0, 4.0) - only clamp half changes
        for wave64 in [false, true] {
            // 2D `image_sample_d`: a16 adds 2 `legacyF16ToF32` calls (u, v), not 6,
            // and reads coordinates from v9 (after 4 full 32-bit gradient VGPRs v5..v8).
            let a32_2d = lower_sample(SAMPLE_D_2D, A32, v9_a, v10_lo, wave64);
            let a16_2d_a = lower_sample(SAMPLE_D_2D, A16, v9_a, v10_lo, wave64);
            let a16_2d_b = lower_sample(SAMPLE_D_2D, A16, v9_b, v10_lo, wave64);
            assert_eq!(
                calls(&a16_2d_a),
                calls(&a32_2d) + 2,
                "2D a16 sample_d should unpack only its 2 f16 coords, wave64={wave64}"
            );
            assert_ne!(a16_2d_a, a16_2d_b, "2D a16 sample_d must read v9 coords, wave64={wave64}");

            // Cube `image_sample_d` / `image_sample_d_cl`: a16 adds 3 calls (s, t, face)
            // for plain and 4 calls (s, t, face, clamp) for `_cl`; gradients stay f32.
            let a32_cube_plain = lower_sample(SAMPLE_D, A32, v9_a, v10_lo, wave64);
            let a16_cube_plain = lower_sample(SAMPLE_D, A16, v9_a, v10_lo, wave64);
            assert_eq!(
                calls(&a16_cube_plain),
                calls(&a32_cube_plain) + 3,
                "plain cube a16 sample_d should unpack only 3 f16 coords, wave64={wave64}"
            );
            let a32_cube_cl = lower_sample(SAMPLE_D_CL, A32, v9_a, v10_lo, wave64);
            let a16_cube_lo = lower_sample(SAMPLE_D_CL, A16, v9_a, v10_lo, wave64);
            let a16_cube_hi = lower_sample(SAMPLE_D_CL, A16, v9_a, v10_hi, wave64);
            assert_eq!(
                calls(&a16_cube_lo),
                calls(&a32_cube_cl) + 4,
                "cube a16 sample_d_cl should unpack only coords+clamp, wave64={wave64}"
            );
            assert_ne!(a16_cube_lo, a16_cube_hi, "cube a16 clamp half ignored, wave64={wave64}");
        }
    }
}

#[cfg(test)]
mod gone_wave_size_tests {
    use crate::native::{
        ComputeIo, HwStage, NativeProgram, ResourceType, RootParam, RootType, StageIo, UsedResource,
    };
    use crate::{io, ir, resource, structure};

    /// Compute shader with a lane-divergent `s_cbranch_execz` early-out over a region
    /// containing `s_barrier` and a final UAV store, zero program LDS, and no cross-lane ops.
    /// Stripped via `ir::without_early_outs` so `!ir::left(&p).is_empty()` and `gone_slot` is used.
    fn lower_stripped_cs(threads: [u32; 3], wave64: bool) -> super::Lowered {
        let words = [
            0xBE85_0380u32, // s_mov_b32 s5, 0
            0xBE84_0300,    // s_mov_b32 s4, s0
            0xF408_0202,
            0xFA00_0000, // s_load_dwordx4 s[8:11], s[4:5], 0
            // v_cmpx_lt_u32_e32 v0, 1 (VOPC op 0x59: src0=v0 (0x100), vsrc1=v0? Use lit: op=0x59, src0=0x81 (1), vsrc1=v0 -> 1 < v0)
            0x7DB2_0081, // v_cmpx_lt_u32_e32 1, v0
            0xBF88_0003, // s_cbranch_execz +3 (skips s_barrier + buffer_store_dword -> s_endpgm)
            0xBF8A_0000, // s_barrier
            0xE070_0000,
            0x8002_0000, // buffer_store_dword v0, off, s[8:11], 0
            0xBF81_0000, // s_endpgm
        ];
        let native = NativeProgram {
            stage: HwStage::Cs,
            wave64,
            vgprs: 4,
            layout: vec![RootParam {
                root: RootType::Table,
                table_offset_dwords: 0,
                sgprs: 1,
                base_register: 0,
                user_data: 0,
                slot: 0,
            }],
            used: vec![UsedResource {
                kind: ResourceType::Uav,
                root: RootType::Table,
                table_offset_dwords: 0,
                lower_bound: 0,
                stride: 0,
                dwords: 4,
                user_data: 0,
                slot: 0,
            }],
            io: StageIo::Cs(ComputeIo { rsrc2: 0, threads }),
            code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
        };
        ir::with_gone(true, || {
            let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
            let p = ir::without_early_outs(&p).expect("early-out stripped");
            assert!(!ir::left(&p).is_empty(), "expected a left-out branch");
            let st = structure::structure(&p).expect("structure");
            let res = resource::track(&p, &native.layout, native.stage, Some(&st))
                .expect("resource::track");
            let stage_io = io::raise(&p, &native).expect("io::raise");
            super::lower(&super::Parts {
                native: &native,
                p: &p,
                st: &st,
                io: &stage_io,
                res: &res,
                inputs: Vec::new(),
                outputs: Vec::new(),
                prims: Vec::new(),
                mesh_stride: 0,
            })
            .expect("lower")
        })
    }

    #[test]
    fn max_wave_is_32_covers_sub_32_hosts() {
        assert!(!super::max_wave_is_32(0));
        assert!(super::max_wave_is_32(8));
        assert!(super::max_wave_is_32(16));
        assert!(super::max_wave_is_32(32));
        assert!(!super::max_wave_is_32(64));
    }

    #[test]
    fn gone_slot_never_emits_wave64_on_32_lane_host() {
        // Wave64 CS with group == 64 (one_wave), zero program LDS, !console_lanes,
        // and gone_slot active: must lower to WaveSize(32), never WaveSize(64).
        let lowered = super::with_forced_wave32(|| lower_stripped_cs([64, 1, 1], true));
        assert_eq!(lowered.wave_size, Some(32));
    }

    #[test]
    fn gone_slot_sets_explicit_wave_size_for_multi_wave_groups() {
        // Multi-wave group (> 64 threads) with gone_slot must emit explicit WaveSize(32)
        // on 32-lane / sub-32-lane hosts so drivers (e.g. SIMD8/16) cannot split 32-lane
        // gone_slot entries and race on LDS.
        for wave64 in [false, true] {
            let lowered = super::with_forced_wave32(|| lower_stripped_cs([128, 1, 1], wave64));
            assert_eq!(
                lowered.wave_size,
                Some(32),
                "expected explicit WaveSize(32) for wave64={wave64}"
            );
        }

        // On Wave64 hosts, Wave64 CS with gone_slot emits WaveSize(64) and handles
        // non-even multiples of 64 (e.g. 192 threads = 3 waves of 64) cleanly.
        for threads in [[64, 1, 1], [128, 1, 1], [192, 1, 1], [96, 1, 1], [8, 8, 1]] {
            let lowered = lower_stripped_cs(threads, true);
            assert_eq!(
                lowered.wave_size,
                Some(64),
                "expected WaveSize(64) on Wave64 host for threads={threads:?}"
            );
        }

        // For 96 threads: Wave32 is wave-aligned (96 % 32 == 0) and uses 3 per-wave LDS
        // dwords; Wave64 is NOT wave-aligned (96 % 64 != 0) and uses the 1-dword atomic
        // group reduction (atomicAnd + atomicOr + 1 load) instead of wave-width indexing.
        let loads = |dxil: &[u8]| {
            let mut n = 0usize;
            super::dxil_records(dxil, |blk, code, _| {
                // FUNCTION_BLOCK (12), FUNC_CODE_INST_LOAD (20)
                n += usize::from(blk == Some(12) && code == 20);
            });
            n
        };
        let atomic_ops = |dxil: &[u8]| {
            let mut ops = Vec::new();
            super::dxil_records(dxil, |blk, code, rec| {
                // FUNCTION_BLOCK (12), FUNC_CODE_INST_ATOMICRMW (38), ops[2] = Rmw op
                if blk == Some(12) && code == 38 && rec.len() >= 3 {
                    ops.push(rec[2]);
                }
            });
            ops
        };
        let w32 = super::with_forced_wave32(|| lower_stripped_cs([96, 1, 1], true));
        let w64 = lower_stripped_cs([96, 1, 1], true);
        assert_eq!(w32.wave_size, Some(32));
        assert_eq!(w64.wave_size, Some(64));
        assert_eq!(loads(&w32.dxil), 3, "Wave32 gone_slot loads 96/32 = 3 dwords");
        assert_eq!(loads(&w64.dxil), 1, "Wave64 non-aligned gone_slot loads 1 atomic dword");
        assert_eq!(
            atomic_ops(&w64.dxil),
            vec![super::Rmw::And as u64, super::Rmw::Or as u64],
            "Wave64 non-aligned gone_slot must reduce via atomicAnd + atomicOr"
        );
    }

    #[test]
    fn gone_slot_non_wave_aligned_groups_use_atomic_reduction() {
        let loads = |dxil: &[u8]| {
            let mut n = 0usize;
            super::dxil_records(dxil, |blk, code, _| {
                n += usize::from(blk == Some(12) && code == 20);
            });
            n
        };
        let atomic_ops = |dxil: &[u8]| {
            let mut ops = Vec::new();
            super::dxil_records(dxil, |blk, code, rec| {
                if blk == Some(12) && code == 38 && rec.len() >= 3 {
                    ops.push(rec[2]);
                }
            });
            ops
        };

        // Non-multiple-of-wave group sizes (both 1D and 2D, and < 64 on Wave64):
        // must NOT assume wave-aligned subgroups or wave-indexed LDS slots.
        for threads in [[48, 1, 1], [6, 8, 1], [100, 1, 1], [10, 10, 1]] {
            for wave64 in [false, true] {
                let w32 = super::with_forced_wave32(|| lower_stripped_cs(threads, wave64));
                assert_eq!(w32.wave_size, Some(32), "threads={threads:?} wave64={wave64}");
                assert_eq!(
                    loads(&w32.dxil),
                    1,
                    "non-aligned Wave32 threads={threads:?} wave64={wave64} must load 1 shared dword"
                );
                assert_eq!(
                    atomic_ops(&w32.dxil),
                    vec![super::Rmw::And as u64, super::Rmw::Or as u64],
                    "non-aligned Wave32 threads={threads:?} wave64={wave64} must use atomicAnd + atomicOr without wave_base"
                );

                if wave64 {
                    let w64 = lower_stripped_cs(threads, true);
                    assert_eq!(w64.wave_size, Some(64), "threads={threads:?}");
                    assert_eq!(
                        loads(&w64.dxil),
                        1,
                        "non-aligned Wave64 threads={threads:?} must load 1 shared dword"
                    );
                    assert_eq!(
                        atomic_ops(&w64.dxil),
                        vec![super::Rmw::And as u64, super::Rmw::Or as u64],
                        "non-aligned Wave64 threads={threads:?} must use atomicAnd + atomicOr"
                    );
                }
            }
        }

        // Sub-32 group (24 threads): on default 32-lane hosts, 1 wave covers the group
        // (no gone_slot); on sub-32-lane hosts (min=8/16), must allocate atomic gone_slot
        // so SIMD8/16 subgroups cannot diverge across the barrier.
        let default_24 = lower_stripped_cs([24, 1, 1], false);
        assert_eq!(default_24.wave_size, None);
        assert_eq!(loads(&default_24.dxil), 0);
        assert!(atomic_ops(&default_24.dxil).is_empty());

        struct RestoreMin(u32);
        impl Drop for RestoreMin {
            fn drop(&mut self) {
                super::OVERRIDE_MIN_WAVE.set(self.0);
            }
        }
        for min_lanes in [8u32, 16u32] {
            let _restore =
                RestoreMin(super::OVERRIDE_MIN_WAVE.replace(super::normalize_min_wave(min_lanes)));
            let sub_24 = lower_stripped_cs([24, 1, 1], false);
            assert_eq!(sub_24.wave_size, Some(32), "min_lanes={min_lanes}");
            assert_eq!(loads(&sub_24.dxil), 1, "min_lanes={min_lanes}");
            assert_eq!(
                atomic_ops(&sub_24.dxil),
                vec![super::Rmw::And as u64, super::Rmw::Or as u64],
                "min_lanes={min_lanes} sub-32 group must use atomic gone_slot"
            );
        }
    }
}

#[cfg(test)]
mod image_lod_clamp_tests {
    use crate::native::{
        ComputeIo, HwStage, NativeProgram, ResourceType, RootParam, RootType, StageIo, Usage,
        UsedResource, VsOutput,
    };
    use crate::{io, ir, resource, structure};

    fn root(user_data: u8, slot: u8) -> RootParam {
        RootParam {
            root: RootType::Table,
            table_offset_dwords: 0,
            sgprs: 1,
            base_register: 0,
            user_data,
            slot,
        }
    }

    fn range(
        kind: ResourceType,
        table_offset_dwords: u32,
        dwords: u8,
        user_data: u8,
        slot: u8,
    ) -> UsedResource {
        UsedResource {
            kind,
            root: RootType::Table,
            table_offset_dwords,
            lower_bound: 0,
            stride: 0,
            dwords,
            user_data,
            slot,
        }
    }

    /// MIMG 2D instruction: `dim=1` (2D), `dmask`, `op`, `vdata=v4`, `vaddr`, `srsrc=s[8:15]`,
    /// `ssamp=s[16:19]`.
    const fn mimg_2d(op: u32, dmask: u32, vaddr: u8) -> [u32; 2] {
        [
            0x3C << 26 | (op & 0xFF) << 18 | (dmask & 0xF) << 8 | 1 << 3,
            (16 >> 2) << 21 | (8 >> 2) << 16 | 4 << 8 | vaddr as u32,
        ]
    }

    /// Returns the `dx.op` opcode argument (first arg) for every call to `target` in `dxil`.
    pub(super) fn call_opcodes(dxil: &[u8], target: &str) -> Vec<i64> {
        let mut types: Vec<(u64, Vec<u64>)> = Vec::new();
        let mut globals = 0u64;
        let mut func_tys: Vec<u64> = Vec::new();
        let mut consts: Vec<Option<i64>> = Vec::new();
        let mut target_fn: Option<u64> = None;
        let mut inst_id = 0u64;
        let mut in_func = false;
        let mut void_ty: Option<u64> = None;
        let mut opcodes = Vec::new();

        super::dxil_records(dxil, |blk, code, ops| match (blk, code) {
            (Some(17), c) if c != 1 && c != 19 => {
                if c == 2 {
                    void_ty = Some(types.len() as u64);
                }
                types.push((c, ops.to_vec()));
            }
            (Some(8), 7) => globals += 1,
            (Some(8), 8) => func_tys.push(ops[0]),
            (Some(11), 3 | 6 | 7) => consts.push(None),
            (Some(11), 4) => {
                let raw = ops[0];
                let v = if raw & 1 == 0 {
                    (raw >> 1) as i64
                } else {
                    -((raw >> 1) as i64)
                };
                consts.push(Some(v));
            }
            (Some(14), 1) => {
                let name: String = ops[1..].iter().map(|&c| c as u8 as char).collect();
                if name == target {
                    target_fn = Some(ops[0]);
                }
            }
            (Some(12), 1) => {
                in_func = true;
                inst_id = globals + func_tys.len() as u64 + consts.len() as u64;
            }
            (Some(12), c) if in_func => {
                let value_producing = match c {
                    10 | 11 | 12 | 44 => false,
                    34 => {
                        if Some(inst_id - ops[3]) == target_fn {
                            let op_val = inst_id - ops[4];
                            let const_base = globals + func_tys.len() as u64;
                            if let Some(Some(op)) =
                                op_val.checked_sub(const_base).and_then(|i| consts.get(i as usize))
                            {
                                opcodes.push(*op);
                            }
                        }
                        let fty = ops[2] as usize;
                        types.get(fty).and_then(|(_, fops)| fops.get(1)).copied() != void_ty
                    }
                    2 | 3 | 16 | 20 | 26 | 28 | 29 | 38 | 43 | 46 => true,
                    _ => false,
                };
                if value_producing {
                    inst_id += 1;
                }
            }
            _ => {}
        });
        opcodes
    }

    #[test]
    fn gather4_l_and_l_o_clamp_mip_to_mip_levels() {
        // 0x44 = image_gather4_l (vaddr: u=v5, v=v6, lod=v7)
        // 0x54 = image_gather4_l_o (vaddr: off=v5, u=v6, v=v7, lod=v8)
        for op in [0x44u32, 0x54] {
            let gather = mimg_2d(op, 1, 5);
            let words = [
                0xBE84_0300u32, // s_mov_b32 s4, s0
                0xBE85_0380,    // s_mov_b32 s5, 0
                0xBE86_0301,    // s_mov_b32 s6, s1
                0xBE87_0380,    // s_mov_b32 s7, 0
                0xF40C_0202,
                0xFA00_0000, // s_load_dwordx8 s[8:15], s[4:5], 0
                0xF408_0403,
                0xFA00_0000, // s_load_dwordx4 s[16:19], s[6:7], 0
                0xF408_0502,
                0xFA00_0040, // s_load_dwordx4 s[20:23], s[4:5], 64
                0x7E0A_0280, // v_mov_b32 v5, 0
                0x7E0C_02FF,
                0.5f32.to_bits(), // v6 = 0.5
                0x7E0E_02FF,
                0.5f32.to_bits(), // v7 = 0.5
                0x7E10_02FF,
                16.0f32.to_bits(), // v8 = 16.0
                gather[0],
                gather[1],
                0xE078_0000,
                0x8005_0400, // buffer_store_dwordx4 v[4:7], off, s[20:23], 0
                0xBF81_0000, // s_endpgm
            ];
            let native = NativeProgram {
                stage: HwStage::Cs,
                wave64: false,
                vgprs: 12,
                layout: vec![root(0, 0), root(1, 1)],
                used: vec![
                    range(ResourceType::Srv, 0, 8, 0, 0),
                    range(ResourceType::Sampler, 0, 4, 1, 1),
                    range(ResourceType::Uav, 16, 4, 0, 0),
                ],
                io: StageIo::Cs(ComputeIo {
                    rsrc2: 2 << 1,
                    threads: [1, 1, 1],
                }),
                code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
            };
            let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
            let st = structure::structure(&p).expect("structure");
            let res =
                resource::track(&p, &native.layout, native.stage, Some(&st)).expect("track");
            let stage_io = io::raise(&p, &native).expect("io::raise");
            let lowered = super::lower(&super::Parts {
                native: &native,
                p: &p,
                st: &st,
                io: &stage_io,
                res: &res,
                inputs: Vec::new(),
                outputs: Vec::new(),
                prims: Vec::new(),
                mesh_stride: 0,
            })
            .expect("lower");
            // Two getDimensions calls: level 0 for MipLevels, then the clamped mip.
            assert_eq!(
                call_opcodes(&lowered.dxil, "dx.op.getDimensions"),
                vec![72, 72],
                "expected getDimensions(h, 0) + getDimensions(h, mip) for op=0x{op:x}"
            );
            // umax(levels, 1) (opcode 39) and umin(mip, max_mip) (opcode 40).
            let bin_i32 = call_opcodes(&lowered.dxil, "dx.op.binary.i32");
            assert_eq!(
                bin_i32.iter().filter(|&&c| c == 39).count(),
                1,
                "expected umax(levels, 1) for op=0x{op:x}, got {bin_i32:?}"
            );
            assert!(
                bin_i32.contains(&40),
                "expected umin(mip, max_mip) for op=0x{op:x}, got {bin_i32:?}"
            );
            assert_eq!(call_opcodes(&lowered.dxil, "dx.op.textureLoad.f32").len(), 4);
        }
    }

    fn emit_vs_sample(op: u32, clamp_src: u32) -> Vec<u8> {
        let sample = mimg_2d(op, 1, 5);
        // For image_sample[_cl]: v5=u, v6=v, v7=clamp
        // For image_sample_b[_cl]: v5=bias, v6=u, v7=v, v8=clamp
        let clamp_dst = if op == 0x25 || op == 0x26 { 8u32 } else { 7u32 };
        let select_clamp = 0x7E00_0300 | (clamp_dst << 17) | clamp_src;
        let words = [
            0xBE84_0300u32, // s_mov_b32 s4, s0
            0xBE85_0380,    // s_mov_b32 s5, 0
            0xBE86_0301,    // s_mov_b32 s6, s1
            0xBE87_0380,    // s_mov_b32 s7, 0
            0xF40C_0202,
            0xFA00_0000, // s_load_dwordx8 s[8:15], s[4:5], 0
            0xF408_0403,
            0xFA00_0000, // s_load_dwordx4 s[16:19], s[6:7], 0
            0x7E0A_02FF,
            0.25f32.to_bits(), // v5 = u or bias
            0x7E0C_02FF,
            0.5f32.to_bits(), // v6 = v or u
            0x7E0E_02FF,
            0.75f32.to_bits(), // v7 = v (for _b)
            0x7E14_02FF,
            1.0f32.to_bits(), // v10 = low clamp
            0x7E16_02FF,
            4.0f32.to_bits(), // v11 = high clamp
            select_clamp,
            sample[0],
            sample[1],
            // exp pos0 v4, v4, v4, v4 done (target=12, en=0xF, done=1)
            0xF800_08CF,
            0x0404_0404,
            0xBF81_0000, // s_endpgm
        ];
        let native = NativeProgram {
            stage: HwStage::Vs,
            wave64: false,
            vgprs: 12,
            layout: vec![root(0, 0), root(1, 1)],
            used: vec![
                range(ResourceType::Srv, 0, 8, 0, 0),
                range(ResourceType::Sampler, 0, 4, 1, 1),
            ],
            io: StageIo::Vs {
                inputs: Vec::new(),
                outputs: vec![VsOutput {
                    usage: Usage::Other(0),
                    row: 0,
                    param: 0,
                    fp16: false,
                    pack2: false,
                }],
            },
            code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
        };
        let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
        let st = structure::structure(&p).expect("structure");
        let res = resource::track(&p, &native.layout, native.stage, Some(&st)).expect("track");
        let stage_io = io::raise(&p, &native).expect("io::raise");
        let out_sig = super::SigElement {
            name: "SV_Position".into(),
            index: 0,
            kind: 3,
            comp: 9,
            interp: 0,
            row: Some(0),
            col: 0,
            cols: 4,
            usage: 0,
            half: false,
        };
        super::lower(&super::Parts {
            native: &native,
            p: &p,
            st: &st,
            io: &stage_io,
            res: &res,
            inputs: Vec::new(),
            outputs: vec![out_sig],
            prims: Vec::new(),
            mesh_stride: 0,
        })
        .expect("lower")
        .dxil
    }

    #[test]
    fn non_pixel_sample_cl_and_sample_b_cl_honor_min_lod_clamp() {
        // 0x20 image_sample vs 0x21 image_sample_cl
        // 0x25 image_sample_b vs 0x26 image_sample_b_cl
        for (plain_op, cl_op) in [(0x20u32, 0x21u32), (0x25, 0x26)] {
            let plain_lo = emit_vs_sample(plain_op, 10);
            let plain_hi = emit_vs_sample(plain_op, 11);
            assert_eq!(plain_lo, plain_hi, "plain op 0x{plain_op:x} ignores clamp vgpr");

            let cl_lo = emit_vs_sample(cl_op, 10);
            let cl_hi = emit_vs_sample(cl_op, 11);
            assert_ne!(cl_lo, cl_hi, "_cl op 0x{cl_op:x} must observe clamp vgpr");

            assert!(call_opcodes(&plain_lo, "dx.op.binary.f32").is_empty());
            assert_eq!(
                call_opcodes(&cl_lo, "dx.op.binary.f32"),
                vec![35],
                "expected fmax(lod, clamp) (opcode 35) for op=0x{cl_op:x}"
            );
            assert_eq!(call_opcodes(&cl_lo, "dx.op.sampleLevel.f32"), vec![62]);
        }
    }
}

#[cfg(test)]
mod sub_32_lds_wave_size_tests {
    use crate::dxbc::{Container, FourCC};
    use crate::native::{
        ComputeIo, HwStage, NativeProgram, ResourceType, RootParam, RootType, StageIo, UsedResource,
    };
    use crate::{io, ir, resource, structure};

    fn with_host_min_wave<R>(lanes: u32, f: impl FnOnce() -> R) -> R {
        struct Restore(u32);
        impl Drop for Restore {
            fn drop(&mut self) {
                super::OVERRIDE_MIN_WAVE.set(self.0);
            }
        }
        let _restore = Restore(super::OVERRIDE_MIN_WAVE.replace(super::normalize_min_wave(lanes)));
        f()
    }

    /// Minimal Wave32 compute shader with no cross-lane ops and optional LDS allocation
    /// (`rsrc2 = 1 << 15` allocates 512 bytes = 128 dwords of LDS).
    fn lower_cs(threads: [u32; 3], lds: bool, wave64: bool) -> super::Lowered {
        let words = [
            0xBE85_0380u32, // s_mov_b32 s5, 0
            0xBE84_0300,    // s_mov_b32 s4, s0
            0xF408_0202,
            0xFA00_0000, // s_load_dwordx4 s[8:11], s[4:5], 0
            0xE070_0000,
            0x8002_0000, // buffer_store_dword v0, off, s[8:11], 0
            0xBF81_0000, // s_endpgm
        ];
        let native = NativeProgram {
            stage: HwStage::Cs,
            wave64,
            vgprs: 4,
            layout: vec![RootParam {
                root: RootType::Table,
                table_offset_dwords: 0,
                sgprs: 1,
                base_register: 0,
                user_data: 0,
                slot: 0,
            }],
            used: vec![UsedResource {
                kind: ResourceType::Uav,
                root: RootType::Table,
                table_offset_dwords: 0,
                lower_bound: 0,
                stride: 0,
                dwords: 4,
                user_data: 0,
                slot: 0,
            }],
            io: StageIo::Cs(ComputeIo {
                rsrc2: if lds { 1 << 15 } else { 0 },
                threads,
            }),
            code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
        };
        let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
        let st = structure::structure(&p).expect("structure");
        let res = resource::track(&p, &native.layout, native.stage, Some(&st))
            .expect("resource::track");
        let stage_io = io::raise(&p, &native).expect("io::raise");
        super::lower(&super::Parts {
            native: &native,
            p: &p,
            st: &st,
            io: &stage_io,
            res: &res,
            inputs: Vec::new(),
            outputs: Vec::new(),
            prims: Vec::new(),
            mesh_stride: 0,
        })
        .expect("lower")
    }

    /// Reads `(min_wave, max_wave, threads)` from the container's `PSV0` part.
    fn psv_wave_and_threads(container: &[u8]) -> (u32, u32, [u32; 3]) {
        let c = Container::parse(container).expect("valid DXBC");
        let psv = c.part(FourCC(*b"PSV0")).expect("PSV0 part").data;
        let info = &psv[4..52];
        let u = |off: usize| u32::from_le_bytes(info[off..off + 4].try_into().unwrap());
        (u(16), u(20), [u(36), u(40), u(44)])
    }

    #[test]
    fn normalize_min_wave_defaults_zero_to_32() {
        assert_eq!(super::normalize_min_wave(0), 32);
        assert_eq!(super::normalize_min_wave(8), 8);
        assert_eq!(super::normalize_min_wave(16), 16);
        assert_eq!(super::normalize_min_wave(32), 32);
        assert_eq!(super::normalize_min_wave(64), 64);
    }

    #[test]
    fn sub_32_host_enforces_wave32_and_flattens_lds_compute_group() {
        // Default (32-lane min wave): 8x8x1 Wave32 CS with LDS keeps wave_size=None and
        // unflattened [8, 8, 1] threads.
        let default = lower_cs([8, 8, 1], true, false);
        let min32 = with_host_min_wave(32, || lower_cs([8, 8, 1], true, false));
        assert_eq!(default.wave_size, None);
        assert_eq!(min32.wave_size, None);
        assert_eq!(default.dxil, min32.dxil, "host_min_wave=32 must be byte-identical to default");
        assert_eq!(psv_wave_and_threads(&min32.dxil), (0, u32::MAX, [8, 8, 1]));

        // Sub-32-lane hosts (Intel Arc Alchemist min=8, Battlemage min=16): must emit
        // WaveSize(32) and trigger flat_group() ([8, 8, 1] -> [64, 1, 1]).
        for min_lanes in [8u32, 16u32] {
            let sub = with_host_min_wave(min_lanes, || lower_cs([8, 8, 1], true, false));
            assert_eq!(sub.wave_size, Some(32), "min_lanes={min_lanes} must set WaveSize(32)");
            assert_eq!(
                psv_wave_and_threads(&sub.dxil),
                (32, 32, [64, 1, 1]),
                "min_lanes={min_lanes} must flatten 8x8x1 to 64x1x1 for full subgroups"
            );

            // 64x1x1 already has X % 32 == 0, so it keeps [64, 1, 1] with WaveSize(32).
            let row = with_host_min_wave(min_lanes, || lower_cs([64, 1, 1], true, false));
            assert_eq!(row.wave_size, Some(32));
            assert_eq!(psv_wave_and_threads(&row.dxil), (32, 32, [64, 1, 1]));
        }
    }

    #[test]
    fn sub_32_host_leaves_non_lds_and_wave64_compute_unchanged() {
        // Without LDS, sub-32-lane hosts must NOT force WaveSize(32).
        let no_lds_32 = with_host_min_wave(32, || lower_cs([8, 8, 1], false, false));
        let no_lds_16 = with_host_min_wave(16, || lower_cs([8, 8, 1], false, false));
        assert_eq!(no_lds_32.wave_size, None);
        assert_eq!(no_lds_16.wave_size, None);
        assert_eq!(no_lds_32.dxil, no_lds_16.dxil);

        // Multi-wave console Wave64 CS with wave == 64 (not lowered to 32) is unaffected.
        let w64_16 = with_host_min_wave(16, || lower_cs([128, 1, 1], true, true));
        assert_eq!(w64_16.wave_size, None);
    }
}

#[cfg(test)]
mod float_fold_tests {
    use super::SigElement;
    use crate::native::{HwStage, NativeProgram, StageIo};
    use crate::{io, ir, resource, structure};

    const S_ENDPGM: u32 = 0xBF81_0000;

    /// Encodes a VOP2 instruction: `op(30:25) | vdst(24:17) | vsrc1(16:9) | src0(8:0)`.
    fn vop2(op: u32, vdst: u32, vsrc1: u32, src0: u32) -> u32 {
        (op << 25) | (vdst << 17) | (vsrc1 << 9) | src0
    }

    /// Encodes a VOP3 instruction with 3 sources.
    fn vop3(op: u32, vdst: u32, src: [u32; 3]) -> [u32; 2] {
        [
            (0x35 << 26) | (op << 16) | vdst,
            src[0] | (src[1] << 9) | (src[2] << 18),
        ]
    }

    /// Lowers a minimal PS that receives dynamic floats in `v0` and `v1` and
    /// exports `v2` to `SV_Target0`.
    fn lower_float_ps(body: &[u32]) -> Vec<u8> {
        let mut words = body.to_vec();
        // exp mrt0 v2, v2, v2, v2 done vm
        words.extend_from_slice(&[0x3E << 26 | 1 << 12 | 1 << 11 | 0xF, 0x0202_0202]);
        words.push(S_ENDPGM);
        let native = NativeProgram {
            stage: HwStage::Ps,
            wave64: false,
            vgprs: 8,
            layout: Vec::new(),
            used: Vec::new(),
            io: StageIo::Ps {
                cb_shader_mask: 0xf,
                inputs: Vec::new(),
                input_addr: 1 << 1, // PERSP_CENTER_ENA: v0, v1
                db_shader_control: 0x10,
                patches: Vec::new(),
            },
            code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
        };
        let outputs = vec![SigElement {
            name: "SV_Target".into(),
            index: 0,
            kind: 16,
            comp: 9,
            interp: 0,
            row: Some(0),
            col: 0,
            cols: 4,
            usage: 0,
            half: false,
        }];
        let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
        let st = structure::structure(&p).expect("structure");
        let res = resource::track(&p, &native.layout, native.stage, Some(&st)).expect("track");
        let stage_io = io::raise(&p, &native).expect("io::raise");
        super::lower(&super::Parts {
            native: &native,
            p: &p,
            st: &st,
            io: &stage_io,
            res: &res,
            inputs: Vec::new(),
            outputs,
            prims: Vec::new(),
            mesh_stride: 0,
        })
        .expect("lower")
        .dxil
    }

    fn count_fn_records(dxil: &[u8], code: u64) -> usize {
        let mut n = 0usize;
        super::dxil_records(dxil, |blk, rc, _| {
            if blk == Some(12) && rc == code {
                n += 1;
            }
        });
        n
    }

    pub(super) fn call_opcodes(dxil: &[u8], target: &str) -> Vec<i64> {
        let mut globals = 0u64;
        let mut funcs = 0u64;
        let mut types: Vec<(u64, Vec<u64>)> = Vec::new();
        let mut void_ty = None;
        let mut consts: Vec<Option<i64>> = Vec::new();
        let mut target_fn = None;
        let mut in_func = false;
        let mut inst_id = 0u64;
        let mut out = Vec::new();
        super::dxil_records(dxil, |blk, rc, ops| match (blk, rc) {
            (Some(8), 7) => globals += 1,
            (Some(8), 8) => funcs += 1,
            (Some(17), 1 | 19) => {}
            (Some(17), c) => {
                if c == 2 {
                    void_ty = Some(types.len() as u64);
                }
                types.push((c, ops.to_vec()));
            }
            (Some(11), 1) => {}
            (Some(11), 2 | 3 | 6 | 7) => consts.push(None),
            (Some(11), 4) => {
                let raw = ops[0];
                let v = if raw & 1 != 0 {
                    ((raw >> 1) as i64).wrapping_neg()
                } else {
                    (raw >> 1) as i64
                };
                consts.push(Some(v));
            }
            (Some(14), 1) => {
                let name: String = ops[1..].iter().map(|&c| c as u8 as char).collect();
                if name == target {
                    target_fn = Some(ops[0]);
                }
            }
            (Some(12), 1) => {
                in_func = true;
                inst_id = globals + funcs + consts.len() as u64;
            }
            (Some(12), c) if in_func => {
                let produces = match c {
                    10 | 11 | 12 | 44 => false,
                    34 => {
                        if Some(inst_id - ops[3]) == target_fn {
                            let op_val = inst_id - ops[4];
                            let cbase = globals + funcs;
                            if let Some(Some(op)) =
                                op_val.checked_sub(cbase).and_then(|i| consts.get(i as usize))
                            {
                                out.push(*op);
                            }
                        }
                        let fty = ops[2] as usize;
                        types.get(fty).and_then(|(_, fops)| fops.get(1)).copied() != void_ty
                    }
                    2 | 3 | 16 | 20 | 26 | 28 | 29 | 38 | 43 | 46 => true,
                    _ => false,
                };
                if produces {
                    inst_id += 1;
                }
            }
            _ => {}
        });
        out
    }

    #[test]
    fn max_min_folds_nonzero_const_and_keeps_zero_or_nan() {
        // v_max_f32 v2, 1.0 (inline const 242), v0 -> plain FMax, zero cmp/select!
        let nz = lower_float_ps(&[vop2(0x10, 2, 0, 242)]);
        assert_eq!(call_opcodes(&nz, "dx.op.binary.f32"), vec![35]);
        assert_eq!(count_fn_records(&nz, 28), 0, "nonzero const max_min must emit no cmp");
        assert_eq!(count_fn_records(&nz, 29), 0, "nonzero const max_min must emit no select");

        // v_min_f32 v2, 0.0 (inline const 128), v0 -> must keep -0/+0 select!
        let zero = lower_float_ps(&[vop2(0x0f, 2, 0, 128)]);
        assert_eq!(call_opcodes(&zero, "dx.op.binary.f32"), vec![36]);
        assert!(count_fn_records(&zero, 28) > 0 && count_fn_records(&zero, 29) > 0);

        // v_min_f32 v2, NaN (literal 0x7FC0_0000), v0 -> must keep select!
        let nan = lower_float_ps(&[vop2(0x0f, 2, 0, 255), 0x7FC0_0000]);
        assert!(count_fn_records(&nan, 28) > 0 && count_fn_records(&nan, 29) > 0);

        // v_max_f32 v2, v0, v1 (two dynamic operands) -> must keep select!
        let dyn_op = lower_float_ps(&[vop2(0x10, 2, 1, 256)]);
        assert!(count_fn_records(&dyn_op, 28) > 0 && count_fn_records(&dyn_op, 29) > 0);
    }

    fn fn_binops(dxil: &[u8]) -> Vec<u64> {
        let mut out = Vec::new();
        super::dxil_records(dxil, |blk, rc, ops| {
            if blk == Some(12) && rc == 2 {
                out.push(ops[2]);
            }
        });
        out
    }

    #[test]
    fn legacy_mul_folds_normal_finite_and_zero_constants() {
        // v_mul_legacy_f32 v2, 2.0 (inline const 244), v0 -> plain fmul + single
        // OEQ(v0, 0.0) + select(+0.0, fmul), with NO Or and NO fadd(+0.0) so
        // non-zero products that underflow to -0.0 preserve their sign bit.
        let pos = lower_float_ps(&[vop2(0x07, 2, 0, 244)]);
        assert_eq!(fn_binops(&pos), vec![2], "expected plain fmul only (no fadd(+0.0), no Or)");
        assert_eq!(count_fn_records(&pos, 28), 1, "normal const legacy_mul must emit single OEQ");
        assert_eq!(count_fn_records(&pos, 29), 1, "normal const legacy_mul must emit single select");

        // v_mul_legacy_f32 v2, -2.0 (inline const 245), v0 -> single OEQ(v0, 0.0) + select
        // (returns +0.0 when v0 == ±0.0, preserves -0.0 underflow sign otherwise).
        let neg = lower_float_ps(&[vop2(0x07, 2, 0, 245)]);
        assert_eq!(fn_binops(&neg), vec![2], "negative normal const must emit plain fmul only");
        assert_eq!(count_fn_records(&neg, 28), 1);
        assert_eq!(count_fn_records(&neg, 29), 1);

        // v_mul_legacy_f32 v2, 0x0080_0000 (min positive normal), v0 -> plain fmul +
        // single OEQ + select so e.g. 0x0080_0000 * 0xb300_0000 stays -0.0 (no fadd(+0.0)).
        let underflow = lower_float_ps(&[vop2(0x07, 2, 0, 255), 0x0080_0000]);
        assert_eq!(fn_binops(&underflow), vec![2], "must not add +0.0 and erase -0.0 underflow");
        assert_eq!(count_fn_records(&underflow, 28), 1);
        assert_eq!(count_fn_records(&underflow, 29), 1);

        // v_mul_legacy_f32 v2, v0, 2.0 (VOP3 op 0x107, normal const in src1) ->
        // single OEQ(v0, 0.0) + select, no Or, no fadd(+0.0).
        let rhs = lower_float_ps(&vop3(0x107, 2, [256, 244, 0]));
        assert_eq!(fn_binops(&rhs), vec![2]);
        assert_eq!(count_fn_records(&rhs, 28), 1);
        assert_eq!(count_fn_records(&rhs, 29), 1);

        // v_mul_legacy_f32 v2, 2.0, -2.0 (both normal constants) -> plain fmul, no cmp/select.
        let both = lower_float_ps(&vop3(0x107, 2, [244, 245, 0]));
        assert_eq!(fn_binops(&both), vec![2]);
        assert_eq!(count_fn_records(&both, 28), 0);
        assert_eq!(count_fn_records(&both, 29), 0);

        // v_mul_legacy_f32 v2, 0.0 (inline const 128), v0 -> +0.0 directly, no fmul/cmp/select!
        let zero = lower_float_ps(&[vop2(0x07, 2, 0, 128)]);
        assert_eq!(count_fn_records(&zero, 2), 0, "0 * x must fold to +0.0 without fmul");
        assert_eq!(count_fn_records(&zero, 28), 0);
        assert_eq!(count_fn_records(&zero, 29), 0);

        // v_mul_legacy_f32 v2, +Inf (literal 0x7F80_0000), v0 -> must keep legacy zero guard on v0
        // (so +Inf * 0.0 = +0.0 instead of NaN; opt folds constant OEQ(+Inf, 0.0) to false).
        let inf = lower_float_ps(&[vop2(0x07, 2, 0, 255), 0x7F80_0000]);
        assert_eq!(fn_binops(&inf), vec![2]);
        assert_eq!(count_fn_records(&inf, 28), 1);
        assert_eq!(count_fn_records(&inf, 29), 1);

        // v_mul_legacy_f32 v2, v0, v1 -> must keep full 2-cmp + Or guard!
        let dyn_op = lower_float_ps(&[vop2(0x07, 2, 1, 256)]);
        assert_eq!(fn_binops(&dyn_op), vec![2, 11], "dynamic operands must keep fmul + Or");
        assert_eq!(count_fn_records(&dyn_op, 28), 2);
        assert_eq!(count_fn_records(&dyn_op, 29), 1);
    }

    #[test]
    fn f16_native_short_form_reduces_ops_and_honors_exact() {
        use super::super::f16native::{F16Native, with_f16_native};

        // Helper: count all `Cast` records in the function block with cast opcode `op`
        // (LLVM bitcode FUNCTION_BLOCK=12, record 3 = INST_CAST, last operand = cast op;
        // `Cast::FpToUi = 3`).
        let count_casts = |dxil: &[u8], cast_op: u64| -> usize {
            let mut n = 0;
            super::dxil_records(dxil, |blk, code, ops| {
                if blk == Some(12) && code == 3 && ops.last().copied() == Some(cast_op) {
                    n += 1;
                }
            });
            n
        };
        let total_fn_insts = |dxil: &[u8]| -> usize {
            let mut n = 0;
            super::dxil_records(dxil, |blk, code, _| {
                if blk == Some(12) && matches!(code, 2 | 3 | 28 | 29 | 34) {
                    n += 1;
                }
            });
            n
        };

        // 1. `v_add_f16 v2, v0, v1` (RNE, non-exact): Live uses 1 FpToUi + Round_ne (26) and far fewer ops.
        let add_body = [vop2(0x32, 2, 1, 256)];
        let add_live = with_f16_native(F16Native::Live, || lower_float_ps(&add_body));
        let add_off = with_f16_native(F16Native::Off, || lower_float_ps(&add_body));
        assert_eq!(count_casts(&add_live, 3), 1, "Live v_add_f16 must emit FpToUi");
        assert_eq!(count_casts(&add_off, 3), 0, "Off v_add_f16 must use bit emulation");
        assert_eq!(call_opcodes(&add_live, "dx.op.unary.f32"), vec![26]);
        assert!(call_opcodes(&add_off, "dx.op.unary.f32").is_empty());
        assert!(
            total_fn_insts(&add_live) + 15 <= total_fn_insts(&add_off),
            "Live RNE narrowing must save at least 15 ops ({} vs {})",
            total_fn_insts(&add_live),
            total_fn_insts(&add_off)
        );

        // 2. `v_cvt_pkrtz_f16_f32 v2, v0, v1` (RTZ, non-exact, two narrowings): 2 FpToUi + 2 Round_z (29).
        let pkrtz_body = [vop2(0x2F, 2, 1, 256)];
        // With a supported, enabled host conversion both software settings
        // must emit native fptrunc, and only RTZ needs the fpext correction.
        super::with_variant(&super::TEST_NATIVE_F16, Some(true), || {
            for mode in [F16Native::Live, F16Native::Off] {
                with_f16_native(mode, || {
                    let rne = lower_float_ps(&add_body);
                    let rtz = lower_float_ps(&pkrtz_body);
                    assert_eq!(count_casts(&rne, 7), 1);
                    assert_eq!(count_casts(&rne, 8), 0);
                    assert_eq!(count_casts(&rtz, 7), 2);
                    assert_eq!(count_casts(&rtz, 8), 2);
                    assert_eq!(count_casts(&rne, 3) + count_casts(&rtz, 3), 0);
                });
            }
        });
        let pkrtz_live = with_f16_native(F16Native::Live, || lower_float_ps(&pkrtz_body));
        let pkrtz_off = with_f16_native(F16Native::Off, || lower_float_ps(&pkrtz_body));
        assert_eq!(count_casts(&pkrtz_live, 3), 2, "Live v_cvt_pkrtz_f16_f32 must emit 2 FpToUi");
        assert_eq!(count_casts(&pkrtz_off, 3), 0, "Off v_cvt_pkrtz_f16_f32 must use bit emulation");
        assert_eq!(call_opcodes(&pkrtz_live, "dx.op.unary.f32"), vec![29, 29]);
        assert!(
            total_fn_insts(&pkrtz_live) < total_fn_insts(&pkrtz_off),
            "Live RTZ narrowing must emit fewer ops ({} vs {})",
            total_fn_insts(&pkrtz_live),
            total_fn_insts(&pkrtz_off)
        );

        // 3. `v_max_f16` (exact when omod == 0) vs `v_max_f16` with omod = *2 (non-exact):
        //    Exact skips Round_ne (26) while omod != 0 must keep Round_ne (26).
        let max_exact_body = [vop2(0x39, 2, 1, 256)];
        let max_omod_body = [
            (0x35 << 26) | (0x139 << 16) | 2, // VOP3 v_max_f16 v2
            (1 << 27) | (257 << 9) | 256,     // omod = 1 (*2), src1 = v1, src0 = v0
        ];
        let max_exact = with_f16_native(F16Native::Live, || lower_float_ps(&max_exact_body));
        let max_omod = with_f16_native(F16Native::Live, || lower_float_ps(&max_omod_body));
        assert_eq!(count_casts(&max_exact, 3), 1);
        assert_eq!(count_casts(&max_omod, 3), 1);
        assert!(call_opcodes(&max_exact, "dx.op.unary.f32").is_empty());
        assert_eq!(call_opcodes(&max_omod, "dx.op.unary.f32"), vec![26]);
        assert!(
            total_fn_insts(&max_exact) + 5 <= total_fn_insts(&max_omod),
            "omod=0 exact v_max_f16 must omit rounding ops ({} vs {})",
            total_fn_insts(&max_exact),
            total_fn_insts(&max_omod)
        );

        // 4. Packed `v_pk_max_f16` (exact: no Round_ne) vs `v_pk_add_f16` (non-exact: 2 Round_ne)
        //    and Live vs Off on `v_pk_max_f16`, with `opsel_hi = 0b11` (word 1 bits 28:27) so
        //    low and high lanes read distinct halves.
        let pk_max_body = [(0x33 << 26) | (0x012 << 16) | 2, (3 << 27) | (257 << 9) | 256];
        let pk_add_body = [(0x33 << 26) | (0x00f << 16) | 2, (3 << 27) | (257 << 9) | 256];
        let pk_max = with_f16_native(F16Native::Live, || lower_float_ps(&pk_max_body));
        let pk_max_off = with_f16_native(F16Native::Off, || lower_float_ps(&pk_max_body));
        let pk_add = with_f16_native(F16Native::Live, || lower_float_ps(&pk_add_body));
        assert_eq!(count_casts(&pk_max, 3), 2);
        assert_eq!(count_casts(&pk_max_off, 3), 0);
        assert_eq!(count_casts(&pk_add, 3), 2);
        assert!(call_opcodes(&pk_max, "dx.op.unary.f32").is_empty());
        assert_eq!(call_opcodes(&pk_add, "dx.op.unary.f32"), vec![26, 26]);
        assert!(
            total_fn_insts(&pk_max) + 30 <= total_fn_insts(&pk_max_off),
            "exact Live v_pk_max_f16 must emit far fewer ops than emulated Off ({} vs {})",
            total_fn_insts(&pk_max),
            total_fn_insts(&pk_max_off)
        );
    }

    #[test]
    fn legacy_mul_folds_dynamic_fnz_and_finite_non_neg_producers() {
        // 1. Two dynamic FiniteNonZero producers:
        //    v2 = v_max_f32(1.0, v0)   (NO_ZERO, >= 1.0)
        //    v3 = v_max_f32(2.0, v1)   (NO_ZERO, >= 2.0)
        //    v2 = v_mul_legacy_f32(v2, v3) -> plain fmul, 0 cmp, 0 select, 0 Or!
        let both_nz = lower_float_ps(&[
            vop2(0x10, 2, 0, 242), // v_max_f32 v2, 1.0, v0
            vop2(0x10, 3, 1, 244), // v_max_f32 v3, 2.0, v1
            vop2(0x07, 2, 3, 258), // v_mul_legacy_f32 v2, v2, v3
        ]);
        assert_eq!(fn_binops(&both_nz), vec![2], "both FNZ dynamic operands must emit plain fmul only");
        assert_eq!(count_fn_records(&both_nz, 28), 0);
        assert_eq!(count_fn_records(&both_nz, 29), 0);

        // 2. One dynamic FiniteNonZero producer + one unknown dynamic operand:
        //    v2 = v_max_f32(1.0, v0)
        //    v2 = v_mul_legacy_f32(v2, v1) -> single OEQ(v1, 0.0) + select, NO Or!
        let one_nz = lower_float_ps(&[
            vop2(0x10, 2, 0, 242), // v_max_f32 v2, 1.0, v0
            vop2(0x07, 2, 1, 258), // v_mul_legacy_f32 v2, v2, v1
        ]);
        assert_eq!(fn_binops(&one_nz), vec![2], "one FNZ operand must emit fmul without Or");
        assert_eq!(count_fn_records(&one_nz, 28), 1);
        assert_eq!(count_fn_records(&one_nz, 29), 1);

        // 3. Two finite non-negative producers (`v_cvt_f32_u32` = VOP1 op 0x06):
        //    v2 = v_cvt_f32_u32(v0), v3 = v_cvt_f32_u32(v1)
        //    v2 = v_mul_legacy_f32(v2, v3) -> plain fmul, 0 cmp, 0 select!
        let vop1 = |op: u32, dst: u32, src0: u32| 0x7E00_0000 | (dst << 17) | (op << 9) | src0;
        let both_u32 = lower_float_ps(&[
            vop1(0x06, 2, 256), // v_cvt_f32_u32 v2, v0
            vop1(0x06, 3, 257), // v_cvt_f32_u32 v3, v1
            vop2(0x07, 2, 3, 258),
        ]);
        assert_eq!(fn_binops(&both_u32), vec![2], "two uitofp operands must fold to plain fmul");
        assert_eq!(count_fn_records(&both_u32, 28), 0);
        assert_eq!(count_fn_records(&both_u32, 29), 0);

        // 4. Signed `v_cvt_f32_i32` (VOP1 op 0x05) can be negative or zero:
        //    must stay 2-OEQ + Or + select to preserve `+0.0` vs `-0.0`!
        let both_i32 = lower_float_ps(&[
            vop1(0x05, 2, 256), // v_cvt_f32_i32 v2, v0
            vop1(0x05, 3, 257), // v_cvt_f32_i32 v3, v1
            vop2(0x07, 2, 3, 258),
        ]);
        assert_eq!(fn_binops(&both_i32), vec![2, 11], "signed sitofp must keep full 2-OEQ + Or guard");
        assert_eq!(count_fn_records(&both_i32, 28), 2);
        assert_eq!(count_fn_records(&both_i32, 29), 1);

        // 5. Regression: `max(|v0|, -1.0) + 1.0` equals `0.0` when `v0` is `NaN`
        //    (DXIL `FMax` returns the numeric operand `-1.0`). Must keep BOTH OEQs + Or + Select!
        let fmax_abs_nan = lower_float_ps(&[
            0xD510_0102,           // VOP3 v_max_f32 v2, |v0|, -1.0 (op=0x110, abs=bit0, vdst=2)
            (243 << 9) | 256,      // src0 = v0 (256), src1 = -1.0 (243)
            vop2(0x03, 2, 2, 242), // v_add_f32 v2, 1.0, v2
            vop2(0x07, 2, 1, 258), // v_mul_legacy_f32 v2, v2, v1
        ]);
        assert_eq!(
            fn_binops(&fmax_abs_nan),
            vec![0, 2, 11],
            "max(|v0|, -1.0) + 1.0 must keep full 2-OEQ + Or guard for NaN safety"
        );
        assert_eq!(count_fn_records(&fmax_abs_nan, 28), 2);
        assert_eq!(count_fn_records(&fmax_abs_nan, 29), 1);

        // 6. Regression (Round 2): dynamic `max(v0, 1.0) == 0.0` collapses a select to a
        //    positive subnormal literal (`0x0040_0000`), then multiplies by `+Inf` (`v_mul_legacy_f32`).
        //    Constant `OEQ(subnormal, 0.0)` must NOT fold under IEEE semantics (under FTZ it is true,
        //    so `0 * +Inf` must remain `+0.0`, not `NaN`): 1 cmp and 1 select must survive!
        let sub_const_inf = lower_float_ps(&[
            0x2004_00f2, // v_max_f32 v2, 1.0, v0
            0x7c04_0480, // v_cmp_eq_f32 vcc_lo, 0.0, v2
            0x0204_02ff, // v_cndmask_b32 v2, 0x0040_0000, v1, vcc_lo
            0x0040_0000,
            0x0e04_04ff, // v_mul_legacy_f32 v2, +Inf, v2
            0x7f80_0000,
        ]);
        assert_eq!(
            count_fn_records(&sub_const_inf, 28),
            1,
            "subnormal constant OEQ must not fold away under FTZ"
        );
        assert_eq!(
            count_fn_records(&sub_const_inf, 29),
            1,
            "legacy_mul(subnormal_const, +Inf) must keep its zero-guard select"
        );
    }

    #[test]
    fn f32_bits_rejects_non_float_results() {
        use super::super::bitcode::{Bin, Cast, Module};
        let mut m = Module::default();
        let b = m.new_block();
        let f32_ty = m.float();
        let i32_ty = m.int(32);
        let f64_ty = m.double();
        let one_bits = m.i32(1.0f32.to_bits());
        let ok_cast = m.cast(b, Cast::Bitcast, one_bits, f32_ty);
        assert_eq!(m.f32_bits(ok_cast), Some(1.0f32.to_bits()));
        let one_f32 = m.f32(1.0f32.to_bits());
        let bad_int_cast = m.cast(b, Cast::Bitcast, one_f32, i32_ty);
        assert_eq!(m.f32_bits(bad_int_cast), None, "i32 bitcast result must not match f32_bits");
        let i64_ty = m.int(64);
        let wide = m.int_const(i64_ty, 1);
        let bad_f64_cast = m.cast(b, Cast::Bitcast, wide, f64_ty);
        assert_eq!(m.f32_bits(bad_f64_cast), None, "f64 bitcast result must not match f32_bits");
        let sign_i32 = m.i32(0x8000_0000);
        let one_i32 = m.i32(1);
        let int_sub = m.bin(b, Bin::Sub, sign_i32, one_i32);
        assert_eq!(m.f32_bits(int_sub), None, "i32 sub must not match f32_bits");
    }

    #[test]
    fn v_mad_and_v_mac_f32_stay_unfused_while_v_fmac_emits_fmad() {
        // v_mad_f32 v2, v0, v1, 1.0 (VOP3 op 0x141) -> unfused fmul + fadd
        let mad = lower_float_ps(&vop3(0x141, 2, [256, 257, 242]));
        assert_eq!(fn_binops(&mad), vec![2, 0], "v_mad_f32 must emit unfused fmul + fadd");
        assert!(
            call_opcodes(&mad, "dx.op.tertiary.f32").is_empty(),
            "v_mad_f32 must not fuse to fmad"
        );

        // v_madak_f32 v2, v0, v1, 1.5 (VOP2 op 0x21 + literal K) -> unfused fmul + fadd
        let madak = lower_float_ps(&[vop2(0x21, 2, 1, 256), 1.5f32.to_bits()]);
        assert_eq!(fn_binops(&madak), vec![2, 0], "v_madak_f32 must emit unfused fmul + fadd");
        assert!(
            call_opcodes(&madak, "dx.op.tertiary.f32").is_empty(),
            "v_madak_f32 must not fuse to fmad"
        );

        // v_madmk_f32 v2, v0, 1.5, v1 (VOP2 op 0x20 + literal K) -> unfused fmul + fadd
        let madmk = lower_float_ps(&[vop2(0x20, 2, 1, 256), 1.5f32.to_bits()]);
        assert_eq!(fn_binops(&madmk), vec![2, 0], "v_madmk_f32 must emit unfused fmul + fadd");
        assert!(
            call_opcodes(&madmk, "dx.op.tertiary.f32").is_empty(),
            "v_madmk_f32 must not fuse to fmad"
        );

        // v_mov_b32 v2, v0; v_mac_f32 v2, v0, v1 (VOP2 op 0x1f) -> unfused fmul + fadd
        let mac = lower_float_ps(&[0x7E04_0300, vop2(0x1f, 2, 1, 256)]);
        assert_eq!(fn_binops(&mac), vec![2, 0], "v_mac_f32 must emit unfused fmul + fadd");
        assert!(
            call_opcodes(&mac, "dx.op.tertiary.f32").is_empty(),
            "v_mac_f32 must not fuse to fmad"
        );

        // v_mov_b32 v2, v0; v_fmac_f32 v2, v0, v1 (VOP2 op 0x2b) -> fused fmad
        let fmac = lower_float_ps(&[0x7E04_0300, vop2(0x2b, 2, 1, 256)]);
        assert_eq!(call_opcodes(&fmac, "dx.op.tertiary.f32"), vec![46]);
        assert_eq!(count_fn_records(&fmac, 2), 0, "v_fmac_f32 must emit fmad without binops");
    }
}

#[cfg(test)]
mod split_lds_disjoint_tests {
    use crate::native::{ComputeIo, HwStage, NativeProgram, RootParam, RootType, StageIo};
    use crate::{io, ir, resource, structure};

    const S_ENDPGM: u32 = 0xBF81_0000;

    fn ds(op: u32, offset0: u8, offset1: u8, addr: u8, data0: u8, data1: u8, vdst: u8) -> [u32; 2] {
        [
            (0x36 << 26) | (op << 18) | (u32::from(offset1) << 8) | u32::from(offset0),
            (u32::from(vdst) << 24)
                | (u32::from(data1) << 16)
                | (u32::from(data0) << 8)
                | u32::from(addr),
        ]
    }

    /// Lowers a Wave64 CS with LDS (`threads=[64,1,1]`) under forced Wave32,
    /// which enables `split_lds` (two host Wave32 halves meeting around LDS).
    fn lower_split_cs(body: &[u32]) -> super::Lowered {
        let mut words = body.to_vec();
        words.push(S_ENDPGM);
        // rsrc2: lds_size = 16 blocks (16 * 512B = 8 KiB) in bits 23:15,
        // user_sgprs = 1 (`s0`) in bits 5:1.
        let rsrc2 = (16 << 15) | (1 << 1);
        let native = NativeProgram {
            stage: HwStage::Cs,
            wave64: true,
            vgprs: 8,
            layout: vec![RootParam {
                root: RootType::Constants,
                table_offset_dwords: 0,
                sgprs: 1,
                base_register: 0,
                user_data: 0,
                slot: 0,
            }],
            used: Vec::new(),
            io: StageIo::Cs(ComputeIo {
                rsrc2,
                threads: [64, 1, 1],
            }),
            code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
        };
        let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
        let st = structure::structure(&p).expect("structure");
        let res = resource::track(&p, &native.layout, native.stage, Some(&st)).expect("track");
        let stage_io = io::raise(&p, &native).expect("io::raise");
        super::with_forced_wave32(|| {
            super::lower(&super::Parts {
                native: &native,
                p: &p,
                st: &st,
                io: &stage_io,
                res: &res,
                inputs: Vec::new(),
                outputs: Vec::new(),
                prims: Vec::new(),
                mesh_stride: 0,
            })
            .expect("lower")
        })
    }

    #[test]
    fn disjoint_and_single_lane_writes_do_not_lose_both_meetings() {
        // Lane 32 writes [0]. Then lane 0 writes [4] and [0]. The middle
        // write is disjoint and the last two share a lane, but the two
        // writes to [0] still need ordering across the host wave halves.
        let mut p = vec![0x7E04_0280, 0x7D84_00A0, 0xBE82_246A]; // v2=0, exec &= v0==32
        p.extend(ds(0x00d, 0, 0, 2, 0, 0, 0));
        p.extend([0xBEFE_0402, 0x7D84_0080, 0xBE82_246A]); // restore, exec &= v0==0
        p.extend(ds(0x00d, 4, 0, 2, 0, 0, 0));
        p.extend(ds(0x00d, 0, 0, 2, 0, 0, 0));
        p.push(0xBEFE_0402);
        let counts = lower_split_cs(&p).lds_meetings;
        assert!(counts[0] >= 2, "unordered cross-wave writes: {counts:?}");
    }

    #[test]
    fn elides_barriers_between_disjoint_const_uniform_and_strided_writes() {
        // 1. Constant bases across two VGPRs (v2=0, v3=1024), 4 disjoint ds_write2_b32:
        let mut const_prog = vec![
            0x7E04_0280, // v_mov_b32 v2, 0
            0x7E06_02FF,
            1024, // v_mov_b32 v3, 1024
            0x7E08_0280, // v_mov_b32 v4, 0 (data)
        ];
        const_prog.extend_from_slice(&ds(0x00e, 0, 1, 2, 4, 4, 0));
        const_prog.extend_from_slice(&ds(0x00e, 2, 3, 2, 4, 4, 0));
        const_prog.extend_from_slice(&ds(0x00e, 0, 1, 3, 4, 4, 0));
        const_prog.extend_from_slice(&ds(0x00e, 2, 3, 3, 4, 4, 0));
        let r = lower_split_cs(&const_prog);
        assert_eq!(r.lds_meetings, [1, 3], "4 disjoint const ds_write2_b32 need only 1 barrier");

        // 2. Threadgroup-uniform user SGPR base (v2 = s0) and s_addk_i32
        //    derived offset (v3 = s0 + 16), 4 disjoint ds_write_b32:
        let mut unif_prog = vec![
            0x7E04_0200,                        // v_mov_b32 v2, s0
            0xBE84_0300,                        // s_mov_b32 s4, s0
            0xB000_0000 | (0x0f << 23) | (4 << 16) | 16, // s_addk_i32 s4, 16
            0x7E06_0204,                        // v_mov_b32 v3, s4
            0x7E08_0280,                        // v_mov_b32 v4, 0
        ];
        unif_prog.extend_from_slice(&ds(0x00d, 0, 0, 2, 4, 0, 0));
        unif_prog.extend_from_slice(&ds(0x00d, 4, 0, 2, 4, 0, 0));
        unif_prog.extend_from_slice(&ds(0x00d, 0, 0, 3, 4, 0, 0)); // s0 + 16
        unif_prog.extend_from_slice(&ds(0x00d, 4, 0, 3, 4, 0, 0)); // s0 + 20
        let r = lower_split_cs(&unif_prog);
        assert_eq!(r.lds_meetings, [1, 3], "4 disjoint uniform-SGPR (+ s_addk_i32) ds_write_b32 need only 1 barrier");

        // 3. Strided base (v2 = v0 << 4, stride=16B = 4 dwords): offsets 0,4,8,12 elide;
        //    5th write at offset 16 collides with offset 0 (mod 16) and keeps its barrier!
        let mut stride_prog = vec![
            // v_lshlrev_b32 v2, 4 (inline const 132), v0 (VOP2 op 0x1a)
            (0x1a << 25) | (2 << 17) | (0 << 9) | 132,
            0x7E08_0280, // v_mov_b32 v4, 0
        ];
        for off in [0u8, 4, 8, 12, 16] {
            stride_prog.extend_from_slice(&ds(0x00d, off, 0, 2, 4, 0, 0));
        }
        let r = lower_split_cs(&stride_prog);
        assert_eq!(
            r.lds_meetings,
            [2, 3],
            "strided writes 0,4,8,12 elide (3 left out), colliding offset 16 keeps its barrier"
        );
    }

    #[test]
    fn preserves_barriers_when_writes_may_alias_or_read_intervenes() {
        // 1. Overlapping constant write (offset 0 written twice): both keep barriers!
        let mut overlap = vec![0x7E04_0280, 0x7E08_0280];
        overlap.extend_from_slice(&ds(0x00d, 0, 0, 2, 4, 0, 0));
        overlap.extend_from_slice(&ds(0x00d, 0, 0, 2, 4, 0, 0));
        assert_eq!(
            lower_split_cs(&overlap).lds_meetings,
            [2, 0],
            "overlapping const ds_writes must keep barrier"
        );

        // 2. Arbitrary lane-varying VGPR base (v0 directly, no stride proof!):
        //    thread A's v0+4 can alias thread B's v0+0 -> must keep EVERY barrier!
        let mut varying = vec![0x7E08_0280];
        varying.extend_from_slice(&ds(0x00d, 0, 0, 0, 4, 0, 0));
        varying.extend_from_slice(&ds(0x00d, 4, 0, 0, 4, 0, 0));
        varying.extend_from_slice(&ds(0x00d, 8, 0, 0, 4, 0, 0));
        assert_eq!(
            lower_split_cs(&varying).lds_meetings,
            [3, 0],
            "unproven lane-varying VGPR base must preserve every barrier"
        );

        // 3. Intervening ds_read resets write run and keeps barriers before read + next write:
        let mut with_read = vec![0x7E04_0280, 0x7E08_0280];
        with_read.extend_from_slice(&ds(0x00d, 0, 0, 2, 4, 0, 0)); // write 0 -> kept
        with_read.extend_from_slice(&ds(0x00d, 4, 0, 2, 4, 0, 0)); // write 4 -> elided
        with_read.extend_from_slice(&ds(0x036, 0, 0, 2, 0, 0, 5)); // ds_read_b32 -> kept (dirty)
        with_read.extend_from_slice(&ds(0x00d, 8, 0, 2, 4, 0, 0)); // write 8 -> kept (fresh run!)
        with_read.extend_from_slice(&ds(0x00d, 12, 0, 2, 4, 0, 0)); // write 12 -> elided
        assert_eq!(
            lower_split_cs(&with_read).lds_meetings,
            [3, 2],
            "intervening ds_read must keep its barrier and reset the disjoint write run"
        );

        // 4. Sub-dword RMW (ds_write_b8) and atomic (ds_add_u32) keep barriers and reset run:
        let mut rmw = vec![0x7E04_0280, 0x7E08_0280];
        rmw.extend_from_slice(&ds(0x00d, 0, 0, 2, 4, 0, 0)); // write 0 -> kept
        rmw.extend_from_slice(&ds(0x01e, 4, 0, 2, 4, 0, 0)); // ds_write_b8 -> kept & resets
        rmw.extend_from_slice(&ds(0x00d, 8, 0, 2, 4, 0, 0)); // write 8 -> kept (fresh run!)
        rmw.extend_from_slice(&ds(0x000, 12, 0, 2, 4, 0, 0)); // ds_add_u32 -> kept & resets
        rmw.extend_from_slice(&ds(0x00d, 16, 0, 2, 4, 0, 0)); // write 16 -> kept (fresh run!)
        assert_eq!(
            lower_split_cs(&rmw).lds_meetings,
            [5, 0],
            "ds_write_b8 and ds_add_u32 must keep barriers and reset disjoint write run"
        );
    }

    #[test]
    fn preserves_barriers_for_readfirstlane_and_non_uniform_sgprs() {
        // Wave32 halves 0..31 and 32..63 get DIFFERENT values from
        // `v_readfirstlane_b32 s4, v0`: treating `s4` (or `s_mov`/`s_add`/`s_addk`
        // derived from it) as `LdsAddr::Uniform` would cause a cross-wave WAW
        // race. Every ds_write MUST keep its barrier!
        let v_readfirstlane_s4_v0 = 0x7E00_0000 | (4 << 17) | (2 << 9) | 256;

        // Direct `v_mov_b32 v2, s4` from `v_readfirstlane_b32`:
        let mut rfl = vec![
            v_readfirstlane_s4_v0,
            0x7E04_0204, // v_mov_b32 v2, s4
            0x7E08_0280, // v_mov_b32 v4, 0
        ];
        rfl.extend_from_slice(&ds(0x00d, 0, 0, 2, 4, 0, 0));
        rfl.extend_from_slice(&ds(0x00d, 4, 0, 2, 4, 0, 0));
        assert_eq!(
            lower_split_cs(&rfl).lds_meetings,
            [2, 0],
            "v_readfirstlane_b32 SGPR base must NOT elide split_lds barriers"
        );

        // Derived via `s_add_u32` and `s_addk_i32` from `v_readfirstlane_b32`:
        let mut rfl_add = vec![
            v_readfirstlane_s4_v0,
            0x8000_0000 | (5 << 16) | ((128 + 16) << 8) | 4, // s_add_u32 s5, s4, 16
            0xB000_0000 | (0x0f << 23) | (5 << 16) | 4,      // s_addk_i32 s5, 4
            0x7E04_0205,                                     // v_mov_b32 v2, s5
            0x7E08_0280,                                     // v_mov_b32 v4, 0
        ];
        rfl_add.extend_from_slice(&ds(0x00d, 0, 0, 2, 4, 0, 0));
        rfl_add.extend_from_slice(&ds(0x00d, 4, 0, 2, 4, 0, 0));
        assert_eq!(
            lower_split_cs(&rfl_add).lds_meetings,
            [2, 0],
            "s_add_u32/s_addk_i32 on v_readfirstlane_b32 must NOT elide split_lds barriers"
        );
    }
}

#[cfg(test)]
mod shader_correctness_pr893_tests {
    use crate::native::{
        ComputeIo, HwStage, NativeProgram, ResourceType, RootParam, RootType, StageIo,
        UsedResource,
    };
    use super::super::container::SigElement;
    use crate::{io, ir, resource, structure};

    fn root(user_data: u8, slot: u8) -> RootParam {
        RootParam {
            root: RootType::Table,
            table_offset_dwords: 0,
            sgprs: 1,
            base_register: 0,
            user_data,
            slot,
        }
    }

    fn range(
        kind: ResourceType,
        table_offset_dwords: u32,
        dwords: u8,
        user_data: u8,
        slot: u8,
    ) -> UsedResource {
        UsedResource {
            kind,
            root: RootType::Table,
            table_offset_dwords,
            lower_bound: 0,
            stride: 0,
            dwords,
            user_data,
            slot,
        }
    }

    /// Lower a small Wave32 compute shader that writes `v4` to a UAV so DXIL DCE keeps it.
    fn lower_cs(body: &[u32]) -> Vec<u8> {
        let mut words = vec![
            0xBE84_0300u32, // s_mov_b32 s4, s0
            0xBE85_0380,    // s_mov_b32 s5, 0
            0xF408_0202,
            0xFA00_0000, // s_load_dwordx4 s[8:11], s[4:5], 0
            0x7E0A_0280, // v_mov_b32 v5, 0
        ];
        words.extend_from_slice(body);
        words.extend_from_slice(&[
            0xE070_0000,
            0x8002_0405, // buffer_store_dword v4, v5, s[8:11], 0
            0xBF81_0000, // s_endpgm
        ]);
        let native = NativeProgram {
            stage: HwStage::Cs,
            wave64: false,
            vgprs: 12,
            layout: vec![root(0, 0)],
            used: vec![range(ResourceType::Uav, 0, 4, 0, 0)],
            io: StageIo::Cs(ComputeIo {
                rsrc2: 1 << 1,
                threads: [32, 1, 1],
            }),
            code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
        };
        let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
        let st = structure::structure(&p).expect("structure");
        let res = resource::track(&p, &native.layout, native.stage, Some(&st)).expect("track");
        let stage_io = io::raise(&p, &native).expect("io::raise");
        super::lower(&super::Parts {
            native: &native,
            p: &p,
            st: &st,
            io: &stage_io,
            res: &res,
            inputs: Vec::new(),
            outputs: Vec::new(),
            prims: Vec::new(),
            mesh_stride: 0,
        })
        .expect("lower")
        .dxil
    }

    /// Collect (dx.op function name, opcode arg) for calls, plus function-block record codes & binop opcodes.
    fn inspect_dxil(dxil: &[u8]) -> (Vec<(String, i64)>, Vec<u64>, Vec<u64>) {
        let mut func_names: std::collections::HashMap<u64, String> = std::collections::HashMap::new();
        let mut consts: Vec<Option<i64>> = Vec::new();
        let mut calls: Vec<(String, i64)> = Vec::new();
        let mut fn_codes: Vec<u64> = Vec::new();
        let mut binops: Vec<u64> = Vec::new();
        let mut in_func = false;
        let mut globals = 0u64;
        let mut inst_id = 0u64;
        let mut types: Vec<(u64, Vec<u64>)> = Vec::new();
        let mut void_ty: Option<u64> = None;
        let mut func_tys: Vec<u64> = Vec::new();

        super::dxil_records(dxil, |blk, code, ops| match (blk, code) {
            (Some(17), c) if c != 1 && c != 19 => {
                if c == 2 {
                    void_ty = Some(types.len() as u64);
                }
                types.push((c, ops.to_vec()));
            }
            (Some(8), 7) => globals += 1,
            (Some(8), 8) => func_tys.push(ops[0]),
            (Some(14), 1) => {
                let s: String = ops[1..].iter().map(|&b| b as u8 as char).collect();
                func_names.insert(ops[0], s);
            }
            (Some(11), 4) => {
                let u = ops[0];
                let v = if u & 1 == 0 {
                    (u >> 1) as i64
                } else if u == 1 {
                    i64::MIN
                } else {
                    -((u >> 1) as i64)
                };
                consts.push(Some(v));
            }
            (Some(11), 3 | 6 | 7) => {
                consts.push(None);
            }
            (Some(12), 1) => {
                in_func = true;
                inst_id = globals + func_tys.len() as u64 + consts.len() as u64;
            }
            (Some(12), c) if in_func => {
                fn_codes.push(c);
                if c == 2 && ops.len() >= 3 {
                    binops.push(ops[2]);
                }
                let value_producing = match c {
                    10 | 11 | 12 | 44 => false,
                    34 => {
                        let f = inst_id.wrapping_sub(ops[3]);
                        if let Some(name) = func_names.get(&f) {
                            let base = globals + func_tys.len() as u64;
                            let op_id = inst_id.wrapping_sub(ops[4]);
                            let op_val = op_id
                                .checked_sub(base)
                                .and_then(|k| consts.get(k as usize))
                                .and_then(|&v| v)
                                .unwrap_or(-1);
                            calls.push((name.clone(), op_val));
                        }
                        let fty = ops[2] as usize;
                        types.get(fty).and_then(|(_, fops)| fops.get(1)).copied() != void_ty
                    }
                    2 | 3 | 16 | 20 | 26 | 28 | 29 | 38 | 43 | 46 => true,
                    _ => false,
                };
                if value_producing {
                    inst_id += 1;
                }
            }
            _ => {}
        });
        (calls, fn_codes, binops)
    }

    #[test]
    fn mov_and_cndmask_use_bitwise_sign_modifiers() {
        // 1. Standalone v_mov_b32_e64 v4, -|v0| (VOP3 op 0x181, abs=1, neg=1, src0=v0).
        let mov_body = [0xD581_0104u32, 0x2000_0100];
        let mov_decoded = crate::gfx10::decode(
            &mov_body
                .iter()
                .chain(&[0xBF81_0000])
                .flat_map(|w| w.to_le_bytes())
                .collect::<Vec<_>>(),
        )
        .expect("decode mov");
        assert_eq!(mov_decoded[0].name(), Some("v_mov_b32"));
        let mov_dxil = lower_cs(&mov_body);
        let (mov_calls, _mov_codes, mov_binops) = inspect_dxil(&mov_dxil);
        assert!(
            !mov_calls.iter().any(|(n, op)| n == "dx.op.unary.f32" && *op == 6),
            "v_mov_b32 abs must use bitwise And, not dx.op.unary.f32 FAbs: {mov_calls:?}"
        );
        // DXIL BinOp codes: And = 10, Xor = 12.
        assert!(
            mov_binops.contains(&10) && mov_binops.contains(&12),
            "expected bitwise And (10) and Xor (12) in v_mov_b32 -|v0|, got {mov_binops:?}"
        );

        // 2. Standalone v_cndmask_b32_e64 v4, -v0, |v1|, vcc_lo with lane-dependent v_cmp_lt_u32
        //    (v1 = v0 ^ 1 so both select operands are dynamic and distinct).
        let cnd_body = [
            0x3A02_0081u32, // v_xor_b32_e32 v1, 1, v0
            0x7D82_0080,    // v_cmp_lt_u32_e32 vcc_lo, 0, v0 (lane-dependent)
            0xD501_0204,
            0x21AA_0300, // v_cndmask_b32_e64 v4, -v0, |v1|, vcc_lo (abs=0b10, neg=0b01, src0=v0, src1=v1, src2=vcc_lo=106)
        ];
        let cnd_decoded = crate::gfx10::decode(
            &cnd_body
                .iter()
                .chain(&[0xBF81_0000])
                .flat_map(|w| w.to_le_bytes())
                .collect::<Vec<_>>(),
        )
        .expect("decode cndmask");
        assert_eq!(cnd_decoded[0].name(), Some("v_xor_b32"));
        assert_eq!(cnd_decoded[1].name(), Some("v_cmp_lt_u32"));
        assert_eq!(cnd_decoded[2].name(), Some("v_cndmask_b32"));
        let cnd_dxil = lower_cs(&cnd_body);
        let (cnd_calls, cnd_codes, cnd_binops) = inspect_dxil(&cnd_dxil);
        assert!(
            !cnd_calls.iter().any(|(n, op)| n == "dx.op.unary.f32" && *op == 6),
            "v_cndmask_b32 abs must use bitwise And, not dx.op.unary.f32 FAbs: {cnd_calls:?}"
        );
        assert!(
            cnd_codes.contains(&29),
            "expected live Select (29) for lane-dependent v_cndmask_b32, got {cnd_codes:?}"
        );
        // Two Xor (12) ops: v_xor_b32 v1, 1, v0 and `-v0` sign flip; plus And (10) for `|v1|`.
        assert!(
            cnd_binops.contains(&10) && cnd_binops.iter().filter(|&&op| op == 12).count() >= 2,
            "expected bitwise And (10) on src1 and Xor (12) on src0 in v_cndmask_b32, got {cnd_binops:?}"
        );
    }

    #[test]
    fn cvt_rpi_floors_exact_half_sum() {
        // v_cvt_rpi_i32_f32_e32 v4, v0
        let dxil = lower_cs(&[0x7E08_1900]);
        let (calls, codes, binops) = inspect_dxil(&dxil);
        // Must emit Round_ni (floor, unary op 27), FSub (binop 1), FAdd (binop 0), FCmp (code 28), Select (code 29).
        assert!(
            calls.iter().any(|(n, op)| n == "dx.op.unary.f32" && *op == 27),
            "expected Round_ni (27) floor in v_cvt_rpi_i32_f32: {calls:?}"
        );
        assert!(
            binops.contains(&1) && binops.contains(&0),
            "expected FSub (1) and FAdd (0) in exact floor(x + 0.5): {binops:?}"
        );
        assert!(
            codes.contains(&28) && codes.contains(&29),
            "expected FCmp (28) and Select (29) in exact floor(x + 0.5): {codes:?}"
        );

        // Verify the lowered formula on the exact f32 edge cases where `(x + 0.5).floor()` fails.
        let rpi = |a: f32| -> f32 {
            let down = a.floor();
            let frac = a - down;
            if frac >= 0.5 { down + 1.0 } else { down }
        };
        assert_eq!(rpi(f32::from_bits(0x3eff_ffff)), 0.0); // 0.49999997 -> 0, not 1
        assert_eq!(rpi(0.5), 1.0);
        assert_eq!(rpi(-0.5), 0.0);
        assert_eq!(rpi(f32::from_bits(0xbf00_0001)), -1.0); // -0.50000006 -> -1
        assert_eq!(rpi(8_388_609.0), 8_388_609.0); // 2^23 + 1 unchanged
        assert_eq!(rpi(-8_388_609.0), -8_388_609.0);
        assert_eq!(rpi(-0.0), 0.0);
        assert!(rpi(f32::NAN).is_nan());
        assert_eq!(rpi(f32::INFINITY), f32::INFINITY);
        assert_eq!(rpi(f32::NEG_INFINITY), f32::NEG_INFINITY);
    }

    #[test]
    fn image_get_lod_on_array_texture_reads_only_spatial_coords() {
        // Pixel shader issuing image_get_lod (op 0x60) with dim=5 (2D_ARRAY) and
        // spatial coordinates in v[6:7] while v8 (the unused array-slice slot) is
        // never written. Both decoding and lowering must read only the 2 spatial VGPRs.
        let sample_2d_array = [
            0x3C << 26 | (0x20u32 & 0xFF) << 18 | 1 << 8 | 5 << 3,
            (16 >> 2) << 21 | (8 >> 2) << 16 | 10 << 8 | 2, // vdata=v10, vaddr=v[2:4]
        ];
        let get_lod_2d_array = [
            0x3C << 26 | (0x60u32 & 0xFF) << 18 | 3 << 8 | 5 << 3,
            (16 >> 2) << 21 | (8 >> 2) << 16 | 11 << 8 | 6, // vdata=v[11:12], vaddr=v[6:7] (v8 unwritten!)
        ];
        let words = [
            0xBE84_0300u32, // s_mov_b32 s4, s0
            0xBE85_0380,    // s_mov_b32 s5, 0
            0xBE86_0301,    // s_mov_b32 s6, s1
            0xBE87_0380,    // s_mov_b32 s7, 0
            0xF40C_0202,
            0xFA00_0000, // s_load_dwordx8 s[8:15], s[4:5], 0
            0xF408_0403,
            0xFA00_0000, // s_load_dwordx4 s[16:19], s[6:7], 0
            0x7E04_0300, // v_mov_b32 v2, v0
            0x7E06_0301, // v_mov_b32 v3, v1
            0x7E08_0280, // v_mov_b32 v4, 0 (array slice for image_sample)
            0x7E0C_0300, // v_mov_b32 v6, v0 (spatial u for image_get_lod)
            0x7E0E_0301, // v_mov_b32 v7, v1 (spatial v for image_get_lod; v8 intentionally unwritten)
            sample_2d_array[0],
            sample_2d_array[1],
            get_lod_2d_array[0],
            get_lod_2d_array[1],
            // exp mrt0 v10, v11, v12, v10 done vm
            0x3E << 26 | 1 << 12 | 1 << 11 | 0xF,
            0x0A0C_0B0A,
            0xBF81_0000, // s_endpgm
        ];
        let native = NativeProgram {
            stage: HwStage::Ps,
            wave64: false,
            vgprs: 16,
            layout: vec![root(0, 0), root(1, 1)],
            used: vec![
                range(ResourceType::Srv, 0, 8, 0, 0),
                range(ResourceType::Sampler, 0, 4, 1, 1),
            ],
            io: StageIo::Ps {
                cb_shader_mask: 0xf,
                inputs: Vec::new(),
                input_addr: 1 << 1, // PERSP_CENTER_ENA: v0, v1
                db_shader_control: 0x10,
                patches: Vec::new(),
            },
            code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
        };
        let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
        let st = structure::structure(&p).expect("structure");
        let res = resource::track(&p, &native.layout, native.stage, Some(&st)).expect("track");
        let stage_io = io::raise(&p, &native).expect("io::raise");
        let outputs = vec![SigElement {
            name: "SV_Target".into(),
            index: 0,
            kind: 16,
            comp: 9,
            interp: 0,
            row: Some(0),
            col: 0,
            cols: 4,
            usage: 0,
            half: false,
        }];
        let lowered = super::lower(&super::Parts {
            native: &native,
            p: &p,
            st: &st,
            io: &stage_io,
            res: &res,
            inputs: Vec::new(),
            outputs,
            prims: Vec::new(),
            mesh_stride: 0,
        })
        .expect("image_get_lod on Texture2DArray must lower without reading slice VGPR");
        let (calls, _, _) = inspect_dxil(&lowered.dxil);
        assert_eq!(
            calls
                .iter()
                .filter(|(n, op)| n == "dx.op.calculateLOD.f32" && *op == 81)
                .count(),
            2,
            "expected clamped + unclamped dx.op.calculateLOD.f32 calls: {calls:?}"
        );
    }
}

#[cfg(test)]
mod active_butterfly_tests {
    use crate::native::{
        ComputeIo, HwStage, NativeProgram, ResourceType, RootParam, RootType, StageIo, Usage,
        UsedResource, VsOutput,
    };
    use crate::{io, ir, resource, structure};

    const S_ENDPGM: u32 = 0xBF81_0000;

    fn vop2_dpp(op: u32, vdst: u8, vsrc1: u8, vsrc0: u8, ctrl: u16, extra: u32) -> [u32; 2] {
        [
            (op << 25) | (u32::from(vdst) << 17) | (u32::from(vsrc1) << 9) | 0xFA,
            (0xF << 28)
                | (0xF << 24)
                | (1 << 19)
                | extra
                | (u32::from(ctrl) << 8)
                | u32::from(vsrc0),
        ]
    }

    fn vop2(op: u32, vdst: u8, vsrc1: u8, src0: u32) -> u32 {
        (op << 25) | (u32::from(vdst) << 17) | (u32::from(vsrc1) << 9) | (src0 & 0x1FF)
    }

    fn vop3_permlanex16(vdst: u8, vsrc0: u8, s1: u32, s2: u32) -> [u32; 2] {
        [
            (0x35 << 26) | (0x378 << 16) | u32::from(vdst),
            ((s2 & 0x1FF) << 18) | ((s1 & 0x1FF) << 9) | (256 + u32::from(vsrc0)),
        ]
    }

    fn vop3_readlane(sdst: u8, vsrc0: u8, lane: u8) -> [u32; 2] {
        [
            (0x35 << 26) | (0x360 << 16) | u32::from(sdst),
            ((128 + u32::from(lane)) << 9) | (256 + u32::from(vsrc0)),
        ]
    }

    fn ds_swizzle(vdst: u8, vaddr: u8, offset: u16) -> [u32; 2] {
        [
            (0x36 << 26) | (0x035 << 18) | u32::from(offset),
            (u32::from(vdst) << 24) | u32::from(vaddr),
        ]
    }

    fn s_mov_lit(sdst: u8, lit: u32) -> [u32; 2] {
        [0xBE80_03FF | (u32::from(sdst) << 16), lit]
    }

    fn sop2(op: u32, sdst: u8, ssrc0: u8, ssrc1: u8) -> u32 {
        (0x2 << 30)
            | (op << 23)
            | (u32::from(sdst) << 16)
            | (u32::from(ssrc1) << 8)
            | u32::from(ssrc0)
    }

    fn uav_load(vdata: u8, offset: u16) -> [u32; 2] {
        // buffer_load_dword v<vdata>, off, s[8:11], 0 offset:<offset>
        [
            0xE030_0000 | u32::from(offset & 0xFFF),
            0x8002_0000 | (u32::from(vdata) << 8),
        ]
    }

    fn uav_store(vdata: u8, offset: u16) -> [u32; 2] {
        // buffer_store_dword v<vdata>, off, s[8:11], 0 offset:<offset>
        [
            0xE070_0000 | u32::from(offset & 0xFFF),
            0x8002_0000 | (u32::from(vdata) << 8),
        ]
    }

    fn dpp_permlane_32(op: u32, extra_dpp: u32) -> Vec<u32> {
        let mut w = Vec::new();
        // row_xmask:1, 2, 4, 8 across v0 -> v1 -> v2 -> v3 -> v4
        w.extend_from_slice(&vop2_dpp(op, 1, 0, 0, 0x161, extra_dpp));
        w.extend_from_slice(&vop2_dpp(op, 2, 1, 1, 0x162, 0));
        w.extend_from_slice(&vop2_dpp(op, 3, 2, 2, 0x164, 0));
        w.extend_from_slice(&vop2_dpp(op, 4, 3, 3, 0x168, 0));
        // Load identity row-exchange selectors into s12/s13, then v_permlanex16_b32
        w.extend_from_slice(&s_mov_lit(12, 0x7654_3210));
        w.extend_from_slice(&s_mov_lit(13, 0xFEDC_BA98));
        w.extend_from_slice(&vop3_permlanex16(5, 4, 12, 13));
        w.push(vop2(op, 6, 4, 256 + 5));
        w
    }

    fn swizzle_or_32(start: u8) -> Vec<u32> {
        let mut w = Vec::new();
        // xor 1, 2, 4, 8, 16 via ds_swizzle_b32 + v_or_b32 (op 0x1c)
        let mut cur = start;
        for (step, xor) in [1u16, 2, 4, 8, 16].into_iter().enumerate() {
            let tmp = start + 1 + (step as u8) * 2;
            let nxt = tmp + 1;
            let off = (xor << 10) | 0x1F;
            w.extend_from_slice(&ds_swizzle(tmp, cur, off));
            w.push(vop2(0x1c, nxt, cur, 256 + u32::from(tmp)));
            cur = nxt;
        }
        w // result in v<start + 10>
    }

    fn try_lower_cs_uav(
        body: &[u32],
        threads: [u32; 3],
        wave64: bool,
    ) -> Result<super::Lowered, crate::ShaderError> {
        let mut words = vec![
            0xBE85_0380u32, // s_mov_b32 s5, 0
            0xBE84_0300,    // s_mov_b32 s4, s0
            0xF408_0202,
            0xFA00_0000, // s_load_dwordx4 s[8:11], s[4:5], 0
        ];
        words.extend_from_slice(body);
        words.push(S_ENDPGM);
        let native = NativeProgram {
            stage: HwStage::Cs,
            wave64,
            vgprs: 16,
            layout: vec![RootParam {
                root: RootType::Table,
                table_offset_dwords: 0,
                sgprs: 1,
                base_register: 0,
                user_data: 0,
                slot: 0,
            }],
            used: vec![UsedResource {
                kind: ResourceType::Uav,
                root: RootType::Table,
                table_offset_dwords: 0,
                lower_bound: 0,
                stride: 0,
                dwords: 4,
                user_data: 0,
                slot: 0,
            }],
            io: StageIo::Cs(ComputeIo { rsrc2: 2, threads }),
            code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
        };
        let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
        let st = structure::structure(&p).expect("structure");
        let res = resource::track(&p, &native.layout, native.stage, Some(&st)).expect("track");
        let stage_io = io::raise(&p, &native).expect("io::raise");
        super::lower(&super::Parts {
            native: &native,
            p: &p,
            st: &st,
            io: &stage_io,
            res: &res,
            inputs: Vec::new(),
            outputs: Vec::new(),
            prims: Vec::new(),
            mesh_stride: 0,
        })
    }

    fn lower_cs_uav(body: &[u32], threads: [u32; 3], wave64: bool) -> super::Lowered {
        try_lower_cs_uav(body, threads, wave64).expect("lower")
    }

    fn call_count(dxil: &[u8], target: &str) -> usize {
        let mut globals = 0u64;
        let mut funcs = 0u64;
        let mut types: Vec<(u64, Vec<u64>)> = Vec::new();
        let mut void_ty = None;
        let mut consts = 0u64;
        let mut target_fn = None;
        let mut in_func = false;
        let mut inst_id = 0u64;
        let mut count = 0usize;
        super::dxil_records(dxil, |blk, rc, ops| match (blk, rc) {
            (Some(8), 7) => globals += 1,
            (Some(8), 8) => funcs += 1,
            (Some(17), 1 | 19) => {}
            (Some(17), c) => {
                if c == 2 {
                    void_ty = Some(types.len() as u64);
                }
                types.push((c, ops.to_vec()));
            }
            (Some(11), 2 | 3 | 4 | 6 | 7) => consts += 1,
            (Some(14), 1) => {
                let name: String = ops[1..].iter().map(|&c| c as u8 as char).collect();
                if name == target {
                    target_fn = Some(ops[0]);
                }
            }
            (Some(12), 1) => {
                in_func = true;
                inst_id = globals + funcs + consts;
            }
            (Some(12), c) if in_func => {
                let produces = match c {
                    10 | 11 | 12 | 44 => false,
                    34 => {
                        if Some(inst_id - ops[3]) == target_fn {
                            count += 1;
                        }
                        let fty = ops[2] as usize;
                        types.get(fty).and_then(|(_, fops)| fops.get(1)).copied() != void_ty
                    }
                    2 | 3 | 16 | 20 | 26 | 28 | 29 | 38 | 43 | 46 => true,
                    _ => false,
                };
                if produces {
                    inst_id += 1;
                }
            }
            _ => {}
        });
        count
    }

    #[test]
    fn lifts_unwrapped_dpp_permlanex16_and_ds_swizzle_butterflies() {
        // 1. 32-lane v_add_nc_u32 DPP + v_permlanex16_b32 -> 1 waveActiveOp.i32, 0 waveReadLaneAt
        let mut add = dpp_permlane_32(0x25, 0);
        add.extend_from_slice(&uav_store(6, 0));
        let r = lower_cs_uav(&add, [32, 1, 1], false);
        assert_eq!(call_count(&r.dxil, "dx.op.waveActiveOp.i32"), 1);
        assert_eq!(call_count(&r.dxil, "dx.op.waveReadLaneAt.i32"), 0);
        assert_eq!(call_count(&r.dxil, "dx.op.barrier"), 0);

        // 2. 32-lane v_or_b32 + ds_swizzle_b32 -> 1 waveActiveBit.i32, 0 waveReadLaneAt
        let mut or = swizzle_or_32(0);
        or.extend_from_slice(&uav_store(10, 0));
        let r = lower_cs_uav(&or, [32, 1, 1], false);
        assert_eq!(call_count(&r.dxil, "dx.op.waveActiveBit.i32"), 1);
        assert_eq!(call_count(&r.dxil, "dx.op.waveReadLaneAt.i32"), 0);
        assert_eq!(call_count(&r.dxil, "dx.op.barrier"), 0);

        // 3. 32-lane v_min_u32 (op 0x13) DPP + v_permlanex16_b32 -> 1 waveActiveOp.i32, 0 waveReadLaneAt
        let mut minu = dpp_permlane_32(0x13, 0);
        minu.extend_from_slice(&uav_store(6, 0));
        let r = lower_cs_uav(&minu, [32, 1, 1], false);
        assert_eq!(call_count(&r.dxil, "dx.op.waveActiveOp.i32"), 1);
        assert_eq!(call_count(&r.dxil, "dx.op.waveReadLaneAt.i32"), 0);
    }

    #[test]
    fn skips_float_and_modified_butterflies() {
        // Floating-point butterflies (v_add_f32, v_min_f32, v_max_f32) must NOT lift
        for op in [0x03u32, 0x0f, 0x10] {
            let mut fp = dpp_permlane_32(op, 0);
            fp.extend_from_slice(&uav_store(6, 0));
            let r = lower_cs_uav(&fp, [32, 1, 1], false);
            assert_eq!(
                call_count(&r.dxil, "dx.op.waveActiveOp.f32"),
                0,
                "float op 0x{op:x} must not lift"
            );
            assert!(call_count(&r.dxil, "dx.op.waveReadLaneAt.i32") > 0);
        }

        // Integer butterfly with VOP3 clamp modifier on final v_add_nc_u32 must NOT lift
        // (ordinary lowering rejects integer output modifiers instead of silently dropping clamp).
        let mut clamped = dpp_permlane_32(0x25, 0);
        clamped.pop();
        // VOP3 v_add_nc_u32 v6, v5, v4 clamp (op 0x125, clamp bit 15)
        clamped.push((0x35 << 26) | (0x125 << 16) | (1 << 15) | 6);
        clamped.push(((256 + 4) << 9) | (256 + 5));
        clamped.extend_from_slice(&uav_store(6, 0));
        assert!(
            try_lower_cs_uav(&clamped, [32, 1, 1], false).is_err(),
            "clamped v_add_nc_u32 must not lift and drop its clamp modifier"
        );
    }

    #[test]
    fn skips_wave_divergent_exchange_in_128_thread_group() {
        // 128-thread Wave64 CS under 2x32: a wave-dependent scalar branch around a full
        // 64-lane butterfly must NOT schedule a `full64` `exchange_halves` lift (only the
        // barrier-free intra-wave 32-lane per-half reduction is eligible).
        let mut inner = dpp_permlane_32(0x25, 0);
        inner.extend_from_slice(&vop3_readlane(14, 6, 0));
        inner.extend_from_slice(&vop3_readlane(15, 6, 32));
        inner.push(sop2(0x00, 16, 14, 15)); // s_add_u32 s16, s14, s15
        inner.push(0x7E0E_0210); // v_mov_b32 v7, s16
        inner.extend_from_slice(&uav_store(7, 0));
        let skip_words = inner.len() as u16;

        let mut words = vec![
            0xBE85_0380u32, // s_mov_b32 s5, 0
            0xBE84_0300,    // s_mov_b32 s4, s0
            0xF408_0202,
            0xFA00_0000, // s_load_dwordx4 s[8:11], s[4:5], 0
            // v_readfirstlane_b32 s17, v0
            0x7E00_0000 | (17 << 17) | (2 << 9) | 256,
            // s_cmp_eq_u32 s17, 0
            0xBF06_8011,
            // s_cbranch_scc0 +skip_words
            0xBF84_0000 | u32::from(skip_words),
        ];
        words.extend_from_slice(&inner);
        words.push(S_ENDPGM);
        let native = NativeProgram {
            stage: HwStage::Cs,
            wave64: true,
            vgprs: 16,
            layout: vec![RootParam {
                root: RootType::Table,
                table_offset_dwords: 0,
                sgprs: 1,
                base_register: 0,
                user_data: 0,
                slot: 0,
            }],
            used: vec![UsedResource {
                kind: ResourceType::Uav,
                root: RootType::Table,
                table_offset_dwords: 0,
                lower_bound: 0,
                stride: 0,
                dwords: 4,
                user_data: 0,
                slot: 0,
            }],
            io: StageIo::Cs(ComputeIo {
                rsrc2: 2,
                threads: [128, 1, 1],
            }),
            code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
        };
        let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
        let st = structure::structure(&p).expect("structure");
        let res = resource::track(&p, &native.layout, native.stage, Some(&st)).expect("track");
        let stage_io = io::raise(&p, &native).expect("io::raise");
        let parts = super::Parts {
            native: &native,
            p: &p,
            st: &st,
            io: &stage_io,
            res: &res,
            inputs: Vec::new(),
            outputs: Vec::new(),
            prims: Vec::new(),
            mesh_stride: 0,
        };
        super::with_forced_wave32(|| {
            let bad = std::collections::HashMap::new();
            let ask = std::collections::HashSet::new();
            let together = std::collections::HashSet::new();
            let wavewise = std::collections::HashSet::new();
            let mut l = super::Lower::new(&parts, &bad, &ask, &together, &wavewise);
            l.find_active_reds();
            assert!(
                !l.active_reds.values().any(|&(_, a)| matches!(
                    a,
                    crate::emit::wave::ActiveAction::Reduce(red) if red.full64
                )),
                "full 64-lane fold inside wave-dependent scalar branch must NOT lift to exchange_halves"
            );
            assert!(
                l.active_reds.values().any(|&(_, a)| matches!(
                    a,
                    crate::emit::wave::ActiveAction::Reduce(red) if !red.full64
                )),
                "barrier-free intra-wave 32-lane per-half reduction remains eligible"
            );
        });
    }

    #[test]
    fn ds_swizzle_accepts_rdna2_quad_range_and_rejects_rotate_and_gds() {
        // RDNA2 quad-permute mode covers 0x8000..=0xBFFF (bits 13:8 ignored): 0x81E4 is
        // identity just like 0x80E4, and 0x81B1 is quad_perm:[1,0,3,2] just like 0x80B1.
        let mut id_quad = Vec::new();
        id_quad.extend_from_slice(&ds_swizzle(1, 0, 0x81E4));
        id_quad.extend_from_slice(&uav_store(1, 0));
        let r_id = lower_cs_uav(&id_quad, [32, 1, 1], false);
        assert_eq!(call_count(&r_id.dxil, "dx.op.waveReadLaneAt.i32"), 1);

        // Butterfly using 0x81B1 (quad_perm:[1,0,3,2] with bit 8 set) + XOR 2, 4, 8, 16 lifts!
        let mut quad_bf = Vec::new();
        let mut cur = 0u8;
        for (step, off) in [
            0x81B1u16,
            (2u16 << 10) | 0x1F,
            (4u16 << 10) | 0x1F,
            (8u16 << 10) | 0x1F,
            (16u16 << 10) | 0x1F,
        ]
        .into_iter()
        .enumerate()
        {
            let tmp = 1 + (step as u8) * 2;
            let nxt = tmp + 1;
            quad_bf.extend_from_slice(&ds_swizzle(tmp, cur, off));
            quad_bf.push(vop2(0x1c, nxt, cur, 256 + u32::from(tmp)));
            cur = nxt;
        }
        quad_bf.extend_from_slice(&uav_store(10, 0));
        let r_q = lower_cs_uav(&quad_bf, [32, 1, 1], false);
        assert_eq!(call_count(&r_q.dxil, "dx.op.waveActiveBit.i32"), 1);
        assert_eq!(call_count(&r_q.dxil, "dx.op.waveReadLaneAt.i32"), 0);

        // XOR 2, 4, 8, 16 followed by rotate-by-zero (0xC000) must NOT be treated as
        // quad_perm:[0,0,0,0] or lifted to waveActiveBit, and ordinary lowering rejects 0xC000.
        let mut rot = Vec::new();
        let mut cur = 0u8;
        for (step, off) in [
            (2u16 << 10) | 0x1F,
            (4u16 << 10) | 0x1F,
            (8u16 << 10) | 0x1F,
            (16u16 << 10) | 0x1F,
            0xC000, // rotate-by-0 (NOT quad_perm!)
        ]
        .into_iter()
        .enumerate()
        {
            let tmp = 1 + (step as u8) * 2;
            let nxt = tmp + 1;
            rot.extend_from_slice(&ds_swizzle(tmp, cur, off));
            rot.push(vop2(0x1c, nxt, cur, 256 + u32::from(tmp)));
            cur = nxt;
        }
        rot.extend_from_slice(&uav_store(10, 0));
        assert!(
            try_lower_cs_uav(&rot, [32, 1, 1], false).is_err(),
            "rotate-mode ds_swizzle_b32 (0xC000) must not lift or mislower as quad_perm"
        );

        // GDS ds_swizzle_b32 (bit 17 set in word 0) must still be rejected as GDS.
        let mut gds = swizzle_or_32(0);
        gds[0] |= 1 << 17; // set gds bit on first ds_swizzle_b32
        gds.extend_from_slice(&uav_store(10, 0));
        assert!(
            try_lower_cs_uav(&gds, [32, 1, 1], false).is_err(),
            "ds_swizzle_b32 with GDS flag must not lift or bypass GDS rejection"
        );
    }

    #[test]
    fn defers_missing_src_when_lifted_dst_is_overwritten() {
        // Unsupported pure instruction `v_sad_u8 v0, v0, v0, v0` (VOP3 op 0x15a) feeds a
        // 32-lane butterfly whose destination `v6` is immediately overwritten before use.
        // Deferred `Val::Missing` must let the shader translate instead of aborting.
        let mut body = vec![
            (0x35 << 26) | (0x15a << 16), // v_sad_u8 v0, ...
            (256 << 18) | (256 << 9) | 256,
        ];
        body.extend_from_slice(&dpp_permlane_32(0x25, 0));
        // Overwrite v6 unconditionally with constant 42 (v_mov_b32 v6, 42 -> inline 170)
        body.push(0x7E0C_02AA);
        body.extend_from_slice(&uav_store(6, 0));
        let r = lower_cs_uav(&body, [32, 1, 1], false);
        assert_eq!(call_count(&r.dxil, "dx.op.waveActiveOp.i32"), 0);
        assert_eq!(call_count(&r.dxil, "dx.op.waveReadLaneAt.i32"), 0);
    }

    #[test]
    fn skips_divergent_block() {
        let butterfly = dpp_permlane_32(0x25, 0);
        let store = uav_store(6, 0);
        let inner_words = (butterfly.len() + store.len()) as u16;
        let mut body = vec![
            // v_cmp_lt_u32 vcc_lo, v0, 16 (VOPC op 0xC1: 0x7C00_0000 | (0xC1<<17) | (vsrc1<<9) | src0)
            // Encode: v_cmp_gt_u32 vcc_lo, 16 (inline 144), v0 -> VOPC op 0xC4
            0x7C00_0000 | (0xC4 << 17) | 144,
            // s_and_saveexec_b32 s14, vcc_lo (SOP1 op 0x3C: 0xBE80_0000 | (14<<16) | (0x3C<<8) | 0x6A)
            0xBE80_0000 | (14 << 16) | (0x3C << 8) | 0x6A,
            // s_cbranch_execz +inner_words (SOPP op 8: 0xBF88_0000 | rel)
            0xBF88_0000 | u32::from(inner_words),
        ];
        body.extend_from_slice(&butterfly);
        body.extend_from_slice(&store);
        // s_mov_b32 exec_lo, s14 (SOP1 op 3: 0xBE80_0300 | (0x7E<<16) | 14)
        body.push(0xBE80_0300 | (0x7E << 16) | 14);
        let r = lower_cs_uav(&body, [32, 1, 1], false);
        assert_eq!(call_count(&r.dxil, "dx.op.waveActiveOp.i32"), 0);
        assert!(call_count(&r.dxil, "dx.op.waveReadLaneAt.i32") > 0);
    }

    #[test]
    fn preserves_live_intermediate_while_lifting_terminal() {
        // Store BOTH intermediate v2 (after row_xmask:1,2) and final v6 (32-lane sum).
        let mut body = dpp_permlane_32(0x25, 0);
        body.extend_from_slice(&uav_store(2, 0));
        body.extend_from_slice(&uav_store(6, 4));
        let r = lower_cs_uav(&body, [32, 1, 1], false);
        assert_eq!(call_count(&r.dxil, "dx.op.waveActiveOp.i32"), 1);
        assert_eq!(
            call_count(&r.dxil, "dx.op.waveReadLaneAt.i32"),
            2,
            "only the 2 DPP steps feeding live intermediate v2 should remain"
        );
    }

    #[test]
    fn wave64_per_half_and_full_64_lane_reductions() {
        // 1. Per-half 32-lane reduction in Wave64 CS (threads=[64,1,1]) from a buffer
        //    load into v1 (never touching thread ID `v0`, so `wave_base` is not emitted):
        let mut per_half = Vec::new();
        per_half.extend_from_slice(&uav_load(1, 0));
        per_half.extend_from_slice(&swizzle_or_32(1));
        per_half.extend_from_slice(&uav_store(11, 4));

        // Under wave64-as-2x32: lifts to 1 waveActiveBit.i32 with ZERO barriers and ZERO shuffles!
        let r32 = super::with_forced_wave32(|| lower_cs_uav(&per_half, [64, 1, 1], true));
        assert_eq!(call_count(&r32.dxil, "dx.op.waveActiveBit.i32"), 1);
        assert_eq!(call_count(&r32.dxil, "dx.op.waveReadLaneAt.i32"), 0);
        assert_eq!(call_count(&r32.dxil, "dx.op.barrier"), 0);

        // Under native Wave64: must NOT lift a per-half 32-lane reduction (would fold all 64 lanes)!
        let r64 = lower_cs_uav(&per_half, [64, 1, 1], true);
        assert_eq!(call_count(&r64.dxil, "dx.op.waveActiveBit.i32"), 0);
        assert!(call_count(&r64.dxil, "dx.op.waveReadLaneAt.i32") > 0);

        // 2. Full 64-lane reduction (per-half 32-lane + v_readlane_b32 0 & 32 + s_add_u32),
        //    followed by a live identity op `v_or_b32 v8, 0, v7` and a live `v_readlane_b32 s17, v7, 0`
        //    that must both reuse `v7` without adding a second `exchange_halves` or LDS lane-read barriers.
        let mut full64 = dpp_permlane_32(0x25, 0);
        full64.extend_from_slice(&vop3_readlane(14, 6, 0));
        full64.extend_from_slice(&vop3_readlane(15, 6, 32));
        full64.push(sop2(0x00, 16, 14, 15)); // s_add_u32 s16, s14, s15
        full64.push(0x7E0E_0210); // v_mov_b32 v7, s16
        full64.extend_from_slice(&uav_store(7, 0));
        full64.push(vop2(0x1c, 8, 7, 128)); // v_or_b32 v8, 0 (inline 128), v7
        full64.extend_from_slice(&uav_store(8, 4));
        full64.extend_from_slice(&vop3_readlane(17, 7, 0)); // v_readlane_b32 s17, v7, 0
        full64.push(0x7E12_0211); // v_mov_b32 v9, s17
        full64.extend_from_slice(&uav_store(9, 8));
        // Runtime lane selector `s4` on proven whole-wave uniform `v7` must also forward directly:
        full64.push((0x35 << 26) | (0x360 << 16) | 18); // v_readlane_b32 s18, v7, s4
        full64.push((4 << 9) | (256 + 7));
        full64.push(0x7E14_0212); // v_mov_b32 v10, s18
        full64.extend_from_slice(&uav_store(10, 12));

        // Under wave64-as-2x32: 1 waveActiveOp.i32, 0 waveReadLaneAt, and 3 barriers total
        // (1 entry `wave_base` barrier + 2 from one `exchange_halves`, vs 5+ if `v8`/`s17`/`s18` re-exchanged)
        let f32 = super::with_forced_wave32(|| lower_cs_uav(&full64, [64, 1, 1], true));
        assert_eq!(call_count(&f32.dxil, "dx.op.waveActiveOp.i32"), 1);
        assert_eq!(call_count(&f32.dxil, "dx.op.waveReadLaneAt.i32"), 0);
        assert_eq!(
            call_count(&f32.dxil, "dx.op.barrier"),
            3,
            "full 64-lane fold + identity v_or_b32 + const/runtime v_readlane_b32 on 2x32 must keep 3 barriers"
        );

        // Under native Wave64: 1 waveActiveOp.i32, 0 waveReadLaneAt, 0 barriers!
        let f64 = lower_cs_uav(&full64, [64, 1, 1], true);
        assert_eq!(call_count(&f64.dxil, "dx.op.waveActiveOp.i32"), 1);
        assert_eq!(call_count(&f64.dxil, "dx.op.waveReadLaneAt.i32"), 0);
        assert_eq!(call_count(&f64.dxil, "dx.op.barrier"), 0);
    }

    #[test]
    fn skips_partial_wave64_32_thread_group() {
        // Wave64 shader with only 32 threads: lanes 32..63 are inactive at entry, so
        // `v_mov_b32 v12, -1` does NOT overwrite lane 32 (which `v_writelane_b32` set to 0).
        // `v_readlane_b32 s14, v12, 32` reads 0 (making `v0 & s14 == 0`), whereas simulating
        // all 64 lanes as active would read -1 and wrongly lift the OR butterfly over `v0`.
        let mut body = vec![
            // v_writelane_b32 v12, 0 (inline 128), 32 (inline 160) (VOP3 op 0x361)
            (0x35 << 26) | (0x361 << 16) | 12,
            (160 << 9) | 128,
            // v_mov_b32 v12, -1 (inline 193)
            0x7E18_02C1,
        ];
        body.extend_from_slice(&vop3_readlane(14, 12, 32));
        // v_and_b32 v1, s14, v0 (VOP2 op 0x1b: src0=s14, vsrc1=v0, vdst=v1)
        body.push(vop2(0x1b, 1, 0, 14));
        body.extend_from_slice(&swizzle_or_32(1));
        body.extend_from_slice(&uav_store(11, 0));

        let r = super::with_forced_wave32(|| lower_cs_uav(&body, [32, 1, 1], true));
        assert_eq!(
            call_count(&r.dxil, "dx.op.waveActiveBit.i32"),
            0,
            "partial Wave64 (32-thread group) must not lift because lanes 32..63 are inactive"
        );
    }

    #[test]
    fn vertex_shader_does_not_lift_unwrapped_butterfly() {
        // Vertex shaders have neither proven full-wave entry EXEC (partial draws like 3
        // vertices leave inactive lanes) nor a declared host wave width, so unwrapped
        // butterflies must not be lifted to `WaveActiveSum`.
        let mut words = dpp_permlane_32(0x25, 0);
        // exp pos0 v6, v6, v6, v6 done (target=12, en=0xF, done=1)
        words.push(0xF800_08CF);
        words.push(0x0606_0606);
        words.push(S_ENDPGM);
        let native = NativeProgram {
            stage: HwStage::Vs,
            wave64: false,
            vgprs: 8,
            layout: Vec::new(),
            used: Vec::new(),
            io: StageIo::Vs {
                inputs: Vec::new(),
                outputs: vec![VsOutput {
                    usage: Usage::Other(0),
                    row: 0,
                    param: 0,
                    fp16: false,
                    pack2: false,
                }],
            },
            code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
        };
        let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
        let st = structure::structure(&p).expect("structure");
        let res = resource::track(&p, &native.layout, native.stage, Some(&st)).expect("track");
        let stage_io = io::raise(&p, &native).expect("io::raise");
        let out_sig = super::SigElement {
            name: "SV_Position".into(),
            index: 0,
            kind: 3,
            comp: 9,
            interp: 0,
            row: Some(0),
            col: 0,
            cols: 4,
            usage: 0,
            half: false,
        };
        assert!(
            super::lower(&super::Parts {
                native: &native,
                p: &p,
                st: &st,
                io: &stage_io,
                res: &res,
                inputs: Vec::new(),
                outputs: vec![out_sig],
                prims: Vec::new(),
                mesh_stride: 0,
            })
            .is_err(),
            "VS unwrapped butterfly must not lift without full-wave and width proof"
        );
    }
}

#[cfg(test)]
mod wave64_exchange_batching_tests {
    use super::image_lod_clamp_tests::call_opcodes;
    use crate::native::{ComputeIo, StageIo};
    use crate::{HwStage, NativeProgram, ResourceType, RootParam, RootType, UsedResource, io, ir, resource, structure};

    const S_ENDPGM: u32 = 0xBF81_0000;

    #[test]
    fn choose_exchange_width_respects_lds_cap_and_defaults() {
        // Default unbatched case stays at 1.
        assert_eq!(super::choose_exchange_width(0, 0, 1, 1), 1);
        assert_eq!(super::choose_exchange_width(1, 0, 1, 1), 1);
        // Normal headroom grants up to MAX_EXCHANGE_BATCH.
        assert_eq!(super::choose_exchange_width(2, 0, 1, 1), 2);
        assert_eq!(super::choose_exchange_width(3, 0, 1, 4), 3);
        assert_eq!(
            super::choose_exchange_width(12, 0, 1, 1),
            super::MAX_EXCHANGE_BATCH
        );
        // Tight LDS headroom shrinks width to fit within COMPUTE_GROUP_DWORDS (8192).
        // 4 waves => 8 dwords per batch slot; 25 dwords remaining => 3 slots fit (24 <= 25).
        assert_eq!(
            super::choose_exchange_width(8, super::COMPUTE_GROUP_DWORDS - 26, 1, 4),
            3
        );
        // Only 7 dwords remaining for 4 waves => falls back to serial width 1.
        assert_eq!(
            super::choose_exchange_width(4, super::COMPUTE_GROUP_DWORDS - 8, 1, 4),
            1
        );
        // Already at or above cap => falls back to 1 safely (no underflow).
        assert_eq!(
            super::choose_exchange_width(4, super::COMPUTE_GROUP_DWORDS, 1, 1),
            1
        );
    }

    /// Helper for wave64-as-2x32 exchange-batching tests: lowers a Wave64 CS
    /// with one UAV buffer (`s[8:11]`, loaded from `s0`), custom `lds_blocks`
    /// (`512B` each in `rsrc2`), and `threads`, returning `Lowered`.
    fn lower_wave64_batch_cs(body: &[u32], threads: [u32; 3], lds_blocks: u32) -> super::Lowered {
        try_lower_wave64_batch_cs(body, threads, lds_blocks).expect("lower")
    }

    fn try_lower_wave64_batch_cs(
        body: &[u32],
        threads: [u32; 3],
        lds_blocks: u32,
    ) -> Result<super::Lowered, crate::ShaderError> {
        let mut words = vec![
            0xBE85_0380u32, // s_mov_b32 s5, 0
            0xBE84_0300,    // s_mov_b32 s4, s0
            0xF408_0202,
            0xFA00_0000,    // s_load_dwordx4 s[8:11], s[4:5], 0
        ];
        words.extend_from_slice(body);
        words.push(S_ENDPGM);
        let rsrc2 = (lds_blocks << 15) | (1 << 1);
        let native = NativeProgram {
            stage: HwStage::Cs,
            wave64: true,
            vgprs: 24,
            layout: vec![RootParam {
                root: RootType::Table,
                table_offset_dwords: 0,
                sgprs: 1,
                base_register: 0,
                user_data: 0,
                slot: 0,
            }],
            used: vec![UsedResource {
                kind: ResourceType::Uav,
                root: RootType::Table,
                table_offset_dwords: 0,
                lower_bound: 0,
                stride: 0,
                dwords: 4,
                user_data: 0,
                slot: 0,
            }],
            io: StageIo::Cs(ComputeIo { rsrc2, threads }),
            code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
        };
        let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
        let st = structure::structure(&p).expect("structure");
        let res = resource::track(&p, &native.layout, native.stage, Some(&st)).expect("track");
        let stage_io = io::raise(&p, &native).expect("io::raise");
        super::with_forced_wave32(|| {
            super::lower(&super::Parts {
                native: &native,
                p: &p,
                st: &st,
                io: &stage_io,
                res: &res,
                inputs: Vec::new(),
                outputs: Vec::new(),
                prims: Vec::new(),
                mesh_stride: 0,
            })
        })
    }

    fn emit_vop3(op: u32, vdst: u32, src0: u32, src1: u32, src2: u32) -> [u32; 2] {
        [
            0xD400_0000 | (op << 16) | vdst,
            (src2 << 18) | (src1 << 9) | src0,
        ]
    }

    fn emit_vop2_dpp(op: u32, vdst: u32, vsrc1: u32, vsrc0: u32, ctrl: u32) -> [u32; 2] {
        [
            (op << 25) | (vdst << 17) | (vsrc1 << 9) | 250,
            (0xF << 28) | (0xF << 24) | (ctrl << 8) | vsrc0,
        ]
    }

    fn emit_vop1_dpp(op: u32, vdst: u32, vsrc0: u32, ctrl: u32) -> [u32; 2] {
        [
            0x7E00_0000 | (vdst << 17) | (op << 9) | 250,
            (0xF << 28) | (0xF << 24) | (ctrl << 8) | vsrc0,
        ]
    }

    fn emit_readlane(sdst: u32, vsrc: u32, lane_inline: u32) -> [u32; 2] {
        // VOP3 v_readlane_b32 (op 0x360)
        emit_vop3(0x360, sdst, 256 + vsrc, 128 + lane_inline, 0)
    }

    fn emit_permlanex16(vdst: u32, vsrc: u32) -> [u32; 2] {
        // VOP3 v_permlanex16_b32 (op 0x378), fi=0, bc=0, src1=0, src2=0
        emit_vop3(0x378, vdst, 256 + vsrc, 128, 128)
    }

    fn emit_buffer_store(vdata: u32, offset: u32) -> [u32; 2] {
        // MUBUF buffer_store_dword vdata, off, s[8:11], 0 offset:offset
        [0xE070_0000 | (offset & 0xFFF), (128 << 24) | (2 << 16) | (vdata << 8)]
    }

    /// Emits a full 64-lane reduction inside an open whole-wave section
    /// (`saved = s[6:7]`) for VOP2 opcode `vop2_op` (e.g. `0x25` add_nc_u32,
    /// `0x1c` or_b32, `0x16` max_u32) from `v_in` into `v_out`, using `v_tmp`.
    fn emit_wave64_reduce_32(
        out: &mut Vec<u32>,
        vop2_op: u32,
        v_in: u32,
        v_out: u32,
        v_tmp: u32,
    ) {
        // v_cndmask_b32 v_out, 0, v_in, s[6:7] (VOP3 op 0x101 = VOP2 0x01)
        out.extend_from_slice(&emit_vop3(0x101, v_out, 128, 256 + v_in, 6));
        for ctrl in [0x161u32, 0x162, 0x164, 0x168] {
            out.extend_from_slice(&emit_vop2_dpp(vop2_op, v_out, v_out, v_out, ctrl));
        }
        out.extend_from_slice(&emit_permlanex16(v_tmp, v_out));
        // v_<op> v_out, v_tmp, v_out
        out.push((vop2_op << 25) | (v_out << 17) | (v_out << 9) | (256 + v_tmp));
        // Cross-half combine via readlane 0 and 32
        out.extend_from_slice(&emit_readlane(12, v_out, 0));
        out.extend_from_slice(&emit_readlane(13, v_out, 32));
        // v_mov_b32 v_tmp, s13
        out.push(0x7E00_0200 | (v_tmp << 17) | 13);
        // v_<op> v_out, s12, v_tmp
        out.push((vop2_op << 25) | (v_out << 17) | (v_tmp << 9) | 12);
    }

    /// Decodes the element count of the address-space-3 (`lds`) `[N x i32]`
    /// global array from the emitted DXIL bitcode.
    fn lds_array_dwords(dxil: &[u8]) -> Option<u64> {
        let mut array_lens: std::collections::HashMap<u64, u64> = std::collections::HashMap::new();
        let mut type_id: u64 = 0;
        let mut lds_ty: Option<u64> = None;
        super::dxil_records(dxil, |blk, rc, ops| match (blk, rc) {
            (Some(17), 1 | 19) => {}
            (Some(17), 11) => {
                array_lens.insert(type_id, ops[0]);
                type_id += 1;
            }
            (Some(17), _) => {
                type_id += 1;
            }
            (Some(8), 7) => {
                let space = ops[1] >> 2;
                if space == 3 {
                    lds_ty = Some(ops[0]);
                }
            }
            _ => {}
        });
        lds_ty.and_then(|ty| array_lens.get(&ty).copied())
    }

    #[test]
    fn wave64_exchange_batching_reduces_multi_output_section_barriers() {
        let mut body = Vec::new();
        // Seed 3 distinct inputs derived from thread ID v0
        body.push((0x25 << 25) | (1 << 17) | 129); // v_add_nc_u32 v1, 1, v0
        body.push((0x25 << 25) | (2 << 17) | 130); // v_add_nc_u32 v2, 2, v0
        // s_or_saveexec_b64 s[6:7], -1 (SOP1 op 0x25, src=193)
        body.push(0xBE80_0000 | (6 << 16) | (0x25 << 8) | 193);
        // 3 independent whole-wave reductions in one section: AddU, Or, MaxU
        emit_wave64_reduce_32(&mut body, 0x25, 0, 3, 7); // AddU -> v3
        emit_wave64_reduce_32(&mut body, 0x1C, 1, 4, 7); // Or   -> v4
        emit_wave64_reduce_32(&mut body, 0x14, 2, 5, 7); // MaxU -> v5
        // s_mov_b64 exec, s[6:7] (SOP1 op 0x04, dst=126, src=6)
        body.push(0xBE80_0000 | (126 << 16) | (0x04 << 8) | 6);
        // Export all 3 outputs so all 3 are in `section_out`
        body.extend_from_slice(&emit_buffer_store(3, 0));
        body.extend_from_slice(&emit_buffer_store(4, 4));
        body.extend_from_slice(&emit_buffer_store(5, 8));

        // Normal LDS (0 blocks): 3 reductions share 1 batched exchange ->
        // 1 (wave_base) + 2 (batched exchange) = 3 barriers (down from 7).
        let batched = lower_wave64_batch_cs(&body, [64, 1, 1], 0);
        assert_eq!(batched.wave_size, Some(32));
        assert_eq!(
            call_opcodes(&batched.dxil, "dx.op.barrier").len(),
            3,
            "3-output wave::Section must emit 1 wave_base + 2 batched barriers (down from 7)"
        );
        assert_eq!(call_opcodes(&batched.dxil, "dx.op.waveActiveOp.i32").len(), 2);
        assert_eq!(call_opcodes(&batched.dxil, "dx.op.waveActiveBit.i32").len(), 1);
        assert_eq!(lds_array_dwords(&batched.dxil), Some(7));

        // Tight 32 KiB TGSM cap: 5 outputs with 16 waves (1024 threads) and
        // 63 LDS blocks (8,064 dwords + 1 halves = 8,065 fixed) leaves 127
        // dwords free; 32 dwords/slot => width shrinks from 5 to 3, emitting
        // 1 (wave_base) + 4 (2 chunks: 3 + 2) = 5 barriers while total TGSM
        // stays strictly within 8,192 dwords (8,064 + 96 + 1 = 8,161).
        let mut five = Vec::new();
        for r in 1..=4u32 {
            five.push((0x25 << 25) | (r << 17) | (128 + r));
        }
        five.push(0xBE80_0000 | (6 << 16) | (0x25 << 8) | 193);
        for k in 0..5u32 {
            emit_wave64_reduce_32(&mut five, 0x25, k, 5 + k, 12);
        }
        five.push(0xBE80_0000 | (126 << 16) | (0x04 << 8) | 6);
        for k in 0..5u32 {
            five.extend_from_slice(&emit_buffer_store(5 + k, k * 4));
        }
        let capped = lower_wave64_batch_cs(&five, [1024, 1, 1], 63);
        assert_eq!(
            call_opcodes(&capped.dxil, "dx.op.barrier").len(),
            5,
            "tight 32 KiB TGSM cap must shrink width to 3 (2 chunks => 1 + 4 = 5 barriers)"
        );
        let capped_lds = lds_array_dwords(&capped.dxil).expect("emitted DXIL must have LDS global");
        assert!(
            capped_lds <= u64::from(super::COMPUTE_GROUP_DWORDS),
            "total TGSM ({capped_lds} dwords) must not exceed 32 KiB cap ({})",
            super::COMPUTE_GROUP_DWORDS
        );
        assert_eq!(capped_lds, 8_161);
        assert!(matches!(
            try_lower_wave64_batch_cs(&five, [1024, 1, 1], 64),
            Err(crate::ShaderError::Unsupported { what: "compute group shared memory exceeds 32 KiB", .. })
        ));

        // Multi-chunk batching: 9 independent outputs exceed MAX_EXCHANGE_BATCH (8),
        // splitting cleanly into 2 chunks (8 + 1) => 1 (wave_base) + 4 = 5 barriers
        // (down from 19).
        let mut wide = Vec::new();
        for r in 1..=8u32 {
            wide.push((0x25 << 25) | (r << 17) | (128 + r));
        }
        wide.push(0xBE80_0000 | (6 << 16) | (0x25 << 8) | 193);
        for k in 0..9u32 {
            emit_wave64_reduce_32(&mut wide, 0x25, k, 9 + k, 18);
        }
        wide.push(0xBE80_0000 | (126 << 16) | (0x04 << 8) | 6);
        for k in 0..9u32 {
            wide.extend_from_slice(&emit_buffer_store(9 + k, k * 4));
        }
        let chunked = lower_wave64_batch_cs(&wide, [64, 1, 1], 0);
        assert_eq!(
            call_opcodes(&chunked.dxil, "dx.op.barrier").len(),
            5,
            "9-output section (> MAX_EXCHANGE_BATCH=8) must emit 1 wave_base + 4 barriers (2 chunks)"
        );
    }

    #[test]
    fn wave64_exchange_batching_flushes_before_dependent_masked_reduction() {
        let mut body = Vec::new();
        // v1 = v0 + 1
        body.push((0x25 << 25) | (1 << 17) | 129);
        // s_or_saveexec_b64 s[6:7], -1
        body.push(0xBE80_0000 | (6 << 16) | (0x25 << 8) | 193);
        // First reduction: wave OR of v0 -> v3, then two escaping v_readlane_b32 into s[14:15]
        emit_wave64_reduce_32(&mut body, 0x1C, 0, 3, 7);
        body.extend_from_slice(&emit_readlane(14, 3, 0));
        body.extend_from_slice(&emit_readlane(15, 3, 0));
        // s_and_b64 s[16:17], s[6:7], s[14:15] (SOP2 op 0x0F)
        body.push(0x8000_0000 | (0x0F << 23) | (16 << 16) | (14 << 8) | 6);
        // Second reduction masked by s[16:17] (depends on s14/s15 via Atom::Opaque):
        // v_cndmask_b32 v4, 0, v1, s[16:17]
        body.extend_from_slice(&emit_vop3(0x101, 4, 128, 257, 16));
        for ctrl in [0x161u32, 0x162, 0x164, 0x168] {
            body.extend_from_slice(&emit_vop2_dpp(0x1C, 4, 4, 4, ctrl));
        }
        body.extend_from_slice(&emit_permlanex16(7, 4));
        body.push((0x1C << 25) | (4 << 17) | (4 << 9) | (256 + 7));
        body.extend_from_slice(&emit_readlane(12, 4, 0));
        body.extend_from_slice(&emit_readlane(13, 4, 32));
        body.push(0x7E00_0200 | (7 << 17) | 13);
        body.push((0x1C << 25) | (4 << 17) | (7 << 9) | 12);
        // s_mov_b64 exec, s[6:7]
        body.push(0xBE80_0000 | (126 << 16) | (0x04 << 8) | 6);
        // Export s14, s15 (so both scalar results escape the section) and v4.
        body.push(0x7E00_0200 | (5 << 17) | 14); // v_mov_b32 v5, s14
        body.push(0x7E00_0200 | (6 << 17) | 15); // v_mov_b32 v6, s15
        body.extend_from_slice(&emit_buffer_store(5, 0));
        body.extend_from_slice(&emit_buffer_store(6, 4));
        body.extend_from_slice(&emit_buffer_store(4, 8));

        let lowered = lower_wave64_batch_cs(&body, [64, 1, 1], 0);
        assert_eq!(lowered.wave_size, Some(32));
        // s14 & s15 batch in Round 1 (2 barriers), flushed before v4's mask
        // evaluates Atom::Opaque(s14, s15), then v4 exchanges in Round 2 (2 barriers):
        // 1 (wave_base) + 2 + 2 = 5 barriers.
        assert_eq!(call_opcodes(&lowered.dxil, "dx.op.barrier").len(), 5);
        assert_eq!(call_opcodes(&lowered.dxil, "dx.op.waveActiveBit.i32").len(), 2);
    }

    #[test]
    fn wave64_exchange_batching_keeps_equal_barriers_in_divergent_multiwave_branches() {
        // 128-thread group (2 console waves) taking different scalar branches:
        // console wave 0 (lane 0's thread id < 64) enters branch A (one 2-output section),
        // console wave 1 enters branch B (two 1-output sections).
        // Batching must NOT shrink branch A to 2 barriers while branch B emits 4.
        let mut branch_a = Vec::new();
        branch_a.push(0xBE80_0000 | (6 << 16) | (0x25 << 8) | 193);
        emit_wave64_reduce_32(&mut branch_a, 0x25, 0, 3, 7);
        emit_wave64_reduce_32(&mut branch_a, 0x1C, 1, 4, 7);
        branch_a.push(0xBE80_0000 | (126 << 16) | (0x04 << 8) | 6);

        let mut branch_b = Vec::new();
        branch_b.push(0xBE80_0000 | (6 << 16) | (0x25 << 8) | 193);
        emit_wave64_reduce_32(&mut branch_b, 0x25, 0, 3, 7);
        branch_b.push(0xBE80_0000 | (126 << 16) | (0x04 << 8) | 6);
        branch_b.push(0xBE80_0000 | (6 << 16) | (0x25 << 8) | 193);
        emit_wave64_reduce_32(&mut branch_b, 0x1C, 1, 4, 7);
        branch_b.push(0xBE80_0000 | (126 << 16) | (0x04 << 8) | 6);

        let mut body = Vec::new();
        body.push((0x25 << 25) | (1 << 17) | 129); // v_add_nc_u32 v1, 1, v0
        body.extend_from_slice(&emit_readlane(14, 0, 0)); // s14 = lane0's thread id (0 or 64)
        // s_cmp_lt_u32 s14, 64 (SOPC op 0x0A, src0=14, src1=192 -> inline 64)
        body.push(0xBF00_0000 | (0x0A << 16) | (192 << 8) | 14);
        // s_cbranch_scc0 -> branch_b (skip branch_a + s_branch)
        let skip_a = (branch_a.len() + 1) as u32;
        body.push(0xBF84_0000 | (skip_a & 0xFFFF));
        body.extend_from_slice(&branch_a);
        // s_branch -> join (skip branch_b)
        let skip_b = branch_b.len() as u32;
        body.push(0xBF82_0000 | (skip_b & 0xFFFF));
        body.extend_from_slice(&branch_b);
        body.extend_from_slice(&emit_buffer_store(3, 0));
        body.extend_from_slice(&emit_buffer_store(4, 4));

        let lowered = lower_wave64_batch_cs(&body, [128, 1, 1], 0);
        assert_eq!(lowered.wave_size, Some(32));
        // 1 (wave_base) + 2 (initial readlane 0) + 4 (branch A, unbatched) + 4 (branch B, unbatched) = 11 barriers.
        assert_eq!(
            call_opcodes(&lowered.dxil, "dx.op.barrier").len(),
            11,
            "multi-wave divergent scalar branches must stay unbatched (4 == 4 barriers per branch)"
        );
        // No extra exchange width allocated (2 waves * 2 dwords + 1 halves = 5).
        assert_eq!(lds_array_dwords(&lowered.dxil), Some(5));

        // 64-thread groups also apply the same conservative branch/loop gate so
        // divergent scalar phis across host halves cannot misalign barriers.
        let lowered64 = lower_wave64_batch_cs(&body, [64, 1, 1], 0);
        assert_eq!(lowered64.wave_size, Some(32));
        assert_eq!(
            call_opcodes(&lowered64.dxil, "dx.op.barrier").len(),
            11,
            "64-thread conditional branch arms must also stay unbatched (4 == 4 barriers)"
        );
        assert_eq!(lds_array_dwords(&lowered64.dxil), Some(3));
    }

    #[test]
    fn wave64_exchange_batching_flushes_on_nested_high_dword_mask_dependency() {
        let mut body = Vec::new();
        body.push((0x25 << 25) | (1 << 17) | 129); // v_add_nc_u32 v1, 1, v0
        // s_or_saveexec_b64 s[6:7], -1
        body.push(0xBE80_0000 | (6 << 16) | (0x25 << 8) | 193);
        // First reduction -> v3, read into escaping s14 and s15
        emit_wave64_reduce_32(&mut body, 0x1C, 0, 3, 7);
        body.extend_from_slice(&emit_readlane(14, 3, 0));
        body.extend_from_slice(&emit_readlane(15, 3, 0));
        // s_and_b64 s[16:17], s[6:7], s[14:15]
        body.push(0x8000_0000 | (0x0F << 23) | (16 << 16) | (14 << 8) | 6);
        // Overwrite s16 while retaining high dword s17 (forces nested mask_dword lookup on s17):
        // s_mov_b32 s16, 0 (SOP1 op 0x03, dst=16, src=128)
        body.push(0xBE80_0000 | (16 << 16) | (0x03 << 8) | 128);
        // Derive a second mask s[18:19] from s[16:17] (Opaque(s16, s17) -> highs[s17] -> s[14:15])
        // s_and_b64 s[18:19], s[6:7], s[16:17]
        body.push(0x8000_0000 | (0x0F << 23) | (18 << 16) | (16 << 8) | 6);
        // Second masked reduction using s[18:19]
        body.extend_from_slice(&emit_vop3(0x101, 4, 128, 257, 18));
        for ctrl in [0x161u32, 0x162, 0x164, 0x168] {
            body.extend_from_slice(&emit_vop2_dpp(0x1C, 4, 4, 4, ctrl));
        }
        body.extend_from_slice(&emit_permlanex16(7, 4));
        body.push((0x1C << 25) | (4 << 17) | (4 << 9) | (256 + 7));
        body.extend_from_slice(&emit_readlane(12, 4, 0));
        body.extend_from_slice(&emit_readlane(13, 4, 32));
        body.push(0x7E00_0200 | (7 << 17) | 13);
        body.push((0x1C << 25) | (4 << 17) | (7 << 9) | 12);
        // s_mov_b64 exec, s[6:7]
        body.push(0xBE80_0000 | (126 << 16) | (0x04 << 8) | 6);
        body.push(0x7E00_0200 | (5 << 17) | 14);
        body.push(0x7E00_0200 | (6 << 17) | 15);
        body.push(0x7E00_0200 | (7 << 17) | 16);
        body.extend_from_slice(&emit_buffer_store(5, 0));
        body.extend_from_slice(&emit_buffer_store(6, 4));
        body.extend_from_slice(&emit_buffer_store(4, 8));
        body.extend_from_slice(&emit_buffer_store(7, 12));

        let lowered = lower_wave64_batch_cs(&body, [64, 1, 1], 0);
        assert_eq!(lowered.wave_size, Some(32));
        assert_eq!(call_opcodes(&lowered.dxil, "dx.op.waveActiveBit.i32").len(), 2);
    }

    #[test]
    fn wave64_exchange_batching_reduces_active_f64_sum_barriers() {
        let mut body = Vec::new();
        // v1 = v0 + 1 (high dword seed)
        body.push((0x25 << 25) | (1 << 17) | 129);
        // s_or_saveexec_b64 s[6:7], -1
        body.push(0xBE80_0000 | (6 << 16) | (0x25 << 8) | 193);
        // Mask active lanes for (v0, v1) -> (v2, v3)
        body.extend_from_slice(&emit_vop3(0x101, 2, 128, 256, 6));
        body.extend_from_slice(&emit_vop3(0x101, 3, 128, 257, 6));
        // Butterfly over 16 lanes using v_mov_b32_dpp + v_add_f64 (VOP3 op 0x164)
        for ctrl in [0x161u32, 0x162, 0x164, 0x168] {
            body.extend_from_slice(&emit_vop1_dpp(0x01, 4, 2, ctrl));
            body.extend_from_slice(&emit_vop1_dpp(0x01, 5, 3, ctrl));
            body.extend_from_slice(&emit_vop3(0x164, 2, 256 + 2, 256 + 4, 0));
        }
        // Across 16-lane halves via v_permlanex16_b32 + v_add_f64
        body.extend_from_slice(&emit_permlanex16(4, 2));
        body.extend_from_slice(&emit_permlanex16(5, 3));
        body.extend_from_slice(&emit_vop3(0x164, 2, 256 + 2, 256 + 4, 0));
        // Across 32-lane halves via readlane 0 and 32 + v_add_f64
        body.extend_from_slice(&emit_readlane(12, 2, 0));
        body.extend_from_slice(&emit_readlane(13, 3, 0));
        body.extend_from_slice(&emit_readlane(14, 2, 32));
        body.extend_from_slice(&emit_readlane(15, 3, 32));
        body.push(0x7E00_0200 | (4 << 17) | 14); // v_mov_b32 v4, s14
        body.push(0x7E00_0200 | (5 << 17) | 15); // v_mov_b32 v5, s15
        body.extend_from_slice(&emit_vop3(0x164, 2, 12, 256 + 4, 0));
        // s_mov_b64 exec, s[6:7]
        body.push(0xBE80_0000 | (126 << 16) | (0x04 << 8) | 6);
        // Export both low (v2) and high (v3) dwords of the f64 sum
        body.extend_from_slice(&emit_buffer_store(2, 0));
        body.extend_from_slice(&emit_buffer_store(3, 4));

        let lowered = lower_wave64_batch_cs(&body, [64, 1, 1], 0);
        assert_eq!(lowered.wave_size, Some(32));
        assert_eq!(
            call_opcodes(&lowered.dxil, "dx.op.waveActiveOp.f64").len(),
            1,
            "deduplicated ActiveF64 pair should emit 1 waveActiveOp.f64"
        );
        assert_eq!(
            call_opcodes(&lowered.dxil, "dx.op.barrier").len(),
            3,
            "f64 wave sum (both words) must emit 1 wave_base + 2 batched barriers (down from 9)"
        );
    }
}

/// Whether the console's immediate sampler with words 0 and 2 (`SQ_IMG_SAMP_WORD0-3`) takes a
/// point sample by rounding its scaled coordinate, from one level: its truncation bit (word 0,
/// bit 27) clear, point magnification and minification (word 2, bits 20-23), and a point mip
/// filter or none (word 2, bits 26-27): a linear one blends two levels, and the move is sized
/// for one.
fn point_rounds(word0: u32, word2: u32) -> bool {
    word0 & (1 << 27) == 0 && word2 >> 20 & 0xF == 0 && word2 >> 26 & 3 <= 1
}

#[cfg(test)]
mod rounded_point_sample_tests {
    use super::super::by_hash::{Lowering, enter_lowering};
    use crate::native::{
        ComputeIo, HwStage, NativeProgram, ResourceType, RootParam, RootType, StageIo,
        UsedResource,
    };
    use crate::{io, ir, resource, structure};

    const S_ENDPGM: u32 = 0xBF81_0000;

    fn s_mov_b32(dst: u8, src: u8) -> u32 {
        0xBE80_0300 | (u32::from(dst) << 16) | u32::from(src)
    }

    fn vop1(op: u32, dst: u8, src: u16) -> u32 {
        0x7E00_0000 | (u32::from(dst) << 17) | (op << 9) | u32::from(src)
    }

    fn s_load_dwordx(op: u32, dst: u8, base: u8, offset: u32) -> [u32; 2] {
        [
            0xF400_0000 | (op << 18) | (u32::from(dst) << 6) | u32::from(base >> 1),
            0xFA00_0000 | offset,
        ]
    }

    fn buffer_store_dword(vdata: u8, srsrc: u8, offset: u32) -> [u32; 2] {
        [
            0xE070_0000 | (offset & 0xFFF),
            (u32::from(srsrc >> 2) << 16) | (u32::from(vdata) << 8) | 0x8000_0000,
        ]
    }

    fn lower_sample_cs(listed: bool, words: [u32; 4], sample_op: u32) -> super::Lowered {
        let _lowering = enter_lowering(Lowering { rounded_points: listed, ..Lowering::default() });
        let mut code = Vec::new();
        // s4: UAV table -> s[8:11], s6: SRV table -> s[16:23] (high address halves = 0)
        code.push(s_mov_b32(5, 0x80));
        code.push(s_mov_b32(7, 0x80));
        code.extend_from_slice(&s_load_dwordx(2, 8, 4, 0));
        code.extend_from_slice(&s_load_dwordx(3, 16, 6, 0));
        code.push(0xBF8C_007F); // s_waitcnt lgkmcnt(0)
        // v1..v3 <- s0..s2 (u, v, lod)
        for i in 0..3u8 {
            code.push(vop1(0x001, i + 1, i as u16));
        }
        // Immediate sampler in s[24:27].
        for (reg, word) in [(24, words[0]), (25, words[1]), (26, words[2]), (27, words[3])] {
            code.extend([s_mov_b32(reg, 0xFF), word]);
        }
        // MIMG 2D: srsrc=s[16:23] (4), ssamp=s[24:27] (6), vdata=v5, vaddr=v1, dmask=0x1, dim=1 (2D).
        code.extend_from_slice(&[
            (0x3C << 26) | (sample_op << 18) | (1 << 8) | (1 << 3),
            (6 << 21) | (4 << 16) | (5 << 8) | 1,
        ]);
        code.push(vop1(0x001, 0, 256 + 5));
        code.extend_from_slice(&buffer_store_dword(0, 8, 0));
        code.push(S_ENDPGM);
        let native = NativeProgram {
            stage: HwStage::Cs,
            wave64: false,
            vgprs: 8,
            layout: vec![
                RootParam {
                    root: RootType::Constants,
                    table_offset_dwords: 0,
                    sgprs: 4,
                    base_register: 0,
                    user_data: 0,
                    slot: 0,
                },
                RootParam {
                    root: RootType::Table,
                    table_offset_dwords: 0,
                    sgprs: 1,
                    base_register: 4,
                    user_data: 4,
                    slot: 1,
                },
                RootParam {
                    root: RootType::Table,
                    table_offset_dwords: 0,
                    sgprs: 1,
                    base_register: 6,
                    user_data: 6,
                    slot: 2,
                },
            ],
            used: vec![
                UsedResource {
                    kind: ResourceType::Uav,
                    root: RootType::Table,
                    table_offset_dwords: 0,
                    lower_bound: 0,
                    stride: 0,
                    dwords: 4,
                    user_data: 4,
                    slot: 1,
                },
                UsedResource {
                    kind: ResourceType::Srv,
                    root: RootType::Table,
                    table_offset_dwords: 0,
                    lower_bound: 0,
                    stride: 0,
                    dwords: 8,
                    user_data: 6,
                    slot: 2,
                },
            ],
            io: StageIo::Cs(ComputeIo {
                rsrc2: 8 << 1,
                threads: [64, 1, 1],
            }),
            code: code.iter().flat_map(|w| w.to_le_bytes()).collect(),
        };
        let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
        let st = structure::structure(&p).expect("structure");
        let res = resource::track(&p, &native.layout, native.stage, Some(&st))
            .expect("resource::track");
        let stage_io = io::raise(&p, &native).expect("io::raise");
        super::lower(&super::Parts {
            native: &native,
            p: &p,
            st: &st,
            io: &stage_io,
            res: &res,
            inputs: Vec::new(),
            outputs: Vec::new(),
            prims: Vec::new(),
            mesh_stride: 0,
        })
        .expect("lower")
    }

    fn count_fdivs(dxil: &[u8]) -> usize {
        let mut count = 0;
        super::dxil_records(dxil, |block, code, operands| {
            // LLVM function block (12), BINOP record (2), opcode 4 (FDiv).
            if block == Some(12) && code == 2 && operands.get(2) == Some(&4) {
                count += 1;
            }
        });
        count
    }

    #[test]
    fn only_rounding_point_samplers_move_both_coordinates() {
        let clamp = 2 | (2 << 3) | (2 << 6);
        // image_sample_lz (op 0x27) with max_lod == 0 (level 0 fast path).
        assert_eq!(count_fdivs(&lower_sample_cs(true, [clamp, 0, 0, 0], 0x27).dxil), 2);
        assert_eq!(count_fdivs(&lower_sample_cs(false, [clamp, 0, 0, 0], 0x27).dxil), 0, "program not listed");
        assert_eq!(count_fdivs(&lower_sample_cs(true, [clamp | (1 << 27), 0, 0, 0], 0x27).dxil), 0, "truncating sampler");
        assert_eq!(count_fdivs(&lower_sample_cs(true, [clamp, 0, 1 << 20, 0], 0x27).dxil), 0, "linear magnification");
        assert_eq!(count_fdivs(&lower_sample_cs(true, [clamp, 0, 1 << 22, 0], 0x27).dxil), 0, "linear minification");
        assert_eq!(count_fdivs(&lower_sample_cs(true, [clamp, 0, 2 << 26, 0], 0x27).dxil), 0, "linear mip filter");
        // image_sample_l (op 0x24) with non-zero max_lod (word1 bits 12..23) exercises named-level mip clamp.
        let max_lod_7 = (7u32 << 8) << 12;
        assert_eq!(count_fdivs(&lower_sample_cs(true, [clamp, max_lod_7, 1 << 26, 0], 0x24).dxil), 2);
        assert_eq!(count_fdivs(&lower_sample_cs(false, [clamp, max_lod_7, 1 << 26, 0], 0x24).dxil), 0);
    }

    #[test]
    fn typed_buffer_get_dimensions_subtracts_view_shift() {
        for is_uav in [false, true] {
            let mut code = Vec::new();
            // s4: output UAV table -> s[8:11], s6: typed buffer table -> s[16:19].
            code.push(s_mov_b32(5, 0x80));
            code.push(s_mov_b32(7, 0x80));
            code.extend_from_slice(&s_load_dwordx(2, 8, 4, 0));
            code.extend_from_slice(&s_load_dwordx(2, 16, 6, 0));
            code.push(0xBF8C_007F); // s_waitcnt lgkmcnt(0)
            code.push(vop1(0x001, 1, 0x80)); // v1 = 0
            // MUBUF buffer_load_format_x (0x00) or buffer_store_format_xyzw (0x07), idxen=1, srsrc=s[16:19], vaddr=v1, vdata=v[2:5].
            let mubuf_op = if is_uav { 0x07u32 } else { 0x00u32 };
            code.extend_from_slice(&[
                (0x38 << 26) | (mubuf_op << 18) | (1 << 13),
                (0x80 << 24) | (4 << 16) | (2 << 8) | 1,
            ]);
            // Read descriptor dword 2 (s18 = record count) so `read_as_numbers` emits GetDimensions.
            if is_uav {
                code.push(vop1(0x001, 0, 18)); // v0 = s18
            } else {
                // v_add_nc_u32 v0, s18, v2
                code.push((0x25 << 25) | (0 << 17) | (2 << 9) | 18);
            }
            code.extend_from_slice(&buffer_store_dword(0, 8, 16));
            code.push(S_ENDPGM);
            let native = NativeProgram {
                stage: HwStage::Cs,
                wave64: false,
                vgprs: 8,
                layout: vec![
                    RootParam {
                        root: RootType::Table,
                        table_offset_dwords: 0,
                        sgprs: 1,
                        base_register: 4,
                        user_data: 4,
                        slot: 1,
                    },
                    RootParam {
                        root: RootType::Table,
                        table_offset_dwords: 0,
                        sgprs: 1,
                        base_register: 6,
                        user_data: 6,
                        slot: 2,
                    },
                ],
                used: vec![
                    UsedResource {
                        kind: ResourceType::Uav,
                        root: RootType::Table,
                        table_offset_dwords: 0,
                        lower_bound: 0,
                        stride: 0,
                        dwords: 4,
                        user_data: 4,
                        slot: 1,
                    },
                    UsedResource {
                        kind: if is_uav { ResourceType::Uav } else { ResourceType::Srv },
                        root: RootType::Table,
                        table_offset_dwords: 0,
                        lower_bound: 0,
                        stride: 0,
                        dwords: 4,
                        user_data: 6,
                        slot: 2,
                    },
                ],
                io: StageIo::Cs(ComputeIo {
                    rsrc2: 8 << 1,
                    threads: [64, 1, 1],
                }),
                code: code.iter().flat_map(|w| w.to_le_bytes()).collect(),
            };
            let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
            let st = structure::structure(&p).expect("structure");
            let res = resource::track(&p, &native.layout, native.stage, Some(&st))
                .expect("resource::track");
            let stage_io = io::raise(&p, &native).expect("io::raise");
            let kind = if is_uav { "UAV" } else { "SRV" };
            let heap_limits = [0u32, 1_000_000 - 1, crate::emit::shader::SLOT_STRIDES_COUNT - 1];
            let opt_modes = [crate::emit::bitcode::opt::ALL, 0u32];
            for limit in heap_limits {
                for passes in opt_modes {
                    let lowered = crate::emit::shader::with_test_view_heap_limit(limit, || {
                        crate::emit::with_test_shader_opt(passes, || {
                            super::lower(&super::Parts {
                                native: &native,
                                p: &p,
                                st: &st,
                                io: &stage_io,
                                res: &res,
                                inputs: Vec::new(),
                                outputs: Vec::new(),
                                prims: Vec::new(),
                                mesh_stride: 0,
                            })
                        })
                    })
                    .expect("lower");
                    assert!(
                        lowered.slot_views.contains(&(2, 0)),
                        "measured typed {kind} must stay slot-only (limit={limit}, passes={passes})"
                    );
                    assert!(
                        lowered.root_srvs.contains(&crate::emit::shader::SLOT_SHIFTS),
                        "measured typed {kind} must bind SLOT_SHIFTS to subtract tail reach (limit={limit}, passes={passes})"
                    );
                    // Post-optimization sink audit: the live rawBufferStore value must
                    // come directly from `Sub(UMax(Extract(getDimensions(h), 0), tail), tail)`
                    // where `tail` reads `t253` at the exact same effective post-clamp slot as `h`,
                    // and the store's byte-offset operand must come from the masked raw shift
                    // read at the same pre-heap-limit descriptor slot as the store handle.
                    assert_eq!(
                        lowered.shift_audit.typed_dim_sinks,
                        vec![(true, false)],
                        "expected post-opt rawBufferStore value to write tail-adjusted GetDimensions using the exact handle slot for typed {kind} (limit={limit}, passes={passes})"
                    );
                    assert_eq!(
                        lowered.shift_audit.raw_addr_sinks,
                        vec![true],
                        "expected post-opt rawBufferStore byte-offset operand to apply SHIFT_RAW_MASK from the store handle's pre-heap-limit descriptor slot for typed {kind} (limit={limit}, passes={passes})"
                    );
                }
            }
        }
    }

    #[test]
    fn pixel_shader_first_lane_shares_effective_slot_between_handle_and_typed_tail() {
        use super::SigElement;
        use crate::native::{HwStage, NativeProgram, ResourceType, RootParam, RootType, StageIo, UsedResource};
        use crate::{io, ir, resource, structure};

        struct HeapFirstLaneGuard(Option<bool>);
        impl Drop for HeapFirstLaneGuard {
            fn drop(&mut self) {
                super::TEST_HEAP_FIRST_LANE.with(|c| c.set(self.0));
            }
        }
        let _guard = HeapFirstLaneGuard(
            super::TEST_HEAP_FIRST_LANE.with(|c| c.replace(Some(true))),
        );
        assert!(super::heap_first_lane());

        // Pixel shader loading a typed buffer SRV descriptor from table s0 at a
        // dynamic index read via `v_readfirstlane_b32 s2, v0` (so helper lanes
        // may hold a different index via `helper_reads_own`), reading a typed
        // element so the descriptor is classified as typed, and exporting its
        // `d[2]` (`GetDimensions`) to `mrt0`.
        let code: [u32; 16] = [
            0xBE84_0300, // s_mov_b32 s4, s0
            0xBE85_0380, // s_mov_b32 s5, 0
            0x7E04_0500, // v_readfirstlane_b32 s2, v0  (VOP1: vdst=2, op=0x02, src0=v0)
            0x8E02_8502, // s_lshl_b32 s2, s2, 5        (SOP2 op=0x0E: s2 = idx * 32 bytes)
            0xF408_0202,
            0x0400_0000, // s_load_dwordx4 s[8:11], s[4:5], s2
            0xBF8C_007F, // s_waitcnt lgkmcnt(0)
            0xE000_2000,
            0x8002_0200, // buffer_load_format_x v2, v0, s[8:11], 0 idxen
            0xBF8C_0F70, // s_waitcnt vmcnt(0)
            0x7E14_020A, // v_mov_b32 v10, s10 (measured typed GetDimensions)
            0x7E16_0302, // v_mov_b32 v11, v2  (keep typed load live)
            // exp mrt0 v10, v11, v10, v10 done vm
            0x3E << 26 | 1 << 12 | 1 << 11 | 0xF,
            0x0A0A_0B0A,
            0xBF81_0000, // s_endpgm
            0xBF80_0000, // s_nop 0
        ];
        let native = NativeProgram {
            stage: HwStage::Ps,
            wave64: false,
            vgprs: 16,
            layout: vec![RootParam {
                root: RootType::Table,
                table_offset_dwords: 0,
                sgprs: 1,
                base_register: 0,
                user_data: 0,
                slot: 0,
            }],
            used: vec![UsedResource {
                kind: ResourceType::Srv,
                root: RootType::Table,
                table_offset_dwords: 0,
                lower_bound: 0,
                stride: 0,
                dwords: 4,
                user_data: 0,
                slot: 0,
            }],
            io: StageIo::Ps {
                cb_shader_mask: 0xf,
                inputs: Vec::new(),
                input_addr: 1 << 1, // PERSP_CENTER_ENA: v0, v1
                db_shader_control: 0x10,
                patches: Vec::new(),
            },
            code: code.iter().flat_map(|w| w.to_le_bytes()).collect(),
        };
        let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
        let st = structure::structure(&p).expect("structure");
        let res = resource::track(&p, &native.layout, native.stage, Some(&st))
            .expect("resource::track");
        let stage_io = io::raise(&p, &native).expect("io::raise");
        let outputs = vec![SigElement {
            name: "SV_Target".into(),
            index: 0,
            kind: 16,
            comp: 9,
            interp: 0,
            row: Some(0),
            col: 0,
            cols: 4,
            usage: 0,
            half: false,
        }];
        let heap_limits = [0u32, 1_000_000 - 1, crate::emit::shader::SLOT_STRIDES_COUNT - 1];
        let opt_modes = [crate::emit::bitcode::opt::ALL, 0u32];
        for limit in heap_limits {
            for passes in opt_modes {
                let lowered = crate::emit::shader::with_test_view_heap_limit(limit, || {
                    crate::emit::with_test_shader_opt(passes, || {
                        super::lower(&super::Parts {
                            native: &native,
                            p: &p,
                            st: &st,
                            io: &stage_io,
                            res: &res,
                            inputs: Vec::new(),
                            outputs: outputs.clone(),
                            prims: Vec::new(),
                            mesh_stride: 0,
                        })
                    })
                })
                .expect("lower");
                assert!(
                    lowered.root_srvs.contains(&crate::emit::shader::SLOT_SHIFTS),
                    "pixel shader typed GetDimensions must bind SLOT_SHIFTS (limit={limit}, passes={passes})"
                );
                // Output channels 0, 2, 3 write v10 = tail-adjusted GetDimensions (channel 1
                // writes the typed load v11); all three adjusted output sinks must be recognized
                // and read `t253` at the exact same `waveReadLaneFirst.i32` SSA slot passed to
                // `createHandleFromHeap`, across all production heap limits and opt settings.
                assert_eq!(
                    lowered.shift_audit.typed_dim_sinks,
                    vec![(true, true); 3],
                    "all three pixel-shader output channels (0, 2, 3) writing tail-adjusted GetDimensions must share the exact waveReadLaneFirst handle slot (limit={limit}, passes={passes})"
                );
            }
        }
    }
}
