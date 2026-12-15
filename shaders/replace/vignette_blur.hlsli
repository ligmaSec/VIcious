#include "heap_constants.hlsli"
// Gaussian vignette passes. Resolve the whole table before the ellipse test:
// lane zero may be inactive on either side of the split.
cbuffer UserData : register(b0, space0)
{
    uint4 ud[3];
};

SamplerState s0 : register(s0, space0); // linear clamp
SamplerState s1 : register(s1, space0); // point clamp
ByteAddressBuffer t_tables : register(t252, space1);

struct PSInput
{
    noperspective float4 pos : SV_Position;
    linear float2 uv : TEXCOORD0;
};

static const uint HEAP_VIEW_SLOT = LARP_HEAP_VIEW_SLOT;
static const uint NULL_VIEW_SLOT = LARP_HEAP_LIMIT;
static const uint RAW_MAX_OFFSET = 2147483584u;
static const float E = asfloat(0x38d1b717u);

uint table_word(uint base, uint offset)
{
    return t_tables.Load(((base + offset) >> 5u) << 2u);
}

uint buffer_slot(uint d)
{
    return min((d >> 31u) != 0u ? HEAP_VIEW_SLOT : d, NULL_VIEW_SLOT);
}

float4 param_block(ByteAddressBuffer params, uint bias, uint offset)
{
    return asfloat(params.Load4(min(bias + offset, RAW_MAX_OFFSET)));
}

precise float Z(float a, float b)
{
    return (a == 0.0f || b == 0.0f) ? 0.0f : a * b;
}

precise float neg(float a)
{
    return -0.0f - a;
}

precise float vignette(Texture1D<float4> lut, float2 uv, float2 scale, float strength,
                       float4 c64, float4 c80)
{
    const float K = asfloat(0x3e22f983u);
    const float T = asfloat(0x40c90fdbu);
    float x = Z(uv.x - c64.x, 1.0f / scale.x);
    float y = Z(uv.y - c64.y, 1.0f / scale.y);

    float a = c80.z;
    float q = (a == 0.0f) ? 0.0f : a * K;
    float r = mad(a, K, neg(trunc(q)));
    float f = (r == 0.0f) ? r : r - round(r);
    float theta = f * T;
    float co = (abs(f) == 0.25f) ? 0.0f : cos(theta);
    float si = (abs(f) == 0.5f) ? 0.0f : sin(theta);

    float X = Z(scale.x, Z(c64.z, mad(x, co, neg(Z(si, y)))));
    float Y = Z(scale.y, Z(c64.w, mad(co, y, Z(x, si))));
    float radius = sqrt(mad(X, X, Y * Y));
    float t = saturate(Z(radius - c80.x, 1.0f / c80.y));
    return saturate(Z(lut.Sample(s0, t).a, strength));
}

#ifdef VIGNETTE_AXIS
ByteAddressBuffer t_shifts : register(t253, space1);

uint raw_bias(uint d)
{
    return (d >> 31u) != 0u ? (d << 4u) : t_shifts.Load(min(d, 2097151u) << 2u);
}

uint raw_addr(uint bias, uint r)
{
    uint sum = bias + r;
    return min(sum < bias ? r : sum, RAW_MAX_OFFSET);
}

precise float2 tap_coord(float2 uv, float2 scale, float d)
{
    uv[VIGNETTE_AXIS] = mad(scale[VIGNETTE_AXIS], d, uv[VIGNETTE_AXIS]);
    return uv;
}

precise float4 main(PSInput input) : SV_Target0
{
    uint base = ud[2].x;
    uint tapWord = table_word(base, 0u);
    uint boundaryWord = table_word(base, 32u);
    uint tapBias = raw_bias(tapWord);
    uint boundaryBias = raw_bias(boundaryWord);
    // These two views are only used outside the ellipse. Keep them safe even
    // if the optimizer moves handle creation to the first use.
    ByteAddressBuffer taps = ResourceDescriptorHeap[NonUniformResourceIndex(buffer_slot(tapWord))];
    ByteAddressBuffer boundaries = ResourceDescriptorHeap[NonUniformResourceIndex(buffer_slot(boundaryWord))];
    Texture1D<float4> lut = ResourceDescriptorHeap[min(table_word(base, 64u), NULL_VIEW_SLOT)];
    Texture2D<float4> image = ResourceDescriptorHeap[min(table_word(base, 96u), NULL_VIEW_SLOT)];
    uint paramWord = table_word(base, 128u);
    uint paramBias = (paramWord >> 31u) != 0u ? (paramWord << 4u) : 0u;
    ByteAddressBuffer params = ResourceDescriptorHeap[buffer_slot(paramWord)];

    float2 uv = input.uv;
    float4 c64 = param_block(params, paramBias, 64u);
    float4 c80 = param_block(params, paramBias, 80u);
    float4 c0 = param_block(params, paramBias, 0u);
    float4 c16 = param_block(params, paramBias, 16u);
    float w = vignette(lut, uv, c0.xy, c16.x, c64, c80);
    [branch]
    if (E > w)
        return float4(image.SampleLevel(s1, uv, 0.0f).rgb, 1.0f);

    int j = int(Z(Z(0.5f, w), -3.0f + c0.w));
    uint offset = uint(j) * 4u;
    int i = asint(boundaries.Load(raw_addr(boundaryBias, offset)));
    int end = asint(boundaries.Load(raw_addr(boundaryBias, offset + 4u)));
    float3 acc = 0.0f;
    if (i < end)
    {
        float lod = param_block(params, paramBias, 112u).z;
        uint count = 0u;
        [loop]
        while (true)
        {
            uint tap = uint(i) * 8u;
            float d = asfloat(taps.Load(raw_addr(tapBias, tap)));
            float weight = asfloat(taps.Load(raw_addr(tapBias, tap + 4u)));
            ++i;
            float3 plus = image.SampleLevel(s0, tap_coord(uv, c0.xy, d), lod).rgb;
            float3 minus = image.SampleLevel(s0, tap_coord(uv, c0.xy, neg(d)), lod).rgb;
            acc = mad(minus + plus, weight, acc);
            if (i == end)
                break;
            ++count;
            if (count >= 128u)
            {
                discard;
                return float4(0.0f, 0.0f, 0.0f, 1.0f);
            }
        }
    }
    return float4(acc, 1.0f);
}
#endif
