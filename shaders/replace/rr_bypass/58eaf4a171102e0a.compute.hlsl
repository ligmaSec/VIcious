// One-tap directional-shadow separable Y bypass for DLSS Ray Reconstruction
// (`LARP_RR_BYPASS=1`, portable 1M descriptor heap; gated in `shader_replace::rr_bypass`).
//
// Preserves exact pixel addressing (`8 * GroupID.xy + (x, y)`), UV bounds check,
// radius sampling (`t385@1/1` via static sampler `s0`), octahedral normal
// projection (`t205@0/52`, `b0@1/6 + 0x80/+0x90`), immediate-copy full-word
// retention when `sy < 0.5`, 12-bit round-trip (`P & 0xfff`) on filtered lanes,
// and logical 64-lane first-surviving-lane (`max(sx, sy) > 3`) + visibility-
// disagreement `t368@1/4` / `u31@0/60` RMW.

#include "directional_shadow_single_y_onetap.hlsli"

groupshared uint gs_lane[64];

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
    bool in_bounds = (uv.x >= 0.0f && uv.x < 1.0f && uv.y >= 0.0f && uv.y < 1.0f);

    uint lane_entry = 0u;
    if (in_bounds)
    {
        // t366@1/2: input packed directional shadow word; t385@1/1: filter radius; u44@1/5: output.
        Texture2D<float4> t366 = ResourceDescriptorHeap[min(rr_table_word(table1, 64u), RR_NULL_VIEW_SLOT)];
        Texture2D<float4> t385 = ResourceDescriptorHeap[min(rr_table_word(table1, 32u), RR_NULL_VIEW_SLOT)];
        RWTexture2D<float4> u44 = ResourceDescriptorHeap[min(rr_table_word(table1, 160u), RR_NULL_VIEW_SLOT)];

        uint word_in = asuint(t366.Load(int3(int2(p), 0)).x);
        float r = rr_sample_dir_radius(t385, p, inv_size, uv);

        float rx, ry;
        rr_load_dir_radii(table0, table1, p, r, rx, ry);
        float sx = rx + 0.25f * (r - rx);
        float sy = ry + 0.25f * (r - ry);
        bool imm_copy = (sy < 0.5f);

        uint word_out = imm_copy ? word_in : (word_in & 0xfffu);
        u44[p] = asfloat(word_out).xxxx;

        if (!imm_copy)
        {
            bool big_s = (max(sx, sy) > 3.0f);
            // `v = ((P & 255) / 255.0)^2` is strictly injective over 0..=255,
            // so comparing the raw visibility byte is bit-exact for `v_j != v_f`.
            lane_entry = (word_in & 255u)
                | RR_DIR_SURVIVING
                | (big_s ? RR_DIR_BIG_RADIUS : 0u);
        }
    }

    // All 64 lanes unconditionally participate in the single group barrier so
    // partially out-of-bounds edge groups never diverge across 32-lane waves.
    gs_lane[lane] = lane_entry;
    GroupMemoryBarrierWithGroupSync();

    if (lane == 0u)
    {
        bool found = false;
        uint first_v = 0u;
        bool first_big = false;
        bool disagree = false;

        for (uint j = 0u; j < 64u; ++j)
        {
            uint entry = gs_lane[j];
            if ((entry & RR_DIR_SURVIVING) == 0u)
            {
                continue;
            }
            uint v_byte = entry & 255u;
            if (!found)
            {
                found = true;
                first_v = v_byte;
                first_big = (entry & RR_DIR_BIG_RADIUS) != 0u;
                if (!first_big)
                {
                    break;
                }
            }
            else if (v_byte != first_v)
            {
                disagree = true;
                break;
            }
        }

        if (found && first_big && disagree)
        {
            rr_dir_update_aux_tile(table0, table1, t16, gid.xy);
        }
    }
}
