//! Frame generation between the title's presented frames, by one of three
//! generators: NVIDIA's DLSS frame generation, through NVIDIA Streamline
//! ([`crate::streamline`]), AMD's FSR frame generation ([`crate::fsrfg`]),
//! or Apex Neural Rendering's ([`crate::anrfg`]). How many frames are
//! generated to each of the title's (none, or one, two or three: 2x to 4x)
//! and by which generator are asked for at any time ([`ask`],
//! [`ask_generator`], from the layer's settings: at the start and from its
//! menu), within what the generator offers ([`offered`]: DLSS and ANR up to
//! three, FSR one); off until asked. Unless one is named, DLSS generates
//! where Streamline is loaded and offers it, else FSR where AMD's runtime
//! does; ANR only where it is named. Each generator works with either of
//! the layer's upscalers: both answer the title's upscaler dispatch, which
//! gives frame generation its inputs.
//!
//! They differ in who shows the frames. With DLSS, Streamline does: the
//! swap chain is its proxy, a frame's camera and inputs are given to it
//! ([`streamline_frame`]) and the title's present, made as it always is,
//! becomes the generated frames and the title's own, each shown at its time
//! by Streamline's pacing. With FSR and ANR the layer does: FSR's context
//! is made and driven through AMD's runtime ([`crate::ffx`]), ANR's feature
//! through its provider, each writes into pictures of ours, and a thread of
//! ours shows them (below). All need the same three things of each of the
//! title's frames:
//!
//! - its depth and motion vectors, which the title names in its upscaler
//!   dispatch and may write again before its present: [`dispatched`] copies
//!   them, in the title's list where the dispatch stands, into textures of
//!   ours;
//! - its camera, read from the title's viewport record at the same point
//!   (through what `apps/larp` set with [`set_camera_source`]);
//! - its final picture, which is what the title presents: [`present`].
//!
//! The title records a frame's dispatch, submits its lists and presents on
//! different threads, and it records the next frame while this one is still
//! to be presented; so what [`dispatched`] gathers waits by title list until
//! that list is submitted ([`submitted`], on the thread that also presents).
//!
//! With FSR and ANR, at a present the frames between the last picture and this one
//! are generated on a list of ours and the first is shown at once; the others
//! and the title's own picture, kept in a texture of ours, are shown at
//! even steps of the title's frame time by a thread of ours ([`pacer`]).
//! The title's present call never waits for any of it.
//!
//! Where the title presents more planes than its picture (`crate::planes`:
//! its interface, of another size), frames are generated from the picture
//! alone, at its own size. The other planes are copied into textures of
//! ours at the present, since the title draws into its own again before
//! the last of the frame's pictures is shown, and every picture shown is
//! drawn over the window with those copies blended over it: the generated
//! ones carry the interface of the frame they lead up to, and no interface
//! goes through the generation.
//!
//! A count asked for is taken at the title's next present ([`switch`]),
//! the one point where nothing of ours is between two of its frames but
//! what still waits to be shown of the last, which every present catches
//! up with:
//!
//! - FSR or ANR on: the presenting side ([`Presenting`]) is made there and the
//!   pacer started; inputs gathered before are let go, so the first frame
//!   generated to is one whose dispatch was copied after; the context is
//!   made at the first frame with inputs;
//! - FSR or ANR off: what waits of the last frame is caught up with, our lists are
//!   waited for, and the presenting side, the context, our pictures and
//!   input copies are released; the title's presents go the plain way, as
//!   in a run that never had frame generation;
//! - DLSS on, off, or from one count to another: Streamline is given the
//!   new options ([`crate::streamline::dlssg`]); it keeps its resources
//!   while off;
//! - from one generator to another: the one before goes off first, then
//!   the other comes on as above; the generation starts anew.
//!
//! FSR or ANR given up after failures ([`give_up`]) goes off at the next
//! present and stays off: a count asked of it later is not taken, and
//! [`offered`] says why. A context AMD's runtime refuses to make is not
//! asked of it again for the same picture, render size and flags; FSR
//! steps aside meanwhile, and DLSS does not take over.
//!
//! ANR ([`Generator::Anr`]) speaks the DLSS-G provider interface, and its
//! inputs follow the contract of Apex's own host: the title's picture as a
//! shader resource, depth and motion vectors as copy destinations, the
//! generated pictures and its real-frame output as unordered access. Its
//! provider is loaded and initialised at the first present that asks for
//! it, and its cap read then. A frame it is told to reset (the first after
//! a switch, a resize, a new feature or the title's own reset) only gives
//! it history: the title's picture alone is shown. Its depth and motion
//! copies come from a small ring ([`input_copies`]), so a title list that
//! copies the next frame's on the compute queue never overwrites the ones
//! it still reads, and its list is put behind everything sent to the
//! compute queue ([`crate::host::Host::graphics_after_compute`]). It is not
//! offered beside Streamline, which loads NVIDIA's DLL of the same name,
//! nor beside AMD's swap chain (`LARP_FSR_FG_PROXY`), which owns the
//! presenting.
//!
//! Intel's XeSS frame generation ([`crate::xefg`], asked for as 4) is no
//! [`Generator`] of this module's: it is made with the host's swap chain,
//! which is then its proxy, and generates and paces there. While it is
//! asked for, this module generates nothing; it only copies each frame's
//! depth and motion vectors (into the ring, as for ANR) and hands them to
//! the present ([`tag_xess`]). Choosing it, or another generator after it,
//! is for the next start only ([`next_start_only`]): the settings file
//! takes the choice, and this run keeps the generator it started with, at
//! the count asked for ([`ask_generator`] does not take it).

mod pacing;

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::{Acquire, Relaxed, Release}};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Once, OnceLock};
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D12::{
    D3D12_COMMAND_LIST_TYPE_DIRECT, D3D12_FENCE_FLAG_NONE, D3D12_HEAP_FLAG_NONE, D3D12_HEAP_PROPERTIES,
    D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_BARRIER, D3D12_RESOURCE_BARRIER_0, D3D12_RESOURCE_BARRIER_TYPE_UAV,
    D3D12_RESOURCE_DESC, D3D12_RESOURCE_DIMENSION_TEXTURE2D, D3D12_RESOURCE_UAV_BARRIER,
    D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_FLAG_NONE,
    D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
    D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_PRESENT, D3D12_RESOURCE_STATE_RENDER_TARGET,
    D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATES, ID3D12CommandAllocator, ID3D12Fence,
    ID3D12GraphicsCommandList, ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::IDXGISwapChain3;
use windows::core::Interface;

use crate::host::{Host, HostList, transition};
use crate::object::This;

/// The most frames generated to one of the title's (a 4x rate).
const MOST_GENERATED: u32 = 3;

/// The state our input copies are in between the lists that use them.
const INPUT_REST: D3D12_RESOURCE_STATES = D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE;

/// The state our pictures (the kept frame and the generated ones) are in
/// between the lists that use them: the two they are shown from, a copy
/// where a picture has the window's size and nothing lies over it, a draw
/// where not.
const PICTURE_REST: D3D12_RESOURCE_STATES =
    D3D12_RESOURCE_STATES(D3D12_RESOURCE_STATE_COPY_SOURCE.0 | D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE.0);

/// The state our copies of the planes over the picture are in between the
/// lists that use them: the one they are drawn from.
const OVER_REST: D3D12_RESOURCE_STATES = D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE;

/// Evaluations that fail in a row before a generator is given up for the
/// run.
const FAILURES_TO_GIVE_UP: u32 = 8;

/// The frames FSR generates to one of the title's: the one between two of
/// them (`frame-interpolation.md`).
const FSR_MOST: u32 = 1;

/// What generates the frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Generator {
    /// NVIDIA's, through Streamline ([`crate::streamline`]), which also
    /// shows the frames.
    Dlss,
    /// AMD's, through its FidelityFX runtime ([`crate::fsrfg`]).
    Fsr,
    /// Apex Neural Rendering's, through its own provider ([`crate::anrfg`]),
    /// shown and paced by the layer as FSR's is.
    Anr,
}

impl Generator {
    const ALL: [Generator; 3] = [Generator::Dlss, Generator::Fsr, Generator::Anr];

    fn index(self) -> usize {
        self as usize
    }

    pub fn name(self) -> &'static str {
        match self {
            Generator::Dlss => "DLSS",
            Generator::Fsr => "FSR",
            Generator::Anr => "ANR",
        }
    }
}

/// The count last given to [`ask`].
static ASKED: AtomicU32 = AtomicU32::new(0);

/// The generator last given to [`ask_generator`]: 1 DLSS, 2 FSR, 3 ANR, 4
/// XeSS, 0 the default.
static ASKED_GENERATOR: AtomicU32 = AtomicU32::new(0);

/// [`ask_generator`]'s value for ANR.
const ANR_ID: u32 = 3;

/// [`ask_generator`]'s value for Intel's XeSS frame generation
/// ([`crate::xefg`]). It is no [`Generator`] of this module's: it presents
/// through a swap chain of its own, made with the host's, and generates
/// there; this module only gives it the frame's depth and motion vectors.
const XESS_ID: u32 = 4;

/// XeSS frame generation is the generator asked for.
pub(crate) fn xess_asked() -> bool {
    ASKED_GENERATOR.load(Relaxed) == XESS_ID
}

/// Whether the generator `value` ([`ask_generator`]'s: 0 the default) is
/// of the other kind than the swap chain this run made: with XeSS under it
/// (`xess_run`: `Some(true)`), every other generator; without it
/// (`Some(false)`), XeSS; not made yet (`None`), none (whatever is asked is
/// taken when it is made). XeSS owns the swap chain it is made with: it
/// cannot join a plain one, and no other generator presents through its.
fn other_swap_chain(value: u32, xess_run: Option<bool>) -> bool {
    match xess_run {
        Some(true) => value != XESS_ID,
        Some(false) => value == XESS_ID,
        None => false,
    }
}

/// XeSS's swap chain generates in this run: XeSS was asked for at the
/// start and its swap chain presents.
fn xess_generates() -> bool {
    xess_asked() && crate::xefg::live()
}

/// The proxy is active even when the SDK skipped the latest frame.
pub(crate) fn xess_active() -> bool {
    xess_generates() && asked() > 0
}

/// This module's generators may generate: XeSS is neither asked for nor
/// presenting.
fn host_generates() -> bool {
    !xess_asked() && !crate::xefg::live()
}

/// For the settings menu: why choosing generator `which` (as
/// [`ask_generator`] takes it) is for the next start only, where it is;
/// `None` where it is taken at once. Meanwhile this run keeps the
/// generator it started with ([`next_start_status`]).
pub fn next_start_only(which: Option<u32>) -> Option<&'static str> {
    next_start_only_in(which, xess_run())
}

/// How this run's swap chain was made: with XeSS under it (`Some(true)`),
/// without (`Some(false)`), or not yet (`None`).
pub fn xess_run() -> Option<bool> {
    crate::xefg::swap_chain_kind()
}

/// [`next_start_only`] in a run whose swap chain was made as `xess_run`
/// says ([`xess_run`]).
pub fn next_start_only_in(which: Option<u32>, xess_run: Option<bool>) -> Option<&'static str> {
    other_swap_chain(generator_value(which), xess_run).then_some(if xess_run == Some(true) {
        "this run's swap chain is XeSS's own, made at the start"
    } else {
        "XeSS presents through a swap chain of its own, made at the start"
    })
}

/// For the settings menu, while generator `which` is chosen for the next
/// start ([`next_start_only`]): the generator this run keeps until then
/// and how it stands, after why XeSS would not start, where it would not.
pub fn next_start_status(which: Option<u32>) -> String {
    let keeps = if xess_asked() { "XeSS" } else { chosen().name() };
    let mut said = format!("Until a restart this run keeps {keeps} frame generation.");
    if generator_value(which) == XESS_ID
        && let Err(why) = crate::xefg::offered_at_restart()
    {
        said = format!("XeSS would not start: {why}. {said}");
    }
    let now = status();
    if !now.is_empty() {
        said.push(' ');
        said.push_str(&now);
    }
    said
}

/// For the settings menu: the most frames the generator of this run
/// generates to each of the title's (XeSS's as its swap chain was made,
/// FSR 1, DLSS and ANR as their providers say), once that is known; `None`
/// before, and where nothing can generate. DLSS's is known once
/// Streamline has said it with its frame generation on ([`DLSS_MOST`]),
/// ANR's once its provider was loaded: until then [`offered`] has only a
/// floor or a ceiling, and the menu offers every count.
pub fn most_generated() -> Option<u32> {
    if xess_asked() {
        return crate::xefg::live().then(crate::xefg::most);
    }
    let (generator, most) = offered().ok()?;
    let known = match generator {
        Generator::Dlss => DLSS_MOST.load(Relaxed) != 0,
        Generator::Anr => crate::anrfg::max_generated().is_some(),
        Generator::Fsr => true,
    };
    known.then_some(most)
}

/// The value [`ask_generator`] keeps for `which`: a generator's, XeSS's,
/// else 0 (the default).
fn generator_value(which: Option<u32>) -> u32 {
    which.filter(|&n| n == XESS_ID || generator_of(n).is_some()).unwrap_or(0)
}

/// [`prepare`]'s findings by generator: the most frames it generates to one
/// of the title's, or why it is not there.
static OFFERED: [OnceLock<Result<u32, String>>; 3] = [const { OnceLock::new() }; 3];

/// The versions of FSR frame generation AMD's runtime offers on the card,
/// newest first; and the one it runs for the last context made.
static FSR_VERSIONS: OnceLock<Vec<String>> = OnceLock::new();
static FSR_RUNS: Mutex<Option<String>> = Mutex::new(None);

/// Why a generator was given up for the run, once it was.
static GAVE_UP: [OnceLock<String>; 3] = [const { OnceLock::new() }; 3];

/// Frame generation does without [`prepare`] only where the layer does not
/// answer the title's upscaler.
const NO_UPSCALER: &str =
    "the layer does not answer the title's upscaler, and the frame's depth and motion vectors come from its dispatch";

const NO_CAMERA_HOOK: &str = "no hook for this build (the title's viewport records): no camera";

/// `generator` can generate in this run.
fn can(generator: Generator) -> bool {
    GAVE_UP[generator.index()].get().is_none() && matches!(OFFERED[generator.index()].get(), Some(Ok(_)))
}

/// The most frames `generator` can generate to one of the title's, or why
/// it cannot in this run.
fn offered_by(generator: Generator) -> Result<u32, String> {
    if let Some(why) = GAVE_UP[generator.index()].get() {
        return Err(format!("given up for the rest of the run: {why}"));
    }
    OFFERED[generator.index()]
        .get()
        .cloned()
        .unwrap_or_else(|| Err(NO_UPSCALER.to_owned()))
        .map(|most| most_now(generator, most))
}

/// The most frames DLSS generates to one of the title's as Streamline last
/// said with its frame generation on (0: not said yet). [`prepare`] asks
/// before the swap chain is made, when Streamline may not know.
static DLSS_MOST: AtomicU32 = AtomicU32::new(0);

/// `offered`, what [`prepare`] found for `generator`, or for DLSS what
/// Streamline has said since, or for ANR what its provider reported once
/// it was loaded ([`crate::anrfg::max_generated`]).
fn most_now(generator: Generator, offered: u32) -> u32 {
    match (generator, DLSS_MOST.load(Relaxed)) {
        (Generator::Dlss, said) if said != 0 => said.min(MOST_GENERATED),
        (Generator::Anr, _) => crate::anrfg::max_generated().map_or(offered, |cap| cap.min(offered)),
        _ => offered,
    }
}

/// The generator [`ask_generator`]'s value `n` names; None for 0 (the
/// default) and a value no generator has.
fn generator_of(n: u32) -> Option<Generator> {
    match n {
        1 => Some(Generator::Dlss),
        2 => Some(Generator::Fsr),
        ANR_ID => Some(Generator::Anr),
        _ => None,
    }
}

/// The generator [`ask_generator`] named; unless it named one, DLSS where it
/// can generate, else FSR where it can (never ANR).
fn chosen() -> Generator {
    match generator_of(ASKED_GENERATOR.load(Relaxed)) {
        Some(generator) => generator,
        None if !can(Generator::Dlss) && can(Generator::Fsr) => Generator::Fsr,
        None => Generator::Dlss,
    }
}

/// The generator that generates when frames are asked for, and the most
/// frames it can generate to one of the title's (DLSS and ANR 1 to 3, FSR
/// 1); or why there is no frame generation in this run (no upscaler of the
/// layer's, no camera hook, no Streamline, no AMD runtime, no ANR provider,
/// given up after failures, ...).
pub fn offered() -> Result<(Generator, u32), String> {
    let generator = chosen();
    offered_by(generator).map(|most| (generator, most)).map_err(|why| {
        if ASKED_GENERATOR.load(Relaxed) == 0 {
            let fsr = offered_by(Generator::Fsr).err().unwrap_or_default();
            format!("DLSS: {why}; FSR: {fsr}")
        } else {
            format!("{}: {why}", generator.name())
        }
    })
}

/// Asks for `count` frames generated to each of the title's (0: off), from
/// any thread at any time; taken at the title's next present. What will be
/// generated: `count` within what [`offered`] says, 0 where it offers none.
pub fn ask(count: u32) -> u32 {
    ASKED.store(count.min(MOST_GENERATED), Relaxed);
    if xess_asked() {
        return if crate::xefg::live() { count.min(crate::xefg::most()) } else { 0 };
    }
    wanted().1
}

/// Asks for a generator (1 DLSS, 2 FSR, 3 ANR, 4 XeSS; `None`: the default,
/// DLSS where it can generate, else FSR), from any thread at any time;
/// taken at the title's next present. One of the other kind than this
/// run's swap chain (XeSS's, or another after XeSS's) is not taken: it is
/// for the next start ([`next_start_only`]), and the generator this run
/// started with goes on.
pub fn ask_generator(which: Option<u32>) {
    let value = generator_value(which);
    if other_swap_chain(value, crate::xefg::swap_chain_kind()) {
        tracing::info!(
            generator = value,
            "frame generation: a generator of the other kind than this run's swap chain is for the next start; this \
             run keeps its own"
        );
        return;
    }
    ASKED_GENERATOR.store(value, Relaxed);
}

/// For the settings menu: how frame generation stands against what was
/// asked for, and which generator generates; empty while none is asked for.
pub fn status() -> String {
    let asked = asked();
    if asked == 0 {
        return String::new();
    }
    if xess_asked() {
        return crate::xefg::status(asked);
    }
    let (generator, most) = match offered() {
        Ok(found) => found,
        Err(why) => return format!("Not there: {why}."),
    };
    // The layer's upscaler, whose dispatch gives the inputs: as the title
    // was last told, without fixing what it is told first.
    if !crate::dlss::on() {
        return "Needs the layer's upscaler (DLSS, FSR or XeSS) on.".to_owned();
    }
    let count = asked.min(most);
    let mut said = if (running(), generated_each()) != (Some(generator), count) {
        format!("{}: taken at the title's next present.", generator.name())
    } else {
        match generator {
            Generator::Dlss => format!("DLSS generates {count} to each frame ({}x); Streamline shows and paces them.", count + 1),
            Generator::Fsr => format!("FSR generates {count} to each frame ({}x), by {}.", count + 1, fsr_version()),
            Generator::Anr => format!("ANR generates {count} to each frame ({}x); the layer shows and paces them.", count + 1),
        }
    };
    if asked > most {
        said.push_str(&format!(" Its most is {}x.", most + 1));
    }
    said
}

/// The version of FSR frame generation that runs: the one AMD's runtime
/// named for the last context made, else the newest it offers, which it
/// makes unless told otherwise.
fn fsr_version() -> String {
    held(&FSR_RUNS).clone().unwrap_or_else(|| {
        FSR_VERSIONS.get().and_then(|v| v.first()).map_or_else(|| "?".to_owned(), |v| format!("{v} (offered)"))
    })
}

/// Active frame-generation summary for the overlay: `(generator, multiplier, fsr_version)`.
/// Returns `None` while frame generation is inactive.
pub(crate) fn fg_summary() -> Option<(Generator, u32, Option<String>)> {
    let each = generated_each();
    if each == 0 {
        return None;
    }
    let generator = running()?;
    let ver = match generator {
        Generator::Fsr => {
            let raw = fsr_version();
            let clean = raw
                .trim_end_matches(" (offered)")
                .trim_end_matches(" *")
                .trim();
            (!clean.is_empty() && clean != "?").then(|| clean.to_owned())
        }
        Generator::Dlss | Generator::Anr => None,
    };
    Some((generator, each + 1, ver))
}

/// Presents vkd3d-proton lets be in flight on a swap chain made while frame
/// generation is asked for, unless `VKD3D_SWAPCHAIN_LATENCY_FRAMES` is set.
const GENERATION_PRESENT_LATENCY: &str = "8";

/// Called right before the host's own swap chain is made. vkd3d-proton
/// lets 3 presents be in flight by default: at 3x and 4x that is one of the
/// title's frames, so our Presents waited (median 5 ms, up to 25) and the
/// pictures came in bunches; with 8, ANR 4x showed one picture per 120 Hz
/// refresh and Present no longer waited. Only while generation is asked for
/// at the start: more frames in flight add latency where the card is the
/// limit. vkd3d-proton reads the variable when it makes the swap chain.
pub(crate) fn present_latency_for_generation() {
    const NAME: &str = "VKD3D_SWAPCHAIN_LATENCY_FRAMES";
    if !host_generates() || chosen() != Generator::Anr || wanted().1 < 2
        || !crate::host::on_wine() || std::env::var_os(NAME).is_some()
    {
        return;
    }
    // SAFETY: on Windows the standard library sets the variable under its
    // own lock with SetEnvironmentVariableW, which is safe to call while
    // other threads run; nothing holds a pointer into the environment.
    unsafe { std::env::set_var(NAME, GENERATION_PRESENT_LATENCY) };
    tracing::info!(
        frames = GENERATION_PRESENT_LATENCY,
        "frame generation: vkd3d-proton's swap chain lets more presents be in flight, so generated pictures are not held back"
    );
}

/// What was asked for.
fn asked() -> u32 {
    ASKED.load(Relaxed)
}

/// Whether any frame generation (DLSS, FSR, ANR, or XeSS) is currently requested.
pub(crate) fn asked_generation() -> bool {
    asked() > 0
}

/// Whether Streamline DLSS frame generation is active or requested for the
/// next present (used by [`crate::reflex`] so Reflex stays at least `Mode::On`
/// while DLSS-G runs, preventing `DLSSGStatus = 0x2` `eReflexNotDetected`).
pub(crate) fn dlss_needs_reflex() -> bool {
    crate::streamline::active() && (SL_EACH.load(Relaxed) != 0 || matches!(wanted(), (Generator::Dlss, 1..)))
}

/// Whether Streamline DLSS frame generation is currently armed for `Host::present`.
pub(crate) fn streamline_active() -> bool {
    SL_EACH.load(Relaxed) != 0
}

/// A present through Streamline's swap chain would hand it a dispatch's inputs
/// ([`tag_streamline`]): Streamline DLSS-G is armed and a dispatch's inputs are
/// waiting. Only then is the HDR scene drawn alone first for a HUD-less copy.
pub(crate) fn streamline_inputs_waiting() -> bool {
    streamline_active() && held(&SUBMITTED).is_some()
}

/// The generator asked for, and the count asked for within what it offers.
fn wanted() -> (Generator, u32) {
    let generator = chosen();
    // XeSS generates through its own swap chain; while it presents, the
    // host's presenter does not hand frames to this module either.
    if !host_generates() {
        return (generator, 0);
    }
    match OFFERED[generator.index()].get() {
        Some(Ok(most)) if can(generator) => (generator, asked().min(most_now(generator, *most))),
        _ => (generator, 0),
    }
}

/// Count successful local Present returns, including ordinary frames when
/// generation steps aside. A proxy only exposes its input submission cadence.
pub(crate) fn sample_present_with_vis(
    result: windows::core::HRESULT,
    wait: std::time::Duration,
    vis: crate::overlay::Visible,
) {
    if result == windows::Win32::Foundation::S_OK
        && vis.has_hud_detailed()
        && SL_EACH.load(Relaxed) == 0
        && !(crate::fsrfg::proxy() && running() == Some(Generator::Fsr))
    {
        crate::overlay::perf::samples::returned_with_vis(vis, wait, LATE.load(Relaxed), DROPPED.load(Relaxed));
    }
}

/// The frames generated to each of the title's as of its last present (0:
/// off), and the generator (its index and one; 0: off); changed only by
/// [`switch`], under the lock of [`PRESENTING`], which holds a presenting
/// side exactly while they are not 0.
static GENERATED_EACH: AtomicU32 = AtomicU32::new(0);
static RUNNING: AtomicU32 = AtomicU32::new(0);

/// The frames generated to each of the title's now (0: off).
pub fn generated_each() -> u32 {
    GENERATED_EACH.load(Relaxed)
}

/// The generator that generates now.
pub fn running() -> Option<Generator> {
    Generator::ALL.into_iter().find(|g| g.index() as u32 + 1 == RUNNING.load(Relaxed))
}

fn held<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// The title's camera for the frame it is drawing: its camera matrix (rows
/// right, up, back and position in the world; a point of the camera's
/// space times the matrix is the point in the world) and its projection's
/// near and far distance, vertical field of view in degrees and aspect.
#[derive(Clone, Copy, Debug)]
pub struct Camera {
    pub matrix: [[f32; 4]; 4],
    pub near: f32,
    pub far: f32,
    pub fov_degrees: f32,
    pub aspect: f32,
}

static CAMERA_SOURCE: OnceLock<fn() -> Option<Camera>> = OnceLock::new();

/// Sets what reads the title's camera on the thread that records its
/// upscaler dispatch. Without one no frame is generated.
pub fn set_camera_source(source: fn() -> Option<Camera>) {
    let _ = CAMERA_SOURCE.set(source);
}

/// Asks each generator whether it is there, and keeps the answers for
/// [`offered`]: Streamline, set up when the host device was made, and AMD's
/// runtime, once [`crate::ffx::prepare`] loaded it. The lines to print:
/// each generator's answer, and what frame generation starts with.
pub fn prepare() -> Vec<String> {
    let mut lines = Vec::new();
    for generator in Generator::ALL {
        let found = OFFERED[generator.index()]
            .get_or_init(|| match generator {
                Generator::Dlss => available_dlss(),
                Generator::Fsr => available_fsr(),
                Generator::Anr => available_anr(),
            })
            .clone();
        let name = generator.name();
        lines.push(match found {
            Ok(most) => format!(
                "frame generation by {name} available: at most {most} generated to each frame of the title ({}x){}",
                most + 1,
                match generator {
                    Generator::Dlss => String::new(),
                    Generator::Anr => "; its provider's own cap is read at the first present it is on for".to_owned(),
                    Generator::Fsr => format!("; versions {}", FSR_VERSIONS.get().map_or(String::new(), |v| v.join(", "))),
                }
            ),
            Err(why) => format!("frame generation by {name} not there: {why}"),
        });
    }
    lines.push(match crate::xefg::offered() {
        Ok(()) => "frame generation by XeSS available: as many generated to each frame of the title as the SDK \
                   offers on the card (read when its swap chain is made); through its own swap chain, so chosen at \
                   the start"
            .to_owned(),
        Err(why) => format!("frame generation by XeSS not there: {why}"),
    });
    if xess_asked() {
        lines.push(format!(
            "frame generation by XeSS asked for{}: made with the swap chain",
            match asked() {
                0 => ", off at the start".to_owned(),
                n => format!(", {}x asked", n + 1),
            }
        ));
        return lines;
    }
    let ((generator, start), asked) = (wanted(), asked());
    let name = generator.name();
    lines.push(format!(
        "frame generation {}; changed in the layer's menu, made at the first present it is on for",
        match start {
            0 => "off at the start".to_owned(),
            n if n < asked => format!("by {name} at the start, {n} generated to each frame ({}x; asked {}x)", n + 1, asked + 1),
            n => format!("by {name} at the start, {n} generated to each frame ({}x)", n + 1),
        },
    ));
    lines
}

/// The most frames DLSS generates to one of the title's, or why it is not
/// there: Streamline with its frame generation, which it loads only on a
/// card and driver that support it.
fn available_dlss() -> Result<u32, String> {
    if !crate::streamline::active() {
        return Err(crate::streamline::status().unwrap_or_else(|| "Streamline is not set up".to_owned()));
    }
    if CAMERA_SOURCE.get().is_none() {
        return Err(NO_CAMERA_HOOK.to_owned());
    }
    // One until Streamline says more ([`DLSS_MOST`]).
    Ok(crate::streamline::dlssg_state().map_or(1, |(_, _, most)| most.clamp(1, MOST_GENERATED)))
}

/// The most frames FSR generates to one of the title's, or why it is not
/// there: AMD's runtime, and a version of its frame generation for the card.
fn available_fsr() -> Result<u32, String> {
    crate::ffx::prepare().map_err(|why| format!("AMD's FidelityFX runtime is not there: {why}"))?;
    if CAMERA_SOURCE.get().is_none() {
        return Err(NO_CAMERA_HOOK.to_owned());
    }
    let versions: Vec<String> = crate::ffx::versions(crate::ffx::CREATE_FRAMEGENERATION).into_iter().map(|(_, name)| name).collect();
    if versions.is_empty() {
        return Err("AMD's FidelityFX runtime offers no frame generation on this card".to_owned());
    }
    let _ = FSR_VERSIONS.set(versions);
    Ok(FSR_MOST)
}

/// The most frames ANR generates to one of the title's, or why it is not
/// there: the title's camera, the provider at its folder, and none of the
/// two things it cannot run beside. Its provider is loaded at the first
/// present it is on for, and its own cap read then ([`most_now`]).
fn available_anr() -> Result<u32, String> {
    if CAMERA_SOURCE.get().is_none() {
        return Err(NO_CAMERA_HOOK.to_owned());
    }
    anr_conflict(crate::streamline::active(), crate::fsrfg::proxy_asked())?;
    crate::anrfg::provider_path()?;
    Ok(MOST_GENERATED)
}

/// Why ANR cannot run in this run beside Streamline (`streamline`: set up)
/// or AMD's swap chain (`proxy`: asked for), if it cannot.
fn anr_conflict(streamline: bool, proxy: bool) -> Result<(), String> {
    if streamline {
        return Err("NVIDIA Streamline is set up in this run, and ANR's provider has the name of its DLSS-G \
                    model (nvngx_dlssg.dll): start without Streamline (STREAMLINE_DIR=/nonexistent) to use ANR"
            .to_owned());
    }
    if proxy {
        return Err("AMD's FSR swap chain (FSR_FG_PROXY=1) presents in this run, and ANR's frames are shown by the \
                    layer: start without FSR_FG_PROXY to use ANR"
            .to_owned());
    }
    Ok(())
}

/// What the layer's answer to the title's upscaler dispatch (DLSS's or
/// FSR's) knows of the frame.
pub(crate) struct Dispatched {
    /// The title's depth and motion vector textures.
    pub depth: This,
    pub vectors: This,
    pub render: [u32; 2],
    pub upscale: [u32; 2],
    pub vectors_scale: [f32; 2],
    /// As passed to the upscaler, in render pixels.
    pub jitter: [f32; 2],
    pub reset: bool,
    /// The two plane distances of the description (the title swaps them
    /// when its depth is inverted) and its vertical field of view, radians.
    pub planes: [f32; 2],
    pub fov: f32,
    pub depth_inverted: bool,
    pub vectors_jittered: bool,
    pub vectors_at_output: bool,
}

/// Our copies of a frame's depth and motion vectors. Whoever names them in
/// a list holds a share until the list (and any Streamline present reading it)
/// has finished.
struct InputCopies {
    depth: ID3D12Resource,
    vectors: ID3D12Resource,
    /// Width, height and format of the title's two textures.
    made_for: [(u64, u32, i32); 2],
}

/// A frame's inputs, from its dispatch to its present.
struct Inputs {
    copies: Arc<InputCopies>,
    render: [u32; 2],
    /// The part of the motion vector texture the frame uses.
    vectors_size: [u32; 2],
    vectors_scale: [f32; 2],
    jitter: [f32; 2],
    reset: bool,
    planes: [f32; 2],
    fov: f32,
    depth_inverted: bool,
    vectors_jittered: bool,
    vectors_at_output: bool,
    camera: Option<Camera>,
}

/// Bounded ring of depth + motion-vector copy pairs ([`input_copies`]) shared
/// across all frame generators (DLSS-G, FSR-FG, XeSS-FG, and ANR): a pair is
/// reused only once nothing but this ring holds it (`Arc::strong_count == 1`),
/// so recording frame N+1 can never overwrite inputs still being read by frame
/// N's frame generation pass (`larpcity/larp` FG input-copy ring, GPL-3.0-or-later).
static RING: Mutex<Vec<Arc<InputCopies>>> = Mutex::new(Vec::new());
const RING_MOST: usize = 8;

/// Inputs by the title list their dispatch was recorded into, until that
/// list is submitted; and whether there are any.
static PENDING: Mutex<Vec<(usize, Inputs)>> = Mutex::new(Vec::new());
static PENDING_ANY: AtomicBool = AtomicBool::new(false);

/// The inputs of the dispatch last submitted, until a present takes them.
static SUBMITTED: Mutex<Option<Inputs>> = Mutex::new(None);

// Since the last report.
/// By generator ([`Generator::index`]).
static GENERATED: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
static PRESENTED: AtomicU64 = AtomicU64::new(0);

/// How long our Presents took to return and how late the pacer woke for a
/// picture due, in µs, since the last pacing line ([`shown_pacing`]).
struct Waits {
    present: Vec<u32>,
    pacer: Vec<u32>,
}
static WAITS: Mutex<Waits> = Mutex::new(Waits { present: Vec::new(), pacer: Vec::new() });

fn micros(d: Duration) -> u32 {
    d.as_micros().min(u128::from(u32::MAX)) as u32
}
static TITLE_FRAMES: AtomicU64 = AtomicU64::new(0);
/// By generator.
static FAILED: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
static NO_INPUTS: AtomicU64 = AtomicU64::new(0);
static NO_CAMERA: AtomicU64 = AtomicU64::new(0);
static STEPPED_ASIDE: AtomicU64 = AtomicU64::new(0);
static RESETS: AtomicU64 = AtomicU64::new(0);
static LATE: AtomicU64 = AtomicU64::new(0);
static DROPPED: AtomicU64 = AtomicU64::new(0);
static COPIED: AtomicU64 = AtomicU64::new(0);
static UNSUBMITTED: AtomicU64 = AtomicU64::new(0);
/// Since the start; by generator.
static FEATURES: AtomicU64 = AtomicU64::new(0);
static COPIES_MADE: AtomicU64 = AtomicU64::new(0);

fn describe(texture: &ID3D12Resource) -> (D3D12_RESOURCE_DESC, (u64, u32, i32)) {
    // SAFETY: a live resource.
    let desc = unsafe { texture.GetDesc() };
    (desc, (desc.Width, desc.Height, desc.Format.0))
}

/// A texture of ours like `desc`, in `state`.
fn texture(desc: &D3D12_RESOURCE_DESC, state: D3D12_RESOURCE_STATES) -> Option<ID3D12Resource> {
    let host = crate::host::host()?;
    let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
    let mut made: Option<ID3D12Resource> = None;
    // SAFETY: plain creation of a texture.
    match unsafe { host.device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, desc, state, None, &mut made) } {
        Ok(()) => made.inspect(|t| crate::hostmem::committed(crate::hostmem::Pool::FrameGen, &heap, t)),
        Err(e) => {
            static SAID: AtomicBool = AtomicBool::new(false);
            if !SAID.swap(true, Relaxed) {
                tracing::warn!(
                    error = %e,
                    width = desc.Width,
                    height = desc.Height,
                    format = desc.Format.0,
                    "frame generation: a texture of ours could not be made (said once)"
                );
            }
            None
        }
    }
}

/// Non-blocking collection of completed GPU retirements across active
/// presenters, called outside [`RING`] only when every ring slot is busy.
fn reap_completed_retirements() {
    let mut gone = Vec::new();
    if let Ok(mut presenting) = PRESENTING.try_lock()
        && let Some(p) = presenting.as_mut()
    {
        gone.extend(p.reap_retiring().1);
    }
    let sl_gone = if SL_PINS_ACTIVE.load(Acquire)
        && let Ok(mut pins) = SL_PINS.try_lock()
    {
        let finished = crate::host::finished();
        let reaped = pins.reap_ready(finished);
        SL_PINS_ACTIVE.store(pins.has_any(), Release);
        reaped
    } else {
        Vec::new()
    };
    drop(gone);
    drop(sl_gone);
}

/// A free pair of depth and motion-vector copies from [`RING`] that matches
/// the title's current dimensions and formats, creating one (outside the ring
/// lock) if none is free and the ring has room; `None` if every pair is still
/// in use and the ring is full.
fn input_copies(depth: &ID3D12Resource, vectors: &ID3D12Resource) -> Option<Arc<InputCopies>> {
    let (depth_desc, depth_key) = describe(depth);
    let (vectors_desc, vectors_key) = describe(vectors);
    let key = [depth_key, vectors_key];
    for attempt in 0..2 {
        let mut stale = Vec::new();
        let ring_full = {
            let mut ring = held(&RING);
            // Pairs of another size/format leave the ring (in-flight lists keep them alive).
            let mut i = 0;
            while i < ring.len() {
                if ring[i].made_for == key {
                    i += 1;
                } else {
                    stale.push(ring.swap_remove(i));
                }
            }
            if let Some(free) = ring.iter().find(|c| Arc::strong_count(c) == 1) {
                let picked = free.clone();
                drop(ring);
                drop(stale);
                return Some(picked);
            }
            ring.len() >= RING_MOST
        };
        drop(stale);
        if !ring_full {
            break;
        }
        if attempt == 0 {
            // Reap completed retirements outside `RING` before reporting exhaustion.
            reap_completed_retirements();
            continue;
        }
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Relaxed) {
            tracing::warn!(
                pairs = RING_MOST,
                "frame generation: every copy pair of depth and motion vectors is still in use; such frames are \
                 presented as they are (said once)"
            );
        }
        return None;
    }
    // Create textures outside `RING` so D3D12 resource creation never stalls other threads.
    let made = make_copies(depth_desc, vectors_desc, key)?;
    let mut stale_after = Vec::new();
    {
        let mut ring = held(&RING);
        let mut i = 0;
        while i < ring.len() {
            if ring[i].made_for == key {
                i += 1;
            } else {
                stale_after.push(ring.swap_remove(i));
            }
        }
        if ring.len() < RING_MOST {
            ring.push(made.clone());
        }
    }
    drop(stale_after);
    Some(made)
}

/// New copies for depth and motion vector textures like these.
fn make_copies(
    depth_desc: D3D12_RESOURCE_DESC,
    vectors_desc: D3D12_RESOURCE_DESC,
    [depth_key, vectors_key]: [(u64, u32, i32); 2],
) -> Option<Arc<InputCopies>> {
    // As the title's, less what only its own use needs: a copy is written
    // by copies and read by the feature.
    let like = |mut desc: D3D12_RESOURCE_DESC| {
        desc.Alignment = 0;
        desc.Flags &= D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL;
        desc
    };
    let made = Arc::new(InputCopies {
        depth: texture(&like(depth_desc), INPUT_REST)?,
        vectors: texture(&like(vectors_desc), INPUT_REST)?,
        made_for: [depth_key, vectors_key],
    });
    COPIES_MADE.fetch_add(1, Relaxed);
    tracing::debug!(
        depth = format_args!("{}x{} format {}", depth_key.0, depth_key.1, depth_key.2),
        motion_vectors = format_args!("{}x{} format {}", vectors_key.0, vectors_key.1, vectors_key.2),
        "frame generation: copies of the frame's depth and motion vectors made"
    );
    Some(made)
}

/// Maximum unsubmitted recordings retained in [`PENDING`]: reserves one slot
/// for a Streamline `dlss_inflight` pin plus one incoming dispatch within
/// [`RING_MOST`].
const PENDING_MOST: usize = RING_MOST - 1;

fn discard_pending_for<T>(pending: &mut Vec<(usize, T)>, list: usize) -> Vec<(usize, T)> {
    pending.extract_if(.., |(key, _)| *key == list).collect()
}

// A reset, final list release, or new recording supersedes an unsubmitted
// dispatch. Release its pending reference before searching for a free ring
// pair (or before the released list's address can be reused). In-flight
// lists retain their own references until their fences complete.
pub(crate) fn discard_recording(list: This) {
    if PENDING_ANY.load(Relaxed) {
        let removed = {
            let mut pending = held(&PENDING);
            let removed = discard_pending_for(&mut pending, list as usize);
            PENDING_ANY.store(!pending.is_empty(), Relaxed);
            removed
        };
        drop(removed);
    }
}

fn make_room<T>(pending: &mut Vec<(usize, T)>) -> Vec<(usize, T)> {
    let mut evicted = Vec::new();
    while pending.len() >= PENDING_MOST {
        evicted.push(pending.remove(0));
        UNSUBMITTED.fetch_add(1, Relaxed);
    }
    evicted
}

/// A present with no usable picture must not lend its inputs to the next.
pub(crate) fn finish_present() {
    held(&SUBMITTED).take();
}

/// The title's upscaler dispatch was answered on `list`, the host side of
/// `title_list`: the frame's depth and motion vectors are copied where the
/// dispatch stands, and its camera is read.
pub(crate) fn dispatched(list: &HostList, title_list: This, d: &Dispatched) {
    // XeSS's swap chain (`crate::xefg`) is given the same copies at the present.
    let xess = xess_active();
    if generated_each() == 0 && !xess {
        return;
    }
    let _zone = larp_tracy::zone!("frame generation: copy the frame's inputs");
    discard_recording(title_list);
    if PENDING_ANY.load(Relaxed) {
        let evicted = {
            let mut pending = held(&PENDING);
            let evicted = make_room(&mut pending);
            PENDING_ANY.store(!pending.is_empty(), Relaxed);
            evicted
        };
        drop(evicted);
    }
    let (Some(depth), Some(vectors)) = (crate::resource::host_resource(d.depth), crate::resource::host_resource(d.vectors)) else {
        return;
    };
    // Every frame generator (DLSS-G, FSR-FG, XeSS-FG, ANR) reads its copies
    // at present while later title lists may already be recording: always take
    // an idle pair from the bounded ring so concurrent frames never collide.
    let Some(copies) = input_copies(&depth, &vectors) else { return };
    const COPY_SOURCE: u32 = 0x800;
    crate::list::uses(list, d.depth, COPY_SOURCE);
    crate::list::uses(list, d.vectors, COPY_SOURCE);
    // SAFETY: an open host list; the title's two textures in the layouts
    // it hands them to its upscaler in, which shaders read and so a copy
    // may (`crate::barriers`); our two, which every list leaves in their
    // state of rest.
    unsafe {
        crate::barriers::resource_barrier_host(
            list,
            &[
                transition(&copies.depth, INPUT_REST, D3D12_RESOURCE_STATE_COPY_DEST),
                transition(&copies.vectors, INPUT_REST, D3D12_RESOURCE_STATE_COPY_DEST),
            ],
        );
        list.list.CopyResource(&copies.depth, &depth);
        list.list.CopyResource(&copies.vectors, &vectors);
        crate::barriers::resource_barrier_host(
            list,
            &[
                transition(&copies.depth, D3D12_RESOURCE_STATE_COPY_DEST, INPUT_REST),
                transition(&copies.vectors, D3D12_RESOURCE_STATE_COPY_DEST, INPUT_REST),
            ],
        );
    }
    list.hold(Box::new(copies.clone()));
    COPIED.fetch_add(1, Relaxed);
    let inputs = Inputs {
        copies,
        render: d.render,
        vectors_size: if d.vectors_at_output { d.upscale } else { d.render },
        vectors_scale: d.vectors_scale,
        jitter: d.jitter,
        reset: d.reset,
        planes: d.planes,
        fov: d.fov,
        depth_inverted: d.depth_inverted,
        vectors_jittered: d.vectors_jittered,
        vectors_at_output: d.vectors_at_output,
        camera: CAMERA_SOURCE.get().and_then(|read| read()),
    };
    let key = title_list as usize;
    let evicted = {
        let mut pending = held(&PENDING);
        // Other recording threads may have filled the queue meanwhile.
        let evicted = make_room(&mut pending);
        pending.push((key, inputs));
        PENDING_ANY.store(true, Relaxed);
        evicted
    };
    drop(evicted);
}

/// The title submits `lists`, in this order, on the thread that presents:
/// on the card's queue now, or held by their queue and run by the next
/// present at the latest (`crate::queue::release_held`).
pub(crate) fn submitted(lists: &[This]) {
    if !PENDING_ANY.load(Relaxed) {
        return;
    }
    let mut pending = held(&PENDING);
    for &list in lists {
        if let Some(i) = pending.iter().position(|(k, _)| *k == list as usize) {
            let (_, mut inputs) = pending.remove(i);
            let mut submitted = held(&SUBMITTED);
            // A dispatch no present took: its reset still counts.
            inputs.reset |= submitted.as_ref().is_some_and(|earlier| earlier.reset);
            *submitted = Some(inputs);
        }
    }
    PENDING_ANY.store(!pending.is_empty(), Relaxed);
}

type M4 = [[f64; 4]; 4];

fn mul(a: &M4, b: &M4) -> M4 {
    let mut out = [[0.0; 4]; 4];
    for (i, row) in out.iter_mut().enumerate() {
        for (j, v) in row.iter_mut().enumerate() {
            *v = (0..4).map(|k| a[i][k] * b[k][j]).sum();
        }
    }
    out
}

fn single(m: &M4) -> [[f32; 4]; 4] {
    m.map(|row| row.map(|v| v as f32))
}

/// A camera as the feature wants it. Vectors are rows and a matrix stands
/// to their right, as in the title: translation in the fourth row.
#[derive(Clone, Copy)]
struct View {
    /// Camera space to the world, and back.
    to_world: M4,
    from_world: M4,
    /// Camera space to clip space without jitter, and back.
    to_clip: M4,
    from_clip: M4,
    near: f32,
    far: f32,
    /// Radians.
    fov: f32,
    aspect: f32,
}

impl View {
    /// From the title's camera, if it is one: finite, its axes of length
    /// one and at right angles, and its projection the one the dispatch
    /// names.
    fn of(camera: &Camera, inputs: &Inputs) -> Option<View> {
        View::of_dispatch(camera, inputs.planes, inputs.fov, inputs.depth_inverted)
    }

    /// [`View::of`], from what it reads of the dispatch: its two planes, its
    /// field of view in radians and whether its depth is inverted.
    fn of_dispatch(camera: &Camera, planes: [f32; 2], dispatch_fov: f32, depth_inverted: bool) -> Option<View> {
        let m = camera.matrix;
        let axis = |i: usize| [f64::from(m[i][0]), f64::from(m[i][1]), f64::from(m[i][2])];
        let (right, up, back, at) = (axis(0), axis(1), axis(2), axis(3));
        let dot = |a: [f64; 3], b: [f64; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
        let all = [right, up, back, at];
        if !all.iter().flatten().all(|v| v.is_finite()) {
            return None;
        }
        let unit = |a: [f64; 3]| (dot(a, a) - 1.0).abs() < 0.02;
        let square = |a: [f64; 3], b: [f64; 3]| dot(a, b).abs() < 0.02;
        if !(unit(right) && unit(up) && unit(back) && square(right, up) && square(up, back) && square(back, right)) {
            return None;
        }
        // Whichever way round the record has them (the title swaps the
        // dispatch's two when its depth is inverted).
        let (near, far) = (f64::from(camera.near.min(camera.far)), f64::from(camera.near.max(camera.far)));
        let fov = f64::from(camera.fov_degrees).to_radians();
        let aspect = f64::from(camera.aspect);
        if !(near > 0.0 && far > near && far.is_finite() && fov > 0.01 && fov < 3.1 && aspect > 0.1 && aspect < 10.0) {
            return None;
        }
        // The dispatch's planes and field of view come from this record.
        let (least, most) = (f64::from(planes[0].min(planes[1])), f64::from(planes[0].max(planes[1])));
        let close = |a: f64, b: f64| (a - b).abs() <= 1e-3 * a.abs().max(b.abs());
        if !(close(near, least) && close(far, most) && close(fov, f64::from(dispatch_fov))) {
            return None;
        }
        let to_world = [
            [right[0], right[1], right[2], 0.0],
            [up[0], up[1], up[2], 0.0],
            [back[0], back[1], back[2], 0.0],
            [at[0], at[1], at[2], 1.0],
        ];
        // The inverse of a rotation and a translation.
        let from_world = [
            [right[0], up[0], back[0], 0.0],
            [right[1], up[1], back[1], 0.0],
            [right[2], up[2], back[2], 0.0],
            [-dot(at, right), -dot(at, up), -dot(at, back), 1.0],
        ];
        // The camera looks down its negative third axis; depth runs from 0
        // at the near plane to 1 at the far one, or the other way round.
        let (sx, sy) = (1.0 / ((fov / 2.0).tan() * aspect), 1.0 / (fov / 2.0).tan());
        let (a, b) = if depth_inverted {
            (near / (far - near), near * far / (far - near))
        } else {
            (far / (near - far), near * far / (near - far))
        };
        let to_clip = [[sx, 0.0, 0.0, 0.0], [0.0, sy, 0.0, 0.0], [0.0, 0.0, a, -1.0], [0.0, 0.0, b, 0.0]];
        let from_clip = [[1.0 / sx, 0.0, 0.0, 0.0], [0.0, 1.0 / sy, 0.0, 0.0], [0.0, 0.0, 0.0, 1.0 / b], [0.0, 0.0, -1.0, a / b]];
        Some(View { to_world, from_world, to_clip, from_clip, near: near as f32, far: far as f32, fov: fov as f32, aspect: aspect as f32 })
    }

    /// This camera's clip space to `other`'s.
    fn clip_to_clip_of(&self, other: &View) -> M4 {
        mul(&mul(&mul(&self.from_clip, &self.to_world), &other.from_world), &other.to_clip)
    }

    /// The camera in the world: its right, up and forward axes and its
    /// position.
    fn axes(&self) -> [[f32; 3]; 4] {
        let row = |i: usize, sign: f64| [0, 1, 2].map(|j| (self.to_world[i][j] * sign) as f32);
        [row(0, 1.0), row(1, 1.0), row(2, -1.0), row(3, 1.0)]
    }
}

/// The camera matrices Ray Reconstruction asks for (`crate::rr`), row-major
/// with row vectors on the left (NVIDIA's DLSS-RR guide, 3.4.9), plus the
/// world-space basis, half-FOV tangents, and near/far planes (near first).
/// Adapted from `808squigg/Fidelity` (`048cf7d7`, GPL-3.0-or-later).
#[derive(Clone, Copy, Debug)]
pub(crate) struct RrCamera {
    pub eye: [f64; 3],
    pub world_to_view: [[f32; 4]; 4],
    pub view_to_clip: [[f32; 4]; 4],
    pub right: [f32; 3],
    pub up: [f32; 3],
    pub back: [f32; 3],
    pub tan_half: [f32; 2],
    pub planes: [f32; 2],
}

/// The camera of the upscaler dispatch being recorded on this thread, if
/// the camera source has one and it fits the dispatch's planes (either way
/// round) and field of view (radians), as frame generation checks it
/// ([`View::of_dispatch`]); `depth_inverted`: the dispatch's depth runs from
/// 1 at the near plane to 0 at the far one.
pub(crate) fn rr_camera(planes: [f32; 2], fov: f32, depth_inverted: bool) -> Option<RrCamera> {
    let camera = CAMERA_SOURCE.get().and_then(|read| read())?;
    let view = View::of_dispatch(&camera, planes, fov, depth_inverted)?;
    Some(RrCamera::of(&view))
}

impl RrCamera {
    fn of(view: &View) -> RrCamera {
        let axis = |i: usize| [0, 1, 2].map(|j| view.to_world[i][j] as f32);
        let tan_y = (f64::from(view.fov) / 2.0).tan();
        RrCamera {
            eye: [0, 1, 2].map(|j| f64::from(view.to_world[3][j])),
            world_to_view: single(&view.from_world),
            view_to_clip: single(&view.to_clip),
            right: axis(0),
            up: axis(1),
            back: axis(2),
            tan_half: [(tan_y * f64::from(view.aspect)) as f32, tan_y as f32],
            planes: [view.near, view.far],
        }
    }
}

#[cfg(test)]
mod rr_camera_tests {
    use super::{Camera, RrCamera, View};

    fn camera() -> Camera {
        Camera {
            matrix: [
                [0.0, 1.0, 0.0, 0.0],
                [0.0, 0.0, 1.0, 0.0],
                [1.0, 0.0, 0.0, 0.0],
                [10.0, 20.0, 30.0, 1.0],
            ],
            near: 0.1,
            far: 1000.0,
            fov_degrees: 60.0,
            aspect: 16.0 / 9.0,
        }
    }

    fn times(p: [f32; 4], m: &[[f32; 4]; 4]) -> [f32; 4] {
        std::array::from_fn(|j| (0..4).map(|i| p[i] * m[i][j]).sum())
    }

    #[test]
    fn the_eye_is_the_view_origin_and_a_point_ahead_is_on_negative_z() {
        let fov = 60f32.to_radians();
        let view = View::of_dispatch(&camera(), [0.1, 1000.0], fov, true).expect("a camera that fits");
        let rr = RrCamera::of(&view);
        assert_eq!(rr.eye, [10.0, 20.0, 30.0]);
        let eye = times([10.0, 20.0, 30.0, 1.0], &rr.world_to_view);
        for (got, want) in eye.iter().zip([0.0, 0.0, 0.0, 1.0]) {
            assert!((got - want).abs() < 1e-4, "{eye:?}");
        }
        let ahead = times([5.0, 20.0, 30.0, 1.0], &rr.world_to_view);
        assert!((ahead[2] + 5.0).abs() < 1e-4 && ahead[0].abs() < 1e-4 && ahead[1].abs() < 1e-4, "{ahead:?}");
        assert!((rr.tan_half[1] - (fov / 2.0).tan()).abs() < 1e-6);
        assert!((rr.tan_half[0] - (fov / 2.0).tan() * 16.0 / 9.0).abs() < 1e-5);
        assert_eq!(rr.planes, [0.1, 1000.0]);
    }

    #[test]
    fn the_planes_come_near_first_whichever_way_the_dispatch_has_them() {
        let fov = 60f32.to_radians();
        let view = View::of_dispatch(&camera(), [1000.0, 0.1], fov, true).expect("a camera that fits");
        assert_eq!(RrCamera::of(&view).planes, [0.1, 1000.0]);
    }

    #[test]
    fn inverted_depth_puts_the_near_plane_at_one_and_the_far_at_zero_whichever_way_the_planes_come() {
        let fov = 60f32.to_radians();
        for planes in [[0.1, 1000.0], [1000.0, 0.1]] {
            let view = View::of_dispatch(&camera(), planes, fov, true).expect("a camera that fits");
            let clip = RrCamera::of(&view).view_to_clip;
            let depth = |z: f32| {
                let c = times([0.0, 0.0, -z, 1.0], &clip);
                c[2] / c[3]
            };
            assert!((depth(0.1) - 1.0).abs() < 1e-4, "{planes:?}: near {}", depth(0.1));
            assert!(depth(1000.0).abs() < 1e-4, "{planes:?}: far {}", depth(1000.0));
        }
        let view = View::of_dispatch(&camera(), [0.1, 1000.0], fov, false).expect("a camera that fits");
        let clip = RrCamera::of(&view).view_to_clip;
        let c = times([0.0, 0.0, -0.1, 1.0], &clip);
        assert!((c[2] / c[3]).abs() < 1e-4, "near at 0 without inversion");
    }

    #[test]
    fn a_camera_that_does_not_fit_the_dispatch_gives_none() {
        assert!(View::of_dispatch(&camera(), [0.1, 1000.0], 0.5, true).is_none());
    }
}

/// The scene without the title's interface, for XeSS frame generation
/// ([`tag_xess`]): `back`, the swap chain's buffer as the present's list
/// has it after the picture was drawn and before the title's planes over it
/// are, in `state`.
pub(crate) struct Hudless<'a> {
    pub back: &'a ID3D12Resource,
    pub state: D3D12_RESOURCE_STATES,
}

/// A present through XeSS's swap chain would hand it a dispatch's inputs
/// ([`tag_xess`]): frames are asked for and a dispatch's are waiting. Only
/// then is the scene drawn without the interface for it.
pub(crate) fn xess_inputs_waiting() -> bool {
    xess_active() && held(&SUBMITTED).is_some()
}

/// At a present through XeSS's swap chain: hands `presenter` the inputs of
/// the dispatch last submitted, on `list` (the present's, open) for the
/// title's `frame`, presented at `output`; or nothing to generate where
/// there are none, the frame is `plain` (read back, stretched), or they do
/// not fit what XeSS is told at its creation (inverted depth, unjittered
/// motion vectors at the render size). `hud`: the title lays an interface
/// plane over the picture, kept out where `hudless` is the scene before it.
#[allow(clippy::too_many_arguments)]
pub(crate) fn tag_xess(
    host: &Host,
    presenter: &mut crate::xefg::Presentation,
    list: &HostList,
    frame: u64,
    output: [u32; 2],
    plain: bool,
    hud: bool,
    hudless: Option<Hudless<'_>>,
) {
    let inputs = held(&SUBMITTED).take();
    // F10 can change the count while the inputs are being prepared.
    let generated = asked();
    let fitting = inputs.filter(|_| xess_generates() && generated > 0 && !plain).and_then(|input| {
        if !input.depth_inverted
            || input.vectors_jittered
            || input.vectors_size != input.render
            || input.vectors_at_output
            || !input.render.into_iter().zip(output).all(|(render, out)| render > 0 && render <= out)
        {
            static SAID: AtomicBool = AtomicBool::new(false);
            if !SAID.swap(true, Relaxed) {
                tracing::warn!(
                    render = ?input.render, motion = ?input.vectors_size, ?output,
                    inverted = input.depth_inverted, jittered = input.vectors_jittered,
                    at_output = input.vectors_at_output,
                    "XeSS frame generation: depth or motion vectors it cannot take; nothing generated (said once)"
                );
            }
            return None;
        }
        let flatten = |matrix: M4| std::array::from_fn(|i| matrix[i / 4][i % 4] as f32);
        let matrices = match input.camera.as_ref().and_then(|camera| View::of(camera, &input)) {
            Some(view) => Some((flatten(view.from_world), flatten(view.to_clip))),
            // Motion vectors of the whole screen carry the camera's motion
            // already: the dispatch's projection where the camera does not
            // match it.
            None => crate::xefg::dispatch_matrices(input.render, input.planes, input.fov),
        };
        matrices.map(|m| (input, m))
    });
    let Some((inputs, (view, projection))) = fitting else {
        presenter.before_present(&list.list, frame, None);
        return;
    };
    // As for ANR: the copies may have been written by a title list on the
    // compute queue, and the present's list reads them on the graphics one.
    host.graphics_after_compute();
    let textures = [&inputs.copies.depth, &inputs.copies.vectors];
    let copy_source = D3D12_RESOURCE_STATE_COPY_SOURCE;
    // SAFETY: the list is open; the copies rest in INPUT_REST between
    // lists, and the SDK leaves what it reads in the state it came in.
    unsafe { crate::barriers::resource_barrier_host(list, &textures.map(|t| transition(t, INPUT_REST, copy_source))) };
    if let Some(h) = &hudless {
        // SAFETY: the back buffer, in `h.state` on this list.
        unsafe { crate::barriers::resource_barrier_host(list, &[transition(h.back, h.state, copy_source)]) };
    }
    presenter.before_present(
        &list.list,
        frame,
        Some(crate::xefg::Frame {
            depth: textures[0],
            motion: textures[1],
            hud,
            hudless: hudless.as_ref().map(|h| (h.back, output, "the scene before the title's interface plane")),
            render: inputs.render,
            view,
            projection,
            jitter: inputs.jitter.map(|v| v.clamp(-0.5, 0.5)),
            motion_scale: inputs.vectors_scale,
            reset: inputs.reset,
            generated,
        }),
    );
    if let Some(h) = &hudless {
        // SAFETY: the SDK recorded its copy; the back buffer goes back.
        unsafe { crate::barriers::resource_barrier_host(list, &[transition(h.back, copy_source, h.state)]) };
    }
    // SAFETY: as above: back to rest for the next list that uses them.
    unsafe { crate::barriers::resource_barrier_host(list, &textures.map(|t| transition(t, copy_source, INPUT_REST))) };
    // Until the present's list has run; a ring pair is free again after.
    list.hold(Box::new(inputs.copies));
}

/// A list of ours and its allocator, our fence's value behind its last run,
/// and any inline fence-protected overlay hold pinned for that run.
struct OwnList {
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    sent: u64,
    ui_hold: Option<crate::overlay::batch::Hold>,
}

/// The pictures of ours a frame goes through: the title's own, kept until
/// it is shown, and the generated ones; and our copies of the planes the
/// title lays over its picture, each with the format it is read in.
struct Pictures {
    kept: ID3D12Resource,
    generated: Vec<ID3D12Resource>,
    over: Vec<(ID3D12Resource, DXGI_FORMAT)>,
    made_for: (u32, u32, i32),
    /// Width, height and format of each of the title's planes over it.
    over_for: Vec<(u64, u32, i32)>,
}

/// What a generator's context or feature is made for: one is made again
/// when any of it changes.
#[derive(Clone, Copy, PartialEq, Debug)]
struct Made {
    generator: Generator,
    /// The pictures' width, height and format.
    picture: (u32, u32, i32),
    render: [u32; 2],
    /// FSR's creation flags ([`crate::fsrfg::flags`]); for ANR 1 where its
    /// colours are HDR ([`crate::fsrfg::hdr_picture`]).
    flags: u32,
}

/// FSR's context (AMD's runtime's) or ANR's feature (its provider's), and
/// what it was made for.
struct Feature {
    of: Of,
    made_for: Made,
}

enum Of {
    Fsr(crate::fsrfg::Context),
    Anr(crate::anrfg::Feature),
}

/// One of our pictures to show.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Shown {
    Generated(usize),
    Kept,
}

/// A late pacer cannot display pictures at deadlines already passed.
/// Keep the newest one due, but never skip the title's own picture.
fn take_due(waiting: &mut VecDeque<(Instant, Shown)>, now: Instant) -> Option<(Shown, u64)> {
    let mut skipped = 0;
    while let Some(&(at, shown)) = waiting.front() {
        if at > now { break; }
        waiting.pop_front();
        if shown == Shown::Kept || waiting.front().is_none_or(|&(next, _)| next > now) {
            return Some((shown, skipped));
        }
        skipped += 1;
    }
    None
}

#[cfg(test)]
mod xess_tests {
    use super::{ANR_ID, XESS_ID, generator_of, generator_value, other_swap_chain};

    #[test]
    fn a_switch_to_or_from_xess_is_for_the_next_start() {
        let (plain, xess) = (Some(false), Some(true));
        // A run that started without XeSS: XeSS is for the next start, the
        // others are taken at once.
        assert!(other_swap_chain(XESS_ID, plain));
        for value in [0, 1, 2, ANR_ID] {
            assert!(!other_swap_chain(value, plain), "{value} is taken at once");
        }
        // A run that started with XeSS: every other generator is for the
        // next start, and XeSS goes on.
        assert!(!other_swap_chain(XESS_ID, xess));
        for value in [0, 1, 2, ANR_ID] {
            assert!(other_swap_chain(value, xess), "{value} is for the next start");
        }
        // Before the swap chain is made, whatever is asked is taken with it.
        for value in [0, 1, 2, ANR_ID, XESS_ID] {
            assert!(!other_swap_chain(value, None));
        }
    }

    #[test]
    fn xess_is_kept_as_asked_but_is_none_of_this_module_s_generators() {
        assert_eq!(generator_value(Some(XESS_ID)), XESS_ID);
        assert_eq!(generator_of(XESS_ID), None, "XeSS generates through its own swap chain, not here");
        assert_eq!(generator_value(Some(ANR_ID)), ANR_ID);
        assert_eq!(generator_value(Some(1)), 1);
        assert_eq!(generator_value(Some(5)), 0, "no generator: the default");
        assert_eq!(generator_value(Some(0)), 0);
        assert_eq!(generator_value(None), 0);
    }
}

#[cfg(test)]
mod anr_tests {
    use super::{ANR_ID, Generator, anr_conflict, generator_of, reset_frame};

    #[test]
    fn anr_is_taken_only_where_it_is_named() {
        assert_eq!(generator_of(ANR_ID), Some(Generator::Anr));
        assert_eq!(generator_of(1), Some(Generator::Dlss));
        assert_eq!(generator_of(2), Some(Generator::Fsr));
        for n in [0, 4, 5, u32::MAX] {
            assert_eq!(generator_of(n), None, "{n}: the default (DLSS, else FSR), never ANR");
        }
    }

    #[test]
    fn anr_is_not_offered_beside_streamline_or_amds_swap_chain() {
        assert!(anr_conflict(false, false).is_ok());
        assert!(anr_conflict(true, false).unwrap_err().contains("Streamline"));
        assert!(anr_conflict(false, true).unwrap_err().contains("FSR_FG_PROXY"));
        assert!(anr_conflict(true, true).is_err());
    }

    #[test]
    fn a_new_anr_feature_starts_its_history_and_fsr_s_rule_is_unchanged() {
        // (anr, anew, the title's reset, a camera before, a new feature)
        assert!(reset_frame(true, false, false, true, true), "ANR's new feature");
        assert!(!reset_frame(true, false, false, true, false), "ANR's steady frame");
        assert!(!reset_frame(false, false, false, true, true), "FSR's new context keeps its old rule");
        for anr in [false, true] {
            assert!(reset_frame(anr, true, false, true, false), "after a switch or a resize");
            assert!(reset_frame(anr, false, true, true, false), "the title's reset");
            assert!(reset_frame(anr, false, false, false, false), "no camera before");
        }
    }
}

#[cfg(test)]
#[test]
fn late_pacer_skips_only_superseded_generated_pictures() {
    let t = Instant::now();
    let at = |ms| t + Duration::from_millis(ms);
    let batch = || VecDeque::from([(at(8), Shown::Generated(1)), (at(16), Shown::Generated(2)), (at(24), Shown::Kept)]);
    let mut q = batch();
    assert!(take_due(&mut q, at(7)).is_none());
    for (ms, want) in [(8, Shown::Generated(1)), (16, Shown::Generated(2)), (24, Shown::Kept)] {
        assert!(take_due(&mut q, at(ms)) == Some((want, 0)));
    }
    let mut q = batch();
    assert!(take_due(&mut q, at(17)) == Some((Shown::Generated(2), 1)));
    assert!(take_due(&mut q, at(24)) == Some((Shown::Kept, 0)));
    let mut q = batch();
    assert!(take_due(&mut q, at(40)) == Some((Shown::Kept, 2)));
    assert!(q.is_empty());
}

/// Everything the presenting side has, under one lock: the thread that
/// presents the title's frames and [`pacer`] take turns.
struct Presenting {
    swap_chain: IDXGISwapChain3,
    /// The size and format of the swap chain's buffers.
    window: ([u32; 2], DXGI_FORMAT),
    /// The colour spaces (`DXGI_COLOR_SPACE_TYPE`) of the title's frame our
    /// pictures are of: its picture's, then each plane's over it. For HDR
    /// output (`crate::hdr`), which decodes each by its own.
    spaces: Vec<u32>,
    fence: ID3D12Fence,
    /// The value last signalled behind a list of ours.
    sent: u64,
    /// A list of ours failed after it may have been sent (its fence value
    /// not signalled): `sent` does not tell when everything has run.
    unsure: bool,
    lists: Vec<OwnList>,
    /// Retained GPU overlay output state exclusively owned by this presenter.
    ui: crate::overlay::batch::UiOutput,
    /// Set by `clear_presenting_for_resize` so resize re-prepares UI without
    /// polling any UI atomics on unchanged-size hidden frames.
    ui_invalidated: bool,
    pictures: Option<Arc<Pictures>>,
    feature: Option<Arc<Feature>>,
    /// What a feature that could not be made was asked for: not asked again.
    refused: Option<Made>,
    /// Things lists of ours name, each until our fence passes its value.
    retiring: Vec<(u64, Box<dyn std::any::Any + Send>)>,
    /// The pictures still to show of the title's last frame, with their times.
    waiting: VecDeque<(Instant, Shown)>,
    fsr_pacing: pacing::Pacing,
    /// The title's last present, and the time between its presents.
    last: Option<Instant>,
    interval: Duration,
    /// The last frame's camera, if the frame before this one was generated to.
    earlier: Option<View>,
    /// The next evaluation starts anew: the frame before it was not given
    /// to the feature.
    anew: bool,
    /// The time between the title's last two presents.
    step: Duration,
    failures: u32,
}

// SAFETY: host objects that are free-threaded (a swap chain, a fence, lists
// used by whoever holds the lock) and plain values.
unsafe impl Send for Presenting {}

static PRESENTING: Mutex<Option<Presenting>> = Mutex::new(None);

/// Told when [`Presenting::waiting`] gains a picture.
static WAITING: Condvar = Condvar::new();

impl Presenting {
    fn new(
        host: &Host,
        swap_chain: &IDXGISwapChain3,
        window: ([u32; 2], DXGI_FORMAT),
        prepare_ui: bool,
    ) -> Option<Presenting> {
        // SAFETY: plain object creation.
        let fence = unsafe { host.device.CreateFence::<ID3D12Fence>(0, D3D12_FENCE_FLAG_NONE) }.ok()?;
        let ui = if prepare_ui {
            crate::overlay::set_output_state(window.1, window.0[0], window.0[1]);
            let mut ui = crate::overlay::batch::UiOutput::with_coordinator(Arc::clone(&host.ui_prep_fg));
            ui.spawn_prepare(window.1, window.0[0], window.0[1]);
            ui
        } else {
            crate::overlay::batch::UiOutput::new()
        };
        Some(Presenting {
            swap_chain: swap_chain.clone(),
            window,
            spaces: Vec::new(),
            fence,
            sent: 0,
            unsure: false,
            lists: Vec::new(),
            ui,
            ui_invalidated: false,
            pictures: None,
            feature: None,
            refused: None,
            retiring: Vec::new(),
            waiting: VecDeque::new(),
            fsr_pacing: pacing::Pacing::default(),
            last: None,
            interval: Duration::from_micros(33_333),
            earlier: None,
            anew: true,
            step: Duration::from_micros(33_333),
            failures: 0,
        })
    }

    /// Fence value that must complete before a newly retired resource can be
    /// dropped: `u64::MAX` (device-removal sentinel) when a submission's fence
    /// signal failed so unconfirmed GPU work is quarantined rather than freed
    /// on an earlier fence value.
    fn retirement_fence(sent: u64, unsure: bool) -> u64 {
        if unsure { u64::MAX } else { sent }
    }

    /// Whether a resource retired at `fence_value` may be released at fence
    /// completion `completed`. Quarantined entries (`u64::MAX`) are only
    /// released on device removal (`completed == u64::MAX`).
    fn retirement_ready(fence_value: u64, completed: u64) -> bool {
        completed == u64::MAX || (fence_value != u64::MAX && fence_value <= completed)
    }

    /// Whether an owned command list tagged with `list_sent` is idle and safe
    /// to reset at fence completion `completed`. Never treats the D3D12
    /// device-removal sentinel (`u64::MAX`) as completed or safe to reuse.
    fn list_reusable(list_sent: u64, completed: u64) -> bool {
        completed != u64::MAX && list_sent != u64::MAX && list_sent <= completed
    }

    /// Re-tags every quarantined retirement entry (`u64::MAX`) to a subsequent
    /// confirmed fence value `confirmed` signaled on the same FIFO graphics
    /// queue, so a transient signal failure recovers cleanly once the queue
    /// confirms later work instead of leaking resources forever.
    fn bind_quarantined<T>(retiring: &mut [(u64, T)], confirmed: u64) {
        for (value, _) in retiring {
            if *value == u64::MAX {
                *value = confirmed;
            }
        }
    }

    /// Detaches retired items whose fence value has completed, preserving
    /// quarantined (`u64::MAX`) entries until device removal.
    fn take_ready_retirements<T>(retiring: &mut Vec<(u64, T)>, completed: u64) -> Vec<T> {
        retiring
            .extract_if(.., |(value, _)| Self::retirement_ready(*value, completed))
            .map(|(_, item)| item)
            .collect()
    }

    /// Queries `self.fence` and detaches completed retirements without
    /// touching quarantined entries.
    fn reap_retiring(&mut self) -> (u64, Vec<Box<dyn std::any::Any + Send>>) {
        // SAFETY: our fence.
        let finished = unsafe { self.fence.GetCompletedValue() };
        let gone = Self::take_ready_retirements(&mut self.retiring, finished);
        (finished, gone)
    }

    /// Records with `record` into a list of ours whose last run has
    /// finished (a new one if none has), runs it on the graphics queue and
    /// signals our fence behind it. False if there was no list or it did
    /// not run, or `record` said (false) that what it recorded must not
    /// run: that list is then thrown away unclosed.
    fn run(&mut self, host: &Host, record: impl FnOnce(&ID3D12GraphicsCommandList) -> bool) -> bool {
        self.run_with_hold(host, |list, _, _| record(list))
    }

    fn run_with_hold(
        &mut self,
        host: &Host,
        record: impl FnOnce(
            &ID3D12GraphicsCommandList,
            &mut Option<crate::overlay::batch::Hold>,
            &mut crate::overlay::batch::UiOutput,
        ) -> bool,
    ) -> bool {
        let (finished, gone) = self.reap_retiring();
        drop(gone);
        // `u64::MAX` is the D3D12 device-removal sentinel: never reset
        // allocators or submit further command lists onto a removed device.
        if finished == u64::MAX {
            return false;
        }
        for l in &mut self.lists {
            if Self::list_reusable(l.sent, finished)
                && let Some(h) = l.ui_hold.take()
            {
                self.ui.retire_hold(h);
            }
        }
        let mut index = match self.lists.iter().position(|l| Self::list_reusable(l.sent, finished)) {
            Some(i) => i,
            None => {
                // SAFETY: plain object creation.
                let made = unsafe {
                    (|| -> windows::core::Result<OwnList> {
                        let allocator: ID3D12CommandAllocator = host.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
                        let list: ID3D12GraphicsCommandList =
                            host.device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)?;
                        list.Close()?;
                        Ok(OwnList { allocator, list, sent: 0, ui_hold: None })
                    })()
                };
                match made {
                    Ok(list) => {
                        self.lists.push(list);
                        self.lists.len() - 1
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "frame generation: no host list");
                        return false;
                    }
                }
            }
        };
        // Drop excess finished spike allocators/lists beyond a small steady-state pool.
        const KEEP_OWN_LISTS: usize = 4;
        // In one pass: a backlog's lists can all finish at once.
        let (mut idle_kept, mut at, mut gone_before) = (0usize, 0usize, 0usize);
        self.lists.retain(|l| {
            let i = at;
            at += 1;
            let idle = Self::list_reusable(l.sent, finished);
            if i == index || !idle || idle_kept < KEEP_OWN_LISTS {
                idle_kept += usize::from(i != index && idle);
                return true;
            }
            gone_before += usize::from(i < index);
            false
        });
        index -= gone_before;
        let own = &mut self.lists[index];
        if let Some(h) = own.ui_hold.take() {
            self.ui.retire_hold(h);
        }
        // SAFETY: the list's last run has finished; `record` records into
        // an open list; the list is closed before it runs.
        let ran = unsafe {
            (|| -> windows::core::Result<bool> {
                own.allocator.Reset()?;
                own.list.Reset(&own.allocator, None)?;
                if !record(&own.list, &mut own.ui_hold, &mut self.ui) {
                    return Ok(false);
                }
                own.list.Close()?;
                host.run_own(&own.list, &self.fence, self.sent + 1).map(|()| true)
            })()
        };
        match ran {
            Ok(true) => {
                if let Some(h) = own.ui_hold.as_mut() {
                    h.confirm_submitted();
                    self.ui.commit_submitted();
                }
                self.sent += 1;
                own.sent = self.sent;
                if self.unsure {
                    // All submissions in `Presenting::run` execute on the same
                    // FIFO graphics queue (`Host::run_own`), so this confirmed
                    // fence signal orders strictly after any earlier uncertain
                    // submission. Bind quarantined lists and retirements to it.
                    Self::bind_quarantined(&mut self.retiring, self.sent);
                    for l in &mut self.lists {
                        if l.sent == u64::MAX {
                            l.sent = self.sent;
                        }
                    }
                    self.unsure = false;
                }
                true
            }
            Ok(false) => {
                // A provider may have recorded commands before it failed:
                // never sent, never reused. Roll back staged UI versions only if UI ran.
                if own.ui_hold.is_some() {
                    self.ui.rollback_unsubmitted();
                }
                let removed = self.lists.swap_remove(index);
                if let Some(h) = removed.ui_hold {
                    self.ui.retire_hold(h);
                }
                false
            }
            Err(e) => {
                if let Some(h) = own.ui_hold.as_mut() {
                    h.quarantine_uncertain();
                    self.ui.rollback_unsubmitted();
                }
                tracing::warn!(error = %e, "frame generation: a list of ours did not run");
                // The queue may have taken the list before its signal failed:
                // quarantine both this command list and subsequent retirements
                // until a later signal on this queue completes or the device is removed.
                own.sent = u64::MAX;
                self.unsure = true;
                false
            }
        }
    }

    /// Whether every list of ours has run, as far as can be known: the fence
    /// at `sent`, or the device removed (its fences read all ones).
    fn done(&self) -> bool {
        // SAFETY: our fence.
        let completed = unsafe { self.fence.GetCompletedValue() };
        completed == u64::MAX || (!self.unsure && completed >= self.sent)
    }

    /// Whether every list of ours has completed on a live (non-removed) device.
    fn done_live(&self) -> bool {
        if crate::host::device_removed() {
            return false;
        }
        // SAFETY: our fence.
        let completed = unsafe { self.fence.GetCompletedValue() };
        completed != u64::MAX && !self.unsure && completed >= self.sent
    }

    /// Keeps `thing` until the list of ours run last has finished (or until
    /// device removal if an earlier submission's fence signal failed).
    fn retire(&mut self, thing: Box<dyn std::any::Any + Send>) {
        self.retiring.push((Self::retirement_fence(self.sent, self.unsure), thing));
    }

    /// Shows one of our pictures: put into the swap chain's buffer on a
    /// list of ours, with the planes over it, then presented.
    /// Takes the caller's single [`crate::overlay::Visible`] snapshot so hidden
    /// presentations never perform redundant visibility loads.
    /// Presents `shown` of the pictures to the swap chain, compositing any
    /// active overlay. When `mark_reflex` is true (the synchronous present
    /// belonging to the title's currently claimed Reflex frame, excluding
    /// `catch_up` and background `pacer` presents), emits `SubmitEnd` right
    /// after list submission and brackets `swap_chain.Present` with
    /// `PresentStart`/`PresentEnd`.
    fn show(&mut self, host: &Host, shown: Shown, vis: crate::overlay::Visible, mark_reflex: bool) -> Option<pacing::Call> {
        let pictures = self.pictures.clone()?;
        let source = match shown {
            Shown::Kept => &pictures.kept,
            Shown::Generated(i) => &pictures.generated[i],
        };
        // SAFETY: our swap chain.
        let back = unsafe {
            let index = self.swap_chain.GetCurrentBackBufferIndex();
            self.swap_chain.GetBuffer::<ID3D12Resource>(index)
        };
        let back = back.ok()?;
        let (size, format) = self.window;
        // Under HDR output every plane is drawn by the HDR pass (`crate::hdr`),
        // decoded by the colour space it had when these pictures were made.
        let hdr = crate::hdr::active();
        let spaces = self.spaces.clone();
        // Copied where it has the window's size, drawn stretched where not.
        let whole = [pictures.made_for.0, pictures.made_for.1] == size && !hdr;
        let (booting, mut overlay_shown) = if vis.empty() {
            (false, false)
        } else {
            let b = vis.boot() && !crate::overlay::boot::check_dismissed();
            (b, !b && vis.has_panels())
        };
        let ran = self.run_with_hold(host, |list, ui_hold, ui| {
            let mut state = D3D12_RESOURCE_STATE_PRESENT;
            let to = |state: &mut D3D12_RESOURCE_STATES, next: D3D12_RESOURCE_STATES| {
                if *state != next {
                    // SAFETY: an open list of ours and the swap chain's
                    // current buffer, in the state the list left it in.
                    unsafe { crate::barriers::resource_barrier(list, &[transition(&back, *state, next)]) };
                    *state = next;
                }
            };
            // SAFETY: an open list of ours, the swap chain's current buffer
            // and textures of ours in their states of rest.
            unsafe {
                if !booting && ui.has_boot_resources() {
                    ui.release_boot_if_done();
                }
                if !vis.has_progress() && ui.has_legacy_progress_cache() {
                    ui.release_legacy_progress_cache();
                }
                let mut boot_drawn = false;
                if booting {
                    let retained_ok = {
                        let hold = ui_hold.get_or_insert_with(crate::overlay::batch::Hold::empty);
                        ui.draw_boot(host, list, &back, &mut state, format, size[0], size[1], hold)
                    };
                    if retained_ok {
                        boot_drawn = true;
                    } else {
                        match crate::overlay::boot::resolve_boot_fallback(
                            crate::overlay::boot::check_dismissed(),
                            crate::overlay::batch::shaders_available(),
                            crate::overlay::batch::renderer_failed(),
                        ) {
                            crate::overlay::boot::BootFallbackAction::RenderScene => {
                                ui.rollback_unsubmitted();
                                overlay_shown = vis.has_panels();
                            }
                            crate::overlay::boot::BootFallbackAction::ClearCanvas => {
                                to(&mut state, D3D12_RESOURCE_STATE_RENDER_TARGET);
                                crate::overlay::boot::clear_canvas(host, list, &back, format, 1);
                                boot_drawn = true;
                            }
                            crate::overlay::boot::BootFallbackAction::LegacyFallback => {
                                if let Some(copy_src) = ui.resolve_legacy_boot(format, size[0], size[1], vis) {
                                    to(&mut state, D3D12_RESOURCE_STATE_RENDER_TARGET);
                                    crate::overlay::boot::clear_black(host, list, &back, 1);
                                    to(&mut state, D3D12_RESOURCE_STATE_COPY_DEST);
                                    let buf =
                                        crate::overlay::boot::copy_legacy_ready(list, &back, size[0], size[1], copy_src);
                                    ui_hold
                                        .get_or_insert_with(crate::overlay::batch::Hold::empty)
                                        .legacy_boot = Some(buf);
                                    boot_drawn = true;
                                } else if crate::overlay::boot::check_dismissed() {
                                    ui.rollback_unsubmitted();
                                    overlay_shown = vis.has_panels();
                                } else {
                                    to(&mut state, D3D12_RESOURCE_STATE_RENDER_TARGET);
                                    crate::overlay::boot::clear_black(host, list, &back, 1);
                                    boot_drawn = true;
                                }
                            }
                        }
                    }
                }
                if boot_drawn {
                    if crate::fsrfg::proxy() && running() == Some(Generator::Fsr) {
                        crate::fsrfg::set_interface(None);
                    }
                } else {
                    if whole {
                        to(&mut state, D3D12_RESOURCE_STATE_COPY_DEST);
                        list.CopyResource(&back, source);
                    }
                    let by_hdr = hdr && {
                        to(&mut state, D3D12_RESOURCE_STATE_RENDER_TARGET);
                        let space_of = |i: usize| spaces.get(i).copied().unwrap_or(0);
                        let planes: Vec<crate::hdr::Plane> =
                            std::iter::once((source, DXGI_FORMAT(pictures.made_for.2), space_of(0)))
                                .chain(pictures.over.iter().enumerate().map(|(i, (plane, viewed))| (plane, *viewed, space_of(i + 1))))
                                .collect();
                        crate::hdr::record(host, list, &back, size, format, &planes)
                    };
                    // Without HDR output, and where its pass drew nothing (it
                    // could not be made): the planes as they are.
                    // Under AMD's swap chain the planes over the picture (the
                    // interface) are drawn by its present callback over every
                    // picture it shows (`crate::fsrfg::set_interface`), so they
                    // go through no generation: here only the picture.
                    let amd_ui = !by_hdr && crate::fsrfg::proxy() && running() == Some(Generator::Fsr);
                    if amd_ui {
                        crate::fsrfg::set_interface(Some(crate::fsrfg::UiPlanes {
                            planes: pictures.over.clone(),
                            size,
                            format,
                        }));
                    }
                    if !by_hdr && (!whole || (!amd_ui && !pictures.over.is_empty())) {
                        to(&mut state, D3D12_RESOURCE_STATE_RENDER_TARGET);
                        if !whole {
                            crate::planes::record(host, list, &back, size, format, source, DXGI_FORMAT(pictures.made_for.2), false);
                        }
                        if !amd_ui {
                            for (plane, viewed) in &pictures.over {
                                crate::planes::record(host, list, &back, size, format, plane, *viewed, true);
                            }
                        }
                    }
                }
                if overlay_shown {
                    let retained_hud_published = vis.has_hud()
                        && crate::overlay::batch::retained_ready()
                        && crate::overlay::after_sunset::published_version(crate::overlay::batch::Surface::Hud) != 0;
                    // Record active legacy HUD panels BEFORE retained Progress so
                    // frame-local `legacy_hud_rects` reflects the exact rects drawn
                    // into this command list (immune to concurrent show/hide races).
                    let mut legacy_hud_drawn = false;
                    let mut legacy_hud_rects = [None; 2];
                    if vis.has_hud_panel() && !retained_hud_published {
                        to(&mut state, D3D12_RESOURCE_STATE_COPY_DEST);
                        let recorded = crate::overlay::record_filtered(
                            host,
                            list,
                            &back,
                            format,
                            size[0],
                            size[1],
                            false,
                            true,
                            true,
                        );
                        legacy_hud_rects = recorded.hud_rects;
                        if let Some(bufs) = recorded.panels {
                            let hold = ui_hold.get_or_insert_with(crate::overlay::batch::Hold::empty);
                            if let Some(existing) = hold.legacy_panels.as_mut() {
                                existing.extend(bufs);
                            } else {
                                hold.legacy_panels = Some(bufs);
                            }
                        }
                        legacy_hud_drawn = true;
                    }
                    let (hud_drawn, prog_drawn) = if vis.has_hud() || vis.has_progress() {
                        let hold = ui_hold.get_or_insert_with(crate::overlay::batch::Hold::empty);
                        ui.draw_retained_surfaces(
                            host,
                            list,
                            &back,
                            &mut state,
                            format,
                            size[0],
                            size[1],
                            vis,
                            &legacy_hud_rects,
                            hold,
                        )
                    } else {
                        (false, false)
                    };
                    if vis.has_progress()
                        && !prog_drawn
                        && crate::overlay::batch::use_legacy_fallback()
                        && let Some(copy_src) = ui.resolve_legacy_progress(format, size[0], size[1])
                    {
                        to(&mut state, D3D12_RESOURCE_STATE_COPY_DEST);
                        let buf = crate::overlay::copy_legacy_progress(
                            list,
                            &back,
                            size[0],
                            size[1],
                            &legacy_hud_rects,
                            copy_src,
                        );
                        ui_hold
                            .get_or_insert_with(crate::overlay::batch::Hold::empty)
                            .legacy_progress = Some(buf);
                    }
                    let need_fallback_hud = vis.has_hud_panel() && !hud_drawn && !legacy_hud_drawn;
                    if vis.has_menu() || need_fallback_hud {
                        to(&mut state, D3D12_RESOURCE_STATE_COPY_DEST);
                        if let Some(bufs) = crate::overlay::record_filtered(
                            host,
                            list,
                            &back,
                            format,
                            size[0],
                            size[1],
                            !need_fallback_hud,
                            true,
                            !vis.has_menu(),
                        )
                        .panels
                        {
                            let hold = ui_hold.get_or_insert_with(crate::overlay::batch::Hold::empty);
                            if let Some(existing) = hold.legacy_panels.as_mut() {
                                existing.extend(bufs);
                            } else {
                                hold.legacy_panels = Some(bufs);
                            }
                        }
                    }
                }
                to(&mut state, D3D12_RESOURCE_STATE_PRESENT);
            }
            true
        });
        let call = if ran {
            if mark_reflex {
                crate::reflex::submit_end();
            }
            self.present(vis, mark_reflex)
        } else {
            None
        };
        if shown == Shown::Kept {
            self.fsr_pacing.kept(call);
        }
        call
    }

    fn present(&self, vis: crate::overlay::Visible, mark_reflex: bool) -> Option<pacing::Call> {
        let _zone = larp_tracy::zone!("frame generation: swap chain Present");
        // SAFETY: our swap chain, whose current buffer a list on the queue writes.
        if mark_reflex {
            crate::reflex::present_starting();
        }
        let before = Instant::now();
        let result = unsafe { self.swap_chain.Present(0, crate::host::present_flags()) };
        let returned = Instant::now();
        if mark_reflex {
            crate::reflex::present_ending();
        }
        let wait = returned.duration_since(before);
        if vis.has_hud_detailed() {
            sample_present_with_vis(result, wait, vis);
        }
        crate::host::presented_with_vis(result, vis);
        held(&WAITS).present.push(micros(wait));
        PRESENTED.fetch_add(1, Relaxed);
        shown_pacing();
        (result == windows::Win32::Foundation::S_OK).then_some(pacing::Call { entered: before, returned })
    }

    /// The title's next frame is here: of what still waits, the generated
    /// pictures are let go and the title's own picture is shown now.
    fn catch_up(&mut self, host: &Host, vis: crate::overlay::Visible) {
        let waiting = std::mem::take(&mut self.waiting);
        for (_, shown) in waiting {
            match shown {
                Shown::Generated(_) => {
                    DROPPED.fetch_add(1, Relaxed);
                }
                Shown::Kept => {
                    LATE.fetch_add(1, Relaxed);
                    self.show(host, Shown::Kept, vis, false);
                }
            }
        }
    }

    /// Waits until every list of ours has run (bounded: a removed device
    /// never signals). True if they have; never while [`Presenting::unsure`]
    /// on a live device.
    fn wait(&self) -> bool {
        let until = Instant::now() + Duration::from_secs(2);
        loop {
            if self.done() {
                return true;
            }
            if Instant::now() >= until {
                return false;
            }
            std::thread::sleep(Duration::from_micros(200));
        }
    }

    /// Our pictures for a frame of this size and format, with `count`
    /// generated ones, and our copies for the planes `over` it.
    fn pictures_for(&mut self, size: [u32; 2], format: DXGI_FORMAT, count: usize, over: &[Over]) -> Option<Arc<Pictures>> {
        let key = (size[0], size[1], format.0);
        let (over_descs, over_for): (Vec<_>, Vec<_>) = over.iter().map(|plane| describe(&plane.0.texture)).unzip();
        if let Some(p) =
            self.pictures.as_ref().filter(|p| p.made_for == key && p.generated.len() == count && p.over_for == over_for)
        {
            return Some(p.clone());
        }
        let desc = picture_desc(size, format);
        let kept = texture(&desc, PICTURE_REST)?;
        let generated = (0..count).map(|_| texture(&desc, PICTURE_REST)).collect::<Option<Vec<_>>>()?;
        // As the title's, less what only its own use needs: a copy is
        // written by copies and read by the draw.
        let over = over_descs
            .into_iter()
            .zip(over)
            .map(|(mut desc, plane)| {
                desc.Alignment = 0;
                desc.Flags = D3D12_RESOURCE_FLAG_NONE;
                Some((texture(&desc, OVER_REST)?, plane.1))
            })
            .collect::<Option<Vec<_>>>()?;
        let made = Arc::new(Pictures { kept, generated, over, made_for: key, over_for });
        if let Some(old) = self.pictures.replace(made.clone()) {
            self.retire(Box::new(old));
        }
        Some(made)
    }
}

/// The description of one of our pictures: `size` of `format`, which a
/// generator writes as unordered access.
fn picture_desc(size: [u32; 2], format: DXGI_FORMAT) -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Width: u64::from(size[0]),
        Height: size[1],
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        ..Default::default()
    }
}

/// Makes the context or feature `made` names (ANR's on `list`); why not,
/// where it could not be made.
fn make_feature(list: &ID3D12GraphicsCommandList, made: Made) -> Result<Feature, String> {
    let _zone = larp_tracy::zone!("frame generation: make the feature");
    let (picture, render) = (made.picture, made.render);
    // (What the context takes of the card is in no pool of the account:
    // the system's figures around its making say it.)
    let memory = |when| {
        if let Some(host) = crate::host::host() {
            host.log_video_memory(when);
        }
    };
    memory("right before the frame generation feature is made");
    if made.generator == Generator::Anr {
        // Its real-frame output is a picture of its own, never one shown.
        let feature = texture(&picture_desc([picture.0, picture.1], DXGI_FORMAT(picture.2)), D3D12_RESOURCE_STATE_UNORDERED_ACCESS)
            .ok_or_else(|| "ANR frame generation: no texture for its real frame".to_owned())
            .and_then(|real| crate::anrfg::Feature::make(list, picture, render, made.flags & 1 != 0, real));
        memory("right after the frame generation feature is made");
        return match feature {
            Ok(feature) => {
                FEATURES.fetch_add(1, Relaxed);
                tracing::info!(
                    picture = format_args!("{}x{} format {}", picture.0, picture.1, picture.2),
                    render = format_args!("{}x{}", render[0], render[1]),
                    hdr = made.flags & 1 != 0,
                    "ANR frame generation: feature made"
                );
                Ok(Feature { of: Of::Anr(feature), made_for: made })
            }
            Err(why) => {
                tracing::error!(
                    picture = format_args!("{}x{} format {}", picture.0, picture.1, picture.2),
                    render = format_args!("{}x{}", render[0], render[1]),
                    "{why}; the title's frames are presented as they are"
                );
                Err(why)
            }
        };
    }
    let context = crate::fsrfg::Context::make([picture.0, picture.1], DXGI_FORMAT(picture.2), render, made.flags);
    memory("right after the frame generation feature is made");
    let context = match context {
        Ok(context) => context,
        Err(why) => {
            tracing::error!(
                picture = format_args!("{}x{} format {}", picture.0, picture.1, picture.2),
                render = format_args!("{}x{}", render[0], render[1]),
                flags = format_args!("{:#x}", made.flags),
                "FSR frame generation: {why}; the title's frames are presented as they are"
            );
            return Err(format!("FSR frame generation: {why}"));
        }
    };
    FEATURES.fetch_add(1, Relaxed);
    *held(&FSR_RUNS) = Some(context.provider.clone());
    tracing::info!(
        picture = format_args!("{}x{} format {}", picture.0, picture.1, picture.2),
        render = format_args!("{}x{}", render[0], render[1]),
        flags = format_args!("{:#x}", made.flags),
        version = %context.provider,
        id = format_args!("{:#x}", context.provider_id),
        card_memory_mb = context.memory / (1 << 20),
        "FSR frame generation: context made"
    );
    Ok(Feature { of: Of::Fsr(context), made_for: made })
}

/// A plane the title lays over its picture (a title texture's host copy)
/// and the format it is read in.
pub(crate) type Over<'a> = (&'a crate::resource::HostTexture, DXGI_FORMAT);

/// `generator` goes off at the title's next present ([`switch`]) and stays
/// off: what failed would fail again.
fn give_up(generator: Generator, why: std::fmt::Arguments) {
    if GAVE_UP[generator.index()].set(why.to_string()).is_ok() {
        let after = if ASKED_GENERATOR.load(Relaxed) == 0 {
            "the other generator takes over where it can"
        } else {
            "the title's frames are presented as they are"
        };
        tracing::error!("{} frame generation is off for the rest of the run: {why}; {after}", generator.name());
    }
}

/// Inputs gathered so far are let go: no present takes them.
fn forget_inputs() {
    {
        let mut pending = held(&PENDING);
        pending.clear();
        PENDING_ANY.store(false, Relaxed);
    }
    *held(&SUBMITTED) = None;
    let old_ring = std::mem::take(&mut *held(&RING));
    drop(old_ring);
}

/// Takes up `wanted`, the generator and count asked for, at this present
/// of the title's where they are not the ones in use (the module's comment
/// says what each change does); the count in use after.
fn switch(
    presenting: &mut Option<Presenting>,
    host: &Host,
    swap_chain: &IDXGISwapChain3,
    window: ([u32; 2], DXGI_FORMAT),
    (generator, wanted): (Generator, u32),
    vis: crate::overlay::Visible,
) -> u32 {
    let current = generated_each();
    if wanted == current && (wanted == 0 || running() == Some(generator)) {
        return current;
    }
    if wanted == 0 {
        if let Some(mut p) = presenting.take() {
            // The last frame's own picture before the caller presents this
            // one; then nothing of ours runs when all of it is released.
            p.catch_up(host, vis);
            if p.wait() {
                for l in &mut p.lists {
                    if let Some(h) = l.ui_hold.take() {
                        p.ui.retire_hold(h);
                    }
                }
            } else {
                tracing::warn!(
                    "frame generation: off; its present lists had not run after 2 s, their memory goes once they have"
                );
                p.ui.detach_from_coordinator();
                held(&REAP).push(p);
            }
        }
        forget_inputs();
        GENERATED_EACH.store(0, Relaxed);
        RUNNING.store(0, Relaxed);
        crate::overlay::perf::reset_timing(Some(vis));
        tracing::info!("frame generation: off; the title's frames are presented as they are");
        return 0;
    }
    match presenting {
        Some(p) => {
            p.anew = true;
            p.earlier = None;
            p.failures = 0;
            p.fsr_pacing = pacing::Pacing::default();
            if running() != Some(generator) {
                // The next generator's inputs are copied as it copies them
                // (ANR's into their ring): none of the one before's are taken.
                forget_inputs();
            }
        }
        None => {
            // Of frames before it was on, and maybe of one long before.
            forget_inputs();
            let Some(made) = Presenting::new(host, swap_chain, window, true) else {
                give_up(generator, format_args!("no fence"));
                return 0;
            };
            *presenting = Some(made);
            static PACER: Once = Once::new();
            PACER.call_once(|| {
                let _ = std::thread::Builder::new().name("larp-frame-pacer".into()).spawn(pacer);
            });
        }
    }
    GENERATED_EACH.store(wanted, Relaxed);
    RUNNING.store(generator.index() as u32 + 1, Relaxed);
    crate::overlay::perf::reset_timing(Some(vis));
    tracing::info!(
        generated_each = wanted,
        "{} frame generation: on, {wanted} generated to each frame of the title ({}x)",
        generator.name(),
        wanted + 1
    );
    wanted
}

/// The title presents `shown` (a title texture's host copy of `size`)
/// with the planes `over` it, in a window of `window`; `format` is the
/// pictures', which fits `shown`, and `back` the swap chain's (the same,
/// but under HDR output, `crate::hdr`); `spaces` are the colour spaces the
/// title presents them in, `shown`'s and then each of `over`'s. True: its picture is shown by us,
/// after the frames generated before it. False: the caller presents it as
/// it always did (`plain`: it has to, the frame is read back at once), and
/// nothing of ours waits to be shown.
#[allow(clippy::too_many_arguments)]
pub(crate) fn present(
    host: &Host,
    swap_chain: &IDXGISwapChain3,
    shown: &crate::resource::HostTexture,
    over: &[Over],
    spaces: &[u32],
    size: [u32; 2],
    window: [u32; 2],
    format: DXGI_FORMAT,
    back: DXGI_FORMAT,
    plain: bool,
    vis: crate::overlay::Visible,
) -> bool {
    let mut target = wanted();
    // DLSS: Streamline generates, presents and paces on Host::present's own
    // command list (`tag_streamline` -> `streamline_after_submit` ->
    // `streamline_after_present`).
    if target.0 == Generator::Dlss {
        {
            // The layer's own generation (FSR's) goes off first.
            let mut presenting = held(&PRESENTING);
            if presenting.is_some() {
                switch(&mut presenting, host, swap_chain, (window, back), (Generator::Fsr, 0), vis);
            }
        }
        streamline_prepare(host, target.1, vis);
        return false;
    }
    // FSR or ANR, shown by the layer; Streamline's goes off first.
    if SL_EACH.load(Relaxed) != 0 {
        streamline_off(host, target.1 != 0, vis);
    }
    // ANR's provider is loaded and initialised on the host's device at the
    // first present it is on for, once, and the count held to the cap it
    // reports before anything is made for it.
    if target.0 == Generator::Anr && target.1 != 0 && crate::anrfg::max_generated().is_none() {
        let _zone = larp_tracy::zone!("frame generation: load ANR's provider");
        match crate::anrfg::prepare(&host.device) {
            Ok(cap) => target.1 = target.1.min(cap),
            Err(why) => {
                give_up(Generator::Anr, format_args!("{why}"));
                target.1 = 0;
            }
        }
    }
    if target.1 == 0 && generated_each() == 0 {
        // Off, and nothing of ours is left.
        return false;
    }
    let arrival = Instant::now();
    let mut presenting = held(&PRESENTING);
    let _zone = larp_tracy::zone!("frame generation: present");
    let each = switch(&mut presenting, host, swap_chain, (window, back), target, vis);
    if each == 0 {
        return false;
    }
    let generator = target.0;
    let Some(p) = presenting.as_mut() else { return false };
    // Collect completed retirements, inline UI holds, and dismissed boot
    // resources on every active present so early returns (`plain`, `NO_INPUTS`,
    // `NO_CAMERA`, failures) can never strand the ring, holds, or boot caches.
    let (finished, gone) = p.reap_retiring();
    drop(gone);
    if finished != u64::MAX {
        for l in &mut p.lists {
            if Presenting::list_reusable(l.sent, finished)
                && let Some(h) = l.ui_hold.take()
            {
                p.ui.retire_hold(h);
            }
        }
    }
    if !vis.boot() && p.ui.has_boot_resources() {
        p.ui.release_boot_if_done();
    }
    if !vis.has_progress() && p.ui.has_legacy_progress_cache() {
        p.ui.release_legacy_progress_cache();
    }
    if p.swap_chain != *swap_chain {
        p.swap_chain = swap_chain.clone();
    }
    // What still waits is shown in the window as it was when it was made.
    p.catch_up(host, vis);
    if p.window != (window, back) || p.ui_invalidated {
        p.window = (window, back);
        p.ui_invalidated = false;
        crate::overlay::set_output_state(back, window[0], window[1]);
        p.ui.spawn_prepare(back, window[0], window[1]);
    }
    if crate::hdr::active() && p.spaces.first() != spaces.first() {
        // Nothing is generated between pictures of two encodings (the
        // planes over them are not generated from).
        p.anew = true;
        p.earlier = None;
    }
    if p.spaces != spaces {
        p.spaces = spaces.to_vec();
    }
    TITLE_FRAMES.fetch_add(1, Relaxed);
    let now = Instant::now();
    if let Some(last) = p.last.replace(now) {
        p.step = now.duration_since(last);
        // Half the last step and half the one before: one long frame does
        // not double the next frame's steps.
        let step = p.step.clamp(Duration::from_millis(4), Duration::from_millis(100));
        p.interval = (p.interval + step) / 2;
    }
    let inputs = held(&SUBMITTED).take();
    // Why this frame is presented as it is, if it is.
    let aside = |p: &mut Presenting, counter: &AtomicU64| {
        counter.fetch_add(1, Relaxed);
        p.anew = true;
        p.earlier = None;
        false
    };
    if plain {
        return aside(p, &STEPPED_ASIDE);
    }
    let Some(inputs) = inputs else {
        return aside(p, &NO_INPUTS);
    };
    let Some(view) = inputs.camera.as_ref().and_then(|camera| View::of(camera, &inputs)) else {
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Relaxed) {
            tracing::warn!(
                camera = ?inputs.camera,
                planes = ?inputs.planes,
                fov = inputs.fov,
                "frame generation: the title's viewport record is not the camera of its upscaler dispatch (no \
                 record, axes not of length one and at right angles, or other planes or field of view); such frames \
                 are presented as they are (said once; counted)"
            );
        }
        return aside(p, &NO_CAMERA);
    };
    {
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Relaxed) {
            tracing::debug!(
                camera = ?inputs.camera,
                render = format_args!("{}x{}", inputs.render[0], inputs.render[1]),
                motion_vectors = format_args!("{}x{} scale {} {}", inputs.vectors_size[0], inputs.vectors_size[1], inputs.vectors_scale[0], inputs.vectors_scale[1]),
                jitter = format_args!("{} {}", inputs.jitter[0], inputs.jitter[1]),
                depth_inverted = inputs.depth_inverted,
                picture = format_args!("{}x{} format {}", size[0], size[1], format.0),
                window = format_args!("{}x{}", window[0], window[1]),
                planes_over = over.len(),
                "frame generation: the first frame with inputs"
            );
        }
    }
    let failed = &FAILED[generator.index()];
    let picture = (size[0], size[1], format.0);
    let picture_space = spaces.first().copied().unwrap_or(0);
    let anr = generator == Generator::Anr;
    let wanted = Made {
        generator,
        picture,
        render: inputs.render,
        flags: match generator {
            Generator::Dlss => 0,
            Generator::Fsr => {
                crate::fsrfg::flags(inputs.depth_inverted, inputs.vectors_jittered, inputs.vectors_at_output, format, picture_space)
            }
            // A change of encoding makes ANR's feature anew.
            Generator::Anr => u32::from(crate::fsrfg::hdr_picture(format, picture_space)),
        },
    };
    if p.refused == Some(wanted) {
        return aside(p, failed);
    }
    let Some(pictures) = p.pictures_for(size, format, each as usize, over) else {
        give_up(generator, format_args!("no textures for the generated frames"));
        return aside(p, failed);
    };
    let mut feature = p.feature.clone().filter(|f| f.made_for == wanted);
    let reset = reset_frame(anr, p.anew, inputs.reset, p.earlier.is_some(), feature.is_none());
    if reset {
        p.fsr_pacing.discontinuity();
    }
    // ANR starts its history anew on a reset frame: this frame against itself.
    let earlier = if anr && reset { view } else { p.earlier.unwrap_or(view) };
    // The matrices ANR's provider is pointed to, read until its list has
    // run: kept with what that list names.
    let matrices = anr.then(|| Box::new(Matrices::of(&view, &earlier)));
    let mut made: Option<Result<Arc<Feature>, String>> = None;
    // Why the generation failed, if it did.
    let mut failure: Option<String> = None;
    let swap_chain = p.swap_chain.as_raw();
    let frame_ms = p.step.as_secs_f32() * 1000.0;
    // Depth and motion copies may have been written by a title list on the
    // compute queue, while both FSR-FG and ANR read them on the graphics queue.
    host.graphics_after_compute();
    let ran = p.run(host, |list| {
        if feature.is_none() {
            let new = make_feature(list, wanted).map(Arc::new);
            feature = new.as_ref().ok().cloned();
            let refused = new.is_err();
            made = Some(new);
            if refused && anr {
                // The provider's failed creation is not run.
                return false;
            }
        }
        // SAFETY: an open list of ours; the title's textures, read where
        // the layouts they have hold a copy's read or bracketed to where
        // one does (`crate::barriers::bracket`); our pictures and copies in
        // their states of rest, which they are left in.
        unsafe {
            let (mut read, mut unread) = crate::barriers::bracket(shown, crate::barriers::ACCESS_COPY_SOURCE);
            for plane in over {
                let (there, from) = crate::barriers::bracket(plane.0, crate::barriers::ACCESS_COPY_SOURCE);
                read.extend(there);
                unread.extend(from);
            }
            crate::barriers::record_textures(list, &read);
            crate::barriers::resource_barrier(
                list,
                &[transition(&pictures.kept, PICTURE_REST, D3D12_RESOURCE_STATE_COPY_DEST)],
            );
            list.CopyResource(&pictures.kept, &shown.texture);
            for ((ours, _), plane) in pictures.over.iter().zip(over) {
                crate::barriers::resource_barrier(
                    list,
                    &[transition(ours, OVER_REST, D3D12_RESOURCE_STATE_COPY_DEST)],
                );
                list.CopyResource(ours, &plane.0.texture);
                crate::barriers::resource_barrier(
                    list,
                    &[transition(ours, D3D12_RESOURCE_STATE_COPY_DEST, OVER_REST)],
                );
            }
            crate::barriers::record_textures(list, &unread);
            crate::barriers::resource_barrier(
                list,
                &[transition(
                    &pictures.kept,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                )],
            );
            if let Some(feature) = &feature {
                let to_write: Vec<_> = pictures
                    .generated
                    .iter()
                    .map(|g| transition(g, PICTURE_REST, D3D12_RESOURCE_STATE_UNORDERED_ACCESS))
                    .collect();
                crate::barriers::resource_barrier(list, &to_write);
                match &feature.of {
                    Of::Fsr(context) => {
                        let [right, up, forward, position] = view.axes();
                        let frame = crate::fsrfg::Frame {
                            swap_chain,
                            depth: &inputs.copies.depth,
                            vectors: &inputs.copies.vectors,
                            picture: &pictures.kept,
                            output: &pictures.generated[0],
                            size,
                            format,
                            space: picture_space,
                            render: inputs.render,
                            jitter: inputs.jitter,
                            vectors_scale: inputs.vectors_scale,
                            planes: inputs.planes,
                            fov: inputs.fov,
                            frame_ms,
                            reset,
                            position,
                            up,
                            right,
                            forward,
                        };
                        failure = context.generate(list, &frame).err();
                    }
                    Of::Anr(anr) => {
                        let frame = AnrFrame {
                            pictures: &pictures,
                            inputs: &inputs,
                            view: &view,
                            matrices: matrices.as_deref().expect("ANR's matrices"),
                            reset,
                            hdr: wanted.flags & 1 != 0,
                            count: each,
                        };
                        failure = evaluate_anr(list, anr, &frame);
                    }
                }
                let to_show: Vec<_> = pictures
                    .generated
                    .iter()
                    .map(|g| transition(g, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, PICTURE_REST))
                    .collect();
                crate::barriers::resource_barrier(list, &to_show);
            }
            crate::barriers::resource_barrier(
                list,
                &[transition(&pictures.kept, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE, PICTURE_REST)],
            );
        }
        true
    });
    // What the list names (including the title's source picture and overlay
    // planes copied via `run_own`), until it has run.
    let mut sources: Vec<ID3D12Resource> = Vec::with_capacity(1 + over.len());
    sources.push(shown.texture.clone());
    sources.extend(over.iter().map(|plane| plane.0.texture.clone()));
    p.retire(Box::new((pictures.clone(), inputs.copies.clone(), feature.clone(), matrices, sources)));
    match made {
        Some(Ok(new)) => {
            if let Some(old) = p.feature.replace(new) {
                p.retire(Box::new(old));
            }
        }
        Some(Err(why)) => {
            p.refused = Some(wanted);
            if anr {
                // Its provider refused the feature on this card: as it would again.
                give_up(generator, format_args!("{why}"));
                return aside(p, failed);
            }
        }
        None => {}
    }
    if !ran {
        // Nothing of ours ran: the caller's copy shows the frame.
        give_up(generator, format_args!("a list of ours did not run"));
        return aside(p, failed);
    }
    if feature.is_none() || failure.is_some() {
        failed.fetch_add(1, Relaxed);
        if let Some(why) = failure {
            static SAID: [AtomicBool; 3] = [const { AtomicBool::new(false) }; 3];
            if !SAID[generator.index()].swap(true, Relaxed) {
                tracing::error!(
                    "{} frame generation: {why}; the frame is presented as it is (said once; counted)",
                    generator.name()
                );
            }
            p.failures += 1;
            if p.failures >= FAILURES_TO_GIVE_UP {
                give_up(generator, format_args!("{FAILURES_TO_GIVE_UP} generations failed in a row, the last: {why}"));
            }
        }
        // The title's picture is in ours: shown from there, once.
        p.anew = true;
        p.earlier = None;
        p.show(host, Shown::Kept, vis, true);
        return true;
    }
    p.failures = 0;
    p.anew = false;
    p.earlier = Some(view);
    RESETS.fetch_add(u64::from(reset), Relaxed);
    if !(anr && reset) {
        GENERATED[generator.index()].fetch_add(u64::from(each), Relaxed);
    }
    // Under AMD's swap chain (`crate::fsrfg::proxy`) FSR's frame is
    // generated and shown by it, paced by its own thread: the title's own
    // picture is presented now and nothing waits for the pacer. A reset
    // frame of ANR's only gave it history (Apex's host reads no generated
    // picture of one): the title's own picture now, too.
    if (generator == Generator::Fsr && crate::fsrfg::proxy()) || (anr && reset) {
        p.show(host, Shown::Kept, vis, true);
        return true;
    }
    // The first generated frame now; the others and the title's own at
    // even steps of its frame time.
    let first = p.show(host, Shown::Generated(0), vis, true);
    let step = p.interval / (each + 1);
    for k in 1..each {
        p.waiting.push_back((now + step * k, Shown::Generated(k as usize)));
    }
    let due = if generator == Generator::Fsr && each == 1 {
        p.fsr_pacing.generated(arrival, now, step, first)
    } else {
        now + step * each
    };
    p.waiting.push_back((due, Shown::Kept));
    drop(presenting);
    WAITING.notify_one();
    true
}

/// Whether a frame starts the generation's history anew: the first after a
/// switch or a resize (`anew`), one the title resets, one with no camera
/// before it, and for ANR (`anr`) the first of a new feature (`fresh`),
/// which has no history of its own.
fn reset_frame(anr: bool, anew: bool, input_reset: bool, has_earlier: bool, fresh: bool) -> bool {
    anew || input_reset || !has_earlier || (anr && fresh)
}

/// The camera's matrices ANR's provider is pointed to, rows of four as the
/// title's are: its view to clip space and back, the lens (none), and clip
/// space to the earlier frame's and back.
struct Matrices {
    view_to_clip: [[f32; 4]; 4],
    clip_to_view: [[f32; 4]; 4],
    clip_to_lens_clip: [[f32; 4]; 4],
    clip_to_prev_clip: [[f32; 4]; 4],
    prev_clip_to_clip: [[f32; 4]; 4],
}

impl Matrices {
    fn of(view: &View, earlier: &View) -> Self {
        Self {
            view_to_clip: single(&view.to_clip),
            clip_to_view: single(&view.from_clip),
            clip_to_lens_clip: [[1.0, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0], [0.0, 0.0, 0.0, 1.0]],
            clip_to_prev_clip: single(&view.clip_to_clip_of(earlier)),
            prev_clip_to_clip: single(&earlier.clip_to_clip_of(view)),
        }
    }
}

/// What ANR's evaluations of a frame are told, besides the index.
struct AnrFrame<'a> {
    pictures: &'a Pictures,
    inputs: &'a Inputs,
    view: &'a View,
    matrices: &'a Matrices,
    reset: bool,
    hdr: bool,
    count: u32,
}

/// Records ANR's generated frames 1 to `f.count` into our pictures on
/// `list`; why one failed, if one did.
///
/// # Safety
/// An open list of ours, the title's picture copied into `f.pictures.kept`
/// in the shader-resource state, the generated pictures in the
/// unordered-access state and the input copies at rest; everything `f`
/// names lives until the list has run or is thrown away.
unsafe fn evaluate_anr(list: &ID3D12GraphicsCommandList, feature: &crate::anrfg::Feature, f: &AnrFrame) -> Option<String> {
    let copies = &f.inputs.copies;
    // SAFETY: an open list and our copies in their state of rest.
    unsafe {
        crate::barriers::resource_barrier(
            list,
            &[
                transition(&copies.depth, INPUT_REST, D3D12_RESOURCE_STATE_COPY_DEST),
                transition(&copies.vectors, INPUT_REST, D3D12_RESOURCE_STATE_COPY_DEST),
            ],
        );
    }
    // The provider writes its real-frame output at every evaluation.
    let real_written = D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                // SAFETY: a borrowed pointer, as in `transition`: not released.
                pResource: unsafe { std::mem::transmute_copy(feature.real_output()) },
            }),
        },
        ..Default::default()
    };
    let mut failure = None;
    for index in 1..=f.count {
        // SAFETY: an open list of ours; everything the map names lives
        // until the list has run (the caller's contract).
        let result = unsafe {
            list.ResourceBarrier(std::slice::from_ref(&real_written));
            feature.evaluate(list, |w| write_anr(w, f, index))
        };
        if !crate::dlss::succeeded(result) {
            failure = Some(format!("EvaluateFeature failed for generated frame {index} of {} ({result:#x})", f.count));
            break;
        }
    }
    // SAFETY: as above; back to their state of rest, failed or not.
    unsafe {
        crate::barriers::resource_barrier(
            list,
            &[
                transition(&copies.depth, D3D12_RESOURCE_STATE_COPY_DEST, INPUT_REST),
                transition(&copies.vectors, D3D12_RESOURCE_STATE_COPY_DEST, INPUT_REST),
            ],
        );
    }
    failure
}

/// ANR's values for generated frame `index` of `f`, in the units Apex's
/// recording format gives them (`record/FORMAT.md`): jitter in render
/// pixels, and the motion vectors' scale to pixels of their texture.
fn write_anr(w: &mut crate::anrfg::Writer, f: &AnrFrame, index: u32) {
    let (inputs, view, m) = (f.inputs, f.view, f.matrices);
    let [right, up, forward, at] = view.axes();
    let scale = |v: f32| if v == 0.0 { 1.0 } else { v };
    w.resource(c"DLSSG.Backbuffer", Some(&f.pictures.kept));
    w.resource(c"DLSSG.Depth", Some(&inputs.copies.depth));
    w.resource(c"DLSSG.MVecs", Some(&inputs.copies.vectors));
    // The title's interface is a plane of its own, never in the picture
    // given here (`crate::planes`): the picture is the colour without it,
    // and nothing else is given.
    w.resource(c"DLSSG.HUDLess", None);
    w.resource(c"DLSSG.UI", None);
    w.resource(c"DLSSG.UIAlpha", None);
    w.resource(c"DLSSG.BidirectionalDistortionField", None);
    w.resource(c"DLSSG.OutputInterpolated", Some(&f.pictures.generated[index as usize - 1]));
    w.resource(c"DLSSG.OutputDisableInterpolation", None);
    w.u32(c"DLSSG.MultiFrameCount", f.count);
    w.u32(c"DLSSG.MultiFrameIndex", index);
    w.pointer(c"DLSSG.CameraViewToClip", m.view_to_clip.as_ptr().cast());
    w.pointer(c"DLSSG.ClipToCameraView", m.clip_to_view.as_ptr().cast());
    w.pointer(c"DLSSG.ClipToLensClip", m.clip_to_lens_clip.as_ptr().cast());
    w.pointer(c"DLSSG.ClipToPrevClip", m.clip_to_prev_clip.as_ptr().cast());
    w.pointer(c"DLSSG.PrevClipToClip", m.prev_clip_to_clip.as_ptr().cast());
    w.f32(c"DLSSG.JitterOffsetX", inputs.jitter[0]);
    w.f32(c"DLSSG.JitterOffsetY", inputs.jitter[1]);
    w.f32(c"DLSSG.MvecScaleX", scale(inputs.vectors_scale[0]));
    w.f32(c"DLSSG.MvecScaleY", scale(inputs.vectors_scale[1]));
    w.f32(c"DLSSG.CameraPinholeOffsetX", 0.0);
    w.f32(c"DLSSG.CameraPinholeOffsetY", 0.0);
    for (names, v) in [
        ([c"DLSSG.CameraPosX", c"DLSSG.CameraPosY", c"DLSSG.CameraPosZ"], at),
        ([c"DLSSG.CameraUpX", c"DLSSG.CameraUpY", c"DLSSG.CameraUpZ"], up),
        ([c"DLSSG.CameraRightX", c"DLSSG.CameraRightY", c"DLSSG.CameraRightZ"], right),
        ([c"DLSSG.CameraFwdX", c"DLSSG.CameraFwdY", c"DLSSG.CameraFwdZ"], forward),
    ] {
        for (name, value) in names.into_iter().zip(v) {
            w.f32(name, value);
        }
    }
    w.f32(c"DLSSG.CameraNear", view.near);
    w.f32(c"DLSSG.CameraFar", view.far);
    w.f32(c"DLSSG.CameraFOV", view.fov);
    w.f32(c"DLSSG.CameraAspectRatio", view.aspect);
    w.u32(c"DLSSG.ColorBuffersHDR", u32::from(f.hdr));
    w.u32(c"DLSSG.DepthInverted", u32::from(inputs.depth_inverted));
    w.u32(c"DLSSG.CameraMotionIncluded", 1);
    // Every index of a reset frame, as Apex's host gives it.
    w.u32(c"DLSSG.Reset", u32::from(f.reset));
    w.u32(c"DLSSG.NotRenderingGameFrames", 0);
    w.u32(c"DLSSG.OrthoProjection", 0);
    w.u32(c"DLSSG.MvecDilated", 0);
    w.u32(c"DLSSG.MvecJittered", u32::from(inputs.vectors_jittered));
    w.u32(c"DLSSG.MenuDetectionEnabled", 0);
    // The title's textures may be larger than the part a frame uses.
    for (base, size, used) in [
        ([c"DLSSG.MVecsSubrectBaseX", c"DLSSG.MVecsSubrectBaseY"], [c"DLSSG.MVecsSubrectWidth", c"DLSSG.MVecsSubrectHeight"], inputs.vectors_size),
        ([c"DLSSG.DepthSubrectBaseX", c"DLSSG.DepthSubrectBaseY"], [c"DLSSG.DepthSubrectWidth", c"DLSSG.DepthSubrectHeight"], inputs.render),
    ] {
        w.u32(base[0], 0);
        w.u32(base[1], 0);
        w.u32(size[0], used[0]);
        w.u32(size[1], used[1]);
    }
}

/// DLSS, through Streamline: the frames generated to each of the title's as
/// last given to it (0: off); the camera of the last frame given to DLSS-G;
/// the active input geometry (`render`, `vectors_size`, `window`, `back_format`)
/// so resolution/upscaler switches trigger a full non-retained Streamline reset;
/// watchdog counters; and GPU-lifetime pins for depth/MVecs copies tagged on
/// `Host::present`'s single command list.
static SL_EACH: AtomicU32 = AtomicU32::new(0);
static SL_EARLIER: Mutex<Option<View>> = Mutex::new(None);
type SlGeom = ([u32; 2], [u32; 2], [u32; 2], i32);
static SL_LAST_GEOM: Mutex<Option<SlGeom>> = Mutex::new(None);
static SL_STUCK: AtomicU32 = AtomicU32::new(0);
static SL_TRIES: AtomicU32 = AtomicU32::new(0);
static SL_FORCE_RESET: AtomicBool = AtomicBool::new(false);
static SL_FRAME_TAGGED: AtomicBool = AtomicBool::new(false);
static SL_FRAME_HUDLESS: AtomicBool = AtomicBool::new(false);

/// Depth/MVecs input-copy pins across Streamline's `Present` on the FIFO
/// graphics queue: `staged` holds the copies tagged on the currently recording
/// `Host::present` copy list, `inflight` keeps the previously submitted frame's
/// copies pinned past its `Present` until the NEXT `Host::present` copy list
/// completes on the graphics queue, and `retiring` waits for `host::finished()`.
struct StreamlinePins<T> {
    staged: Option<T>,
    inflight: Option<T>,
    retiring: Vec<(u64, T)>,
}

impl<T> StreamlinePins<T> {
    const fn new() -> Self {
        Self { staged: None, inflight: None, retiring: Vec::new() }
    }

    fn has_any(&self) -> bool {
        self.staged.is_some() || self.inflight.is_some() || !self.retiring.is_empty()
    }

    /// Transitions pins right after `Host::present`'s copy list is submitted
    /// (`flown != 0`: async flight number on the FIFO graphics queue strictly
    /// after the prior frame's `Present`; `flown == 0`: synchronous execute
    /// already completed strictly after the prior frame's `Present`).
    fn on_submit(&mut self, flown: u64, finished: u64) -> Vec<T> {
        let mut gone = Vec::new();
        if flown == 0 {
            if let Some(prev) = self.inflight.take() {
                gone.push(prev);
            }
            gone.extend(self.retiring.drain(..).map(|(_, item)| item));
        } else {
            if let Some(prev) = self.inflight.take() {
                self.retiring.push((flown, prev));
            }
            gone.extend(self.reap_ready(finished));
        }
        if let Some(next) = self.staged.take() {
            self.inflight = Some(next);
        }
        gone
    }

    fn reap_ready(&mut self, finished: u64) -> Vec<T> {
        self.retiring.extract_if(.., |(fence, _)| *fence <= finished).map(|(_, item)| item).collect()
    }

    fn drain_all(&mut self) -> Vec<T> {
        let mut gone = Vec::new();
        if let Some(staged) = self.staged.take() {
            gone.push(staged);
        }
        if let Some(inflight) = self.inflight.take() {
            gone.push(inflight);
        }
        gone.extend(self.retiring.drain(..).map(|(_, item)| item));
        gone
    }
}

static SL_PINS: Mutex<StreamlinePins<Arc<InputCopies>>> = Mutex::new(StreamlinePins::new());
static SL_PINS_ACTIVE: AtomicBool = AtomicBool::new(false);
/// FSR/ANR [`Presenting`] instances whose lists had not finished within 2 s on
/// teardown: dropped by [`reap`] once their fence completes.
static REAP: Mutex<Vec<Presenting>> = Mutex::new(Vec::new());

const SL_STUCK_AFTER: u32 = 90;
const SL_STUCK_TRIES: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StuckAction {
    Continue,
    Reset { tries: u32 },
}

fn sl_stuck_step(
    status: u32,
    presented: u32,
    stuck: &mut u32,
    tries: &mut u32,
    after: u32,
    max_tries: u32,
) -> StuckAction {
    if presented >= 2 {
        *stuck = 0;
        *tries = 0;
        return StuckAction::Continue;
    }
    // Do not burn recovery attempts while Streamline reports a non-zero status
    // bit (e.g. Reflex off or resolution check); wait until status is clear.
    if status != 0 {
        *stuck = 0;
        return StuckAction::Continue;
    }
    if *tries < max_tries {
        *stuck += 1;
        if *stuck >= after {
            *stuck = 0;
            *tries += 1;
            return StuckAction::Reset { tries: *tries };
        }
    }
    StuckAction::Continue
}

fn sl_reset_tracking() {
    SL_STUCK.store(0, Relaxed);
    SL_TRIES.store(0, Relaxed);
    SL_FORCE_RESET.store(false, Relaxed);
    SL_FRAME_TAGGED.store(false, Relaxed);
    SL_FRAME_HUDLESS.store(false, Relaxed);
    *held(&SL_EARLIER) = None;
    *held(&SL_LAST_GEOM) = None;
}

/// Once a second (`crate::host::sweep`): drops Streamline input-copy pins
/// whose graphics-queue flight has finished, and any timed-out FSR/ANR
/// [`Presenting`] whose side lists have run since (or whose device is gone).
pub(crate) fn reap() {
    if SL_PINS_ACTIVE.load(Acquire) {
        let finished = crate::host::finished();
        let gone = {
            let mut pins = held(&SL_PINS);
            let reaped = pins.reap_ready(finished);
            SL_PINS_ACTIVE.store(pins.has_any(), Release);
            reaped
        };
        drop(gone);
    }
    let mut reap = held(&REAP);
    if reap.is_empty() {
        return;
    }
    let mut gone: Vec<_> = reap.extract_if(.., |p| p.done()).collect();
    drop(reap);
    // `reap()` can run inside `host::sweep()` on Present: transfer every
    // completed UI hold and any remaining UI resources off-Present to
    // `larp-ui-retire` before dropping `p`.
    for p in &mut gone {
        for l in &mut p.lists {
            if let Some(h) = l.ui_hold.take() {
                crate::overlay::batch::retire_hold_global(h);
            }
        }
        p.ui.detach_from_coordinator();
    }
    drop(gone);
}

/// Streamline's frame generation off; issues a non-retained DLSS-G reset so
/// Streamline frees its internal resources cleanly. When `drain_graphics` is
/// true (switching directly to FSR/ANR, which bypasses `Host::present`'s copy
/// submission), waits on the graphics queue before releasing pinned copies so
/// they cannot be stranded in [`RING`].
fn streamline_off(host: &Host, drain_graphics: bool, vis: crate::overlay::Visible) {
    crate::streamline::dlssg_reset(1);
    SL_EACH.store(0, Relaxed);
    GENERATED_EACH.store(0, Relaxed);
    RUNNING.store(0, Relaxed);
    crate::overlay::perf::reset_timing(Some(vis));
    forget_inputs();
    sl_reset_tracking();
    if drain_graphics && SL_PINS_ACTIVE.load(Acquire) {
        host.execute(&[]);
        let gone = {
            let mut pins = held(&SL_PINS);
            let drained = pins.drain_all();
            SL_PINS_ACTIVE.store(pins.has_any(), Release);
            drained
        };
        drop(gone);
    }
    tracing::info!("DLSS frame generation: off; the title's frames are presented as they are");
}

/// Set when pre-exit shutdown begins so the background [`pacer`] thread exits
/// promptly and cannot call `Present()` or submit GPU work during teardown.
static EXITING: AtomicBool = AtomicBool::new(false);

fn try_lock_bounded<T>(mutex: &Mutex<T>, timeout_ms: u32) -> Option<std::sync::MutexGuard<'_, T>> {
    let deadline = Instant::now() + Duration::from_millis(u64::from(timeout_ms));
    loop {
        match mutex.try_lock() {
            Ok(guard) => return Some(guard),
            Err(std::sync::TryLockError::Poisoned(e)) => return Some(e.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => {
                if Instant::now() >= deadline {
                    return None;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }
}

/// Outcome of pre-exit frame-generation quiescing before vendor/queue drains.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum QuiesceStatus {
    /// Background pacer is stopped and cannot present/submit; `had_sl_dlssg`
    /// indicates whether Streamline DLSS-G was ever armed or still held pins.
    Quiesced { had_sl_dlssg: bool },
    /// Background pacer did not release `PRESENTING` within the timeout; caller
    /// must retain GPU/Streamline resources and skip teardown.
    Busy,
}

/// Quiesces the background FSR/ANR [`pacer`] thread, disables Streamline DLSS-G
/// (non-retained) and Reflex through the exclusive shutdown guard, and clears
/// FG running flags at process exit — BEFORE the host waits on fences or drains
/// GPU queues. Call under `Host::presenter`.
pub(crate) fn shutdown_for_exit(sl: &crate::streamline::ShutdownGuard, timeout_ms: u32) -> QuiesceStatus {
    EXITING.store(true, Release);
    WAITING.notify_all();
    // Wait boundedly for any in-progress background `pacer()` `p.show()` call
    // to finish and release `PRESENTING`, then move any live `Presenting` into
    // `REAP` without dropping it until GPU idle is confirmed.
    let Some(mut presenting) = try_lock_bounded(&PRESENTING, timeout_ms) else {
        tracing::warn!("shutdown: background frame-generation pacer still busy after timeout");
        return QuiesceStatus::Busy;
    };
    if let Some(mut p) = presenting.take() {
        p.waiting.clear();
        p.earlier = None;
        held(&REAP).push(p);
    }
    drop(presenting);
    WAITING.notify_all();

    let had_sl_dlssg =
        SL_EACH.load(Relaxed) != 0 || SL_PINS_ACTIVE.load(Acquire) || sl.had_dlssg_options();
    if sl.is_loaded() {
        sl.dlssg_reset(1);
        sl.reflex_off();
    }
    SL_EACH.store(0, Relaxed);
    GENERATED_EACH.store(0, Relaxed);
    RUNNING.store(0, Relaxed);
    sl_reset_tracking();
    QuiesceStatus::Quiesced { had_sl_dlssg }
}

/// Releases deferred presenting pacers (`REAP`, including any active pacer moved
/// there during [`shutdown_for_exit`]), pinned Streamline input copies, and
/// pending input rings once host GPU queues and Streamline's completion fence
/// are confirmed idle on a live device.
///
/// Returns `true` only when every presenting/reap fence also confirmed
/// completion on a live device; any timed-out or removed entry is retained in
/// `REAP` until process exit and `false` is returned so the caller retains the
/// swap chain and skips vendor teardown. Call under `Host::presenter`.
pub(crate) fn drain_after_idle() -> bool {
    let mut all_idle = !crate::host::device_removed();

    let mut ready = Vec::new();
    {
        let mut reap = held(&REAP);
        let mut i = 0;
        while i < reap.len() {
            if reap[i].wait() && reap[i].done_live() {
                ready.push(reap.swap_remove(i));
            } else {
                i += 1;
            }
        }
        if !reap.is_empty() {
            tracing::warn!(
                remaining = reap.len(),
                "shutdown: presenting/reap pacers did not confirm live completion; retaining until process exit"
            );
            all_idle = false;
        }
    }
    for p in &mut ready {
        for l in &mut p.lists {
            if let Some(h) = l.ui_hold.take() {
                crate::overlay::batch::retire_hold_global(h);
            }
        }
        p.ui.detach_from_coordinator();
    }
    drop(ready);

    if all_idle && !crate::host::device_removed() {
        let gone = {
            let mut pins = held(&SL_PINS);
            let drained = pins.drain_all();
            SL_PINS_ACTIVE.store(pins.has_any(), Release);
            drained
        };
        drop(gone);
        forget_inputs();
        true
    } else {
        false
    }
}

/// Updates watchdog/reset/geometry tracking on a `prev_each -> next_each`
/// transition (`next_each > 0`). Starting from off (`prev_each == 0`) clears
/// all stale state; a live multiplier change (`prev_each > 0`) resets only the
/// watchdog budget so a pending `force_reset` or prior `last_geom` (e.g.
/// simultaneous resolution switch) is never discarded.
fn sl_apply_count_transition(
    prev_each: u32,
    stuck: &mut u32,
    tries: &mut u32,
    force_reset: &mut bool,
    last_geom: &mut Option<SlGeom>,
) -> bool {
    *stuck = 0;
    *tries = 0;
    if prev_each == 0 {
        *force_reset = false;
        *last_geom = None;
        true
    } else {
        false
    }
}

/// Arms or disarms Streamline DLSS-G state at the start of `Host::present`
/// before `Host::present` records its single `copy` command list.
fn streamline_prepare(host: &Host, count: u32, vis: crate::overlay::Visible) {
    let prev = SL_EACH.load(Relaxed);
    if count != prev {
        if count == 0 {
            streamline_off(host, false, vis);
            return;
        }
        SL_EACH.store(count, Relaxed);
        GENERATED_EACH.store(count, Relaxed);
        RUNNING.store(Generator::Dlss.index() as u32 + 1, Relaxed);
        let mut stuck = SL_STUCK.load(Relaxed);
        let mut tries = SL_TRIES.load(Relaxed);
        let mut force_reset = SL_FORCE_RESET.load(Relaxed);
        let clear_earlier = {
            let mut last_geom = held(&SL_LAST_GEOM);
            sl_apply_count_transition(prev, &mut stuck, &mut tries, &mut force_reset, &mut last_geom)
        };
        SL_STUCK.store(stuck, Relaxed);
        SL_TRIES.store(tries, Relaxed);
        SL_FORCE_RESET.store(force_reset, Relaxed);
        SL_FRAME_TAGGED.store(false, Relaxed);
        SL_FRAME_HUDLESS.store(false, Relaxed);
        if clear_earlier {
            *held(&SL_EARLIER) = None;
        }
        crate::overlay::perf::reset_timing(Some(vis));
        tracing::info!(
            generated_each = count,
            "DLSS frame generation: on, {count} generated to each frame of the title ({}x); Streamline presents \
             and paces",
            count + 1
        );
    }
}

/// At a present through Streamline's swap chain: tags depth, motion vectors,
/// and (when title interface planes or our overlay will draw over the back
/// buffer) the HUD-less back buffer directly on `Host::present`'s open `list`,
/// eliminating any separate 4K HUD-less copy or second `ExecuteCommandLists`.
pub(crate) fn tag_streamline(
    host: &Host,
    list: &HostList,
    window: [u32; 2],
    back_format: DXGI_FORMAT,
    plain: bool,
    hudless: Option<Hudless<'_>>,
) {
    let _zone = larp_tracy::zone!("frame generation: Streamline's inputs");
    let count = SL_EACH.load(Relaxed);
    if count == 0 {
        return;
    }
    SL_FRAME_TAGGED.store(false, Relaxed);
    SL_FRAME_HUDLESS.store(false, Relaxed);
    TITLE_FRAMES.fetch_add(1, Relaxed);
    let inputs = held(&SUBMITTED).take();
    let frame = crate::reflex::presenting_frame();
    let mut earlier = held(&SL_EARLIER);
    let off = |earlier: &mut Option<View>, counter: &AtomicU64| {
        counter.fetch_add(1, Relaxed);
        *earlier = None;
        crate::streamline::dlssg(false, count);
    };
    if SL_FORCE_RESET.swap(false, Relaxed) {
        *earlier = None;
        crate::streamline::dlssg_reset(count);
        return;
    }
    if plain {
        return off(&mut earlier, &STEPPED_ASIDE);
    }
    let Some(inputs) = inputs else { return off(&mut earlier, &NO_INPUTS) };
    let Some(view) = inputs.camera.as_ref().and_then(|camera| View::of(camera, &inputs)) else {
        return off(&mut earlier, &NO_CAMERA);
    };
    if frame == 0 {
        // No Reflex marker carries this present: its constants would
        // match none.
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Relaxed) {
            tracing::warn!("DLSS frame generation: a present without a Reflex frame; such frames are not generated to (said once)");
        }
        return off(&mut earlier, &FAILED[Generator::Dlss.index()]);
    }
    let geom: SlGeom = (inputs.render, inputs.vectors_size, window, back_format.0);
    {
        let mut last_geom = held(&SL_LAST_GEOM);
        if let Some(prev) = last_geom.replace(geom)
            && prev != geom
        {
            *earlier = None;
            SL_STUCK.store(0, Relaxed);
            SL_TRIES.store(0, Relaxed);
            crate::streamline::dlssg_reset(count);
            tracing::info!(
                ?prev,
                now = ?geom,
                "DLSS frame generation: input geometry changed; resetting DLSS-G resources for the next frame"
            );
            return;
        }
    }
    let reset = inputs.reset || earlier.is_none();
    let before = earlier.unwrap_or(view);
    let [right, up, forward, position] = view.axes();
    let scale = |v: f32| if v == 0.0 { 1.0 } else { v };
    let mut constants = crate::streamline::Constants::default();
    constants.view_to_clip = single(&view.to_clip);
    constants.clip_to_view = single(&view.from_clip);
    constants.clip_to_prev_clip = single(&view.clip_to_clip_of(&before));
    constants.prev_clip_to_clip = single(&before.clip_to_clip_of(&view));
    constants.jitter = inputs.jitter;
    // Streamline wants the vectors normalised (a screen's width is 1): the
    // upscaler's scale (to pixels of the vectors' texture) over that size,
    // as Darner gives it.
    constants.mvec_scale = [
        scale(inputs.vectors_scale[0]) / inputs.vectors_size[0].max(1) as f32,
        scale(inputs.vectors_scale[1]) / inputs.vectors_size[1].max(1) as f32,
    ];
    constants.position = position;
    constants.up = up;
    constants.right = right;
    constants.forward = forward;
    constants.near = view.near;
    constants.far = view.far;
    constants.fov = view.fov;
    constants.aspect = view.aspect;
    constants.depth_inverted = u8::from(inputs.depth_inverted);
    constants.camera_motion_included = 1;
    constants.motion_vectors_3d = 0;
    constants.reset = u8::from(reset);
    constants.motion_vectors_jittered = u8::from(inputs.vectors_jittered);
    if !crate::streamline::set_constants(frame, &constants) {
        return off(&mut earlier, &FAILED[Generator::Dlss.index()]);
    }
    // Depth and motion copies may have been written by a title list on the
    // compute queue; order the graphics queue behind them before tagging.
    host.graphics_after_compute();
    let copy_source = D3D12_RESOURCE_STATE_COPY_SOURCE;
    if let Some(h) = &hudless
        && h.state != copy_source
    {
        // SAFETY: `list` is open; `h.back` is the swap-chain back buffer in `h.state`.
        unsafe { crate::barriers::resource_barrier_host(list, &[transition(h.back, h.state, copy_source)]) };
    }
    let extent = |w: u32, h: u32| crate::streamline::Extent { top: 0, left: 0, width: w, height: h };
    let tagged = crate::streamline::tag(
        frame,
        &list.list,
        crate::streamline::Tag {
            texture: &inputs.copies.depth,
            state: INPUT_REST.0 as u32,
            extent: extent(inputs.render[0], inputs.render[1]),
        },
        crate::streamline::Tag {
            texture: &inputs.copies.vectors,
            state: INPUT_REST.0 as u32,
            extent: extent(inputs.vectors_size[0], inputs.vectors_size[1]),
        },
        hudless.as_ref().map(|h| crate::streamline::Tag {
            texture: h.back,
            state: copy_source.0 as u32,
            extent: extent(window[0], window[1]),
        }),
    );
    if let Some(h) = &hudless
        && h.state != copy_source
    {
        // SAFETY: Streamline restores tagged resources to `copy_source`; restore `h.state`.
        unsafe { crate::barriers::resource_barrier_host(list, &[transition(h.back, copy_source, h.state)]) };
    }
    // Pin `inputs.copies` even if `tag` returned false partway through recording.
    {
        let mut pins = held(&SL_PINS);
        pins.staged = Some(inputs.copies);
        SL_PINS_ACTIVE.store(true, Release);
    }
    if !tagged {
        return off(&mut earlier, &FAILED[Generator::Dlss.index()]);
    }
    crate::streamline::dlssg(true, count);
    *earlier = Some(view);
    SL_FRAME_TAGGED.store(true, Relaxed);
    SL_FRAME_HUDLESS.store(hudless.is_some(), Relaxed);
    RESETS.fetch_add(u64::from(reset), Relaxed);
    GENERATED[Generator::Dlss.index()].fetch_add(u64::from(count), Relaxed);
}

/// Retires any previous frame's Streamline input-copy pin behind this frame's
/// `Host::present` copy submission (`flown`: flight number, or `0` if executed
/// synchronously), promotes this frame's staged pin to `inflight`, and drops
/// completed retirements outside the lock. Fast-path atomic no-op when no pins
/// are active.
pub(crate) fn streamline_after_submit(flown: u64) {
    if !SL_PINS_ACTIVE.load(Acquire) {
        return;
    }
    let finished = crate::host::finished();
    let gone = {
        let mut pins = held(&SL_PINS);
        let reaped = pins.on_submit(flown, finished);
        SL_PINS_ACTIVE.store(pins.has_any(), Release);
        reaped
    };
    drop(gone);
}

/// Polls Streamline's DLSS-G state immediately after `IDXGISwapChain::Present`,
/// updates the F9 HUD generated-frame count and `DLSS_MOST`, and schedules a
/// full non-retained reset (`SL_FORCE_RESET`) if Streamline stays stuck at 1
/// frame per present for [`SL_STUCK_AFTER`] tagged frames with `status == 0`.
pub(crate) fn streamline_after_present(vis: crate::overlay::Visible) {
    let frame_tagged = SL_FRAME_TAGGED.swap(false, Relaxed);
    let hudless_ready = SL_FRAME_HUDLESS.load(Relaxed);
    let Some((status, presented, most)) = crate::streamline::dlssg_state() else {
        return;
    };
    if vis.has_hud() {
        crate::overlay::perf::presented_more(u64::from(presented.saturating_sub(1)));
    }
    DLSS_MOST.store(most, Relaxed);
    static STATUS: AtomicU32 = AtomicU32::new(0);
    if STATUS.swap(status, Relaxed) != status {
        tracing::warn!(
            status = format_args!("{status:#x}"),
            "DLSS frame generation: DLSS-G status changed (0 fine; bits: 1 resolution too low, \
             2 Reflex not seen, 4 HDR format, 8 constants invalid, 16 GetCurrentBackBufferIndex not called)"
        );
    }
    if frame_tagged {
        let mut stuck = SL_STUCK.load(Relaxed);
        let mut tries = SL_TRIES.load(Relaxed);
        let action = sl_stuck_step(status, presented, &mut stuck, &mut tries, SL_STUCK_AFTER, SL_STUCK_TRIES);
        SL_STUCK.store(stuck, Relaxed);
        SL_TRIES.store(tries, Relaxed);
        if let StuckAction::Reset { tries } = action {
            SL_FORCE_RESET.store(true, Relaxed);
            tracing::warn!(
                presents = SL_STUCK_AFTER,
                tries,
                status = format_args!("{status:#x}"),
                "DLSS frame generation: showed one frame a present that long; scheduling full non-retained reset"
            );
        }
    } else {
        SL_STUCK.store(0, Relaxed);
    }
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    let mut last = held(&LAST);
    if last.is_none_or(|t| t.elapsed() >= Duration::from_secs(10)) {
        *last = Some(Instant::now());
        tracing::info!(
            status = format_args!("{status:#x}"),
            presented_each = presented,
            most_generated = most,
            hudless = hudless_ready,
            "DLSS frame generation: running"
        );
    }
}

/// The swap chain's buffers are about to be made again: nothing of ours
/// waits to be shown, and no list of ours that names a buffer still runs.
pub(crate) fn before_resize() {
    if crate::streamline::active() && SL_EACH.load(Relaxed) != 0 {
        // Non-retained teardown for the resize (DLSS-G presents on a thread of
        // its own while on); the next frame with inputs re-arms it cleanly.
        crate::streamline::dlssg_reset(SL_EACH.load(Relaxed));
        sl_reset_tracking();
        reap();
    }
    let mut presenting = held(&PRESENTING);
    let Some(p) = presenting.as_mut() else { return };
    DROPPED.fetch_add(p.waiting.len() as u64, Relaxed);
    p.waiting.clear();
    p.anew = true;
    p.earlier = None;
    if p.wait() {
        for l in &mut p.lists {
            if let Some(h) = l.ui_hold.take() {
                p.ui.retire_hold(h);
            }
        }
    }
    p.ui.invalidate();
    p.ui_invalidated = true;
}

/// Runs `f` while none of our presents runs: for what the caller does to
/// the swap chain that a present on another thread must not meet (its HDR
/// metadata, `crate::hdr`).
pub(crate) fn held_still<R>(f: impl FnOnce() -> R) -> R {
    let _presenting = held(&PRESENTING);
    f()
}

/// The times between the pictures frame generation puts on the screen
/// (generated and the title's own, each where its Present returned), logged
/// every 5 s while it runs: how evenly they reach the screen, which the
/// title's own present times do not say. With them, of the title's frames
/// its own picture shown late (the next one was there) and the generated
/// pictures let go.
fn shown_pacing() {
    struct Shown {
        last: Option<Instant>,
        logged: Instant,
        intervals: Vec<u32>,
    }
    static SHOWN: Mutex<Option<Shown>> = Mutex::new(None);
    static LATE_LOGGED: AtomicU64 = AtomicU64::new(0);
    static DROPPED_LOGGED: AtomicU64 = AtomicU64::new(0);
    let now = Instant::now();
    let mut held = held(&SHOWN);
    let s = held.get_or_insert_with(|| Shown { last: None, logged: now, intervals: Vec::new() });
    if let Some(last) = s.last.replace(now) {
        let us = now.duration_since(last).as_micros().min(u128::from(u32::MAX)) as u32;
        // A pause (a menu, a loading screen): not a step between pictures.
        if us < 250_000 {
            s.intervals.push(us);
        }
    }
    if now.duration_since(s.logged) < Duration::from_secs(5) {
        return;
    }
    let seconds = now.duration_since(s.logged).as_secs_f64();
    s.logged = now;
    let mut times = std::mem::take(&mut s.intervals);
    drop(held);
    if times.len() < 2 {
        return;
    }
    times.sort_unstable();
    let at = |share: f64| f64::from(times[((times.len() - 1) as f64 * share).round() as usize]) / 1e3;
    let under = |ms: u32| times.iter().filter(|&&t| t < ms * 1000).count();
    let over = |ms: u32| times.iter().filter(|&&t| t > ms * 1000).count();
    let late = LATE.load(Relaxed);
    let dropped = DROPPED.load(Relaxed);
    let (mut present, mut pacer) = {
        let mut w = WAITS.lock().unwrap_or_else(|e| e.into_inner());
        (std::mem::take(&mut w.present), std::mem::take(&mut w.pacer))
    };
    let spread = |v: &mut Vec<u32>| {
        if v.is_empty() {
            return "none".to_owned();
        }
        v.sort_unstable();
        let at = |share: f64| f64::from(v[((v.len() - 1) as f64 * share).round() as usize]) / 1e3;
        format!("median {:.1} ms, 95th percentile {:.1}, longest {:.1}", at(0.5), at(0.95), at(1.0))
    };
    let (present, pacer) = (spread(&mut present), spread(&mut pacer));
    tracing::info!(
        "frame generation: pictures shown {:.1} a second; between them shortest {:.1} ms, median {:.1}, 95th \
         percentile {:.1}, longest {:.1}; {} of {} under 8 ms, {} over 25 ms; {} of the title's own shown late, {} \
         generated let go; Present returned after {present}; the pacer woke late by {pacer}",
        times.len() as f64 / seconds,
        at(0.0),
        at(0.5),
        at(0.95),
        at(1.0),
        under(8),
        times.len(),
        over(25),
        late.wrapping_sub(LATE_LOGGED.swap(late, Relaxed)),
        dropped.wrapping_sub(DROPPED_LOGGED.swap(dropped, Relaxed)),
    );
}

/// The thread that shows the pictures that wait, each at its time.
fn pacer() {
    crate::host::frame_thread();
    let Some(host) = crate::host::host() else { return };
    let mut presenting = held(&PRESENTING);
    loop {
        if EXITING.load(Acquire) {
            return;
        }
        let due = presenting.as_ref().and_then(|p| p.waiting.front().map(|(at, _)| *at));
        presenting = match due {
            None => WAITING.wait(presenting).unwrap_or_else(|e| e.into_inner()),
            Some(at) => {
                let now = Instant::now();
                if at > now {
                    WAITING.wait_timeout(presenting, at - now).unwrap_or_else(|e| e.into_inner()).0
                } else {
                    if EXITING.load(Acquire) {
                        return;
                    }
                    if let Some(p) = presenting.as_mut()
                        && let Some((shown, skipped)) = take_due(&mut p.waiting, now)
                    {
                        let vis = crate::overlay::visible();
                        if vis.has_hud_detailed() {
                            crate::overlay::perf::samples::woke_with_vis(vis, now.duration_since(at));
                        }
                        held(&WAITS).pacer.push(micros(now.duration_since(at)));
                        if skipped != 0 { DROPPED.fetch_add(skipped, Relaxed); }
                        let _zone = larp_tracy::zone!("frame generation: show a waiting picture");
                        p.show(host, shown, vis, false);
                    }
                    presenting
                }
            }
        };
    }
}

/// The report's line (diagnostics builds): what was counted since the last;
/// none for a stretch it was off all through.
#[cfg(feature = "diagnostics")]
pub(crate) fn report(frames: f64) {
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    let seconds = held(&LAST).replace(Instant::now()).map_or(0.0, |last| last.elapsed().as_secs_f64());
    if generated_each() == 0 && TITLE_FRAMES.load(Relaxed) == 0 {
        return;
    }
    let take = |v: &AtomicU64| v.swap(0, Relaxed) as f64;
    // The HUD and the pacing log have their own sampling windows. Leave
    // these two totals monotonic and give this report a separate baseline.
    static LAST_LATE: AtomicU64 = AtomicU64::new(0);
    static LAST_DROPPED: AtomicU64 = AtomicU64::new(0);
    let delta = |counter: &AtomicU64, previous: &AtomicU64| {
        let n = counter.load(Relaxed);
        n.wrapping_sub(previous.swap(n, Relaxed)) as f64
    };
    let per_second = |v: f64| if seconds > 0.0 { v / seconds } else { 0.0 };
    let [dlss, fsr, anr] = Generator::ALL.map(|g| g.index());
    let (presented, title) = (take(&PRESENTED), take(&TITLE_FRAMES));
    tracing::debug!(
        "  frame generation {}: per second {:.1} frames generated by DLSS, {:.1} by FSR and {:.1} by ANR, {:.1} \
         presented by it, {:.1} of the title's frames; per frame of the title {:.2} input copies, {:.2} presented \
         as they are for no submitted dispatch, {:.2} for no camera, {:.2} read back at once, {:.2} failed with \
         DLSS, {:.2} with FSR and {:.2} with ANR (generation, feature or list), {:.2} resets, {:.2} of its own \
         pictures shown late (the next frame was there), {:.2} generated pictures let go; {} inputs of lists never \
         submitted; since the start {} FSR contexts and ANR features made, {} input copy pairs",
        match (running(), generated_each()) {
            (Some(generator), n) if n != 0 => format!("{} {}x", generator.name(), n + 1),
            _ => "off".to_owned(),
        },
        per_second(take(&GENERATED[dlss])),
        per_second(take(&GENERATED[fsr])),
        per_second(take(&GENERATED[anr])),
        per_second(presented),
        per_second(title),
        take(&COPIED) / frames,
        take(&NO_INPUTS) / frames,
        take(&NO_CAMERA) / frames,
        take(&STEPPED_ASIDE) / frames,
        take(&FAILED[dlss]) / frames,
        take(&FAILED[fsr]) / frames,
        take(&FAILED[anr]) / frames,
        take(&RESETS) / frames,
        delta(&LATE, &LAST_LATE) / frames,
        delta(&DROPPED, &LAST_DROPPED) / frames,
        UNSUBMITTED.swap(0, Relaxed),
        FEATURES.load(Relaxed),
        COPIES_MADE.load(Relaxed),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abandoned_recordings_release_the_oldest_pair_before_allocation() {
        // 7 abandoned recordings (`PENDING_MOST`) + 1 active Streamline
        // `inflight` pin occupy every slot of `RING_MOST = 8`.
        // `make_room` must still free the oldest abandoned pair before
        // allocation while preserving the active `inflight` pin.
        let ring: Vec<_> = (0..RING_MOST).map(Arc::new).collect();
        let mut pending: Vec<_> = ring[..PENDING_MOST].iter().cloned().enumerate().collect();
        let dlss_inflight = Some(ring[PENDING_MOST].clone());
        assert!(ring.iter().all(|p| Arc::strong_count(p) == 2));

        let evicted = make_room(&mut pending);
        assert_eq!(evicted.len(), 1);
        drop(evicted);
        assert_eq!(Arc::strong_count(&ring[0]), 1);
        assert_eq!(pending[0].0, 1);
        assert_eq!(pending.len(), PENDING_MOST - 1);
        assert!(dlss_inflight.is_some());
        assert_eq!(Arc::strong_count(&ring[PENDING_MOST]), 2);

        let evicted_again = make_room(&mut pending);
        assert!(evicted_again.is_empty());
        assert_eq!(pending.len(), PENDING_MOST - 1);
    }

    #[test]
    fn discard_pending_for_releases_abandoned_lists_and_preserves_gpu_refs() {
        // 7 abandoned title lists + 1 active Streamline `inflight` pin
        // saturate `RING_MOST = 8`. Releasing those lists discards their
        // `PENDING` entries (freeing all 7 pairs) while preserving both
        // `inflight` and any separate GPU-flight reference on a submitted
        // list.
        let ring: Vec<_> = (0..RING_MOST).map(Arc::new).collect();
        let mut pending: Vec<(usize, Arc<usize>)> = (0..PENDING_MOST).map(|i| (0x1000 + i * 0x100, ring[i].clone())).collect();
        let dlss_inflight = Some(ring[PENDING_MOST].clone());
        let gpu_flight_ref = ring[0].clone();
        assert_eq!(Arc::strong_count(&ring[0]), 3);
        assert!(ring[1..].iter().all(|p| Arc::strong_count(p) == 2));

        for i in 0..PENDING_MOST {
            let removed = discard_pending_for(&mut pending, 0x1000 + i * 0x100);
            assert_eq!(removed.len(), 1);
            drop(removed);
        }
        assert!(pending.is_empty());
        // Submitted/in-flight GPU reference on ring[0] stays intact.
        assert_eq!(Arc::strong_count(&ring[0]), 2);
        // Unsubmitted released lists free their ring pairs immediately.
        assert!(ring[1..PENDING_MOST].iter().all(|p| Arc::strong_count(p) == 1));
        // Active DLSS-G pin stays intact.
        assert!(dlss_inflight.is_some());
        assert_eq!(Arc::strong_count(&ring[PENDING_MOST]), 2);
        drop(gpu_flight_ref);
        assert_eq!(Arc::strong_count(&ring[0]), 1);
    }

    #[test]
    fn failed_signal_quarantines_retirements_until_device_removal() {
        assert_eq!(super::Presenting::retirement_fence(7, false), 7);
        assert!(!super::Presenting::retirement_ready(7, 6));
        assert!(super::Presenting::retirement_ready(7, 7));

        let quarantined = super::Presenting::retirement_fence(7, true);
        assert_eq!(quarantined, u64::MAX);
        assert!(!super::Presenting::retirement_ready(quarantined, 7));
        assert!(!super::Presenting::retirement_ready(quarantined, 100));
        assert!(!super::Presenting::retirement_ready(quarantined, u64::MAX - 1));
        assert!(super::Presenting::retirement_ready(quarantined, u64::MAX));

        // A later confirmed fence signal on the same FIFO graphics queue binds
        // quarantined retirements so they stay held until that fence completes
        // and are released afterward (no unbounded retention).
        let mut retiring = vec![(quarantined, "failed-sub"), (7, "earlier-sub")];
        super::Presenting::bind_quarantined(&mut retiring, 8);
        assert_eq!(retiring[0].0, 8);
        assert_eq!(retiring[1].0, 7);
        retiring.retain(|(v, _)| !super::Presenting::retirement_ready(*v, 7));
        assert_eq!(retiring.len(), 1);
        assert_eq!(retiring[0].1, "failed-sub");
        retiring.retain(|(v, _)| !super::Presenting::retirement_ready(*v, 8));
        assert!(retiring.is_empty());
    }

    #[test]
    fn device_removal_sentinel_never_marks_command_lists_reusable() {
        assert!(super::Presenting::list_reusable(0, 0));
        assert!(super::Presenting::list_reusable(7, 7));
        assert!(super::Presenting::list_reusable(7, 8));
        assert!(!super::Presenting::list_reusable(8, 7));
        assert!(!super::Presenting::list_reusable(u64::MAX, 100));
        assert!(!super::Presenting::list_reusable(u64::MAX, u64::MAX - 1));
        assert!(!super::Presenting::list_reusable(7, u64::MAX));
        assert!(!super::Presenting::list_reusable(u64::MAX, u64::MAX));
    }

    #[test]
    fn full_ring_recovers_via_retirement_reap_without_new_submission() {
        let ring: Vec<_> = (0..RING_MOST).map(Arc::new).collect();
        let mut retiring: Vec<(u64, Arc<usize>)> = (0..6).map(|i| ((i + 1) as u64, ring[i].clone())).collect();
        retiring.push((u64::MAX, ring[6].clone()));
        let dlss_inflight = Some(ring[7].clone());
        assert!(ring.iter().all(|p| Arc::strong_count(p) == 2));

        let gone = super::Presenting::take_ready_retirements(&mut retiring, 6);
        assert_eq!(gone.len(), 6);
        drop(gone);

        assert!(ring[..6].iter().all(|p| Arc::strong_count(p) == 1));
        assert_eq!(retiring.len(), 1);
        assert_eq!(retiring[0].0, u64::MAX);
        assert_eq!(Arc::strong_count(&ring[6]), 2);
        assert!(dlss_inflight.is_some());
        assert_eq!(Arc::strong_count(&ring[7]), 2);

        let ring2: Vec<_> = (0..RING_MOST).map(Arc::new).collect();
        let _pending: Vec<_> = ring2[..6].iter().cloned().collect();
        let mut retiring2 = vec![(1u64, ring2[6].clone())];
        let _dlss_inflight2 = Some(ring2[7].clone());
        assert!(ring2.iter().all(|p| Arc::strong_count(p) == 2));

        let gone2 = super::Presenting::take_ready_retirements(&mut retiring2, 1);
        drop(gone2);

        assert!(retiring2.is_empty());
        assert_eq!(Arc::strong_count(&ring2[6]), 1);
        assert_eq!(Arc::strong_count(&ring2[7]), 2);
    }

    #[test]
    fn streamline_pins_hold_across_present_and_retire_on_next_flight() {
        let ring: Vec<_> = (0..RING_MOST).map(Arc::new).collect();
        let mut pins = StreamlinePins::new();
        assert!(!pins.has_any());

        // Frame 1 tags ring[0] and submits flight 10.
        pins.staged = Some(ring[0].clone());
        let gone = pins.on_submit(10, 9);
        assert!(gone.is_empty());
        assert_eq!(Arc::strong_count(&ring[0]), 2);
        assert!(pins.has_any());

        // Even after flight 10 finishes, ring[0] stays in `inflight` until a
        // subsequent submission strictly after Frame 1's Present.
        assert!(pins.reap_ready(10).is_empty());
        assert_eq!(Arc::strong_count(&ring[0]), 2);

        // Frame 2 skips DLSS-G (no staged pin) and submits flight 11 strictly
        // after Frame 1's Present: ring[0] retires at fence 11.
        let gone = pins.on_submit(11, 10);
        assert!(gone.is_empty());
        assert_eq!(Arc::strong_count(&ring[0]), 2);

        // Once flight 11 finishes, reaping releases ring[0].
        let gone = pins.reap_ready(11);
        assert_eq!(gone.len(), 1);
        drop(gone);
        assert_eq!(Arc::strong_count(&ring[0]), 1);
        assert!(!pins.has_any());

        // Synchronous execute (`flown == 0`) releases prior `inflight` right
        // away while keeping a newly staged pin in `inflight` across its Present.
        pins.staged = Some(ring[1].clone());
        assert!(pins.on_submit(12, 11).is_empty());
        pins.staged = Some(ring[2].clone());
        let gone = pins.on_submit(0, 12);
        assert_eq!(gone.len(), 1);
        drop(gone);
        assert_eq!(Arc::strong_count(&ring[1]), 1);
        assert_eq!(Arc::strong_count(&ring[2]), 2);
    }

    #[test]
    fn sl_stuck_watchdog_ignores_nonzero_status_and_resets_after_threshold() {
        let mut stuck = 0;
        let mut tries = 0;
        // Non-zero status (e.g. 0x2 Reflex not seen) never burns retries.
        for _ in 0..200 {
            assert_eq!(sl_stuck_step(0x2, 1, &mut stuck, &mut tries, 90, 3), StuckAction::Continue);
        }
        assert_eq!((stuck, tries), (0, 0));

        // 89 single-output presents with status 0 do not reset yet; 90th triggers try 1.
        for _ in 0..89 {
            assert_eq!(sl_stuck_step(0, 1, &mut stuck, &mut tries, 90, 3), StuckAction::Continue);
        }
        assert_eq!(sl_stuck_step(0, 1, &mut stuck, &mut tries, 90, 3), StuckAction::Reset { tries: 1 });
        assert_eq!((stuck, tries), (0, 1));

        // Generating >= 2 frames clears both stuck counter and retry budget.
        assert_eq!(sl_stuck_step(0, 2, &mut stuck, &mut tries, 90, 3), StuckAction::Continue);
        assert_eq!((stuck, tries), (0, 0));

        // Retry budget caps at max_tries (3).
        for expected in 1..=3 {
            for _ in 0..89 {
                assert_eq!(sl_stuck_step(0, 1, &mut stuck, &mut tries, 90, 3), StuckAction::Continue);
            }
            assert_eq!(sl_stuck_step(0, 1, &mut stuck, &mut tries, 90, 3), StuckAction::Reset { tries: expected });
        }
        for _ in 0..180 {
            assert_eq!(sl_stuck_step(0, 1, &mut stuck, &mut tries, 90, 3), StuckAction::Continue);
        }
        assert_eq!(tries, 3);
    }

    #[test]
    fn multiplier_change_preserves_pending_reset_and_geometry_history() {
        let geom: SlGeom = ([2560, 1440], [2560, 1440], [3840, 2160], 28);
        let mut stuck = 45;
        let mut tries = 2;
        let mut force_reset = true;
        let mut last_geom = Some(geom);

        // Live nonzero -> nonzero multiplier change (e.g. 2x -> 4x) resets
        // watchdog budget while keeping pending recovery and prior geometry.
        let clear_earlier = sl_apply_count_transition(1, &mut stuck, &mut tries, &mut force_reset, &mut last_geom);
        assert!(!clear_earlier);
        assert_eq!((stuck, tries), (0, 0));
        assert!(force_reset);
        assert_eq!(last_geom, Some(geom));

        // Initial arm from off (0 -> 2x) clears stale reset and geometry state.
        stuck = 10;
        tries = 1;
        let clear_earlier = sl_apply_count_transition(0, &mut stuck, &mut tries, &mut force_reset, &mut last_geom);
        assert!(clear_earlier);
        assert_eq!((stuck, tries), (0, 0));
        assert!(!force_reset);
        assert_eq!(last_geom, None);
    }
}
