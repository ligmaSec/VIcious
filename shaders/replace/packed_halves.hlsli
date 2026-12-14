#ifndef LARP_PACKED_HALVES_HLSLI
#define LARP_PACKED_HALVES_HLSLI

// Pass one component of a nointerpolation uint4 : LARP_PACKED<n> directly.
// As in emit/lower.rs, unpack each vertex before weighting the differences.
float larp_half_lo_at(nointerpolation uint v, uint k) {
    return f16tof32(GetAttributeAtVertex(v, k) & 0xffffu);
}

float larp_half_hi_at(nointerpolation uint v, uint k) {
    return f16tof32((GetAttributeAtVertex(v, k) >> 16u) & 0xffffu);
}

float larp_interp_half_lo(nointerpolation uint v, float3 bary) {
    float v0 = larp_half_lo_at(v, 0u);
    float v1 = larp_half_lo_at(v, 1u);
    float v2 = larp_half_lo_at(v, 2u);
    precise float result = mad(bary.z, v2 - v0, mad(bary.y, v1 - v0, v0));
    return result;
}

float larp_interp_half_hi(nointerpolation uint v, float3 bary) {
    float v0 = larp_half_hi_at(v, 0u);
    float v1 = larp_half_hi_at(v, 1u);
    float v2 = larp_half_hi_at(v, 2u);
    precise float result = mad(bary.z, v2 - v0, mad(bary.y, v1 - v0, v0));
    return result;
}

float2 larp_interp_half2(nointerpolation uint v, float3 bary) {
    return float2(larp_interp_half_lo(v, bary), larp_interp_half_hi(v, bary));
}

float2 larp_flat_half2(nointerpolation uint v) {
    return float2(larp_half_lo_at(v, 0u), larp_half_hi_at(v, 0u));
}

#endif
