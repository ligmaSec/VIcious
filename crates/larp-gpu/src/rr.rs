//! DLSS Ray Reconstruction (`NVSDK_NGX_Feature_SuperSamplingDenoising = 13`) in place of
//! DLSS Super Resolution when `LARP_RR=1` or `settings.ini` enables `ray_reconstruction`.
//!
//! Converts the title's G-buffer targets into linear diffuse albedo (`RGBA16F`),
//! integrated specular albedo (`RGBA16F`, `EnvBRDFApprox2`), and world-space normals + linear
//! roughness (`RGBA16F`, decoded from 24-bit octahedral normals and `1 - gloss`). Falls back to
//! DLSS Super Resolution transparently on any frame whose G-buffer or HDR input is absent.
//!
//! Adapted from `skuza-oss/vodka` (GPL-3.0-or-later).

mod convert;
pub(crate) mod gbuffer;

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering::*};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::ID3D12Resource;

use crate::host::HostList;

pub const BUILT_IN: &str = "pass:29/28/28/28/34/28,albedo:0,specular:2f0sq,normals:1oct24,roughness:1gloss";

const FFX_HDR: u32 = 1 << 0;
const FRESH_FRAMES: u64 = 4;
const GIVE_UP_AFTER: u64 = 30;

/// Override from `settings.rs`: 0 = unset (use env), 1 = off, 2 = on.
static ASKED_OVERRIDE: AtomicU8 = AtomicU8::new(0);
/// Override for `rr_denoiser_bypass`: 0 = unset (use env / default on), 1 = off, 2 = on.
static BYPASS_OVERRIDE: AtomicU8 = AtomicU8::new(0);
static BYPASS_ARMED: AtomicBool = AtomicBool::new(false);
static BYPASS_PSOS_READY: AtomicU32 = AtomicU32::new(0);
static BILATERAL_HOOKED: AtomicBool = AtomicBool::new(false);
static GIVEN_UP: AtomicBool = AtomicBool::new(false);
static FAILED_IN_A_ROW: AtomicU64 = AtomicU64::new(0);
static USED: AtomicU64 = AtomicU64::new(0);
static FELL_BACK: AtomicU64 = AtomicU64::new(0);
static CREATION_REFUSED: AtomicBool = AtomicBool::new(false);
static BYPASS_GATE: Mutex<BypassGate> = Mutex::new(BypassGate::new());
static LAST_TAKEN: AtomicU8 = AtomicU8::new(0);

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
static SWITCHES: AtomicU64 = AtomicU64::new(0);
static HIT: Mutex<Option<(usize, u64, u64)>> = Mutex::new(None);
static VIEW: Mutex<Option<(View, u64)>> = Mutex::new(None);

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

pub fn ask(on: Option<bool>) {
    let code = match on {
        None => 0,
        Some(false) => 1,
        Some(true) => 2,
    };
    ASKED_OVERRIDE.store(code, Relaxed);
    if !asked() {
        reset_guides(false);
    }
}

pub fn asked() -> bool {
    match ASKED_OVERRIDE.load(Relaxed) {
        1 => false,
        2 => true,
        _ => {
            static ENV: OnceLock<bool> = OnceLock::new();
            *ENV.get_or_init(|| env_flag("LARP_RR").unwrap_or(false))
        }
    }
}

pub(crate) fn ready() -> bool {
    asked() && crate::dlss::upscaler() == crate::dlss::DLSS && crate::dlss::rr_available() && !GIVEN_UP.load(Relaxed)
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
/// without DLSS Ray Reconstruction (including `LARP_UPSCALER=off` or non-DLSS
/// upscalers even if `settings.ini` has `ray_reconstruction = on`, unless
/// `LARP_RR_BYPASS=1` is explicitly set).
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Roughness {
    Packed,
    Slot(usize),
    Gloss(usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Normals {
    Plain,
    Oct24,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Specular {
    Albedo,
    F0,
    F0Squared,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Map {
    pub pass: Vec<u32>,
    pub albedo: usize,
    pub specular: usize,
    pub specular_kind: Specular,
    pub normals: usize,
    pub normals_kind: Normals,
    pub roughness: Roughness,
    pub specular_motion: Option<usize>,
}

fn slot_and_suffix(key: &str, value: &str) -> Result<(usize, String), String> {
    let digits = value.chars().take_while(char::is_ascii_digit).count();
    let slot = value[..digits].parse::<usize>().map_err(|_| format!("{key}: `{value}` is not a slot number"))?;
    Ok((slot, value[digits..].trim().to_ascii_lowercase()))
}

impl Map {
    pub(crate) fn parse(spec: &str) -> Result<Map, String> {
        let mut pass = None;
        let (mut albedo, mut specular, mut normals, mut roughness, mut specular_motion) = (None, None, None, None, None);
        for part in spec.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            let (key, value) = part.split_once(':').ok_or_else(|| format!("`{part}` is not key:value"))?;
            let (key, value) = (key.trim().to_ascii_lowercase(), value.trim());
            let plain = |v: &str| match slot_and_suffix(&key, v)? {
                (n, s) if s.is_empty() => Ok(n),
                (_, s) => Err(format!("{key}: `{s}` after the slot means nothing here")),
            };
            match key.as_str() {
                "pass" => {
                    let formats = value
                        .split('/')
                        .map(|f| match f.trim() {
                            "_" => Ok(0),
                            f => f.parse::<u32>().map_err(|_| format!("pass: `{f}` is not a format number")),
                        })
                        .collect::<Result<Vec<_>, _>>()?;
                    pass = Some(formats);
                }
                "albedo" => albedo = Some(plain(value)?),
                "specular" => {
                    let (n, s) = slot_and_suffix(&key, value)?;
                    let kind = match s.as_str() {
                        "" => Specular::Albedo,
                        "f0" => Specular::F0,
                        "f0sq" => Specular::F0Squared,
                        _ => return Err(format!("specular: `{s}` is not f0 or f0sq")),
                    };
                    specular = Some((n, kind));
                }
                "normals" => {
                    let (n, s) = slot_and_suffix(&key, value)?;
                    let kind = match s.as_str() {
                        "" => Normals::Plain,
                        "oct24" => Normals::Oct24,
                        _ => return Err(format!("normals: `{s}` is not oct24")),
                    };
                    normals = Some((n, kind));
                }
                "roughness" => {
                    let (n, s) = slot_and_suffix(&key, value)?;
                    if !matches!(s.as_str(), "" | "a" | "gloss") {
                        return Err(format!("roughness: `{s}` is not a or gloss"));
                    }
                    roughness = Some((n, s));
                }
                "specmv" => specular_motion = Some(plain(value)?),
                _ => return Err(format!("unknown key `{key}`")),
            }
        }
        let missing = |name: &str| format!("no {name}");
        let pass = pass.ok_or_else(|| missing("pass"))?;
        let albedo = albedo.ok_or_else(|| missing("albedo"))?;
        let (specular, specular_kind) = specular.ok_or_else(|| missing("specular"))?;
        let (normals, normals_kind) = normals.ok_or_else(|| missing("normals"))?;
        let (rough_slot, how) = roughness.ok_or_else(|| missing("roughness"))?;
        let red_free = normals_kind == Normals::Oct24;
        let roughness = match (how.as_str(), rough_slot == normals) {
            ("a", true) if red_free => return Err(format!("roughness:{rough_slot}a conflicts with oct24 normals")),
            ("a", true) => Roughness::Packed,
            ("a", false) => return Err(format!("roughness:{rough_slot}a must match normals slot ({normals})")),
            (_, true) if !red_free => return Err(format!("roughness:{rough_slot} collides with plain normals")),
            ("gloss", _) => Roughness::Gloss(rough_slot),
            _ => Roughness::Slot(rough_slot),
        };
        let map = Map { pass, albedo, specular, specular_kind, normals, normals_kind, roughness, specular_motion };
        for (name, slot) in map.slots() {
            match map.pass.get(slot) {
                None => return Err(format!("{name}:{slot}: slot past pass length {}", map.pass.len())),
                Some(0) => return Err(format!("{name}:{slot}: null slot")),
                Some(_) => {}
            }
        }
        Ok(map)
    }

    pub(crate) fn slots(&self) -> Vec<(&'static str, usize)> {
        let mut slots = vec![("albedo", self.albedo), ("specular", self.specular), ("normals", self.normals)];
        if let Roughness::Slot(s) | Roughness::Gloss(s) = self.roughness {
            slots.push(("roughness", s));
        }
        if let Some(s) = self.specular_motion {
            slots.push(("specmv", s));
        }
        slots
    }

    fn roughness_slot(&self) -> usize {
        match self.roughness {
            Roughness::Packed => self.normals,
            Roughness::Slot(s) | Roughness::Gloss(s) => s,
        }
    }

    pub(crate) fn converts(&self) -> bool {
        self.normals_kind != Normals::Plain
            || self.specular_kind != Specular::Albedo
            || matches!(self.roughness, Roughness::Gloss(_))
            || self.roughness_slot() == self.normals && self.roughness != Roughness::Packed
            || self.pass.get(self.albedo).is_some_and(|&f| srgb(f))
    }

    fn plain_normals_refused(&self, format: u32) -> Option<String> {
        (self.normals_kind == Normals::Plain && !matches!(format, 2 | 6 | 10))
            .then(|| format!("format {format} is not RGB16F, RGBA16F or RGBA32F"))
    }
}

pub(crate) fn map() -> Option<Result<&'static Map, String>> {
    static MAP: OnceLock<Option<Result<Map, String>>> = OnceLock::new();
    MAP.get_or_init(|| {
        let raw = std::env::var("LARP_RR_GBUFFER").ok();
        let spec = raw.as_deref().unwrap_or(BUILT_IN).trim();
        if spec.eq_ignore_ascii_case("none") {
            None
        } else {
            Some(Map::parse(spec))
        }
    })
    .as_ref()
    .map(|r| r.as_ref().map_err(Clone::clone))
}

fn srgb(format: u32) -> bool {
    matches!(format, 29 | 72 | 75 | 78 | 91 | 93 | 99)
}

pub(crate) fn typeless(format: u32) -> bool {
    matches!(
        format,
        1 | 5 | 9 | 15 | 19 | 23 | 27 | 33 | 39 | 48 | 53 | 60 | 70 | 73 | 76 | 79 | 82 | 83 | 90 | 92 | 94 | 97
    )
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct View {
    pub world_to_view: [[f32; 4]; 4],
    pub view_to_world: [[f32; 4]; 4],
    pub position: [f32; 3],
    pub scale: [f32; 2],
}

impl View {
    pub(crate) fn of_constants(words: &[u32]) -> Option<View> {
        if words.len() < 51 {
            return None;
        }
        let w = |i: usize| f32::from_bits(words[i]);
        let block = |at: usize| -> [[f32; 4]; 4] { std::array::from_fn(|r| std::array::from_fn(|c| w(at + r * 4 + c))) };
        let (rotation, inverse) = (block(0), block(32));
        let dot = |a: &[f32; 4], b: &[f32; 4]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
        let rotation_rows = (0..3).all(|i| {
            (0..3).all(|j| (dot(&rotation[i], &rotation[j]) - f32::from(u8::from(i == j))).abs() < 1e-3)
                && rotation[i][3] == 0.0
        });
        let no_translation = rotation[3] == [0.0, 0.0, 0.0, 1.0] && inverse[3] == [0.0, 0.0, 0.0, 1.0];
        let transposed = (0..3).all(|i| (0..3).all(|j| (rotation[i][j] - inverse[j][i]).abs() < 1e-4));
        let scale = [w(16), w(21)].map(|s| if s.is_finite() && s > 0.0 { s } else { 0.0 });
        if !(rotation_rows && no_translation && transposed) {
            return None;
        }
        let position = [w(48), w(49), w(50)];
        if !position.iter().all(|p| p.is_finite()) {
            return None;
        }
        let mut world_to_view = rotation;
        // Row-vector convention (`v_row * M`): row 3 holds `-pos * R` so `[pos, 1] * WTV == [0, 0, 0, 1]`.
        for j in 0..3 {
            world_to_view[3][j] =
                -(position[0] * rotation[0][j] + position[1] * rotation[1][j] + position[2] * rotation[2][j]);
        }
        world_to_view[3][3] = 1.0;
        Some(View { world_to_view, view_to_world: inverse, position, scale })
    }
}

pub(crate) fn note_view(words: &[u32]) {
    if let Some(view) = View::of_constants(words) {
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Relaxed) {
            tracing::info!(forward = ?view.view_to_world[2], position = ?view.position, "Ray Reconstruction: captured camera view");
        }
        *VIEW.lock().unwrap_or_else(|e| e.into_inner()) = Some((view, crate::queue::presented() + 1));
    }
}

pub(crate) fn note_hit_distance(resource: usize) {
    if let Some((_held, generation)) = crate::resource::held_texture(resource, None) {
        *HIT.lock().unwrap_or_else(|e| e.into_inner()) = Some((resource, generation, crate::queue::presented() + 1));
    }
}

/// Whether `LARP_RR_<name>` turns a part of the guides off: read once at launch.
fn turned_off(cell: &OnceLock<bool>, name: &str) -> bool {
    *cell.get_or_init(|| env_flag(name) == Some(false))
}

fn camera_off() -> bool {
    static OFF: OnceLock<bool> = OnceLock::new();
    turned_off(&OFF, "LARP_RR_CAMERA")
}

fn translation_off() -> bool {
    static OFF: OnceLock<bool> = OnceLock::new();
    turned_off(&OFF, "LARP_RR_TRANSLATION")
}

fn hit_off() -> bool {
    static OFF: OnceLock<bool> = OnceLock::new();
    turned_off(&OFF, "LARP_RR_HIT")
}

pub(crate) fn camera_enabled() -> bool {
    !camera_off()
}

pub(crate) fn expected_packed() -> Option<bool> {
    if !ready() {
        return None;
    }
    let map = map()?.ok()?;
    Some(map.converts() || map.roughness == Roughness::Packed)
}

fn is_fresh(now: u64, frame: u64) -> bool {
    now.saturating_sub(frame) <= FRESH_FRAMES
}

pub(crate) fn view_at(now: u64) -> Option<View> {
    if camera_off() {
        return None;
    }
    let (mut v, frame) = (*VIEW.lock().unwrap_or_else(|e| e.into_inner()))?;
    if !is_fresh(now, frame) {
        return None;
    }
    if translation_off() {
        v.world_to_view[3] = [0.0, 0.0, 0.0, 1.0];
    }
    Some(v)
}

pub(crate) fn switching(by_rr: bool) -> bool {
    let want = if by_rr { 2 } else { 1 };
    let last = LAST_TAKEN.load(Relaxed);
    last != 0 && last != want
}

pub(crate) fn took(by_rr: bool) {
    if !by_rr {
        disarm_bypass();
    }
    let want = if by_rr { 2 } else { 1 };
    let before = LAST_TAKEN.swap(want, Relaxed);
    if before != 0 && before != want {
        let switches = SWITCHES.fetch_add(1, Relaxed) + 1;
        if switches <= 10 || switches.is_multiple_of(100) {
            tracing::info!(
                switches,
                to = if by_rr { "Ray Reconstruction" } else { "DLSS SR" },
                "DLSS: switched denoiser"
            );
        }
    }
}

pub(crate) fn eval_succeeded_frame(reset: bool, expected_gen: u64) {
    FAILED_IN_A_ROW.store(0, Relaxed);
    USED.fetch_add(1, Relaxed);
    if bypass_asked() {
        let now = crate::queue::presented() + 1;
        let mut gate = BYPASS_GATE.lock().unwrap_or_else(|e| e.into_inner());
        gate.arm(reset, expected_gen, now);
        BYPASS_ARMED.store(gate.armed.is_some(), Release);
    }
}

/// Check the exact request each dispatch. A cached refusal skips gather
/// and creation, so count its fallback here without retrying or relogging.
pub(crate) fn cached_refusal(refused: bool) {
    CREATION_REFUSED.store(refused, Release);
    if refused {
        disarm_bypass();
        FELL_BACK.fetch_add(1, Relaxed);
    }
}

pub(crate) fn creation_failed() {
    CREATION_REFUSED.store(true, Release);
    disarm_bypass();
    reset_guides(false);
    let _ = fallback("NGX could not create the Ray Reconstruction feature");
}

pub(crate) fn release_guides() {
    convert::release_targets();
}

/// Clears cached per-frame RR guide observations (`HIT`, `VIEW`, G-buffer cache)
/// so mode resets, upscaler switches, or RR disablement never feed stale handles.
/// When `!keep_frame`, also releases owned conversion targets and resets denoiser switch state.
pub(crate) fn reset_guides(keep_frame: bool) {
    disarm_bypass();
    *HIT.lock().unwrap_or_else(|e| e.into_inner()) = None;
    *VIEW.lock().unwrap_or_else(|e| e.into_inner()) = None;
    gbuffer::clear();
    if !keep_frame {
        LAST_TAKEN.store(0, Relaxed);
        release_guides();
    }
}

pub(crate) fn eval_failed(code: u32) {
    disarm_bypass();
    let _ = fallback(&format!("NGX EvaluateFeature refused Ray Reconstruction ({code:#x})"));
    if FAILED_IN_A_ROW.fetch_add(1, Relaxed) + 1 >= GIVE_UP_AFTER && !GIVEN_UP.swap(true, Relaxed) {
        reset_guides(false);
        tracing::warn!(
            "Ray Reconstruction: {GIVE_UP_AFTER} consecutive NGX refusals; falling back to DLSS SR for this run"
        );
    }
}

pub(crate) struct Guides {
    pub albedo: ID3D12Resource,
    pub specular: ID3D12Resource,
    pub normals: ID3D12Resource,
    pub roughness: Option<ID3D12Resource>,
    pub hit: Option<ID3D12Resource>,
    pub reactive: Option<ID3D12Resource>,
    pub specular_mv: Option<ID3D12Resource>,
    pub packed: bool,
    pub converted: bool,
    pub view: Option<View>,
    /// Layout restore barriers for direct NGX inputs that were transitioned into
    /// `LAYOUT_SHADER_RESOURCE` from a write layout; record after NGX evaluation.
    pub restore: Vec<crate::barriers::Texture>,
    _held: Vec<crate::resource::Held>,
}

fn fallback(why: &str) -> Option<Guides> {
    disarm_bypass();
    FELL_BACK.fetch_add(1, Relaxed);
    static LAST: Mutex<String> = Mutex::new(String::new());
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if *last != why {
        tracing::warn!(
            used = USED.load(Relaxed),
            fell_back = FELL_BACK.load(Relaxed),
            "Ray Reconstruction: {why}; DLSS SR upscales this frame"
        );
        why.clone_into(&mut last);
    }
    None
}

struct Brackets {
    seen: Vec<usize>,
    to_srv: Vec<crate::barriers::Texture>,
    back: Vec<crate::barriers::Texture>,
}

impl Brackets {
    fn new() -> Self {
        Self { seen: Vec::new(), to_srv: Vec::new(), back: Vec::new() }
    }

    fn push(&mut self, host_key: usize, pair: [crate::barriers::Texture; 2]) {
        if !self.seen.contains(&host_key) {
            self.seen.push(host_key);
            self.to_srv.push(pair[0]);
            self.back.push(pair[1]);
        }
    }
}

/// Formats accepted for direct pass-through to `DLSSD.SpecularHitDistance` (`R32F`, `R16F`).
const HIT_FORMATS_DIRECT: [u32; 2] = [41, 54];
/// Formats accepted when `convert` extracts `.x` into host `R16F` (`hit_out`): includes
/// `R16G16_FLOAT` (34, the title's `t388@1/2` reflection hit-distance buffer) and matching
/// typeless backing formats (`R16G16_TYPELESS` 33, `R32_TYPELESS` 39, `R16_TYPELESS` 53).
const HIT_FORMATS_CONVERT: [u32; 6] = [41, 54, 34, 33, 39, 53];
const SPECULAR_MV_FORMATS: [u32; 2] = [16, 34];

fn hit_formats_for(converts: bool) -> &'static [u32] {
    if converts { &HIT_FORMATS_CONVERT } else { &HIT_FORMATS_DIRECT }
}

/// None rejects the guide. Some(None) needs no transition.
fn guide_transition(recorded: Option<Option<u32>>) -> Option<Option<u32>> {
    // A preceding list may still be recording. Inherit its SRV layout
    // and let sync_before_shader_read_on order the preceding writes.
    match recorded {
        None => Some(None),
        Some(None) => None, // Local split-BEGIN without END.
        Some(Some(layout)) if crate::barriers::holds(layout, crate::barriers::ACCESS_SHADER_RESOURCE) => Some(None),
        Some(Some(layout)) if crate::barriers::guide_can_transition(layout) => Some(Some(layout)),
        Some(Some(_)) => None, // UNDEFINED, unrecognized or incompatible with a direct list.
    }
}

#[test]
fn guide_inherits_srv_unless_a_local_barrier_covers_it() {
    use crate::barriers::LAYOUT_UNDEFINED;
    let read = crate::barriers::state_layout(0x40);
    let target = crate::barriers::state_layout(0x4);
    assert_eq!(guide_transition(None), Some(None));
    assert_eq!(guide_transition(Some(None)), None);
    assert_eq!(guide_transition(Some(Some(read))), Some(None));
    assert_eq!(guide_transition(Some(Some(target))), Some(Some(target)));
    assert_eq!(guide_transition(Some(Some(LAYOUT_UNDEFINED))), None);
    assert_eq!(guide_transition(Some(Some(0xdead))), None);
}

fn prepared_texture(
    list: &HostList,
    resource: usize,
    generation: u64,
    name: &str,
    held: &mut Vec<crate::resource::Held>,
    brackets: &mut Brackets,
    least: [u32; 2],
    allowed_formats: Option<&[u32]>,
) -> Result<ID3D12Resource, String> {
    let Some((pinned, _)) = crate::resource::held_texture(resource, Some(generation)) else {
        return Err(format!("{name}: texture released"));
    };
    let this = pinned.get();
    // A placed alias would need a copy from every subresource of a
    // different texture. The view's barriers prove nothing about that source.
    if crate::resource::alias_of(this).is_some() {
        return Err(format!("{name}: guide requires an alias copy"));
    }
    let Some(host_copy) = crate::resource::host_copy(this) else {
        return Err(format!("{name}: no host copy"));
    };
    // SAFETY: live D3D12 resource.
    let desc = unsafe { host_copy.texture.GetDesc() };
    if !convert::can_sample(&desc) {
        return Err(format!("{name}: expected a shader-readable, single-sample 2D texture"));
    }
    if desc.Width < u64::from(least[0]) || desc.Height < least[1] {
        return Err(format!("{name} is {}x{}, smaller than required {}x{}", desc.Width, desc.Height, least[0], least[1]));
    }
    if let Some(formats) = allowed_formats
        && !formats.contains(&(desc.Format.0 as u32))
    {
        return Err(format!("{name}: unsupported format {}", desc.Format.0));
    }
    let transition = if host_copy.rest().is_none() {
        guide_transition(list.recorded_layout(&host_copy, 0))
            .ok_or_else(|| format!("{name}: no usable guide layout"))?
    } else {
        None // Layer-owned textures are transitioned by HostList::uses.
    };
    // Use the exact backing just validated. The usual DLSS input path
    // would resolve aliases again and could record an unchecked copy.
    #[cfg(feature = "diagnostics")]
    if crate::texture::title_written(&host_copy.texture) {
        crate::texture::used(this);
    }
    const NON_PIXEL_SHADER_RESOURCE: u32 = 0x40;
    list.uses(this, &host_copy, NON_PIXEL_SHADER_RESOURCE);
    let tex = host_copy.texture.clone();
    if let Some(layout) = transition {
        let pair = crate::barriers::around(&host_copy.texture, [0; 6], layout, crate::barriers::ACCESS_SHADER_RESOURCE);
        brackets.push(std::sync::Arc::as_ptr(&host_copy) as usize, pair);
    }
    held.push(pinned);
    list.keep(&tex);
    Ok(tex)
}

pub(crate) fn gather(
    list: &HostList,
    render: [u32; 2],
    flags: u32,
    color: Option<&ID3D12Resource>,
) -> Option<Guides> {
    if !ready() {
        return None;
    }
    let map = match map() {
        None => return fallback("LARP_RR_GBUFFER=none disables G-buffer detection"),
        Some(Err(why)) => return fallback(&format!("LARP_RR_GBUFFER invalid: {why}")),
        Some(Ok(map)) => map,
    };
    if flags & FFX_HDR == 0 {
        return fallback("colour input is not HDR");
    }
    let now = crate::queue::presented() + 1;
    let bound = if let Some(bound) = gbuffer::latest_for(render) {
        bound
    } else if let Some(other) = gbuffer::latest() {
        return fallback(&format!(
            "G-buffer size {}x{} != render {}x{}",
            other.size[0], other.size[1], render[0], render[1]
        ));
    } else {
        return fallback(&format!("G-buffer {} not yet seen", gbuffer::pass_key(&map.pass)));
    };
    if now.saturating_sub(bound.frame) > FRESH_FRAMES {
        return fallback(&format!(
            "G-buffer {} not bound in the last {FRESH_FRAMES} frames",
            gbuffer::pass_key(&map.pass)
        ));
    }
    // Omit the optional luminance reactive mask if the host color backing is typeless.
    let color = color.filter(|c| {
        // SAFETY: live D3D12 resource.
        let desc = unsafe { c.GetDesc() };
        convert::can_sample(&desc) && !typeless(desc.Format.0 as u32)
    });
    let mut held = Vec::new();
    let mut convert_brackets = Brackets::new();
    let mut ngx_brackets = Brackets::new();
    let hit_least = if map.converts() { [1, 1] } else { render };
    let mut hit_tex = None;
    if !hit_off() {
        let noted = *HIT.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((res, gen_id, frame)) = noted
            && now.saturating_sub(frame) <= FRESH_FRAMES
        {
            match prepared_texture(
                list,
                res,
                gen_id,
                "specular hit distance",
                &mut held,
                if map.converts() { &mut convert_brackets } else { &mut ngx_brackets },
                hit_least,
                Some(hit_formats_for(map.converts())),
            ) {
                Ok(tex) => {
                    static ACTIVE: AtomicBool = AtomicBool::new(false);
                    if !ACTIVE.swap(true, Relaxed) {
                        // SAFETY: live D3D12 resource.
                        let desc = unsafe { tex.GetDesc() };
                        tracing::info!(
                            width = desc.Width,
                            height = desc.Height,
                            format = desc.Format.0,
                            "Ray Reconstruction: specular hit distance active"
                        );
                    }
                    hit_tex = Some(tex);
                }
                Err(why) => {
                    static REJECTED: Mutex<String> = Mutex::new(String::new());
                    let mut last = REJECTED.lock().unwrap_or_else(|e| e.into_inner());
                    if *last != why {
                        tracing::warn!("Ray Reconstruction: omitted {why}");
                        *last = why;
                    }
                }
            }
        }
    }
    let view = view_at(now);
    if map.converts() {
        let mut cache: Vec<(usize, ID3D12Resource)> = Vec::new();
        let mut get_slot = |slot: usize, name: &str| -> Result<ID3D12Resource, String> {
            if let Some((_, t)) = cache.iter().find(|(s, _)| *s == slot) {
                return Ok(t.clone());
            }
            let &(addr, gen_id) = bound.slots.get(slot).ok_or_else(|| format!("{name}: slot {slot} missing"))?;
            let t = prepared_texture(list, addr, gen_id, name, &mut held, &mut convert_brackets, render, None)?;
            cache.push((slot, t.clone()));
            Ok(t)
        };
        let albedo_in = match get_slot(map.albedo, "albedo") {
            Ok(t) => t,
            Err(why) => return fallback(&why),
        };
        let normals_in = match get_slot(map.normals, "normals") {
            Ok(t) => t,
            Err(why) => return fallback(&why),
        };
        let rough_in = match get_slot(map.roughness_slot(), "roughness") {
            Ok(t) => t,
            Err(why) => return fallback(&why),
        };
        let specular_in = match get_slot(map.specular, "specular") {
            Ok(t) => t,
            Err(why) => return fallback(&why),
        };
        let inputs = [
            convert::Input { texture: &albedo_in, view_format: map.pass[map.albedo] },
            convert::Input { texture: &normals_in, view_format: map.pass[map.normals] },
            convert::Input { texture: &rough_in, view_format: map.pass[map.roughness_slot()] },
            convert::Input { texture: &specular_in, view_format: map.pass[map.specular] },
        ];
        if let Some(why) = map.plain_normals_refused(convert::view_format(&inputs[1]).0 as u32) {
            return fallback(&format!("normals: {why}"));
        }
        let specular_mv = map.specular_motion.and_then(|slot| {
            let &(addr, gen_id) = bound.slots.get(slot)?;
            prepared_texture(
                list,
                addr,
                gen_id,
                "specular motion vectors",
                &mut held,
                &mut ngx_brackets,
                render,
                Some(&SPECULAR_MV_FORMATS),
            )
            .ok()
        });
        // Order all preceding queue writes before the injected compute/NGX reads
        // even if a guide's covering barrier established an SRV-compatible
        // layout but synchronized a narrower stage or access.
        crate::barriers::sync_before_shader_read_on(&list.list);
        crate::barriers::record_textures(&list.list, &convert_brackets.to_srv);
        let made = convert::record(list, render, convert::Kinds::of(map), &inputs, hit_tex.as_ref(), color, view);
        crate::barriers::record_textures(&list.list, &convert_brackets.back);
        let convert::Outputs { albedo, specular, normals, hit, reactive } = match made {
            Ok(m) => m,
            Err(why) => return fallback(&why),
        };
        crate::barriers::record_textures(&list.list, &ngx_brackets.to_srv);
        return Some(Guides {
            albedo,
            specular,
            normals,
            roughness: None,
            hit,
            reactive,
            specular_mv,
            packed: true,
            converted: true,
            view,
            restore: ngx_brackets.back,
            _held: held,
        });
    }
    let mut slot_tex = |slot: usize, name: &str, allowed_formats: Option<&[u32]>| -> Result<ID3D12Resource, String> {
        let &(addr, gen_id) = bound.slots.get(slot).ok_or_else(|| format!("{name}: slot {slot} missing"))?;
        prepared_texture(list, addr, gen_id, name, &mut held, &mut ngx_brackets, render, allowed_formats)
    };
    let albedo = match slot_tex(map.albedo, "albedo", None) {
        Ok(t) => t,
        Err(why) => return fallback(&why),
    };
    let specular = match slot_tex(map.specular, "specular", None) {
        Ok(t) => t,
        Err(why) => return fallback(&why),
    };
    let normals = match slot_tex(map.normals, "normals", None) {
        Ok(t) => t,
        Err(why) => return fallback(&why),
    };
    let roughness = match map.roughness {
        Roughness::Packed => None,
        Roughness::Slot(s) | Roughness::Gloss(s) => match slot_tex(s, "roughness", None) {
            Ok(t) => Some(t),
            Err(why) => return fallback(&why),
        },
    };
    let specular_mv = map
        .specular_motion
        .and_then(|s| slot_tex(s, "specular motion vectors", Some(&SPECULAR_MV_FORMATS)).ok());
    let hit = hit_tex;
    crate::barriers::sync_before_shader_read_on(&list.list);
    crate::barriers::record_textures(&list.list, &ngx_brackets.to_srv);
    Some(Guides {
        albedo,
        specular,
        normals,
        roughness,
        hit,
        reactive: None,
        specular_mv,
        packed: map.roughness == Roughness::Packed,
        converted: false,
        view,
        restore: ngx_brackets.back,
        _held: held,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn built_in_map_matches_default_gbuffer() {
        let map = Map::parse(BUILT_IN).unwrap();
        assert_eq!(map.pass, vec![29, 28, 28, 28, 34, 28]);
        assert_eq!((map.albedo, map.specular, map.normals), (0, 2, 1));
        assert_eq!(
            (map.normals_kind, map.specular_kind, map.roughness),
            (Normals::Oct24, Specular::F0Squared, Roughness::Gloss(1))
        );
        assert!(map.converts());
        assert_eq!(map.roughness_slot(), 1);
    }

    #[test]
    fn status_tracks_the_current_denoiser_and_request() {
        assert!(requested_status(true, 1, 0, 1).contains("refused"));
        assert!(requested_status(true, 2, 1, 1).contains("refused"));
        assert!(requested_status(false, 1, 1, 2).starts_with("DLSS SR fallback"));
        assert!(requested_status(false, 2, 2, 2).starts_with("Active"));
    }

    #[test]
    fn switching_triggers_reset_only_when_changing_mode() {
        LAST_TAKEN.store(0, Relaxed);
        assert!(!switching(true) && !switching(false));
        took(false);
        assert!(!switching(false));
        assert!(switching(true));
        took(true);
        assert!(!switching(true));
        assert!(switching(false));
        LAST_TAKEN.store(0, Relaxed);
    }

    #[test]
    fn default_rr_preset_is_f() {
        assert_eq!(preset(), 6);
    }

    #[test]
    fn view_world_to_view_maps_camera_position_to_origin() {
        // 90-deg yaw rotation around Z: view_to_world rows, world_to_view = transpose.
        let r = [
            [0.0f32, -1.0, 0.0, 0.0],
            [1.0, 0.0, 0.0, 0.0],
            [0.0, 0.0, 1.0, 0.0],
            [0.0, 0.0, 0.0, 1.0],
        ];
        let inv = [
            [0.0f32, 1.0, 0.0, 0.0],
            [-1.0, 0.0, 0.0, 0.0],
            [0.0, 0.0, 1.0, 0.0],
            [0.0, 0.0, 0.0, 1.0],
        ];
        let pos = [12.5f32, -34.25, 7.75];
        let mut words = vec![0u32; 51];
        for row in 0..4 {
            for col in 0..4 {
                words[row * 4 + col] = r[row][col].to_bits();
                words[32 + row * 4 + col] = inv[row][col].to_bits();
            }
        }
        words[16] = 1.0f32.to_bits();
        words[21] = 1.0f32.to_bits();
        words[48] = pos[0].to_bits();
        words[49] = pos[1].to_bits();
        words[50] = pos[2].to_bits();

        let view = View::of_constants(&words).expect("valid camera constants");
        let p = [pos[0], pos[1], pos[2], 1.0f32];
        let mut transformed = [0.0f32; 4];
        for j in 0..4 {
            transformed[j] = (0..4).map(|i| p[i] * view.world_to_view[i][j]).sum();
        }
        for (actual, expected) in transformed.iter().zip([0.0f32, 0.0, 0.0, 1.0]) {
            assert!((actual - expected).abs() < 1e-5, "got {transformed:?}");
        }
    }

    #[test]
    fn hit_formats_accept_r16g16_float_only_when_converting() {
        assert!(hit_formats_for(true).contains(&34));
        assert!(hit_formats_for(true).contains(&33));
        assert!(hit_formats_for(true).contains(&41));
        assert!(hit_formats_for(true).contains(&54));
        assert!(!hit_formats_for(false).contains(&34));
        assert!(hit_formats_for(false).contains(&41));
        assert!(hit_formats_for(false).contains(&54));
    }

    static TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn view_freshness_and_reset_guides_clear_stale_state() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        assert!(is_fresh(100, 100));
        assert!(is_fresh(100 + FRESH_FRAMES, 100));
        assert!(!is_fresh(100 + FRESH_FRAMES + 1, 100));
        assert!(is_fresh(99, 100));

        let dummy = View {
            world_to_view: [[1.0, 0.0, 0.0, 0.0]; 4],
            view_to_world: [[1.0, 0.0, 0.0, 0.0]; 4],
            position: [0.0; 3],
            scale: [1.0, 1.0],
        };
        *VIEW.lock().unwrap_or_else(|e| e.into_inner()) = Some((dummy, 100));
        *HIT.lock().unwrap_or_else(|e| e.into_inner()) = Some((0x1234, 1, 100));
        reset_guides(true);
        assert!(VIEW.lock().unwrap_or_else(|e| e.into_inner()).is_none());
        assert!(HIT.lock().unwrap_or_else(|e| e.into_inner()).is_none());
    }

    #[test]
    fn bypass_gate_tracks_frame_expiry_reset_generation_and_disarm() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut gate = BypassGate::new();
        assert!(!gate.active_at(10));

        // Reset frame does not arm and advances reset generation.
        let epoch0 = gate.epoch;
        gate.arm(true, epoch0, 10);
        assert!(!gate.active_at(10));
        assert!(!gate.active_at(11));
        assert_ne!(gate.epoch, epoch0);

        // Steady-state RR evaluation at frame 10 arms for frame 10 and 11,
        // and automatically expires if frame 11 is skipped (frame 12).
        let epoch1 = gate.epoch;
        gate.arm(false, epoch1, 10);
        assert!(gate.active_at(10));
        assert!(gate.active_at(11));
        assert!(!gate.active_at(12));
        assert!(!gate.active_at(9));

        // Concurrent invalidation between snapshot and arm prevents arming.
        let stale_epoch = gate.epoch;
        gate.disarm();
        assert!(!gate.active_at(11));
        gate.arm(false, stale_epoch, 11);
        assert!(!gate.active_at(11));
        assert!(!gate.active_at(12));

        // Fresh generation after disarm arms cleanly, then explicit disarm clears it.
        let epoch2 = gate.epoch;
        gate.arm(false, epoch2, 20);
        assert!(gate.active_at(21));
        gate.disarm();
        assert!(!gate.active_at(21));
    }

    #[test]
    fn bypass_pso_load_skips_non_rr_runs_unless_env_forced() {
        // Default raw-4K / non-RR run: bypass_asked=true, rr_asked=false, dlss_active=false, env=None -> false (0 PSOs loaded).
        assert!(!resolve_bypass_pso_load(true, false, false, None));
        // Saved ray_reconstruction=on in settings.ini with LARP_UPSCALER=off (or FSR/XeSS): dlss_active=false -> false (0 PSOs loaded).
        assert!(!resolve_bypass_pso_load(true, true, false, None));
        // DLSS + RR enabled with default bypass: loads 10 bypass PSOs.
        assert!(resolve_bypass_pso_load(true, true, true, None));
        // Explicit LARP_RR_BYPASS=0 disables even when DLSS + RR are on.
        assert!(!resolve_bypass_pso_load(false, true, true, Some(false)));
        // Explicit LARP_RR_BYPASS=1 preloads even when RR/DLSS start off (for live F10 RR enable).
        assert!(resolve_bypass_pso_load(true, false, false, Some(true)));
        // Settings override off still overrides env=Some(true).
        assert!(!resolve_bypass_pso_load(false, true, true, Some(true)));
    }
}
