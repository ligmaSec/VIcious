// 0ea6fac38d096770, compute (64 x 1 x 1): RR-bypass one-tap local shadowmask (LDS packed).
#include "local_shadowmask_onetap.hlsli"

[numthreads(64, 1, 1)]
void main(uint3 group_id : SV_GroupID, uint lane : SV_GroupIndex)
{
    uint x = lane & 7u;
    if ((x & 1u) != 0u) {
        return;
    }
    uint y = lane >> 3u;
    uint g = group_id.x + ud[1].w;

    LocalShadowContext ctx = rr_load_local_shadow_context(g);
    uint2 a = uint2(ctx.ax + (x >> 1u), ctx.ay + y);

    float v0;
    float v1;
    if (ctx.c == 0xffffffffu) {
        v0 = 0.0f;
        v1 = 0.0f;
    } else if (ctx.c <= 255u) {
        v0 = float(ctx.c) / 15.0f;
        v1 = v0;
    } else {
        RWTexture2D<float4> u43 = ResourceDescriptorHeap[min(ctx.tl_atlas_in, RR_NULL_VIEW_SLOT)];
        uint z = asuint(u43[a].x);
        if (ctx.h == 0u) {
            v0 = float(z) / 255.0f;
            v1 = v0;
        } else {
            v0 = float(z & 15u) / 15.0f;
            v1 = float((z >> 4u) & 15u) / 15.0f;
        }
    }

    uint q0 = rr_quantize(ctx.d * f16tof32(f32tof16(v0)));
    uint q1 = rr_quantize(ctx.d * f16tof32(f32tof16(v1)));
    RWTexture2D<float4> u44 = ResourceDescriptorHeap[min(ctx.tl_atlas_out, RR_NULL_VIEW_SLOT)];
    u44[a] = asfloat(q0 | (q1 << 4u)).xxxx;
}
