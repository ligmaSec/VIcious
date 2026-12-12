//! The test of a loop each lane leaves on its own, in a console wave64 compute program run as
//! two host waves of 32 that exchange through group memory (Xid 109, avjk): taken wave-wide
//! ([`super::lower::own_latches`], [`super::safe_to_widen`]), both host waves go around while
//! some lane of the console wave is left, as the console's latch does, and the lanes that
//! left are carried along doing nothing.
//!
//! Each program is translated as [`super::emit`] does for a host of 32-lane waves, and the
//! module it writes is run on the CPU ([`super::bitcode::sim`]): a group of 64 threads in
//! two host waves of 32, whose group barriers are counted per thread. The lanes of the
//! console wave leave the loop after different numbers of rounds, those of the upper half
//! later than those of the lower half, so the host waves' own latches would go around a
//! different number of times.

use super::bitcode::sim;
use super::lower;
use crate::native::{
    ComputeIo, HwStage, NativeProgram, ResourceType, RootParam, RootType, StageIo, UsedResource,
};
use crate::{io, ir, resource, structure};

const VCC: u32 = 106;
const EXEC: u32 = 126;
const ZERO: u32 = 128;
const fn k(n: u32) -> u32 {
    128 + n
}
const fn v(n: u32) -> u32 {
    256 + n
}

/// A tiny GFX10 assembler: the encodings the programs below use, and branch labels.
#[derive(Default)]
struct Asm {
    words: Vec<u32>,
    labels: Vec<(&'static str, usize)>,
    /// (word index of a SOPP branch, label)
    fixups: Vec<(usize, &'static str)>,
}

impl Asm {
    fn w(&mut self, ws: &[u32]) -> &mut Self {
        self.words.extend_from_slice(ws);
        self
    }
    fn label(&mut self, name: &'static str) -> &mut Self {
        self.labels.push((name, self.words.len()));
        self
    }
    fn sop1(&mut self, op: u32, sdst: u32, s0: u32) -> &mut Self {
        self.w(&[0xBE80_0000 | sdst << 16 | op << 8 | s0])
    }
    fn sop2(&mut self, op: u32, sdst: u32, s0: u32, s1: u32) -> &mut Self {
        self.w(&[0x8000_0000 | op << 23 | sdst << 16 | s1 << 8 | s0])
    }
    fn sopp(&mut self, op: u32, imm: u32) -> &mut Self {
        self.w(&[0xBF80_0000 | op << 16 | imm])
    }
    fn branch(&mut self, op: u32, to: &'static str) -> &mut Self {
        self.fixups.push((self.words.len(), to));
        self.sopp(op, 0)
    }
    fn vop1(&mut self, op: u32, vdst: u32, src0: u32) -> &mut Self {
        self.w(&[0x7E00_0000 | vdst << 17 | op << 9 | src0])
    }
    fn vop2(&mut self, op: u32, vdst: u32, src0: u32, vsrc1: u32) -> &mut Self {
        self.w(&[op << 25 | vdst << 17 | vsrc1 << 9 | src0])
    }
    fn vopc(&mut self, op: u32, src0: u32, vsrc1: u32) -> &mut Self {
        self.w(&[0x7C00_0000 | op << 17 | vsrc1 << 9 | src0])
    }
    fn ds(&mut self, op: u32, vdst: u32, addr: u32, data0: u32, offset: u32) -> &mut Self {
        self.w(&[
            0xD800_0000 | op << 18 | offset,
            vdst << 24 | data0 << 8 | addr,
        ])
    }
    fn waitcnt(&mut self) -> &mut Self {
        self.sopp(0x0C, 0)
    }
    /// `buffer_store_dword v<vdata>, v<vaddr>, s[8:11], 0 offen offset:<off>`
    fn store(&mut self, vdata: u32, vaddr: u32, off: u32) -> &mut Self {
        self.w(&[
            0x38 << 26 | 0x1C << 18 | 1 << 12 | off,
            0x80 << 24 | (8 >> 2) << 16 | vdata << 8 | vaddr,
        ])
    }
    fn mov(&mut self, vdst: u32, src0: u32) -> &mut Self {
        self.vop1(0x01, vdst, src0)
    }
    fn add(&mut self, vdst: u32, src0: u32, vsrc1: u32) -> &mut Self {
        self.vop2(0x25, vdst, src0, vsrc1)
    }
    fn code(&self) -> Vec<u32> {
        let mut words = self.words.clone();
        for &(at, to) in &self.fixups {
            let target = self.labels.iter().find(|l| l.0 == to).expect("label").1 as i64;
            let rel = target - (at as i64 + 1);
            words[at] |= (rel as i16 as u16) as u32;
        }
        words
    }
}

const S_MOV_B64: u32 = 0x04;
const S_AND_B64: u32 = 0x0F;
const S_XOR_B64: u32 = 0x13;
const S_AND_SAVEEXEC_B64: u32 = 0x24;
const S_BRANCH: u32 = 0x02;
const S_CBRANCH_SCC1: u32 = 0x05;
const S_CBRANCH_VCCZ: u32 = 0x06;
const S_CBRANCH_VCCNZ: u32 = 0x07;
const S_CBRANCH_EXECNZ: u32 = 0x09;
const V_CNDMASK_B32: u32 = 0x01;
const V_READFIRSTLANE_B32: u32 = 0x02;
const V_LSHRREV_B32: u32 = 0x16;
const V_LSHLREV_B32: u32 = 0x1A;
const V_SUB_NC_U32: u32 = 0x26;
const V_AND_B32: u32 = 0x1B;
const V_CMP_EQ_U32: u32 = 0xC2;
const V_CMP_NE_U32: u32 = 0xC5;
const DS_WRITE_B32: u32 = 0x0D;
const DS_ADD_RTN_U32: u32 = 0x20;
const DS_READ_B32: u32 = 0x36;

/// The program around a loop: the UAV's descriptor into `s[8:11]`, `v9` = 0 (the LDS
/// counter's address), `v10` = 1, `v5` = `v11` = 0, `s[20:21]` = EXEC; `body` (the loop, which
/// leaves EXEC narrowed); then EXEC back, the counter read into `v12`, and per thread `t`
/// `v5`, `v11`, `v12` stored to bytes `4t`, `256 + 4t`, `512 + 4t`.
fn program(body: impl FnOnce(&mut Asm)) -> Vec<u32> {
    let mut a = Asm::default();
    a.w(&[0xBE80_0000 | 5 << 16 | 0x03 << 8 | ZERO]) // s_mov_b32 s5, 0
        .w(&[0x3D << 26 | 0x02 << 18 | 8 << 6 | 4 >> 1, 125 << 25]) // s_load_dwordx4 s[8:11], s[4:5]
        .waitcnt()
        .mov(9, ZERO)
        .mov(10, k(1))
        .mov(5, ZERO)
        .mov(11, ZERO)
        .sop1(S_MOV_B64, 20, EXEC);
    body(&mut a);
    a.sop1(S_MOV_B64, EXEC, 20)
        .ds(DS_READ_B32, 12, 9, 0, 0)
        .waitcnt()
        .vop2(V_LSHLREV_B32, 7, k(2), 0)
        .store(5, 7, 0)
        .store(11, 7, 256)
        .store(12, 7, 512)
        .sopp(0x01, 0); // s_endpgm
    a.code()
}

/// A console wave64 program of one wave (64 threads, 512 bytes of LDS).
fn native(code: &[u32]) -> NativeProgram {
    NativeProgram {
        stage: HwStage::Cs,
        wave64: true,
        vgprs: 16,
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
                base_register: 0,
                user_data: 4,
                slot: 1,
            },
        ],
        used: vec![UsedResource {
            kind: ResourceType::Uav,
            root: RootType::Table,
            table_offset_dwords: 0,
            lower_bound: 0,
            stride: 0,
            dwords: 4,
            user_data: 4,
            slot: 1,
        }],
        io: StageIo::Cs(ComputeIo {
            rsrc2: 5 << 1 | 1 << 15,
            threads: [64, 1, 1],
        }),
        code: code.iter().flat_map(|w| w.to_le_bytes()).collect(),
    }
}

/// `code` translated as [`super::emit`] does on a host of 32-lane waves (with fix A unless
/// `without`), and the module of the shader it returned.
fn translated(code: &[u32], without: bool) -> Result<(sim::Snapshot, sim::Form), String> {
    let native = native(code);
    let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
    let st = structure::structure(&p).expect("structure");
    let res =
        resource::track(&p, &native.layout, native.stage, Some(&st)).expect("resource::track");
    let io = io::raise(&p, &native).expect("io::raise");
    let c = crate::dxbc::Container {
        digest: [0; 16],
        version: (0, 0),
        size: 0,
        parts: Vec::new(),
        raw: &[],
    };
    let off = lower::NO_OWN_LATCHES.replace(without);
    let (shader, taken) = lower::with_forced_wave32(|| sim::capturing(|| super::emit(&c, &native, &p, &st, &io, &res)));
    lower::NO_OWN_LATCHES.set(off);
    let shader = shader.map_err(|e| e.to_string())?;
    // the module whose bytes the returned shader carries
    let t = taken
        .into_iter()
        .rev()
        .find(|t| {
            shader
                .dxil
                .windows(t.bytes.len())
                .any(|w| w == t.bytes.as_slice())
        })
        .expect("the returned shader's module was written");
    Ok((t.snap, t.form.expect("its form")))
}

/// Per console lane: (v5, v11, counter) as the console computes them.
type Want = dyn Fn(usize) -> (u32, u32, u32);

/// Translates `code`, checks the form (two host waves of 32 that exchange, not each on its
/// own), runs it, and checks: no hang, every thread passes the same group barriers, every
/// lane's `v5` and `v11` and the counter as the console has them.
fn check(name: &str, code: &[u32], want: &Want) -> sim::Outcome {
    let (snap, form) = translated(code, false).unwrap_or_else(|e| panic!("{name}: {e}"));
    assert_eq!(
        form,
        sim::Form {
            wave: Some(32),
            exchange: true,
            local: false
        },
        "{name}: the form"
    );
    let out = sim::run(&snap, 64, 32);
    assert_eq!(out.hang, None, "{name}: the group hangs");
    assert_eq!(
        out.divergent, 0,
        "{name}: a barrier where some lanes of a host wave are elsewhere"
    );
    let b = out.barriers[0];
    assert!(
        out.barriers.iter().all(|&x| x == b),
        "{name}: barriers per thread {:?}",
        out.barriers
    );
    assert!(
        out.sites.values().all(|w| w[0] == w[1]),
        "{name}: barriers per host wave {:?}",
        out.sites
    );
    let mem = out.memory();
    for t in 0..64 {
        let (v5, v11, counter) = want(t);
        let got = |a: u64| mem.get(&a).copied();
        assert_eq!(got(4 * t as u64), Some(v5), "{name}: lane {t}'s v5");
        assert_eq!(
            got(256 + 4 * t as u64),
            Some(v11),
            "{name}: lane {t}'s v11 (rounds it took part in)"
        );
        assert_eq!(
            got(512 + 4 * t as u64),
            Some(counter),
            "{name}: the counter lane {t} reads after the loop"
        );
    }
    out
}

/// Without fix A the same program is not taken this way: 64-lane waves (which the host
/// refuses) or each host wave on its own.
fn not_without(name: &str, code: &[u32]) {
    match translated(code, true) {
        Ok((_, form)) => assert!(
            form.wave == Some(64) || form.local || !form.exchange,
            "{name}: without the latch taken wave-wide it still takes {form:?}"
        ),
        Err(_) => {}
    }
}

/// `n` = lane / 4 + 1 rounds (1..16; lanes 32..63 take 9..16, lanes 0..31 1..8): a
/// bottom-tested loop with a counter in LDS (`ds_add_rtn_u32`, and a `ds_read_b32` beside
/// it, so the host waves meet in the loop) and a store of the round to
/// byte `768 + 4t` each round, its latch `latch`.
fn countdown(latch: impl FnOnce(&mut Asm)) -> Vec<u32> {
    program(|a| {
        a.vop2(V_LSHRREV_B32, 6, k(2), 0)
            .add(6, k(1), 6)
            .label("loop")
            .ds(DS_ADD_RTN_U32, 8, 9, 10, 0)
            .ds(DS_READ_B32, 13, 9, 0, 4)
            .waitcnt()
            .add(11, k(1), 11)
            .add(5, v(0), 5)
            .vop2(V_LSHLREV_B32, 7, k(2), 0)
            .store(11, 7, 768)
            .vop2(V_SUB_NC_U32, 6, v(6), 10)
            .vopc(V_CMP_NE_U32, ZERO, 6)
            .sop2(S_AND_B64, EXEC, EXEC, VCC);
        latch(a);
    })
}

/// [`check`] of a [`countdown`], and its stores: lane `t` stores in its `n` rounds only.
fn check_countdown(name: &str, code: &[u32]) {
    let out = check(name, code, &countdown_want);
    for t in 0..64 {
        let mine: Vec<u32> = out
            .stores
            .iter()
            .filter(|s| s.1 == 768 + 4 * t as u64)
            .map(|s| s.2)
            .collect();
        let n = (t / 4 + 1) as u32;
        assert_eq!(
            mine,
            (1..=n).collect::<Vec<_>>(),
            "{name}: lane {t}'s stores in the loop"
        );
        assert!(
            out.stores
                .iter()
                .filter(|s| s.1 == 768 + 4 * t as u64)
                .all(|s| s.0 == t)
        );
    }
}

fn countdown_want(t: usize) -> (u32, u32, u32) {
    let n = (t / 4 + 1) as u32;
    let total: u32 = (0..64).map(|l| (l / 4 + 1) as u32).sum();
    (t as u32 * n, n, total)
}

/// The waterfall: `v_readfirstlane` picks a key, the lanes holding it are served and leave
/// (`s_xor_b64 exec`), `s_cbranch_execnz` back while some lane is left. Key = lane / 8: the
/// lower host wave holds keys 0..3, the upper 4..7, so each host wave alone would go around
/// 4 times, the console wave 8.
#[test]
fn a_waterfall_latch_is_the_console_waves() {
    let code = program(|a| {
        a.vop2(V_LSHRREV_B32, 6, k(3), 0)
            .label("loop")
            .vop1(V_READFIRSTLANE_B32, 30, v(6))
            .vopc(V_CMP_EQ_U32, 30, 6)
            .sop1(S_AND_SAVEEXEC_B64, 22, VCC)
            .ds(DS_ADD_RTN_U32, 8, 9, 10, 0)
            .ds(DS_READ_B32, 13, 9, 0, 4)
            .waitcnt()
            .add(5, 30, 5)
            .add(11, k(1), 11)
            .sop2(S_XOR_B64, EXEC, EXEC, 22)
            .branch(S_CBRANCH_EXECNZ, "loop");
    });
    let out = check("waterfall", &code, &|t| ((t / 8) as u32, 1, 64));
    assert!(out.barriers[0] > 0, "the loop's LDS accesses meet");
    not_without("waterfall", &code);
}

/// `s_cbranch_vccnz` back while some lane's VCC (its EXEC bit after the test) is set.
#[test]
fn a_vccnz_latch_is_the_console_waves() {
    let code = countdown(|a| {
        a.branch(S_CBRANCH_VCCNZ, "loop");
    });
    check_countdown("vccnz", &code);
    not_without("vccnz", &code);
}

/// `s_cbranch_scc1` back on the SCC of the `s_and_b64 exec` (some lane left).
#[test]
fn an_scc_of_mask_latch_is_the_console_waves() {
    let code = countdown(|a| {
        a.branch(S_CBRANCH_SCC1, "loop");
    });
    check_countdown("scc", &code);
    not_without("scc", &code);
}

/// `s_cbranch_execnz` back: the countdown's EXEC form.
#[test]
fn an_execnz_latch_is_the_console_waves() {
    let code = countdown(|a| {
        a.branch(S_CBRANCH_EXECNZ, "loop");
    });
    check_countdown("execnz", &code);
    not_without("execnz", &code);
}

/// A top-tested loop whose test holds `ds_add_rtn_u32` and `ds_read_b32` (the emitters'
/// shape) and leaves on `s_cbranch_vccz` (no lane left); the body jumps back. `n` = lane / 4
/// rounds of the body, `n + 1` passes through the test.
#[test]
fn a_test_with_lds_reads_and_atomics_is_the_console_waves() {
    let code = program(|a| {
        a.vop2(V_LSHRREV_B32, 6, k(2), 0)
            .label("test")
            .ds(DS_ADD_RTN_U32, 8, 9, 10, 0)
            .ds(DS_READ_B32, 13, 9, 0, 4)
            .waitcnt()
            .vopc(V_CMP_NE_U32, ZERO, 6)
            .sop2(S_AND_B64, EXEC, EXEC, VCC)
            .branch(S_CBRANCH_VCCZ, "out")
            .add(11, k(1), 11)
            .add(5, v(0), 5)
            .vop2(V_SUB_NC_U32, 6, v(6), 10)
            .branch(S_BRANCH, "test")
            .label("out");
    });
    let total: u32 = (0..64).map(|l| (l / 4 + 1) as u32).sum();
    check("top-tested", &code, &move |t| {
        (t as u32 * (t / 4) as u32, (t / 4) as u32, total)
    });
    not_without("top-tested", &code);
}

/// Regression (Round 1 #1): `entry -> optional LDS read -> test; entry -> test;
/// test -> LDS write -> test; test -> exit`.
/// `test` itself holds no LDS instruction, `opt_read` only reads LDS, and `body` only
/// writes LDS. `lds_meetings(..., &once, ...)` merges `opt_read`, `test`, and `body` into
/// one read+write region and fails; `lds_meetings(..., &all, ...)` separates them at
/// `test` and would place a retained exit barrier (`exit_writes = true`) on the divergent
/// loop test `test`. The fallback must reject that plan and widen the loop.
#[test]
fn fallback_meetings_never_land_on_divergent_loop_test() {
    let code = program(|a| {
        a.vop2(V_LSHRREV_B32, 6, k(2), 0)
            .vop2(V_AND_B32, 14, k(1), 0)
            .vopc(V_CMP_EQ_U32, ZERO, 14)
            .branch(S_CBRANCH_VCCZ, "test") // entry -> opt_read and entry -> test
            .ds(DS_READ_B32, 13, 9, 0, 4)
            .waitcnt()
            // falls through directly into `test` (no intermediate all-lane block)
            .label("test")
            .vopc(V_CMP_NE_U32, ZERO, 6)
            .sop2(S_AND_B64, EXEC, EXEC, VCC)
            .branch(S_CBRANCH_VCCZ, "out")
            .ds(DS_WRITE_B32, 0, 9, 10, 0)
            .waitcnt()
            .add(11, k(1), 11)
            .add(5, v(0), 5)
            .vop2(V_SUB_NC_U32, 6, v(6), 10)
            .branch(S_BRANCH, "test")
            .label("out");
    });
    check("fallback-opt-read-loop-write", &code, &|t| {
        (t as u32 * (t / 4) as u32, (t / 4) as u32, 1)
    });
}

/// Regression (Round 1 #2): a divergent loop whose test writes LDS (`ds_add_rtn_u32`) and
/// whose body reads LDS (`ds_read_b32`) from an address that becomes deliberately
/// out-of-bounds (`0x10000`, well past the 512-byte LDS) on inactive lanes.
/// `branches_around` selects the test block for the body's LDS read before `own_latches`;
/// `branches_and_latches` must still mark `Structured::latched` so carried inactive lanes
/// read dword 0 safely instead of faulting out-of-bounds.
#[test]
fn widened_latch_guards_idle_lds_read_even_when_selected_by_branches_around() {
    let code = program(|a| {
        a.vop2(V_LSHRREV_B32, 6, k(2), 0)
            .vop2(V_LSHLREV_B32, 15, k(16), 10) // v15 = 0x10000 (OOB LDS byte address)
            .vopc(V_CMP_EQ_U32, ZERO, 6)
            .vop2(V_CNDMASK_B32, 14, v(9), 15) // v14 = (v6 == 0) ? 0x10000 : 0
            .label("test")
            .ds(DS_ADD_RTN_U32, 8, 9, 10, 0)
            .waitcnt()
            .vopc(V_CMP_NE_U32, ZERO, 6)
            .sop2(S_AND_B64, EXEC, EXEC, VCC)
            .branch(S_CBRANCH_VCCZ, "out")
            .ds(DS_READ_B32, 13, 14, 0, 0)
            .waitcnt()
            .add(11, k(1), 11)
            .mov(5, v(13)) // keep v13 live so DCE cannot remove the inactive-lane ds_read_b32
            .vop2(V_SUB_NC_U32, 6, v(6), 10)
            .vopc(V_CMP_EQ_U32, ZERO, 6)
            .vop2(V_CNDMASK_B32, 14, v(9), 15) // inactive lanes carry OOB 0x10000
            .branch(S_BRANCH, "test")
            .label("out");
    });
    let total: u32 = (0..64).map(|l| (l / 4 + 1) as u32).sum();
    check("oob-idle-lds-read", &code, &move |t| {
        let n = (t / 4) as u32;
        (n * (66 - 2 * n), n, total)
    });
}

/// Regression (Round 1 #3): under `by_hash::ALIKE`, a loop controlled by a vector
/// comparison on a value proven uniform across the whole wave (`Alike::together`) must
/// not be misclassified as a divergent per-lane loop test.
#[test]
fn alike_uniform_vector_loop_preserves_uniformity_proof() {
    // Every lane runs exactly 4 rounds (v6 = 4, uniform VGPR counter compared via VOPC).
    let code = program(|a| {
        a.mov(6, k(4))
            .label("loop")
            .ds(DS_ADD_RTN_U32, 8, 9, 10, 0)
            .ds(DS_READ_B32, 13, 9, 0, 4)
            .waitcnt()
            .add(11, k(1), 11)
            .add(5, v(0), 5)
            .vop2(V_SUB_NC_U32, 6, v(6), 10)
            .vopc(V_CMP_NE_U32, ZERO, 6)
            .branch(S_CBRANCH_VCCNZ, "loop");
    });
    let nat = native(&code);
    let p = ir::build(&nat.code, nat.wave64, nat.vgprs).expect("ir::build");
    let st = structure::structure(&p).expect("structure");
    let res = resource::track(&p, &nat.layout, nat.stage, Some(&st)).expect("resource::track");
    let io = io::raise(&p, &nat).expect("io::raise");
    let alike = super::alike::find(&p, &st, &res.waterfall.reads).expect("alike::find");

    // Generic lane_regions treats VOPC->VCCNZ as a per-lane loop test, whereas ALIKE
    // proves the counter and branch are uniform across all 64 lanes.
    let generic_tests = lower::own_loop_tests(&st).expect("own_loop_tests");
    let alike_tests = lower::own_loop_tests_with(&st, Some(&alike)).expect("own_loop_tests_with");
    assert!(
        generic_tests.iter().any(|&t| t),
        "expected generic analysis to see the VOPC loop latch as per-lane"
    );
    assert!(
        alike_tests.iter().all(|&t| !t),
        "ALIKE uniformity proof must keep the uniform vector loop out of own_loop_tests: {alike_tests:?}"
    );

    // Lower directly under ALIKE without widening and run on the CPU wave simulator:
    // the uniform loop stays exchange-eligible on two 32-lane host waves with zero widening.
    let (res_lower, taken) = lower::with_forced_wave32(|| {
        let _guard = super::by_hash::enter_lowering(super::by_hash::Lowering {
            alike: true,
            ..Default::default()
        });
        let parts = lower::Parts {
            native: &nat,
            p: &p,
            st: &st,
            io: &io,
            res: &res,
            inputs: Vec::new(),
            outputs: Vec::new(),
            prims: Vec::new(),
            mesh_stride: 0,
        };
        sim::capturing(|| lower::lower(&parts))
    });
    let lowered = res_lower.expect("ALIKE lowering should succeed without widening");
    let t = taken
        .into_iter()
        .rev()
        .find(|t| lowered.dxil.windows(t.bytes.len()).any(|w| w == t.bytes.as_slice()))
        .expect("captured lowered module");
    assert_eq!(
        t.form,
        Some(sim::Form { wave: Some(32), exchange: false, local: false }),
        "ALIKE uniform loop must lower on wave32 without widening or local fallback"
    );
    let out = sim::run(&t.snap, 64, 32);
    assert_eq!(out.hang, None, "ALIKE uniform loop hung");
    assert_eq!(out.divergent, 0, "ALIKE uniform loop had divergent barriers");
    assert!(out.sites.values().all(|w| w[0] == w[1]), "sites {:?}", out.sites);
    let mem = out.memory();
    for lane in 0..64 {
        assert_eq!(mem.get(&(4 * lane as u64)).copied(), Some(lane as u32 * 4));
        assert_eq!(mem.get(&(256 + 4 * lane as u64)).copied(), Some(4));
        assert_eq!(mem.get(&(512 + 4 * lane as u64)).copied(), Some(64 * 4));
    }
}

/// The title's programs (paths in the file `AVJK_PROGS`): translated as the census does, the
/// dx.op calls of the module each returns.
#[test]
#[ignore]
fn real_program_ops() {
    let Some(list) = std::env::var_os("AVJK_PROGS") else {
        return;
    };
    super::set_view_heap_limit(1_000_000 - 1);
    super::set_view_title_limit(1_000_000 - 2 - (1 << 17) - (1 << 18));
    lower::set_host_max_wave(32);
    for path in std::fs::read_to_string(list).unwrap().lines() {
        let bytes = std::fs::read(path).unwrap();
        let (shader, taken) = sim::capturing(|| super::translate(&bytes));
        let name = std::path::Path::new(path)
            .file_name()
            .unwrap()
            .to_string_lossy()[..16]
            .to_owned();
        let Ok(shader) = shader else {
            println!("{name} err");
            continue;
        };
        let t = taken
            .into_iter()
            .rev()
            .find(|t| {
                shader
                    .dxil
                    .windows(t.bytes.len())
                    .any(|w| w == t.bytes.as_slice())
            })
            .unwrap();
        let ops: Vec<String> = sim::ops(&t.snap)
            .into_iter()
            .map(|(n, o)| format!("{}:{o}", n.trim_start_matches("dx.op.")))
            .collect();
        println!("{name} {:?} {}", t.form, ops.join(" "));
    }
}

/// The title's programs (paths in `AVJK_PROGS`) run as one group of 64 in host waves of 32,
/// under each memory fill: what they wrote, their group memory and their barriers, one line
/// per program and fill, for comparing two trees' translations.
#[test]
#[ignore]
fn real_program_sim() {
    use std::hash::{Hash, Hasher};
    let Some(list) = std::env::var_os("AVJK_PROGS") else {
        return;
    };
    super::set_view_heap_limit(1_000_000 - 1);
    super::set_view_title_limit(1_000_000 - 2 - (1 << 17) - (1 << 18));
    // AVJK_WAVE=64: the host runs console waves whole, the reference
    let host: usize = std::env::var("AVJK_WAVE")
        .ok()
        .and_then(|w| w.parse().ok())
        .unwrap_or(32);
    lower::set_host_max_wave(host as u32);
    let mix = |h: u64, a: u64| {
        let mut x = (h ^ a.wrapping_mul(0x9e37_79b9_7f4a_7c15)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x ^= x >> 31;
        x
    };
    // uniform: every address reads the same; divergent: each address its own small value
    let fills: Vec<(&str, Box<dyn Fn(u64, u64) -> u32>)> = vec![
        ("u0", Box::new(|_, _| 0)),
        ("u1", Box::new(|_, _| 1)),
        ("u3", Box::new(|_, _| 3)),
        ("u1.0", Box::new(|_, _| 1.0f32.to_bits())),
        ("d-int", Box::new(move |h, a| (mix(h, a) % 4) as u32)),
        (
            "d-flt",
            Box::new(move |h, a| ((mix(h, a) % 4) as f32).to_bits()),
        ),
        ("d64-int", Box::new(move |h, a| (mix(h, a) % 64) as u32)),
        (
            "d64-flt",
            Box::new(move |h, a| ((mix(h, a) % 64) as f32).to_bits()),
        ),
        ("dbig", Box::new(move |h, a| (mix(h, a) % 65536) as u32)),
    ];
    let mut fills = fills;
    for k in [2u32, 5, 17, 31, 33, 40, 63, 65, 100] {
        fills.push((
            Box::leak(format!("u{k}").into_boxed_str()),
            Box::new(move |_, _| k),
        ));
        fills.push((
            Box::leak(format!("u{k}.0").into_boxed_str()),
            Box::new(move |_, _| (k as f32).to_bits()),
        ));
    }
    let hash = |f: &dyn Fn(&mut std::collections::hash_map::DefaultHasher)| {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        f(&mut h);
        h.finish() & 0xffff_ffff
    };
    std::panic::set_hook(Box::new(|_| {}));
    for path in std::fs::read_to_string(list).unwrap().lines() {
        let bytes = std::fs::read(path).unwrap();
        let (shader, taken) = sim::capturing(|| super::translate(&bytes));
        let name = std::path::Path::new(path)
            .file_name()
            .unwrap()
            .to_string_lossy()[..16]
            .to_owned();
        let Ok(shader) = shader else {
            println!("SIM {name} - translate-err");
            continue;
        };
        let c = crate::Container::parse(&bytes).unwrap();
        let threads = crate::native_programs(c.part(crate::FourCC::DXIL).unwrap().data)
            .unwrap()
            .into_iter()
            .find_map(|p| match p.io {
                StageIo::Cs(cs) => Some(cs.threads.iter().product::<u32>() as usize),
                _ => None,
            })
            .unwrap();
        let t = taken
            .into_iter()
            .rev()
            .find(|t| {
                shader
                    .dxil
                    .windows(t.bytes.len())
                    .any(|w| w == t.bytes.as_slice())
            })
            .unwrap();
        for (fname, fill) in &fills {
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                sim::run_with(
                    &t.snap,
                    threads,
                    t.form.and_then(|f| f.wave).map_or(host, |w| w as usize),
                    20_000_000,
                    &**fill,
                )
            }));
            let o = match r {
                Ok(o) => o,
                Err(e) => {
                    let m = e
                        .downcast_ref::<String>()
                        .cloned()
                        .or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string()))
                        .unwrap_or_default();
                    println!(
                        "SIM {name} {fname} cannot-run: {}",
                        m.lines().next().unwrap_or("")
                    );
                    continue;
                }
            };
            let waves: Vec<u32> = o.barriers.chunks(32).map(|c| c[0]).collect();
            let lanes_eq = o.barriers.chunks(32).all(|c| c.iter().all(|&b| b == c[0]));
            let sites_eq = o.sites.values().all(|v| v.iter().all(|&c| c == v[0]));
            let mut mem: Vec<_> = o.mem.iter().map(|(&k, &v)| (k, v)).collect();
            mem.sort();
            if let Some(dir) = std::env::var_os("AVJK_DUMP") {
                use std::fmt::Write as _;
                let mut out = String::new();
                for ((h, a), v) in &mem {
                    writeln!(out, "m {h:x} {a} {v:x}").unwrap();
                }
                let mut gs: Vec<_> = o.lds.keys().copied().collect();
                gs.sort();
                for g in gs {
                    for (i, v) in o.lds[&g].iter().enumerate() {
                        writeln!(out, "l {g} {i} {v:x}").unwrap();
                    }
                }
                for l in &o.trace {
                    writeln!(out, "t {l}").unwrap();
                }
                for (t, h, a, v) in &o.log {
                    writeln!(out, "w {t} {h:x} {a} {v:x}").unwrap();
                }
                for (w, b) in o.barriers.chunks(32).enumerate() {
                    writeln!(out, "b {w} {}", b[0]).unwrap();
                }
                std::fs::write(
                    std::path::Path::new(&dir).join(format!("{name}.{fname}")),
                    out,
                )
                .unwrap();
            }
            let memh = hash(&|h| mem.hash(h));
            let mut lds: Vec<_> = o
                .lds
                .iter()
                .map(|(&g, v)| (g, v.len(), hash(&|h| v.hash(h))))
                .collect();
            lds.sort();
            let lds: Vec<String> = lds
                .iter()
                .map(|(g, n, h)| format!("{g}:{n}:{h:08x}"))
                .collect();
            println!(
                "SIM {name} {fname} threads={threads} form={:?} hang={} div={} waves={waves:?} lanes_eq={lanes_eq} sites_eq={sites_eq} writes={} mem={}:{memh:08x} lds={}",
                t.form,
                o.hang
                    .as_deref()
                    .map(|h| h.replace(' ', "_"))
                    .unwrap_or("-".into()),
                o.divergent,
                o.log.len(),
                mem.len(),
                lds.join(",")
            );
        }
    }
    let _ = std::panic::take_hook();
}
