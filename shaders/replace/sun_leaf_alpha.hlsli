// sun_leaf_alpha.hlsli: alpha test and one-sided decal back-face culling for
// the twenty RTShadowTrace32HQ / RTShadowTrace32TemporalHQ sun-shadow
// replacements. Adapted from zeldapkmn/larp-RT (`60d5d4a`, `bb6e573`,
// GPL-3.0-or-later) with `cand_front` passed explicitly instead of via a
// mutable global.
//
// Console sun-shadow candidate bodies only read world-space UVs when
// `R[r] +4` bit 5 is set; otherwise `R[r] & 7 == 3` commits the whole triangle
// (turning foliage cards into solid triangular shadows) and all other kinds are
// rejected. `sun_alpha_commits()` applies the same vertex-UV barycentric alpha
// test as `trace_shadow_rays.hlsli` (alpha test 1) when `R[r] & 0x3C000 == 0`
// and `R[r] +84 > 0`:
// - Path 2 (`whole == true`, `R[r] & 7 == 3`): commits only where the sampled
//   alpha meets `threshold` (`R[r] +84`), turning solid triangle shadows into
//   per-leaf foliage shadows.
// - Path 3 (`whole == false`, `R[r] & 7 != 3`): matches the title's alpha pass
//   (`3d121c93c7f9a057`, GatherAlphaVBuffer) face rules — rejects hits with
//   `R[r]` bit 9 set, and rejects back-face hits (`!cand_front`) unless the
//   material is two-sided (`R[r]` bit 8 set). One-sided road markings/decals
//   stop shadowing the road underneath while two-sided fences/gratings cast
//   alpha-tested shadows from both sides.
//
// Requires `view_shifts` (`t253, space1`) from the including replacement; adds
// no new root bindings. Any hit-record slot (`geometry`, `uvs`, `image`) at or
// above the portable 1M title-slot bound (`SUN_LEAF_TITLE_LIMIT = 606782u`)
// falls back to returning `whole` instead of clamping to `606782u`, avoiding
// aliasing an unrelated live slot on 2M heaps while keeping all 20 sun-shadow
// replacements active.

#ifndef LARP_SUN_LEAF_ALPHA_INCLUDED
#define LARP_SUN_LEAF_ALPHA_INCLUDED
#include "heap_constants.hlsli"

// Bit 4 (`16u` in console code) marks an 8x8 block whose shadow hits were all
// leaves so the tile-classing pass (`9991e29feaa26e3e`) can throttle its ray
// rate to 1/8 or 1/2 pixels/frame. With alpha-tested per-leaf shadows above,
// throttling makes moving foliage shadows update sluggishly; writing `0u`
// keeps leaf blocks at normal ray rate while leaving uniform-tile throttling
// untouched. Adapted from `808squigg/Fidelity` (`048cf7d7`, GPL-3.0-or-later).
static const uint SUN_LEAF_BLOCK_MARK = 0u;

static const uint SUN_LEAF_TITLE_LIMIT = LARP_TITLE_LIMIT;

ByteAddressBuffer sun_leaf_raw(uint i) { ByteAddressBuffer r = ResourceDescriptorHeap[i]; return r; }
Texture2D<float4> sun_leaf_tex(uint i) { Texture2D<float4> r = ResourceDescriptorHeap[i]; return r; }

// Byte offset through the raw view at heap slot `slot`: adds the slot's
// leading alignment shift from `view_shifts` (`t253`), except on 32-bit wrap.
uint sun_leaf_at(uint slot, uint off)
{
    uint s = view_shifts.Load<uint>(min(slot, 2097151u) * 4);
    uint b = off + s;
    return b < s ? off : b;
}

// Dword at byte `off` of a lane-varying raw buffer view slot.
uint sun_leaf_word(uint slot, uint off)
{
    return sun_leaf_raw(NonUniformResourceIndex(slot)).Load<uint>(sun_leaf_at(slot, (min(off, 2147483584u) >> 2u) * 4));
}

// Dword at byte `off` of the uniform hit-records buffer `R`.
uint sun_leaf_record(uint records, uint off)
{
    return sun_leaf_raw(records).Load<uint>(sun_leaf_at(records, (min(off, 2147483584u) >> 2u) * 4));
}

// Extracts the 27-bit view heap slot from a hit record without clamping.
uint sun_leaf_raw_slot(uint word)
{
    return (word << 5u) >> 5u;
}

// 16-bit vertex index from a cluster's vertex list at byte `at`.
uint sun_leaf_vertex(uint slot, uint at)
{
    uint w = sun_leaf_word(slot, 2147483644u & at);
    return (1u == (1u & (at >> 1u))) ? (w >> 16u) : (65535u & w);
}

// Vertex UV at byte `at` of the UV stream buffer: two f32 values when
// `floats`, else two snorm16 components (clamped to >= -1) scaled by `scale`.
float2 sun_leaf_uv(uint slot, uint at, bool floats, float scale)
{
    uint w = sun_leaf_word(slot, at);
    if (floats)
    {
        return asfloat(uint2(w, sun_leaf_word(slot, ((min(at, 2147483584u) >> 2u) + 1u) * 4)));
    }
    precise float x = float(int(uint(int((w & 65535u) << 16u) >> int(16u)))) / 32767.0f;
    precise float y = float(int(uint(int(((w >> 16u) & 65535u) << 16u) >> int(16u)))) / 32767.0f;
    precise float u = scale * max(x, -1.0f);
    precise float v = scale * max(y, -1.0f);
    return float2(u, v);
}

// Decides whether a candidate on path 2 (`whole == true`, `R[r] & 7 == 3`) or
// path 3 (`whole == false`, `R[r] & 7 != 3`) commits.
bool sun_alpha_commits(bool whole, bool cand_front, uint records, uint at, uint primitive, float2 bary, SamplerState s)
{
    uint kinds = sun_leaf_record(records, at);
    float threshold = asfloat(sun_leaf_record(records, at + 84u));
    if ((0u != (245760u & kinds)) || !(0.0f < threshold))
    {
        return whole;
    }
    // Path 3 matches the title's alpha pass face rules: never commit when
    // bit 9 is set, and on back faces only commit two-sided materials (bit 8).
    if (!whole && ((0u != (512u & kinds)) || (!cand_front && (0u == (256u & kinds)))))
    {
        return false;
    }
    // Resolve the triangle's three vertex indices from the cluster geometry
    // buffer at `R[r] +12`, and pre-check all three newly accessed heap slots
    // against the portable 1M title-slot bound so 2M heaps never clamp into an
    // unrelated live resource.
    uint geometry = sun_leaf_raw_slot(sun_leaf_record(records, at + 12u));
    uint uvs = sun_leaf_raw_slot(sun_leaf_record(records, at + 16u));
    uint image = sun_leaf_raw_slot(sun_leaf_record(records, at + 52u));
    if (geometry >= SUN_LEAF_TITLE_LIMIT || uvs >= SUN_LEAF_TITLE_LIMIT || image >= SUN_LEAF_TITLE_LIMIT)
    {
        return whole;
    }
    uint head0 = sun_leaf_word(geometry, 0u);
    uint head1 = sun_leaf_word(geometry, 4u);
    uint words = ((head0 << 4u) & 2097136u) | 12u;
    uint p = sun_leaf_word(geometry, (primitive << 2u) + words);
    uint cluster = 12u + (32752u & (p >> 17u));
    uint cluster0 = sun_leaf_word(geometry, cluster);
    uint cluster1 = sun_leaf_word(geometry, cluster + 4u);
    uint list = (words + (head1 << 2u)) + ((((cluster0 << 2u) & 65536u) | (65535u & cluster1)) << 1u);
    uint corner0 = sun_leaf_vertex(geometry, list + (254u & (p << 1u)));
    uint corner1 = sun_leaf_vertex(geometry, list + (254u & (p >> 6u)));
    uint corner2 = sun_leaf_vertex(geometry, list + (254u & (p >> 13u)));
    bool swapped = 1u == (1u & (sun_leaf_record(records, at + 4u) >> 6u));
    // Read each vertex UV from the UV stream buffer at `R[r] +16`.
    uint stream = sun_leaf_word(uvs, 12u);
    bool floats = 2u == (15u & stream);
    uint stride = ((60u & (stream >> 3u)) << 8u) >> 8u;
    uint first = 33554428u & (stream >> 7u);
    float scale = floats ? 0.0f : asfloat(sun_leaf_word(uvs, 124u));
    float2 uv0 = sun_leaf_uv(uvs, ((((swapped ? corner2 : corner0) << 8u) >> 8u) * stride) + first, floats, scale);
    float2 uv1 = sun_leaf_uv(uvs, (stride * ((corner1 << 8u) >> 8u)) + first, floats, scale);
    float2 uv2 = sun_leaf_uv(uvs, (stride * (((swapped ? corner0 : corner2) << 8u) >> 8u)) + first, floats, scale);
    // Interpolate UV at barycentrics (1 - bary.x - bary.y, bary.x, bary.y)
    // and apply the record's UV scale/offset (`R[r] +68..+83`).
    precise float w1 = 1.0f - bary.x;
    precise float w0 = w1 - bary.y;
    precise float u01 = (w0 * uv0.x) + (bary.x * uv1.x);
    precise float v01 = (w0 * uv0.y) + (bary.x * uv1.y);
    precise float u = (bary.y * uv2.x) + u01;
    precise float v = (bary.y * uv2.y) + v01;
    float4 fit = asfloat(uint4(
        sun_leaf_record(records, at + 68u),
        sun_leaf_record(records, at + 72u),
        sun_leaf_record(records, at + 76u),
        sun_leaf_record(records, at + 80u)));
    precise float tu = (fit.x * u) + fit.z;
    precise float tv = (fit.y * v) + fit.w;
    // Wrap UV into [0, 1) to match the local-light repeating sampler without
    // assuming the sun body's sampler address mode.
    float2 wrapped = float2(tu - floor(tu), tv - floor(tv));
    float alpha = sun_leaf_tex(NonUniformResourceIndex(image)).SampleLevel(s, wrapped, 0.0f).w;
    return alpha >= threshold;
}

#endif
