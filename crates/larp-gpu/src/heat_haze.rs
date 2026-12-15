//! Live heat shimmer mode shared by the mask predicate and diffusion composites.

use std::sync::atomic::{AtomicU32, Ordering};

pub const ON: u32 = 0;
pub const OFF: u32 = 1;
pub const ENHANCED: u32 = 2;

// 0x10a is USER_SCENE_HDR and 0x10b is the translator's USER_WAVE_PART.
pub(crate) const USER_HEAT_HAZE: u32 = 0x10c;

static MODE: AtomicU32 = AtomicU32::new(ON);

pub fn ask(mode: u32) {
    let mode = if mode <= ENHANCED { mode } else { ON };
    if MODE.swap(mode, Ordering::Relaxed) != mode {
        tracing::info!(mode, "heat haze changed");
    }
}

pub fn mode() -> u32 {
    MODE.load(Ordering::Relaxed)
}

pub fn disabled() -> bool {
    mode() == OFF
}

pub fn status() -> String {
    match mode() {
        OFF => "Heat shimmer disabled.",
        ENHANCED => "Depth-aware shimmer with subtle colour dispersion (requires compute replacements).",
        _ => "The title's heat shimmer.",
    }
    .to_owned()
}

pub(crate) fn user_word(word: u32) -> u32 {
    if word == 0 { mode() } else { 0 }
}
