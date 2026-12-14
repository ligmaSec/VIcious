// Shared one-tap local shadowmask bypass helpers for DLSS Ray Reconstruction
// (`LARP_RR_BYPASS=1`, portable 1M descriptor heap; gated in `shader_replace::rr_bypass`).
//
// Preserves exact record decoding, atlas addressing, packing/quantization, and
// write footprint of the four local shadowmask standard/LDS compute shaders
// while removing spatial neighbor taps and LDS staging when DLSS-RR is actively
// denoising.

ByteAddressBuffer table_lists : register(t252, space1);
ByteAddressBuffer view_shifts : register(t253, space1);
cbuffer UserData : register(b0, space0) { uint4 ud[2]; };

static const uint RR_HEAP_VIEW_SLOT = 606783u;
static const uint RR_NULL_VIEW_SLOT = 999999u;
static const uint RR_SHIFT_MAX_SLOT = 2097151u;
static const uint RR_RAW_MAX_OFFSET = 2147483584u;

uint rr_table_word(uint table_base, uint byte_off)
{
    return table_lists.Load(((table_base + byte_off) >> 5u) << 2u);
}

uint rr_quantize(float v)
{
    return uint(max(v, 0.0f) + 0.5f);
}

struct LocalShadowContext
{
    uint c;
    uint h;
    float d;
    uint ax;
    uint ay;
    uint tl_atlas_in;
    uint tl_atlas_out;
};

LocalShadowContext rr_load_local_shadow_context(uint record_index)
{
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

    // u48@1/0: read-only raw record buffer (UAV), 12-byte stride; word 0 holds coarse cell (x:14, y:10).
    // Never redirect an RWByteAddressBuffer to the SRV heap view slot; clamp directly to the null slot.
    uint tl_u48 = rr_table_word(table1, 0u);
    bool u48_hi = (tl_u48 >> 31u) != 0u;
    uint u48_shift = u48_hi ? (tl_u48 << 4u) : view_shifts.Load(min(tl_u48, RR_SHIFT_MAX_SLOT) << 2u);
    uint u48_slot = min(tl_u48, RR_NULL_VIEW_SLOT);
    uint rec_byte = record_index * 12u;
    uint raw_byte = rec_byte + u48_shift;
    uint clamped = min((raw_byte < u48_shift) ? rec_byte : raw_byte, RR_RAW_MAX_OFFSET) & ~3u;
    RWByteAddressBuffer u48 = ResourceDescriptorHeap[u48_slot];
    uint word0 = u48.Load(clamped);
    uint2 cell = uint2(word0 & 0x3fffu, (word0 >> 14u) & 0x3ffu);

    // u38@1/3: cell code.
    uint tl_u38 = rr_table_word(table1, 96u);
    RWTexture2D<float4> u38 = ResourceDescriptorHeap[min(tl_u38, RR_NULL_VIEW_SLOT)];
    uint c = asuint(u38[cell].x);

    // Unsigned subtraction preserved; guard n == 0 against division by zero.
    uint j = c - 256u;
    LocalShadowContext ctx;
    ctx.c = c;
    ctx.h = h;
    ctx.d = (h != 0u) ? 15.0f : 255.0f;
    ctx.ax = (n != 0u) ? (w * (j % n)) : 0u;
    ctx.ay = (n != 0u) ? (8u * (j / n)) : 0u;
    ctx.tl_atlas_in = rr_table_word(table1, 32u);
    ctx.tl_atlas_out = rr_table_word(table1, 64u);
    return ctx;
}
