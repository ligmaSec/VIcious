// sun_supersample.hlsli: opt-in 4x sun-shadow supersampling helpers for the
// twenty RTShadowTrace32HQ / RTShadowTrace32TemporalHQ compute replacements.
//
// Adapted from `808squigg/Fidelity` (`048cf7d7`, GPL-3.0-or-later) for
// VIcious's `heap_constants.hlsli` (`LARP_HEAP_LIMIT`) and opt-in
// `LARP_SUN_SUPERSAMPLE=1` `.ss4x.dxil` / `.ss4x.2m.dxil` shader variants
// (disabled by default; zero runtime or VGPR cost when off).
//
// When enabled, each sun shadow ray group traces three additional rays from
// the pixel's origin toward the sun-disc directions drawn by the next three
// active lanes in the same 32-lane wave, then averages all four visibilities
// (`sun_ss_mix`) while keeping the pixel's own hit distance and record for
// penumbra estimation and denoiser flags.
//
// Requires `heap_constants.hlsli` (`LARP_HEAP_LIMIT`), `table_lists`
// (`t252, space1`), `view_shifts` (`t253, space1`), and `sun_leaf_alpha.hlsli`
// (`sun_leaf_raw`) to be included/declared beforehand; adds no new bindings.

#ifndef LARP_SUN_SUPERSAMPLE_INCLUDED
#define LARP_SUN_SUPERSAMPLE_INCLUDED

static uint sun_ss_count = 0u;
static uint sun_ss_lit = 0u;

void sun_ss_reset()
{
    sun_ss_count = 0u;
    sun_ss_lit = 0u;
}

void sun_ss_add(bool lit)
{
    sun_ss_count = sun_ss_count + 1u;
    sun_ss_lit = sun_ss_lit + (lit ? 1u : 0u);
}

// Pixel visibility averaged across the pixel's own ray (`own`: 0 shadowed,
// 1 lit) and the extra rays traced in this group, then clears the counters.
float sun_ss_mix(float own)
{
    float v = (own + float(sun_ss_lit)) / float(1u + sun_ss_count);
    sun_ss_reset();
    return v;
}

// Selects the k-th (1-based) active donor lane after this lane inside its
// 32-lane sub-wave, wrapping around and skipping self (falls back to self if
// this lane is the only active one).
uint sun_ss_donor(uint4 lanes, uint k)
{
    uint lane = WaveGetLaneIndex();
    uint word = (lane < 32u) ? lanes.x : ((lane < 64u) ? lanes.y : ((lane < 96u) ? lanes.z : lanes.w));
    uint me = lane & 31u;
    uint after = (31u == me) ? 0u : (word >> (me + 1u));
    uint before = word & ((1u << me) - 1u);
    uint others = countbits(after) + countbits(before);
    if (0u == others)
    {
        return lane;
    }
    uint j = (k - 1u) % others;
    uint pick;
    if (j < countbits(after))
    {
        uint m = after;
        for (uint i = 0u; i < j; i++)
        {
            m = m & (m - 1u);
        }
        pick = me + 1u + firstbitlow(m);
    }
    else
    {
        uint m = before;
        for (uint i = countbits(after); i < j; i++)
        {
            m = m & (m - 1u);
        }
        pick = firstbitlow(m);
    }
    return (lane & ~31u) | pick;
}

// Reads the k-th donor lane's sun-disc ray direction.
float3 sun_ss_direction(float3 direction, uint4 lanes, uint k)
{
    return WaveReadLaneAt(direction, sun_ss_donor(lanes, k));
}

// Returns true when a near back-face hit (< 0.4) should continue past the
// surface (bit 13 of hit record R[(geometry & 0xFFFFFF) + (contribution & 0x3FFF)]).
bool sun_ss_continues(uint list, uint geometry, uint contribution)
{
    uint slot = table_lists.Load<uint>((list >> 2u) * 4);
    uint shift = view_shifts.Load<uint>((min((min(slot, 2097151u) << 2u), 2147483584u) >> 2u) * 4);
    uint at = (((geometry << 8u) >> 8u) + (16383u & contribution)) * 116u;
    uint sum = at + shift;
    uint word = sun_leaf_raw(min(slot, LARP_HEAP_LIMIT)).Load<uint>((min(((sum < shift) ? at : sum), 2147483584u) >> 2u) * 4);
    return 1u == (1u & (word >> 13u));
}

#endif
