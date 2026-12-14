// 1963cfb471a3cf19, compute (64 x 1 x 1): RR-bypass one-tap local shadowmask (standard packed).
#include "local_shadowmask_onetap.hlsli"

[numthreads(64, 1, 1)]
void main(uint3 group_id : SV_GroupID, uint lane : SV_GroupIndex)
{
    uint x = lane & 7u;
    uint y = lane >> 3u;
    uint g = group_id.x + ud[1].w;
    uint rec = (g << 1u) + (x >> 2u);

    LocalShadowContext ctx = rr_load_local_shadow_context(rec);
    uint2 a = uint2(ctx.ax | (x & 3u), ctx.ay + y);

    float lo;
    float hi;
    if (ctx.c <= 255u) {
        lo = float(ctx.c) / ctx.d;
        hi = lo;
    } else {
        RWTexture2D<float4> u43 = ResourceDescriptorHeap[min(ctx.tl_atlas_in, RR_NULL_VIEW_SLOT)];
        uint z = asuint(u43[a].x);
        if (ctx.h == 0u) {
            lo = float(z) / 255.0f;
            hi = lo;
        } else {
            lo = float(z & 15u) / 15.0f;
            hi = float((z >> 4u) & 15u) / 15.0f;
        }
    }

    uint out_u = rr_quantize(ctx.d * lo) | (rr_quantize(ctx.d * hi) << 4u);
    RWTexture2D<float4> u44 = ResourceDescriptorHeap[min(ctx.tl_atlas_out, RR_NULL_VIEW_SLOT)];
    u44[a] = asfloat(out_u).xxxx;
}
