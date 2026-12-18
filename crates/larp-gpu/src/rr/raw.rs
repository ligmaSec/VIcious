//! The title's own reflection denoising while Ray Reconstruction takes the
//! frames.
//!
//! The title denoises its ray-traced reflections before the lighting reads
//! them, in two steps: a spatial filter (`SpatialFilter_Std` or
//! `SpatialFilter`) that gives each pixel a weighted mean of its own ray and
//! of 2 to N rays of its neighbours, and a temporal resolve
//! (`CS_TemporalResolve2_Opaque_FrameStatistics`) that mixes the result with
//! the earlier frames', never by less than a quarter. Ray Reconstruction is a
//! denoiser of its own and is given the finished frame, so it gets
//! reflections another denoiser has already been over: what that one blurred
//! is gone, and what it left boiling Ray Reconstruction cannot tell from the
//! scene.
//!
//! So while Ray Reconstruction takes the frames the two filters are told so
//! by a word in their user data ([`DWORD`]), which the draw state writes
//! where it fills a program's user data (`crate::draw`, `State::bind`):
//! [`ON`] while the last upscaler dispatch was Ray Reconstruction's, 0 while
//! it was Super Resolution's or Ray Reconstruction is not asked for
//! ([`word`]). What the programs do with it is in their rules
//! (`crates/larp-shader/src/emit/by_hash/code.rs`, "Raw reflections"): a
//! pixel that has a ray of its own this frame keeps that ray's colour and hit
//! distance with no neighbour's mixed in. With the word 0 they compute what
//! they did before.
//!
//! The resolve has a rule of its own: given [`ON`], it mixes no earlier frame
//! in, and a pixel's reflection is its one ray of the frame. It is given
//! [`ON`] only where each pixel's reflection reaches the lighting as a texel
//! of its own ([`super::reflections_per_pixel`]): the active tier traces the
//! reflections at the screen's resolution (GI Ultra) and the title resolves
//! them directly, not through its 2x upscaler of half-resolution reflections
//! (`apps/larp`'s `ultra_reflections` makes it so at Ultra). Elsewhere it is
//! given 0 ([`runs_raw`]) and mixes each pixel's ray with the earlier frames
//! as the title mixes its filtered colour.
//!
//! Why the two. The first version of this module gave the resolve [`ON`] at
//! every tier. In a run of December 15, at GI Ultra but before the direct
//! resolve was in that build, puddles held still only while the view did and
//! shimmered as it moved. The clip of that run shows what shimmered: blocks
//! of 2x2 pixels, each lit or dark as a whole (the edges of the pattern
//! repeat every 2.6 pixels of the 3440-wide output, 2 of the 2656-wide
//! render), that is one ray standing for four pixels, the way the upscaler
//! reads a full-resolution result by half-resolution tiles. Blocks fixed to
//! the screen's pixel grid are no noise Ray Reconstruction can average over
//! its jitter: it takes them for detail of the scene, and they slide over the
//! surface as the view moves. The second version gave the resolve 0
//! everywhere, which hid the blocks under the title's blend (up to 94% of a
//! pixel from the earlier frames at 16 frames kept) and softened every
//! reflection with it. Where a pixel's reflection is its own, nothing stands
//! for four pixels, and the one ray a pixel is the input Ray Reconstruction
//! is made for; at half resolution a texel always stands for four pixels,
//! and the blend stays.
//!
//! What stays the title's:
//! - a pixel the title traced no ray for this frame (the filter's packed
//!   word, bit 29) is still filled from its neighbours' rays: it has nothing
//!   else;
//! - where the resolve is given 0, its blend with the earlier frames;
//! - a pixel the resolve has no earlier frame for still stores the mean of
//!   the texels around it for that frame;
//! - the glass and water reflections' resolve (`TemporalResolve1_Alpha`).
//!
//! The word follows the last upscaler dispatch recorded, so a frame Super
//! Resolution takes back has its reflections unfiltered once.
//!
//! Not known, the game not being run here: how the picture looks, whether
//! rippled water with one ray a pixel of its own still shimmers as the view
//! moves, and whether the boiling on reflective floors seen before raw
//! reflections, with Ray Reconstruction and without it, was the filters' or
//! the resolve's.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

use larp_shader::emit::UserData;

/// Metadata for a reflection filter or temporal-resolve program carrying a
/// raw-reflection shift word in an unused user-data dword.
struct Program {
    hash: &'static str,
    name: &'static str,
    dword: u32,
    resolve: bool,
}

/// All reflection spatial-filter and opaque temporal-resolve programs across
/// both `route_byte == 1` (`CS_SpatialFilter*` + `CS_TemporalResolve2_Opaque_FrameStatistics`)
/// and direct full-res `route_byte == 0` (`PS_TiledUpscale*` + `CS_TemporalResolveOpaque*`),
/// kept sorted by `hash` for `binary_search_by_key`.
const PROGRAMS: [Program; 9] = [
    Program { hash: "2d688b3b582b8352", name: "PS_TiledUpscale_PBR_MATERIAL_COUNT", dword: 11, resolve: false },
    Program { hash: "4031c6c05fa7ec48", name: "CS_TemporalResolveOpaque_FrameStatistics", dword: 7, resolve: true },
    Program { hash: "63381c3250b287fa", name: "SpatialFilter_Std", dword: 6, resolve: false },
    Program { hash: "71883e40620a567a", name: "TemporalResolve2_Opaque_FrameStatistics", dword: 6, resolve: true },
    Program { hash: "791a92afb55bdaf6", name: "PS_TiledUpscale_FrameStats_PBR_MATERIAL_STANDARD", dword: 11, resolve: false },
    Program { hash: "81c535cf85fd9fd5", name: "CS_TemporalResolveOpaque", dword: 7, resolve: true },
    Program { hash: "b0b1393933688a5a", name: "PS_TiledUpscale_FrameStats_PBR_MATERIAL_COUNT", dword: 11, resolve: false },
    Program { hash: "cd813f092d2867fa", name: "PS_TiledUpscale_PBR_MATERIAL_STANDARD", dword: 11, resolve: false },
    Program { hash: "ff6fdf23ce0b9048", name: "SpatialFilter", dword: 6, resolve: false },
];

/// Whether program `program` of [`PROGRAMS`] runs without the title's denoising
/// while Ray Reconstruction takes the frames, with each pixel's reflection its
/// own (`per_pixel`) or not. Spatial filters always run raw; opaque temporal
/// resolves run raw only when reflections are full-resolution and direct.
fn runs_raw(program: usize, per_pixel: bool) -> bool {
    per_pixel || !PROGRAMS[program].resolve
}

/// The word while Ray Reconstruction takes the frames. The rules shift by it:
/// a sample count or a weight shifted right by 31 is 0, and by 0 is itself.
pub(crate) const ON: u32 = 31;

/// The last upscaler dispatch was Ray Reconstruction's.
static TAKES: AtomicBool = AtomicBool::new(false);
/// Executions of the three programs given [`ON`], and given 0 while Ray
/// Reconstruction was watched for.
pub(crate) static RAW: AtomicU64 = AtomicU64::new(0);
pub(crate) static FILTERED: AtomicU64 = AtomicU64::new(0);
/// Executions, while Ray Reconstruction was watched for, of a translation of
/// one of them that does not read the word.
pub(crate) static UNREAD: AtomicU64 = AtomicU64::new(0);

/// An upscaler dispatch was recorded: by Ray Reconstruction, or by Super
/// Resolution in its place.
pub(crate) fn upscaled(by_ray_reconstruction: bool) {
    TAKES.store(by_ray_reconstruction, Relaxed);
}

/// The word: [`ON`] where Ray Reconstruction is watched for and took the
/// last upscaler dispatch.
fn value(watching: bool, takes: bool) -> u32 {
    if watching && takes { ON } else { 0 }
}

/// The word program `program` of [`PROGRAMS`] is given: [`value`] where it
/// runs raw ([`runs_raw`]), else 0, by which its rule shifts nothing.
fn given(program: usize, watching: bool, takes: bool, per_pixel: bool) -> u32 {
    if runs_raw(program, per_pixel) { value(watching, takes) } else { 0 }
}

/// Whether a translation reads the program's designated user-data dword: its
/// raw-reflection rules are in it.
fn reads(user_data: &[UserData], dword: u32) -> bool {
    user_data.iter().any(|u| u.index == dword)
}

/// What [`word`] gives program `program` of [`PROGRAMS`], whose translation
/// reads the word or not (`reads`): nothing where it does not, else
/// [`given`].
fn word_at(program: usize, reads: bool, watching: bool, takes: bool, per_pixel: bool) -> Option<u32> {
    reads.then(|| given(program, watching, takes, per_pixel))
}

/// For an execution of compute or pixel program `hash`, whose translation reads
/// the user data `user_data`: the `(dword_index, word)` to write, if it is one
/// of [`PROGRAMS`] and reads its designated dword. Always returns a pair for
/// matching patched translations, including `word = 0`, because the rules shift
/// by that dword and must not read whatever stale root constant the title left.
pub(crate) fn word(hash: &str, user_data: &[UserData]) -> Option<(u32, u32)> {
    let program = PROGRAMS.binary_search_by_key(&hash, |p| p.hash).ok()?;
    let info = &PROGRAMS[program];
    let watching = super::watching();
    let takes = TAKES.load(Relaxed);
    // Read only while it can matter: it reads the title's tables.
    let per_pixel = watching && takes && super::reflections_per_pixel();
    let Some(word) = word_at(program, reads(user_data, info.dword), watching, takes, per_pixel) else {
        // A translation made without the rules: another build's code (the rules go by the
        // code's length and FNV), or a translation cache that was not made again. The resolve
        // then keeps the title's blend, as it does where a texel stands for a block of pixels.
        if watching && runs_raw(program, per_pixel) {
            UNREAD.fetch_add(1, Relaxed);
            static SAID: [AtomicBool; PROGRAMS.len()] = [const { AtomicBool::new(false) }; PROGRAMS.len()];
            if !SAID[program].swap(true, Relaxed) {
                tracing::warn!(
                    "Ray Reconstruction: raw reflections: {} ({hash}) is translated without its rule, so its \
                     part of the title's denoising stays",
                    info.name
                );
            }
        }
        return None;
    };
    if word == ON {
        RAW.fetch_add(1, Relaxed);
        static SAID: [AtomicBool; PROGRAMS.len()] = [const { AtomicBool::new(false) }; PROGRAMS.len()];
        if !SAID[program].swap(true, Relaxed) {
            tracing::info!(
                "Ray Reconstruction: raw reflections: {} ({hash}) runs without the title's denoising while Ray \
                 Reconstruction takes the frames",
                info.name
            );
        }
    } else if watching {
        FILTERED.fetch_add(1, Relaxed);
        if takes && !runs_raw(program, per_pixel) {
            static SAID: [AtomicBool; PROGRAMS.len()] = [const { AtomicBool::new(false) }; PROGRAMS.len()];
            if !SAID[program].swap(true, Relaxed) {
                tracing::info!(
                    "Ray Reconstruction: raw reflections: {} ({hash}) keeps the title's blend with the earlier \
                     frames while Ray Reconstruction takes the frames: a reflection texel stands for a block of \
                     pixels (half resolution, or the title's 2x upscaler)",
                    info.name
                );
            }
        }
    }
    Some((info.dword, word))
}

#[cfg(test)]
mod tests {
    use super::*;
    use larp_shader::RootType;

    /// The user data a program's translation reads when its rule is active.
    fn with_the_rules(dword: u32) -> Vec<UserData> {
        vec![
            UserData { index: 4, slot: 0, root: RootType::Table, dword: 0 },
            UserData { index: 5, slot: 1, root: RootType::Table, dword: 0 },
            UserData { index: dword, slot: 2, root: RootType::Constants, dword: u32::from(dword != 6) },
            UserData { index: 10, slot: 0, root: RootType::Other(larp_shader::emit::USER_GROUP_BASE), dword: 0 },
        ]
    }

    #[test]
    fn the_programs_are_sorted_and_each_is_there_once() {
        // `word` finds a program by binary search.
        assert!(PROGRAMS.windows(2).all(|w| w[0].hash < w[1].hash));
        assert!(
            PROGRAMS
                .iter()
                .all(|p| p.hash.len() == 16 && p.hash.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
        );
        // Every resolve entry matches `hit::resolve_spec`, and no filter entry does.
        for p in &PROGRAMS {
            assert_eq!(p.resolve, crate::rr::hit::resolve_spec(p.hash).is_some(), "{}", p.hash);
        }
    }

    #[test]
    fn only_the_known_programs_are_given_a_word() {
        for p in &PROGRAMS {
            let user_data = with_the_rules(p.dword);
            assert_eq!(word(p.hash, &user_data), Some((p.dword, 0)), "{}", p.hash);
        }
        let user_data = with_the_rules(6);
        // The glass and water reflections' resolve, a hash between entries, one before and one after.
        for other in ["34992f2b65a789a5", "63381c3250b287fb", "0000000000000000", "ffffffffffffffff", ""] {
            assert_eq!(word(other, &user_data), None, "{other}");
        }
    }

    #[test]
    fn the_word_is_always_given_and_is_0_while_ray_reconstruction_is_not_watched_for() {
        // No test asks for Ray Reconstruction (`super::super::prepared` is not called): the programs find 0 and
        // compute what they did before, whatever the last dispatch was.
        assert!(!crate::rr::watching());
        for takes in [false, true] {
            upscaled(takes);
            for p in &PROGRAMS {
                let user_data = with_the_rules(p.dword);
                assert_eq!(word(p.hash, &user_data), Some((p.dword, 0)), "{}", p.hash);
            }
        }
        upscaled(false);
        // Nothing was counted: the counts are of the frames Ray Reconstruction was watched for.
        assert_eq!(RAW.load(Relaxed), 0);
        assert_eq!(FILTERED.load(Relaxed), 0);
        assert_eq!(UNREAD.load(Relaxed), 0);
    }

    #[test]
    fn a_translation_without_the_rules_is_given_none() {
        for p in &PROGRAMS {
            let mut user_data = with_the_rules(p.dword);
            assert!(reads(&user_data, p.dword), "{}", p.hash);
            user_data.retain(|u| u.index != p.dword);
            assert!(!reads(&user_data, p.dword), "{}", p.hash);
            assert_eq!(word(p.hash, &user_data), None, "{}", p.hash);
        }
        assert_eq!(word(PROGRAMS[0].hash, &[]), None);
    }

    #[test]
    fn the_rules_read_the_dword_the_word_is_written_at() {
        // `s_mov_b32 s97, s<n>` is `0xBEE1_03<n>` (CS: `s6` x3, `s7` x2);
        // `s_mov_b32 s100, s<n>` is `0xBEE4_03<n>` (PS: `s11` x4).
        let rules = include_str!("../../../larp-shader/src/emit/by_hash/code.rs");
        assert_eq!(rules.matches("0xBEE1_0306, //").count(), 3);
        assert_eq!(rules.matches("0xBEE1_0307, //").count(), 2);
        assert_eq!(rules.matches("0xBEE4_030B, //").count(), 4);
        assert_eq!(
            rules.matches("0xBEE1_03").count() + rules.matches("0xBEE4_030B").count(),
            PROGRAMS.len()
        );
    }

    #[test]
    fn the_word_is_on_only_where_ray_reconstruction_is_watched_for_and_took_the_last_frame() {
        assert_eq!(value(true, true), ON);
        assert_eq!(value(true, false), 0);
        assert_eq!(value(false, true), 0);
        assert_eq!(value(false, false), 0);
    }

    #[test]
    fn the_filters_run_raw_and_the_resolve_only_where_each_pixel_has_a_reflection_of_its_own() {
        // Where a texel stands for a block of pixels (half resolution, or the title's 2x upscaler), the resolve
        // keeps the title's blend. Where each pixel's reflection is its own, it runs raw with the filters.
        for (program, info) in PROGRAMS.iter().enumerate() {
            assert!(runs_raw(program, true), "{}", info.hash);
            assert_eq!(runs_raw(program, false), !info.resolve, "{}", info.hash);
            for per_pixel in [false, true] {
                for (watching, takes) in [(false, false), (false, true), (true, false), (true, true)] {
                    let want = if info.resolve && !per_pixel { 0 } else { value(watching, takes) };
                    assert_eq!(
                        given(program, watching, takes, per_pixel),
                        want,
                        "{} {watching} {takes} {per_pixel}",
                        info.hash
                    );
                }
            }
        }
        // Without Ray Reconstruction taking the frames nothing changes, per pixel or not.
        for per_pixel in [false, true] {
            for (watching, takes) in [(false, false), (false, true), (true, false)] {
                for program in 0..PROGRAMS.len() {
                    assert_eq!(given(program, watching, takes, per_pixel), 0);
                }
            }
        }
    }

    #[test]
    fn a_translation_that_reads_the_word_is_given_what_its_program_is_given() {
        for program in 0..PROGRAMS.len() {
            for per_pixel in [false, true] {
                for (watching, takes) in [(false, false), (false, true), (true, false), (true, true)] {
                    assert_eq!(
                        word_at(program, true, watching, takes, per_pixel),
                        Some(given(program, watching, takes, per_pixel))
                    );
                    assert_eq!(word_at(program, false, watching, takes, per_pixel), None);
                }
            }
        }
    }

    #[test]
    fn the_resolves_weight_is_the_titles_unless_each_pixel_has_a_reflection_of_its_own() {
        for (program, info) in PROGRAMS.iter().enumerate() {
            if info.resolve {
                for per_pixel in [false, true] {
                    for (watching, takes) in [(false, false), (false, true), (true, false), (true, true)] {
                        let word = given(program, watching, takes, per_pixel);
                        let raw = per_pixel && watching && takes;
                        for weight in [0.25f32, 0.5, 0.75, 0.9, 0.9375, 0.98] {
                            let want = if raw { 0.0 } else { weight };
                            assert_eq!(
                                f32::from_bits(weight.to_bits() >> (word & 31)),
                                want,
                                "{} {watching} {takes} {per_pixel}",
                                info.hash
                            );
                        }
                    }
                }
            } else {
                for per_pixel in [false, true] {
                    assert_eq!(16u32 >> (given(program, true, true, per_pixel) & 31), 0);
                    assert_eq!(16u32 >> (given(program, true, false, per_pixel) & 31), 16);
                }
            }
        }
    }

    #[test]
    fn without_a_source_no_reflection_is_taken_as_per_pixel() {
        // No test sets the title's tables or the resolve's byte: the resolve keeps the title's blend.
        assert!(!crate::rr::reflections_per_pixel());
    }

    #[test]
    fn a_shift_by_the_word_empties_a_count_and_a_weight() {
        // What the rules do with it (`v_lshrrev_b32 v, s, v`: `v >> (s & 31)`). A sample count is far below
        // 2^31, and the resolve's weight is a float of 0.25 to 1, whose sign bit is clear: both become 0, and
        // 0 as a float is 0.0.
        let shifted = |v: u32, word: u32| v >> (word & 31);
        for count in [0u32, 1, 2, 16, 64, 4096] {
            assert_eq!(shifted(count, ON), 0);
            assert_eq!(shifted(count, 0), count);
        }
        for weight in [0.25f32, 0.5, 0.9375, 0.98, 1.0] {
            assert_eq!(f32::from_bits(shifted(weight.to_bits(), ON)), 0.0);
            assert_eq!(f32::from_bits(shifted(weight.to_bits(), 0)), weight);
        }
    }
}
