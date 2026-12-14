// Shared one-tap directional-shadow single-pass and separable Y bypass helpers
// for DLSS Ray Reconstruction (`LARP_RR_BYPASS=1`, portable 1M descriptor heap;
// gated in `shader_replace::rr_bypass`).
//
// Preserves exact pixel addressing (`8 * GroupID.xy + (x, y)`), UV bounds check,
// radius sampling (`t385@1/1` via static sampler `s0`), octahedral normal
// projection (`t205@0/52`, `b0@1/6 + 0x80/+0x90`), immediate-copy full-word
// retention, 12-bit round-trip (`P & 0xfff`) on filtered lanes, and logical
// 64-lane group first-lane / disagreement evaluation for the conditional
// `t368@1/4` + `u31@0/60` bit-14 typed-buffer RMW across 32-lane host waves.

ByteAddressBuffer table_lists : register(t252, space1);
ByteAddressBuffer view_shifts : register(t253, space1);
SamplerState s0 : register(s0, space0);
cbuffer UserData : register(b0, space0) { uint4 ud[2]; };

static const uint RR_HEAP_VIEW_SLOT = 606783u;
static const uint RR_NULL_VIEW_SLOT = 999999u;
static const uint RR_SHIFT_MAX_SLOT = 2097151u;
static const uint RR_RAW_MAX_OFFSET = 2147483584u;

static const uint RR_DIR_SURVIVING = 0x100u;
static const uint RR_DIR_BIG_RADIUS = 0x200u;
static const uint RR_DIR_CLASS_ZERO = 0x400u;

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

float rr_proj_factor(float3 normal, float3 row)
{
    float z = abs(dot(normal, row));
    return sqrt(1.0f - z)
        * (1.57072878f + z * (-0.212114394f + z * (0.0742610022f - 0.0187292993f * z)))
        * 0.636619747f;
}

// Reproduce `larp-shader`'s compute `image_sample` -> `sampleGrad` translation
// for `t385@1/1`: each 4-lane quad (`first = lane & ~3`) covers `(p0.x + 0..3, p.y)`
// with `dx = uv[first | 1] - uv[first]` and `dy = uv[first | 2] - uv[first]`.
// `precise` prevents DXC from contracting or reassociating the separate UV
// products and gradient subtractions.
float rr_sample_dir_radius(Texture2D<float4> t385, uint2 p, float2 inv_size, float2 uv)
{
    uint2 p0 = uint2(p.x & ~3u, p.y);
    precise float2 uv0 = (float2(p0) + 0.5f) * inv_size;
    precise float2 uv1 = (float2(p0.x + 1u, p0.y) + 0.5f) * inv_size;
    precise float2 uv2 = (float2(p0.x + 2u, p0.y) + 0.5f) * inv_size;
    precise float2 ddx = uv1 - uv0;
    precise float2 ddy = uv2 - uv0;
    return 48.0f * t385.SampleGrad(s0, uv, ddx, ddy).x;
}

void rr_load_dir_radii(
    uint table0,
    uint table1,
    uint2 p,
    float r,
    out float rx,
    out float ry
)
{
    // t205@0/52 (52 * 32 = 1664): packed octahedral normal.
    Texture2D<float4> t205 = ResourceDescriptorHeap[min(rr_table_word(table0, 1664u), RR_NULL_VIEW_SLOT)];
    float3 normal = rr_decode_oct24_normal(t205.Load(int3(int2(p), 0)).yzw);

    // b0@1/6 (6 * 32 = 192): projection rows at +0x80 (X) and +0x90 (Y).
    RrRawSrv b0 = rr_open_raw_srv(rr_table_word(table1, 192u));
    float3 row_x = float3(
        asfloat(rr_raw_load(b0, 0x80u)),
        asfloat(rr_raw_load(b0, 0x84u)),
        asfloat(rr_raw_load(b0, 0x88u))
    );
    float3 row_y = float3(
        asfloat(rr_raw_load(b0, 0x90u)),
        asfloat(rr_raw_load(b0, 0x94u)),
        asfloat(rr_raw_load(b0, 0x98u))
    );

    rx = r * rr_proj_factor(normal, row_x);
    ry = r * rr_proj_factor(normal, row_y);
}

// Conditional bit-14 typed-buffer RMW (`t368@1/4` + `u31@0/60`) executed once
// per 8x8 group when participating-lane linear visibility disagrees.
// For every pixel `p = 8 * gid.xy + (x, y)` in the group, `p >> 4 == gid.xy >> 1`.
void rr_dir_update_aux_tile(uint table0, uint table1, RrRawSrv t16, uint2 gid)
{
    uint2 tile = gid >> 1u;

    // t368@1/4 (4 * 32 = 128): skip update when bit 7 is set.
    Texture2D<float4> t368 = ResourceDescriptorHeap[min(rr_table_word(table1, 128u), RR_NULL_VIEW_SLOT)];
    uint tile_flags = asuint(t368.Load(int3(int2(tile), 0)).x);
    if ((tile_flags & 0x80u) != 0u)
    {
        return;
    }

    // t16@1/0 + 0x44: shadow-buffer dimensions (W, H) as float2.
    uint w = uint(max(asfloat(rr_raw_load(t16, 0x44u)), 0.0f));
    uint h = uint(max(asfloat(rr_raw_load(t16, 0x48u)), 0.0f));
    uint nx = (w + 15u) >> 4u;
    uint ny = (h + 15u) >> 4u;
    uint idx = 2u * nx * ny + tile.y * nx + tile.x;

    // u31@0/60 (60 * 32 = 1920): typed R32_UINT shadow-tile flags UAV (`by_hash.rs`:
    // user data 4, dword 480, DXGI format 42). Atomic OR sets bit 14 safely even when
    // up to four 8x8 groups map concurrently to the same 16x16 tile (`tile = gid >> 1`).
    RWBuffer<uint> u31 = ResourceDescriptorHeap[min(rr_table_word(table0, 1920u), RR_NULL_VIEW_SLOT)];
    InterlockedOr(u31[idx], 0x4000u);
}
