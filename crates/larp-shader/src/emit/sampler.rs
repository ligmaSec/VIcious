//! Immediate samplers: the console's four sampler words (the GPU's public
//! `SQ_IMG_SAMP_WORD0-3` layout) as a D3D12 static sampler.
//!
//! Word 0: address modes x, y, z (bits 0-8, 3 each), log2 of the maximum
//! anisotropy (9-11), comparison function (12-14), reduction (29-30: 0
//! filtering, 1 minimum, 2 maximum). Word 1: minimum and maximum LOD
//! (0-11, 12-23, unsigned 4.8). Word 2: LOD bias (0-13, signed 5.8),
//! secondary LOD bias (14-19, signed 1.4), magnification and minification
//! filters (20-21, 22-23: point, linear, anisotropic point, anisotropic
//! linear), mip filter (26-27: none, point, linear). Word 3: border colour
//! (30-31: transparent black, opaque black, opaque white, custom).
//!
//! Comparison is the sampling instruction's, not the sampler's: the console
//! encodes a comparison function in every sampler (D3D's default, less or
//! equal, when unused).

/// A static sampler in D3D12 terms; the integers are the `D3D12_FILTER`,
/// `D3D12_TEXTURE_ADDRESS_MODE`, `D3D12_COMPARISON_FUNC` and
/// `D3D12_STATIC_BORDER_COLOR` values.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StaticSampler {
    pub filter: u32,
    /// U, V, W.
    pub address: [u32; 3],
    pub mip_lod_bias: f32,
    pub max_anisotropy: u32,
    pub comparison: u32,
    pub border: u32,
    pub min_lod: f32,
    pub max_lod: f32,
}

// The floats come from fixed-point fields: never NaN.
impl Eq for StaticSampler {}

impl StaticSampler {
    /// Decodes the four sampler words.
    pub fn from_words(w: [u32; 4]) -> Self {
        let bits = |word: u32, at: u32, n: u32| word >> at & ((1 << n) - 1);
        // wrap, mirror, clamp, mirror once; the half-border modes have no
        // D3D form and become their nearest.
        let address = |m: u32| [1, 2, 3, 5, 3, 5, 4, 5][m as usize];
        let (mag, min, mip) = (bits(w[2], 20, 2), bits(w[2], 22, 2), bits(w[2], 26, 2));
        let reduction = match bits(w[0], 29, 2) {
            1 => 2,
            2 => 3,
            _ => 0,
        };
        let filter = if mag >= 2 || min >= 2 {
            0x55 | reduction << 7
        } else {
            (min & 1) << 4 | (mag & 1) << 2 | u32::from(mip == 2) | reduction << 7
        };
        let lod = |v: u32| v as f32 / 256.0;
        let min_lod = lod(bits(w[1], 0, 12));
        // Without a mip filter the base level (`min_lod`) is sampled.
        let max_lod = if mip == 0 {
            min_lod
        } else {
            lod(bits(w[1], 12, 12))
        };
        let bias = ((bits(w[2], 0, 14) << 18) as i32 >> 18) as f32 / 256.0;
        let bias_sec = ((bits(w[2], 14, 6) << 26) as i32 >> 26) as f32 / 16.0;
        // D3D12_MIP_LOD_BIAS_MIN (-16.0) ..= D3D12_MIP_LOD_BIAS_MAX (15.99).
        let mip_lod_bias = (bias + bias_sec).clamp(-16.0, 15.99);
        StaticSampler {
            filter,
            address: [0, 3, 6].map(|at| address(bits(w[0], at, 3))),
            mip_lod_bias,
            max_anisotropy: 1 << bits(w[0], 9, 3).min(4),
            comparison: bits(w[0], 12, 3) + 1,
            // shortcut: a custom border colour (type 3, a table entry) becomes
            // transparent black; upgrade when a title uses one.
            border: bits(w[3], 30, 2) % 3,
            min_lod,
            max_lod,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::StaticSampler;

    fn pack_bias(primary_q5_8: i32, sec_q1_4: i32, mip: u32) -> [u32; 4] {
        let w2 = ((primary_q5_8 as u32) & 0x3FFF)
            | (((sec_q1_4 as u32) & 0x3F) << 14)
            | ((mip & 3) << 26);
        [0, 0, w2, 0]
    }

    #[test]
    fn decodes_secondary_lod_bias_and_clamps_sum_to_d3d12_range() {
        // Secondary bias alone (signed 1.4: -2.0 ..= 1.9375).
        assert_eq!(StaticSampler::from_words(pack_bias(0, -32, 2)).mip_lod_bias, -2.0);
        assert_eq!(StaticSampler::from_words(pack_bias(0, 31, 2)).mip_lod_bias, 1.9375);
        assert_eq!(StaticSampler::from_words(pack_bias(0, -24, 2)).mip_lod_bias, -1.5);
        assert_eq!(StaticSampler::from_words(pack_bias(0, 0, 2)).mip_lod_bias, 0.0);

        // Primary + secondary sum.
        assert_eq!(StaticSampler::from_words(pack_bias(128, -24, 2)).mip_lod_bias, -1.0);

        // D3D12 clamp to [-16.0, 15.99].
        assert_eq!(StaticSampler::from_words(pack_bias(-15 * 256, -32, 2)).mip_lod_bias, -16.0);
        assert_eq!(StaticSampler::from_words(pack_bias(-32 * 256, -32, 2)).mip_lod_bias, -16.0);
        assert_eq!(StaticSampler::from_words(pack_bias(15 * 256, 16, 2)).mip_lod_bias, 15.99);
        assert_eq!(StaticSampler::from_words(pack_bias(31 * 256, 31, 2)).mip_lod_bias, 15.99);
    }

    #[test]
    fn mip_none_preserves_min_lod_for_both_bounds() {
        // min_lod = 3.5 (896 / 256), max_lod = 10.0 (2560 / 256).
        let w1 = (896u32) | (2560u32 << 12);
        let mip_none = StaticSampler::from_words([0, w1, 0, 0]);
        assert_eq!(mip_none.min_lod, 3.5);
        assert_eq!(mip_none.max_lod, 3.5);

        let mip_point = StaticSampler::from_words([0, w1, 1 << 26, 0]);
        assert_eq!(mip_point.min_lod, 3.5);
        assert_eq!(mip_point.max_lod, 10.0);

        let mip_linear = StaticSampler::from_words([0, w1, 2 << 26, 0]);
        assert_eq!(mip_linear.min_lod, 3.5);
        assert_eq!(mip_linear.max_lod, 10.0);
    }
}
