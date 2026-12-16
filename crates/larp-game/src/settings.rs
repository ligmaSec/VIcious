//! The title's graphics settings the layer offers the player (the
//! settings file and the menu over the game, `larp_hle::settings`):
//! where each lies in the title's settings block, its type, the values
//! offered, and when a change reaches the picture.
//!
//! The block (0x6F8 bytes) is the one `frame_settings_mgr_apply` takes
//! and makes current: a profile part at +0x10 and the system part at
//! +0x450, whose graphics part is at +0x460, its advanced graphics part
//! at +0x4E0 and its video part at +0x628. Offsets here are of the
//! block, as read in the title's code.

/// The size of a settings block.
pub const BLOCK_SIZE: usize = 0x6F8;
/// Start of `rage__fwSystemSettingsCollection` inside a settings block.
pub const SYSTEM_PART_OFFSET: usize = 0x450;
/// Length of `rage__fwSystemSettingsCollection` inside a settings block.
pub const SYSTEM_PART_SIZE: usize = BLOCK_SIZE - SYSTEM_PART_OFFSET;

/// Block offsets of reset-callback-only system fields that the title's own
/// `frame_settings_needs_restart_cmp` omits. Our detour compares these fields
/// inside `cur_sys` / `new_sys` (`block + SYSTEM_PART_OFFSET`) so live F10
/// edits trigger the frame reset that consumes them.
pub const EXTRA_RESET_FIELDS: &[(usize, Kind)] = &[
    (0x4F8, Kind::I32),  // bvh_quality
    (0x51C, Kind::I32),  // hair_gpu_memory_budget
    (0x568, Kind::I32),  // lens_flares_screen_res_div_exponent
    (0x588, Kind::I32),  // rt_directional_shadows
    (0x58C, Kind::I32),  // rt_local_shadows
    (0x590, Kind::Bool), // rt_lod_light_shadows
    (0x591, Kind::Bool), // rt_dynamic_shadows
    (0x59C, Kind::I32),  // shadow_alpha_shadow_quality
    (0x5F0, Kind::I32),  // water_reflection_res_x
    (0x5F4, Kind::I32),  // water_reflection_res_y
    (0x608, Kind::I32),  // water_surface_wave_sim_quality
    (0x60C, Kind::I32),  // water_tessellation_quality
];

/// Whether live changes to `target` depend on our `compare_restart` detour to
/// trigger a frame reset.
pub fn needs_compare_restart_hook(target: Target) -> bool {
    matches!(target, Target::Field { at, kind } if EXTRA_RESET_FIELDS.contains(&(at, kind)))
}

/// Returns `true` if any [`EXTRA_RESET_FIELDS`] entry differs between two
/// `rage__fwSystemSettingsCollection` byte slices (`block + 0x450`, length
/// `>= SYSTEM_PART_SIZE`).
pub fn extra_reset_sys_bytes_differ(cur_sys: &[u8], new_sys: &[u8]) -> bool {
    if cur_sys.len() < SYSTEM_PART_SIZE || new_sys.len() < SYSTEM_PART_SIZE {
        return false;
    }
    // SAFETY: both slices have length >= `SYSTEM_PART_SIZE`, covering every
    // verified field in `EXTRA_RESET_FIELDS`.
    unsafe { extra_reset_fields_differ(cur_sys.as_ptr(), new_sys.as_ptr()) }
}

/// Compares only the twelve verified [`EXTRA_RESET_FIELDS`] members inside
/// two foreign `rage__fwSystemSettingsCollection` pointers (`block + 0x450`),
/// reading each field directly via raw pointer arithmetic without forming a
/// slice over unverified or padding bytes.
///
/// # Safety
/// Both `cur_sys` and `new_sys` must point to allocations whose twelve
/// `EXTRA_RESET_FIELDS` members (`block_off - SYSTEM_PART_OFFSET`, 1 byte for
/// `Kind::Bool` and 4 bytes for 32-bit fields) are valid and initialized for
/// reads.
pub unsafe fn extra_reset_fields_differ(cur_sys: *const u8, new_sys: *const u8) -> bool {
    for &(block_off, kind) in EXTRA_RESET_FIELDS {
        let sys_off = block_off - SYSTEM_PART_OFFSET;
        // SAFETY: caller guarantees each verified field offset is readable and
        // initialized; 32-bit reads use `read_unaligned` to avoid alignment UB.
        let differs = unsafe {
            match kind {
                Kind::Bool => (cur_sys.add(sys_off).read() != 0) != (new_sys.add(sys_off).read() != 0),
                Kind::U32 | Kind::I32 | Kind::F32 => {
                    cur_sys.add(sys_off).cast::<u32>().read_unaligned()
                        != new_sys.add(sys_off).cast::<u32>().read_unaligned()
                }
            }
        };
        if differs {
            return true;
        }
    }
    false
}

/// How a field is stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// One byte, 0 or 1.
    Bool,
    U32,
    I32,
    F32,
}

/// What an option sets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    /// A field of the title's settings block, at this offset.
    Field { at: usize, kind: Kind },
    /// The render size while an upscaler of ours answers the title's, as
    /// a part of the output size (`apps/larp` `fsr_render_size`).
    UpscalerScale,
    /// The driver's low latency mode (`larp_gpu::reflex`): 0 off, 1 on,
    /// 2 on with boost. NVIDIA cards only ([`Target::only`]).
    Reflex,
    /// What answers the title's upscaler (`larp_gpu::dlss`): 0 the
    /// title's own, 1 DLSS, 2 FSR, 3 XeSS.
    Upscaler,
    /// The upscaled picture's sharpening (`larp_gpu::sharpen`): 0 off
    /// to 1.
    Sharpening,
    /// FSR 3.1's tuning (`larp_gpu::fsr` `ask_tuning`): 0 off, 1
    /// stability, 2 motion.
    Fsr3Tuning,
    /// DLSS Ray Reconstruction (`larp_gpu::rr`): 0 off, 1 on.
    RayReconstruction,
    /// Bypass redundant console reflection/shadow denoisers while DLSS Ray
    /// Reconstruction is actively denoising (`larp_gpu::rr`): 0 off, 1 on.
    RrDenoiserBypass,
    /// The pictures frame generation makes to each of the title's frames
    /// (`larp_gpu::dlssfg`): 0 none, 1 to 3.
    FrameGeneration,
    /// What generates them (`larp_gpu::dlssfg`): 1 DLSS, 2 FSR.
    FrameGenerator,
    /// The levels below the title's choice every streamed texture is asked
    /// for (`larp_gpu::cardmem` `ask_texture_drop`): 0 to 2.
    TextureDetail,
    /// Use a wider neighbourhood weighting for opaque reflection statistics.
    ReflectionStability,
    /// Override stochastic RT reflection resolution shift (opaque, alpha, water)
    /// independently of `global_illumination_quality`: 0 title, 1 full (1x), 2 half (1/2x).
    RtReflectionResolution,
    /// The gain of the controller-speaker sounds on a DualSense's speaker,
    /// in dB on top of the title's mix (`larp_loader::haptics`
    /// `ask_speaker_gain`).
    SpeakerGain,
    /// HDR output (`larp_gpu::hdr`): 0 off, 1 on, 2 where the host's
    /// display is in HDR mode. The title asks once, at its start.
    HdrMode,
    /// What tonemaps the HDR picture (`larp_gpu::hdr`): 0 the title's own,
    /// 1 RenoDX's PsychoV in the scene composite (experimental).
    HdrTonemapper,
    /// The display's peak brightness under HDR output, in nits.
    HdrPeak,
    /// The brightness of SDR white (paper white) under HDR output, in nits.
    HdrPaperWhite,
    /// What the title takes input from (`larp_hle`
    /// `gameinput::set_input_method`): 0 auto, 1 controller, 2 mouse and
    /// keyboard.
    InputMethod,
    /// Native mouse camera look, radians per mouse count.
    MouseSensitivity,
    /// Native mouse camera look, vertical axis inverted.
    MouseInvertY,
    /// The title's controller aim assist while the mouse aims: 0 off (the
    /// title's targeting is Free Aim while the mouse aims,
    /// `larp_hle` `gameinput::aim`), 1 on (the player's own targeting).
    MouseAimAssist,
    /// The quick-select wheel's mouse cursor sensitivity.
    WheelSensitivity,
    /// Vehicle camera auto-centre: auto (off while using mouse), off, or on.
    VehicleAutoCentre,
    /// In-game button prompt style: auto (live per active input), xbox, playstation, or keys.
    Prompts,
    /// The Ultimate Edition Upgrade in the offline Xbox Store allowlist.
    DlcUltimateEdition,
    /// The Vintage Vice City Pack in the offline Xbox Store allowlist.
    DlcViceCityPack,
    /// Camera field-of-view multiplier (0.5 to 2.0, applied on top of the
    /// title's calculated vertical FOV, clamped to the title's 1..130 deg).
    FovScale,
    /// Add the native first-person camera to the view cycle.
    FirstPerson,
    /// Multiplier for the exterior pause map's zoom-out range.
    MapUnzoom,
    /// Presentation-only HUD preferences. No title fields or device reset.
    HudMode,
    HudLayout,
    HudScale,
    HudTransparency,
    HudCycleCount,
    /// Zero-based index of a visible F9 stop. Off is always available.
    HudSlot(u8),
    /// A size, two u32 fields of the title's settings block: the width at
    /// `width_at`, the height at `height_at`. Its choices' values are
    /// [`size`]'s (`size(0, 0)` stands for `auto`, resolved at startup).
    OutputSize { width_at: usize, height_at: usize },
    /// The title's vignettes, removed in the final composite replacement
    /// (`larp_gpu::vignette`): a mask of those removed, 0 none, 1 the scene
    /// vignette, 2 the final one, 3 both.
    Vignette,
    /// The heat-haze predicate and the diffusion composite's distortion mode.
    HeatHaze,
}

impl Target {
    /// The text of what the layer does with one of its own options left
    /// at default; `None` for a field of the title's, whose default is the
    /// title's value.
    pub const fn layer_default(self) -> Option<&'static str> {
        match self {
            Target::Field { .. } | Target::OutputSize { .. } => None,
            Target::Upscaler => Some("DLSS where the card has it, else FSR"),
            Target::UpscalerScale => Some("quality below 4K, performance at 4K"),
            Target::Sharpening => Some("off"),
            Target::Fsr3Tuning => Some("off"),
            Target::RayReconstruction => Some("off"),
            Target::RrDenoiserBypass => Some("on"),
            Target::Reflex => Some("on"),
            Target::FrameGeneration => Some("off"),
            Target::FrameGenerator => Some("DLSS where the card has it, else FSR"),
            Target::TextureDetail => Some("full"),
            Target::ReflectionStability => Some("on"),
            Target::RtReflectionResolution => Some("title"),
            Target::SpeakerGain => Some("10 dB"),
            Target::HdrMode => Some("auto"),
            Target::HdrTonemapper => Some("title"),
            Target::HdrPeak => Some("1000"),
            Target::HdrPaperWhite => Some("203"),
            Target::InputMethod => Some("auto"),
            Target::MouseSensitivity => Some("0.0015"),
            Target::MouseInvertY => Some("off"),
            Target::MouseAimAssist => Some("off"),
            Target::WheelSensitivity => Some("0.008"),
            Target::VehicleAutoCentre => Some("auto"),
            Target::Prompts => Some("auto"),
            // `default` follows the launcher's `licenses`/`owned_durables`.
            Target::DlcUltimateEdition | Target::DlcViceCityPack => Some("launcher"),
            Target::HudMode => Some("off"),
            Target::HudLayout => Some("split"),
            Target::HudScale => Some("100%"),
            Target::HudTransparency => Some("10%"),
            Target::HudCycleCount => Some("8"),
            Target::HudSlot(i) => Some(HUD_VIEWS[i as usize].text),
            Target::FovScale => Some("1"),
            Target::FirstPerson => Some("off"),
            Target::MapUnzoom => Some("2x"),
            Target::Vignette | Target::HeatHaze => Some("on"),
        }
    }

    /// The one maker whose cards have the whole option, if one alone does:
    /// on another's it is not in the menu ([`offered_on`]). A choice of an
    /// option can be one maker's too ([`Choice::only`]).
    pub const fn only(self) -> Option<Vendor> {
        match self {
            // NVAPI low latency and NGX Ray Reconstruction both require NVIDIA's driver.
            Target::Reflex | Target::RayReconstruction | Target::RrDenoiserBypass => Some(Vendor::Nvidia),
            _ => None,
        }
    }

    /// [`layer_default`](Self::layer_default) on a card that is not
    /// offered every choice (`every_choice_offered` false; DLSS, the one
    /// maker's choice there is, is not in the menu): the default then names
    /// what it falls to.
    pub const fn layer_default_on(self, every_choice_offered: bool) -> Option<&'static str> {
        match self {
            Target::Upscaler | Target::FrameGenerator if !every_choice_offered => Some("FSR"),
            _ => self.layer_default(),
        }
    }

    /// Whether the layer's default is itself one of the option's modes:
    /// the menu names it alone (`auto`, not `default (auto)`) and
    /// `settings.ini` takes that name for `default`, so it is not listed
    /// twice.
    pub const fn default_is_a_mode(self) -> bool {
        matches!(self, Target::InputMethod | Target::HudMode | Target::HudLayout | Target::HudCycleCount | Target::HudSlot(_))
    }

    /// Whether it sets fields of the title's settings block (else it is one
    /// of the layer's own options).
    pub const fn in_block(self) -> bool {
        match self {
            Target::Field { .. } | Target::OutputSize { .. } => true,
            Target::UpscalerScale
            | Target::Reflex
            | Target::Upscaler
            | Target::Sharpening
            | Target::Fsr3Tuning
            | Target::RayReconstruction
            | Target::RrDenoiserBypass
            | Target::FrameGeneration
            | Target::FrameGenerator
            | Target::TextureDetail
            | Target::ReflectionStability
            | Target::RtReflectionResolution
            | Target::SpeakerGain
            | Target::HdrMode
            | Target::HdrTonemapper
            | Target::HdrPeak
            | Target::HdrPaperWhite
            | Target::InputMethod
            | Target::MouseSensitivity
            | Target::MouseInvertY
            | Target::MouseAimAssist
            | Target::WheelSensitivity
            | Target::VehicleAutoCentre
            | Target::Prompts
            | Target::DlcUltimateEdition
            | Target::DlcViceCityPack
            | Target::HudMode | Target::HudLayout | Target::HudScale | Target::HudTransparency
            | Target::HudCycleCount | Target::HudSlot(_)
            | Target::FovScale
            | Target::FirstPerson
            | Target::MapUnzoom
            | Target::Vignette
            | Target::HeatHaze => false,
        }
    }
}

/// Sentinel [`size`] value representing `auto` (the primary monitor's native
/// resolution, resolved once at startup).
pub const AUTO_OUTPUT_SIZE: f64 = size(0, 0);

/// The five fixed 16:9 modes in the title's own display mode list.
pub const STOCK_OUTPUT_SIZES: [(u32, u32); 5] = [
    (3840, 2160),
    (2560, 1440),
    (1920, 1080),
    (1664, 936),
    (1280, 720),
];

/// Bounds for arbitrary output resolutions supported without exceeding the
/// title's 4096 px lighting-tile width limit or the host's indirect dispatch
/// budget (`3840 * 2160` pixels).
pub const MIN_OUTPUT_WIDTH: u32 = 640;
pub const MAX_OUTPUT_WIDTH: u32 = 4096;
pub const MIN_OUTPUT_HEIGHT: u32 = 360;
pub const MAX_OUTPUT_HEIGHT: u32 = 2160;
pub const MAX_OUTPUT_PIXELS: u64 = 3840 * 2160;

/// Returns whether `(width, height)` is one of the title's five stock 16:9 modes.
pub fn is_stock_output_size(width: u32, height: u32) -> bool {
    STOCK_OUTPUT_SIZES.contains(&(width, height))
}

/// Validates a custom or auto-detected output size `(width, height)`: even
/// dimensions within `[640..=4096] x [360..=2160]`, aspect ratio from `4:3`
/// through `32:9`, and at most 4K total pixels (keeping lighting tiles within
/// 8-bit X, indirect dispatches within their split budget, and aspect-matched
/// UI overlays within the back-buffer pool cap).
pub fn validate_output_size(width: u32, height: u32) -> Option<(u32, u32)> {
    let w = u64::from(width);
    let h = u64::from(height);
    if !(MIN_OUTPUT_WIDTH..=MAX_OUTPUT_WIDTH).contains(&width)
        || !(MIN_OUTPUT_HEIGHT..=MAX_OUTPUT_HEIGHT).contains(&height)
        || !width.is_multiple_of(2)
        || !height.is_multiple_of(2)
        || w * h > MAX_OUTPUT_PIXELS
        || w * 3 < h * 4
        || w * 9 > h * 32
    {
        return None;
    }
    Some((width, height))
}

/// Parses a `WxH` resolution string (ASCII `x` or `X` separator) and validates
/// its dimensions via [`validate_output_size`].
pub fn parse_output_size(text: &str) -> Option<(u32, u32)> {
    let trimmed = text.trim();
    let (w, h) = trimmed.split_once(['x', 'X'])?;
    let width = w.trim().parse::<u32>().ok()?;
    let height = h.trim().parse::<u32>().ok()?;
    validate_output_size(width, height)
}

pub const DEFAULT_MAP_UNZOOM: f32 = 2.0;

/// The environment also accepts factors between the menu's presets.
pub fn parse_map_unzoom(text: &str) -> Option<f64> {
    match text.trim().to_ascii_lowercase().as_str() {
        "off" | "stock" => Some(1.0),
        "default" => Some(DEFAULT_MAP_UNZOOM.into()),
        s => s.strip_suffix('x').unwrap_or(s).parse().ok().filter(|v| (1.0..=6.0).contains(v)),
    }
}

/// Scale the title's computed minimum once, staying above the projection
/// limit without raising a stock floor that is already smaller.
pub fn effective_min_zoom(stock_floor: f32, unzoom: f32, interior: bool) -> f32 {
    if interior || !stock_floor.is_finite() || stock_floor <= 0.0 || !unzoom.is_finite() || unzoom <= 1.0 {
        return stock_floor;
    }
    (stock_floor / unzoom.min(6.0)).clamp(0.005_f32.min(stock_floor), stock_floor)
}

/// Computes the aspect-matched UI overlay plane dimensions for output `(w, h)`.
///
/// Returns `None` for zero dimensions (overlay off), `Some((3840, 2160))`
/// for 16:9 outputs up to and including 4K or any out-of-range saved
/// output (keeping stock 4K overlay bounds so invalid saved sizes such as
/// `640x2160`, `4096x720`, or `4096x2160` match the previous overlay policy),
/// and an aspect-matched size with at least 2160 px height and 3840 px width
/// (even dimensions, capped at 16384 px) for validated non-16:9 outputs so HUD
/// and menus preserve 4K proportions without stretching. At 4K the plane
/// stays on (the output's own size) so the HUD reaches the presenter apart
/// from the picture, as below 4K: frame generation keeps it out of what it
/// interpolates and DLSS-G gets a HUD-less picture.
pub fn ui_overlay_size(width: u32, height: u32) -> Option<(u32, u32)> {
    if width == 0 || height == 0 {
        return None;
    }
    if validate_output_size(width, height).is_none() {
        return Some((3840, 2160));
    }
    let scale = (2160.0 / f64::from(height))
        .max(3840.0 / f64::from(width))
        .max(1.0)
        .min(16384.0 / f64::from(width.max(height)));
    let even = |v: f64| -> u32 { (((v.round() as u32) + 1) & !1).clamp(2, 16384) };
    Some((even(f64::from(width) * scale), even(f64::from(height) * scale)))
}

/// A size as one number, a [`Choice`]'s value for [`Target::OutputSize`]:
/// width x 65536 + height. Both sides are below 65536, so the number is
/// below 2^32 and an f64 holds it exactly; [`size_of`] gives the two back.
pub const fn size(width: u32, height: u32) -> f64 {
    (width as u64 * 65536 + height as u64) as f64
}

/// The width and the height of a number made by [`size`].
pub fn size_of(v: f64) -> (u32, u32) {
    let n = v as u64;
    ((n >> 16) as u32, (n & 0xFFFF) as u32)
}

/// When a changed value reaches the game.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum When {
    /// While it runs: the title does not list the field among those
    /// whose change needs a restart (`frame_settings_needs_restart_cmp`),
    /// and the change goes the way the title's own changes go (its
    /// settings manager's set, then its commit at the manager's update).
    Now,
    /// While it runs, by the title's frame reset: the title lists the
    /// field among those whose change it keeps apart
    /// (`frame_settings_needs_restart_cmp`). Its settings manager's set
    /// puts such a change into its restart-pending block and asks for a
    /// frame reset; at the next frame boundary the render thread commits
    /// the block, gives the alias pool back, runs the 48 callbacks that
    /// make the targets, pools and passes again from the current
    /// settings, and builds the pool anew (the frame reset).
    /// The change goes to the same set as one that takes
    /// effect at once.
    Reset,
    /// At the next start, for the reason given: the field's only reader
    /// runs once.
    Start(&'static str),
}

/// The page of the menu and the section of the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    /// Fields whose effect was read in the title's code, and the layer's
    /// own option.
    Picture,
    /// The layer's own input options: mouse look, wheel, auto-centre and prompts.
    Controls,
    /// The keyboard/mouse bindings, edited in the menu.
    Bindings,
    /// Offline durable add-on allowlist: the named DLC entries.
    Dlc,
    /// Fields the title reads whose effect on this host is not known.
    Untested,
    /// Performance overlay settings.
    Hud,
}

/// One value offered: its text in the file and the menu, and the number
/// stored (as the field's kind; for one of the layer's own options, as its
/// [`Target`] says).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Choice {
    pub text: &'static str,
    pub value: f64,
    /// The one maker whose cards have it, if one alone does: on another's
    /// it is not in the menu, and a saved value of it is not used
    /// ([`offered_on`]). `None`: any card (XeSS, FSR and ANR run on any).
    pub only: Option<Vendor>,
}

/// A maker of graphics cards, as far as a feature is one maker's alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Vendor {
    Nvidia,
    Amd,
    Intel,
}

impl Vendor {
    /// The maker of a card by its PCI vendor ID (the adapter's
    /// `DXGI_ADAPTER_DESC1::VendorId`); `None` for any other.
    pub const fn of_pci(id: u32) -> Option<Vendor> {
        match id {
            0x10DE => Some(Vendor::Nvidia),
            0x1002 | 0x1022 => Some(Vendor::Amd),
            0x8086 => Some(Vendor::Intel),
            _ => None,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Vendor::Nvidia => "NVIDIA",
            Vendor::Amd => "AMD",
            Vendor::Intel => "Intel",
        }
    }
}

/// Whether a feature of `only`'s cards (`None`: any card's) is offered on
/// the card the game plays on, by its PCI vendor ID (`host`; `None` while
/// no device is made, when nothing is held back), else why not.
/// `show_all` (`LARP_SHOW_ALL_VENDOR_FEATURES=1`) offers every maker's.
pub fn offered_on(only: Option<Vendor>, host: Option<u32>, show_all: bool) -> Result<(), String> {
    match (only, host) {
        (None, _) | (_, None) => Ok(()),
        _ if show_all => Ok(()),
        (Some(only), Some(id)) if Vendor::of_pci(id) == Some(only) => Ok(()),
        (Some(only), Some(_)) => Err(format!("{} cards only", only.name())),
    }
}

impl Setting {
    /// Whether the option is offered on the card `host` ([`offered_on`]).
    pub fn offered(&self, host: Option<u32>, show_all: bool) -> Result<(), String> {
        offered_on(self.target.only(), host, show_all)
    }

    /// Whether its choice `i` is offered on the card `host`.
    pub fn choice_offered(&self, i: usize, host: Option<u32>, show_all: bool) -> Result<(), String> {
        self.offered(host, show_all)?;
        offered_on(self.choices[i].only, host, show_all)
    }
}

/// One option of the file and the menu.
#[derive(Debug, Clone, Copy)]
pub struct Setting {
    /// The file's key (ours, not the title's).
    pub key: &'static str,
    pub page: Page,
    pub label: &'static str,
    /// What it does, in one line.
    pub about: &'static str,
    pub target: Target,
    pub choices: &'static [Choice],
    pub when: When,
    /// An environment variable that sets the same thing and wins over
    /// the file.
    pub env: Option<&'static str>,
}

const fn c(text: &'static str, value: f64) -> Choice {
    Choice { text, value, only: None }
}

/// A choice of `vendor`'s cards alone ([`Choice::only`]).
const fn only(vendor: Vendor, text: &'static str, value: f64) -> Choice {
    Choice { text, value, only: Some(vendor) }
}

const SWITCH: &[Choice] = &[c("off", 0.0), c("on", 1.0)];
/// The title's quality levels (its enum table 0x146D70D18 also has
/// Custom 4 and Special 5, which are not offered).
const QUALITY: &[Choice] = &[c("low", 0.0), c("medium", 1.0), c("high", 2.0), c("ultra", 3.0)];
/// [`QUALITY`] plus the title's level 4 as `ultra+`, for `bvh_quality` alone
/// (`+0x4F8`: full-detail meshes across all 16/16 slices and wider RT build
/// radii; cf. `zeldapkmn/larp-RT` `60d5d4a`, GPL-3.0-or-later, & `sov87`).
/// Larger structures use more of the RT positions pool (`LARP_RT_POSITIONS_MB`).
const BVH_QUALITY: &[Choice] = &[
    c("low", 0.0),
    c("medium", 1.0),
    c("high", 2.0),
    c("ultra", 3.0),
    c("ultra+", 4.0),
];

const fn field(at: usize, kind: Kind) -> Target {
    Target::Field { at, kind }
}

/// Compact and Standard, followed by the Full layouts in hud_layout order.
/// These ids also identify the live view in the performance overlay.
const HUD_VIEWS: [Choice; 8] = [
    c("compact", 1.), c("standard", 2.), c("split", 3.), c("slim", 4.),
    c("pacing", 5.), c("threads", 6.), c("ribbon", 7.), c("combined", 8.),
];

const fn hud_slot(slot: u8, key: &'static str, label: &'static str) -> Setting {
    Setting {
        key,
        label,
        page: Page::Hud,
        about: "Choose the view for this tap of F9. Off always follows the last slot. Hidden slots keep their choices.",
        target: Target::HudSlot(slot),
        choices: &HUD_VIEWS,
        when: When::Now,
        env: None,
    }
}

const fn untested(
    key: &'static str,
    label: &'static str,
    about: &'static str,
    at: usize,
    kind: Kind,
    choices: &'static [Choice],
    when: When,
) -> Setting {
    Setting { key, page: Page::Untested, label, about, target: field(at, kind), choices, when, env: None }
}

/// Every option, in the order of the file and the menu. Left out of the
/// title's graphics, advanced graphics and video parts: what the layer's
/// presentation decides on this host (adapter and output, the other
/// resolutions, refresh rate, the window, triple buffering) and the HDR
/// fields (the layer's swap chain is not an HDR one).
pub const SETTINGS: &[Setting] = &[
    Setting {
        key: "resolution",
        page: Page::Picture,
        label: "Resolution",
        about: "Output size the title renders at (stock presets, auto for the primary monitor, or an even WxH in 4:3 to 32:9 up to 4096x2160 within 4K pixels in settings.ini / LARP_RESOLUTION).",
        // video.resolutionFullscreen: frame_settings_fill_device_cfg copies
        // it into the device config and looks it up in the title's own fixed
        // list (five 16:9 modes); for custom sizes the layer's boot mode
        // lookup hook (`apps/larp/src/widescreen.rs`) preserves the requested
        // dimensions and aspect. rdev_init makes the window and the back
        // buffers at the config's size, once.
        target: Target::OutputSize { width_at: 0x654, height_at: 0x658 },
        choices: &[
            c("auto", AUTO_OUTPUT_SIZE),
            c("3840x2160", size(3840, 2160)),
            c("3840x1600", size(3840, 1600)),
            c("3440x1440", size(3440, 1440)),
            c("2560x1440", size(2560, 1440)),
            c("2560x1080", size(2560, 1080)),
            c("1920x1080", size(1920, 1080)),
            c("1664x936", size(1664, 936)),
            c("1280x720", size(1280, 720)),
        ],
        when: When::Start("the title makes its window and back buffers at this size once, at start"),
        env: Some("LARP_RESOLUTION"),
    },
    Setting {
        key: "fov_scale",
        page: Page::Picture,
        label: "Field of view scale",
        about: "Multiplier on the camera's vertical field of view (0.5 to 2.0, clamped to the title's 1 to 130 degree bounds).",
        target: Target::FovScale,
        choices: &[
            c("0.8", 0.8),
            c("0.9", 0.9),
            c("1", 1.0),
            c("1.1", 1.1),
            c("1.2", 1.2),
            c("1.3", 1.3),
            c("1.4", 1.4),
            c("1.5", 1.5),
            c("1.75", 1.75),
            c("2", 2.0),
        ],
        when: When::Now,
        env: Some("LARP_FOV_SCALE"),
    },
    Setting {
        key: "first_person",
        page: Page::Picture,
        label: "First-person camera",
        about: "Experimental. Enter first person and include it in the normal camera cycle. Use Change View to leave it.",
        target: Target::FirstPerson,
        choices: &[c("off", 0.0), c("on", 1.0)],
        when: When::Now,
        env: Some("LARP_FIRST_PERSON"),
    },
    Setting {
        key: "map_unzoom",
        page: Page::Picture,
        label: "Map zoom-out",
        about: "How much further out the pause map can zoom beyond the title's default limit (1x = title's limit, default 2x; applies to the exterior map for both mouse wheel and controller triggers).",
        target: Target::MapUnzoom,
        choices: &[c("1x", 1.0), c("1.5x", 1.5), c("2x", 2.0), c("2.5x", 2.5), c("3x", 3.0), c("4x", 4.0)],
        when: When::Now,
        env: Some("LARP_MAP_UNZOOM"),
    },
    Setting {
        key: "frame_rate",
        page: Page::Picture,
        label: "Frame-rate cap",
        about: "Frames a second the title aims for: the frame interval it asks for and the least step of its game clock.",
        // video.frameRateLimit: frame_settings_apply_display_q makes the
        // target interval and the game timer's least step from it at
        // every apply.
        target: field(0x660, Kind::U32),
        choices: &[c("30", 30.0), c("40", 40.0), c("60", 60.0), c("90", 90.0), c("120", 120.0)],
        when: When::Now,
        env: Some("LARP_FRAME_RATE"),
    },
    Setting {
        key: "upscaler",
        page: Page::Picture,
        label: "Upscaler",
        about: "What upscales the picture: NVIDIA DLSS (NVIDIA cards), AMD FSR (any card: FSR 4 on the AMD cards that have it, else FSR 3.1), or Intel XeSS (bin/xess, with fallback to FSR, DLSS or the title); by default DLSS on NVIDIA, else FSR. Off: the title's own, at two thirds of the output size, which needs TAA on.",
        target: Target::Upscaler,
        // DLSS: NVIDIA's NGX, from NVIDIA's driver. XeSS: any card.
        choices: &[c("off", 0.0), only(Vendor::Nvidia, "dlss", 1.0), c("fsr", 2.0), c("xess", 3.0)],
        when: When::Reset,
        env: Some("LARP_UPSCALER"),
    },
    Setting {
        key: "upscaler_mode",
        page: Page::Picture,
        label: "Upscaler mode",
        about: "Render size for DLSS, FSR or XeSS as a share of output (default quality below 4K, performance at 4K): native 1.0, quality 0.667, balanced 0.58, performance 0.5, ultra performance 0.333.",
        target: Target::UpscalerScale,
        choices: &[
            c("native", 1.0),
            c("quality", 2.0 / 3.0),
            c("balanced", 0.58),
            c("performance", 0.5),
            c("ultra performance", 1.0 / 3.0),
        ],
        when: When::Reset,
        env: Some("LARP_UPSCALER_SCALE"),
    },
    Setting {
        key: "ray_reconstruction",
        page: Page::Picture,
        label: "Ray Reconstruction",
        about: "Denoise ray-traced reflections and shadows with DLSS Ray Reconstruction. Requires DLSS upscaling, an NVIDIA RTX card and nvngx_dlssd.dll in bin/dlss or bin/streamline.",
        target: Target::RayReconstruction,
        choices: &[c("off", 0.0), c("on", 1.0)],
        when: When::Now,
        env: Some("LARP_RR"),
    },
    Setting {
        key: "rr_denoiser_bypass",
        page: Page::Picture,
        label: "RR denoiser bypass",
        about: "Skip redundant console reflection and shadow spatial denoisers and opaque reflection bilateral blur while DLSS Ray Reconstruction is actively denoising. Inactive when Ray Reconstruction is off.",
        target: Target::RrDenoiserBypass,
        choices: &[c("off", 0.0), c("on", 1.0)],
        when: When::Now,
        env: Some("LARP_RR_BYPASS"),
    },
    Setting {
        key: "upscaler_sharpening",
        page: Page::Picture,
        label: "Upscaler sharpening",
        about: "Sharpening of the upscaled picture: FSR's own under FSR, NVIDIA Image Scaling's under DLSS, none with the title's own upscaler. The title's own sharpening never runs with an upscaler.",
        target: Target::Sharpening,
        choices: &[
            c("off", 0.0),
            c("0.1", 0.1),
            c("0.2", 0.2),
            c("0.3", 0.3),
            c("0.4", 0.4),
            c("0.5", 0.5),
            c("0.6", 0.6),
            c("0.7", 0.7),
            c("0.8", 0.8),
            c("0.9", 0.9),
            c("1", 1.0),
        ],
        when: When::Now,
        env: Some("LARP_SHARPENING"),
    },
    Setting {
        key: "fsr3_tuning",
        page: Page::Picture,
        label: "FSR 3.1 tuning",
        about: "FSR 3.1's balance between a steady picture and ghosting: stability holds fine detail steadier, motion leaves fewer trails behind what moves. Only FSR 3.1 takes it: FSR 4 and FSR 2 run as they are.",
        target: Target::Fsr3Tuning,
        // The five values of each: `larp_gpu::fsr` `Tuning`.
        choices: &[c("off", 0.0), c("stability", 1.0), c("motion", 2.0)],
        when: When::Now,
        env: Some("LARP_FSR3_TUNING"),
    },
    Setting {
        key: "frame_generation",
        page: Page::Picture,
        label: "Frame generation",
        about: "Pictures generated between the title's frames: one, two or three to each (2x to 4x), as many as the running generator makes (FSR one). Needs DLSS, FSR or XeSS upscaling.",
        target: Target::FrameGeneration,
        choices: &[c("off", 0.0), c("2x", 1.0), c("3x", 2.0), c("4x", 3.0)],
        when: When::Now,
        env: Some("LARP_FRAME_GENERATION"),
    },
    Setting {
        key: "frame_generator",
        page: Page::Picture,
        label: "Frame generator",
        about: "What generates the pictures between frames: DLSS (NVIDIA cards), FSR, ANR or XeSS (install ANR manually). XeSS has a swap chain of its own: a switch to or from it is for the next start.",
        target: Target::FrameGenerator,
        // DLSS: NVIDIA's Streamline and DLSS-G, on NVIDIA's driver.
        choices: &[only(Vendor::Nvidia, "dlss", 1.0), c("fsr", 2.0), c("anr", 3.0), c("xess", 4.0)],
        when: When::Now,
        env: Some("LARP_FRAME_GENERATOR"),
    },
    Setting {
        key: "reflex",
        page: Page::Picture,
        label: "NVIDIA Reflex",
        about: "The driver starts each frame's game tick as late as the card can take the frame, so what the pad does shows sooner. Boost also holds the card at its highest clock. NVIDIA cards only.",
        target: Target::Reflex,
        choices: &[c("off", 0.0), c("on", 1.0), c("boost", 2.0)],
        when: When::Now,
        env: Some("LARP_REFLEX"),
    },
    Setting {
        key: "texture_detail",
        page: Page::Picture,
        label: "Texture detail",
        about: "Streamed textures one or two levels coarser than the title asks for, at every distance: each level down takes about three quarters off the nearest textures' memory on the card. For a card whose memory fills (the VRAM row of the panel, F9).",
        target: Target::TextureDetail,
        choices: &[c("full", 0.0), c("1 level down", 1.0), c("2 levels down", 2.0)],
        when: When::Now,
        env: Some("LARP_TEXTURE_DETAIL"),
    },
    Setting {
        key: "reflection_stability",
        page: Page::Picture,
        label: "Reflection stability",
        about: "Experimental. Give nearby rays more weight in opaque reflections. Shimmer may increase or decrease. Details can soften or leave trails.",
        target: Target::ReflectionStability,
        choices: SWITCH,
        when: When::Start("the reflection shader is compiled for the whole run"),
        env: None,
    },
    Setting {
        key: "rt_reflection_resolution",
        page: Page::Picture,
        label: "RT reflection resolution",
        about: "Override RT reflection trace resolution (opaque, alpha, water) without changing GI quality: title, full (1x render size), or half (1/2x).",
        target: Target::RtReflectionResolution,
        choices: &[c("title", 0.0), c("full", 1.0), c("half", 2.0)],
        when: When::Reset,
        env: Some("LARP_RT_REFLECTION_RESOLUTION"),
    },
    Setting {
        key: "hdr",
        page: Page::Picture,
        label: "HDR output",
        about: "The title renders HDR and the layer presents HDR10. Auto: on where the display is in HDR mode (Linux: WAYLAND=1 and the compositor's HDR on).",
        target: Target::HdrMode,
        choices: &[c("off", 0.0), c("on", 1.0), c("auto", 2.0)],
        when: When::Start("the title asks for HDR mode once, as its device starts"),
        env: Some("LARP_HDR"),
    },
    Setting {
        key: "hdr_tonemapper",
        page: Page::Picture,
        label: "HDR tonemapper",
        about: "When the title renders HDR: the title's own tonemapper, or RenoDX PsychoV replacing the final tone/output LUT in the main scene composite (experimental; other shader variants retain the title's curve).",
        target: Target::HdrTonemapper,
        choices: &[c("title", 0.0), c("psychov", 1.0)],
        when: When::Now,
        env: Some("LARP_HDR_TONEMAP"),
    },
    Setting {
        key: "hdr_peak",
        page: Page::Picture,
        label: "HDR peak brightness",
        about: "Under HDR output: the display's peak brightness in nits, which the tonemapper aims for and the HDR10 metadata states.",
        target: Target::HdrPeak,
        choices: &[
            c("400", 400.0), c("600", 600.0), c("800", 800.0), c("1000", 1000.0), c("1200", 1200.0),
            c("1500", 1500.0), c("2000", 2000.0), c("4000", 4000.0), c("10000", 10000.0),
        ],
        when: When::Now,
        env: Some("LARP_HDR_PEAK"),
    },
    Setting {
        key: "hdr_paper_white",
        page: Page::Picture,
        label: "HDR paper white",
        about: "Under HDR output: the brightness of SDR white in nits, the game's and the interface's (203 is BT.2408's reference white).",
        target: Target::HdrPaperWhite,
        choices: &[
            c("80", 80.0), c("100", 100.0), c("150", 150.0), c("203", 203.0), c("250", 250.0), c("300", 300.0),
            c("350", 350.0), c("400", 400.0), c("500", 500.0),
        ],
        when: When::Now,
        env: Some("LARP_HDR_PAPER_WHITE"),
    },
    Setting {
        key: "scaling_mode",
        page: Page::Picture,
        label: "Render scale (title's)",
        about: "The title's own render size as a part of the output size; while DLSS, FSR or XeSS upscales its size is used instead. Ratios above 1/1 supersample above output resolution and increase GPU and VRAM load.",
        // advancedGraphics.scalingMode: frame_render_ratio_by_mode_q (modes 1..=15).
        target: field(0x594, Kind::I32),
        choices: &[
            c("1/1", 0.0),
            c("1/2", 1.0),
            c("2/3", 2.0),
            c("3/4", 3.0),
            c("4/5", 4.0),
            c("5/6", 5.0),
            c("7/8", 6.0),
            c("9/10", 7.0),
            c("11/12", 8.0),
            c("14/15", 9.0),
            c("29/30", 10.0),
            c("5/4", 11.0),
            c("3/2", 12.0),
            c("7/4", 13.0),
            c("2/1", 14.0),
            c("5/2", 15.0),
        ],
        when: When::Reset,
        env: None,
    },
    Setting {
        key: "taa",
        page: Page::Picture,
        label: "Temporal anti-aliasing",
        about: "The title's temporal anti-aliasing: 0 off, 1 or 2 on. Default: 0 while DLSS, FSR or XeSS upscales (they smooth edges themselves), else the title's. Upscaler off needs it on.",
        // graphics.taa: frame_settings_apply_sharpen_taa_fsr (> 0, == 1).
        target: field(0x4CC, Kind::I32),
        choices: &[c("0", 0.0), c("1", 1.0), c("2", 2.0)],
        // Turned off by the title's frame reset while the world runs, the
        // GPU took 95 to 150 ms a frame (8 fps, RX 9070 XT, FSR) until it
        // was turned on again; at the start it is not slower than on.
        when: When::Start("turned off while the game runs, it drops to about 8 fps"),
        env: None,
    },
    Setting {
        key: "motion_blur",
        page: Page::Picture,
        label: "Motion blur",
        about: "The title's motion blur.",
        // advancedGraphics.motionBlur: frame_settings_apply_motion_blur.
        target: field(0x56C, Kind::Bool),
        choices: SWITCH,
        when: When::Reset,
        env: None,
    },
    Setting {
        key: "motion_blur_limit",
        page: Page::Picture,
        label: "Motion blur limit",
        about: "Longest blur, the limit of the motion blur's length (the title's default is 16).",
        // advancedGraphics.motionBlurLimit: read every frame by
        // frame_settings_apply_motion_blur.
        target: field(0x570, Kind::F32),
        choices: &[c("4", 4.0), c("8", 8.0), c("12", 12.0), c("16", 16.0), c("24", 24.0), c("32", 32.0)],
        when: When::Now,
        env: None,
    },
    Setting {
        key: "motion_blur_scale",
        page: Page::Picture,
        label: "Motion blur scale",
        about: "Strength of the motion blur, a factor on its length (the title's default is 1).",
        target: field(0x574, Kind::F32),
        choices: &[c("0.25", 0.25), c("0.5", 0.5), c("0.75", 0.75), c("1", 1.0), c("1.5", 1.5), c("2", 2.0)],
        when: When::Now,
        env: None,
    },
    Setting {
        key: "vignette",
        page: Page::Picture,
        label: "Vignette",
        about: "The title's two vignettes: the scene one (edges darkened in the scene's light, also widening the blend toward a softened picture) and the final one (edges faded to a colour after grading). Off removes both.",
        target: Target::Vignette,
        choices: &[c("on", 0.0), c("off", 3.0), c("scene off", 1.0), c("final off", 2.0)],
        when: When::Now,
        env: Some("LARP_VIGNETTE"),
    },
    Setting {
        key: "heat_haze",
        page: Page::Picture,
        label: "Heat haze",
        about: "Atmospheric heat shimmer: on (the title's), off (skips the heat-haze pass), or enhanced (depth-aware anisotropic convection shimmer with foreground silhouette protection and subtle spectral micro-dispersion).",
        target: Target::HeatHaze,
        choices: &[c("on", 0.0), c("off", 1.0), c("enhanced", 2.0)],
        when: When::Now,
        env: Some("LARP_HEAT_HAZE"),
    },
    Setting {
        key: "gamma",
        page: Page::Picture,
        label: "Gamma",
        about: "The picture's gamma, 2.4 at the title's default of 15 (gamma x 0.0533 + 1.6).",
        // graphics.gamma: frame_render_settings_init_q at the renderer's
        // start, and frame_settings_listener_gamma_q, a listener of the
        // settings manager's, at every apply that changes it.
        target: field(0x490, Kind::U32),
        choices: &[
            c("0", 0.0), c("1", 1.0), c("2", 2.0), c("3", 3.0), c("4", 4.0), c("5", 5.0), c("6", 6.0), c("7", 7.0),
            c("8", 8.0), c("9", 9.0), c("10", 10.0), c("11", 11.0), c("12", 12.0), c("13", 13.0), c("14", 14.0),
            c("15", 15.0), c("16", 16.0), c("17", 17.0), c("18", 18.0), c("19", 19.0), c("20", 20.0), c("21", 21.0),
            c("22", 22.0), c("23", 23.0), c("24", 24.0), c("25", 25.0), c("26", 26.0), c("27", 27.0), c("28", 28.0),
            c("29", 29.0), c("30", 30.0),
        ],
        when: When::Now,
        env: None,
    },
    Setting {
        key: "sync_interval",
        page: Page::Picture,
        label: "Sync interval",
        about: "Display refreshes a frame; it sets the frame rate only while the frame-rate cap is 0.",
        // video.vSync: frame_settings_target_fps.
        target: field(0x664, Kind::U32),
        choices: &[c("1", 1.0), c("2", 2.0), c("3", 3.0), c("4", 4.0)],
        when: When::Reset,
        env: None,
    },
    Setting {
        key: "speaker_gain",
        page: Page::Picture,
        label: "Controller speaker volume",
        about: "How loud the controller-speaker sounds (phone, GPS, radio) play on a DualSense's speaker: a gain in dB on top of the title's own volume. A DualSense on USB.",
        target: Target::SpeakerGain,
        choices: &[
            c("0 dB", 0.0),
            c("4 dB", 4.0),
            c("8 dB", 8.0),
            c("10 dB", 10.0),
            c("12 dB", 12.0),
            c("14 dB", 14.0),
            c("16 dB", 16.0),
            c("18 dB", 18.0),
            c("20 dB", 20.0),
            c("24 dB", 24.0),
        ],
        when: When::Now,
        env: Some("LARP_SPEAKER_GAIN_DB"),
    },
    Setting {
        key: "hud_mode",
        page: Page::Hud,
        label: "Startup HUD",
        about: "Show this mode now and at startup. The F9 cycle is independent and never overwrites this preference.",
        target: Target::HudMode,
        choices: &[
            c("compact", 1.0), c("standard", 2.0), c("full", 3.0),
        ],
        when: When::Now,
        env: Some("LARP_PERF_OVERLAY"),
    },
    Setting {
        key: "hud_layout",
        page: Page::Hud,
        label: "Full HUD layout",
        about: "Choose the startup Full layout. Combined shows both graphs, pacing statistics, thread histories and per-CPU load.",
        target: Target::HudLayout,
        choices: &[
            c("slim", 1.0), c("pacing", 2.0), c("threads", 3.0), c("ribbon", 4.0), c("combined", 5.0),
        ],
        when: When::Now,
        env: None,
    },
    Setting {
        key: "hud_scale",
        page: Page::Hud,
        label: "HUD scale",
        about: "Scale the bar and performance panel together. F9 with +/- temporarily adjusts this. The overlay still shrinks to fit.",
        target: Target::HudScale,
        choices: &[
            c("50%", 4.0),
            c("62.5%", 5.0),
            c("75%", 6.0),
            c("87.5%", 7.0),
            c("100%", 8.0),
            c("112.5%", 9.0),
            c("125%", 10.0),
            c("137.5%", 11.0),
            c("150%", 12.0),
            c("162.5%", 13.0),
            c("175%", 14.0),
            c("187.5%", 15.0),
            c("200%", 16.0),
        ],
        when: When::Now,
        env: Some("LARP_PERF_OVERLAY_SCALE"),
    },
    Setting {
        key: "hud_transparency",
        page: Page::Hud,
        label: "HUD transparency",
        about: "Fade the panel and bar backgrounds together. At 0% they are opaque. Text and graph highlights stay solid.",
        target: Target::HudTransparency,
        choices: &[
            c("0%", 0.0), c("5%", 5.0), c("10%", 10.0), c("15%", 15.0), c("20%", 20.0), c("25%", 25.0), c("30%", 30.0), c("40%", 40.0), c("50%", 50.0),
        ],
        when: When::Now,
        env: None,
    },
    Setting {
        key: "hud_cycle_count",
        page: Page::Hud,
        label: "F9 view count",
        about: "Choose 1 to 8 views and set their order below. With one view, F9 toggles it on and off.",
        target: Target::HudCycleCount,
        choices: &[c("1", 1.), c("2", 2.), c("3", 3.), c("4", 4.), c("5", 5.), c("6", 6.), c("7", 7.)],
        when: When::Now,
        env: None,
    },
    hud_slot(0, "hud_slot_1", "F9 slot 1"),
    hud_slot(1, "hud_slot_2", "F9 slot 2"),
    hud_slot(2, "hud_slot_3", "F9 slot 3"),
    hud_slot(3, "hud_slot_4", "F9 slot 4"),
    hud_slot(4, "hud_slot_5", "F9 slot 5"),
    hud_slot(5, "hud_slot_6", "F9 slot 6"),
    hud_slot(6, "hud_slot_7", "F9 slot 7"),
    hud_slot(7, "hud_slot_8", "F9 slot 8"),
    Setting {
        key: "input_method",
        page: Page::Controls,
        label: "Input method",
        about: "auto: all input. controller: keyboard and mouse do nothing in the game. mouse and keyboard: controllers do nothing, with no rumble or trigger effects. This menu always takes all input.",
        target: Target::InputMethod,
        // `auto` is the default (`default_is_a_mode`).
        choices: &[c("controller", 1.0), c("mouse and keyboard", 2.0)],
        when: When::Now,
        env: Some("LARP_INPUT_METHOD"),
    },
    Setting {
        key: "mouse_sensitivity",
        page: Page::Controls,
        label: "Mouse sensitivity",
        about: "Native 1:1 mouse camera look: radians per mouse count. The in-game controller sensitivity does not apply.",
        target: Target::MouseSensitivity,
        choices: &[
            c("0.0005", 0.0005),
            c("0.001", 0.001),
            c("0.0015", 0.0015),
            c("0.002", 0.002),
            c("0.003", 0.003),
            c("0.005", 0.005),
            c("0.008", 0.008),
        ],
        when: When::Now,
        env: Some("LARP_MOUSE_SENS"),
    },
    Setting {
        key: "mouse_invert_y",
        page: Page::Controls,
        label: "Invert mouse Y",
        about: "Native 1:1 mouse camera look: invert the vertical axis.",
        target: Target::MouseInvertY,
        choices: &[c("off", 0.0), c("on", 1.0)],
        when: When::Now,
        env: Some("LARP_MOUSE_INVERT_Y"),
    },
    Setting {
        key: "mouse_aim_assist",
        page: Page::Controls,
        label: "Mouse aim assist",
        about: "off: while the mouse aims, the game targets as in Free Aim with no aim assist (no lock-on or reticle pull, also when shooting from a vehicle); your own targeting setting is left as it is and works again as soon as a controller aims. on: the mouse gets the controller aim assist too.",
        target: Target::MouseAimAssist,
        choices: &[c("off", 0.0), c("on", 1.0)],
        when: When::Now,
        env: Some("LARP_MOUSE_AIM_ASSIST"),
    },
    Setting {
        key: "wheel_sensitivity",
        page: Page::Controls,
        label: "Wheel sensitivity",
        about: "Weapon/equipment quick-select wheel: mouse counts per cursor step.",
        target: Target::WheelSensitivity,
        choices: &[
            c("0.004", 0.004),
            c("0.006", 0.006),
            c("0.008", 0.008),
            c("0.010", 0.010),
            c("0.012", 0.012),
            c("0.016", 0.016),
            c("0.024", 0.024),
        ],
        when: When::Now,
        env: Some("LARP_WHEEL_SENS"),
    },
    Setting {
        key: "vehicle_auto_centre",
        page: Page::Controls,
        label: "Vehicle auto-centre",
        about: "Whether the vehicle camera snaps back behind the car: auto bypasses it while mouse-looking and keeps it for controller driving.",
        target: Target::VehicleAutoCentre,
        choices: &[c("auto", 0.0), c("off", 1.0), c("on", 2.0)],
        when: When::Now,
        env: Some("LARP_VEHICLE_AUTO_CENTRE"),
    },
    Setting {
        key: "prompts",
        page: Page::Controls,
        label: "Icon prompts",
        about: "In-game button prompts: auto switches live between keyboard/mouse, Xbox and PlayStation (keeping controller icons during stick+mouse use); xbox, playstation or keys fixes them live.",
        target: Target::Prompts,
        choices: &[c("auto", 0.0), c("xbox", 1.0), c("playstation", 2.0), c("keys", 3.0)],
        when: When::Now,
        env: Some("LARP_PROMPTS"),
    },
    Setting {
        key: "ultimate_edition",
        page: Page::Dlc,
        label: "Ultimate Edition Upgrade",
        about: "Offline allowlist entry for Store ID 9PN4LLBR8RCH, not a real entitlement check. The title asks once, at content start, so a change applies at the next start. `default` follows the launcher.",
        target: Target::DlcUltimateEdition,
        choices: SWITCH,
        when: When::Start("the title asks for durable licences once, when its content starts"),
        env: None,
    },
    Setting {
        key: "vice_city_pack",
        page: Page::Dlc,
        label: "Vice City Pack",
        about: "Offline allowlist entry for Store ID 9PLVSSH8849X, not a real entitlement check. The title asks once, at content start, so a change applies at the next start. `default` follows the launcher.",
        target: Target::DlcViceCityPack,
        choices: SWITCH,
        when: When::Start("the title asks for durable licences once, when its content starts"),
        env: None,
    },
    // ambientLightingQuality (title default: medium): traced in build 1.0.2.1
    // (zeldapkmn/larp-RT f42667c); sizes its textures per level at frame reset.
    untested("ambient_lighting_quality", "Ambient lighting quality", "Quality of the ambient lighting.", 0x494, Kind::I32, QUALITY, When::Reset),
    untested("desired_fps", "Desired frame rate", "A frame rate the title keeps beside the cap; no reader of it was found.", 0x49c, Kind::U32, &[c("30", 30.0), c("40", 40.0), c("60", 60.0)], When::Now),
    untested("directional_shadow_quality", "Sun shadow quality", "Size of the sun's shadow map (low 1536, medium 1280, high 2048, ultra 4096).", 0x4a0, Kind::I32, QUALITY, When::Reset),
    untested("global_illumination_quality", "Global illumination quality", "Quality of the global illumination.", 0x4a8, Kind::I32, QUALITY, When::Reset),
    untested("graphics_quality_preset", "Graphics quality preset", "The title's graphics preset number; no reader of it was found.", 0x4ac, Kind::F32, &[c("0", 0.0), c("1", 1.0), c("2", 2.0), c("3", 3.0)], When::Now),
    untested("hair_quality", "Hair quality", "Hair strand and vertex budgets and quality tier.", 0x4b0, Kind::I32, QUALITY, When::Reset),
    untested("lighting_quality", "Lighting quality", "Quality of the lighting.", 0x4b4, Kind::I32, QUALITY, When::Now),
    untested("local_shadow_quality", "Local shadow quality", "Quality of the shadows of local lights.", 0x4b8, Kind::I32, QUALITY, When::Reset),
    untested("mirror_quality", "Mirror quality", "Quality of mirror reflections.", 0x4bc, Kind::I32, QUALITY, When::Reset),
    untested("particle_quality", "Particle quality", "Quality of particles.", 0x4c0, Kind::I32, QUALITY, When::Now),
    untested("reflection_quality", "Reflection quality", "Quality of reflections.", 0x4c4, Kind::I32, QUALITY, When::Reset),
    untested("subsurface_scatter_quality", "Subsurface scattering", "Quality of subsurface scattering (skin and the like).", 0x4c8, Kind::I32, QUALITY, When::Reset),
    untested("tessellation", "Tessellation", "Tessellation level.", 0x4d0, Kind::I32, QUALITY, When::Now),
    untested("texture_quality", "Texture quality", "Texture quality; no reader of it was found.", 0x4d4, Kind::I32, QUALITY, When::Now),
    untested("volumetrics_quality", "Volumetrics quality", "Quality of volumetric effects (fog, light shafts).", 0x4d8, Kind::I32, QUALITY, When::Now),
    untested("water_quality", "Water quality", "Quality of water.", 0x4dc, Kind::I32, QUALITY, When::Now),
    untested("async_compute_enabled", "Asynchronous compute", "Lets the title run work on its asynchronous compute queue.", 0x4f0, Kind::Bool, SWITCH, When::Now),
    untested("alpha_transmission", "Light through thin surfaces", "Quality of light through thin surfaces (leaves, cloth).", 0x4f4, Kind::I32, QUALITY, When::Now),
    untested("bvh_quality", "Ray-tracing structure quality", "Quality of the ray-tracing structures (`ultra+` enables full-detail RT meshes and uses more of the RT positions pool).", 0x4f8, Kind::I32, BVH_QUALITY, When::Reset),
    untested("damage_models_enabled", "Damage models", "Damage models of vehicles and objects.", 0x4fc, Kind::Bool, SWITCH, When::Now),
    untested("decal_quality", "Decal quality", "Quality of decals.", 0x500, Kind::I32, QUALITY, When::Now),
    untested("decoration_resolution_shift", "Decoration texture shift", "Resolution of decoration textures, as a power-of-two shift down.", 0x504, Kind::I32, &[c("0", 0.0), c("1", 1.0), c("2", 2.0), c("3", 3.0)], When::Reset),
    untested("deepsurface_quality", "Deep surface quality", "Quality of deep surfaces (snow, mud, sand that deforms).", 0x508, Kind::I32, QUALITY, When::Reset),
    untested("directional_screen_space_shadow_quality", "Sun screen-space shadows", "Quality of the sun's screen-space shadows (clamped to 0..1).", 0x50c, Kind::F32, &[c("0", 0.0), c("0.25", 0.25), c("0.5", 0.5), c("0.75", 0.75), c("1", 1.0)], When::Now),
    untested("fur_display_quality", "Fur display quality", "Quality of fur.", 0x514, Kind::I32, QUALITY, When::Now),
    untested("grass_lod", "Grass detail distance", "Distance scale of grass detail.", 0x518, Kind::F32, &[c("0.25", 0.25), c("0.5", 0.5), c("0.75", 0.75), c("1", 1.0), c("1.5", 1.5), c("2", 2.0), c("4", 4.0)], When::Now),
    untested("hair_gpu_memory_budget", "Hair memory budget", "Memory budget of hair on the card.", 0x51c, Kind::I32, QUALITY, When::Reset),
    untested("hair_simulation_quality", "Hair simulation quality", "Quality of the hair simulation.", 0x520, Kind::I32, QUALITY, When::Now),
    untested("lod_scale", "Object detail distance", "Distance scale of object detail.", 0x524, Kind::F32, &[c("0.25", 0.25), c("0.5", 0.5), c("0.75", 0.75), c("1", 1.0), c("1.5", 1.5), c("2", 2.0), c("4", 4.0)], When::Now),
    untested("tex_lod_scale_global", "Texture distance, all", "Texture detail distance scale, all textures.", 0x528, Kind::F32, &[c("0.25", 0.25), c("0.5", 0.5), c("0.75", 0.75), c("1", 1.0), c("1.5", 1.5), c("2", 2.0), c("4", 4.0)], When::Now),
    untested("tex_lod_scale_mat_high", "Texture distance, high mat.", "Texture detail distance scale, high-detail materials.", 0x52c, Kind::F32, &[c("0.0625", 0.0625), c("0.125", 0.125), c("0.1875", 0.1875), c("0.25", 0.25), c("0.375", 0.375), c("0.5", 0.5), c("1", 1.0)], When::Now),
    untested("tex_lod_scale_mat_med", "Texture distance, medium mat.", "Texture detail distance scale, medium-detail materials.", 0x530, Kind::F32, &[c("0.125", 0.125), c("0.25", 0.25), c("0.375", 0.375), c("0.5", 0.5), c("0.75", 0.75), c("1", 1.0), c("2", 2.0)], When::Now),
    untested("tex_lod_scale_mat_low", "Texture distance, low mat.", "Texture detail distance scale, low-detail materials.", 0x534, Kind::F32, &[c("0.25", 0.25), c("0.5", 0.5), c("0.75", 0.75), c("1", 1.0), c("1.5", 1.5), c("2", 2.0), c("4", 4.0)], When::Now),
    untested("tex_lod_scale_buildings", "Texture distance, buildings", "Texture detail distance scale, buildings.", 0x538, Kind::F32, &[c("0.25", 0.25), c("0.5", 0.5), c("0.75", 0.75), c("1", 1.0), c("1.5", 1.5), c("2", 2.0), c("4", 4.0)], When::Now),
    untested("tex_lod_scale_objects", "Texture distance, objects", "Texture detail distance scale, objects.", 0x53c, Kind::F32, &[c("0.25", 0.25), c("0.5", 0.5), c("0.75", 0.75), c("1", 1.0), c("1.5", 1.5), c("2", 2.0), c("4", 4.0)], When::Now),
    untested("tex_lod_scale_hd", "Texture distance, HD models", "Texture detail distance scale, high-detail models.", 0x540, Kind::F32, &[c("0.25", 0.25), c("0.5", 0.5), c("0.75", 0.75), c("1", 1.0), c("1.5", 1.5), c("2", 2.0), c("4", 4.0)], When::Now),
    untested("tex_lod_scale_orphan_hd", "Texture distance, lone HD", "Texture detail distance scale, high-detail models without a parent.", 0x544, Kind::F32, &[c("0.25", 0.25), c("0.5", 0.5), c("0.75", 0.75), c("1", 1.0), c("1.5", 1.5), c("2", 2.0), c("4", 4.0)], When::Now),
    untested("tex_lod_scale_lod", "Texture distance, distant", "Texture detail distance scale, distant models.", 0x548, Kind::F32, &[c("0.5", 0.5), c("1", 1.0), c("1.5", 1.5), c("2", 2.0), c("3", 3.0), c("4", 4.0), c("8", 8.0)], When::Now),
    untested("tex_lod_scale_slod1", "Texture distance, far 1", "Texture detail distance scale, far models, level 1.", 0x54c, Kind::F32, &[c("1", 1.0), c("2", 2.0), c("3", 3.0), c("4", 4.0), c("6", 6.0), c("8", 8.0), c("16", 16.0)], When::Now),
    untested("tex_lod_scale_slod2", "Texture distance, far 2", "Texture detail distance scale, far models, level 2.", 0x550, Kind::F32, &[c("2", 2.0), c("4", 4.0), c("6", 6.0), c("8", 8.0), c("12", 12.0), c("16", 16.0), c("32", 32.0)], When::Now),
    untested("tex_lod_scale_slod3", "Texture distance, far 3", "Texture detail distance scale, far models, level 3.", 0x554, Kind::F32, &[c("4", 4.0), c("8", 8.0), c("12", 12.0), c("16", 16.0), c("24", 24.0), c("32", 32.0), c("64", 64.0)], When::Now),
    untested("tex_lod_scale_slod4", "Texture distance, far 4", "Texture detail distance scale, far models, level 4.", 0x558, Kind::F32, &[c("8", 8.0), c("16", 16.0), c("24", 24.0), c("32", 32.0), c("48", 48.0), c("64", 64.0), c("128", 128.0)], When::Now),
    untested("small_cull_threshold", "Small object cull size", "Size under which small objects are not drawn.", 0x55c, Kind::F32, &[c("0", 0.0), c("0.5", 0.5), c("1", 1.0), c("2", 2.0), c("4", 4.0)], When::Now),
    untested("max_tex_upgrades_per_frame", "Texture upgrades a frame", "Texture detail upgrades the streamer makes a frame at most.", 0x560, Kind::I32, &[c("1", 1.0), c("2", 2.0), c("5", 5.0), c("10", 10.0), c("20", 20.0), c("40", 40.0)], When::Now),
    untested("texture_streaming_quality", "Texture streaming quality", "Quality of texture streaming.", 0x564, Kind::I32, QUALITY, When::Now),
    untested("lens_flares_screen_res_div_exponent", "Lens flare resolution shift", "Resolution of lens flares, as a power-of-two division of the screen.", 0x568, Kind::I32, &[c("0", 0.0), c("1", 1.0), c("2", 2.0), c("3", 3.0), c("4", 4.0)], When::Reset),
    // particleLightingQuality (title default: low): traced in build 1.0.2.1
    // (zeldapkmn/larp-RT f42667c); selects a per-level parameter row at frame reset.
    untested("particle_lighting_quality", "Particle lighting quality", "Quality of the lighting of particles.", 0x578, Kind::I32, QUALITY, When::Reset),
    untested("ped_max_texture_quality", "People texture limit", "Highest texture quality of people.", 0x57c, Kind::I32, QUALITY, When::Now),
    untested("ped_prop_max_texture_quality", "People props texture limit", "Highest texture quality of people's props.", 0x580, Kind::I32, QUALITY, When::Start("read once at boot")),
    untested("pom_quality", "Parallax occlusion quality", "Quality of parallax occlusion mapping.", 0x584, Kind::I32, QUALITY, When::Now),
    untested("rt_directional_shadows", "Ray-traced sun shadows", "Ray-traced shadows of the sun.", 0x588, Kind::I32, QUALITY, When::Reset),
    untested("rt_local_shadows", "Ray-traced local shadows", "Ray-traced shadows of local lights.", 0x58c, Kind::I32, QUALITY, When::Reset),
    untested("rt_lod_light_shadows", "Ray-traced distant lights", "Ray-traced shadows of distant lights.", 0x590, Kind::Bool, SWITCH, When::Reset),
    untested("rt_dynamic_shadows", "Ray-traced moving shadows", "Ray-traced shadows of moving objects.", 0x591, Kind::Bool, SWITCH, When::Reset),
    untested("shadow_alpha_shadow_quality", "See-through shadow quality", "Resolution of shadows of see-through surfaces (low 1/4, medium 1/2, high full, ultra 1/2).", 0x59c, Kind::I32, QUALITY, When::Reset),
    untested("shadow_alpha_tinted_shadows", "Tinted see-through shadows", "Tinted shadows of see-through surfaces.", 0x5a0, Kind::Bool, SWITCH, When::Now),
    untested("shadow_grass_shadows", "Grass shadows", "Quality of grass shadows.", 0x5a4, Kind::I32, QUALITY, When::Now),
    untested("shadow_long_shadows", "Long shadows", "Long shadows.", 0x5a8, Kind::Bool, SWITCH, When::Now),
    untested("shadow_particle_shadows", "Particle shadows", "Shadows of particles.", 0x5a9, Kind::Bool, SWITCH, When::Now),
    untested("shadow_soft_shadows", "Soft shadows", "Soft shadows.", 0x5ac, Kind::I32, QUALITY, When::Reset),
    untested("sharpen_enabled", "Title sharpening", "Enables the title's own sharpening pass.", 0x5b0, Kind::Bool, SWITCH, When::Now),
    untested("sharpen_intensity", "Sharpening strength (adv.)", "A second sharpening strength, of the advanced part; no reader of it was found.", 0x5b4, Kind::F32, &[c("0", 0.0), c("0.25", 0.25), c("0.5", 0.5), c("0.75", 0.75), c("1", 1.0), c("1.25", 1.25), c("1.5", 1.5), c("2", 2.0)], When::Now),
    untested("ssro_sample_count", "Screen-space samples", "Samples of the screen-space reflection and occlusion.", 0x5b8, Kind::I32, &[c("1", 1.0), c("2", 2.0), c("4", 4.0), c("8", 8.0)], When::Now),
    untested("terrain_quality", "Terrain quality", "Quality of terrain geometry and detail.", 0x5bc, Kind::I32, &[c("low", 0.0), c("medium", 1.0), c("high", 2.0)], When::Reset),
    untested("transfer_queues_enabled", "Transfer queues", "Lets the title use its transfer queues.", 0x5c4, Kind::Bool, SWITCH, When::Now),
    untested("tree_quality", "Tree quality", "Quality of trees.", 0x5c8, Kind::I32, QUALITY, When::Now),
    untested("tree_tessellation_enabled", "Tree tessellation", "Tessellation of trees.", 0x5cc, Kind::Bool, SWITCH, When::Now),
    untested("imposter_quality", "Imposter quality", "Quality of imposters (flat stand-ins for distant objects).", 0x5d0, Kind::I32, QUALITY, When::Now),
    untested("vehicle_lod_bias", "Vehicle detail bias", "Detail bias of vehicles.", 0x5d4, Kind::F32, &[c("-1", -1.0), c("-0.5", -0.5), c("0", 0.0), c("0.5", 0.5), c("1", 1.0)], When::Now),
    untested("vehicle_max_texture_quality", "Vehicle texture limit", "Highest texture quality of vehicles.", 0x5d8, Kind::I32, QUALITY, When::Start("read once at boot")),
    untested("vehicle_hd_count", "High-detail vehicles", "Vehicles in high detail at once.", 0x5dc, Kind::I32, &[c("0", 0.0), c("1", 1.0), c("2", 2.0), c("3", 3.0), c("4", 4.0), c("6", 6.0), c("8", 8.0)], When::Start("read once at boot")),
    untested("volumetrics_lighting_quality", "Volumetric lighting quality", "Quality of the lighting of volumetric effects.", 0x5e0, Kind::I32, QUALITY, When::Reset),
    // volumetricsRaymarchQuality (title default: medium): traced in build 1.0.2.1
    // (zeldapkmn/larp-RT f42667c); selects a distinct ray-march tier per level at frame reset.
    untested("volumetrics_raymarch_quality", "Volumetric ray-march quality", "Quality of the ray marching of volumetric effects.", 0x5e4, Kind::I32, QUALITY, When::Reset),
    untested("volumetrics_raymarch_resolution_unclamped", "Volumetric full resolution", "Ray marching of volumetric effects at an unclamped resolution.", 0x5e8, Kind::Bool, SWITCH, When::Reset),
    untested("water_lighting_quality", "Water lighting quality", "Quality of the lighting of water.", 0x5ec, Kind::I32, QUALITY, When::Reset),
    untested("water_reflection_res_x", "Water reflection width", "Width of the water reflection.", 0x5f0, Kind::I32, &[c("256", 256.0), c("512", 512.0), c("1024", 1024.0), c("2048", 2048.0)], When::Reset),
    untested("water_reflection_res_y", "Water reflection height", "Height of the water reflection.", 0x5f4, Kind::I32, &[c("128", 128.0), c("256", 256.0), c("512", 512.0), c("1024", 1024.0)], When::Reset),
    untested("water_reflection_ssr", "Water screen-space reflection", "Screen-space reflections on water.", 0x5f8, Kind::Bool, SWITCH, When::Now),
    untested("water_simulation_quality", "Water simulation quality", "Quality of the water simulation.", 0x604, Kind::I32, QUALITY, When::Reset),
    untested("water_surface_wave_sim_quality", "Water wave simulation", "Quality of the water surface wave simulation.", 0x608, Kind::I32, QUALITY, When::Reset),
    untested("water_tessellation_quality", "Water tessellation", "Tessellation of water.", 0x60c, Kind::I32, QUALITY, When::Reset),
    untested("weapon_max_texture_quality", "Weapon texture limit", "Highest texture quality of weapons.", 0x610, Kind::I32, QUALITY, When::Now),
    untested("world_height_shadow_quality", "Height-map shadow quality", "Quality of the world height-map shadows (clamped to 0..1).", 0x614, Kind::F32, &[c("0", 0.0), c("0.25", 0.25), c("0.5", 0.5), c("0.75", 0.75), c("1", 1.0)], When::Now),
    untested("map_msaa", "Map multisampling", "Multisampling of the map.", 0x618, Kind::Bool, SWITCH, When::Now),
    untested("vrs_enabled", "Variable-rate shading", "Variable-rate shading.", 0x619, Kind::Bool, SWITCH, When::Start("read once at boot")),
    untested("timecycle_quality", "Time-of-day quality", "Quality of the time-of-day effects.", 0x61c, Kind::I32, QUALITY, When::Now),
    untested("manual_mip_bias", "Texture level bias", "Texture level bias added by hand (below 0 sharper, above 0 blurrier).", 0x620, Kind::F32, &[c("-2", -2.0), c("-1", -1.0), c("-0.5", -0.5), c("0", 0.0), c("0.5", 0.5), c("1", 1.0)], When::Start("applied when the upscaler pass context is built")),
    untested("ai_timeslicing", "AI time-slicing", "AI update time-slicing budget (`off` disables time-slicing at higher CPU cost).", 0x694, Kind::I32, &[c("low", 0.0), c("medium", 1.0), c("high", 2.0), c("off", 3.0)], When::Now),
    untested("physics_quality", "Physics quality", "Physics solver and substep LOD tier.", 0x6e8, Kind::I32, &[c("low", 0.0), c("high", 1.0)], When::Now),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anr_and_xess_are_named_generators_and_the_defaults_stay() {
        let generator = SETTINGS.iter().find(|s| s.key == "frame_generator").unwrap();
        let values: Vec<_> = generator.choices.iter().map(|c| (c.text, c.value)).collect();
        assert_eq!(values, [("dlss", 1.0), ("fsr", 2.0), ("anr", 3.0), ("xess", 4.0)]);
        assert_eq!(Target::FrameGenerator.layer_default(), Some("DLSS where the card has it, else FSR"));
        assert_eq!(Target::FrameGeneration.layer_default(), Some("off"));
    }

    fn setting(key: &str) -> &'static Setting {
        SETTINGS.iter().find(|s| s.key == key).unwrap()
    }

    fn offered_texts(key: &str, host: Option<u32>, show_all: bool) -> Vec<&'static str> {
        let s = setting(key);
        (0..s.choices.len()).filter(|&i| s.choice_offered(i, host, show_all).is_ok()).map(|i| s.choices[i].text).collect()
    }

    const NVIDIA: Option<u32> = Some(0x10DE);
    const AMD: Option<u32> = Some(0x1002);
    const INTEL: Option<u32> = Some(0x8086);

    #[test]
    fn nvidia_only_features_are_offered_on_nvidia_cards_alone_unless_all_are_shown() {
        for (host, show_all, upscalers, generators, reflex) in [
            (NVIDIA, false, vec!["off", "dlss", "fsr", "xess"], vec!["dlss", "fsr", "anr", "xess"], true),
            (AMD, false, vec!["off", "fsr", "xess"], vec!["fsr", "anr", "xess"], false),
            (INTEL, false, vec!["off", "fsr", "xess"], vec!["fsr", "anr", "xess"], false),
            (Some(0x1414), false, vec!["off", "fsr", "xess"], vec!["fsr", "anr", "xess"], false),
            (NVIDIA, true, vec!["off", "dlss", "fsr", "xess"], vec!["dlss", "fsr", "anr", "xess"], true),
            (AMD, true, vec!["off", "dlss", "fsr", "xess"], vec!["dlss", "fsr", "anr", "xess"], true),
            (INTEL, true, vec!["off", "dlss", "fsr", "xess"], vec!["dlss", "fsr", "anr", "xess"], true),
            // No device made yet: nothing held back.
            (None, false, vec!["off", "dlss", "fsr", "xess"], vec!["dlss", "fsr", "anr", "xess"], true),
        ] {
            let at = format!("{host:x?} show_all={show_all}");
            assert_eq!(offered_texts("upscaler", host, show_all), upscalers, "{at}");
            assert_eq!(offered_texts("frame_generator", host, show_all), generators, "{at}");
            assert_eq!(setting("reflex").offered(host, show_all).is_ok(), reflex, "{at}");
            assert_eq!(setting("ray_reconstruction").offered(host, show_all).is_ok(), reflex, "{at}");
            // Whole options of no maker's stay on every card.
            assert!(setting("frame_generation").offered(host, show_all).is_ok(), "{at}");
        }
        assert_eq!(setting("reflex").offered(AMD, false), Err("NVIDIA cards only".to_owned()));
        assert_eq!(
            setting("upscaler").choice_offered(1, INTEL, false),
            Err("NVIDIA cards only".to_owned())
        );
        // Every choice of Reflex goes with the option.
        assert!(setting("reflex").choice_offered(0, AMD, false).is_err());
    }

    #[test]
    fn vendors_by_pci_id_and_one_makers_lock() {
        assert_eq!(Vendor::of_pci(0x10DE), Some(Vendor::Nvidia));
        assert_eq!(Vendor::of_pci(0x1002), Some(Vendor::Amd));
        assert_eq!(Vendor::of_pci(0x8086), Some(Vendor::Intel));
        assert_eq!(Vendor::of_pci(0x1414), None, "Microsoft's software adapter");
        assert_eq!(offered_on(Some(Vendor::Amd), AMD, false), Ok(()));
        assert_eq!(offered_on(Some(Vendor::Amd), NVIDIA, false), Err("AMD cards only".to_owned()));
        assert_eq!(offered_on(Some(Vendor::Intel), INTEL, false), Ok(()));
        assert_eq!(offered_on(Some(Vendor::Intel), AMD, true), Ok(()));
        assert_eq!(offered_on(None, AMD, false), Ok(()));
        assert_eq!(Target::Upscaler.layer_default_on(false), Some("FSR"));
        assert_eq!(Target::FrameGenerator.layer_default_on(true), Target::FrameGenerator.layer_default());
        assert_eq!(Target::Reflex.layer_default_on(false), Some("on"));
    }

    #[test]
    fn first_person_is_live_and_opt_in() {
        let fp = setting("first_person");
        assert_eq!(fp.target, Target::FirstPerson);
        assert_eq!(fp.target.layer_default(), Some("off"));
        assert!(!fp.target.in_block());
        assert_eq!(fp.when, When::Now);
        assert_eq!(fp.page, Page::Picture);
        assert_eq!(fp.env, Some("LARP_FIRST_PERSON"));
        assert_eq!(fp.choices.iter().map(|c| (c.text, c.value)).collect::<Vec<_>>(), [("off", 0.), ("on", 1.)]);
    }

    #[test]
    fn map_unzoom_is_live_and_defaults_to_double() {
        let s = setting("map_unzoom");
        assert_eq!(s.target, Target::MapUnzoom);
        assert_eq!(s.target.layer_default(), Some("2x"));
        assert!(!s.target.in_block());
        assert!(!s.target.default_is_a_mode());
        assert_eq!(s.target.only(), None);
        assert_eq!(s.when, When::Now);
        assert_eq!(s.page, Page::Picture);
        assert_eq!(s.env, Some("LARP_MAP_UNZOOM"));
        assert_eq!(s.choices.iter().map(|c| c.value).collect::<Vec<_>>(), [1., 1.5, 2., 2.5, 3., 4.]);
        for choice in s.choices {
            assert_eq!(parse_map_unzoom(choice.text), Some(choice.value));
        }
        for (text, value) in [("off", 1.), ("STOCK", 1.), ("1", 1.), ("default", 2.), (" 3.25X ", 3.25), ("5.5", 5.5), ("6x", 6.)] {
            assert_eq!(parse_map_unzoom(text), Some(value), "{text}");
        }
        for text in ["", "x", "2xx", "NaN", "inf", "-inf", "0.99", "6.01x", "on"] {
            assert_eq!(parse_map_unzoom(text), None, "{text}");
        }
    }

    #[test]
    fn map_zoom_floor_is_bounded_and_preserves_stock_bits() {
        assert_eq!(effective_min_zoom(0.1, DEFAULT_MAP_UNZOOM, false), 0.05);
        assert_eq!(effective_min_zoom(0.1, 4., false), 0.025);
        assert_eq!(effective_min_zoom(0.1, 9., false), 0.1 / 6.);
        assert_eq!(effective_min_zoom(0.01, 4., false), 0.005);
        assert_eq!(effective_min_zoom(0.003, 2., false), 0.003);
        for floor in [0.1, 0., -0., -1., f32::from_bits(0x7fc01234), f32::INFINITY, f32::NEG_INFINITY] {
            assert_eq!(effective_min_zoom(floor, 1., false).to_bits(), floor.to_bits());
            assert_eq!(effective_min_zoom(floor, 4., true).to_bits(), floor.to_bits());
            if !floor.is_finite() || floor <= 0. {
                assert_eq!(effective_min_zoom(floor, 2., false).to_bits(), floor.to_bits());
            }
        }
        for factor in [-1., 0., 0.5, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            assert_eq!(effective_min_zoom(0.1, factor, false), 0.1);
        }
    }

    #[test]
    fn heat_haze_is_live_and_defaults_to_on() {
        let s = setting("heat_haze");
        assert_eq!(s.target, Target::HeatHaze);
        assert_eq!(s.target.layer_default(), Some("on"));
        assert!(!s.target.in_block());
        assert!(!s.target.default_is_a_mode());
        assert_eq!(s.target.only(), None);
        assert_eq!(s.when, When::Now);
        assert_eq!(s.page, Page::Picture);
        assert_eq!(s.env, Some("LARP_HEAT_HAZE"));
        let modes: Vec<_> = s.choices.iter().map(|c| (c.text, c.value)).collect();
        assert_eq!(modes, [("on", 0.0), ("off", 1.0), ("enhanced", 2.0)]);
    }

    #[test]
    fn reflection_stability_defaults_on_for_every_vendor_at_startup() {
        let s = setting("reflection_stability");
        assert_eq!(s.target, Target::ReflectionStability);
        assert_eq!(s.target.layer_default(), Some("on"));
        assert!(!s.target.in_block());
        assert!(matches!(s.when, When::Start(_)));
        assert_eq!(s.page, Page::Picture);
        for host in [AMD, NVIDIA, INTEL, None] {
            assert!(s.offered(host, false).is_ok());
            assert_eq!(offered_texts(s.key, host, false), ["off", "on"]);
        }
    }

    #[test]
    fn fsr3_tuning_is_a_live_option_of_the_layers_off_by_default() {
        let tuning = setting("fsr3_tuning");
        let values: Vec<_> = tuning.choices.iter().map(|c| (c.text, c.value)).collect();
        assert_eq!(values, [("off", 0.0), ("stability", 1.0), ("motion", 2.0)]);
        assert_eq!(tuning.target, Target::Fsr3Tuning);
        assert_eq!(tuning.when, When::Now);
        assert_eq!(tuning.page, Page::Picture);
        assert_eq!(tuning.env, Some("LARP_FSR3_TUNING"));
        assert_eq!(Target::Fsr3Tuning.layer_default(), Some("off"));
        assert!(!Target::Fsr3Tuning.in_block());
        // Any card's: FSR 3.1 runs on all of them.
        for host in [NVIDIA, AMD, INTEL, None] {
            assert!(tuning.offered(host, false).is_ok(), "{host:x?}");
        }
        // Beside the upscaler's other options, after its sharpening.
        let keys: Vec<_> = SETTINGS.iter().map(|s| s.key).collect();
        let at = keys.iter().position(|k| *k == "fsr3_tuning").unwrap();
        assert_eq!(keys[at - 1], "upscaler_sharpening");
        assert_eq!(keys[at + 1], "frame_generation");
    }

    #[test]
    fn xess_is_a_named_upscaler_and_the_default_stays() {
        let upscaler = SETTINGS.iter().find(|s| s.key == "upscaler").unwrap();
        let values: Vec<_> = upscaler.choices.iter().map(|c| (c.text, c.value)).collect();
        assert_eq!(values, [("off", 0.0), ("dlss", 1.0), ("fsr", 2.0), ("xess", 3.0)]);
        assert_eq!(Target::Upscaler.layer_default(), Some("DLSS where the card has it, else FSR"));
    }

    #[test]
    fn parse_and_validate_output_sizes() {
        assert_eq!(parse_output_size("3440x1440"), Some((3440, 1440)));
        assert_eq!(parse_output_size(" 2560X1080 "), Some((2560, 1080)));
        assert_eq!(parse_output_size("3840x1600"), Some((3840, 1600)));
        assert_eq!(parse_output_size("3840x2160"), Some((3840, 2160)));
        assert_eq!(parse_output_size("1440x1080"), Some((1440, 1080)));
        assert_eq!(parse_output_size("3840x1080"), Some((3840, 1080)));
        assert_eq!(parse_output_size("4096x1152"), Some((4096, 1152)));
        assert_eq!(parse_output_size("640x360"), Some((640, 360)));
        // Rejects odd dimensions, >4096 width, >4K total pixels, below minimum,
        // and extreme aspects outside 4:3..=32:9.
        assert_eq!(parse_output_size("3441x1440"), None);
        assert_eq!(parse_output_size("5120x1440"), None);
        assert_eq!(parse_output_size("4096x2160"), None);
        assert_eq!(parse_output_size("640x2160"), None);
        assert_eq!(parse_output_size("4096x720"), None);
        assert_eq!(parse_output_size("320x240"), None);
        assert_eq!(parse_output_size("auto"), None);
    }

    #[test]
    fn ui_overlay_sizes_preserve_aspect_and_4k_proportions() {
        // On at 4K too: the title then hands its HUD over as a plane of its
        // own, which frame generation keeps out of what it interpolates.
        assert_eq!(ui_overlay_size(3840, 2160), Some((3840, 2160)));
        assert_eq!(ui_overlay_size(0, 2160), None);
        assert_eq!(ui_overlay_size(2560, 1440), Some((3840, 2160)));
        assert_eq!(ui_overlay_size(1920, 1080), Some((3840, 2160)));
        assert_eq!(ui_overlay_size(1664, 936), Some((3840, 2160)));
        assert_eq!(ui_overlay_size(1280, 720), Some((3840, 2160)));
        assert_eq!(ui_overlay_size(3440, 1440), Some((5160, 2160)));
        assert_eq!(ui_overlay_size(2560, 1080), Some((5120, 2160)));
        assert_eq!(ui_overlay_size(3840, 1600), Some((5184, 2160)));
        assert_eq!(ui_overlay_size(2560, 1600), Some((3840, 2400)));
        assert_eq!(ui_overlay_size(1440, 1080), Some((3840, 2880)));
        assert_eq!(ui_overlay_size(3840, 1080), Some((7680, 2160)));
        // Out-of-range saved title sizes fall back to the stock 4K overlay policy.
        assert_eq!(ui_overlay_size(640, 2160), Some((3840, 2160)));
        assert_eq!(ui_overlay_size(4096, 720), Some((3840, 2160)));
        assert_eq!(ui_overlay_size(4096, 2160), Some((3840, 2160)));
        // Every accepted aspect boundary keeps output + UI overlay well within
        // the 512 MiB back-buffer pool cap (20 B/px + 16 MiB).
        for &(w, h) in &[(4096, 1152), (3840, 1080), (2880, 2160), (1440, 1080), (3840, 1600)] {
            assert_eq!(validate_output_size(w, h), Some((w, h)));
            let ui_px = ui_overlay_size(w, h).map_or(0, |(uw, uh)| u64::from(uw) * u64::from(uh));
            let total_bytes = (u64::from(w) * u64::from(h) + ui_px) * 20 + (16 << 20);
            assert!(
                total_bytes <= 0x2000_0000,
                "{w}x{h} pool budget {total_bytes} exceeds 512 MiB"
            );
        }
    }

    #[test]
    fn level_4_is_offered_for_the_ray_tracing_structures_alone() {
        use super::{BVH_QUALITY, Kind, QUALITY, SETTINGS, field};

        assert_eq!(&BVH_QUALITY[..QUALITY.len()], QUALITY);
        assert_eq!(BVH_QUALITY.len(), QUALITY.len() + 1);
        let top = BVH_QUALITY[QUALITY.len()];
        assert_eq!((top.text, top.value), ("ultra+", 4.0));
        for s in SETTINGS.iter() {
            let offered = s.choices.iter().any(|c| c.text == "ultra+");
            assert_eq!(offered, s.key == "bvh_quality", "{}", s.key);
        }
        let bvh = SETTINGS.iter().find(|s| s.key == "bvh_quality").expect("bvh_quality");
        assert_eq!(bvh.choices, BVH_QUALITY);
        assert_eq!(bvh.target, field(0x4f8, Kind::I32));
    }

    #[test]
    fn traced_hidden_quality_fields_are_exposed_and_non_overlapping() {
        for (key, at) in [
            ("ambient_lighting_quality", 0x494),
            ("particle_lighting_quality", 0x578),
            ("volumetrics_raymarch_quality", 0x5e4),
        ] {
            let s = SETTINGS.iter().find(|s| s.key == key).unwrap_or_else(|| panic!("missing {key}"));
            assert_eq!(s.page, Page::Untested, "{key}");
            assert_eq!(s.target, field(at, Kind::I32), "{key}");
            assert_eq!(s.when, When::Reset, "{key}");
            assert_eq!(
                s.choices.iter().map(|c| (c.text, c.value)).collect::<Vec<_>>(),
                [("low", 0.0), ("medium", 1.0), ("high", 2.0), ("ultra", 3.0)],
                "{key}",
            );
        }

        // Verify unique keys and non-overlapping byte spans across all field targets.
        let mut keys = std::collections::HashSet::new();
        let mut spans: Vec<(usize, usize, &str)> = Vec::new();
        for s in SETTINGS {
            assert!(keys.insert(s.key), "duplicate setting key {}", s.key);
            match s.target {
                Target::Field { at, kind } => {
                    let len = match kind {
                        Kind::Bool => 1,
                        Kind::U32 | Kind::I32 | Kind::F32 => 4,
                    };
                    spans.push((at, at + len, s.key));
                }
                Target::OutputSize { width_at, height_at } => {
                    spans.push((width_at, width_at + 4, s.key));
                    spans.push((height_at, height_at + 4, s.key));
                }
                _ => {}
            }
        }
        spans.sort_by_key(|&(start, _, _)| start);
        for pair in spans.windows(2) {
            let (s0, e0, k0) = pair[0];
            let (s1, _, k1) = pair[1];
            assert!(e0 <= s1, "field overlap: {k0} [{s0:#x}..{e0:#x}) overlaps {k1} at {s1:#x}");
        }
        assert_eq!(SETTINGS.iter().filter(|s| s.page == Page::Untested).count(), 89);
        for &(start, end, key) in &spans {
            assert!(end <= BLOCK_SIZE, "{key} [{start:#x}..{end:#x}) exceeds BLOCK_SIZE {BLOCK_SIZE:#x}");
        }
    }

    #[test]
    fn extra_reset_fields_match_settings_and_detect_each_change() {
        assert_eq!(EXTRA_RESET_FIELDS.len(), 12);
        for &(block_off, kind) in EXTRA_RESET_FIELDS {
            assert!(block_off >= SYSTEM_PART_OFFSET);
            let len = match kind {
                Kind::Bool => 1,
                Kind::U32 | Kind::I32 | Kind::F32 => 4,
            };
            assert!(block_off + len <= BLOCK_SIZE);
            let s = SETTINGS
                .iter()
                .find(|s| s.target == field(block_off, kind))
                .unwrap_or_else(|| panic!("missing setting for EXTRA_RESET_FIELDS {block_off:#x}"));
            assert_eq!(s.when, When::Reset, "{}", s.key);
            assert!(needs_compare_restart_hook(s.target), "{}", s.key);

            let cur = vec![0u8; SYSTEM_PART_SIZE];
            let mut new = cur.clone();
            assert!(!extra_reset_sys_bytes_differ(&cur, &new));
            new[block_off - SYSTEM_PART_OFFSET] = 1;
            assert!(extra_reset_sys_bytes_differ(&cur, &new), "{}", s.key);
            if kind == Kind::Bool {
                let mut cur_nz = cur.clone();
                cur_nz[block_off - SYSTEM_PART_OFFSET] = 2;
                assert!(!extra_reset_sys_bytes_differ(&cur_nz, &new), "canonical bool {}", s.key);
            }
        }
        // Unrelated system offsets must not falsely trigger a reset.
        let cur = vec![0u8; SYSTEM_PART_SIZE];
        let mut unrelated = cur.clone();
        unrelated[0x4B0 - SYSTEM_PART_OFFSET] = 3; // hair_quality is natively compared
        assert!(!extra_reset_sys_bytes_differ(&cur, &unrelated));
        assert!(!extra_reset_sys_bytes_differ(&cur[..16], &unrelated[..16]));

        // Pointer API must only read the twelve verified fields even when surrounding
        // padding bytes are uninitialized.
        let mut raw_a = [std::mem::MaybeUninit::<u8>::uninit(); SYSTEM_PART_SIZE];
        let mut raw_b = [std::mem::MaybeUninit::<u8>::uninit(); SYSTEM_PART_SIZE];
        for &(block_off, kind) in EXTRA_RESET_FIELDS {
            let sys_off = block_off - SYSTEM_PART_OFFSET;
            let len = if kind == Kind::Bool { 1 } else { 4 };
            for i in 0..len {
                raw_a[sys_off + i].write(0);
                raw_b[sys_off + i].write(0);
            }
        }
        // SAFETY: all twelve verified fields in both buffers are initialized.
        assert!(!unsafe {
            extra_reset_fields_differ(raw_a.as_ptr().cast::<u8>(), raw_b.as_ptr().cast::<u8>())
        });
        raw_b[0x4F8 - SYSTEM_PART_OFFSET].write(4);
        // SAFETY: same as above.
        assert!(unsafe {
            extra_reset_fields_differ(raw_a.as_ptr().cast::<u8>(), raw_b.as_ptr().cast::<u8>())
        });
    }

    #[test]
    fn quality_caps_and_new_live_settings_match_verified_ranges() {
        // OOB-risk quality tables must never expose >= 4, and bvh_quality must never expose >= 5.
        for key in ["ambient_lighting_quality", "particle_quality", "particle_lighting_quality"] {
            let s = setting(key);
            assert!(s.choices.iter().all(|c| c.value <= 3.0), "{key} must stay <= 3");
        }
        assert!(setting("bvh_quality").choices.iter().all(|c| c.value <= 4.0));
        assert_eq!(setting("terrain_quality").choices.iter().map(|c| c.value).collect::<Vec<_>>(), [0.0, 1.0, 2.0]);
        assert_eq!(setting("hair_quality").when, When::Reset);
        assert_eq!(setting("terrain_quality").when, When::Reset);
        assert_eq!(setting("sharpen_enabled").when, When::Now);
        assert_eq!(setting("ai_timeslicing").when, When::Now);
        assert_eq!(setting("physics_quality").when, When::Now);

        // Boot-only fields must stay When::Start.
        for key in [
            "ped_prop_max_texture_quality",
            "vehicle_max_texture_quality",
            "vehicle_hd_count",
            "vrs_enabled",
            "manual_mip_bias",
        ] {
            assert!(matches!(setting(key).when, When::Start(_)), "{key}");
        }

        // Clamped [0..=1] shadow quality floats.
        for key in ["directional_screen_space_shadow_quality", "world_height_shadow_quality"] {
            let vals: Vec<_> = setting(key).choices.iter().map(|c| c.value).collect();
            assert_eq!(vals, [0.0, 0.25, 0.5, 0.75, 1.0], "{key}");
        }

        // Native scaling_mode now includes SSAA 11..=15.
        let scales: Vec<_> = setting("scaling_mode").choices.iter().map(|c| (c.text, c.value)).collect();
        assert_eq!(scales.len(), 16);
        assert_eq!(&scales[11..], [("5/4", 11.0), ("3/2", 12.0), ("7/4", 13.0), ("2/1", 14.0), ("5/2", 15.0)]);
    }

    #[test]
    fn rt_reflection_resolution_is_opt_in_reset_and_upscaler_mode_default_is_resolution_aware() {
        let rt = setting("rt_reflection_resolution");
        assert_eq!(rt.target, Target::RtReflectionResolution);
        assert_eq!(rt.target.layer_default(), Some("title"));
        assert!(!rt.target.in_block());
        assert!(!rt.target.default_is_a_mode());
        assert_eq!(rt.target.only(), None);
        assert_eq!(rt.when, When::Reset);
        assert_eq!(rt.page, Page::Picture);
        assert_eq!(rt.env, Some("LARP_RT_REFLECTION_RESOLUTION"));
        let choices: Vec<_> = rt.choices.iter().map(|c| (c.text, c.value)).collect();
        assert_eq!(choices, [("title", 0.0), ("full", 1.0), ("half", 2.0)]);

        assert_eq!(Target::UpscalerScale.layer_default(), Some("quality below 4K, performance at 4K"));
    }
}
