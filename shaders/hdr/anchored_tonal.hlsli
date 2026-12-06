// Adapted from mqhaji/renodx, src/games/rdr2vk/tonemap/tonemap.glsl
// (ApplyAnchoredTonalGrading) and customtest31.glsl (GradeLMS).
// RenoDX is MIT licensed; see crates/larp-gpu/src/hdr/renodx/LICENSE.
// Only neutral UI controls are specialized away. Zero denominators are
// guarded explicitly so black and the anchor do not depend on NaN handling.
#ifndef LARP_HDR_ANCHORED_TONAL
#define LARP_HDR_ANCHORED_TONAL

float3 SceneAnchoredTonal(float3 scene, float contrast) {
    float3 anchor = renodx::color::lms::from::BT709(0.18f.xxx);
    float3 source_lms = renodx::color::lms::from::BT709(scene);
    float3 normalized = max(source_lms / anchor, 0.f);

    // RDR2's PsychoV defaults: anchored flare, shadow contrast 60/50,
    // highlight contrast 49/50. Its SDR gamma compensation does not apply
    // to this title's native linear HDR scene.
    const float flare = 0.1f * pow(0.73f, 10.f);
    const float shadow_contrast = 60.f / 50.f;
    const float highlight_contrast = 49.f / 50.f;
    float3 shadow_distance = saturate(1.f - normalized);
    float3 flat_shadow_weight = exp2(-normalized / max(shadow_distance, 1e-20f));
    float3 exponent = contrast * (1.f + flat_shadow_weight * flare / (normalized + flare));

    float3 input_stops = log2(max(normalized, 1e-20f));
    float3 highlight_stops = max(input_stops, 0.f);
    float3 displacement = (contrast - 1.f) * highlight_stops;
    float3 magnitude = abs(displacement);
    float3 output_highlight_stops = highlight_stops
        + displacement / (1.f + magnitude * exp2(-1.f / max(magnitude, 1e-20f)));
    float3 graded = exp2(mad(exponent, min(input_stops, 0.f), output_highlight_stops));

    float3 distance = min(max(graded - 1.f, 0.f), 1e18f);
    float3 distance_squared = distance * distance;
    float3 flat_distance = (1.f + distance_squared)
        * exp2(-1.f / max(distance_squared, 1e-20f));
    graded += distance * (pow(1.f + flat_distance, 0.5f * (highlight_contrast - 1.f)) - 1.f);

    distance = saturate(1.f - graded);
    distance_squared = distance * distance;
    flat_distance = distance_squared * distance
        * exp2(1.f - 1.f / max(distance_squared, 1e-20f));
    graded *= pow(1.f + flat_distance, 1.f - shadow_contrast);
    // Preserve exact black, including a zero cone response in a colour.
    graded = float3(normalized.x > 0.f ? graded.x : 0.f,
                    normalized.y > 0.f ? graded.y : 0.f,
                    normalized.z > 0.f ? graded.z : 0.f);
    return renodx::color::bt709::from::LMS(graded * anchor);
}

#endif
