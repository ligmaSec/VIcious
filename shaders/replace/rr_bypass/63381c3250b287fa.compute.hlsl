// One-tap opaque specular reflection spatial-filter bypass (standard material)
// for DLSS Ray Reconstruction (`LARP_RR_BYPASS=1`, portable 1M descriptor heap;
// gated in `shader_replace::rr_bypass`).
//
// Preserves exact tile-list addressing at both half-resolution (`s = 1`, 1 pass)
// and full-resolution (`global_illumination_quality = ultra`, `s = 2`, 4 passes
// per tile matching `by_hash/code.rs`), the 4 independent `t242@1/5` GatherGreen
// masked writes to `u31@1/9`, exposure-scaled luminance compression,
// jittered roughness sample-count distance clamping, and unconditional `u32@1/10`
// signed-distance + 8-neighbor first-valid metadata repair. Only untraced
// centers use neighboring radiance.
//
// Center-weight assumption: for finite isotropic inputs, the native geometric
// factors satisfy `Gv >= 1` and `Gl >= 1`, so `w = Gv / (Gv + Gl - 1) > 0`
// whenever the center pixel is valid (`(M & 0x20000000) == 0`). This one-tap
// bypass therefore uses `valid` directly for `w > 0`; exceptional non-finite
// geometric inputs are not re-evaluated.

ByteAddressBuffer table_lists : register(t252, space1);
ByteAddressBuffer view_shifts : register(t253, space1);
SamplerState s0 : register(s0, space0);
cbuffer UserData : register(b0, space0) { uint4 ud[3]; };

static const uint RR_HEAP_VIEW_SLOT = 606783u;
static const uint RR_NULL_VIEW_SLOT = 999999u;
static const uint RR_SHIFT_MAX_SLOT = 2097151u;
static const uint RR_RAW_MAX_OFFSET = 2147483584u;

static const int2 RR_REPAIR_OFFSETS[8] = {
    int2(-1, -1), int2(-1, 0), int2(-1, 1), int2(0, -1),
    int2( 0,  1), int2( 1,-1), int2( 1, 0), int2( 1, 1)
};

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

float rr_luma(float3 c)
{
    return 0.2125f * c.r + 0.7154f * c.g + 0.0721f * c.b;
}

float3 rr_expose(float3 L, float E0, float E1, float K)
{
    float3 C = E0 * L;
    float3 T = C / (1.0f + K * rr_luma(C));
    float3 R = (E1 * T) / (1.0f - K * rr_luma(T));
    return all(R == 0.0f) ? float3(1e-5f, 1e-5f, 1e-5f) : R;
}

float3 rr_unpack_signed_vec(uint z)
{
    float scale = exp2(float(int(z >> 27u) - 24));
    uint a0 = z;
    uint a1 = z >> 9u;
    uint a2 = z >> 18u;
    float v0 = float(a0 & 0x1feu) * scale * (((a0 & 1u) != 0u) ? -1.0f : 1.0f);
    float v1 = float(a1 & 0x1feu) * scale * (((a1 & 1u) != 0u) ? -1.0f : 1.0f);
    float v2 = float(a2 & 0x1feu) * scale * (((a2 & 1u) != 0u) ? -1.0f : 1.0f);
    return float3(v0, v1, v2);
}

[numthreads(64, 1, 1)]
void main(uint3 gid : SV_GroupID, uint lane : SV_GroupIndex)
{
    uint x = lane & 7u;
    uint y = lane >> 3u;

    uint table0 = ud[1].x;
    uint table1 = ud[1].y;
    uint g = gid.x + ud[2].z;

    // b17@0/129 (129 * 32 = 4128): reflection & full-screen dimensions and filter constants.
    RrRawSrv b17 = rr_open_raw_srv(rr_table_word(table0, 4128u));
    float W = asfloat(rr_raw_load(b17, 0x00u));
    float H = asfloat(rr_raw_load(b17, 0x04u));
    float Ix = asfloat(rr_raw_load(b17, 0x08u));
    float Iy = asfloat(rr_raw_load(b17, 0x0cu));
    float Fw = asfloat(rr_raw_load(b17, 0x30u));
    float Fh = asfloat(rr_raw_load(b17, 0x34u));
    float b_74 = asfloat(rr_raw_load(b17, 0x74u));
    float b_78 = asfloat(rr_raw_load(b17, 0x78u));
    float b_7c = asfloat(rr_raw_load(b17, 0x7cu));
    float b_190 = asfloat(rr_raw_load(b17, 0x190u));
    float b_1f8 = asfloat(rr_raw_load(b17, 0x1f8u));
    uint b_200 = rr_raw_load(b17, 0x200u);
    uint b_204 = rr_raw_load(b17, 0x204u);

    // t90@0/22 (22 * 32 = 704): exposure factors; t65@0/86 (86 * 32 = 2752): compression scale.
    RrRawSrv t90 = rr_open_raw_srv(rr_table_word(table0, 704u));
    float E0 = asfloat(rr_raw_load(t90, 0x00u));
    float E1 = asfloat(rr_raw_load(t90, 0x04u));
    Texture2D<float4> t65 = ResourceDescriptorHeap[min(rr_table_word(table0, 2752u), RR_NULL_VIEW_SLOT)];
    float K = b_190 * t65.Load(int3(0, 0, 0)).x;

    // Table-1 bindings: tile list, distance, packed vector, flags, mask, roughness, radiance, outputs.
    Buffer<float4> t409 = ResourceDescriptorHeap[min(rr_table_word(table1, 0u), RR_NULL_VIEW_SLOT)];
    Texture2D<float4> t388 = ResourceDescriptorHeap[min(rr_table_word(table1, 64u), RR_NULL_VIEW_SLOT)];
    Texture2D<float4> t394 = ResourceDescriptorHeap[min(rr_table_word(table1, 96u), RR_NULL_VIEW_SLOT)];
    Texture2D<float4> t330 = ResourceDescriptorHeap[min(rr_table_word(table1, 128u), RR_NULL_VIEW_SLOT)];
    Texture2D<float4> t242 = ResourceDescriptorHeap[min(rr_table_word(table1, 160u), RR_NULL_VIEW_SLOT)];
    Texture2D<float4> t410 = ResourceDescriptorHeap[min(rr_table_word(table1, 192u), RR_NULL_VIEW_SLOT)];
    Texture2D<float4> t387 = ResourceDescriptorHeap[min(rr_table_word(table1, 256u), RR_NULL_VIEW_SLOT)];
    RWTexture2D<float4> u31 = ResourceDescriptorHeap[min(rr_table_word(table1, 288u), RR_NULL_VIEW_SLOT)];
    RWTexture2D<float4> u32 = ResourceDescriptorHeap[min(rr_table_word(table1, 320u), RR_NULL_VIEW_SLOT)];

    // Match `by_hash/code.rs`: at half-res (`s = 1`), 1 pass per tile with 2x2 `u31` stores;
    // at full-res Ultra GI (`s = 2`), 4 passes over the 16x16 tile storing at `p`.
    uint s = (W < Fw) ? 1u : 2u;
    uint passes = s * s;
    uint tile_shift = s - 1u;
    uint store_shift = 2u - s;

    uint tile = asuint(t409[g].x);
    uint2 base = uint2(tile & 0xffffu, tile >> 16u) << tile_shift;
    bool full_res_mat = (W == Fw);
    uint scale_x = uint(max(round(Ix * Fw), 0.0f));
    uint scale_y = uint(max(round(Iy * Fh), 0.0f));

    for (uint pass = 0u; pass < passes; ++pass)
    {
        uint2 p = base + uint2(((pass & tile_shift) << 3u) + x, ((pass >> tile_shift) << 3u) + y);
        if (!(float(p.x) < W && float(p.y) < H))
        {
            continue;
        }

        float2 uv = (float2(p) + 0.5f) * float2(Ix, Iy);
        uint4 m = asuint(t242.GatherGreen(s0, uv));
        if (((m.x | m.y | m.z | m.w) == 0u) || (((m.x & m.y & m.z & m.w) & 4u) != 0u))
        {
            continue;
        }

        uint M = asuint(t330.Load(int3(int2(p), 0)).x);
        bool valid = (M & 0x20000000u) == 0u;

        bool w0 = (m.x != 0u) && ((m.x & 4u) == 0u);
        bool w1 = (m.y != 0u) && ((m.y & 4u) == 0u);
        bool w2 = (m.z != 0u) && ((m.z & 4u) == 0u);
        bool w3 = (m.w != 0u) && ((m.w & 4u) == 0u);

        if (w0 || w1 || w2 || w3)
        {
            float3 R = float3(0.0f, 0.0f, 0.0f);
            if (valid)
            {
                R = rr_expose(t387.Load(int3(int2(p), 0)).rgb, E0, E1, K);
            }
            else
            {
                // Fill checkerboard holes in linear radiance before exposure.
                float3 L_sum = float3(0.0f, 0.0f, 0.0f);
                uint valid_count = 0u;
                for (uint k = 0u; k < 8u; ++k)
                {
                    int2 n = int2(p) + RR_REPAIR_OFFSETS[k];
                    if (any(n < 0) || any(n >= int2(W, H)))
                        continue;
                    if ((asuint(t330.Load(int3(n, 0)).x) & 0x20000000u) == 0u)
                    {
                        float3 nL = t387.Load(int3(n, 0)).rgb;
                        if (all(isfinite(nL)))
                        {
                            L_sum += nL;
                            ++valid_count;
                        }
                    }
                }
                if (valid_count != 0u)
                    R = rr_expose(L_sum / float(valid_count), E0, E1, K);
            }

            if (store_shift == 0u)
            {
                u31[p] = float4(R, 0.0f);
            }
            else
            {
                uint2 p2 = p << 1u;
                if (w0) u31[uint2(p2.x,      p2.y | 1u)] = float4(R, 0.0f);
                if (w1) u31[uint2(p2.x | 1u, p2.y | 1u)] = float4(R, 0.0f);
                if (w2) u31[uint2(p2.x | 1u, p2.y     )] = float4(R, 0.0f);
                if (w3) u31[uint2(p2.x,      p2.y     )] = float4(R, 0.0f);
            }
        }

        // Auxiliary output u32@1/10: signed distance (negative when center radiance accepted)
        // plus decoded signed 3-component vector with 8-neighbor first-valid metadata repair.
        float D = 10000.0f;
        float3 V = float3(0.0f, 0.0f, 0.0f);

        if (valid)
        {
            uint2 q = p;
            if (!full_res_mat)
            {
                uint X = p.x * scale_x;
                uint Y = p.y * scale_y;
                uint a = 1664525u * Y + 1013904223u;
                uint b = 1664525u * (a + X) + 1013904223u;
                uint c_raw = 1664525u * b + a;
                uint c_mix = c_raw ^ (c_raw >> 16u);
                uint d_raw = (b ^ (b >> 16u)) + 1664525u * c_mix;
                uint e_raw = 1664525u * d_raw + c_mix;
                uint d_mix = d_raw ^ (d_raw >> 16u);
                uint e_mix = e_raw ^ (e_raw >> 16u);
                q = uint2(X + ((d_mix + b_200) & 1u), Y + ((e_mix + b_204) & 1u));
            }

            float roughness = t410.Load(int3(int2(q), 0)).a;
            float a_r = saturate(roughness / b_1f8);
            float radius = Ix * Fw * lerp(b_78, b_7c, a_r);
            uint N = (radius >= Iy) ? uint(max(lerp(2.0f, b_74, a_r), 0.0f)) : 0u;

            float d_c = t388.Load(int3(int2(p), 0)).x;
            float d_pos = (d_c >= 0.0f) ? d_c : 10000.0f;
            D = (N == 0u) ? d_pos : min(10000.0f, d_pos);
        }

        bool own_hit = valid && (D < 10000.0f);

        if (D == 10000.0f)
        {
            for (uint k = 0u; k < 8u; ++k)
            {
                int2 r = int2(p) + RR_REPAIR_OFFSETS[k];
                uint mr = asuint(t330.Load(int3(r, 0)).x);
                if ((mr & 0x20000000u) == 0u)
                {
                    float dr = t388.Load(int3(r, 0)).x;
                    if (dr >= 0.0f && dr < 10000.0f)
                    {
                        D = dr;
                        V = rr_unpack_signed_vec(asuint(t394.Load(int3(r, 0)).x));
                        break;
                    }
                }
            }
        }
        else
        {
            V = rr_unpack_signed_vec(asuint(t394.Load(int3(int2(p), 0)).x));
        }

        // Negative sign marks this pixel's own traced hit distance for `rr/convert.hlsl`;
        // neighbour-repaired or missed distances stay positive (`TemporalResolve2` takes abs).
        u32[p] = float4(own_hit ? -D : D, V);
    }
}
