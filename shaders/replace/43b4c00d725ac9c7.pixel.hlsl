// 43b4c00d725ac9c7, pixel: PS_GaussianAberrativePrePassWithVignette.
#include "vignette_blur.hlsli"

precise float4 main(PSInput input) : SV_Target0
{
    uint base = ud[2].x;
    Texture1D<float4> lut = ResourceDescriptorHeap[min(table_word(base, 0u), NULL_VIEW_SLOT)];
    Texture2D<float4> image = ResourceDescriptorHeap[min(table_word(base, 32u), NULL_VIEW_SLOT)];
    uint paramWord = table_word(base, 64u);
    uint paramBias = (paramWord >> 31u) != 0u ? (paramWord << 4u) : 0u;
    ByteAddressBuffer params = ResourceDescriptorHeap[buffer_slot(paramWord)];

    float2 uv = input.uv;
    float4 c0 = param_block(params, paramBias, 0u);
    float4 c16 = param_block(params, paramBias, 16u);
    float4 c64 = param_block(params, paramBias, 64u);
    float4 c80 = param_block(params, paramBias, 80u);
    float w = vignette(lut, uv, c0.xy, c16.x, c64, c80);
    [branch]
    if (E > w)
        return image.SampleLevel(s1, uv, 0.0f);

    float4 c32 = param_block(params, paramBias, 32u);
    float4 c48 = param_block(params, paramBias, 48u);
    float2 delta = c64.xy - uv;
    float inv = 1.0f / max(E, sqrt(mad(delta.x, delta.x, delta.y * delta.y)));
    float amp = Z(c48.x, w);
    float ox = Z(Z(delta.x, inv) * 0.5f, amp);
    float oy = Z(Z(delta.y, inv) * 0.5f, amp);
    float4 minus = image.Sample(s0, mad(c0.xy, float2(neg(ox), neg(oy)), uv));
    float4 plus = image.Sample(s0, mad(c0.xy, float2(ox, oy), uv));

    float3 rgb;
    if (asuint(c32.w) == 0u)
    {
        rgb = mad(c32.xyz, minus.rgb - plus.rgb, plus.rgb);
    }
    else
    {
        const float A = asfloat(0x3e82b6aeu);
        const float B = asfloat(0x3ee4c2f8u);
        const float G = asfloat(0x3e988659u);
        float3 mid = image.Sample(s0, uv).rgb;
        rgb = float3(mad(G, minus.r, mad(B, plus.r, A * mid.r)), mid.g, minus.b);
    }
    return float4(rgb, (minus.a + plus.a) * 0.5f);
}
