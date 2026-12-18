//! DLSS Ray Reconstruction (`NVSDK_NGX_Feature_SuperSamplingDenoising = 13`) in place of
//! DLSS Super Resolution when `LARP_RR=on`/`1`/`nohit` or `settings.ini` enables
//! `ray_reconstruction`. Where it cannot run for a frame, DLSS Super Resolution upscales
//! that frame as before ([`crate::dlss`]).
//!
//! Adapted from `808squigg/Fidelity` (`048cf7d7`, GPL-3.0-or-later) and integrated with
//! VIcious's F10 settings, NGX preset selection, and Wave 4 `LARP_RR_BYPASS` support.
//!
//! Ray Reconstruction guides come from the title's own G-buffer ([`gbuffer`], six targets
//! and depth of view formats 29/28/28/28/34/28), strictly matched to the dispatch's own
//! motion vectors and depth (or their memory aliases) in the current render frame:
//! - target 0: sRGB diffuse albedo;
//! - target 1: smoothness in red, 24-bit 12:12 octahedral world normal in green/blue/alpha;
//! - target 2: specular reflectance stored as `sqrt(1 - sqrt(1 - F0))`.
//!
//! [`convert`] generates linear diffuse albedo, specular albedo ([`SpecularAlbedo`]),
//! world normals with linear roughness in alpha, specular hit distance ([`hit`], using
//! `WriteBufferImmediate` GPU freshness markers) with NVIDIA-spec sky values, and optional
//! responsivity mask (`LARP_RR_RESPONSIVITY=on`).
//!
//! While Ray Reconstruction takes frames, [`raw`] signals the title's reflection spatial
//! filters (`63381c3250b287fa`, `ff6fdf23ce0b9048`) and — when full-resolution direct
//! reflections are active (`reflections_per_pixel`) — the opaque temporal resolve
//! (`71883e40620a567a`) via unused user-data dword 6 so pixels with a traced ray keep
//! their own ray without double-denoising.

mod alignment;
pub(crate) mod convert;
pub(crate) mod gbuffer;
pub(crate) mod hit;
pub(crate) mod raw;

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering::*};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::ID3D12Resource;

use crate::host::HostList;
use crate::object::This;

/// What `LARP_RR` / `ray_reconstruction` asks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Super Resolution, as without the switch.
    Off,
    /// Ray Reconstruction with every guide.
    On,
    /// Ray Reconstruction without the specular hit distance (diagnostic).
    NoHit,
}

/// `LARP_RR`'s value: unset or blank is [`Mode::Off`]; anything else not
/// known is refused (the caller says so and keeps it off).
fn parse_mode(value: Option<&str>) -> Result<Mode, String> {
    match value.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
        None | Some("" | "off" | "0" | "false") => Ok(Mode::Off),
        Some("on" | "1" | "true") => Ok(Mode::On),
        Some("nohit") => Ok(Mode::NoHit),
        Some(other) => Err(other.to_owned()),
    }
}

fn env_mode() -> Mode {
    static MODE: OnceLock<Mode> = OnceLock::new();
    *MODE.get_or_init(|| {
        parse_mode(std::env::var("LARP_RR").ok().as_deref()).unwrap_or_else(|v| {
            tracing::warn!("LARP_RR=\"{v}\" is not off, on or nohit: Ray Reconstruction stays off");
            Mode::Off
        })
    })
}

fn env_flag(name: &str) -> Option<bool> {
    let v = std::env::var(name).ok()?;
    let t = v.trim();
    if t.eq_ignore_ascii_case("1") || t.eq_ignore_ascii_case("on") || t.eq_ignore_ascii_case("true") {
        Some(true)
    } else if t.eq_ignore_ascii_case("0") || t.eq_ignore_ascii_case("off") || t.eq_ignore_ascii_case("false") {
        Some(false)
    } else {
        None
    }
}

/// Override from `settings.rs`: 0 = unset (use `LARP_RR`), 1 = off, 2 = on.
static ASKED_OVERRIDE: AtomicU8 = AtomicU8::new(0);

/// Sets or clears the live settings override for Ray Reconstruction (`settings.rs`).
pub fn ask(on: Option<bool>) {
    let code = match on {
        None => 0,
        Some(false) => 1,
        Some(true) => 2,
    };
    ASKED_OVERRIDE.store(code, Relaxed);
    if mode() == Mode::Off {
        raw::upscaled(false);
        disarm_bypass();
        release_guides();
    }
}

fn resolve_mode(override_code: u8, env: Mode) -> Mode {
    match override_code {
        1 => Mode::Off,
        2 => match env {
            Mode::NoHit => Mode::NoHit,
            Mode::Off | Mode::On => Mode::On,
        },
        _ => env,
    }
}

/// Effective Ray Reconstruction mode (`settings.ini` / F10 override, else `LARP_RR`).
pub fn mode() -> Mode {
    resolve_mode(ASKED_OVERRIDE.load(Relaxed), env_mode())
}

pub fn asked() -> bool {
    mode() != Mode::Off
}

/// The specular albedo guide (`LARP_RR_SPECULAR`). NVIDIA's guide asks for
/// "the average specular reflectivity given a view direction" (3.4.2), not
/// the material's reflectance at normal incidence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpecularAlbedo {
    /// NVIDIA's reference, `EnvBRDFApprox2(F0, roughness^2, NdotV)` (DLSS-RR
    /// guide, appendix): the default.
    Nvidia,
    /// Karis's `EnvBRDFApprox(F0, roughness, NdotV)` (the mobile fit).
    EnvBrdf,
    /// The material's F0 as it is.
    F0,
}

impl SpecularAlbedo {
    /// Its number in the guide pass's flags ([`convert`]).
    pub(crate) fn code(self) -> u32 {
        match self {
            SpecularAlbedo::F0 => 0,
            SpecularAlbedo::EnvBrdf => 1,
            SpecularAlbedo::Nvidia => 2,
        }
    }

    fn name(self) -> &'static str {
        match self {
            SpecularAlbedo::Nvidia => "nvidia",
            SpecularAlbedo::EnvBrdf => "envbrdf",
            SpecularAlbedo::F0 => "f0",
        }
    }
}

fn parse_specular(value: Option<&str>) -> Result<SpecularAlbedo, String> {
    match value.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
        None | Some("" | "nvidia") => Ok(SpecularAlbedo::Nvidia),
        Some("envbrdf") => Ok(SpecularAlbedo::EnvBrdf),
        Some("f0") => Ok(SpecularAlbedo::F0),
        Some(other) => Err(other.to_owned()),
    }
}

/// `LARP_RR_SPECULAR`, read once.
pub(crate) fn specular() -> SpecularAlbedo {
    static SPECULAR: OnceLock<SpecularAlbedo> = OnceLock::new();
    *SPECULAR.get_or_init(|| {
        parse_specular(std::env::var("LARP_RR_SPECULAR").ok().as_deref()).unwrap_or_else(|v| {
            tracing::warn!("LARP_RR_SPECULAR=\"{v}\" is not nvidia, envbrdf or f0: nvidia is used");
            SpecularAlbedo::Nvidia
        })
    })
}

/// `LARP_RR_RESPONSIVITY`'s value: on or off (unset, blank: off).
fn parse_responsivity(value: Option<&str>) -> Result<bool, String> {
    match value.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
        None | Some("" | "off" | "0" | "false") => Ok(false),
        Some("on" | "1" | "true") => Ok(true),
        Some(other) => Err(other.to_owned()),
    }
}

/// `LARP_RR_RESPONSIVITY`, read once: whether the guide pass's
/// responsivity mask is handed to Ray Reconstruction (`convert.hlsl`).
pub(crate) fn responsivity() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        parse_responsivity(std::env::var("LARP_RR_RESPONSIVITY").ok().as_deref()).unwrap_or_else(|v| {
            tracing::warn!("LARP_RR_RESPONSIVITY=\"{v}\" is not off or on: off");
            false
        })
    })
}

/// NGX Ray Reconstruction render preset (`LARP_RR_PRESET`, default Preset F = 6).
pub(crate) fn preset() -> u32 {
    static PRESET: OnceLock<u32> = OnceLock::new();
    *PRESET.get_or_init(|| {
        let raw = std::env::var("LARP_RR_PRESET").unwrap_or_default();
        match raw.trim().to_ascii_lowercase().as_str() {
            "default" => 0,
            "a" => 1,
            "b" => 2,
            "c" => 3,
            "d" => 4,
            "e" => 5,
            "f" => 6,
            "g" => 7,
            "j" => 10,
            "k" => 11,
            "l" => 12,
            "m" => 13,
            _ => 6,
        }
    })
}

/// Given up for the run after [`GIVE_UP_AFTER`] refusals in a row.
static GIVEN_UP: AtomicBool = AtomicBool::new(false);
const GIVE_UP_AFTER: u64 = 30;
/// Last upscaler that evaluated a frame: 0 = none, 1 = SR, 2 = RR.
static LAST_TAKEN: AtomicU8 = AtomicU8::new(0);
static CREATION_REFUSED: AtomicBool = AtomicBool::new(false);

/// Whether the upscaler dispatch tries Ray Reconstruction: asked, NGX has
/// RR, not given up on, and DLSS is the active upscaler. Cheap, for the hot
/// paths.
pub(crate) fn watching() -> bool {
    asked() && !GIVEN_UP.load(Relaxed) && crate::dlss::upscaler() == crate::dlss::DLSS && crate::dlss::rr_available()
}

/// Whether draw/compute hooks should capture G-buffer sightings and specular
/// hit-distance copies: [`watching`] and not currently parked on a cached NGX
/// feature-creation refusal for this resolution.
pub(crate) fn capturing() -> bool {
    watching() && !CREATION_REFUSED.load(Relaxed)
}

pub(crate) fn ready() -> bool {
    watching()
}

/// NGX is prepared ([`crate::dlss::prepare`]): `available`, whether it has
/// Ray Reconstruction and its library is there, or why not. The line to
/// print, if Ray Reconstruction is asked for.
pub(crate) fn prepared(available: Result<(), String>) -> Option<String> {
    let mode = mode();
    if mode == Mode::Off {
        return None;
    }
    Some(match available {
        Ok(()) => format!(
            "Ray Reconstruction asked (LARP_RR={}, LARP_RR_SPECULAR={}, LARP_RR_RESPONSIVITY={}): tried at every \
             upscaler dispatch, DLSS Super Resolution where it cannot run; jitter phases at least {MIN_PHASES}",
            if mode == Mode::On { "on" } else { "nohit" },
            specular().name(),
            if responsivity() { "on" } else { "off" },
        ),
        Err(why) => format!("Ray Reconstruction asked (LARP_RR) but not there: {why}; DLSS Super Resolution runs"),
    })
}

/// The jitter phases NVIDIA asks of Ray Reconstruction at least (DLSS-RR
/// guide 3.6: "at least 32").
const MIN_PHASES: i32 = 32;

/// The jitter phases the title is told to use, of the `count` FidelityFX's
/// rule gives (`crate::dlss::query`): at least [`MIN_PHASES`] when Ray
/// Reconstruction is asked and available (Super Resolution takes as many as
/// it is given).
pub(crate) fn jitter_phases(count: i32) -> i32 {
    jitter_phases_when(asked() && crate::dlss::rr_available(), count)
}

fn jitter_phases_when(asked: bool, count: i32) -> i32 {
    if asked { count.max(MIN_PHASES) } else { count }
}

/// Returns `true` when switching between DLSS SR and DLSS RR so NGX resets
/// temporal history cleanly on the transition frame.
pub(crate) fn switching(to_rr: bool) -> bool {
    let want = if to_rr { 2 } else { 1 };
    let prev = LAST_TAKEN.load(Relaxed);
    prev != 0 && prev != want
}

pub(crate) fn took(rr: bool) {
    LAST_TAKEN.store(if rr { 2 } else { 1 }, Relaxed);
}

pub(crate) fn cached_refusal(refused: bool) {
    CREATION_REFUSED.store(refused, Relaxed);
}

// ---------------------------------------------------------------------------
// Wave 4 redundant console denoiser bypass (`LARP_RR_BYPASS` / F10 toggle).

/// Override for `rr_denoiser_bypass`: 0 = unset (use env / default on), 1 = off, 2 = on.
static BYPASS_OVERRIDE: AtomicU8 = AtomicU8::new(0);
static BYPASS_ARMED: AtomicBool = AtomicBool::new(false);
static BYPASS_PSOS_READY: AtomicU32 = AtomicU32::new(0);
static BILATERAL_HOOKED: AtomicBool = AtomicBool::new(false);
static BYPASS_GATE: Mutex<BypassGate> = Mutex::new(BypassGate::new());

#[derive(Clone, Copy, Debug)]
struct BypassGate {
    epoch: u64,
    armed: Option<(u64, u64)>,
}

impl BypassGate {
    const fn new() -> Self {
        Self { epoch: 0, armed: None }
    }

    fn disarm(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        self.armed = None;
    }

    fn arm(&mut self, reset: bool, expected_epoch: u64, now: u64) {
        if !reset && self.epoch == expected_epoch {
            self.armed = Some((now, self.epoch));
        } else {
            self.disarm();
        }
    }

    fn active_at(&self, now: u64) -> bool {
        let Some((frame, epoch)) = self.armed else {
            return false;
        };
        epoch == self.epoch && now >= frame && now.saturating_sub(frame) <= 1
    }
}

pub fn ask_bypass(on: Option<bool>) {
    let code = match on {
        None => 0,
        Some(false) => 1,
        Some(true) => 2,
    };
    BYPASS_OVERRIDE.store(code, Relaxed);
    if !bypass_asked() {
        disarm_bypass();
    }
}

fn env_bypass_flag() -> Option<bool> {
    static ENV: OnceLock<Option<bool>> = OnceLock::new();
    *ENV.get_or_init(|| env_flag("LARP_RR_BYPASS"))
}

pub fn bypass_asked() -> bool {
    match BYPASS_OVERRIDE.load(Relaxed) {
        1 => false,
        2 => true,
        _ => env_bypass_flag().unwrap_or(true),
    }
}

const fn resolve_bypass_pso_load(
    bypass_asked: bool,
    rr_asked: bool,
    dlss_active: bool,
    env_bypass: Option<bool>,
) -> bool {
    bypass_asked && ((rr_asked && dlss_active) || matches!(env_bypass, Some(true)))
}

/// Whether one-tap denoiser bypass compute PSOs (`shaders/replace/rr_bypass/`)
/// should be loaded and compiled at pipeline creation time. Returns `false`
/// with zero filesystem I/O and zero pipeline-cache delta on runs that start
/// without DLSS Ray Reconstruction unless `LARP_RR_BYPASS=1` is explicitly set.
pub(crate) fn bypass_enabled() -> bool {
    resolve_bypass_pso_load(
        bypass_asked(),
        asked(),
        crate::dlss::upscaler() == crate::dlss::DLSS,
        env_bypass_flag(),
    )
}

pub(crate) fn note_bypass_pso_ready() {
    BYPASS_PSOS_READY.fetch_add(1, Relaxed);
}

pub fn note_bilateral_hooked() {
    BILATERAL_HOOKED.store(true, Relaxed);
}

pub(crate) fn bypass_gen() -> u64 {
    if !bypass_asked() {
        return 0;
    }
    BYPASS_GATE.lock().unwrap_or_else(|e| e.into_inner()).epoch
}

pub(crate) fn disarm_bypass() {
    if !BYPASS_ARMED.load(Relaxed) && !bypass_asked() {
        return;
    }
    BYPASS_GATE.lock().unwrap_or_else(|e| e.into_inner()).disarm();
    BYPASS_ARMED.store(false, Release);
}

pub(crate) fn eval_succeeded_frame(reset: bool, expected_gen: u64) {
    if !bypass_asked() {
        disarm_bypass();
        return;
    }
    let now = crate::queue::presented() + 1;
    let mut gate = BYPASS_GATE.lock().unwrap_or_else(|e| e.into_inner());
    gate.arm(reset, expected_gen, now);
    BYPASS_ARMED.store(gate.armed.is_some(), Release);
}

pub fn bypass_active() -> bool {
    if !BYPASS_ARMED.load(Acquire) || !bypass_asked() || !ready() || CREATION_REFUSED.load(Acquire) {
        return false;
    }
    let now = crate::queue::presented() + 1;
    let on = BYPASS_GATE.lock().unwrap_or_else(|e| e.into_inner()).active_at(now);
    if on {
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Relaxed) {
            tracing::info!(
                psos = BYPASS_PSOS_READY.load(Relaxed),
                bilateral_hook = BILATERAL_HOOKED.load(Relaxed),
                "Ray Reconstruction: redundant console denoiser bypass active"
            );
        }
    }
    on
}

pub fn bypass_status() -> String {
    if !bypass_asked() {
        return String::new();
    }
    if !crate::dlss::rr_available() || !ready() {
        return "Idle until DLSS Ray Reconstruction is running.".to_owned();
    }
    if !bypass_active() {
        return "Idle (waiting for steady-state DLSS Ray Reconstruction frame).".to_owned();
    }
    let psos = BYPASS_PSOS_READY.load(Relaxed);
    let bilateral = BILATERAL_HOOKED.load(Relaxed);
    match (psos > 0, bilateral) {
        (true, true) => format!("Active: {psos} one-tap compute PSOs + live opaque bilateral-blur skip."),
        (true, false) => format!("Active: {psos} one-tap compute PSOs (bilateral-blur hook unavailable)."),
        (false, true) => "Bilateral-blur skip active; restart with Ray Reconstruction on to also load one-tap compute PSOs.".to_owned(),
        (false, false) => "Restart with Ray Reconstruction on (and 1M view heap) to load one-tap compute PSOs.".to_owned(),
    }
}

pub fn status() -> String {
    if !crate::dlss::rr_available() {
        return "Unavailable (NGX SuperSamplingDenoising missing; check bin/dlss or bin/streamline for nvngx_dlssd.dll)."
            .to_owned();
    }
    if crate::dlss::upscaler() != crate::dlss::DLSS {
        return "Requires DLSS upscaling.".to_owned();
    }
    if GIVEN_UP.load(Relaxed) {
        return "Fell back to DLSS SR after driver refusals.".to_owned();
    }
    if !asked() {
        return "Off (DLSS Super Resolution active).".to_owned();
    }
    requested_status(
        CREATION_REFUSED.load(Relaxed),
        LAST_TAKEN.load(Relaxed),
        USED.load(Relaxed),
        FELL_BACK.load(Relaxed),
    )
}

fn requested_status(refused: bool, mode: u8, used: u64, fell: u64) -> String {
    if refused {
        "DLSS SR fallback (driver refused Ray Reconstruction creation).".to_owned()
    } else if mode == 2 {
        format!("Active ({used} upscalings, {fell} SR fallbacks).")
    } else if used > 0 {
        format!("DLSS SR fallback ({used} RR upscalings, {fell} SR fallbacks).")
    } else {
        "On (waiting for G-buffer pass).".to_owned()
    }
}

// ---------------------------------------------------------------------------
// Frames and generations.

/// Render frames begun ([`frame_begins`]): what a capture and a dispatch of
/// one frame share, whichever thread records which first.
static FRAME: AtomicU64 = AtomicU64::new(0);
/// Bumped wherever what was seen before no longer holds ([`invalidate`]).
static GENERATION: AtomicU64 = AtomicU64::new(0);

/// The title's render thread begins a frame ([`crate::dlss::render_frame_begins`]).
pub(crate) fn frame_begins() {
    FRAME.fetch_add(1, Relaxed);
}

/// The render frame being recorded; 0 where the render thread's frame
/// begins are not hooked.
pub(crate) fn frame() -> u64 {
    FRAME.load(Relaxed)
}

pub(crate) fn generation() -> u64 {
    GENERATION.load(Relaxed)
}

/// Drops cached guide textures (~348 MiB at 4K), descriptor-heap rings, and
/// idle hit-distance copies when Ray Reconstruction is disabled, given up on,
/// or switched away from. Any command list already recorded retains its own
/// `Arc` holds until GPU completion.
pub(crate) fn release_guides() {
    disarm_bypass();
    GENERATION.fetch_add(1, Relaxed);
    gbuffer::forget();
    hit::release();
    convert::release();
}

/// The title's frame reset, or its upscaler context made or destroyed: sizes
/// and qualities may change from here, so nothing seen before is used again
/// (the G-buffer, the hit distance copies, the guide pass's history).
pub(crate) fn invalidate(why: &str) {
    disarm_bypass();
    if !asked() {
        gbuffer::forget();
        hit::forget();
        return;
    }
    let generation = GENERATION.fetch_add(1, Relaxed) + 1;
    gbuffer::forget();
    hit::forget();
    static SAID: AtomicU64 = AtomicU64::new(0);
    if SAID.fetch_add(1, Relaxed) < 16 {
        tracing::info!(generation, "Ray Reconstruction: {why}; the G-buffer and hit distance seen so far are dropped");
    }
}

// ---------------------------------------------------------------------------
// The reflections' resolution.

/// The title's reflections as it runs them now: the active ray-tracing
/// quality tier (0 low to 3 ultra) and that tier's three resolution shifts
/// of the stochastic reflections (0 full resolution, 1 half).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reflections {
    pub tier: i32,
    pub shifts: [i32; 3],
}

static SEQUENCE_SOURCE: OnceLock<fn() -> Option<u32>> = OnceLock::new();

/// Installed only for a known title build alongside the resolution reader.
pub fn set_sequence_source(source: fn() -> Option<u32>) {
    let _ = SEQUENCE_SOURCE.set(source);
}

/// Carry the full counter plus one. A missing value cannot match phase zero.
fn sequence(shift: u32) -> u32 {
    if shift != 1 || !(alignment::options().phase || alignment::options().audit) {
        return 0;
    }
    SEQUENCE_SOURCE.get().and_then(|read| read()).filter(|&n| n <= 0xffff).map_or(0, |n| n + 1)
}

static REFLECTION_SOURCE: OnceLock<fn() -> Option<Reflections>> = OnceLock::new();

/// Sets what reads the title's reflection quality (`apps/larp`, for the
/// build whose tables are known). Without one the hit distance is not used.
pub fn set_reflection_source(source: fn() -> Option<Reflections>) {
    let _ = REFLECTION_SOURCE.set(source);
}

/// The shift from a pixel to its reflection texel (`pixel >> shift`), from
/// what the title's table says: the tier must be 0 to 3 and its first
/// shift 0 or 1 (the resolve's `s46`, `round(screen width / reflection
/// width)`, is 2 or 1: `crates/larp-shader/src/emit/by_hash/code.rs`).
pub(crate) fn reflection_shift(r: Reflections) -> Result<u32, String> {
    if !(0..=3).contains(&r.tier) {
        return Err(format!("the active reflection tier reads {}, not 0 to 3", r.tier));
    }
    match r.shifts[0] {
        s @ (0 | 1) => Ok(s as u32),
        s => Err(format!("tier {}'s reflection shift reads {s}, not 0 or 1", r.tier)),
    }
}

/// The reflections now, if a source is set and reads them.
pub(crate) fn reflections() -> Result<(Reflections, u32), String> {
    let read = REFLECTION_SOURCE.get().ok_or("this build's reflection tables are not known")?;
    let r = read().ok_or("the reflection tables could not be read")?;
    Ok((r, reflection_shift(r)?))
}

static DIRECT_SOURCE: OnceLock<fn() -> Option<bool>> = OnceLock::new();

/// Sets what reads whether the title's reflections reach the lighting
/// directly, and not through its 2x upscaler of half-resolution reflections
/// (`apps/larp`, for the build whose tables are known). Without one they are
/// taken to go through the upscaler.
pub fn set_direct_source(source: fn() -> Option<bool>) {
    let _ = DIRECT_SOURCE.set(source);
}

/// Whether each pixel's reflection reaches the lighting as a texel of its
/// own: the title resolves the reflections directly and the active tier
/// traces them at the screen's resolution (shift 0). At half resolution, or
/// through the upscaler, a texel stands for a block of 2x2 pixels. False
/// where either cannot be read ([`raw`] then keeps the title's blend).
pub(crate) fn reflections_per_pixel() -> bool {
    DIRECT_SOURCE.get().and_then(|read| read()) == Some(true) && matches!(reflections(), Ok((_, 0)))
}

// ---------------------------------------------------------------------------
// Counts and what the log says.

static COMPLETE: AtomicU64 = AtomicU64::new(0);
static DEGRADED: AtomicU64 = AtomicU64::new(0);
static DIAGNOSTIC: AtomicU64 = AtomicU64::new(0);
static NO_CAMERA: AtomicU64 = AtomicU64::new(0);
static USED: AtomicU64 = AtomicU64::new(0);
static FELL_BACK: AtomicU64 = AtomicU64::new(0);
static FAILED_IN_A_ROW: AtomicU64 = AtomicU64::new(0);
/// Evaluations whose hit distance was bound: the copy recorded before the
/// dispatch, a copy reserved for it ([`hit`]), none.
pub(crate) static HIT_NOW: AtomicU64 = AtomicU64::new(0);
pub(crate) static HIT_RESERVED: AtomicU64 = AtomicU64::new(0);
pub(crate) static HIT_NONE: AtomicU64 = AtomicU64::new(0);
/// Why the hit distance was last not bound.
static HIT_WHY: Mutex<String> = Mutex::new(String::new());
/// Why the last fall back to Super Resolution was.
static LAST_WHY: Mutex<String> = Mutex::new(String::new());

/// This frame is upscaled by Super Resolution: `why`. Said when the reason
/// changes (at most 64 lines), and counted.
pub(crate) fn fell_back(why: &str) {
    FELL_BACK.fetch_add(1, Relaxed);
    raw::upscaled(false);
    disarm_bypass();
    let mut last = LAST_WHY.lock().unwrap_or_else(|e| e.into_inner());
    if *last != why {
        static SAID: AtomicU64 = AtomicU64::new(0);
        if SAID.fetch_add(1, Relaxed) < 64 {
            tracing::info!(
                used = USED.load(Relaxed),
                fell_back = FELL_BACK.load(Relaxed),
                "Ray Reconstruction: {why}; DLSS Super Resolution upscales this frame"
            );
        }
        why.clone_into(&mut last);
    }
}

/// The hit distance is not bound this frame: `why` (said when it changes).
pub(crate) fn hit_off(why: &str) {
    HIT_NONE.fetch_add(1, Relaxed);
    let mut last = HIT_WHY.lock().unwrap_or_else(|e| e.into_inner());
    if *last != why {
        static SAID: AtomicU64 = AtomicU64::new(0);
        if SAID.fetch_add(1, Relaxed) < 64 {
            tracing::info!("Ray Reconstruction: no specular hit distance this frame: {why}");
        }
        why.clone_into(&mut last);
    }
}

/// Records a Ray Reconstruction feature-creation refusal for the active
/// resolution: immediately releases cached guide textures and hit-copy slots
/// (preserving `Arc` holds on already-recorded command lists) and marks the
/// refusal so draw/compute hooks skip unnecessary captures while parked on SR.
pub(crate) fn creation_failed() -> String {
    CREATION_REFUSED.store(true, Relaxed);
    release_guides();
    refused("making the Ray Reconstruction feature", 0)
}

/// NGX could not make the Ray Reconstruction feature, or refused its
/// evaluation: counted toward giving up for the run. The reason, for
/// [`fell_back`].
pub(crate) fn refused(what: &str, result: u32) -> String {
    disarm_bypass();
    if FAILED_IN_A_ROW.fetch_add(1, Relaxed) + 1 >= GIVE_UP_AFTER && !GIVEN_UP.swap(true, Relaxed) {
        tracing::warn!(
            "Ray Reconstruction: NGX refused it {GIVE_UP_AFTER} times in a row; DLSS Super Resolution for the rest \
             of the run"
        );
        release_guides();
    }
    format!("NGX refused {what} ({})", crate::dlss::result_text(result))
}

/// A Ray Reconstruction evaluation was recorded.
pub(crate) fn evaluated(guides: &Guides, render: [u32; 2], output: [u32; 2]) {
    FAILED_IN_A_ROW.store(0, Relaxed);
    CREATION_REFUSED.store(false, Relaxed);
    raw::upscaled(true);
    took(true);
    let used = USED.fetch_add(1, Relaxed) + 1;
    let (bucket, status) = if mode() == Mode::NoHit {
        (&DIAGNOSTIC, "diagnostic nohit")
    } else if guides.hit.is_some() && guides.camera.is_some() && guides.readable {
        (&COMPLETE, "all inputs bound")
    } else {
        (&DEGRADED, "degraded")
    };
    bucket.fetch_add(1, Relaxed);
    if guides.camera.is_none() {
        NO_CAMERA.fetch_add(1, Relaxed);
    }
    let was = std::mem::take(&mut *LAST_WHY.lock().unwrap_or_else(|e| e.into_inner()));
    static LAST_STATUS: Mutex<&'static str> = Mutex::new("");
    static CHANGES: AtomicU64 = AtomicU64::new(0);
    let previous = std::mem::replace(&mut *LAST_STATUS.lock().unwrap_or_else(|e| e.into_inner()), status);
    if used == 1 || !was.is_empty() || (previous != status && CHANGES.fetch_add(1, Relaxed) < 32) {
        tracing::info!(
            status,
            valid_depth_motion_jitter = guides.readable,
            render = format_args!("{}x{}", render[0], render[1]),
            output = format_args!("{}x{}", output[0], output[1]),
            specular = guides.specular_mode.name(),
            hit = guides.hit_note.as_str(),
            responsivity = guides.responsivity.is_some(),
            camera = guides.camera.is_some(),
            "Ray Reconstruction: upscaling{}",
            if used == 1 { " (first frame)" } else { "" }
        );
    }
    summary();
}

/// A line a minute while Ray Reconstruction runs: what happened since the
/// start, by recorded binding state. GPU samples are logged separately.
fn summary() {
    static LAST: Mutex<Option<std::time::Instant>> = Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    let now = std::time::Instant::now();
    match *last {
        None => *last = Some(now),
        Some(at) if now.duration_since(at).as_secs() >= 60 => {
            *last = Some(now);
            drop(last);
            tracing::info!(
                used = USED.load(Relaxed),
                fell_back = FELL_BACK.load(Relaxed),
                all_inputs_bound = COMPLETE.load(Relaxed),
                degraded = DEGRADED.load(Relaxed),
                diagnostic_nohit = DIAGNOSTIC.load(Relaxed),
                missing_camera = NO_CAMERA.load(Relaxed),
                hit_copied_first = HIT_NOW.load(Relaxed),
                hit_reserved = HIT_RESERVED.load(Relaxed),
                reserved_filled = hit::FILLED.load(Relaxed),
                reserved_never_filled = hit::FAILED.load(Relaxed),
                hit_not_bound = HIT_NONE.load(Relaxed),
                captures = hit::CAPTURED.load(Relaxed),
                captures_unused = hit::UNUSED.load(Relaxed),
                reflections_raw = raw::RAW.load(Relaxed),
                reflections_filtered = raw::FILTERED.load(Relaxed),
                reflections_without_rule = raw::UNREAD.load(Relaxed),
                "Ray Reconstruction: since the start"
            );
        }
        Some(_) => {}
    }
}

// ---------------------------------------------------------------------------
// The guides of one upscaler dispatch.

/// What the upscaler dispatch hands over that the guides need.
pub(crate) struct Asked {
    pub render: [u32; 2],
    pub upscale: [u32; 2],
    pub hdr: bool,
    /// The dispatch's depth and motion vectors (title objects).
    pub depth: This,
    pub vectors: This,
    /// The motion vectors' scale to pixels, and whether they are at the
    /// output's size (else the render size's).
    pub vectors_scale: [f32; 2],
    pub vectors_at_output: bool,
    pub vectors_jittered: bool,
    pub native_jitter: [f32; 2],
    pub context: usize,
    pub planes: [f32; 2],
    pub fov: f32,
    pub depth_inverted: bool,
    /// The title asks for the history to be dropped (a cut).
    pub reset: bool,
}

/// The guides one evaluation binds; whatever is `None` is bound as null.
pub(crate) struct Guides {
    pub albedo: ID3D12Resource,
    pub specular: ID3D12Resource,
    /// World normals, linear roughness in alpha (packed roughness).
    pub normals: ID3D12Resource,
    pub hit: Option<ID3D12Resource>,
    pub responsivity: Option<ID3D12Resource>,
    pub camera: Option<crate::dlssfg::RrCamera>,
    pub specular_mode: SpecularAlbedo,
    /// For the log: how the hit distance stands.
    pub hit_note: String,
    pub readable: bool,
}

/// Records the guide pass on `list` for this dispatch; Err: why Ray
/// Reconstruction cannot run this frame (Super Resolution does).
pub(crate) fn gather(list: &HostList, asked: &Asked) -> Result<Guides, String> {
    if asked.render.contains(&0) || asked.upscale.contains(&0) {
        return Err("empty render or output size".to_owned());
    }
    if !asked.hdr {
        return Err("the title's colour is not HDR".to_owned());
    }
    let frame = frame();
    let generation = generation();
    let seen = gbuffer::for_dispatch(frame, generation, asked.render, asked.vectors as usize, asked.depth as usize)?;
    let prepared = seen.readable(list)?;
    let depth = crate::dlss::input_resource(list, asked.depth);
    let vectors = crate::dlss::input_resource(list, asked.vectors);
    let camera = crate::dlssfg::rr_camera(asked.planes, asked.fov, asked.depth_inverted);
    let opts = alignment::options();
    let strict = opts.strict && mode() == Mode::On;
    let mut specular_mode = specular();
    if camera.is_none() && specular_mode != SpecularAlbedo::F0 {
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Relaxed) {
            tracing::info!(
                "Ray Reconstruction: no camera that fits the dispatch; the specular albedo guide is F0 on such \
                 frames (said once)"
            );
        }
        specular_mode = SpecularAlbedo::F0;
    }
    // The hit distance, if it can be bound: its shift now (the tier changes
    // only at a reset, which starts a new generation).
    let hit_plan = match (mode(), camera.as_ref()) {
        (Mode::NoHit, _) => Err("LARP_RR=nohit".to_owned()),
        (_, None) => Err("no camera matrices for it".to_owned()),
        _ if frame == 0 => Err("the render thread's frame begins are not hooked".to_owned()),
        _ => reflections().map(|(_, shift)| shift),
    };
    let sequence = hit_plan.as_ref().map_or(0, |&shift| self::sequence(shift));
    let views = convert::views()?;
    let outputs = convert::outputs(asked.render)?;
    let bound = hit_plan.and_then(|shift| {
        let named = [asked.depth as usize, asked.vectors as usize];
        hit::bind(frame, generation, named, &seen, asked.render, shift)
            .map(|(bound, note)| (bound, shift, note))
    });
    let (bound, hit_note) = match bound {
        Ok((bound, shift, note)) => (Some((bound, shift)), note),
        Err(why) => {
            hit_off(&why);
            if strict {
                return Err(format!("RR strict mode requires a hit-distance binding ({why})"));
            }
            (None, format!("off ({why})"))
        }
    };
    // The mask needs the camera to tell surfaces apart (`convert.hlsl`).
    let respond = responsivity() && camera.is_some();
    if frame != self::frame() || generation != self::generation() {
        return Err("frame or context changed during guide lookup".to_owned());
    }
    let sample = alignment::Sample {
        view: alignment::View {
            context: asked.context,
            targets: seen.identity(),
            output: asked.upscale,
            at_output: asked.vectors_at_output,
            jittered: asked.vectors_jittered,
            inverted: asked.depth_inverted,
            shift: bound.as_ref().map(|(_, shift)| *shift),
        },
        native: asked.native_jitter,
    };
    let readable = convert::record(
        list,
        &views,
        &outputs,
        &convert::Inputs {
            albedo: prepared.albedo,
            normals: prepared.normals,
            specular: prepared.specular,
            to_srv: &prepared.to_srv,
            restore: &prepared.restore,
            needs_sync: prepared.needs_sync,
            depth: depth.as_ref().map(|d| (d, asked.depth_inverted)),
            vectors: vectors.as_ref().map(|v| convert::Vectors {
                texture: v,
                scale: asked.vectors_scale,
                at_output: asked.vectors_at_output,
            }),
            hit: bound.as_ref().map(|(b, shift)| convert::HitCopy {
                texture: &b.slot.texture,
                index: b.slot.index,
                ticket: b.ticket,
                shift: *shift,
                includes_view_depth: b.includes_view_depth,
            }),
        },
        &convert::Settings {
            render: asked.render,
            upscale: asked.upscale,
            specular: specular_mode,
            sample,
            sequence,
            strict,
            camera,
            frame,
            generation,
            reset: asked.reset,
            responsivity: respond,
        },
    )?;
    seen.hold(list);
    list.hold(Box::new(views));
    list.hold(Box::new(outputs.clone()));
    let hit = bound.map(|(bound, _)| {
        list.hold(Box::new(bound));
        outputs.hit.clone()
    });
    Ok(Guides {
        albedo: outputs.albedo.clone(),
        specular: outputs.specular.clone(),
        normals: outputs.normals.clone(),
        hit,
        responsivity: respond.then(|| outputs.responsivity.clone()),
        camera,
        specular_mode,
        readable,
        hit_note,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rr_is_off_unless_asked_on_or_nohit() {
        for off in [None, Some(""), Some(" "), Some("off"), Some("OFF"), Some("0"), Some("false")] {
            assert_eq!(parse_mode(off), Ok(Mode::Off), "{off:?}");
        }
        assert_eq!(parse_mode(Some("on")), Ok(Mode::On));
        assert_eq!(parse_mode(Some(" On \r\n")), Ok(Mode::On));
        assert_eq!(parse_mode(Some("1")), Ok(Mode::On));
        assert_eq!(parse_mode(Some("true")), Ok(Mode::On));
        assert_eq!(parse_mode(Some("nohit")), Ok(Mode::NoHit));
        assert_eq!(parse_mode(Some("NoHit")), Ok(Mode::NoHit));
        assert_eq!(parse_mode(Some("yes")), Err("yes".to_owned()));
        assert_eq!(parse_mode(Some("raw")), Err("raw".to_owned()));
    }

    #[test]
    fn settings_override_preserves_nohit_when_enabled() {
        assert_eq!(resolve_mode(0, Mode::Off), Mode::Off);
        assert_eq!(resolve_mode(0, Mode::On), Mode::On);
        assert_eq!(resolve_mode(0, Mode::NoHit), Mode::NoHit);
        assert_eq!(resolve_mode(1, Mode::On), Mode::Off);
        assert_eq!(resolve_mode(1, Mode::NoHit), Mode::Off);
        assert_eq!(resolve_mode(2, Mode::Off), Mode::On);
        assert_eq!(resolve_mode(2, Mode::On), Mode::On);
        assert_eq!(resolve_mode(2, Mode::NoHit), Mode::NoHit);
    }

    #[test]
    fn the_specular_guide_is_nvidias_unless_asked_otherwise() {
        for default in [None, Some(""), Some("nvidia"), Some(" NVIDIA ")] {
            assert_eq!(parse_specular(default), Ok(SpecularAlbedo::Nvidia), "{default:?}");
        }
        assert_eq!(parse_specular(Some("envbrdf")), Ok(SpecularAlbedo::EnvBrdf));
        assert_eq!(parse_specular(Some("F0")), Ok(SpecularAlbedo::F0));
        assert_eq!(parse_specular(Some("karis")), Err("karis".to_owned()));
        assert_eq!(
            [SpecularAlbedo::F0, SpecularAlbedo::EnvBrdf, SpecularAlbedo::Nvidia].map(SpecularAlbedo::code),
            [0, 1, 2]
        );
    }

    #[test]
    fn the_responsivity_mask_is_off_unless_asked_on() {
        for off in [None, Some(""), Some("off"), Some(" OFF "), Some("0"), Some("false")] {
            assert_eq!(parse_responsivity(off), Ok(false), "{off:?}");
        }
        assert_eq!(parse_responsivity(Some("on")), Ok(true));
        assert_eq!(parse_responsivity(Some("1")), Ok(true));
        assert_eq!(parse_responsivity(Some("true")), Ok(true));
        assert_eq!(parse_responsivity(Some("max")), Err("max".to_owned()));
    }

    #[test]
    fn ray_reconstruction_asks_32_jitter_phases_at_least_and_nothing_changes_without_it() {
        assert_eq!(jitter_phases_when(true, 13), 32);
        assert_eq!(jitter_phases_when(true, 72), 72, "Ultra Performance's own count is kept");
        assert_eq!(jitter_phases_when(false, 13), 13);
    }

    #[test]
    fn the_shift_is_the_active_tiers_and_nothing_else_is_believed() {
        let at = |tier, shift| Reflections { tier, shifts: [shift; 3] };
        for tier in 0..=2 {
            assert_eq!(reflection_shift(at(tier, 1)), Ok(1));
        }
        assert_eq!(reflection_shift(at(3, 0)), Ok(0));
        assert!(reflection_shift(at(4, 0)).is_err());
        assert!(reflection_shift(at(-1, 1)).is_err());
        assert!(reflection_shift(at(3, 2)).is_err());
        assert!(reflection_shift(at(1, -1)).is_err());
    }

    #[test]
    fn bypass_gate_tracks_frame_expiry_reset_generation_and_disarm() {
        let mut gate = BypassGate::new();
        assert!(!gate.active_at(10));
        let gen0 = gate.epoch;
        gate.arm(false, gen0, 10);
        assert!(gate.active_at(10));
        assert!(gate.active_at(11));
        assert!(!gate.active_at(12));
        gate.arm(true, gen0, 11);
        assert!(!gate.active_at(11));
        let gen1 = gate.epoch;
        gate.arm(false, gen0, 12);
        assert!(!gate.active_at(12));
        gate.arm(false, gen1, 12);
        assert!(gate.active_at(12));
        gate.disarm();
        assert!(!gate.active_at(12));
    }

    #[test]
    fn bypass_pso_load_skips_non_rr_runs_unless_env_forced() {
        assert!(!resolve_bypass_pso_load(true, false, false, None));
        assert!(!resolve_bypass_pso_load(true, true, false, None));
        assert!(resolve_bypass_pso_load(true, true, true, None));
        assert!(!resolve_bypass_pso_load(false, true, true, Some(false)));
        assert!(resolve_bypass_pso_load(true, false, false, Some(true)));
        assert!(!resolve_bypass_pso_load(false, true, true, Some(true)));
    }
}
