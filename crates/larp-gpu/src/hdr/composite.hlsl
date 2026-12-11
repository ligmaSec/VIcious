// The HDR present pass (`crate::hdr`): the title's planes, each decoded by
// the colour space it is presented in, laid over each other and written to
// an HDR10 back buffer (ST 2084 / BT.2020), or, where the swap chain cannot
// present HDR, to an SDR one.
//
// Compiled by `build.rs` with dxc (vs_6_0, ps_6_0); the root signature is the
// layer's (`crate::hdr`), not in the container.
//
// Units: linear light in nits, BT.709 primaries, until the output's encoding.
//
// Where the swap chain cannot present HDR the picture's highlights are rolled
// off into SDR's range (`RollOff`) before the interface is laid over it.
// PsychoV runs in the final scene composite replacement; this pass applies
// paper white and host output encoding without a second PsychoV curve.

Texture2D<float4> planes[3] : register(t0);
SamplerState stretch : register(s0);

cbuffer Constants : register(b0) {
  // How each plane is decoded (DECODE_*): the first (the picture) and the
  // ones laid over it.
  uint base_decode;
  uint over_count;
  uint over_decode0;
  uint over_decode1;
  // SDR white of the picture, in nits; an HDR picture is scaled by
  // paper_white / reference.
  float paper_white;
  // SDR white of the planes laid over the picture (the interface).
  float ui_white;
  // The display's peak, in nits.
  float peak;
  // Reserved (the scene composite now owns tone mapping).
  uint reserved;
  // OUTPUT_*.
  uint output;
  // The nits an HDR picture's diffuse white is taken to be at (BT.2408).
  float reference;
  // The SDR gamma of the planes in a G22 colour space.
  float sdr_gamma;
  uint pad0;
};

// A plane's decoding: its kind in the low byte, and where its code values
// are studio (limited) range DECODE_STUDIO (of 10-bit codes) or
// DECODE_STUDIO8 (of 8-bit ones).
static const uint DECODE_G22_P709 = 0;
static const uint DECODE_G10_P709 = 1;
static const uint DECODE_G2084_P2020 = 2;
static const uint DECODE_G22_P2020 = 3;
static const uint DECODE_KIND = 0xFF;
static const uint DECODE_STUDIO = 0x100;
static const uint DECODE_STUDIO8 = 0x200;

static const uint OUTPUT_HDR10 = 0;
static const uint OUTPUT_SDR = 1;

static const float3x3 BT709_TO_BT2020 = float3x3(
    0.6274039f, 0.3292830f, 0.0433131f,
    0.0690973f, 0.9195404f, 0.0113623f,
    0.0163914f, 0.0880133f, 0.8955953f);
static const float3x3 BT2020_TO_BT709 = float3x3(
    1.6604910f, -0.5876411f, -0.0728499f,
    -0.1245505f, 1.1328999f, -0.0083494f,
    -0.0181508f, -0.1005789f, 1.1187297f);

float3 SignPow(float3 x, float e) {
  return sign(x) * pow(abs(x), e);
}

// ST 2084: code value (0..1) to nits, and back.
static const float PQ_M1 = 0.1593017578125f;
static const float PQ_M2 = 78.84375f;
static const float PQ_C1 = 0.8359375f;
static const float PQ_C2 = 18.8515625f;
static const float PQ_C3 = 18.6875f;

float3 PqToNits(float3 e) {
  float3 p = pow(saturate(e), 1.f / PQ_M2);
  return pow(max(p - PQ_C1, 0.f) / (PQ_C2 - PQ_C3 * p), 1.f / PQ_M1) * 10000.f;
}

float3 NitsToPq(float3 nits) {
  float3 y = pow(saturate(nits / 10000.f), PQ_M1);
  return pow((PQ_C1 + PQ_C2 * y) / (1.f + PQ_C3 * y), PQ_M2);
}

// A plane's colour as linear BT.709 relative to its SDR white (1.0), for
// the SDR encodings, or as nits, for the HDR ones (`IsHdr`).
bool IsHdr(uint decode) {
  uint kind = decode & DECODE_KIND;
  return kind == DECODE_G10_P709 || kind == DECODE_G2084_P2020;
}

// Studio range (10-bit codes 64 to 940, 8-bit ones 16 to 235) to full range.
float3 FullRange(float3 c, uint decode) {
  if ((decode & DECODE_STUDIO) != 0) return saturate((c - 64.f / 1023.f) * (1023.f / 876.f));
  if ((decode & DECODE_STUDIO8) != 0) return saturate((c - 16.f / 255.f) * (255.f / 219.f));
  return c;
}

float3 DecodeLinear(float3 c, uint decode) {
  uint kind = decode & DECODE_KIND;
  if (kind == DECODE_G10_P709) return c * 80.f;
  if (kind == DECODE_G2084_P2020) return mul(BT2020_TO_BT709, PqToNits(c));
  if (kind == DECODE_G22_P2020) return mul(BT2020_TO_BT709, SignPow(c, sdr_gamma));
  return SignPow(c, sdr_gamma);
}

// An HDR picture relative to its SDR white, which the title tonemapped to at
// most `top`, brought into SDR's range: as it is up to the knee, its
// luminance above that rolled off so that `top` lands on white, and a colour
// still outside [0, 1] drawn toward its own grey (its hue kept).
static const float SDR_KNEE = 0.5f;

float3 RollOff(float3 c, float top) {
  float y = dot(c, float3(0.2126f, 0.7152f, 0.0722f));
  if (!(y > 0.f)) return 0.f;
  float mapped = y;
  if (y > SDR_KNEE && top > 1.f) {
    float span = 1.f - SDR_KNEE;
    float x = (y - SDR_KNEE) / span;
    float w = (top - SDR_KNEE) / span;
    mapped = SDR_KNEE + span * x * (1.f + x / (w * w)) / (1.f + x);
  }
  mapped = min(mapped, 1.f);
  float3 scaled = c * (mapped / y);
  float hi = max(scaled.r, max(scaled.g, scaled.b));
  float lo = min(scaled.r, min(scaled.g, scaled.b));
  float keep = 1.f;
  if (hi > 1.f) keep = min(keep, (1.f - mapped) / (hi - mapped));
  if (lo < 0.f) keep = min(keep, mapped / (mapped - lo));
  return mapped + (scaled - mapped) * keep;
}

// The picture, in nits (BT.709).
float3 Picture(float3 c) {
  float3 linear_c = DecodeLinear(FullRange(c, base_decode), base_decode);
  if (!IsHdr(base_decode)) {
    // An SDR picture: its white at paper white, and no tonemapper (it has
    // nothing above white to map).
    return linear_c * paper_white;
  }
  // An HDR picture: the title tonemapped it for a peak of
  // peak * reference / paper_white (`crate::hdr::title_peak`), so relative
  // to its white it reaches peak / paper_white.
  float3 relative = linear_c / reference;
  float top = min(peak / paper_white, 10000.f / reference);
  if (output == OUTPUT_SDR) {
    // Roll the already mapped HDR picture into SDR's range once, before UI.
    relative = RollOff(relative, top);
  }
  return relative * paper_white;
}

// Lays a plane over the picture (`nits`, BT.709): its colours weighted by
// its alpha, as the console's display blends planes. An SDR plane blends in
// its own gamma relative to its white (ui_white), so that its edges and
// shadows look as they do over an SDR picture; an HDR plane in its encoding.
// A plane's colours are weighted by its alpha, so a studio range plane is
// taken as full range (`crate::hdr` says so once): how its range's offset
// goes with its alpha is not known.
float3 Over(float3 nits, float4 plane, uint decode) {
  if (plane.a == 0.f && all(plane.rgb == 0.f)) return nits;
  uint kind = decode & DECODE_KIND;
  if (kind == DECODE_G2084_P2020) {
    // Held to what PQ can say in BT.2020, not in BT.709: the picture's
    // colours outside BT.709 stay under a clear plane.
    float3 under = NitsToPq(max(mul(BT709_TO_BT2020, nits), 0.f));
    return mul(BT2020_TO_BT709, PqToNits(plane.rgb + under * (1.f - plane.a)));
  }
  if (kind == DECODE_G10_P709) {
    return plane.rgb * 80.f + nits * (1.f - plane.a);
  }
  float3 under = nits / ui_white;
  if (kind == DECODE_G22_P2020) under = mul(BT709_TO_BT2020, under);
  float3 blended = plane.rgb + SignPow(under, 1.f / sdr_gamma) * (1.f - plane.a);
  return DecodeLinear(blended, kind) * ui_white;
}

struct Corner {
  float4 at : SV_Position;
  float2 uv : TEXCOORD0;
};

Corner corner(uint i : SV_VertexID) {
  Corner c;
  c.uv = float2(float(i & 1), float(i >> 1)) * 2.0;
  c.at = float4(c.uv.x * 2.0 - 1.0, 1.0 - c.uv.y * 2.0, 0.0, 1.0);
  return c;
}

float4 composite(Corner c) : SV_Target {
  float3 nits = Picture(planes[0].Sample(stretch, c.uv).rgb);
  if (over_count > 0) nits = Over(nits, planes[1].Sample(stretch, c.uv), over_decode0);
  if (over_count > 1) nits = Over(nits, planes[2].Sample(stretch, c.uv), over_decode1);
  if (output == OUTPUT_SDR) {
    // The picture is in SDR's range already (`Picture`), and the planes
    // over it at its white (`crate::hdr` gives ui_white as paper_white).
    return float4(SignPow(saturate(nits / paper_white), 1.f / sdr_gamma), 1.f);
  }
  float3 bt2020 = mul(BT709_TO_BT2020, nits);
  return float4(NitsToPq(max(bt2020, 0.f)), 1.f);
}
