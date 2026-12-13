// Programs run as one console wave per host group when `LARP_WAVE_PARTS` is on (default):
// multi-wave Wave64 compute shaders with 0 B LDS, 0 native `s_barrier`s, <= 20 root user-data
// dwords, X/Y thread inputs, and no scratch/GDS/GWS/s_getreg (`emit::wave_parts`).
//
// Each entry retains its `by_hash/stripped_gone.rs` entry as fallback when `LARP_WAVE_PARTS=0`
// or if isolated widening fails. Do NOT add `0x191ecaed66eea3b1` (keeps its HLSL replacement;
// `shader_replace.rs` refuses replacements when emitted `USER_WAVE_PART` metadata is present).
&[
    // Existing 8 x 16 (2 parts, Y offsets 0, 8):
    0x922e1d0ee1e19a85, // CS_ShadowRenderTiledCascadesAlphaCB
    0xbe6ce5d849d51127, // CS_ShadowRenderTiledCascadesCB
    // Issue 7ff20a8 Cohort A — loop-free tiled sun & hair shadow variants (0 loops observed in
    // offline corpus audit; 8 x 16 -> 2 parts of 8 x 8, 16 x 16 -> 4 parts of 16 x 4):
    0xab5455fc6abb804f, // CS_ShadowRenderTiledCascadesAlpha (16 x 16, 4 parts)
    0x65de113e23fa4fdd, // CS_ShadowRenderTiledMisc (16 x 16, 4 parts)
    0x31d703207b51549a, // CS_ShadowRenderTiledMiscAlpha (16 x 16, 4 parts)
    0x804b342cb4b9d1e9, // CS_ShadowRenderTiledMiscCB (8 x 16, 2 parts)
    0x240cb516c1af0bc3, // CS_ShadowRenderTiledMiscHair (16 x 16, 4 parts)
    0x1d44a723bdebbf27, // CS_ShadowRenderTiledMiscHairAlpha (16 x 16, 4 parts)
    // Issue 7ff20a8 Cohort B — bounded-loop PPPC tiled sun & hair shadow variants (0 scalar
    // escapes / 0 cyclic barriers in offline corpus audit; 8 x 16 -> 2 parts of 8 x 8,
    // 16 x 16 -> 4 parts of 16 x 4):
    0xd7db57731ada919b, // CS_ShadowRenderTiledCascadesAlphaPPPC (16 x 16, 4 parts)
    0x20b78ee12ecdb57d, // CS_ShadowRenderTiledCascadesCBPPPC (8 x 16, 2 parts)
    0xce79e9eba7ae0348, // CS_ShadowRenderTiledCascadesPPPC (16 x 16, 4 parts)
    0x56f3bf2d9388e5a7, // CS_ShadowRenderTiledMiscCBPPPC (8 x 16, 2 parts)
    0xabd7a22106898c66, // CS_ShadowRenderTiledMiscHairAlphaPPPC (16 x 16, 4 parts)
    0xb4b0427232707598, // CS_ShadowRenderTiledMiscHairPPPC (16 x 16, 4 parts)
    0x466ec41d3f9d24c0, // CS_ShadowRenderTiledMiscPPPC (16 x 16, 4 parts)
]
