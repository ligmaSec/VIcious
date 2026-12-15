#include "heap_constants.hlsli"
// Diffusion and heat shimmer share a composite. Even with shimmer disabled,
// keep diffusion, the full-resolution alpha and both half-resolution formats.
cbuffer UserData : register(b0, space0) { uint4 ud[2]; };
ByteAddressBuffer _tables : register(t252, space1);
ByteAddressBuffer _shifts : register(t253, space1);
SamplerState _s0 : register(s0, space0); // linear clamp
SamplerState _s1 : register(s1, space0); // linear wrap
SamplerState _s2 : register(s2, space0); // point clamp

uint table_entry(uint table, uint byteOff)
{
    return _tables.Load(((table + byteOff) >> 5u) << 2u);
}

// Use indirect numbering throughout. Direct dispatch omits B0 (tile list).
uint entry_b(uint index)
{
    return table_entry(ud[1].y, (index + HEAT_HAZE_INDIRECT - 1u) * 32u);
}

uint slot_b(uint index)
{
    return min(entry_b(index), LARP_HEAP_LIMIT);
}

uint raw_word(uint entry, uint off)
{
    ByteAddressBuffer buf = ResourceDescriptorHeap[min(entry, LARP_HEAP_LIMIT)];
    uint shift = _shifts.Load(min(entry, 2097151u) << 2u);
    uint addr = off <= 0xffffffffu - shift ? min(off + shift, 2147483584u) : 2147483584u;
    return buf.Load(addr);
}

ByteAddressBuffer constants(uint entry, out uint base)
{
    bool hi = (entry >> 31u) != 0u;
    base = hi ? entry << 4u : 0u;
    return ResourceDescriptorHeap[min(hi ? LARP_HEAP_VIEW_SLOT : entry, LARP_HEAP_LIMIT)];
}

float4 row(ByteAddressBuffer buf, uint base, uint off)
{
    return asfloat(buf.Load4(min(base + off, 2147483584u)));
}

uint2 pixel_coord(uint3 gid, uint gi, ByteAddressBuffer K, uint kBase, bool enhanced)
{
    // Enhanced mode derives 2x2 pixel quads directly from SV_GroupIndex (`gi`).
    // Under SM 6.6 1D quad guarantees (`[numthreads(64, 1, 1)]`), every four
    // consecutive group indices `4k..4k+3` form one 4-lane wave quad in order
    // (`q..q+3`), so all 64 pixels of the 8x8 tile are covered 1-to-1 and
    // quad-local derivatives (`q+1 = +X`, `q+2 = +Y`) stay exact even if a GPU
    // assigns quads non-contiguously across Wave32 waves.
    // Legacy mode keeps the title's row-major 8x8 tile layout.
    uint2 local;
    if (enhanced)
    {
        uint qIdx = gi >> 2u;
        local = uint2(((qIdx & 3u) << 1u) | (gi & 1u), ((qIdx >> 2u) << 1u) | ((gi >> 1u) & 1u));
    }
    else
    {
        uint lane = (WaveReadLaneFirst(gi) & ~31u) + WaveGetLaneIndex();
        local = uint2(lane & 7u, (lane >> 3u) & 7u);
    }
#if HEAT_HAZE_INDIRECT
    uint g = gid.x + ud[1].z;
    uint2 factors = K.Load2(min(kBase + 0xd0u, 2147483584u));
    uint listIndex = factors.x * factors.y + (g >> 2u);
    Buffer<float4> tileBuf = ResourceDescriptorHeap[slot_b(0)];
    uint packed = WaveReadLaneFirst(asuint(tileBuf[min(listIndex, 134217727u)].x));
    uint2 tile = uint2(packed & 65535u, packed >> 16u);
    uint2 quad = uint2((g ^ (g >> 1u)) & 1u, (g >> 1u) & 1u) * 8u;
    return tile * 2u + quad + local;
#else
    return gid.xy * 8u + local;
#endif
}

float linear_depth(float deviceZ, float2 depthConsts)
{
    float z = depthConsts.x / (1.0 + depthConsts.y - deviceZ);
    // Keep comparisons between two far-plane samples finite.
    return isfinite(z) ? clamp(z, 0.0, 1e10) : 1e10;
}

bool excluded(uint2 pixel, uint2 maskBounds)
{
    Texture2D<float4> bits = ResourceDescriptorHeap[min(table_entry(ud[1].x, 0x8e0), LARP_HEAP_LIMIT)];
    uint2 at = min(uint2(pixel.x, pixel.y >> 4u), maskBounds);
    return (asuint(bits[at].x) & (1u << (pixel.y & 15u))) != 0u;
}

// Return the fraction of a shift safe to use across the full 5-tap half-res
// cubic reconstruction footprint (exact 12 half-res texels: 4x2 horizontal +
// 2x2 vertical tips). Each half-res texel covers a 2x2 full-res block, read
// via one full-res GatherRed on A60 plus two masked rows on A71.
float half_texel_safety(int2 h, float linearZ, float2 invSize, uint2 maskBounds, float2 depthConsts,
                        Texture2D<float4> depth, Texture2D<float4> bits)
{
    uint2 p0 = uint2(h) * 2u;
    uint mask = 3u << (p0.y & 15u);
    uint yRow = p0.y >> 4u;
    uint2 b0 = min(uint2(p0.x, yRow), maskBounds);
    uint2 b1 = min(uint2(p0.x + 1u, yRow), maskBounds);
    if (((asuint(bits[b0].x) | asuint(bits[b1].x)) & mask) != 0u)
        return 0.0;
    float4 d = depth.GatherRed(_s2, (float2(p0) + 1.0) * invSize);
    float zMin = min(min(linear_depth(d.x, depthConsts), linear_depth(d.y, depthConsts)),
                     min(linear_depth(d.z, depthConsts), linear_depth(d.w, depthConsts)));
    if (zMin < linearZ * 0.92)
        return 0.0;
    return smoothstep(0.90, 0.98, zMin / max(linearZ, 1e-6));
}

float foreground_safety(float2 testUV, float linearZ, float2 size, float2 invSize, uint2 maskBounds, float2 depthConsts)
{
    Texture2D<float4> depth = ResourceDescriptorHeap[min(table_entry(ud[1].x, 0x780), LARP_HEAP_LIMIT)];
    Texture2D<float4> bits = ResourceDescriptorHeap[min(table_entry(ud[1].x, 0x8e0), LARP_HEAP_LIMIT)];
    float2 halfSize = 0.5 * size;
    int2 halfMax = max(int2(1, 1), int2(halfSize)) - 1;
    int2 i = int2(floor(testUV * halfSize - 0.5));
    float s = 1.0;
    [unroll] for (int dy = 0; dy <= 1; ++dy)
    {
        [unroll] for (int dx = -1; dx <= 2; ++dx)
        {
            int2 h = clamp(i + int2(dx, dy), int2(0, 0), halfMax);
            s = min(s, half_texel_safety(h, linearZ, invSize, maskBounds, depthConsts, depth, bits));
        }
    }
    [unroll] for (int dx = 0; dx <= 1; ++dx)
    {
        int2 hTop = clamp(i + int2(dx, -1), int2(0, 0), halfMax);
        int2 hBot = clamp(i + int2(dx, 2), int2(0, 0), halfMax);
        s = min(s, half_texel_safety(hTop, linearZ, invSize, maskBounds, depthConsts, depth, bits));
        s = min(s, half_texel_safety(hBot, linearZ, invSize, maskBounds, depthConsts, depth, bits));
    }
    return s;
}

// These are lane quads, independent of how the host groups screen pixels.
// All callers execute with the entire wave active, including at tile edges.
float4 sample_quad(Texture2D<float4> tex, SamplerState samplerState, float2 v)
{
    uint q = WaveGetLaneIndex() & ~3u;
    float2 origin = WaveReadLaneAt(v, q);
    float2 gx = WaveReadLaneAt(v, q + 1u) - origin;
    float2 gy = WaveReadLaneAt(v, q + 2u) - origin;
    return tex.SampleGrad(samplerState, v, gx, gy);
}

// True 2x2 screen-space quad gradients for the explicit 2x2 quad tile mapping
// used by enhanced mode (q = lane & ~3, q+1 = +X, q+2 = +Y; guaranteed quad-local
// under SM 6.6 Wave32 on NVIDIA, AMD RDNA, and Intel).
// When wrapX is set, unwrap unit-period horizontal seam crossings (+-0.5 turns)
// so spherical turbulence mip selection stays smooth across the azimuth seam.
float4 sample_quad_enhanced(Texture2D<float4> tex, SamplerState samplerState, float2 v, bool wrapX)
{
    uint q = WaveGetLaneIndex() & ~3u;
    float2 origin = WaveReadLaneAt(v, q);
    float2 gx = WaveReadLaneAt(v, q + 1u) - origin;
    float2 gy = WaveReadLaneAt(v, q + 2u) - origin;
    if (wrapX)
    {
        gx.x -= round(gx.x);
        gy.x -= round(gy.x);
    }
    return tex.SampleGrad(samplerState, v, gx, gy);
}

// The authored angular projection uses reduced-range atan and acos in turns.
float2 angular_uv(float3 ray)
{
    float2 a = abs(ray.xy);
    float t = min(a.x, a.y) / max(max(a.x, a.y), 1e-20);
    float s = t * t;
    float az = t * ((((0.0208350997 * s - 0.0851330012) * s + 0.1801410019) * s
                   - 0.3302994967) * s + 0.9998660088);
    if (a.y > a.x || a.x == 0.0) az = 1.570796327 - az;
    if (ray.x < 0.0) az = 3.141592654 - az;
    if (ray.y < 0.0) az = -az;
    float z = saturate(abs(ray.z));
    float polar = sqrt(1.0 - z) * (((-0.0187292993 * z + 0.0742610022) * z - 0.2121143937) * z + 1.5707287788);
    if (ray.z < 0.0) polar = 3.141592654 - polar;
    return float2(az, polar) * 0.1591549367;
}

float2 layer_noise(Texture2D<float4> tex, float2 angle, float4 t0, float4 t1, bool enhanced)
{
    float2 c0 = angle * t0.xy + t0.zw;
    float2 c1 = angle * t1.xy + t1.zw;
    if (enhanced)
        return sample_quad_enhanced(tex, _s1, c0, true).xy + sample_quad_enhanced(tex, _s1, c1, true).xy - 1.0;
    return sample_quad(tex, _s1, c0).xy + sample_quad(tex, _s1, c1).xy - 1.0;
}

float2 displacement(float2 uv, float2 projection, ByteAddressBuffer K, uint kBase,
                    float2 D0, float2 D1, float2 D2, float amplitude, float alpha, bool enhanced)
{
    uint vBase;
    ByteAddressBuffer V = constants(entry_b(14), vBase);
    float2 clip = (uv * float2(2, -2) + float2(-1, 1)) * projection;
    float3 ray = normalize(row(V, vBase, 0x80).xyz * clip.x + row(V, vBase, 0x90).xyz * clip.y
                         - row(V, vBase, 0xa0).xyz);
    float2 angle = angular_uv(ray);
    float4 T00 = row(K, kBase, 0x20), T01 = row(K, kBase, 0x30);
    float4 T10 = row(K, kBase, 0x50), T11 = row(K, kBase, 0x60);
    Texture2D<float4> noiseTex = ResourceDescriptorHeap[slot_b(7)];
    float2 N0 = layer_noise(noiseTex, angle, T00, T01, enhanced);
    float2 N1 = layer_noise(noiseTex, angle, T10, T11, enhanced);
    float2 N2 = layer_noise(noiseTex, angle, row(K, kBase, 0x80), row(K, kBase, 0x90), enhanced);
    float2 delta = N0 * D0 + N1 * D1 + N2 * D2;
    if (enhanced)
    {
        // Advect a narrower pair of counter-moving eddies with the three
        // plumes. Use exact integer horizontal repeat counts and wrapped
        // gradients so the spherical +-0.5 azimuth seam stays continuous.
        float2 plume = N0 * 0.55 + N1 * 0.35 + N2 * 0.10;
        float2 warped = angle + plume * 0.015;
        float freqX0 = round(max(abs(T00.x) * 3.0, 1.0)) * (T00.x < 0.0 ? -1.0 : 1.0);
        float freqX1 = round(max(abs(T01.x) * 3.0, 1.0)) * (T01.x < 0.0 ? -1.0 : 1.0);
        float2 eddy0 = float2(warped.x * freqX0, warped.y * (T00.y * 0.72)) + T00.zw * 1.85 + T10.zw * 0.90;
        float2 eddy1 = float2(warped.x * freqX1, warped.y * (T01.y * 0.72)) + T01.zw * 2.10 - T11.zw * 0.70;
        float2 eddy = sample_quad_enhanced(noiseTex, _s1, eddy0, true).xy
                    - sample_quad_enhanced(noiseTex, _s1, eddy1, true).xy;
        float2 curl = float2(eddy.y, -eddy.x) * max(abs(D0), max(abs(D1), abs(D2)));
        float2 shape = lerp(float2(1.18, 0.86), float2(1.05, 1.22), saturate(alpha));
        float grazingBoost = 1.0 + 0.30 * exp(-18.0 * ray.z * ray.z) + 0.25 * saturate(alpha);
        float maxShift = max(amplitude * 2.0, 0.008);
        delta = clamp(lerp(delta, curl, 0.30) * shape * grazingBoost, -maxShift, maxShift);
    }
    return delta;
}

float attenuation(float2 sampleUV, float2 distortedUV, float2 invSize, float linearZ, uint screen)
{
    Texture2D<float4> gatherDepth = ResourceDescriptorHeap[slot_b(9)];
    Texture2D<float4> refDepth = ResourceDescriptorHeap[slot_b(5)];
    float2 g = sampleUV - invSize;
    float4 d = gatherDepth.GatherRed(_s2, g);
    d = max(d, gatherDepth.GatherRed(_s2, g + float2(4.0 * invSize.x, 0)));
    d = max(d, gatherDepth.GatherRed(_s2, g + float2(0, 4.0 * invSize.y)));
    d = max(d, gatherDepth.GatherRed(_s2, g + 4.0 * invSize));
    float nearest = max(0.0, max(max(d.x, d.y), max(d.z, d.w)));
    float2 secondary = asfloat(uint2(raw_word(screen, 0x08), raw_word(screen, 0x0c)));
    float referenceZ = refDepth.SampleLevel(_s0, distortedUV, 0).x;
    return saturate(0.5 * (min(linearZ, linear_depth(nearest, secondary)) - referenceZ));
}

float3 diffuse(float3 base, float3 color1, float3 color2, float2 weights)
{
    return lerp(lerp(base, color1, weights.x), color2, weights.y);
}

// Combine the two inner cubic weights into one linear sample per axis.
// Omit the corners and normalize the five remaining weights.
float3 cubic_cross(Texture2D<float4> tex, float2 uv, float2 size)
{
    float2 halfSize = 0.5 * size;
    float2 p = uv * halfSize;
    float2 i = floor(p - 0.5);
    float2 f = p - (i + 0.5);
    float2 w0 = f * f - 0.5 * (f * f * f + f);
    float2 w1 = 1.0 - 2.5 * f * f + 1.5 * f * f * f;
    float2 w3 = 0.5 * f * (f * f - f);
    float2 w12 = 1.0 - w0 - w3;
    float2 lo = (i - 0.5) / halfSize;
    float2 mid = (i + 0.5 + (w12 - w1) / w12) / halfSize;
    float2 hi = (i + 2.5) / halfSize;
    float3 sum = tex.SampleLevel(_s0, float2(mid.x, lo.y), 0).rgb * (w12.x * w0.y)
               + tex.SampleLevel(_s0, float2(lo.x, mid.y), 0).rgb * (w0.x * w12.y)
               + tex.SampleLevel(_s0, mid, 0).rgb * (w12.x * w12.y)
               + tex.SampleLevel(_s0, float2(hi.x, mid.y), 0).rgb * (w3.x * w12.y)
               + tex.SampleLevel(_s0, float2(mid.x, hi.y), 0).rgb * (w12.x * w3.y);
    float weight = w12.x * (w0.y + w12.y + w3.y) + (w0.x + w3.x) * w12.y;
    return max(0.0, sum / weight);
}

uint pack_rgb9e5(float3 rgb)
{
    float3 c = clamp(rgb, 0.0, 65408.0);
    float peak = max(exp2(-16.0), max(c.r, max(c.g, c.b)));
    uint e = (asuint(peak) + 0x07804000u) & 0x7f800000u;
    uint3 mantissa = asuint(c + asfloat(e)) & 511u;
    return ((e << 4u) + 0x10000000u) | mantissa.r | (mantissa.g << 9u) | (mantissa.b << 18u);
}

[WaveSize(32)]
[numthreads(64, 1, 1)]
void main(uint3 gid : SV_GroupID, uint gi : SV_GroupIndex)
{
    uint mode = ud[0].x;
    bool enhanced = mode == 2u;
    uint globals = table_entry(ud[1].x, 0x120);
    uint screen = entry_b(1);
    uint pBase, kBase;
    ByteAddressBuffer P = constants(table_entry(ud[1].x, 0xca0), pBase);
    ByteAddressBuffer K = constants(entry_b(15), kBase);
    float4 projection = row(P, pBase, 0x1a0);
    float2 size = asfloat(uint2(raw_word(screen, 0x44), raw_word(screen, 0x48)));
    float2 invSize = asfloat(uint2(raw_word(screen, 0x4c), raw_word(screen, 0x50)));
    uint2 pixel = pixel_coord(gid, gi, K, kBase, enhanced);
    float2 uv = (float2(pixel) + 0.5) * invSize;
    bool inside = all(pixel < uint2(size));
    uint2 maskBounds = max(1u, uint2(raw_word(globals, 0x384), raw_word(globals, 0x388))) - 1u;
    Texture2D<float4> depth = ResourceDescriptorHeap[min(table_entry(ud[1].x, 0x780), LARP_HEAP_LIMIT)];
    float linearZ = linear_depth(depth[pixel].x, projection.zw);
    bool skip = excluded(pixel, maskBounds);
    float2 deltaUV = 0.0;
    float hazeBlend = 0.0;
    float3 strength = 0.0;
    float4 overrideAndMotion = 0.0;

    // Keep whole waves active until every SampleGrad has its quad inputs.
    [branch] if (mode != 1u && WaveActiveAnyTrue(inside && !skip))
    {
        Texture2D<float4> hazeMask = ResourceDescriptorHeap[slot_b(2)];
        float4 maskSample = enhanced ? sample_quad_enhanced(hazeMask, _s0, uv, false) : sample_quad(hazeMask, _s0, uv);
        float4 m = maskSample * float4(linearZ > row(K, kBase, 0x00));
        float4 r = row(K, kBase, 0x10), g = row(K, kBase, 0x40), b = row(K, kBase, 0x70);
        float2 a = row(K, kBase, 0xa0).xy;
        overrideAndMotion = row(K, kBase, 0xc0);
        strength = lerp(float3(r.x, g.x, b.x), float3(r.y, g.y, b.y), m.rgb);
        strength = lerp(strength, overrideAndMotion.xyz, lerp(a.x, a.y, m.a));
        float2 D0 = strength.r * r.zw, D1 = strength.g * g.zw, D2 = strength.b * b.zw;
        float2 peak = max(abs(D0), max(abs(D1), abs(D2)));
        float amplitude = max(peak.x, peak.y);
        bool hasNoise = inside && !skip && amplitude > 1e-5;
        [branch] if (WaveActiveAnyTrue(hasNoise))
        {
            float2 shift = displacement(uv, projection.xy, K, kBase, D0, D1, D2, amplitude, m.a, enhanced);
            if (hasNoise) deltaUV = shift;
        }
        float2 range = asfloat(P.Load2(min(pBase + 0xb60u, 2147483584u)));
        if (!skip) hazeBlend = saturate((amplitude - range.x) / (range.y - range.x));
    }

    if (!inside) return;
    if (!all(isfinite(deltaUV)) || !isfinite(hazeBlend)) hazeBlend = 0.0;
    if (enhanced && hazeBlend > 0.0)
    {
        float safety = foreground_safety(uv + deltaUV, linearZ, size, invSize, maskBounds, projection.zw);
        if (safety < 0.5)
            safety = 0.45 * foreground_safety(uv + 0.45 * deltaUV, linearZ, size, invSize, maskBounds, projection.zw);
        deltaUV *= safety;
        hazeBlend *= safety;
        // A shortened shift can land on a different, thinner silhouette.
        if (safety > 0.0 && safety < 1.0 &&
            foreground_safety(uv + deltaUV, linearZ, size, invSize, maskBounds, projection.zw) < 0.5)
            hazeBlend = 0.0;
    }

    // Only this invocation owns this full-resolution pixel. All off-centre
    // scene reads below come from the separate half-resolution input.
    RWTexture2D<float4> fullColor = ResourceDescriptorHeap[slot_b(12)];
    float4 original = fullColor[pixel];
    Texture2D<float4> diffStrength = ResourceDescriptorHeap[slot_b(4)];
    float diffusion = diffStrength[pixel].x;
    float2 distortedUV = uv;
    [branch] if (hazeBlend > 0.0)
    {
        distortedUV += deltaUV;
        RWTexture2D<float4> motionVec = ResourceDescriptorHeap[slot_b(11)];
        float4 motion = motionVec[pixel];
        float factor = asfloat(raw_word(globals, 0x614)) * overrideAndMotion.w * hazeBlend;
        motion.xy = lerp(motion.xy, size * (invSize * motion.xy - deltaUV), factor);
        motionVec[pixel] = motion;
        float addedDiffusion = saturate(dot(strength, row(K, kBase, 0xb0).xyz));
        diffusion = max(diffusion, addedDiffusion * (enhanced ? 0.45 : 1.0));
    }

    Buffer<float4> jitterBuf = ResourceDescriptorHeap[min(table_entry(ud[1].x, 0x1e0), LARP_HEAP_LIMIT)];
    uint plane = raw_word(globals, 0x5f0) & 7u;
    uint index = (pixel.x & 127u) | ((pixel.y & 127u) << 7u) | (plane << 14u);
    uint seed = asuint(jitterBuf[index].x);
    float2 jitter = (float2(seed & 255u, (seed >> 8u) & 255u) + 0.5) / 256.0 - 0.5;
    float2 sampleUV = distortedUV + row(P, pBase, 0x9c0).w * invSize * jitter;
    Texture2D<float4> diffColor1 = ResourceDescriptorHeap[slot_b(3)];
    Texture2D<float4> diffColor2 = ResourceDescriptorHeap[slot_b(8)];
    float3 color1 = diffColor1.SampleLevel(_s0, sampleUV, 0).rgb;
    float3 color2 = diffColor2.SampleLevel(_s0, sampleUV, 0).rgb;
    if (!skip) diffusion *= attenuation(sampleUV, distortedUV, invSize, linearZ, screen);
    float threshold = row(P, pBase, 0xb20).z;
    float2 weights = saturate(float2(diffusion, diffusion - threshold) / float2(threshold, 1.0 - threshold));
    float3 full = diffuse(original.rgb, color1, color2, weights);

    Texture2D<float4> halfInput = ResourceDescriptorHeap[slot_b(6)];
    float3 refracted = 0.0;
    [branch] if (hazeBlend > 0.0)
    {
        refracted = cubic_cross(halfInput, distortedUV, size);
        if (enhanced)
        {
            float2 disp = clamp(deltaUV * 0.06, -0.45 * invSize, 0.45 * invSize);
            float2 redUV = distortedUV - disp, blueUV = distortedUV + disp;
            if (foreground_safety(redUV, linearZ, size, invSize, maskBounds, projection.zw) >= 0.5)
                refracted.r = cubic_cross(halfInput, redUV, size).r;
            if (foreground_safety(blueUV, linearZ, size, invSize, maskBounds, projection.zw) >= 0.5)
                refracted.b = cubic_cross(halfInput, blueUV, size).b;
        }
        if (!all(isfinite(refracted))) refracted = original.rgb;
        full = lerp(full, refracted, hazeBlend * (1.0 - diffusion));
    }
    float3 outFull = enhanced ? (all(isfinite(full)) ? max(0.0, full) : original.rgb) : full;
    fullColor[pixel] = float4(outFull, original.a);

    if (((pixel.x | pixel.y) & 1u) == 0u)
    {
        uint2 hp = pixel >> 1u;
        float3 halfColor = diffuse(halfInput[hp].rgb, color1, color2, weights);
        if (hazeBlend > 0.0) halfColor = lerp(halfColor, refracted, hazeBlend);
        if (enhanced) halfColor = all(isfinite(halfColor)) ? max(0.0, halfColor) : original.rgb;
        if ((asuint(row(P, pBase, 0x960).w) & 0x20u) != 0u)
        {
            RWTexture2D<float4> packedOut = ResourceDescriptorHeap[slot_b(13)];
            packedOut[hp] = float4(asfloat(pack_rgb9e5(halfColor)), 0, 0, 0);
        }
        else
        {
            RWTexture2D<float4> halfOut = ResourceDescriptorHeap[slot_b(10)];
            halfOut[hp] = float4(halfColor, 0);
        }
    }
}
