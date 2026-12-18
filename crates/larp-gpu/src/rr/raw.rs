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

/// The programs, sorted: `SpatialFilter_Std`, the opaque temporal resolve
/// ([`super::hit::RESOLVE`]) and `SpatialFilter`.
pub(crate) const PROGRAMS: [&str; 3] = ["63381c3250b287fa", "71883e40620a567a", "ff6fdf23ce0b9048"];
/// What the log calls them.
const NAMES: [&str; 3] = ["SpatialFilter_Std", "TemporalResolve2_Opaque_FrameStatistics", "SpatialFilter"];
/// Whether each of [`PROGRAMS`] runs without the title's denoising while Ray
/// Reconstruction takes the frames, where each pixel's reflection is a texel
/// of its own ([`super::reflections_per_pixel`]): all three.
const RUNS_RAW_PER_PIXEL: [bool; 3] = [true, true, true];
/// The same where a texel stands for a block of pixels (half resolution, or
/// the title's 2x upscaler): the two filters. The resolve is given 0 and
/// keeps the title's blend with the earlier frames (the module's notes); its
/// rule reads the dword, which then holds 0 and not the title's argument.
const RUNS_RAW_SHARED: [bool; 3] = [true, false, true];

/// Whether program `program` of [`PROGRAMS`] runs raw while Ray
/// Reconstruction takes the frames, with each pixel's reflection its own
/// (`per_pixel`) or not.
fn runs_raw(program: usize, per_pixel: bool) -> bool {
    if per_pixel { RUNS_RAW_PER_PIXEL[program] } else { RUNS_RAW_SHARED[program] }
}

/// The user-data dword the word is written at. The three programs' root
/// signature has four root constants there (root parameter 2, dwords 6 to 9)
/// that no build of them reads; their rules read the first, from the register
/// the console has it in as a program is entered (`s6`).
pub(crate) const DWORD: u32 = 6;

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

/// Whether a translation reads the word: its rules are in it.
fn reads(user_data: &[UserData]) -> bool {
    user_data.iter().any(|u| u.index == DWORD)
}

/// What [`word`] gives program `program` of [`PROGRAMS`], whose translation
/// reads the word or not (`reads`): nothing where it does not, else
/// [`given`].
fn word_at(program: usize, reads: bool, watching: bool, takes: bool, per_pixel: bool) -> Option<u32> {
    reads.then(|| given(program, watching, takes, per_pixel))
}

/// For an execution of the compute program `hash`, whose translation reads
/// the user data `user_data`: the word to write at [`DWORD`], if it is one of
/// the three and reads it. Always one for them, 0 too: their rules read the
/// dword, and what the title's root argument holds there is not theirs to
/// shift by.
pub(crate) fn word(hash: &str, user_data: &[UserData]) -> Option<u32> {
    let program = PROGRAMS.binary_search(&hash).ok()?;
    let watching = super::watching();
    let takes = TAKES.load(Relaxed);
    // Read only while it can matter: it reads the title's tables.
    let per_pixel = watching && takes && super::reflections_per_pixel();
    let Some(word) = word_at(program, reads(user_data), watching, takes, per_pixel) else {
        // A translation made without the rules: another build's code (the rules go by the
        // code's length and FNV), or a translation cache that was not made again. The resolve
        // then keeps the title's blend, as it does where a texel stands for a block of pixels.
        if watching && runs_raw(program, per_pixel) {
            UNREAD.fetch_add(1, Relaxed);
            static SAID: [AtomicBool; 3] = [const { AtomicBool::new(false) }; 3];
            if !SAID[program].swap(true, Relaxed) {
                tracing::warn!(
                    "Ray Reconstruction: raw reflections: {} ({hash}) is translated without its rule, so its \
                     part of the title's denoising stays",
                    NAMES[program]
                );
            }
        }
        return None;
    };
    if word == ON {
        RAW.fetch_add(1, Relaxed);
        static SAID: [AtomicBool; 3] = [const { AtomicBool::new(false) }; 3];
        if !SAID[program].swap(true, Relaxed) {
            tracing::info!(
                "Ray Reconstruction: raw reflections: {} ({hash}) runs without the title's denoising while Ray \
                 Reconstruction takes the frames",
                NAMES[program]
            );
        }
    } else if watching {
        FILTERED.fetch_add(1, Relaxed);
        if takes && !runs_raw(program, per_pixel) {
            static SAID: [AtomicBool; 3] = [const { AtomicBool::new(false) }; 3];
            if !SAID[program].swap(true, Relaxed) {
                tracing::info!(
                    "Ray Reconstruction: raw reflections: {} ({hash}) keeps the title's blend with the earlier \
                     frames while Ray Reconstruction takes the frames: a reflection texel stands for a block of \
                     pixels (half resolution, or the title's 2x upscaler)",
                    NAMES[program]
                );
            }
        }
    }
    Some(word)
}

#[cfg(test)]
mod tests {
    use super::*;
    use larp_shader::RootType;

    /// The user data the three programs' translations read, as the translator lists it with their rules:
    /// two tables, the word and the first group's number.
    fn with_the_rules() -> Vec<UserData> {
        vec![
            UserData { index: 4, slot: 0, root: RootType::Table, dword: 0 },
            UserData { index: 5, slot: 1, root: RootType::Table, dword: 0 },
            UserData { index: DWORD, slot: 2, root: RootType::Constants, dword: 0 },
            UserData { index: 10, slot: 0, root: RootType::Other(larp_shader::emit::USER_GROUP_BASE), dword: 0 },
        ]
    }

    #[test]
    fn the_programs_are_sorted_and_each_is_there_once() {
        // `word` finds a program by binary search.
        assert!(PROGRAMS.windows(2).all(|w| w[0] < w[1]));
        assert!(
            PROGRAMS
                .iter()
                .all(|p| p.len() == 16 && p.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
        );
        // The resolve is the one the hit distance is taken at.
        assert_eq!(PROGRAMS[1], crate::rr::hit::RESOLVE);
        assert_eq!(NAMES.len(), PROGRAMS.len());
    }

    #[test]
    fn only_the_three_programs_are_given_a_word() {
        let user_data = with_the_rules();
        for p in PROGRAMS {
            assert!(word(p, &user_data).is_some(), "{p}");
        }
        // The glass and water reflections' resolve, a hash between two of the list's, one before and one after
        // them all.
        for other in ["34992f2b65a789a5", "63381c3250b287fb", "0000000000000000", "ffffffffffffffff", ""] {
            assert_eq!(word(other, &user_data), None, "{other}");
        }
    }

    #[test]
    fn the_word_is_always_given_and_is_0_while_ray_reconstruction_is_not_watched_for() {
        // No test asks for Ray Reconstruction (`super::super::prepared` is not called): the programs find 0 and
        // compute what they did before, whatever the last dispatch was.
        assert!(!crate::rr::watching());
        let user_data = with_the_rules();
        for takes in [false, true] {
            upscaled(takes);
            for p in PROGRAMS {
                assert_eq!(word(p, &user_data), Some(0), "{p}");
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
        // It reads no dword 6, so nothing is written there for it (the title's root constants are as they
        // were), and with Ray Reconstruction watched for the log says so.
        let mut user_data = with_the_rules();
        user_data.retain(|u| u.index != DWORD);
        assert!(!reads(&user_data));
        assert!(reads(&with_the_rules()));
        for p in PROGRAMS {
            assert_eq!(word(p, &user_data), None, "{p}");
        }
        assert_eq!(word(PROGRAMS[0], &[]), None);
    }

    #[test]
    fn the_rules_read_the_dword_the_word_is_written_at() {
        // `s_mov_b32 s97, s<n>` is 0xBEE1_03<n>, and `s<n>` is user-data dword n as a program is entered:
        // each program's rules take the word from the dword it is written at, once.
        let rules = include_str!("../../../larp-shader/src/emit/by_hash/code.rs");
        let read = format!("0xBEE1_03{DWORD:02X}, //");
        assert_eq!(rules.matches(&read).count(), PROGRAMS.len());
        assert_eq!(rules.matches("0xBEE1_03").count(), PROGRAMS.len());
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
        // keeps the title's blend: given ON there, puddles shimmered in 2x2-pixel blocks as the view moved (a run
        // of December 15). Where each pixel's reflection is its own, it runs raw with the filters.
        for (program, hash) in PROGRAMS.iter().enumerate() {
            let resolve = *hash == crate::rr::hit::RESOLVE;
            assert!(runs_raw(program, true), "{hash}");
            assert_eq!(runs_raw(program, false), !resolve, "{hash}");
            for per_pixel in [false, true] {
                for (watching, takes) in [(false, false), (false, true), (true, false), (true, true)] {
                    let want = if resolve && !per_pixel { 0 } else { value(watching, takes) };
                    assert_eq!(given(program, watching, takes, per_pixel), want, "{hash} {watching} {takes} {per_pixel}");
                }
            }
        }
        // While Ray Reconstruction takes the frames: the filters ON, the resolve ON only per pixel.
        let at = |p: &str| PROGRAMS.binary_search(&p).unwrap();
        assert_eq!(PROGRAMS.map(|p| given(at(p), true, true, false)), [ON, 0, ON]);
        assert_eq!(PROGRAMS.map(|p| given(at(p), true, true, true)), [ON, ON, ON]);
        // Without Ray Reconstruction taking the frames nothing changes, per pixel or not.
        for per_pixel in [false, true] {
            for (watching, takes) in [(false, false), (false, true), (true, false)] {
                assert_eq!(PROGRAMS.map(|p| given(at(p), watching, takes, per_pixel)), [0, 0, 0]);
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
        assert_eq!([0, 1, 2].map(|program| word_at(program, true, true, true, false)), [Some(ON), Some(0), Some(ON)]);
        assert_eq!([0, 1, 2].map(|program| word_at(program, true, true, true, true)), [Some(ON), Some(ON), Some(ON)]);
    }

    #[test]
    fn the_resolves_weight_is_the_titles_unless_each_pixel_has_a_reflection_of_its_own() {
        // Its rule shifts its weight `w` (0.25 to 0.98, a float) right by the word, and it stores
        // `current + (history - current) * w`. Where a texel stands for a block of pixels `w` is unchanged
        // whoever takes the frames; per pixel it is 0.0 while Ray Reconstruction takes them (this frame's ray
        // alone), and unchanged otherwise.
        let resolve = PROGRAMS.binary_search(&crate::rr::hit::RESOLVE).unwrap();
        for per_pixel in [false, true] {
            for (watching, takes) in [(false, false), (false, true), (true, false), (true, true)] {
                let word = given(resolve, watching, takes, per_pixel);
                let raw = per_pixel && watching && takes;
                for weight in [0.25f32, 0.5, 0.75, 0.9375, 0.98] {
                    let want = if raw { 0.0 } else { weight };
                    assert_eq!(
                        f32::from_bits(weight.to_bits() >> (word & 31)),
                        want,
                        "{watching} {takes} {per_pixel}"
                    );
                }
            }
        }
        // And the filters' sample count is emptied while Ray Reconstruction takes the frames, either way.
        for filter in [0, 2] {
            for per_pixel in [false, true] {
                assert_eq!(16u32 >> (given(filter, true, true, per_pixel) & 31), 0);
                assert_eq!(16u32 >> (given(filter, true, false, per_pixel) & 31), 16);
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
