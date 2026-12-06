//! Dynamic live-switching button prompts (Xbox, PlayStation 5, and Key Caps).
//!
//! Combines three icon variants into one Scaleform `input_icons.gfx` movie:
//! - Variant 0 (`Xbox`): stock Xbox shapes & placements
//! - Variant 1 (`PlayStation`): exact shapes & placements from the user's
//!   `data/dualsense-icons/platform_ps5.input_icons.gfx` (falling back to
//!   procedural PlayStation symbols if not configured)
//! - Variant 2 (`Keys`): vector key caps driven by `bindings.ini` (with
//!   keyboard-layout-aware printed letters)
//!
//! When [`hook::live_installed`] is true, `mx.core:SpriteAsset` switches which
//! child sprite is visible on every frame via `Extensions.getEdgeAAMode(null)`,
//! allowing instant mid-HUD switching between KBM, Xbox, and PlayStation (while
//! keeping controller icons during simultaneous joystick + mouse play).
//!
//! Base key-cap generator ported from Darner (GPL-3.0-or-later).

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{PoisonError, RwLock};

use larp_formats::gfx::{
    self, Change, Contour, Depth, Edge, Movie, Placement, Point, ShapeBody, Sprite, VariantSource,
};
use larp_game::hooks::PromptMovies;

use self::pad::{
    PadControl, VK_BACK, VK_DOWN, VK_ESCAPE, VK_LEFT, VK_RETURN, VK_RIGHT, VK_TAB, VK_UP,
    fallback_key,
};
use crate::modules::gameinput::arbiter::{self, InputKind};
use crate::modules::ps5_icons;

mod font;
mod hook;
pub(crate) mod pad;
mod playstation;

/// The F10 / `LARP_PROMPTS` policy: automatic live arbitration or fixed style.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    Auto,
    Xbox,
    PlayStation,
    Keys,
}

impl Choice {
    fn as_u8(self) -> u8 {
        match self {
            Self::Auto => 0,
            Self::Xbox => 1,
            Self::PlayStation => 2,
            Self::Keys => 3,
        }
    }

    fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Xbox,
            2 => Self::PlayStation,
            3 => Self::Keys,
            _ => Self::Auto,
        }
    }

    pub fn text(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Xbox => "xbox",
            Self::PlayStation => "playstation",
            Self::Keys => "keys",
        }
    }
}

static CHOICE: AtomicU8 = AtomicU8::new(0);

pub fn set_choice(choice: Choice) {
    CHOICE.store(choice.as_u8(), Ordering::Relaxed);
}

pub fn choice() -> Choice {
    Choice::from_u8(CHOICE.load(Ordering::Relaxed))
}

/// Active button-prompt icon style.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IconStyle {
    Xbox,
    PlayStation,
    KeyCaps,
}

impl IconStyle {
    fn label(self) -> &'static str {
        match self {
            Self::Xbox => "Xbox",
            Self::PlayStation => "PlayStation",
            Self::KeyCaps => "Keyboard/Mouse",
        }
    }
}

/// Resolves the active icon style from `LARP_PROMPTS` / F10 choice,
/// `LARP_DUALSENSE_ICONS` override, and the live [`arbiter`].
pub fn resolved_style() -> IconStyle {
    let ps_env = ps5_icons::env_mode();
    match choice() {
        Choice::Xbox => IconStyle::Xbox,
        Choice::Keys => IconStyle::KeyCaps,
        Choice::PlayStation => IconStyle::PlayStation,
        Choice::Auto => {
            if ps_env == ps5_icons::Mode::On {
                return IconStyle::PlayStation;
            }
            let style = match arbiter::active() {
                InputKind::Xbox => IconStyle::Xbox,
                InputKind::PlayStation => IconStyle::PlayStation,
                InputKind::Keyboard => IconStyle::KeyCaps,
            };
            if style == IconStyle::PlayStation && ps_env == ps5_icons::Mode::Off {
                IconStyle::Xbox
            } else {
                style
            }
        }
    }
}

/// Variant child index read by `Extensions::getEdgeAAMode(null)` on every frame:
/// `0 = Xbox`, `1 = PlayStation`, `2 = Key Caps`.
pub fn active_style_index() -> u32 {
    match resolved_style() {
        IconStyle::Xbox => 0,
        IconStyle::PlayStation => 1,
        IconStyle::KeyCaps => 2,
    }
}

/// Whether `platform.ttpf` (the controller diagram in the game's settings menu)
/// should be redirected to the DualSense asset.
pub(crate) fn should_use_ps5_ttpf() -> bool {
    match ps5_icons::env_mode() {
        ps5_icons::Mode::Off => false,
        ps5_icons::Mode::On => true,
        ps5_icons::Mode::Auto => match choice() {
            Choice::PlayStation => true,
            Choice::Xbox | Choice::Keys => false,
            Choice::Auto => {
                larp_loader::sony_pad::connected_kind().is_some()
                    || larp_loader::sony_pad::read_state().is_some()
                    || arbiter::active() == InputKind::PlayStation
            }
        },
    }
}

/// Status line for the F10 Controls page.
pub fn status() -> String {
    let active = resolved_style().label();
    let mode = if hook::live_verified() {
        "live"
    } else if hook::live_installed() {
        "live armed"
    } else {
        "on reload"
    };
    let ps_source = if ps5_icons::custom_gfx().is_some() {
        "PS5 asset loaded"
    } else {
        "PS fallback vectors"
    };
    format!("Showing {active} ({mode}; {ps_source}).")
}

/// Installs the live Scaleform prompt hooks (`getEdgeAAMode` + `URLBuilder::BuildURL`).
///
/// # Safety
/// `base` is the mapped and bound title image of `image_size` bytes and no
/// title thread runs yet.
pub unsafe fn install_hooks(
    base: usize,
    image_size: usize,
    offsets: &PromptMovies,
) -> Result<(), String> {
    // SAFETY: forwarded from caller.
    unsafe { hook::install(base, image_size, offsets) }
}

/// Snapshot of the unmodified stock Xbox `input_icons.gfx` bytes.
static ORIGINAL: RwLock<Option<Box<[u8]>>> = RwLock::new(None);
static PROMPT_WARNED: AtomicBool = AtomicBool::new(false);

pub(crate) fn remember_original(movie: &[u8]) {
    if !ps5_icons::is_icon_movie(movie) {
        return;
    }
    let mut original = ORIGINAL.write().unwrap_or_else(PoisonError::into_inner);
    if original.is_none() {
        *original = Some(movie.to_vec().into_boxed_slice());
    }
}

pub(crate) fn original() -> Option<Box<[u8]>> {
    ORIGINAL
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

/// Called on every zlib inflate in `dstorage`:
/// - Captures the stock Xbox `input_icons.gfx` snapshot.
/// - When live Scaleform hooks are active, leaves the `dstorage` buffer
///   untouched so the 3-variant movie is served via `URLBuilder::BuildURL`
///   without hitting the 28 KB `dstorage` slot size limit.
/// - When live hooks are NOT active (unknown build fallback), falls back to
///   single-style in-place replacement (preserving `main`'s PS5 icon policy).
pub(crate) fn on_dstorage_inflate(out: &mut [u8], written: usize) -> usize {
    let check = written.min(out.len());
    if !ps5_icons::is_icon_movie(&out[..check]) {
        return written;
    }
    remember_original(&out[..check]);
    if hook::live_installed() {
        return written;
    }
    match resolved_style() {
        IconStyle::Xbox => written,
        IconStyle::PlayStation => {
            if let Some(gfx) = ps5_icons::custom_gfx() {
                ps5_icons::replace_gfx_slice(out, written, gfx)
            } else if let Some(drawn) = draw_single_style(&out[..check], IconStyle::PlayStation) {
                ps5_icons::replace_gfx_slice(out, written, &drawn)
            } else {
                written
            }
        }
        IconStyle::KeyCaps => {
            if let Some(drawn) = draw_single_style(&out[..check], IconStyle::KeyCaps) {
                ps5_icons::replace_gfx_slice(out, written, &drawn)
            } else {
                written
            }
        }
    }
}

pub(crate) fn draw_single_style(movie: &[u8], style: IconStyle) -> Option<Vec<u8>> {
    if style == IconStyle::KeyCaps {
        use_bound_keys(super::gameinput::bindings::prompt_keys());
        use_printed_letters(super::gameinput::bindings::printed_letters());
    }
    let fonts = font::Fonts::open();
    let res = match style {
        IconStyle::KeyCaps => key_caps(movie, &|c| fonts.glyph(c)),
        IconStyle::PlayStation => playstation::playstation(movie, &|c| fonts.glyph(c)),
        IconStyle::Xbox => return None,
    };
    match res {
        Ok(movie) => Some(movie),
        Err(e) => {
            if !PROMPT_WARNED.swap(true, Ordering::Relaxed) {
                tracing::warn!(?e, "prompts: icon movie could not be redrawn");
            }
            None
        }
    }
}

/// Builds a combined 3-variant live-switching `input_icons.gfx` from the stock
/// Xbox `original` bytes.
pub(crate) fn build_combined_movie(original: &[u8]) -> Option<Vec<u8>> {
    use_bound_keys(super::gameinput::bindings::prompt_keys());
    use_printed_letters(super::gameinput::bindings::printed_letters());

    let icons = match read_icons(original) {
        Ok(icons) => icons,
        Err(e) => {
            if !PROMPT_WARNED.swap(true, Ordering::Relaxed) {
                tracing::warn!(?e, "prompts: could not parse Xbox icon movie for 3-variant combine");
            }
            return None;
        }
    };

    let fonts = font::Fonts::open();
    let glyph = |ch: char| fonts.glyph(ch);

    let key_shapes = match key_caps_shapes(&icons, &glyph) {
        Ok(shapes) => shapes,
        Err(e) => {
            if !PROMPT_WARNED.swap(true, Ordering::Relaxed) {
                tracing::warn!(?e, "prompts: key-cap shapes could not be generated");
            }
            Vec::new()
        }
    };

    // Prefer the user's real PS5 `platform_ps5.input_icons.gfx` asset whenever
    // configured and valid; fall back to procedural PlayStation vectors only
    // when the custom PS5 file is absent.
    if let Some(ps_bytes) = ps5_icons::custom_gfx()
        && let Some(ps_movie) = Movie::parse(ps_bytes)
    {
        if let Some(combined) = icons
            .movie
            .combine_three_variants(VariantSource::Movie(&ps_movie), &key_shapes)
        {
            return Some(combined);
        }
        tracing::warn!("prompts: combining with custom PS5 movie failed; falling back to procedural PS");
    }

    let ps_shapes = playstation::playstation_shapes(&icons, &glyph).unwrap_or_default();
    let combined = icons
        .movie
        .combine_three_variants(VariantSource::Shapes(&ps_shapes), &key_shapes);
    if combined.is_none() && !PROMPT_WARNED.swap(true, Ordering::Relaxed) {
        tracing::warn!("prompts: 3-variant combine failed (DoABC2 patch or sprite layout mismatch)");
    }
    combined
}

const ICONS: &[(u32, &[PadControl])] = {
    use PadControl as C;
    const LEFT: &[PadControl] = &[
        C::LeftStickUp,
        C::LeftStickLeft,
        C::LeftStickDown,
        C::LeftStickRight,
    ];
    const RIGHT: &[PadControl] = &[
        C::RightStickUp,
        C::RightStickLeft,
        C::RightStickDown,
        C::RightStickRight,
    ];
    const PAD: &[PadControl] = &[C::Up, C::Down, C::Left, C::Right];
    &[
        (4, &[C::Up]),
        (5, &[C::Down]),
        (6, &[C::Left]),
        (7, &[C::Right]),
        (8, PAD),
        (9, PAD),
        (10, &[C::Up, C::Down]),
        (11, &[C::Left, C::Right]),
        (12, &[C::LeftStickUp]),
        (13, &[C::LeftStickDown]),
        (14, &[C::LeftStickLeft]),
        (15, &[C::LeftStickRight]),
        (16, &[C::LeftStick]),
        (17, LEFT),
        (18, &[C::LeftStickUp, C::LeftStickDown]),
        (19, &[C::LeftStickLeft, C::LeftStickRight]),
        (20, LEFT),
        (21, &[C::RightStickUp]),
        (22, &[C::RightStickDown]),
        (23, &[C::RightStickLeft]),
        (24, &[C::RightStickRight]),
        (25, &[C::RightStick]),
        (26, RIGHT),
        (27, &[C::RightStickUp, C::RightStickDown]),
        (28, &[C::RightStickLeft, C::RightStickRight]),
        (29, RIGHT),
        (30, &[C::A]),
        (31, &[C::B]),
        (32, &[C::X]),
        (33, &[C::Y]),
        (34, &[C::LeftShoulder]),
        (35, &[C::LeftTrigger]),
        (36, &[C::RightShoulder]),
        (37, &[C::RightTrigger]),
        (38, &[C::Menu]),
        (39, &[C::View]),
        (58, LEFT),
        (59, RIGHT),
    ]
};

const FEWEST_ICONS: usize = 20;
const FACE_BUTTONS: [PadControl; 4] = [PadControl::A, PadControl::B, PadControl::X, PadControl::Y];

const CELL_TWIPS: i32 = 1280;
const CAP_MARGIN_TWIPS: i32 = 50;
const CAP_RADIUS_TWIPS: i32 = 220;
const LABEL_MARGIN_TWIPS: i32 = 250;
const TALLEST_ROW_TWIPS: f64 = 640.0;
const ROW_EMS: f64 = 1.05;

const WHITE: [u8; 4] = [0xFF; 4];
const BLACK: [u8; 4] = [0, 0, 0, 0xFF];

pub(crate) type EmPoint = [f64; 2];

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Glyph {
    pub(crate) contours: Vec<Contour<EmPoint>>,
    pub(crate) advance_ems: f64,
}

fn key_label(virtual_key: u8) -> Option<&'static str> {
    const LETTERS: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZ";
    const DIGITS: &str = "0123456789";
    Some(match virtual_key {
        0x01 => "LMB",
        0x02 => "RMB",
        0x04 => "MMB",
        0x05 => "M4",
        0x06 => "M5",
        VK_BACK => "\u{232B}",
        VK_TAB => "Tab",
        VK_RETURN => "\u{21B5}",
        0x10 | 0xA0 | 0xA1 => "Shift",
        0x11 | 0xA2 | 0xA3 => "Ctrl",
        0x12 | 0xA4 | 0xA5 => "Alt",
        VK_ESCAPE => "Esc",
        0x20 => "Space",
        VK_LEFT => "\u{2190}",
        VK_UP => "\u{2191}",
        VK_RIGHT => "\u{2192}",
        VK_DOWN => "\u{2193}",
        b'0'..=b'9' => {
            let at = usize::from(virtual_key - b'0');
            DIGITS.get(at..=at)?
        }
        b'A'..=b'Z' => {
            let letter = PRINTED
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .map_or(virtual_key, |p| p[usize::from(virtual_key - b'A')]);
            let at = usize::from(letter.wrapping_sub(b'A'));
            LETTERS.get(at..=at)?
        }
        _ => return None,
    })
}

static PRINTED: RwLock<Option<[u8; 26]>> = RwLock::new(None);

pub fn use_printed_letters(printed: [u8; 26]) {
    *PRINTED.write().unwrap_or_else(PoisonError::into_inner) = Some(printed);
}

static BOUND_KEYS: RwLock<Option<Vec<(PadControl, Vec<u8>)>>> = RwLock::new(None);

pub fn use_bound_keys(keys: Vec<(PadControl, Vec<u8>)>) {
    *BOUND_KEYS.write().unwrap_or_else(PoisonError::into_inner) = Some(keys);
}

fn input_labels(controls: &[PadControl]) -> Option<Vec<&'static str>> {
    let bound = BOUND_KEYS.read().unwrap_or_else(PoisonError::into_inner);
    labels_for(bound.as_deref(), controls)
}

fn labels_for(
    bound: Option<&[(PadControl, Vec<u8>)]>,
    controls: &[PadControl],
) -> Option<Vec<&'static str>> {
    controls
        .iter()
        .map(|&control| match bound {
            Some(bound) => bound
                .iter()
                .filter(|(bound_to, _)| *bound_to == control)
                .flat_map(|(_, keys)| keys)
                .find_map(|&key| key_label(key)),
            None => key_label(fallback_key(control)),
        })
        .collect()
}

fn cap() -> Contour {
    let (low, high) = (CAP_MARGIN_TWIPS, CELL_TWIPS - CAP_MARGIN_TWIPS);
    let (near, far) = (low + CAP_RADIUS_TWIPS, high - CAP_RADIUS_TWIPS);
    let point = |x, y| Point { x, y };
    let corner = |cx, cy, x, y| Edge::Curve {
        control: point(cx, cy),
        to: point(x, y),
    };
    Contour {
        start: point(near, low),
        edges: vec![
            Edge::Line(point(far, low)),
            corner(high, low, high, near),
            Edge::Line(point(high, far)),
            corner(high, high, far, high),
            Edge::Line(point(near, high)),
            corner(low, high, low, far),
            Edge::Line(point(low, near)),
            corner(low, low, near, low),
        ],
    }
}

fn label(keys: &[&str], glyphs: &HashMap<char, Glyph>) -> Option<Vec<Contour>> {
    let rows: Vec<String> = if keys.len() == 4 {
        keys.chunks(2).map(<[&str]>::concat).collect()
    } else {
        vec![keys.concat()]
    };
    let mut placed: Vec<Vec<Contour<EmPoint>>> = Vec::new();
    let mut down = 0.0;
    for row in rows {
        let mut contours = Vec::new();
        let mut pen = 0.0;
        for character in row.chars() {
            let glyph = glyphs.get(&character)?;
            let place = |[x, y]: EmPoint| [x + pen, down - y];
            contours.extend(glyph.contours.iter().map(|contour| contour.map(place)));
            pen += glyph.advance_ems;
        }
        placed.push(contours);
        down += ROW_EMS;
    }
    let extent = |contours: &[Contour<EmPoint>], axis: usize| {
        contours
            .iter()
            .flat_map(Contour::points)
            .fold((f64::MAX, f64::MIN), |(low, high), point| {
                (low.min(point[axis]), high.max(point[axis]))
            })
    };
    let widths: Vec<(f64, f64)> = placed.iter().map(|row| extent(row, 0)).collect();
    let heights: Vec<(f64, f64)> = placed.iter().map(|row| extent(row, 1)).collect();
    let widest = widths
        .iter()
        .map(|(low, high)| high - low)
        .fold(0.0, f64::max);
    let tallest_row = heights
        .iter()
        .map(|(low, high)| high - low)
        .fold(0.0, f64::max);
    let (top, bottom) = heights
        .iter()
        .fold((f64::MAX, f64::MIN), |(low, high), &(a, b)| {
            (low.min(a), high.max(b))
        });
    if !(widest > 0.0 && tallest_row > 0.0) {
        return None;
    }
    let room = f64::from(CELL_TWIPS - 2 * LABEL_MARGIN_TWIPS);
    let scale = (room / widest)
        .min(room / (bottom - top))
        .min(TALLEST_ROW_TWIPS / tallest_row);
    let middle = f64::from(CELL_TWIPS) / 2.0;
    let mut contours = Vec::new();
    for (row, (low, high)) in placed.iter().zip(&widths) {
        #[expect(
            clippy::cast_possible_truncation,
            reason = "a position inside one icon cell"
        )]
        let twips = |[x, y]: EmPoint| Point {
            x: (middle + (x - (low + high) / 2.0) * scale).round() as i32,
            y: (middle + (y - (top + bottom) / 2.0) * scale).round() as i32,
        };
        contours.extend(row.iter().map(|contour| contour.map(twips)));
    }
    Some(contours)
}

fn icon_number(name: &[u8]) -> Option<u32> {
    let digits = name.get(name.iter().rposition(|&byte| byte == b'_')? + 1..)?;
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(digits).ok()?.parse().ok()
}

fn still_shapes(sprite: &Sprite) -> Option<Vec<u16>> {
    let mut placed: Vec<(Depth, u16)> = sprite
        .placements
        .iter()
        .map(|placement| match placement.change {
            Change::Place(character) if placement.frame == 0 => Some((placement.depth, character)),
            Change::Place(_)
            | Change::Mask(_)
            | Change::Replace(_)
            | Change::Modify
            | Change::Remove
            | Change::Unread => None,
        })
        .collect::<Option<_>>()?;
    placed.sort_unstable();
    if placed.windows(2).any(|pair| pair[0].0 == pair[1].0) {
        return None;
    }
    Some(placed.into_iter().map(|(_, shape)| shape).collect())
}

fn controls(number: u32) -> Option<&'static [PadControl]> {
    ICONS
        .iter()
        .find(|(known, _)| *known == number)
        .map(|(_, controls)| *controls)
}

fn uses(sprites: &[Sprite], timeline: &[Placement]) -> Option<HashMap<u16, u32>> {
    let mut uses = HashMap::new();
    let placements = sprites
        .iter()
        .flat_map(|sprite| &sprite.placements)
        .chain(timeline);
    for placement in placements {
        match placement.change {
            Change::Place(character) | Change::Mask(character) | Change::Replace(character) => {
                *uses.entry(character).or_insert(0) += 1;
            }
            Change::Modify | Change::Remove => {}
            Change::Unread => return None,
        }
    }
    Some(uses)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refusal {
    NotIconMovie,
    Unreadable,
    NothingDrawn,
}

pub(crate) struct Icons<'a> {
    pub(crate) movie: Movie<'a>,
    pub(crate) icons: Vec<(u32, Vec<u16>)>,
}

fn read_icons(movie: &[u8]) -> Result<Icons<'_>, Refusal> {
    let movie = Movie::parse(movie).ok_or(Refusal::NotIconMovie)?;
    let mut numbers = HashSet::new();
    let mut wanted: HashMap<u16, u32> = HashMap::new();
    for (sprite, name) in movie.classes().ok_or(Refusal::NotIconMovie)? {
        let Some(number) = icon_number(name).filter(|&n| controls(n).is_some()) else {
            continue;
        };
        if numbers.insert(number) {
            wanted.entry(sprite).or_insert(number);
        }
    }
    let has_icon = |button: PadControl| {
        ICONS
            .iter()
            .any(|&(number, controls)| controls == [button] && numbers.contains(&number))
    };
    if numbers.len() < FEWEST_ICONS || !FACE_BUTTONS.into_iter().all(has_icon) {
        return Err(Refusal::NotIconMovie);
    }
    if movie.defines_buttons() {
        return Err(Refusal::Unreadable);
    }
    let sprites = movie.sprites().ok_or(Refusal::Unreadable)?;
    let timeline = movie.timeline().ok_or(Refusal::Unreadable)?;
    let uses = uses(&sprites, &timeline).ok_or(Refusal::Unreadable)?;
    let mut icons: Vec<(u32, Vec<u16>)> = sprites
        .iter()
        .filter_map(|sprite| Some((wanted.remove(&sprite.id)?, still_shapes(sprite)?)))
        .collect();
    if icons.iter().filter(|(_, shapes)| shapes.len() >= 2).count() < FEWEST_ICONS {
        return Err(Refusal::NotIconMovie);
    }
    let definitions = movie.shape_counts();
    icons.retain(|(_, shapes)| {
        shapes
            .iter()
            .all(|shape| uses.get(shape) == Some(&1) && definitions.get(shape) == Some(&1))
    });
    Ok(Icons { movie, icons })
}

fn key_caps_shapes(
    icons: &Icons<'_>,
    glyph: &dyn Fn(char) -> Option<Glyph>,
) -> Result<Vec<ShapeBody>, Refusal> {
    let mut asked = HashSet::new();
    let mut glyphs: HashMap<char, Glyph> = HashMap::new();
    for character in icons
        .icons
        .iter()
        .filter_map(|&(number, _)| input_labels(controls(number)?))
        .flatten()
        .flat_map(str::chars)
    {
        if asked.insert(character)
            && let Some(found) = glyph(character)
        {
            glyphs.insert(character, found);
        }
    }
    let mut bodies: Vec<ShapeBody> = Vec::new();
    for (number, shapes) in &icons.icons {
        let [back, front, rest @ ..] = shapes.as_slice() else {
            continue;
        };
        let Some(keys) = controls(*number).and_then(input_labels) else {
            continue;
        };
        let Some(label) = label(&keys, &glyphs).and_then(|label| gfx::shape(*front, BLACK, &label))
        else {
            continue;
        };
        bodies.push(gfx::shape(*back, WHITE, &[cap()]).ok_or(Refusal::Unreadable)?);
        bodies.push(label);
        for &shape in rest {
            bodies.push(gfx::shape(shape, BLACK, &[]).ok_or(Refusal::Unreadable)?);
        }
    }
    if bodies.is_empty() {
        return Err(Refusal::NothingDrawn);
    }
    Ok(bodies)
}

pub(crate) fn key_caps(
    movie: &[u8],
    glyph: &dyn Fn(char) -> Option<Glyph>,
) -> Result<Vec<u8>, Refusal> {
    let icons = read_icons(movie)?;
    let bodies = key_caps_shapes(&icons, glyph)?;
    icons
        .movie
        .replace_shapes(&bodies)
        .ok_or(Refusal::Unreadable)
}
