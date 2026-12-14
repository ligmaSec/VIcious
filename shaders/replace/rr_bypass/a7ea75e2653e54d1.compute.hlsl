// a7ea75e2653e54d1, compute (64 x 1 x 1): RR-bypass one-tap local shadowmask (LDS unpacked).
#include "local_shadowmask_onetap.hlsli"

[numthreads(64, 1, 1)]
void main(uint3 group_id : SV_GroupID, uint lane : SV_GroupIndex)
{
    uint x = lane & 7u;
    uint y = lane >> 3u;
    uint g = group_id.x + ud[1].w;

    LocalShadowContext ctx = rr_load_local_shadow_context(g);
    uint2 a = uint2(ctx.ax + x, ctx.ay + y);

    float v;
    if (ctx.c == 0xffffffffu) {
        v = 0.0f;
    } else if (ctx.c <= 255u) {
        v = float(ctx.c) / 255.0f;
    } else {
        RWTexture2D<float4> u43 = ResourceDescriptorHeap[min(ctx.tl_atlas_in, RR_NULL_VIEW_SLOT)];
        uint z = asuint(u43[a].x);
        v = (ctx.h == 0u) ? (float(z) / 255.0f) : (float(z & 15u) / 15.0f);
    }

    float vh = f16tof32(f32tof16(v));
    uint out_u = rr_quantize(ctx.d * vh);
    RWTexture2D<float4> u44 = ResourceDescriptorHeap[min(ctx.tl_atlas_out, RR_NULL_VIEW_SLOT)];
    u44[a] = asfloat(out_u).xxxx;
}
