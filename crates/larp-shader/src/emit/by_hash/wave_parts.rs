// Programs run as one console wave per host group when `LARP_WAVE_PARTS` is on (default):
// multi-wave Wave64 compute shaders with 0 B LDS, 0 native `s_barrier`s, <= 20 root user-data
// dwords, X/Y thread inputs, and no scratch/GDS/GWS/s_getreg (`emit::wave_parts`).
//
// Each entry retains its `by_hash/stripped_gone.rs` entry as fallback when `LARP_WAVE_PARTS=0`
// or if isolated widening fails. Do NOT add `0x191ecaed66eea3b1` (keeps its HLSL replacement;
// `shader_replace.rs` refuses replacements when emitted `USER_WAVE_PART` metadata is present).
&[
    // Four #432 sun-cascade variants kept on wave-parts (8 x 16 -> 2 parts of 8 x 8,
    // 16 x 16 -> 4 parts of 16 x 4) because 922e1d0ee1e19a85 and be6ce5d849d51127 showed
    // dark tile blocks under paired lanes prior to df80c1e; the other 11 tiled shadow
    // writers now run in single-dispatch paired-lane form (`by_hash/whole.rs`, `Rule::LanePairs`).
    0x922e1d0ee1e19a85, // CS_ShadowRenderTiledCascadesAlphaCB (8 x 16, 2 parts)
    0xbe6ce5d849d51127, // CS_ShadowRenderTiledCascadesCB (8 x 16, 2 parts)
    0x20b78ee12ecdb57d, // CS_ShadowRenderTiledCascadesCBPPPC (8 x 16, 2 parts)
    0xce79e9eba7ae0348, // CS_ShadowRenderTiledCascadesPPPC (16 x 16, 4 parts)
]
