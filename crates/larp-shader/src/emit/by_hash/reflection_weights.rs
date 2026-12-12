// TemporalResolve2_Opaque_FrameStatistics (71883e40620a567a). Each of the
// five unrolled rows uses a half-precision FMA for the denominator of the
// moment weight. Give nearby rays more influence with 1/(1 + 2*d²) in
// place of 1/(1 + 5*d²). Leave the history floor and blur passes alone.
{
    const fn weight(from: usize) -> Code {
        Code {
            len: 8512,
            fnv: 0x425f_4f8e_ab8c_7578,
            from,
            to: from + 4,
            words: &[0x4000],
            every_host: true,
        }
    }
    &[weight(0x894), weight(0x964), weight(0xa34), weight(0xb04), weight(0xbd4)]
}
