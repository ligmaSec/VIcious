// DLSS Ray Reconstruction's guides from the title's G-buffer (crate::rr::convert).
// Compiled by FXC as cs_5_1 at run time; one thread a render pixel.
//
// In: the G-buffer's albedo (sRGB), smoothness and octahedral normal, and
// double-square-rooted specular reflectance; the dispatch's depth and motion
// vectors; the copy of the reflections' hit distance (crate::rr::hit) and
// its marker; the last frame's history (ours). Out: linear diffuse albedo,
// specular albedo, world normal with linear roughness in alpha, the hit
// distance at each render pixel, the responsivity mask, and this frame's
// history. The sky's values are NVIDIA's (DLSS-RR guide 3.4.1 to 3.4.9).
//
// The hit distance at a pixel, first that applies:
// - its texel's, if the copy is confirmed (its marker holds this dispatch's
//   ticket) and the texel holds a compatible sample of a ray of its own: a
//   hit's distance, or FAR for a ray that left the scene. With phase
//   enabled, also check the inferred trace pixel against this surface, even
//   for a miss.
// - without one, the one neighbouring texel (of eight) of a ray of its own
//   whose candidate pixel is on the same surface (depth and normal), its
//   value as it is, never a mean (a 2 m car beside an 80 m building gives
//   2 or 80, not 41);
// - the last frame's where the motion vectors lead: of the texels around
//   that point (three by three) on the same surface whose value was that
//   frame's own ray's (not itself taken from elsewhere: one frame at most),
//   the one nearest the point, not the one nearest in depth (a pixel that
//   keeps its place takes its own last value, whatever its neighbours held);
// - its texel's where the reflections' filter took it from the rays around
//   it (texel());
// - FAR: not known.
// Only the first is kept in the history as a ray's own.
//
// The last frame is looked up (nine texels) only where it is needed: at a
// pixel left without a hit distance, and, with the mask on, at a smooth
// reflective one.
//
// Production threads share no counters. The optional RR_PROBE variant
// samples one pixel per 16x16 tile of selected frames. Where a read depends on a condition, the condition is
// an `if` of its own around it: FXC evaluates both sides of && and ||.
//
// The responsivity mask (DLSS-RR guide 3.4.14; preset F reads it): 0, no
// effect, except on smooth reflective surfaces where the reflection has
// just changed: a surface newly in view, its normal changed (rain on a
// puddle), or its hit distance jumped by more than twice. Never more than
// 0.5; 0 wherever the last frame is not known (off the screen, after a
// reset, without motion vectors).

// The root signature is made in crate::rr::convert (version 1.1, static
// views written at the dispatch, volatile data): 48 constants at b0, then
// one table of t0-t7 and u0-u6 (u6 is only accessed in the audit build).

cbuffer Constants : register(b0)
{
    uint2 size;      // the render size
    uint flags;      // the bits below
    uint shift;      // a pixel's hit distance texel is pixel >> shift
    float2 tan_half; // tangents of half the field of view, across and down
    float2 planes;   // the near and far planes' distances along the view, near first
    float4 right;    // the camera's axes in the world (xyz)
    float4 up;
    float4 back;
    float2 mv_scale; // a motion vector's value to render pixels
    float2 mv_texel; // a render pixel's position to its motion vector texel's
    uint ticket;     // the hit distance copy's ticket: its marker holds it once the copy is written
    uint expected_sequence; // counter + 1, zero when unavailable
    float2 native_delta;    // audit only, before guide sign / MV flags
    float2 current_jitter;  // screen displacement in render pixels
    float2 history_delta;   // zero if already present in motion
    float4 previous_right;  // previous camera axes, w = relative eye offset
    float4 previous_up;
    float4 previous_back;
    float2 previous_tan;
    float2 previous_jitter;
};

#define HIT 1u            // a hit distance copy (t4) and its marker (t5) are bound: write the hit distance
#define DEPTH 2u          // depth_in is bound
#define DEPTH_INVERTED 4u // the far plane is depth 0
#define ALBEDO_DECODE 8u  // albedo_in is read through a UNORM view: decode sRGB here
#define CAMERA 16u        // the camera's axes and planes are given
#define SPECULAR_SHIFT 5  // bits 5 and 6: 0 F0, 1 EnvBRDFApprox (Karis), 2 EnvBRDFApprox2 (NVIDIA)
#define VECTORS 128u      // vectors_in is bound
#define HISTORY 256u      // history_in holds the last frame's (crate::rr::convert::history_pick)
#define RESPONSIVITY 512u // write the responsivity mask
#define PHASE 1024u       // compare capture and dispatch sequences for 2x2 samples
#define PREV_DEPTH 2048u  // predict previous view depth on static surfaces
#define HIT_INCLUDES_VIEW_DEPTH 4096u // direct full-res resolve adds camera-to-surface view depth to hit_in.x

Texture2D<float4> albedo_in : register(t0);
Texture2D<float4> normals_in : register(t1);
Texture2D<float4> specular_in : register(t2);
Texture2D<float> depth_in : register(t3);
Texture2D<float4> hit_in : register(t4);
Buffer<uint> hit_marker : register(t5);
Texture2D<float4> vectors_in : register(t6);
Texture2D<float4> history_in : register(t7);
RWTexture2D<float4> albedo_out : register(u0);
RWTexture2D<float4> specular_out : register(u1);
RWTexture2D<float4> normals_out : register(u2);
RWTexture2D<float> hit_out : register(u3);
RWTexture2D<float4> history_out : register(u4);
RWTexture2D<float> responsivity_out : register(u5);
#ifdef RR_PROBE
RWByteAddressBuffer probe_counts : register(u6);

void count_probe(uint i)
{
    uint ignored;
    probe_counts.InterlockedAdd(4u * i, 1u, ignored);
}
#endif

// The history, a texel a render pixel: x the hit distance (0 none, above 0
// the pixel's own ray's, below 0 taken from elsewhere: a neighbour, the
// frame before or the filter's fill), y the view distance (0 the sky,
// below 0 not known), zw the octahedral normal.

// FP16's largest: the sky's hit distance (DLSS-RR guide 3.4.9).
static const float FAR = 65504.0;

float3 srgb_to_linear(float3 c)
{
    float3 low = c / 12.92;
    float3 high = pow((c + 0.055) / 1.055, 2.4);
    return lerp(high, low, (float3)(c <= 0.04045));
}

// The G-buffer's normal: 24 bits over green, blue and alpha, 12 for each
// octahedral coordinate (x low), world space.
float3 oct24(float3 gba)
{
    uint3 b = (uint3)(saturate(gba) * 255.0 + 0.5);
    uint p = b.x | (b.y << 8) | (b.z << 16);
    float2 e = float2(p & 0xfffu, (p >> 12) & 0xfffu) * (2.0 / 4095.0) - 1.0;
    float3 n = float3(e, 1.0 - abs(e.x) - abs(e.y));
    float t = saturate(-n.z);
    n.x += n.x >= 0.0 ? -t : t;
    n.y += n.y >= 0.0 ? -t : t;
    float l = dot(n, n);
    return l > 1e-8 ? n * rsqrt(l) : float3(0.0, 0.0, 1.0);
}

// A unit vector to octahedral coordinates and back, for the history.
float2 oct_encode(float3 n)
{
    n /= max(abs(n.x) + abs(n.y) + abs(n.z), 1e-8);
    float2 e = n.xy;
    if (n.z < 0.0)
    {
        float sx = e.x >= 0.0 ? 1.0 : -1.0;
        float sy = e.y >= 0.0 ? 1.0 : -1.0;
        e = float2((1.0 - abs(n.y)) * sx, (1.0 - abs(n.x)) * sy);
    }
    return e;
}

float3 oct_decode(float2 e)
{
    float3 n = float3(e, 1.0 - abs(e.x) - abs(e.y));
    float t = saturate(-n.z);
    n.x += n.x >= 0.0 ? -t : t;
    n.y += n.y >= 0.0 ? -t : t;
    float l = dot(n, n);
    return l > 1e-8 ? n * rsqrt(l) : float3(0.0, 0.0, 1.0);
}

// Karis's EnvBRDFApprox (the mobile fit), as sov87 proposes it: perceptual
// roughness.
float3 env_brdf_approx(float3 f0, float roughness, float nov)
{
    const float4 c0 = float4(-1.0, -0.0275, -0.572, 0.022);
    const float4 c1 = float4(1.0, 0.0425, 1.04, -0.04);
    float4 r = roughness * c0 + c1;
    float a004 = min(r.x * r.x, exp2(-9.28 * nov)) * r.x + r.y;
    float2 ab = float2(-1.04, 1.04) * a004 + r.zw;
    return saturate(f0 * ab.x + saturate(50.0 * f0.g) * ab.y);
}

// NVIDIA's reference (DLSS-RR guide, appendix), as printed there: alpha is
// roughness squared.
float3 env_brdf_approx2(float3 SpecularColor, float alpha, float NoV)
{
    NoV = abs(NoV);
    float4 X;
    X.x = 1.f;
    X.y = NoV;
    X.z = NoV * NoV;
    X.w = NoV * X.z;
    float4 Y;
    Y.x = 1.f;
    Y.y = alpha;
    Y.z = alpha * alpha;
    Y.w = alpha * Y.z;
    float2x2 M1 = float2x2(0.99044f, -1.28514f, 1.29678f, -0.755907f);
    float3x3 M2 = float3x3(1.f, 2.92338f, 59.4188f, 20.3225f, -27.0302f, 222.592f, 121.563f, 626.13f, 316.627f);
    float2x2 M3 = float2x2(0.0365463f, 3.32707f, 9.0632f, -9.04756f);
    float3x3 M4 = float3x3(1.f, 3.59685f, -1.36772f, 9.04401f, -16.3174f, 9.22949f, 5.56589f, 19.7886f, -20.2123f);
    float bias = dot(mul(M1, X.xy), Y.xy) * rcp(dot(mul(M2, X.xyw), Y.xyw));
    float scale = dot(mul(M3, X.xy), Y.xy) * rcp(dot(mul(M4, X.xzw), Y.xyw));
    bias *= saturate(SpecularColor.g * 50);
    return mad(SpecularColor, max(0, scale), max(0, bias));
}

// Depth as rz: 1 at the near plane, 0 at the far one.
float rz_of(float d)
{
    return (flags & DEPTH_INVERTED) != 0u ? d : 1.0 - d;
}

// The distance along the view of rz.
float view_distance(float rz)
{
    return planes.x * planes.y / (planes.x + saturate(rz) * (planes.y - planes.x));
}

// From the eye through the point `at` (in pixels) of the screen: one along
// the view, so that a surface at view distance z is at z times it.
float3 eye_ray(float2 at)
{
    at -= current_jitter;
    float2 ndc = float2(at.x / (float)size.x * 2.0 - 1.0, 1.0 - at.y / (float)size.y * 2.0);
    return ndc.x * tan_half.x * right.xyz + ndc.y * tan_half.y * up.xyz - back.xyz;
}

// A pixel's surface: whether it is one (not the sky), its view distance,
// its position from the eye and its normal. Needs DEPTH and CAMERA.
struct Surface
{
    bool ok;
    float distance;
    float3 position;
    float3 normal;
};

Surface surface_at(int2 q)
{
    Surface s;
    float rz = rz_of(depth_in.Load(int3(q, 0)));
    s.ok = rz > 0.0;
    s.distance = view_distance(rz);
    s.position = s.distance * eye_ray((float2)q + 0.5);
    s.normal = oct24(normals_in.Load(int3(q, 0)).yzw);
    return s;
}

// How surely o is on c's surface, 0 to 1: o lies on c's plane (within 3%
// of c's distance, 5 cm at least) and faces as c does.
float alike(Surface c, Surface o)
{
    float off_plane = abs(dot(c.normal, o.position - c.position));
    float on_plane = saturate(1.0 - off_plane / max(0.03 * c.distance, 0.05));
    float facing = saturate((dot(c.normal, o.normal) - 0.8) / 0.2);
    return on_plane * facing;
}

// What texel t of the copy holds: 0 no sample (zero, not a number, outside
// the texels in use), FAR a ray that left the scene (FAR or more), else a
// hit's distance; and whether it is the texel's own ray's (`own`). While Ray
// Reconstruction takes the frames the reflections' filters store a ray's own
// distance below 0, and one they took from the rays around it, or none,
// above 0 (larp-shader's code.rs: the sign of the filters' hit distance).
float texel(int2 t, int2 valid, out bool own)
{
    float d = 0.0;
    own = false;
    if (all(t >= 0) && all(t < valid))
    {
        float x = hit_in.Load(int3(t, 0)).x;
        // A number (not a NaN) away from zero.
        if ((asuint(x) & 0x7fffffffu) <= 0x7f800000u && abs(x) > 1e-3)
        {
            d = min(abs(x), FAR);
            own = x < 0.0;
        }
    }
    return d;
}

// Direct full-resolution resolves (`route_byte == 0`) store `ray_hit + view_depth`
// in `hit_in.x` for parallax reprojection; subtract the surface's linear view depth
// so DLSS-RR always receives surface-to-hit distance.
float adjust_hit(float d, float surface_distance)
{
    if ((flags & HIT_INCLUDES_VIEW_DEPTH) != 0u && d > 0.0 && d < FAR && surface_distance > 0.0)
        return max(d - surface_distance, 1e-3);
    return d;
}

// Half-rate RaytraceVBuffer, e.g. 41d9434155880e8a and 6d7fe7745ab9c6d8.
// The frame selects a rotation of each cell's own starting offset. Use
// unsigned 32-bit wrap throughout. A filtered texel can have other
// contributors, so this remains an opt-in surface test.
int2 trace_pixel(int2 cell, int2 rotation)
{
    uint2 origin = uint2(cell) * 2u;
    uint y = 1013904223u + origin.y * 1664525u;
    uint x = 1013904223u + (y + origin.x) * 1664525u;
    y += x * 1664525u;
    y ^= y >> 16u;
    x = ((x >> 16u) ^ x) + y * 1664525u;
    y += x * 1664525u;
    uint2 h = uint2(x, y);
    return int2(origin + ((((h >> 16u) ^ h) + uint2(rotation)) & 1u));
}

// Check the inferred source before reading its depth or normal. At an
// odd edge, clamping a missing pixel would attribute it to another ray.
bool accepts_sample(int2 p, int2 t, Surface c, int2 rotation)
{
    int2 source = trace_pixel(t, rotation);
    if (any(source >= (int2)size))
        return false;
    if (all(source == p))
        return true;
    Surface owner = surface_at(source);
    return owner.ok && alike(c, owner) > 0.25;
}

// Prefer a neighbour on c's surface, of a ray of its own. Without a verified
// rotation, retain the original nearest-pixel test.
float from_neighbour(int2 p, int2 t, int2 valid, Surface c, bool phased, int2 phase_xy)
{
    float best = 0.0;
    float best_weight = 0.25;
    [unroll] for (int y = -1; y <= 1; ++y)
    {
        [unroll] for (int x = -1; x <= 1; ++x)
        {
            if (x == 0 && y == 0)
                continue;
            int2 q = t + int2(x, y);
            bool own;
            float d = texel(q, valid, own);
            if (d == 0.0 || !own)
                continue;
            int2 low = q << (int)shift;
            int2 high = min(((q + 1) << (int)shift) - 1, (int2)size - 1);
            int2 source = clamp(p, low, high);
            [branch] if (phased)
            {
                source = trace_pixel(q, phase_xy);
                if (any(source >= (int2)size))
                    continue;
            }
            Surface o = surface_at(source);
            if (!o.ok)
                continue;
            float weight = alike(c, o) / (1.0 + 0.5 * (float)(x * x + y * y));
            if (weight > best_weight)
            {
                best_weight = weight;
                best = adjust_hit(d, o.distance);
            }
        }
    }
    return best;
}

// The pixel's motion to where it was in the last frame, in render pixels.
float2 motion(int2 p)
{
    uint2 dims;
    vectors_in.GetDimensions(dims.x, dims.y);
    int2 t = clamp(int2(((float2)p + 0.5) * mv_texel), int2(0, 0), (int2)dims - 1);
    return vectors_in.Load(int3(t, 0)).xy * mv_scale;
}

// What the last frame had where this pixel was.
struct Past
{
    bool on_screen; // it was on the screen
    bool unknown;   // a texel there is not known
    bool same;      // a texel there is of this surface (its distance)
    float facing;   // the most alike normal of those, as a cosine
    float hit;      // the hit distance taken from there (past_at): 0 none
};

// The last frame not looked up.
Past no_past()
{
    Past r;
    r.on_screen = false;
    r.unknown = true;
    r.same = false;
    r.facing = -1.0;
    r.hit = 0.0;
    return r;
}

// Use the previous camera only when its static projection agrees
// with measured motion. Moving geometry retains the original depth test.
float expected_depth(float2 at, Surface c, out float tolerance)
{
    tolerance = 0.1 * c.distance + 0.3;
    if ((flags & PREV_DEPTH) != 0u)
    {
        float4 local = float4(c.position, 1.0);
        float z = -dot(previous_back, local);
        if (z > 1e-4)
        {
            float2 xy = float2(dot(previous_right, local), -dot(previous_up, local));
            float2 projected = (0.5 + 0.5 * xy / (previous_tan * z)) * (float2)size + previous_jitter;
            float2 error = projected - at;
            if (dot(error, error) <= 1.0)
            {
                tolerance = 0.03 * z + 0.08;
                return z;
            }
        }
    }
    return c.distance;
}

#ifdef RR_PROBE
// Vote only on unambiguous matches. Use previous depth and normal,
// independent of specular hit or whether the pixel needed hole filling.
float history_error(float2 at, Surface c, float expected)
{
    if (!all(at >= 0.0) || !all(at < (float2)size))
        return 2.0;
    float4 h = history_in.Load(int3(int2(floor(at)), 0));
    if (!(h.y > 0.0))
        return 2.0;
    return min(1.0, abs(h.y - expected) / max(0.1, expected))
         + 1.0 - saturate(dot(oct_decode(h.zw), c.normal));
}

void vote_jitter(float2 base_at, Surface c)
{
    if (dot(native_delta, native_delta) < 0.0625)
        return;
    float tolerance;
    float expected = expected_depth(base_at + history_delta, c, tolerance);
    float a = history_error(base_at + native_delta, c, expected);
    float b = history_error(base_at - native_delta, c, expected);
    float d = history_error(base_at, c, expected);
    if (a < 0.1 && a + 0.002 < min(b, d))
        count_probe(13u);
    else if (b < 0.1 && b + 0.002 < min(a, d))
        count_probe(14u);
    else if (d < 0.1 && d + 0.002 < min(a, b))
        count_probe(15u);
}
#endif

// The last frame around the point `at` (in pixels), for a pixel of surface
// c. Its hit distance: of the nine texels there, those on c's surface
// (distance and normal) that hold a sample of that frame's own ray (above 0:
// one taken from elsewhere, kept below 0, is never taken again) are the
// candidates;
// the one whose centre is nearest `at` is taken, of two as near the one
// nearer in depth.
Past past_at(float2 at, Surface c)
{
    Past r;
    r.on_screen = all(at >= 0.0) && all(at < (float2)size);
    r.unknown = false;
    r.same = false;
    r.facing = -1.0;
    r.hit = 0.0;
    if (r.on_screen)
    {
        float tolerance;
        float expected = expected_depth(at, c, tolerance);
        int2 centre = int2(floor(at));
        float nearest = 1e30;
        float nearest_off = 1e30;
        [unroll] for (int y = -1; y <= 1; ++y)
        {
            [unroll] for (int x = -1; x <= 1; ++x)
            {
                int2 q = clamp(centre + int2(x, y), int2(0, 0), (int2)size - 1);
                float4 h = history_in.Load(int3(q, 0));
                if (h.y < 0.0)
                {
                    r.unknown = true;
                    continue;
                }
                if (h.y == 0.0)
                    continue;
                float off = abs(h.y - expected) / tolerance;
                if (!(off <= 1.0))
                    continue;
                r.same = true;
                float cosine = dot(oct_decode(h.zw), c.normal);
                r.facing = max(r.facing, cosine);
                if (cosine >= 0.8 && h.x > 0.0)
                {
                    float2 d = (float2)q + 0.5 - at;
                    float away = dot(d, d);
                    if (away < nearest || (away == nearest && off < nearest_off))
                    {
                        nearest = away;
                        nearest_off = off;
                        r.hit = h.x;
                    }
                }
            }
        }
    }
    return r;
}

// How far the mask may respond at a pixel, 0 to 1: smooth (fully below a
// roughness of 0.2, not from 0.5 up) and reflective (fully from a specular
// albedo of 0.04 up).
float reflectivity(float roughness, float3 specular)
{
    return saturate((0.5 - roughness) / 0.3) * saturate(dot(specular, float3(0.2126, 0.7152, 0.0722)) / 0.04);
}

// The responsivity at a pixel that reflects that much (reflectivity), from
// what it was last frame (`hit` this frame's, `measured` whether from its
// own texel).
float responsiveness(Past past, float reflective, float roughness, float hit, bool measured)
{
    float mirror = saturate((0.3 - roughness) / 0.2);
    float change = 0.0;
    if (past.on_screen)
    {
        if (!past.same)
        {
            // Newly in view, unless the last frame is not known there.
            change = past.unknown ? 0.0 : 1.0;
        }
        else
        {
            // Its normal moved more than 8 degrees (ripples), or its hit
            // distance changed more than twice (or a hit became a miss).
            float ripple = saturate((0.99 - past.facing) / 0.04) * mirror;
            float jump = 0.0;
            if (measured && past.hit > 0.0)
            {
                bool was_miss = past.hit >= FAR;
                bool is_miss = hit >= FAR;
                float ratio = abs(log2(max(hit, 1e-3) / max(past.hit, 1e-3)));
                jump = (was_miss != is_miss) ? 1.0 : ((was_miss && is_miss) ? 0.0 : saturate((ratio - 1.0) / 2.0));
                jump *= mirror;
            }
            change = max(ripple, jump);
        }
    }
    return 0.5 * reflective * change;
}

void guide(int2 p, bool copy_found, uint captured_sequence)
{
#ifdef RR_PROBE
    uint seed = flags >> 16;
    uint slot = (seed - 1u + 37u * ((uint)p.x >> 4) + 71u * ((uint)p.y >> 4)) & 255u;
    bool sample_here = seed != 0u && all(((uint2)p & 15u) == uint2(slot & 15u, slot >> 4));
    if (sample_here)
    {
        count_probe(0u);
        count_probe((flags & HIT) == 0u ? 2u : (copy_found ? 3u : 4u));
    }
#endif
    int3 p3 = int3(p, 0);
    float4 rt0 = albedo_in.Load(p3);
    float4 rt1 = normals_in.Load(p3);
    float4 rt2 = specular_in.Load(p3);
    bool with_depth = (flags & DEPTH) != 0u;
    bool with_camera = with_depth && (flags & CAMERA) != 0u;
    bool with_hit = (flags & HIT) != 0u;
    float rz = 1.0;
    bool sky;
    if (with_depth)
    {
        rz = rz_of(depth_in.Load(p3));
        sky = rz <= 0.0;
    }
    else
        // Without depth: a texel the pass left clear.
        sky = !any(rt0.rgb) && !any(rt1) && !any(rt2.rgb);
    if (sky)
    {
#ifdef RR_PROBE
        if (sample_here)
            count_probe(1u);
#endif
        albedo_out[p] = float4(0.5, 0.5, 0.5, 1.0);
        specular_out[p] = float4(0.0, 0.0, 0.0, 1.0);
        normals_out[p] = float4(0.0, 0.0, 0.0, 0.0);
        if (with_hit)
            hit_out[p] = FAR;
        if ((flags & RESPONSIVITY) != 0u)
            responsivity_out[p] = 0.0;
        history_out[p] = float4(0.0, with_depth ? 0.0 : -1.0, 0.0, 0.0);
        return;
    }
    float3 albedo = (flags & ALBEDO_DECODE) != 0u ? srgb_to_linear(saturate(rt0.rgb)) : rt0.rgb;
    float3 n = oct24(rt1.yzw);
    float roughness = saturate(1.0 - rt1.x);
    // Stored as sqrt(1 - sqrt(1 - F0)).
    float3 s = saturate(rt2.rgb);
    float3 a = 1.0 - s * s;
    float3 f0 = 1.0 - a * a;
    float3 specular = f0;
    uint mode = (flags >> SPECULAR_SHIFT) & 3u;
    if (mode != 0u && (flags & CAMERA) != 0u)
    {
        // N.V with V back along the ray through the pixel's centre, its
        // magnitude taken where a normal faces away (as NVIDIA's reference
        // takes it).
        float3 ray = normalize(eye_ray((float2)p + 0.5));
        float nov = min(abs(dot(n, -ray)), 1.0);
        specular = mode == 1u ? env_brdf_approx(f0, roughness, nov) : env_brdf_approx2(f0, roughness * roughness, nov);
    }
    albedo_out[p] = float4(albedo, 1.0);
    specular_out[p] = float4(specular, 1.0);
    normals_out[p] = float4(n, roughness);

    // The pixel's own surface (surface_at), from what is read already.
    Surface c;
    c.ok = true;
    c.distance = -1.0;
    c.position = float3(0.0, 0.0, 0.0);
    c.normal = n;
    if (with_camera)
    {
        c.distance = view_distance(rz);
        c.position = c.distance * eye_ray((float2)p + 0.5);
    }

    // This frame's hit distance, 0 while there is none: the texel's own
    // ray's, else a neighbour's (looked for only then). `fill` is the
    // texel's where the filter took it from the rays around it: the last
    // resort, after the last frame.
    float hit = 0.0;
    float fill = 0.0;
    bool measured = false;
    if (copy_found)
    {
        // The texels covering the render size at this shift, as many as
        // the copy holds.
        uint2 dims;
        hit_in.GetDimensions(dims.x, dims.y);
        int2 valid = int2(min((size + (1u << shift) - 1u) >> shift, dims));
        int2 t = min(p >> (int)shift, valid - 1);
        bool own;
        hit = adjust_hit(texel(t, valid, own), c.distance);
        if (!own)
        {
            fill = hit;
            hit = 0.0;
        }
        // The title publishes X in bit 0 and Y in bit 1. A sequence
        // disagreement keeps the existing lookup, even on a reservation.
        bool half_rate = shift == 1u && size.x > 1u;
        bool wants_phase = (flags & PHASE) != 0u && half_rate;
        bool agrees = with_camera && expected_sequence != 0u && captured_sequence == expected_sequence;
        bool phased = wants_phase && agrees;
        uint cycle = captured_sequence - 1u;
        int2 phase_xy = int2(cycle & 1u, (cycle >> 1) & 1u);
#ifdef RR_PROBE
        [branch] if (sample_here)
        {
            // Classify the resolve input before abs(). A value of -1
            // occurs upstream, but this texture has been spatially filtered.
            float raw_hit = hit_in.Load(int3(t, 0)).x;
            count_probe(16u);
            if (raw_hit == -1.0)
                count_probe(17u);
            else if (raw_hit == 1.0)
                count_probe(18u);
            else if (raw_hit < 0.0)
                count_probe(19u);
            if (half_rate)
                count_probe(agrees ? 20u : 21u);
            if (wants_phase)
                count_probe(phased ? 5u : 6u);
        }
        bool observe_owner = sample_here && half_rate && agrees;
#else
        bool observe_owner = false;
#endif
        [branch] if ((phased || observe_owner) && hit > 0.0)
        {
            bool accepted = accepts_sample(p, t, c, phase_xy);
#ifdef RR_PROBE
            if (observe_owner)
            {
                count_probe(22u);
                if (!accepted)
                    count_probe(23u);
            }
#endif
            if (phased && !accepted)
            {
                hit = 0.0;
#ifdef RR_PROBE
                if (sample_here)
                    count_probe(7u);
#endif
            }
        }
        measured = hit > 0.0;
        [branch] if (!measured && with_camera)
            hit = from_neighbour(p, t, valid, c, phased, phase_xy);
    }

    // The last frame where this pixel was, looked up only where it is
    // needed: no hit distance yet, or a pixel the mask may respond at.
    bool reprojects = with_camera && (flags & (VECTORS | HISTORY)) == (VECTORS | HISTORY);
    float reflective = 0.0;
    if (reprojects && (flags & RESPONSIVITY) != 0u)
        reflective = reflectivity(roughness, specular);
    bool lost = with_hit && hit == 0.0;
    Past past = no_past();
    [branch] if (reprojects && (lost || reflective > 0.0))
        past = past_at((float2)p + 0.5 + motion(p) + history_delta, c);
#ifdef RR_PROBE
    [branch] if (sample_here && reprojects)
        vote_jitter((float2)p + 0.5 + motion(p), c);
#endif

    bool carried = false;
    bool filled = false;
    if (with_hit)
    {
        if (hit == 0.0 && past.hit > 0.0)
        {
            hit = past.hit;
            carried = true;
        }
        if (hit == 0.0 && fill > 0.0)
        {
            hit = fill;
            filled = true;
        }
        hit_out[p] = hit > 0.0 ? hit : FAR;
    }
#ifdef RR_PROBE
    if (sample_here && with_hit)
    {
        uint category = measured ? (hit < FAR ? 8u : 9u) :
                        (carried ? 11u : (filled ? 24u : (hit > 0.0 ? 10u : 12u)));
        count_probe(category);
    }
#endif
    // Only a ray's own value of this frame is kept as one; any other below 0
    // (never taken again), and none as none.
    history_out[p] = float4(measured ? hit : -hit, with_camera ? c.distance : -1.0, oct_encode(n));

    if ((flags & RESPONSIVITY) != 0u)
        responsivity_out[p] = responsiveness(past, reflective, roughness, hit, measured);
}

[numthreads(16, 16, 1)]
void main(uint3 id : SV_DispatchThreadID)
{
    // The dispatch covers the render size rounded up to whole groups.
    if (any(id.xy >= size))
        return;
    // Whether this dispatch's copy was written before it: the card's
    // answer (crate::rr::hit). The marker is read only with a copy bound.
    bool copy_found = false;
    uint captured_sequence = 0u;
    if ((flags & HIT) != 0u)
    {
        copy_found = hit_marker.Load(0) == ticket;
        bool read_sequence = (flags & PHASE) != 0u;
#ifdef RR_PROBE
        read_sequence = read_sequence || ((flags >> 16) != 0u && shift == 1u);
#endif
        if (copy_found && read_sequence)
            captured_sequence = hit_marker.Load(1);
    }
    guide(int2(id.xy), copy_found, captured_sequence);
}
