// One-tap directional-shadow single-pass bypass for DLSS Ray Reconstruction
// (`LARP_RR_BYPASS=1`, portable 1M descriptor heap; gated in `shader_replace::rr_bypass`).
//
// Preserves exact pixel addressing (`8 * GroupID.xy + (x, y)`), UV bounds check,
// radius sampling (`t385@1/1` via static sampler `s0`), immediate-copy full-word
// retention when `r < 0.5`, 12-bit round-trip (`P & 0xfff`) on surviving lanes,
// and logical 64-lane heavy-path selection (`max(rx, ry) > 3` or any surviving
// lane with `k == 0`) + visibility-disagreement `t368@1/4` / `u31@0/60` RMW.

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
        bool imm_copy = (r < 0.5f);

        uint word_out = imm_copy ? word_in : (word_in & 0xfffu);
        u44[p] = asfloat(word_out).xxxx;

        if (!imm_copy)
        {
            float rx, ry;
            rr_load_dir_radii(table0, table1, p, r, rx, ry);

            bool big_r = (max(rx, ry) > 3.0f);
            bool k_zero = (((word_in >> 8u) & 15u) == 0u);
            // `v = ((P & 255) / 255.0)^2` is strictly injective over 0..=255,
            // so comparing the raw visibility byte is bit-exact for `v_j != v_f`.
            lane_entry = (word_in & 255u)
                | RR_DIR_SURVIVING
                | (big_r ? RR_DIR_BIG_RADIUS : 0u)
                | (k_zero ? RR_DIR_CLASS_ZERO : 0u);
        }
    }

    // All 64 lanes unconditionally participate in the single group barrier so
    // partially out-of-bounds edge groups never diverge across 32-lane waves.
    gs_lane[lane] = lane_entry;
    GroupMemoryBarrierWithGroupSync();

    if (lane == 0u)
    {
        bool any_k0 = false;
        bool surv_found = false;
        uint surv_first_v = 0u;
        bool surv_disagree = false;
        bool big_found = false;
        uint big_first_v = 0u;
        bool big_disagree = false;

        for (uint j = 0u; j < 64u; ++j)
        {
            uint entry = gs_lane[j];
            if ((entry & RR_DIR_SURVIVING) == 0u)
            {
                continue;
            }
            uint v_byte = entry & 255u;
            if ((entry & RR_DIR_CLASS_ZERO) != 0u)
            {
                any_k0 = true;
            }
            if (!surv_found)
            {
                surv_found = true;
                surv_first_v = v_byte;
            }
            else if (v_byte != surv_first_v)
            {
                surv_disagree = true;
            }
            if ((entry & RR_DIR_BIG_RADIUS) != 0u)
            {
                if (!big_found)
                {
                    big_found = true;
                    big_first_v = v_byte;
                }
                else if (v_byte != big_first_v)
                {
                    big_disagree = true;
                }
            }
        }

        if (any_k0 ? surv_disagree : big_disagree)
        {
            rr_dir_update_aux_tile(table0, table1, t16, gid.xy);
        }
    }
}
