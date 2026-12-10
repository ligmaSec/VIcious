//! Tables' constant views read as constant buffers
//! ([`super::translate_constant_buffers`], `lower.rs` `table_constants`): a
//! synthetic console compute program reads rows of the constant views of a
//! table and stores one dword through the table's raw buffer view.

use super::{HostShader, TABLE_CBVS_MOST, lower};
use crate::native::{ComputeIo, HwStage, NativeProgram, ResourceType, RootParam, RootType, StageIo, UsedResource};
use crate::{io, ir, resource, structure};

const S_ENDPGM: u32 = 0xBF81_0000;

/// SOP1 `s_mov_b32 sdst, src0`.
const fn s_mov_b32(sdst: u8, src0: u8) -> u32 {
    0xBE80_0000 | (sdst as u32) << 16 | 0x03 << 8 | src0 as u32
}

/// SMEM `op s[dst..], s[base..], offset`: `s_load_dwordx4` (2) from a table,
/// `s_buffer_load_dwordx4` (10) through a constant view's descriptor.
const fn s_load(op: u32, dst: u8, base: u8, offset: u32) -> [u32; 2] {
    [0x3D << 26 | op << 18 | (dst as u32) << 6 | (base as u32 >> 1), 125 << 25 | offset]
}

/// VOP1 `v_mov_b32 vdst, s<src>`.
const fn v_mov_s(vdst: u8, src: u8) -> u32 {
    0x7E00_0000 | (vdst as u32) << 17 | 0x001 << 9 | src as u32
}

/// MUBUF `buffer_store_dword vdata, off, s[srsrc:srsrc+3], 0`.
const fn buffer_store_dword(vdata: u8, srsrc: u8) -> [u32; 2] {
    [0x38 << 26 | 0x1C << 18, 0x80 << 24 | ((srsrc as u32 >> 2) & 0x1F) << 16 | (vdata as u32) << 8]
}

/// A table (user data `s4`) of one constant view per entry of `rows` and, after
/// them, a raw buffer view. The program reads four dwords at byte `rows[k]` of
/// view k and stores one of them to the buffer.
fn program(rows: &[u32], constant_buffers: bool) -> HostShader {
    let views = rows.len() as u32;
    let mut words = vec![s_mov_b32(5, 0x80)];
    words.extend(s_load(2, 8, 4, views * 32));
    for (k, &row) in rows.iter().enumerate() {
        words.extend(s_load(2, 12, 4, k as u32 * 32));
        words.extend(s_load(10, 16, 12, row));
        words.push(v_mov_s(0, 17));
        words.extend(buffer_store_dword(0, 8));
    }
    words.push(S_ENDPGM);
    let entry = |kind, k: u32| UsedResource {
        kind,
        root: RootType::Table,
        table_offset_dwords: k * 8,
        lower_bound: 0,
        stride: 0,
        dwords: 4,
        user_data: 4,
        slot: 1,
    };
    let mut used: Vec<_> = (0..views).map(|k| entry(ResourceType::Cbv, k)).collect();
    used.push(entry(ResourceType::Uav, views));
    let native = NativeProgram {
        stage: HwStage::Cs,
        wave64: false,
        vgprs: 8,
        layout: vec![RootParam {
            root: RootType::Table,
            table_offset_dwords: 0,
            sgprs: 1,
            base_register: 0,
            user_data: 4,
            slot: 1,
        }],
        used,
        io: StageIo::Cs(ComputeIo { rsrc2: 5 << 1, threads: [1, 1, 1] }),
        code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
    };
    let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
    let st = structure::structure(&p).expect("structure");
    let res = resource::track(&p, &native.layout, native.stage, Some(&st)).expect("resource::track");
    let io = io::raise(&p, &native).expect("io::raise");
    let parts = lower::Parts {
        native: &native,
        p: &p,
        st: &st,
        io: &io,
        res: &res,
        inputs: Vec::new(),
        outputs: Vec::new(),
        prims: Vec::new(),
        mesh_stride: 0,
    };
    let l = if constant_buffers { lower::with_constant_buffers(|| lower::lower(&parts)) } else { lower::lower(&parts) }
        .expect("lower");
    HostShader {
        stage: HwStage::Cs,
        dxil: l.dxil,
        user_data: l.user_data,
        static_samplers: Vec::new(),
        samplers: l.samplers,
        root_cbvs: l.root_cbvs,
        root_srvs: l.root_srvs,
        root_uavs: l.root_uavs,
        root_indexed_views: res.root_indexed_views.clone(),
        half_views: l.half_views,
        half_accesses: l.half_accesses,
        lds_meetings: l.lds_meetings,
        constant_reads: l.constant_reads,
        table_cbvs: l.table_cbvs,
        slot_views: l.slot_views,
    }
}

#[test]
fn as_before_without_the_variant() {
    let s = program(&[0x20, 0x20], false);
    assert!(s.table_cbvs.is_empty());
    assert_eq!(s.constant_reads, [(1, 0, 0x30, 0), (1, 8, 0x30, 0)]);
}

#[test]
fn fixed_reads_of_fixed_places_are_constant_buffers() {
    let s = program(&[0x20, 0x20], true);
    assert_eq!(s.table_cbvs, [(1, 0), (1, 8)]);
    // (What the host's diagnostics count is as before.)
    assert_eq!(s.constant_reads, program(&[0x20, 0x20], false).constant_reads);
    assert_ne!(s.dxil, program(&[0x20, 0x20], false).dxil);
}

#[test]
fn a_read_past_a_constant_buffers_end_stays_a_raw_load() {
    // The last whole row of 64 KiB is a constant buffer's; four dwords that end past it
    // are not, and a view read only so has no constant buffer.
    assert_eq!(program(&[0xFFF0], true).table_cbvs, [(1, 0)]);
    let far = program(&[0xFFF4, 0x20], true);
    assert_eq!(far.table_cbvs, [(1, 8)]);
    assert_eq!(far.constant_reads, [(1, 0, 0x1_0004, 0), (1, 8, 0x30, 0)]);
    // A view with nothing but such reads leaves the translation as it is without the variant.
    assert_eq!(program(&[0x1_0000], true).dxil, program(&[0x1_0000], false).dxil);
}

#[test]
fn views_past_the_most_are_read_as_before() {
    let rows = vec![0x20; TABLE_CBVS_MOST + 2];
    let s = program(&rows, true);
    assert_eq!(s.table_cbvs, (0..TABLE_CBVS_MOST as u32).map(|k| (1, k * 8)).collect::<Vec<_>>());
    assert_eq!(s.constant_reads.len(), rows.len());
}
