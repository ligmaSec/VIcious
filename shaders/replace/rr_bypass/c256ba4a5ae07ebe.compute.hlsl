// One-tap directional-shadow separable X bypass for DLSS Ray Reconstruction
// (`LARP_RR_BYPASS=1`, portable 1M descriptor heap; gated in `shader_replace::rr_bypass`).
//
// Preserves exact pixel addressing (`8 * GroupID.xy + (x, y)`), UV bounds check,
// radius sampling (`t385@1/1` via static sampler `s0`), octahedral normal
// projection (`t205@0/52`, `b0@1/6 + 0x80`), immediate-copy full-word retention
// when `sx < 0.5`, and packed 12-bit round-trip (`P & 0xfff`) on the filtered
// branch while removing the horizontal spatial tap loop.

ByteAddressBuffer table_lists : register(t252, space1);
ByteAddressBuffer view_shifts : register(t253, space1);
SamplerState s0 : register(s0, space0);
cbuffer UserData : register(b0, space0) { uint4 ud[2]; };

static const uint RR_HEAP_VIEW_SLOT = 606783u;
static const uint RR_NULL_VIEW_SLOT = 999999u;
static const uint RR_SHIFT_MAX_SLOT = 2097151u;
static const uint RR_RAW_MAX_OFFSET = 2147483584u;

uint rr_table_word(uint table_base, uint byte_off)
{
    return table_lists.Load(((table_base + byte_off) >> 5u) << 2u);
}

struct RrRawSrv
{
    ByteAddressBuffer buf;
    uint shift;
};

RrRawSrv rr_open_raw_srv(uint tl)
{
    bool hi = (tl >> 31u) != 0u;
    uint shift = hi ? (tl << 4u) : view_shifts.Load(min(tl, RR_SHIFT_MAX_SLOT) << 2u);
    uint slot = min(hi ? RR_HEAP_VIEW_SLOT : tl, RR_NULL_VIEW_SLOT);
    RrRawSrv srv;
    srv.buf = ResourceDescriptorHeap[slot];
    srv.shift = shift;
    return srv;
}

uint rr_raw_load(RrRawSrv srv, uint byte_off)
{
    uint off = byte_off + srv.shift;
    uint clamped = min((off < srv.shift) ? byte_off : off, RR_RAW_MAX_OFFSET) & ~3u;
    return srv.buf.Load(clamped);
}

float3 rr_decode_oct24_normal(float3 yzw)
{
    uint b0 = uint(clamp(255.0f * yzw.x, 0.0f, 255.0f));
    uint b1 = uint(clamp(255.0f * yzw.y, 0.0f, 255.0f));
    uint b2 = uint(clamp(255.0f * yzw.z, 0.0f, 255.0f));
    uint packed = (b2 << 16u) | (b1 << 8u) | b0;
    float2 e = (float2(float(packed & 4095u), float((packed >> 12u) & 4095u)) * (1.0f / 4095.0f)) * 2.0f - 1.0f;
    float3 n = float3(e.x, e.y, 1.0f - abs(e.x) - abs(e.y));
    float t = saturate(-n.z);
    n.x += (n.x >= 0.0f) ? -t : t;
    n.y += (n.y >= 0.0f) ? -t : t;
    return normalize(n);
}

[numthreads(64, 1, 1)]
void main(uint3 gid : SV_GroupID, uint lane : SV_GroupIndex)
{
    uint x = lane & 7u;
    uint y = lane >> 3u;
    uint2 p = uint2((gid.x << 3u) + x, (gid.y << 3u) + y);

    uint table0 = ud[1].x;
    uint table1 = ud[1].y;

    // t16@1/0 + 0x4c: inverse shadow-buffer dimensions.
    RrRawSrv t16 = rr_open_raw_srv(rr_table_word(table1, 0u));
    float2 inv_size = float2(asfloat(rr_raw_load(t16, 0x4cu)), asfloat(rr_raw_load(t16, 0x50u)));
    float2 uv = (float2(p) + 0.5f) * inv_size;
    if (!(uv.x >= 0.0f && uv.x < 1.0f && uv.y >= 0.0f && uv.y < 1.0f))
    {
        return;
    }

    // t366@1/2: input packed directional shadow word; t385@1/1: filter radius; u44@1/5: output.
    Texture2D<float4> t366 = ResourceDescriptorHeap[min(rr_table_word(table1, 64u), RR_NULL_VIEW_SLOT)];
    Texture2D<float4> t385 = ResourceDescriptorHeap[min(rr_table_word(table1, 32u), RR_NULL_VIEW_SLOT)];
    RWTexture2D<float4> u44 = ResourceDescriptorHeap[min(rr_table_word(table1, 160u), RR_NULL_VIEW_SLOT)];

    uint word_in = asuint(t366.Load(int3(int2(p), 0)).x);
    // Match `larp-shader`'s compute `image_sample` -> `sampleGrad` translation
    // (`dx = uv[first | 1] - uv[first]`, `dy = uv[first | 2] - uv[first]` for `first = lane & ~3`),
    // keeping each UV product and subtraction `precise` against FMA/reassociation.
    uint2 p0 = uint2(p.x & ~3u, p.y);
    precise float2 uv0 = (float2(p0) + 0.5f) * inv_size;
    precise float2 uv1 = (float2(p0.x + 1u, p0.y) + 0.5f) * inv_size;
    precise float2 uv2 = (float2(p0.x + 2u, p0.y) + 0.5f) * inv_size;
    precise float2 ddx = uv1 - uv0;
    precise float2 ddy = uv2 - uv0;
    float r = 48.0f * t385.SampleGrad(s0, uv, ddx, ddy).x;

    // t205@0/52 (52 * 32 = 1664): packed octahedral normal; b0@1/6 (6 * 32 = 192) + 0x80: X projection row.
    Texture2D<float4> t205 = ResourceDescriptorHeap[min(rr_table_word(table0, 1664u), RR_NULL_VIEW_SLOT)];
    float3 normal = rr_decode_oct24_normal(t205.Load(int3(int2(p), 0)).yzw);

    RrRawSrv b0 = rr_open_raw_srv(rr_table_word(table1, 192u));
    float3 row_x = float3(
        asfloat(rr_raw_load(b0, 0x80u)),
        asfloat(rr_raw_load(b0, 0x84u)),
        asfloat(rr_raw_load(b0, 0x88u))
    );

    float zx = abs(dot(normal, row_x));
    float ax = sqrt(1.0f - zx)
        * (1.57072878f + zx * (-0.212114394f + zx * (0.0742610022f - 0.0187292993f * zx)))
        * 0.636619747f;
    float rx = r * ax;
    float sx = rx + 0.25f * (r - rx);

    // Immediate copy preserves the complete word; filtered one-tap round-trips the low 12 bits.
    uint word_out = (sx < 0.5f) ? word_in : (word_in & 0xfffu);
    u44[p] = asfloat(word_out).xxxx;
}
