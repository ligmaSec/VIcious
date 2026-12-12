//! The title's vignettes, removed in the final composite's replacement
//! (`shaders/replace/7c649c422f6208e4.pixel.hlsl`). That program applies two:
//!
//! - the scene vignette: an elliptical mask from constant rows 0x250, 0x270
//!   and 0x280 with an exponential falloff, scaled by row 0x260 .w; it tints
//!   the edges by row 0x260 .xyz in the scene's linear light, and widens the
//!   blend toward the picture at table B +0x480 (row 0x50 .y);
//! - the final vignette: an elliptical mask from rows 0x210, 0x230 and 0x240
//!   through the 1-D curve at table B +0xa0, which fades the graded picture
//!   toward the colour in row 0x220 .xyz by row 0x220 .w.
//!
//! Which of the two the title widens with speed is not established here:
//! both take their rows from the title each frame.
//!
//! Setting `vignette` (`LARP_VIGNETTE`, the layer's settings file and menu):
//! `on` (default: the title's), `off`, `scene off`, `final off`. The mask
//! reaches the program in bits 1 and 2 of its host word 0
//! (`crate::hdr::scene_word`), read at every draw, so a change shows at the
//! next frame. Other variants of the final composite, which have no
//! replacement, keep both.

use std::sync::atomic::{AtomicU32, Ordering};

/// Removes the scene vignette.
pub const SCENE: u32 = 1;
/// Removes the final vignette.
pub const FINAL: u32 = 2;

static OFF: AtomicU32 = AtomicU32::new(0);

/// Asks for the vignettes in `off` (a mask of [`SCENE`] and [`FINAL`]) to
/// be removed; 0 keeps both.
pub fn ask(off: u32) {
    let off = off & (SCENE | FINAL);
    if OFF.swap(off, Ordering::Relaxed) != off {
        tracing::info!(scene_off = off & SCENE != 0, final_off = off & FINAL != 0, "vignette: changed");
    }
}

/// The vignettes removed, a mask of [`SCENE`] and [`FINAL`].
pub fn off() -> u32 {
    OFF.load(Ordering::Relaxed)
}

/// A line for the menu.
pub fn status() -> String {
    match off() {
        0 => "The title's vignettes.".to_owned(),
        SCENE => "Scene vignette removed; the final one kept.".to_owned(),
        FINAL => "Final vignette removed; the scene one kept.".to_owned(),
        _ => "Both vignettes removed (in the final composite's replacement).".to_owned(),
    }
}
