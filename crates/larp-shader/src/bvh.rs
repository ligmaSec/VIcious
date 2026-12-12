//! The console GPU's ray-tracing node test, `image_bvh_intersect_ray` and
//! `image_bvh64_intersect_ray`: the node formats, the descriptor's bits, and
//! what the instruction returns for one ray and one node. The emitter
//! lowers the instruction (`emit/intersect.rs`).
//!
//! The instruction tests one ray against one 64-byte node of a bounding
//! volume hierarchy and returns four dwords. Traversal (the stack, instance
//! transforms, culling, the hit distance `numerator / denominator`) is the
//! program's own code.
//!
//! # Node pointers
//!
//! A node pointer's low three bits are the node's kind, the rest its byte
//! offset in 8-byte units: the node is at `(pointer >> 3) << 6` past the
//! base address of the descriptor (40 bits in dword 0 and the low byte of
//! dword 1, in 256-byte units). The 32-bit form takes a 32-bit pointer;
//! the 64-bit form a 64-bit one, with which a program uses one descriptor
//! with base 0 for every structure and adds `address >> 3` itself.
//!
//! | kind | node |
//! |---|---|
//! | 0-3 | triangle 0-3 of a triangle node |
//! | 4 | box node, 16-bit floats (64 bytes) |
//! | 5 | box node, 32-bit floats (128 bytes) |
//! | 6 | instance: not read by the instruction |
//! | 7 | procedural primitive: not read by the instruction |
//!
//! # Box nodes
//!
//! Four child pointers at bytes 0-15 (`0xffff_ffff`: none), then four
//! boxes, each minimum x y z, maximum x y z: 16-bit floats from byte 16
//! (12 bytes a box), or 32-bit floats from byte 16 (24 bytes a box; bytes
//! 112-127 are not read). The result is the pointers of the children whose
//! box the ray enters before its extent, nearest entry first when the
//! descriptor enables box sorting (bit 63), and `0xffff_ffff` for the rest.
//!
//! A plain slab test in single precision can round about one ray in a thousand
//! that meets an axis-aligned box near its faces (walls, window frames) out of
//! the box. When opt-in `LARP_BVH_FAR_SLACK=1` is enabled, the far end of the
//! ray's span through the box is pushed out by [`FAR_SLACK`] of its size, the
//! bound on the rounding of the span's three operations ([`box_entry`]).
//!
//! # Triangle nodes
//!
//! Five vertices of three 32-bit floats at bytes 0-59 and a dword at byte
//! 60 with one byte per triangle: bits 1:0 name the triangle's vertex that
//! barycentric I weighs, bits 3:2 the one J weighs (the builder stores an
//! input triangle's second vertex at the former, its third at the latter
//! and its first at the remaining one, so I and J are the weights of the
//! input triangle's second and third vertices). Triangle `k` of the node
//! uses the node's vertices [`TRIANGLE_VERTICES`]`[k]`. A program that
//! keeps fewer triangles in a node uses the bytes of the unused vertices
//! for its own data.
//!
//! With the descriptor's triangle return mode set (bit 120) the result is
//! the hit distance's numerator, its denominator, and the numerators of I
//! and J over the same denominator, as floats. The denominator is positive
//! for a triangle whose vertices run clockwise seen from the ray's origin
//! in a left-handed coordinate system. A miss returns +infinity, 1.0, 0, 0.
//! The ray's extent is not tested for triangles.
//!
//! # Where this comes from
//!
//! The node formats, the descriptor bits and the tests are those of the
//! public software emulation of this instruction in the open-source Vulkan
//! driver for this GPU family (box test and sorting network as there; the
//! triangle test is the watertight one it uses, Woop, Benthin and Wald,
//! JCGT 2013), and agree with what the title's own structure
//! builder writes and its trace programs read. Not known from either: how
//! the console rounds, which of two boxes entered at the same distance it
//! returns first, and what it returns for a ray exactly through an edge
//! (the lowering: a hit in both triangles of the edge) or for kinds 6 and 7
//! (the lowering: a triangle miss; the title's programs do not read it).

/// The result dword for a box the ray misses, or a child that is not there.
pub const NONE: u32 = 0xffff_ffff;

/// The node's vertices that make triangle 0-3, by the triangle's own
/// vertex numbers 0-2.
pub const TRIANGLE_VERTICES: [[u32; 3]; 4] = [[0, 1, 2], [1, 3, 2], [2, 3, 4], [2, 4, 0]];

/// Descriptor dword 1: boxes are returned nearest first.
pub const BOX_SORT: u32 = 1 << 31;
/// Descriptor dword 3: triangles return the numerators of I and J (clear:
/// a triangle id and a hit status, which nothing here produces).
pub const RETURN_BARYCENTRICS: u32 = 1 << 24;
/// Descriptor dword 3, bits 31:28: the descriptor's type, a ray-tracing
/// structure.
pub const DESCRIPTOR_TYPE: u32 = 8;

/// [`TRIANGLE_VERTICES`] of triangle `k` in four bits each, vertex 0 lowest
/// (as the public descriptions of the format give it: 0x210, 0x231, 0x432,
/// 0x042).
pub fn vertex_map(k: u32) -> u32 {
    let v = TRIANGLE_VERTICES[(k & 3) as usize];
    v[0] | v[1] << 4 | v[2] << 8
}

/// What a triangle the ray misses returns.
pub const MISS: [f32; 4] = [f32::INFINITY, 1.0, 0.0, 0.0];

/// How far the box test pushes out the far end of a ray's span through a
/// box, relative to its size: `2 γ₃` with `γ₃ = 3u / (1 − 3u)` and
/// `u = 2⁻²⁴`, which bounds the rounding of the subtraction, the
/// multiplication and the comparison the span's ends come from (Ize,
/// "Robust BVH Ray Traversal", JCGT 2013).
pub const FAR_SLACK: f32 = 3.576_279_5e-7;

/// The box test of one box as the lowering does it (`emit/intersect.rs`
/// `bvh_boxes`), op for op in single precision: the distance the ray
/// enters the box at if it meets the box before `extent`, else `None`. The
/// inverse direction is held finite; the far end is pushed out by
/// [`FAR_SLACK`] of its size; a NaN anywhere misses, and a box whose
/// minimum x is NaN is switched off.
pub fn box_entry(min: [f32; 3], max: [f32; 3], origin: [f32; 3], inverse: [f32; 3], extent: f32) -> Option<f32> {
    box_entry_with(min, max, origin, inverse, extent, FAR_SLACK)
}

/// [`box_entry`] with the far end pushed out by `slack` of its size.
fn box_entry_with(
    min: [f32; 3],
    max: [f32; 3],
    origin: [f32; 3],
    inverse: [f32; 3],
    extent: f32,
    slack: f32,
) -> Option<f32> {
    // The host's minimum and maximum return the operand that is a number.
    let (mut near, mut far) = ([0.0f32; 3], [0.0f32; 3]);
    for a in 0..3 {
        let inverse = inverse[a].max(-f32::MAX).min(f32::MAX);
        let low = (min[a] - origin[a]) * inverse;
        let high = (max[a] - origin[a]) * inverse;
        near[a] = low.min(high);
        far[a] = low.max(high);
    }
    let enter = near[0].max(near[1]).max(near[2]);
    let leave = far[0].min(far[1]).min(far[2]);
    let leave = leave + leave.abs() * slack;
    let from = enter.max(0.0);
    (leave >= from && enter < extent && !min[0].is_nan()).then_some(enter)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A small deterministic generator (xorshift64*), so the cases are the
    /// same on every run.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
        }
        /// Uniform in [lo, hi).
        fn range(&mut self, lo: f32, hi: f32) -> f32 {
            lo + (hi - lo) * ((self.next() >> 40) as f32 / (1u64 << 24) as f32)
        }
        /// A coordinate in [lo, hi], on one of its ends a third of the time
        /// each way: points on a box's faces, edges and corners.
        fn on_or_in(&mut self, lo: f32, hi: f32) -> f32 {
            match self.next() % 6 {
                0 | 1 => lo,
                2 | 3 => hi,
                _ => self.range(lo, hi),
            }
        }
    }

    fn sub(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
        [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
    }

    fn inverse(d: [f32; 3]) -> [f32; 3] {
        d.map(|x| 1.0 / x)
    }

    /// Rays from `origin(rng, target)` through a point of a box that
    /// `make(rng)` gives (minimum, maximum), the point on the box's faces,
    /// edges and corners as often as inside (along the axes `faces` names;
    /// inside along the others): how many the test with `slack` loses, of
    /// `n`. Every such ray meets the box.
    fn lost(
        seed: u64,
        n: usize,
        slack: f32,
        faces: [bool; 3],
        make: impl Fn(&mut Rng) -> ([f32; 3], [f32; 3]),
        ray: impl Fn(&mut Rng, [f32; 3]) -> ([f32; 3], [f32; 3]),
    ) -> usize {
        let mut rng = Rng(seed);
        (0..n)
            .filter(|_| {
                let (min, max) = make(&mut rng);
                let target: [f32; 3] = std::array::from_fn(|a| {
                    if faces[a] { rng.on_or_in(min[a], max[a]) } else { rng.range(min[a], max[a]) }
                });
                let (origin, direction) = ray(&mut rng, target);
                box_entry_with(min, max, origin, inverse(direction), f32::INFINITY, slack).is_none()
            })
            .count()
    }

    /// A wall's box: flat in z at 3, 0.5 to 3 wide in x and y.
    fn wall(rng: &mut Rng) -> ([f32; 3], [f32; 3]) {
        let min = [rng.range(-5.0, 5.0), rng.range(-5.0, 5.0), 3.0];
        (min, [min[0] + rng.range(0.5, 3.0), min[1] + rng.range(0.5, 3.0), 3.0])
    }

    /// A box of any shape.
    fn any_box(rng: &mut Rng) -> ([f32; 3], [f32; 3]) {
        let min: [f32; 3] = std::array::from_fn(|_| rng.range(-5.0, 5.0));
        let size: [f32; 3] = std::array::from_fn(|_| rng.range(0.01, 4.0));
        (min, std::array::from_fn(|a| min[a] + size[a]))
    }

    /// From a point in front of the wall.
    fn from_front(rng: &mut Rng, target: [f32; 3]) -> ([f32; 3], [f32; 3]) {
        let origin = [rng.range(-6.0, 6.0), rng.range(-6.0, 6.0), rng.range(-2.0, 2.9)];
        (origin, sub(target, origin))
    }

    /// From a millimetre off the wall's plane: the ray all but runs along it.
    fn grazing(rng: &mut Rng, target: [f32; 3]) -> ([f32; 3], [f32; 3]) {
        let origin = [rng.range(-6.0, 6.0), rng.range(-6.0, 6.0), 2.999];
        (origin, sub(target, origin))
    }

    /// In the plane x = the target's x: the direction's x is 0. (The target
    /// is not on a face of x: a ray that lies in the plane of a face is
    /// neither in nor out of the box, and the test keeps it on the minimum's
    /// face and drops it on the maximum's.)
    fn flat_x(rng: &mut Rng, target: [f32; 3]) -> ([f32; 3], [f32; 3]) {
        let origin = [target[0], rng.range(-6.0, 6.0), rng.range(-2.0, 2.9)];
        let mut d = sub(target, origin);
        d[0] = 0.0;
        (origin, d)
    }

    /// From anywhere around.
    fn from_anywhere(rng: &mut Rng, target: [f32; 3]) -> ([f32; 3], [f32; 3]) {
        let origin: [f32; 3] = std::array::from_fn(|_| rng.range(-8.0, 8.0));
        (origin, sub(target, origin))
    }

    const N: usize = 1_000_000;
    const ALL: [bool; 3] = [true; 3];
    const NOT_X: [bool; 3] = [false, true, true];

    #[test]
    fn a_ray_that_meets_a_box_is_never_lost() {
        let cases = [
            ("wall-aligned", lost(1, N, FAR_SLACK, ALL, wall, from_front), lost(1, N, 0.0, ALL, wall, from_front)),
            ("grazing", lost(2, N, FAR_SLACK, ALL, wall, grazing), lost(2, N, 0.0, ALL, wall, grazing)),
            ("zero component", lost(3, N, FAR_SLACK, NOT_X, wall, flat_x), lost(3, N, 0.0, NOT_X, wall, flat_x)),
            ("random", lost(4, N, FAR_SLACK, ALL, any_box, from_anywhere), lost(4, N, 0.0, ALL, any_box, from_anywhere)),
        ];
        for (name, now, plain) in cases {
            eprintln!("{name}: {now} of {N} lost ({plain} by the plain slab test)");
        }
        assert!(cases.iter().all(|c| c.1 == 0), "rays lost: {cases:?}");
    }

    #[test]
    fn the_plain_slab_test_loses_rays_at_walls() {
        // What the slack is for: without it, rays through a wall's box near
        // its edges are lost.
        assert!(lost(1, N, 0.0, ALL, wall, from_front) > 0);
        assert!(lost(2, N, 0.0, ALL, wall, grazing) > 0);
    }

    #[test]
    fn a_ray_that_misses_a_box_by_a_thousandth_still_misses() {
        let mut rng = Rng(5);
        for _ in 0..N {
            let (min, max) = any_box(&mut rng);
            let size: [f32; 3] = std::array::from_fn(|a| max[a] - min[a]);
            let gap = 1e-3;
            // A line in a plane of z inside the box, past the corner at the
            // box's maximum x and y by a thousandth of the box's size: it
            // runs along x + y = c and never enters.
            let z = rng.range(min[2], max[2]);
            let s = rng.range(0.5, 4.0);
            let past = [max[0] + gap * size[0], max[1] + gap * size[1]];
            let origin = [past[0] - s * size[0], past[1] + s * size[1], z];
            let direction = [size[0], -size[1], 0.0];
            assert_eq!(box_entry(min, max, origin, inverse(direction), f32::INFINITY), None, "{min:?} {max:?} {origin:?}");
            // Beside a face: in the plane a thousandth past the box's maximum
            // z, running across it.
            let above = max[2] + gap * size[2];
            let origin = [min[0] - 1.0, rng.range(min[1], max[1]), above];
            let direction = [rng.range(0.1, 1.0), rng.range(-0.2, 0.2), 0.0];
            assert_eq!(box_entry(min, max, origin, inverse(direction), f32::INFINITY), None, "{min:?} {max:?} {origin:?}");
        }
    }
}
