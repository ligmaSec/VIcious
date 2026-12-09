// traced_tmin.hlsli: the t min a replacement's host ray query traces from, as the translation traces
// from it (larp_shader emit/rayquery.rs traced_tmin, traced_tmin_const). Every replacement whose t min
// is not a constant of at least 0 takes it through these.
#ifndef TRACED_TMIN_HLSLI
#define TRACED_TMIN_HLSLI
// The title's t min `t` where it is a positive normal number or +infinity, else +0: DXR and Vulkan
// take no negative TMin (the console's walk, which takes a triangle at t min <= t, could take one
// behind the origin there; the host traces from 0), and the console's float mode (FLOAT_MODE 0xC0)
// flushes a denormal t min to 0. On the bits, so no host compare flushes them. A NaN gives +0: a valid
// ray also needs tmin_ordered.
float traced_tmin(float t)
{
    uint b = asuint(t);
    return ((b - 0x00800000u) <= 0x7F000000u) ? t : 0.0f;
}
// Whether the title's t min `t` is a number: with a NaN the console's walk takes no triangle (its
// t min <= t fails), and the ray is not traced.
bool tmin_ordered(float t)
{
    return (asuint(t) & 0x7FFFFFFFu) <= 0x7F800000u;
}
#endif
