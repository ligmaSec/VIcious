// VIcious retained overlay renderer shaders (SM 6.0, zero wave/bindless/vendor deps).
//
// Pass 1 (`ui_vs` / `ui_ps`): renders 48-byte UI instances into a bounded
// `R8G8B8A8_UNORM_SRGB` DEFAULT cache texture (linear premultiplied RGBA output,
// hardware blend ONE / INV_SRC_ALPHA).
//
// Pass 2 (`corner_vs` / `over_ps`): composites cached UI textures onto the
// swapchain back buffer with transfer-accurate SDR, HDR10 PQ2020, Gamma 2.2,
// or linear scRGB blending.

// ---------------------------------------------------------------------------
// Pass 1: Retained unit-quad UI rasterizer
// ---------------------------------------------------------------------------

ByteAddressBuffer instances : register(t0);
Texture2D<float> atlas : register(t1);
Texture2D<float4> sunset_lut : register(t2);
SamplerState ui_sampler : register(s0);

cbuffer UiPassParams : register(b0) {
    float2 inv_target_size;
    uint base_instance;
    uint pad_ui;
};

static const uint KIND_RECT = 0;
static const uint KIND_BORDER = 1;
static const uint KIND_SEGMENT = 2;
static const uint KIND_MASK = 3;
static const uint KIND_SUNSET = 4;
static const uint KIND_MARK_GRAD = 5;

struct UiVsOut {
    float4 pos : SV_Position;
    float2 local_px : TEXCOORD0;
    float2 half_size : TEXCOORD1;
    float4 uv_or_line : TEXCOORD2;
    float4 color : TEXCOORD3;
    nointerpolation uint kind : TEXCOORD4;
    nointerpolation float radius : TEXCOORD5;
    nointerpolation float stroke : TEXCOORD6;
};

float SrgbChannelToLinear(float s) {
    return (s <= 0.04045f) ? (s / 12.92f) : pow((s + 0.055f) / 1.055f, 2.4f);
}

float4 UnpackRgba8Linear(uint packed) {
    float r = float(packed & 255u) / 255.0f;
    float g = float((packed >> 8u) & 255u) / 255.0f;
    float b = float((packed >> 16u) & 255u) / 255.0f;
    float a = float((packed >> 24u) & 255u) / 255.0f;
    return float4(SrgbChannelToLinear(r), SrgbChannelToLinear(g), SrgbChannelToLinear(b), a);
}

// Two triangles per unit quad: (0,0), (1,0), (0,1), (0,1), (1,0), (1,1).
static const float2 QUAD_CORNERS[6] = {
    float2(0.0f, 0.0f),
    float2(1.0f, 0.0f),
    float2(0.0f, 1.0f),
    float2(0.0f, 1.0f),
    float2(1.0f, 0.0f),
    float2(1.0f, 1.0f),
};

UiVsOut ui_vs(uint vid : SV_VertexID, uint iid : SV_InstanceID) {
    uint byte_off = (base_instance + iid) * 48u;
    float4 bounds = asfloat(instances.Load4(byte_off));
    float4 uv_or_line = asfloat(instances.Load4(byte_off + 16u));
    uint4 tail = instances.Load4(byte_off + 32u);

    float2 c = QUAD_CORNERS[vid % 6u];
    float2 px = bounds.xy + c * bounds.zw;
    float2 ndc = float2(px.x * inv_target_size.x * 2.0f - 1.0f, 1.0f - px.y * inv_target_size.y * 2.0f);

    UiVsOut o;
    o.pos = float4(ndc, 0.0f, 1.0f);
    o.local_px = c * bounds.zw;
    o.half_size = bounds.zw * 0.5f;
    o.uv_or_line = uv_or_line;
    o.color = UnpackRgba8Linear(tail.x);
    o.kind = tail.y;
    o.radius = asfloat(tail.z);
    o.stroke = asfloat(tail.w);
    return o;
}

float SdRoundedBox(float2 p, float2 b, float r) {
    float rr = min(r, min(b.x, b.y));
    float2 q = abs(p) - (b - rr);
    return length(max(q, 0.0f)) + min(max(q.x, q.y), 0.0f) - rr;
}

float SdSegment(float2 p, float2 a, float2 b) {
    float2 pa = p - a;
    float2 ba = b - a;
    float denom = max(dot(ba, ba), 1e-6f);
    float h = saturate(dot(pa, ba) / denom);
    return length(pa - ba * h);
}

float4 ui_ps(UiVsOut i) : SV_Target {
    float cov = 1.0f;
    float3 rgb = i.color.rgb;
    float alpha = i.color.a;

    if (i.kind == KIND_RECT) {
        if (i.radius > 0.0f) {
            float d = SdRoundedBox(i.local_px - i.half_size, i.half_size, i.radius);
            cov = saturate(0.5f - d);
        }
    } else if (i.kind == KIND_BORDER) {
        float d = SdRoundedBox(i.local_px - i.half_size, i.half_size, i.radius);
        float outer = saturate(0.5f - d);
        float inner = saturate(0.5f - (d + max(i.stroke, 1.0f)));
        cov = saturate(outer - inner);
    } else if (i.kind == KIND_SEGMENT) {
        // `uv_or_line` carries segment endpoints in instance-local pixels.
        float d = SdSegment(i.local_px, i.uv_or_line.xy, i.uv_or_line.zw) - 0.5f * max(i.stroke, 1.0f);
        cov = saturate(0.5f - d);
    } else if (i.kind == KIND_MASK) {
        float2 size = max(i.half_size * 2.0f, float2(1e-4f, 1e-4f));
        float2 frac = saturate(i.local_px / size);
        float2 uv = lerp(i.uv_or_line.xy, i.uv_or_line.zw, frac);
        cov = atlas.SampleLevel(ui_sampler, uv, 0.0f);
    } else if (i.kind == KIND_MARK_GRAD) {
        float2 size = max(i.half_size * 2.0f, float2(1e-4f, 1e-4f));
        float2 frac = saturate(i.local_px / size);
        float2 uv = lerp(i.uv_or_line.xy, i.uv_or_line.zw, frac);
        cov = atlas.SampleLevel(ui_sampler, uv, 0.0f);
        // Brand spec: horizontal linear-light Pink (#FF4DB8) -> Restart (#FF8A5B)
        // clipped strictly to the upper split-V coverage mask at >= 24 px.
        const float3 PINK_LIN = float3(1.000000f, 0.074214f, 0.479320f);
        const float3 RESTART_LIN = float3(1.000000f, 0.254152f, 0.104616f);
        rgb = lerp(PINK_LIN, RESTART_LIN, frac.x);
    } else if (i.kind == KIND_SUNSET) {
        float2 size = max(i.half_size * 2.0f, float2(1e-4f, 1e-4f));
        float u = lerp(i.uv_or_line.x, i.uv_or_line.y, saturate(i.local_px.x / size.x));
        // `sunset_lut` is an SRGB texture, so SampleLevel returns linear BT.709 RGB.
        rgb = sunset_lut.SampleLevel(ui_sampler, float2(u, 0.5f), 0.0f).rgb;
        if (i.radius > 0.0f) {
            float d = SdRoundedBox(i.local_px - i.half_size, i.half_size, i.radius);
            cov = saturate(0.5f - d);
        }
    }

    float a = alpha * cov;
    if (a <= 0.0f) {
        discard;
    }
    return float4(rgb * a, a);
}

// ---------------------------------------------------------------------------
// Pass 2: Clipped swapchain composite (SDR, scRGB FP16, HDR10 PQ2020, G22)
// ---------------------------------------------------------------------------

Texture2D<float4> ui_cache : register(t3);
Texture2D<float4> scene_scratch : register(t4);

cbuffer CompositeParams : register(b1) {
    uint2 dst_origin;
    uint2 scratch_origin;
    uint2 extent;
    uint transfer_mode; // 0=LinearSdr/SrgbRtv, 1=ScRgb, 2=Pq2020, 3=G22, 4=SrgbSoftware
    float ui_white_nits;
    float sdr_gamma;
    uint pad0;
    uint pad1;
    uint pad2;
};

static const uint TRANSFER_LINEAR_SDR = 0;
static const uint TRANSFER_SCRGB = 1;
static const uint TRANSFER_PQ2020 = 2;
static const uint TRANSFER_G22 = 3;
static const uint TRANSFER_SRGB_SW = 4;
static const uint TRANSFER_KNOWN_CANVAS = 0x100u;
/// Exact linear BT.709 RGB of After Sunset `Canvas` (`#110A22`) for zero-scratch boot compositing.
static const float3 CANVAS_LIN = float3(0.005605392f, 0.003035270f, 0.015996293f);

static const float3x3 BT709_TO_BT2020 = float3x3(
    0.6274039f, 0.3292830f, 0.0433131f,
    0.0690973f, 0.9195404f, 0.0113623f,
    0.0163914f, 0.0880133f, 0.8955953f);

static const float PQ_M1 = 0.1593017578125f;
static const float PQ_M2 = 78.84375f;
static const float PQ_C1 = 0.8359375f;
static const float PQ_C2 = 18.8515625f;
static const float PQ_C3 = 18.6875f;

float3 PqToNits(float3 e) {
    float3 p = pow(saturate(e), 1.0f / PQ_M2);
    return pow(max(p - PQ_C1, 0.0f) / max(PQ_C2 - PQ_C3 * p, 1e-6f), 1.0f / PQ_M1) * 10000.0f;
}

float3 NitsToPq(float3 nits) {
    float3 y = pow(saturate(nits / 10000.0f), PQ_M1);
    return pow((PQ_C1 + PQ_C2 * y) / (1.0f + PQ_C3 * y), PQ_M2);
}

float3 SrgbToLinear3(float3 s) {
    return float3(SrgbChannelToLinear(s.r), SrgbChannelToLinear(s.g), SrgbChannelToLinear(s.b));
}

float LinearChannelToSrgb(float c) {
    c = saturate(c);
    return (c <= 0.0031308f) ? (c * 12.92f) : (1.055f * pow(c, 1.0f / 2.4f) - 0.055f);
}

float3 LinearToSrgb3(float3 c) {
    return float3(LinearChannelToSrgb(c.r), LinearChannelToSrgb(c.g), LinearChannelToSrgb(c.b));
}

float4 corner_vs(uint vid : SV_VertexID) : SV_Position {
    return float4(float(vid & 1u) * 4.0f - 1.0f, 1.0f - float(vid >> 1u) * 4.0f, 0.0f, 1.0f);
}

float4 over_ps(float4 pos : SV_Position) : SV_Target {
    int2 local = clamp(int2(pos.xy) - int2(dst_origin), int2(0, 0), int2(extent) - int2(1, 1));
    // `ui_cache` is viewed as `R8G8B8A8_UNORM_SRGB`, so `Load` yields premultiplied linear BT.709 RGB + linear alpha.
    float4 ui = ui_cache.Load(int3(local, 0));
    uint mode = transfer_mode & 0xFFu;
    bool known_canvas = (transfer_mode & TRANSFER_KNOWN_CANVAS) != 0u;

    if (mode == TRANSFER_LINEAR_SDR) {
        // Hardware blend ONE / INV_SRC_ALPHA with RGB-only write mask.
        return ui;
    }
    if (mode == TRANSFER_SCRGB) {
        // Linear BT.709 scRGB: 1.0 = 80 nits. Preserves scene negatives & extended highlights via HW blend.
        float scale = ui_white_nits / 80.0f;
        return float4(ui.rgb * scale, ui.a);
    }

    // Boot known-Canvas composite (design §2.3): blend directly over analytic `CANVAS_LIN`
    // in linear light without any scene scratch copy or `scene_scratch` read.
    if (known_canvas) {
        float3 out_lin = ui.rgb + CANVAS_LIN * (1.0f - ui.a);
        if (mode == TRANSFER_PQ2020) {
            float3 out_nits = mul(BT709_TO_BT2020, out_lin) * ui_white_nits;
            return float4(NitsToPq(out_nits), 1.0f);
        }
        if (mode == TRANSFER_G22) {
            float g = max(sdr_gamma, 1.0f);
            return float4(pow(saturate(out_lin), 1.0f / g), 1.0f);
        }
        return float4(LinearToSrgb3(out_lin), 1.0f);
    }

    // Nonlinear output modes (PQ2020, G22, software sRGB): fixed-function blending is disabled
    // and `scene_scratch` holds the bounded copy of the back buffer at `scratch_origin + local`.
    int2 sc_pos = int2(scratch_origin) + local;
    if (ui.a <= 0.0f) {
        // Exact passthrough of untouched pixels (preserves quantization & destination).
        return scene_scratch.Load(int3(sc_pos, 0));
    }

    if (mode == TRANSFER_PQ2020) {
        float3 ui_nits = mul(BT709_TO_BT2020, ui.rgb) * ui_white_nits;
        float3 out_nits = ui_nits;
        if (ui.a < 0.9999f) {
            float3 dst_pq = scene_scratch.Load(int3(sc_pos, 0)).rgb;
            out_nits += PqToNits(dst_pq) * (1.0f - ui.a);
        }
        return float4(NitsToPq(out_nits), 1.0f);
    }

    if (mode == TRANSFER_G22) {
        float g = max(sdr_gamma, 1.0f);
        float3 out_lin = ui.rgb;
        if (ui.a < 0.9999f) {
            float3 dst_enc = saturate(scene_scratch.Load(int3(sc_pos, 0)).rgb);
            out_lin += pow(dst_enc, g) * (1.0f - ui.a);
        }
        return float4(pow(saturate(out_lin), 1.0f / g), 1.0f);
    }

    // TRANSFER_SRGB_SW: software sRGB transfer when no SRGB RTV view is available.
    float3 out_lin = ui.rgb;
    if (ui.a < 0.9999f) {
        float3 dst_srgb = saturate(scene_scratch.Load(int3(sc_pos, 0)).rgb);
        out_lin += SrgbToLinear3(dst_srgb) * (1.0f - ui.a);
    }
    return float4(LinearToSrgb3(out_lin), 1.0f);
}
