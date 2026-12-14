// Shared one-tap local shadowmask Poisson bypass helper for DLSS Ray
// Reconstruction (`LARP_RR_BYPASS=1`, portable 1M descriptor heap, gated in
// `shader_replace::rr_bypass_fits` on active linear-visibility primary
// replacements `b1eb5db361c10621` / `c07823591d4c66c0`).
//
// Removes the 8-tap rotated Poisson disk filter and G-buffer/normal/depth
// loads while preserving exact record decoding, atlas addressing, special-cell
// overrides, the conservative `r > 10 && uint(k) == 0` 8-neighbor group
// exchange, and the repository's `round(255 * saturate(v))` linear-visibility
// output contract.

#include "local_shadowmask_onetap.hlsli"

groupshared float rr_poisson_xch[64];

void rr_run_local_poisson_onetap(uint3 group_id, uint lane, bool packed_record)
{
    uint x = lane & 7u;
    uint y = lane >> 3u;
    uint g = group_id.x + ud[1].w;
    uint rec = packed_record ? ((g << 1u) + (x >> 2u)) : g;

    uint table0 = ud[1].x;
    uint table1 = ud[1].y;

    // b5@0/178 (178 * 32 = 5696): atlas row pitch `n` at +0x50, packed flag `h` at +0x88.
    uint tl_b5 = rr_table_word(table0, 5696u);
    bool b5_hi = (tl_b5 >> 31u) != 0u;
    uint b5_base = b5_hi ? (tl_b5 << 4u) : 0u;
    uint b5_slot = min(b5_hi ? RR_HEAP_VIEW_SLOT : tl_b5, RR_NULL_VIEW_SLOT);
    ByteAddressBuffer b5 = ResourceDescriptorHeap[b5_slot];
    uint n_off = b5_base + 80u;
    uint h_off = b5_base + 136u;
    uint n = b5.Load(min((n_off < b5_base) ? 80u : n_off, RR_RAW_MAX_OFFSET) & ~3u);
    uint h = b5.Load(min((h_off < b5_base) ? 136u : h_off, RR_RAW_MAX_OFFSET) & ~3u) & 1u;
    uint w = (h != 0u) ? 4u : 8u;
    float d = (h != 0u) ? 15.0f : 255.0f;

    // u48@1/8 (8 * 32 = 256): read-only raw record buffer (UAV), 12-byte stride.
    // Never redirect an RWByteAddressBuffer to the SRV heap view slot.
    uint tl_u48 = rr_table_word(table1, 256u);
    bool u48_hi = (tl_u48 >> 31u) != 0u;
    uint u48_shift = u48_hi ? (tl_u48 << 4u) : view_shifts.Load(min(tl_u48, RR_SHIFT_MAX_SLOT) << 2u);
    uint u48_slot = min(tl_u48, RR_NULL_VIEW_SLOT);
    uint rec_byte = rec * 12u;
    uint raw_byte = rec_byte + u48_shift;
    uint clamped = min((raw_byte < u48_shift) ? rec_byte : raw_byte, RR_RAW_MAX_OFFSET) & ~3u;
    RWByteAddressBuffer u48 = ResourceDescriptorHeap[u48_slot];
    uint word0 = u48.Load(clamped);
    uint2 cell = uint2(word0 & 0x3fffu, (word0 >> 14u) & 0x3ffu);

    // Table 1 cell metadata and atlas inputs.
    uint tl_k0 = rr_table_word(table1, 32u);    // t371@1/1
    uint tl_f  = rr_table_word(table1, 64u);    // t365@1/2
    uint tl_b  = rr_table_word(table1, 96u);    // t377@1/3
    uint tl_in = rr_table_word(table1, 128u);   // t369@1/4
    uint tl_r  = rr_table_word(table1, 160u);   // t366@1/5
    uint tl_c  = rr_table_word(table1, 192u);   // t370@1/6
    uint tl_k1 = rr_table_word(table1, 224u);   // t378@1/7
    uint tl_out = rr_table_word(table1, 288u);  // u44@1/9

    Texture2D<float4> t_c = ResourceDescriptorHeap[min(tl_c, RR_NULL_VIEW_SLOT)];
    Texture2D<float4> t_f = ResourceDescriptorHeap[min(tl_f, RR_NULL_VIEW_SLOT)];
    Texture2D<float4> t_b = ResourceDescriptorHeap[min(tl_b, RR_NULL_VIEW_SLOT)];
    Texture2D<float4> t_r = ResourceDescriptorHeap[min(tl_r, RR_NULL_VIEW_SLOT)];

    int3 cell_coord = int3(cell, 0);
    uint c = asuint(t_c.Load(cell_coord).x);
    uint f = asuint(t_f.Load(cell_coord).x);
    uint b = asuint(t_b.Load(cell_coord).x);
    int r_i = asint(t_r.Load(cell_coord).x);
    float r = float(r_i);

    // Unsigned subtraction preserved; guard n == 0 against division by zero.
    uint j = c - 256u;
    uint ax = (n != 0u) ? (w * (j % n)) : 0u;
    uint ay = (n != 0u) ? (8u * (j / n)) : 0u;
    uint2 a = packed_record ? uint2(ax | (x & 3u), ay + y) : uint2(ax + x, ay + y);

    bool special = (b < 256u) && ((f & 4u) != 0u);
    float v;
    float k;
    if (special) {
        v = float(b) / d;
        Texture2D<float4> t_k1 = ResourceDescriptorHeap[min(tl_k1, RR_NULL_VIEW_SLOT)];
        k = float(asuint(t_k1.Load(cell_coord).x));
    } else if (c == 0xffffffffu) {
        v = 0.0f;
        k = 0.0f;
    } else if (c <= 255u) {
        v = float(c) / d;
        Texture2D<float4> t_k0 = ResourceDescriptorHeap[min(tl_k0, RR_NULL_VIEW_SLOT)];
        k = float(asuint(t_k0.Load(cell_coord).x));
    } else {
        Texture2D<float4> t_in = ResourceDescriptorHeap[min(tl_in, RR_NULL_VIEW_SLOT)];
        uint z = asuint(t_in.Load(int3(a, 0)).x);
        float sv = float(z & 63u) / 63.0f;
        v = sv * sv;
        k = float((z >> 6u) & 3u);
    }

    // Conservatively retain the r > 10 && uint(k) == 0 8-neighbor group exchange
    // (uniform barrier across all 64 lanes). In the packed variant (c0782359),
    // immediate-store lanes (uint(r) == 0u, i.e. r_i <= 0) publish their LDS
    // byte address reinterpreted as a float (effectively zero) rather than `v`,
    // so a zero-radius half cannot leak visibility into neighboring lanes of
    // the other half.
    rr_poisson_xch[lane] =
        (packed_record && (r_i <= 0))
            ? asfloat(((x << 3u) + y) << 2u)
            : v;
    GroupMemoryBarrierWithGroupSync();

    if ((r > 10.0f) && (uint(k) == 0u)) {
        uint xm2 = uint(clamp(int(x) - 2, 0, 7));
        uint xp2 = uint(clamp(int(x) + 2, 0, 7));
        uint ym2 = uint(clamp(int(y) - 2, 0, 7));
        uint yp2 = uint(clamp(int(y) + 2, 0, 7));
        v = v
            + rr_poisson_xch[(y   << 3u) + xm2]
            + rr_poisson_xch[(y   << 3u) + xp2]
            + rr_poisson_xch[(yp2 << 3u) + x  ]
            + rr_poisson_xch[(ym2 << 3u) + x  ]
            + rr_poisson_xch[(ym2 << 3u) + xm2]
            + rr_poisson_xch[(yp2 << 3u) + xp2]
            + rr_poisson_xch[(yp2 << 3u) + xm2]
            + rr_poisson_xch[(ym2 << 3u) + xp2];
    }

    // Preserve the repository's linear-visibility output contract (matching
    // shaders/replace/{b1eb5db361c10621,c07823591d4c66c0}.compute.hlsl).
    uint out_u = uint(mad(255.0f, saturate(v), 0.5f));
    RWTexture2D<float4> u44 = ResourceDescriptorHeap[min(tl_out, RR_NULL_VIEW_SLOT)];
    u44[a] = asfloat(out_u).xxxx;
}
