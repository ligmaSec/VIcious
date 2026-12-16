//! HDR output: the title told that the display is in HDR mode, its planes
//! presented through an HDR10 swap chain (ST 2084, BT.2020).
//!
//! The title asks for HDR mode once, as its device starts
//! (`XDisplayTryEnableHdrMode`, `larp-hle` `display`), before the swap chain
//! exists; with HDR mode on it takes the luminance it is told as the
//! display's (its tonemapper's peak) and may render its picture in 10-bit or
//! half-float formats, presenting each plane with a colour space
//! (`D3D12XBOX_PRESENT_PLANE_PARAMETERS::ColorSpace`, `crate::queue`).
//!
//! Here every present is drawn by one pass (`hdr/composite.hlsl`): each
//! plane decoded by its colour space, the picture scaled to paper white (and,
//! with PsychoV, already tonemapped in the scene composite), the planes over it blended in SDR
//! gamma relative to the interface's white, and the result written as PQ.
//! The same pass writes SDR where the swap chain refuses HDR10, the
//! picture's highlights rolled off into SDR's range, so a title told HDR is
//! never shown with the wrong encoding.
//!
//! Settings (the layer's settings file and menu, `larp-hle` `settings`;
//! the `LARP_*` variable of each wins over both):
//!
//! - `hdr` (`LARP_HDR`): `auto` (default; HDR where an output of the host
//!   reports the HDR10 colour space: on Wine, its Wayland driver with the
//!   compositor's HDR on), `on`, `off`. Taken at the title's asking, once.
//! - `hdr_tonemapper` (`LARP_HDR_TONEMAP`): `title` (default) or
//!   `psychov` (experimental scene replacement in final composite
//!   7c649c422f6208e4, bypassing its final tone/output LUT).
//! - `hdr_peak` (`LARP_HDR_PEAK`): the display's peak in nits, 1000.
//! - `hdr_paper_white` (`LARP_HDR_PAPER_WHITE`): nits of SDR white, 203
//!   (BT.2408).
//! - `LARP_HDR_UI_WHITE` alone: nits of the interface's white; paper white.
//!
//! The last three change while the title runs: the pass and the swap
//! chain's metadata at the next present, and the peak the title tonemaps
//! for through its own settings ([`title_peak`], written by `larp-hle`).

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::Interface;

/// The swap chain's format while HDR output is on.
pub(crate) const FORMAT: DXGI_FORMAT = DXGI_FORMAT_R10G10B10A2_UNORM;

/// The nits an HDR picture's diffuse white is taken to be at (BT.2408's
/// reference white): what paper white scales from.
const REFERENCE: f32 = 203.0;

/// The gamma SDR planes are decoded and blended with.
const SDR_GAMMA: f32 = 2.2;

/// The defaults of the peak and paper white, in nits.
pub const DEFAULT_PEAK: f32 = 1000.0;
pub const DEFAULT_PAPER_WHITE: f32 = REFERENCE;

/// Live controls in the final composite replacement's unused user words.
pub(crate) const USER_SCENE_HDR: u32 = 0x10a;

pub(crate) fn scene_word(word: u32) -> u32 {
    let c = look();
    match word {
        // Bit 0: scene PsychoV; bits 1 and 2: the vignettes removed
        // (`crate::vignette`), which do not depend on HDR.
        0 => u32::from(active() && c.tonemapper == Tonemapper::PsychoV) | crate::vignette::off() << 1,
        // Title-encoding peak in units of 203 nits, matching `title_peak()`
        // so PsychoV stays inside the 10,000-nit PQ ceiling before the title's
        // HDR blit encodes it.
        1 => (title_peak_for(c) / REFERENCE).to_bits(),
        _ => 0,
    }
}

const VS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/hdr_vs.dxil"));
const PS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/hdr_ps.dxil"));

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tonemapper {
    /// The title's own, told the peak.
    Title,
    /// RenoDX's PsychoV (test 17) in the final scene composite (experimental).
    PsychoV,
}

/// What the settings ask for: HDR mode (0 off, 1 on, 2 auto), the
/// tonemapper (0 the title's, 1 PsychoV), the peak and paper white (an
/// `f32`'s bits).
static MODE: AtomicU32 = AtomicU32::new(2);
static TONEMAPPER: AtomicU32 = AtomicU32::new(0);
static PEAK: AtomicU32 = AtomicU32::new(DEFAULT_PEAK.to_bits());
static PAPER_WHITE: AtomicU32 = AtomicU32::new(DEFAULT_PAPER_WHITE.to_bits());
/// Changes of the look since the start: the swap chain's metadata is set
/// again when it has seen fewer.
static CHANGES: AtomicU64 = AtomicU64::new(0);

/// Asks for HDR mode: 0 off, 1 on, 2 (and `None`) where the host's display
/// is in HDR mode. Taken when the title asks, once.
pub fn ask_mode(mode: Option<u32>) {
    MODE.store(mode.unwrap_or(2).min(2), Ordering::Relaxed);
    if ENABLED.get().is_some() {
        tracing::info!("HDR: output mode changed; it takes effect at the next start");
    }
}

/// Asks for a tonemapper: 0 (and `None`) the title's, 1 PsychoV.
pub fn ask_tonemapper(tonemapper: Option<u32>) {
    if TONEMAPPER.swap(tonemapper.unwrap_or(0).min(1), Ordering::Relaxed) != tonemapper.unwrap_or(0).min(1) {
        changed();
    }
}

/// Asks for a peak in nits (`None`: 1000), 100 to 10,000.
pub fn ask_peak(nits: Option<f64>) {
    let v = nits.map_or(DEFAULT_PEAK, |n| (n as f32).clamp(100.0, 10000.0));
    if PEAK.swap(v.to_bits(), Ordering::Relaxed) != v.to_bits() {
        changed();
    }
}

/// Asks for a paper white in nits (`None`: 203), 80 to 1000.
pub fn ask_paper_white(nits: Option<f64>) {
    let v = nits.map_or(DEFAULT_PAPER_WHITE, |n| (n as f32).clamp(80.0, 1000.0));
    if PAPER_WHITE.swap(v.to_bits(), Ordering::Relaxed) != v.to_bits() {
        changed();
    }
}

fn changed() {
    CHANGES.fetch_add(1, Ordering::Relaxed);
    if active() {
        let l = look();
        tracing::info!(
            tonemapper = ?l.tonemapper,
            peak = l.peak,
            paper_white = l.paper_white,
            title_peak = title_peak(),
            "HDR: the look changed"
        );
        psychov_said();
    }
}

/// Explain the scope of the experimental scene replacement once.
fn psychov_said() {
    static ONCE: AtomicBool = AtomicBool::new(false);
    if look().tonemapper == Tonemapper::PsychoV && !ONCE.swap(true, Ordering::Relaxed) {
        tracing::warn!(
            "HDR: PsychoV scene replacement is experimental: the main composite uses title-anchored LMS grading; other variants retain the title curve (said once)"
        );
    }
}

/// How the picture is mapped to the display, as asked now.
#[derive(Clone, Copy, Debug)]
pub struct Look {
    pub tonemapper: Tonemapper,
    pub peak: f32,
    pub paper_white: f32,
    pub ui_white: f32,
}

/// `LARP_HDR_UI_WHITE`, read once.
fn ui_white_fixed() -> Option<f32> {
    static FIXED: OnceLock<Option<f32>> = OnceLock::new();
    *FIXED.get_or_init(|| {
        let text = std::env::var("LARP_HDR_UI_WHITE").ok()?;
        match text.trim().parse::<f32>() {
            Ok(v) if v.is_finite() => Some(v.clamp(80.0, 1000.0)),
            _ => {
                tracing::warn!(value = text, "HDR: LARP_HDR_UI_WHITE is not a number; paper white is used");
                None
            }
        }
    })
}

/// The look asked for now.
pub fn look() -> Look {
    let paper_white = f32::from_bits(PAPER_WHITE.load(Ordering::Relaxed));
    Look {
        tonemapper: if TONEMAPPER.load(Ordering::Relaxed) == 1 { Tonemapper::PsychoV } else { Tonemapper::Title },
        peak: f32::from_bits(PEAK.load(Ordering::Relaxed)).max(paper_white),
        paper_white,
        ui_white: ui_white_fixed().unwrap_or(paper_white),
    }
}

/// Whether the pass was compiled (`build.rs`: not without dxc).
fn compiled() -> bool {
    !VS.is_empty() && !PS.is_empty()
}

/// Whether the title is in HDR mode: decided once, at its asking (or at the
/// first present, if it never asks: then not).
static ENABLED: OnceLock<bool> = OnceLock::new();

/// Why HDR output is off, for the menu.
static OFF_BECAUSE: OnceLock<&'static str> = OnceLock::new();

/// Decides HDR mode, once, and says whether it is on: what the title's
/// `XDisplayTryEnableHdrMode` answers.
pub fn enable() -> bool {
    *ENABLED.get_or_init(|| {
        let off = |why: &'static str| {
            let _ = OFF_BECAUSE.set(why);
            false
        };
        let on = match MODE.load(Ordering::Relaxed) {
            0 => off("off"),
            _ if !compiled() => {
                tracing::warn!("HDR: off, the layer was built without its HDR pass (no dxc at build time)");
                off("built without the HDR pass")
            }
            1 => true,
            _ => {
                let found = host_output_hdr();
                if found.is_none() {
                    tracing::info!(
                        "HDR: off, no output of the host is in HDR mode (on Linux: Wine's Wayland driver, with the compositor's HDR on; or LARP_HDR=on)"
                    );
                    off("no display in HDR mode (WAYLAND=1 and the compositor's HDR on?)")
                } else {
                    true
                }
            }
        };
        if on {
            let l = look();
            tracing::info!(
                paper_white = l.paper_white,
                ui_white = l.ui_white,
                peak = l.peak,
                tonemapper = ?l.tonemapper,
                title_peak = title_peak(),
                "HDR: on; the title renders HDR and the layer presents HDR10"
            );
            psychov_said();
        }
        on
    })
}

/// Whether presents go through the HDR pass.
pub fn active() -> bool {
    ENABLED.get().copied().unwrap_or(false)
}

/// Short HDR + tonemapper label for the performance overlay.
pub(crate) fn overlay_label() -> &'static str {
    if !active() || !HDR10.load(Ordering::Relaxed) {
        return "SDR";
    }
    match look().tonemapper {
        Tonemapper::Title => "HDR10",
        Tonemapper::PsychoV => "HDR10 PsychoV",
    }
}

/// How HDR output stands, a line for the menu.
pub fn status() -> String {
    match ENABLED.get() {
        None => "decided when the title starts its device".to_owned(),
        Some(false) => format!("off: {}", OFF_BECAUSE.get().copied().unwrap_or("off")),
        // One line of the menu: 74 characters at most.
        Some(true) => {
            let l = look();
            let shown = if HDR10.load(Ordering::Relaxed) { "HDR10" } else { "SDR (no HDR10 here)" };
            match l.tonemapper {
                Tonemapper::Title => format!("{shown}; peak {:.0}, paper white {:.0} nits", l.peak, l.paper_white),
                Tonemapper::PsychoV => {
                    format!("{shown}; PsychoV scene (exp.); peak {:.0}, paper white {:.0}", l.peak, l.paper_white)
                }
            }
        }
    }
}

fn title_peak_for(l: Look) -> f32 {
    (l.peak * REFERENCE / l.paper_white).min(10000.0)
}

/// The peak the title is to tonemap for, in nits: the pass scales an HDR
/// picture by paper white / [`REFERENCE`], so the peak divided by that. The
/// same luminance is retained for scene variants using the title's curve.
pub fn title_peak() -> f32 {
    title_peak_for(look())
}

/// The luminance the title is told the display has at its asking (min,
/// max, max full frame; `XDisplayHdrModeInfo`).
pub fn title_luminance() -> (f32, f32, f32) {
    let max = title_peak();
    (0.0, max, max)
}

/// The peak luminance of the first output of the host in the HDR10 colour
/// space, if one is.
fn host_output_hdr() -> Option<f32> {
    // SAFETY: plain object creation and queries.
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        for a in 0.. {
            let Ok(adapter) = factory.EnumAdapters1(a) else { break };
            for o in 0.. {
                let Ok(output) = adapter.EnumOutputs(o) else { break };
                let Ok(desc) = output.cast::<IDXGIOutput6>().and_then(|o| o.GetDesc1()) else { continue };
                tracing::debug!(
                    adapter = a,
                    output = o,
                    colour_space = desc.ColorSpace.0,
                    max_luminance = desc.MaxLuminance,
                    max_full_frame = desc.MaxFullFrameLuminance,
                    bits = desc.BitsPerColor,
                    "HDR: a host output"
                );
                if desc.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020 {
                    tracing::info!(
                        max_luminance = desc.MaxLuminance,
                        "HDR: the host's output is in HDR mode (its reported peak; LARP_HDR_PEAK sets the one used)"
                    );
                    return Some(desc.MaxLuminance);
                }
            }
        }
        None
    }
}

/// Whether the swap chain presents HDR10; false: the pass writes SDR.
static HDR10: AtomicBool = AtomicBool::new(false);
/// The changes of the look the swap chain's metadata was set for.
static METADATA_FOR: AtomicU64 = AtomicU64::new(0);

/// Sets the swap chain's HDR10 metadata again where the look changed since
/// it was set: at each present under HDR output. The colour space is not
/// asked for again here ([`prepare`]: at the swap chain's making and after
/// each resize). The caller keeps the swap chain's other presents away
/// (`crate::dlssfg::held_still`).
pub(crate) fn refresh(swap_chain: &IDXGISwapChain3) {
    if look_changed() {
        if HDR10.load(Ordering::Relaxed) {
            metadata(swap_chain);
        } else {
            METADATA_FOR.store(CHANGES.load(Ordering::Relaxed), Ordering::Relaxed);
        }
    }
}

/// Whether the look changed since the swap chain's metadata was set.
pub(crate) fn look_changed() -> bool {
    METADATA_FOR.load(Ordering::Relaxed) != CHANGES.load(Ordering::Relaxed)
}

/// Sets the swap chain's colour space and metadata for HDR10, at its making
/// and after each resize. False if it cannot present HDR10: then it is set
/// to SDR's colour space, whatever it had before, and the pass writes SDR
/// (said once).
pub(crate) fn prepare(swap_chain: &IDXGISwapChain3) -> bool {
    let space = DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020;
    // SAFETY: our swap chain.
    let set = unsafe {
        swap_chain
            .CheckColorSpaceSupport(space)
            .ok()
            .filter(|s| s & DXGI_SWAP_CHAIN_COLOR_SPACE_SUPPORT_FLAG_PRESENT.0 as u32 != 0)
            .is_some()
            && swap_chain.SetColorSpace1(space).is_ok()
    };
    let was = HDR10.swap(set, Ordering::Relaxed);
    if !set {
        // What the pass writes from here on is SDR: a swap chain that
        // presented HDR10 until now must not take it for PQ.
        // SAFETY: our swap chain.
        let sdr = unsafe { swap_chain.SetColorSpace1(DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709) };
        if was && sdr.is_err() {
            // It takes neither: it keeps the colour space it had, and the
            // pass goes on writing PQ for it.
            HDR10.store(true, Ordering::Relaxed);
            tracing::warn!("HDR: the swap chain takes neither HDR10 nor SDR's colour space again; HDR10 is still written");
            metadata(swap_chain);
            return true;
        }
        if was {
            // SAFETY: our swap chain.
            let _ = swap_chain
                .cast::<IDXGISwapChain4>()
                .and_then(|s| unsafe { s.SetHDRMetaData(DXGI_HDR_METADATA_TYPE_NONE, None) });
        }
        METADATA_FOR.store(CHANGES.load(Ordering::Relaxed), Ordering::Relaxed);
        static ONCE: AtomicBool = AtomicBool::new(false);
        if was || !ONCE.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                sdr_colour_space = sdr.is_ok(),
                "HDR: the swap chain cannot present HDR10 (is the compositor's HDR on, and Wine's Wayland driver in use?); the title's HDR picture is rolled off to SDR"
            );
        }
        return false;
    }
    let meta = metadata(swap_chain);
    if !was {
        tracing::info!(metadata = meta, peak = look().peak, "HDR: the swap chain presents HDR10 (ST 2084, BT.2020)");
    }
    true
}

/// Sets the swap chain's HDR10 metadata for the look as it is now; whether
/// it took it.
fn metadata(swap_chain: &IDXGISwapChain3) -> bool {
    METADATA_FOR.store(CHANGES.load(Ordering::Relaxed), Ordering::Relaxed);
    let c = look();
    // BT.2020 primaries and D65 in 0.00002 units; luminances in nits, the
    // least in 0.0001 nits. The brightest the pass writes is the peak, or
    // the interface's white where that is set above it.
    let metadata = DXGI_HDR_METADATA_HDR10 {
        RedPrimary: [35400, 14600],
        GreenPrimary: [8500, 39850],
        BluePrimary: [6550, 2300],
        WhitePoint: [15635, 16450],
        MaxMasteringLuminance: c.peak as u32,
        MinMasteringLuminance: 0,
        MaxContentLightLevel: c.peak.max(c.ui_white) as u16,
        MaxFrameAverageLightLevel: c.paper_white.min(c.peak) as u16,
    };
    // SAFETY: plain bytes of a plain structure for the call.
    let bytes = unsafe {
        std::slice::from_raw_parts(
            (&raw const metadata).cast::<u8>(),
            std::mem::size_of::<DXGI_HDR_METADATA_HDR10>(),
        )
    };
    // SAFETY: our swap chain.
    let meta = swap_chain
        .cast::<IDXGISwapChain4>()
        .and_then(|s| unsafe { s.SetHDRMetaData(DXGI_HDR_METADATA_TYPE_HDR10, Some(bytes)) });
    tracing::debug!(metadata = meta.is_ok(), peak = c.peak, "HDR: the swap chain's metadata set");
    meta.is_ok()
}

/// A plane the pass draws: a texture readable by pixel shaders, the format
/// it is viewed in, and the colour space (`DXGI_COLOR_SPACE_TYPE`) the title
/// presents it in.
pub(crate) type Plane<'a> = (&'a ID3D12Resource, DXGI_FORMAT, u32);

/// `DXGI_COLOR_SPACE_TYPE`'s RGB values, as the title gives them.
const SPACE_G22_P709: u32 = DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709.0 as u32;
const SPACE_G10_P709: u32 = DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709.0 as u32;
const SPACE_STUDIO_G22_P709: u32 = DXGI_COLOR_SPACE_RGB_STUDIO_G22_NONE_P709.0 as u32;
const SPACE_STUDIO_G22_P2020: u32 = DXGI_COLOR_SPACE_RGB_STUDIO_G22_NONE_P2020.0 as u32;
const SPACE_G2084_P2020: u32 = DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020.0 as u32;
const SPACE_STUDIO_G2084_P2020: u32 = DXGI_COLOR_SPACE_RGB_STUDIO_G2084_NONE_P2020.0 as u32;
const SPACE_G22_P2020: u32 = DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P2020.0 as u32;

/// The shader's `DECODE_*`.
const DECODE_G22_P709: u32 = 0;
const DECODE_G10_P709: u32 = 1;
const DECODE_G2084_P2020: u32 = 2;
const DECODE_G22_P2020: u32 = 3;
/// Studio range, of 10-bit codes (64 to 940) and of 8-bit ones (16 to 235).
const DECODE_STUDIO: u32 = 0x100;
const DECODE_STUDIO8: u32 = 0x200;

/// Whether a plane presented in `space` holds an HDR picture (ST 2084 or
/// linear): the one the pass lays first (`crate::queue`).
pub(crate) fn space_is_hdr(space: u32) -> bool {
    matches!(space, SPACE_G10_P709 | SPACE_G2084_P2020 | SPACE_STUDIO_G2084_P2020)
}

/// Whether a plane presented in `space` is encoded in ST 2084 (PQ), full
/// range.
pub(crate) fn space_is_full_pq(space: u32) -> bool {
    space == SPACE_G2084_P2020
}

/// How the pass decodes a plane (`DECODE_*` in the shader). A colour space
/// that is not one of the RGB ones here (the YCbCr ones, HLG) is decoded by
/// the plane's format, and said once.
fn decode(space: u32, format: DXGI_FORMAT) -> u32 {
    let studio = if format == DXGI_FORMAT_R10G10B10A2_UNORM { DECODE_STUDIO } else { DECODE_STUDIO8 };
    match space {
        SPACE_G2084_P2020 => DECODE_G2084_P2020,
        SPACE_STUDIO_G2084_P2020 => DECODE_G2084_P2020 | studio,
        SPACE_G10_P709 => DECODE_G10_P709,
        SPACE_G22_P2020 => DECODE_G22_P2020,
        SPACE_STUDIO_G22_P2020 => DECODE_G22_P2020 | studio,
        SPACE_STUDIO_G22_P709 if format != DXGI_FORMAT_R16G16B16A16_FLOAT => DECODE_G22_P709 | studio,
        other => {
            if other != SPACE_G22_P709 && other != SPACE_STUDIO_G22_P709 {
                static ONCE: AtomicBool = AtomicBool::new(false);
                if !ONCE.swap(true, Ordering::Relaxed) {
                    tracing::warn!(
                        colour_space = other,
                        format = format.0,
                        "HDR: a plane in a colour space the pass does not decode; it is decoded by its format (said once)"
                    );
                }
            }
            // A half-float plane said to be in gamma: taken as linear, as
            // half floats are on PC.
            if format == DXGI_FORMAT_R16G16B16A16_FLOAT { DECODE_G10_P709 } else { DECODE_G22_P709 }
        }
    }
}

fn spaces_changed(last: &mut Vec<u32>, spaces: impl Iterator<Item = u32> + Clone) -> bool {
    if last.iter().copied().eq(spaces.clone()) {
        return false;
    }
    last.clear();
    last.extend(spaces);
    true
}

/// Logs the colour spaces of a present's planes where they are not the
/// last ones logged.
fn spaces_said(planes: &[Plane]) {
    static LAST: Mutex<Vec<u32>> = Mutex::new(Vec::new());
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if spaces_changed(&mut last, planes.iter().map(|p| p.2)) {
        tracing::info!(spaces = ?*last, "HDR: the planes' colour spaces (DXGI_COLOR_SPACE_TYPE), the picture's first");
    }
}

/// The pass's constants, in the shader's order.
#[repr(C)]
#[derive(Clone, Copy)]
struct Constants {
    base_decode: u32,
    over_count: u32,
    over_decode: [u32; 2],
    paper_white: f32,
    ui_white: f32,
    peak: f32,
    reserved: u32,
    output: u32,
    reference: f32,
    sdr_gamma: f32,
    pad: u32,
}
const CONSTANTS: u32 = (std::mem::size_of::<Constants>() / 4) as u32;
const _: () = assert!(CONSTANTS == 12);

/// Planes a draw reads: the picture and two over it.
const PLANES: u32 = 3;
/// Draws whose views the heap holds at once, used as a ring: a draw's
/// views last until its list has run.
const DRAWS: u32 = 64;

struct Pass {
    views: ID3D12DescriptorHeap,
    cpu: usize,
    gpu: u64,
    step: u32,
    next: AtomicU32,
    root: ID3D12RootSignature,
    made: Mutex<Vec<(i32, Option<ID3D12PipelineState>)>>,
}

// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Pass {}
// SAFETY: as above.
unsafe impl Sync for Pass {}

fn pass(device: &ID3D12Device) -> Option<&'static Pass> {
    static PASS: OnceLock<Option<Pass>> = OnceLock::new();
    PASS.get_or_init(|| match Pass::new(device) {
        Ok(pass) => Some(pass),
        Err(e) => {
            tracing::error!(
                error = %e,
                "HDR: no pass to present with; the title's planes are shown as they are, undecoded (the picture's brightness and the interface's colours are wrong)"
            );
            None
        }
    })
    .as_ref()
}

impl Pass {
    fn new(device: &ID3D12Device) -> windows::core::Result<Pass> {
        let kind = D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV;
        let range = D3D12_DESCRIPTOR_RANGE {
            RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
            NumDescriptors: PLANES,
            BaseShaderRegister: 0,
            RegisterSpace: 0,
            OffsetInDescriptorsFromTableStart: 0,
        };
        let params = [
            D3D12_ROOT_PARAMETER {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
                Anonymous: D3D12_ROOT_PARAMETER_0 {
                    DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE { NumDescriptorRanges: 1, pDescriptorRanges: &range },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
            },
            D3D12_ROOT_PARAMETER {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
                Anonymous: D3D12_ROOT_PARAMETER_0 {
                    Constants: D3D12_ROOT_CONSTANTS { ShaderRegister: 0, RegisterSpace: 0, Num32BitValues: CONSTANTS },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
            },
        ];
        let sampler = D3D12_STATIC_SAMPLER_DESC {
            Filter: D3D12_FILTER_MIN_MAG_MIP_LINEAR,
            AddressU: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            AddressV: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            AddressW: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            ComparisonFunc: D3D12_COMPARISON_FUNC_NEVER,
            MaxLOD: f32::MAX,
            ShaderRegister: 0,
            RegisterSpace: 0,
            ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
            ..Default::default()
        };
        let desc = D3D12_ROOT_SIGNATURE_DESC {
            NumParameters: params.len() as u32,
            pParameters: params.as_ptr(),
            NumStaticSamplers: 1,
            pStaticSamplers: &sampler,
            Flags: D3D12_ROOT_SIGNATURE_FLAG_NONE,
        };
        // SAFETY: the description points at the live parameters, range and
        // sampler; the blob's bytes are used before it is dropped; plain
        // heap creation and queries.
        unsafe {
            let mut blob: Option<windows::Win32::Graphics::Direct3D::ID3DBlob> = None;
            D3D12SerializeRootSignature(&desc, D3D_ROOT_SIGNATURE_VERSION_1, &mut blob, None)?;
            let blob = blob.ok_or_else(windows::core::Error::empty)?;
            let bytes = std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize());
            let root: ID3D12RootSignature = device.CreateRootSignature(0, bytes)?;
            let views: ID3D12DescriptorHeap = device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: kind,
                NumDescriptors: PLANES * DRAWS,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })?;
            Ok(Pass {
                cpu: views.GetCPUDescriptorHandleForHeapStart().ptr,
                gpu: views.GetGPUDescriptorHandleForHeapStart().ptr,
                step: device.GetDescriptorHandleIncrementSize(kind),
                views,
                next: AtomicU32::new(0),
                root,
                made: Mutex::default(),
            })
        }
    }

    /// The pipeline that draws into a target of `format`.
    fn pipeline(&self, device: &ID3D12Device, format: DXGI_FORMAT) -> Option<ID3D12PipelineState> {
        let mut made = self.made.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, pipeline)) = made.iter().find(|m| m.0 == format.0) {
            return pipeline.clone();
        }
        let pipeline = match self.make(device, format) {
            Ok(pipeline) => Some(pipeline),
            Err(e) => {
                tracing::error!(
                    error = %e,
                    format = format.0,
                    "HDR: no pipeline for the pass; the title's planes are shown as they are, undecoded (the picture's brightness and the interface's colours are wrong)"
                );
                None
            }
        };
        made.push((format.0, pipeline.clone()));
        pipeline
    }

    fn make(&self, device: &ID3D12Device, format: DXGI_FORMAT) -> windows::core::Result<ID3D12PipelineState> {
        let code = |bytes: &[u8]| D3D12_SHADER_BYTECODE { pShaderBytecode: bytes.as_ptr().cast(), BytecodeLength: bytes.len() };
        let mut blending = D3D12_BLEND_DESC::default();
        blending.RenderTarget[0].RenderTargetWriteMask = D3D12_COLOR_WRITE_ENABLE_ALL.0 as u8;
        let mut targets = [DXGI_FORMAT_UNKNOWN; 8];
        targets[0] = format;
        // SAFETY: the description points at live data through the call.
        unsafe {
            let desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&self.root),
                VS: code(VS),
                PS: code(PS),
                BlendState: blending,
                SampleMask: u32::MAX,
                RasterizerState: D3D12_RASTERIZER_DESC {
                    FillMode: D3D12_FILL_MODE_SOLID,
                    CullMode: D3D12_CULL_MODE_NONE,
                    DepthClipEnable: true.into(),
                    ..Default::default()
                },
                PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
                NumRenderTargets: 1,
                RTVFormats: targets,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                ..Default::default()
            };
            device.CreateGraphicsPipelineState(&desc)
        }
    }
}

/// Records into `list`, a list of the layer's own, the draw of `planes`
/// (the picture first, the others over it in order, two at most) over all
/// of `back`, a render target of `size` and `format`. Sets the list's
/// descriptor heap, root signature, pipeline, target, viewport, scissor and
/// topology and puts none of them back. False if nothing was drawn (the
/// pass or its pipeline could not be made, which is said): the caller then
/// draws the planes as it does without HDR output, undecoded, so that a
/// picture is shown at all.
pub(crate) fn record(
    host: &crate::host::Host,
    list: &ID3D12GraphicsCommandList,
    back: &ID3D12Resource,
    size: [u32; 2],
    format: DXGI_FORMAT,
    planes: &[Plane],
) -> bool {
    record_inner(host, list, back, size, format, planes, true)
}

/// Like [`record`] for an auxiliary single-plane HUD-less render target (e.g.
/// DLSS-G's `hudless` buffer, or XeSS frame generation's HUD-less colour in
/// `crate::xefg`): skips [`spaces_said`] logging so alternating
/// `[base]` and `[base, ui...]` presents do not log twice every frame.
pub(crate) fn record_hudless(
    host: &crate::host::Host,
    list: &ID3D12GraphicsCommandList,
    back: &ID3D12Resource,
    size: [u32; 2],
    format: DXGI_FORMAT,
    plane: Plane,
) -> bool {
    record_inner(host, list, back, size, format, &[plane], false)
}

fn record_inner(
    host: &crate::host::Host,
    list: &ID3D12GraphicsCommandList,
    back: &ID3D12Resource,
    size: [u32; 2],
    format: DXGI_FORMAT,
    planes: &[Plane],
    log_spaces: bool,
) -> bool {
    let Some((base, overs)) = planes.split_first() else { return false };
    let Some(pass) = pass(&host.device) else { return false };
    let Some(pipeline) = pass.pipeline(&host.device, format) else { return false };
    if overs.len() > 2 {
        static ONCE: AtomicBool = AtomicBool::new(false);
        if !ONCE.swap(true, Ordering::Relaxed) {
            tracing::warn!(planes = planes.len(), "HDR: more than three planes; the later ones are not shown (said once)");
        }
    }
    if log_spaces {
        spaces_said(planes);
    }
    let c = look();
    let hdr10 = HDR10.load(Ordering::Relaxed);
    if overs.iter().take(2).any(|o| decode(o.2, o.1) & (DECODE_STUDIO | DECODE_STUDIO8) != 0) {
        static ONCE: AtomicBool = AtomicBool::new(false);
        if !ONCE.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                "HDR: a plane over the picture is in a studio range colour space; it is taken as full range, its colours being weighted by its alpha (said once)"
            );
        }
    }
    let constants = Constants {
        base_decode: decode(base.2, base.1),
        over_count: overs.len().min(2) as u32,
        over_decode: [
            overs.first().map_or(0, |o| decode(o.2, o.1)),
            overs.get(1).map_or(0, |o| decode(o.2, o.1)),
        ],
        paper_white: c.paper_white,
        // In SDR the interface's white is the picture's: SDR has one white.
        ui_white: if hdr10 { c.ui_white } else { c.paper_white },
        peak: c.peak,
        // PsychoV runs in the scene composite, before the title's final LUT.
        // Other scene shader variants keep the title's curve for now.
        reserved: 0,
        output: u32::from(!hdr10),
        reference: REFERENCE,
        sdr_gamma: SDR_GAMMA,
        pad: 0,
    };
    let first = (pass.next.fetch_add(1, Ordering::Relaxed) % DRAWS) * PLANES;
    // SAFETY: an open list; slots of our heap; live resources and objects
    // (the pass's own live as long as the process).
    unsafe {
        for i in 0..PLANES {
            let cpu = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: pass.cpu + ((first + i) * pass.step) as usize };
            let plane = planes.get(i as usize);
            let view = D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: plane.map_or(DXGI_FORMAT_R8G8B8A8_UNORM, |p| p.1),
                ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    Texture2D: D3D12_TEX2D_SRV { MostDetailedMip: 0, MipLevels: 1, ..Default::default() },
                },
            };
            host.device.CreateShaderResourceView(plane.map(|p| p.0), Some(&view), cpu);
            crate::shows::wrote(cpu, plane.map(|p| p.0), "as the HDR pass's view of a plane");
        }
        let gpu = D3D12_GPU_DESCRIPTOR_HANDLE { ptr: pass.gpu + u64::from(first * pass.step) };
        let target = host.rtv(0, Some(back), None);
        list.SetDescriptorHeaps(&[Some(pass.views.clone())]);
        list.SetGraphicsRootSignature(&pass.root);
        list.SetPipelineState(&pipeline);
        list.SetGraphicsRootDescriptorTable(0, gpu);
        list.SetGraphicsRoot32BitConstants(1, CONSTANTS, (&raw const constants).cast(), 0);
        list.OMSetRenderTargets(1, Some(&target), false, None);
        list.RSSetViewports(&[D3D12_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: size[0] as f32,
            Height: size[1] as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        }]);
        list.RSSetScissorRects(&[RECT { left: 0, top: 0, right: size[0] as i32, bottom: size[1] as i32 }]);
        list.IASetPrimitiveTopology(windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY(4));
        list.DrawInstanced(3, 1, 0, 0);
    }
    true
}

/// The 10-bit codes of the 8-bit grey values of the layer's own panels
/// (`crate::overlay`) in the HDR10 back buffer: their white at the
/// interface's white. A colour that is not a grey goes by [`panel_colour`].
pub(crate) fn panel_codes() -> [u16; 256] {
    static CODES: Mutex<Option<(u32, [u16; 256])>> = Mutex::new(None);
    let white = look().ui_white;
    let mut made = CODES.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((for_white, codes)) = *made
        && for_white == white.to_bits()
    {
        return codes;
    }
    let mut codes = [0; 256];
    for (i, code) in codes.iter_mut().enumerate() {
        let linear = (i as f32 / 255.0).powf(SDR_GAMMA);
        *code = (pq(linear * white) * 1023.0).round() as u16;
    }
    *made = Some((white.to_bits(), codes));
    codes
}

/// BT.709 primaries to BT.2020's, linear light (the shader's matrix).
const BT709_TO_BT2020: [[f32; 3]; 3] =
    [[0.627_403_9, 0.329_283, 0.043_313_1], [0.069_097_3, 0.919_540_4, 0.011_362_3], [0.016_391_4, 0.088_013_3, 0.895_595_3]];
/// And back.
const BT2020_TO_BT709: [[f32; 3]; 3] =
    [[1.660_491, -0.587_641_1, -0.072_849_9], [-0.124_550_5, 1.132_899_9, -0.008_349_4], [-0.018_150_8, -0.100_578_9, 1.118_729_7]];

fn mul(m: &[[f32; 3]; 3], c: [f32; 3]) -> [f32; 3] {
    [0usize, 1, 2].map(|i| m[i][0] * c[0] + m[i][1] * c[1] + m[i][2] * c[2])
}

/// The texel of the HDR10 back buffer (ten bits a colour of PQ, BT.2020, the
/// two alpha bits set) for a panel's 8-bit sRGB colour, its white at the
/// interface's white.
pub(crate) fn panel_colour(r: u8, g: u8, b: u8) -> u32 {
    let white = look().ui_white;
    let linear = [r, g, b].map(|v| (f32::from(v) / 255.0).powf(SDR_GAMMA));
    let [r, g, b] = mul(&BT709_TO_BT2020, linear).map(|v| (pq(v.max(0.0) * white) * 1023.0).round() as u32);
    r | g << 10 | b << 20 | 3 << 30
}

/// What the encoding of the layer's panels in an `R10G10B10A2` back buffer
/// goes by beside its format: a panel drawn for one is drawn again for
/// another (`crate::overlay`).
pub(crate) fn panel_look() -> u32 {
    if back_is_pq() { look().ui_white.to_bits() } else { 0 }
}

/// Configured UI paper white in nits for both HDR10 PQ2020 and scRGB overlays.
pub(crate) fn ui_white_nits() -> f32 {
    look().ui_white
}

/// Whether the back buffer holds PQ: the layer's panels are encoded so.
pub(crate) fn back_is_pq() -> bool {
    active() && HDR10.load(Ordering::Relaxed)
}

const PQ_M1: f32 = 0.159_301_76;
const PQ_M2: f32 = 78.843_75;
const PQ_C1: f32 = 0.835_937_5;
const PQ_C2: f32 = 18.851_562;
const PQ_C3: f32 = 18.6875;

/// ST 2084: nits to a code value in [0, 1].
fn pq(nits: f32) -> f32 {
    let y = (nits / 10000.0).clamp(0.0, 1.0).powf(PQ_M1);
    ((PQ_C1 + PQ_C2 * y) / (1.0 + PQ_C3 * y)).powf(PQ_M2)
}

/// ST 2084: a code value in [0, 1] to nits.
fn pq_nits(code: f32) -> f32 {
    let p = code.clamp(0.0, 1.0).powf(1.0 / PQ_M2);
    ((p - PQ_C1).max(0.0) / (PQ_C2 - PQ_C3 * p)).powf(1.0 / PQ_M1) * 10000.0
}

/// The shader's `RollOff`: an HDR colour relative to its SDR white, at most
/// `top`, into SDR's range.
fn roll_off(c: [f32; 3], top: f32) -> [f32; 3] {
    const KNEE: f32 = 0.5;
    let y = 0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2];
    if y.is_nan() || y <= 0.0 {
        return [0.0; 3];
    }
    let mut mapped = y;
    if y > KNEE && top > 1.0 {
        let span = 1.0 - KNEE;
        let x = (y - KNEE) / span;
        let w = (top - KNEE) / span;
        mapped = KNEE + span * x * (1.0 + x / (w * w)) / (1.0 + x);
    }
    let mapped = mapped.min(1.0);
    let scaled = c.map(|v| v * (mapped / y));
    let hi = scaled[0].max(scaled[1]).max(scaled[2]);
    let lo = scaled[0].min(scaled[1]).min(scaled[2]);
    let mut keep = 1.0f32;
    if hi > 1.0 {
        keep = keep.min((1.0 - mapped) / (hi - mapped));
    }
    if lo < 0.0 {
        keep = keep.min(mapped / (mapped - lo));
    }
    scaled.map(|v| mapped + (v - mapped) * keep)
}

/// The HDR10 back buffer's texels as 8-bit SDR, for a saved frame
/// (`crate::capture`): the whole frame as it was written, the interface
/// with it, rolled off as the pass rolls off the picture where the swap
/// chain is SDR. Not what that SDR would have been: there the interface is
/// laid over the picture after the roll-off and keeps its white, which
/// cannot be told from the picture's here.
pub(crate) struct ToSdr {
    /// A 10-bit PQ code's nits.
    nits: Box<[f32; 1024]>,
    /// The 8-bit gamma code of a linear value in [0, 1], by its square root.
    codes: Box<[u8; 4096]>,
    paper_white: f32,
    top: f32,
}

impl ToSdr {
    pub(crate) fn new() -> Self {
        let l = look();
        let mut nits = Box::new([0.0; 1024]);
        for (i, n) in nits.iter_mut().enumerate() {
            *n = pq_nits(i as f32 / 1023.0);
        }
        let mut codes = Box::new([0; 4096]);
        for (i, code) in codes.iter_mut().enumerate() {
            let root = i as f32 / 4095.0;
            *code = ((root * root).powf(1.0 / SDR_GAMMA) * 255.0).round() as u8;
        }
        // Both tonemappers target the display peak; roll highlights down to SDR
        // from that ceiling.
        ToSdr { nits, codes, paper_white: l.paper_white, top: l.peak.max(l.ui_white) / l.paper_white }
    }

    /// An `R10G10B10A2` texel of the back buffer as 8-bit red, green, blue.
    pub(crate) fn rgb8(&self, texel: u32) -> [u8; 3] {
        let bt2020 = [texel, texel >> 10, texel >> 20].map(|v| self.nits[(v & 0x3FF) as usize]);
        let relative = mul(&BT2020_TO_BT709, bt2020).map(|v| v / self.paper_white);
        roll_off(relative, self.top).map(|v| self.codes[(v.clamp(0.0, 1.0).sqrt() * 4095.0).round() as usize])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pq_reference_points() {
        // 0, 100 and 203 nits, and 10,000 (BT.2100 / BT.2408 tables).
        assert!(pq(0.0) < 1e-6);
        assert!((pq(100.0) - 0.508).abs() < 0.001);
        assert!((pq(203.0) - 0.58).abs() < 0.001);
        assert!((pq(10000.0) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn pq_there_and_back() {
        for nits in [0.01, 1.0, 100.0, 203.0, 1000.0, 4000.0, 10000.0] {
            let back = pq_nits(pq(nits));
            assert!((back - nits).abs() <= nits * 0.001, "{nits} came back as {back}");
        }
    }

    #[test]
    fn colour_spaces_by_their_dxgi_numbers() {
        let ten = DXGI_FORMAT_R10G10B10A2_UNORM;
        assert_eq!(decode(12, ten), DECODE_G2084_P2020);
        assert_eq!(decode(14, ten), DECODE_G2084_P2020 | DECODE_STUDIO);
        assert_eq!(decode(17, ten), DECODE_G22_P2020);
        assert_eq!(decode(3, ten), DECODE_G22_P2020 | DECODE_STUDIO);
        assert_eq!(decode(2, ten), DECODE_G22_P709 | DECODE_STUDIO);
        assert_eq!(decode(2, DXGI_FORMAT_R8G8B8A8_UNORM), DECODE_G22_P709 | DECODE_STUDIO8);
        assert!(space_is_full_pq(12) && !space_is_full_pq(14));
        assert_eq!(decode(1, DXGI_FORMAT_R16G16B16A16_FLOAT), DECODE_G10_P709);
        assert_eq!(decode(0, ten), DECODE_G22_P709);
        assert_eq!(decode(0, DXGI_FORMAT_R16G16B16A16_FLOAT), DECODE_G10_P709);
        // 13 is a YCbCr space: not RGB PQ.
        assert_eq!(decode(13, ten), DECODE_G22_P709);
        assert!(space_is_hdr(12) && space_is_hdr(14) && space_is_hdr(1));
        assert!(!space_is_hdr(13) && !space_is_hdr(17) && !space_is_hdr(0));
    }

    #[test]
    fn roll_off_keeps_the_low_and_lands_the_top_on_white() {
        let top = 1000.0 / 203.0;
        // Below the knee: as it is.
        let low = roll_off([0.2, 0.3, 0.1], top);
        assert!(low.iter().zip([0.2, 0.3, 0.1]).all(|(a, b)| (a - b).abs() < 1e-6));
        // The top: white; and nothing above it.
        assert!(roll_off([top; 3], top).iter().all(|v| (v - 1.0).abs() < 1e-4));
        assert!(roll_off([2.0 * top; 3], top).iter().all(|v| (v - 1.0).abs() < 1e-4));
        // Rising all the way, and inside the range for a saturated colour.
        let mut last = 0.0;
        for i in 1..=200 {
            let y = top * i as f32 / 200.0;
            let v = roll_off([y; 3], top)[0];
            assert!(v >= last && v <= 1.0 + 1e-5, "{y} gave {v} after {last}");
            last = v;
        }
        assert!(roll_off([4.0, -0.2, 0.1], top).iter().all(|v| (-1e-5..=1.0 + 1e-5).contains(v)));
        assert_eq!(roll_off([0.0; 3], top), [0.0; 3]);
    }

    #[test]
    fn spaces_changed_tracks_plane_space_changes() {
        let mut last = Vec::new();
        assert!(spaces_changed(&mut last, [12, 0].into_iter()));
        assert!(!spaces_changed(&mut last, [12, 0].into_iter()));
        assert!(spaces_changed(&mut last, [12].into_iter()));
        assert_eq!(last, vec![12]);
    }
}
