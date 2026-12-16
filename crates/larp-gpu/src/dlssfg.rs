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
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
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
    if let Ok(mut side) = SL_SIDE.try_lock()
        && let Some(p) = side.as_mut()
    {
        gone.extend(p.reap_retiring().1);
    }
    drop(gone);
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
        let (least, most) = (f64::from(inputs.planes[0].min(inputs.planes[1])), f64::from(inputs.planes[0].max(inputs.planes[1])));
        let close = |a: f64, b: f64| (a - b).abs() <= 1e-3 * a.abs().max(b.abs());
        if !(close(near, least) && close(far, most) && close(fov, f64::from(inputs.fov))) {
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
        let (a, b) = if inputs.depth_inverted {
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
    /// Streamline DLSS-G tagged inputs (depth, MVecs, HUD-less) kept pinned
    /// across the upcoming `Present` until the following `Presenting::run`
    /// signals a fence strictly after that `Present` on the graphics queue.
    dlss_inflight: Option<Box<dyn std::any::Any + Send>>,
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
            dlss_inflight: None,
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
    /// touching quarantined entries or `dlss_inflight`.
    fn reap_retiring(&mut self) -> (u64, Vec<Box<dyn std::any::Any + Send>>) {
        // SAFETY: our fence.
        let finished = unsafe { self.fence.GetCompletedValue() };
        let gone = Self::take_ready_retirements(&mut self.retiring, finished);
        (finished, gone)
    }

    /// Moves a previous frame's Streamline `dlss_inflight` pin into `retiring`
    /// at a confirmed graphics-queue fence value strictly after its `Present`.
    fn retire_inflight_at<T>(dlss_inflight: &mut Option<T>, retiring: &mut Vec<(u64, T)>, confirmed_fence: u64) {
        if let Some(prev) = dlss_inflight.take() {
            retiring.push((confirmed_fence, prev));
        }
    }

    /// Retires a previous frame's Streamline `dlss_inflight` pin behind a fresh
    /// FIFO graphics-queue fence (strictly after that previous frame's `Present`)
    /// when the current present skips DLSS-G generation. If the fence submission
    /// fails, the pin stays held rather than dropping prematurely.
    fn retire_dlss_inflight(&mut self, host: &Host) {
        if self.dlss_inflight.is_some() && self.run(host, |_| true) {
            Self::retire_inflight_at(
                &mut self.dlss_inflight,
                &mut self.retiring,
                Self::retirement_fence(self.sent, self.unsure),
            );
        }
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

    /// Keeps `thing` until the list of ours run last has finished (or until
    /// device removal if an earlier submission's fence signal failed).
    fn retire(&mut self, thing: Box<dyn std::any::Any + Send>) {
        self.retiring.push((Self::retirement_fence(self.sent, self.unsure), thing));
    }

    /// Shows one of our pictures: put into the swap chain's buffer on a
    /// list of ours, with the planes over it, then presented.
    /// Takes the caller's single [`crate::overlay::Visible`] snapshot so hidden
    /// presentations never perform redundant visibility loads.
    fn show(&mut self, host: &Host, shown: Shown, vis: crate::overlay::Visible) -> Option<pacing::Call> {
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
        let call = if ran { self.present(vis) } else { None };
        if shown == Shown::Kept {
            self.fsr_pacing.kept(call);
        }
        call
    }

    fn present(&self, vis: crate::overlay::Visible) -> Option<pacing::Call> {
        let _zone = larp_tracy::zone!("frame generation: swap chain Present");
        // SAFETY: our swap chain, whose current buffer a list on the queue writes.
        let before = Instant::now();
        let result = unsafe { self.swap_chain.Present(0, crate::host::present_flags()) };
        let returned = Instant::now();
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
                    self.show(host, Shown::Kept, vis);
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
                held(&SL_REAP).push((p, None));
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
    // DLSS: Streamline generates, presents and paces.
    if target.0 == Generator::Dlss {
        {
            // The layer's own generation (FSR's) goes off first.
            let mut presenting = held(&PRESENTING);
            if presenting.is_some() {
                switch(&mut presenting, host, swap_chain, (window, back), (Generator::Fsr, 0), vis);
            }
        }
        return streamline_frame(host, swap_chain, shown, over, spaces, size, window, format, back, plain, target.1, vis);
    }
    // FSR or ANR, shown by the layer; Streamline's goes off first.
    if SL_EACH.load(Relaxed) != 0 {
        streamline_off(vis);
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
        p.show(host, Shown::Kept, vis);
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
        p.show(host, Shown::Kept, vis);
        return true;
    }
    // The first generated frame now; the others and the title's own at
    // even steps of its frame time.
    let first = p.show(host, Shown::Generated(0), vis);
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

/// DLSS, through Streamline: the frames generated to each of the title's
/// as last given to it (0: off); the camera of the last frame given to
/// DLSS-G; our lists (and the HUD-less picture) for the tags, which are not
/// shown by us and start no pacer.
static SL_EACH: AtomicU32 = AtomicU32::new(0);
static SL_EARLIER: Mutex<Option<View>> = Mutex::new(None);
static SL_SIDE: Mutex<Option<Presenting>> = Mutex::new(None);
static SL_STRETCHED: Mutex<Option<(ID3D12Resource, [u32; 2], i32)>> = Mutex::new(None);
/// What [`streamline_off`] could not drop because its side lists had not
/// run: dropped by [`reap`] once they have (one whose signal failed, only
/// with the device: nothing tells when its lists ran).
static SL_REAP: Mutex<Vec<(Presenting, Option<(ID3D12Resource, [u32; 2], i32)>)>> = Mutex::new(Vec::new());

/// Once a second (`crate::host::sweep`): drops what [`streamline_off`] left
/// whose side lists have run since (or whose device is gone).
pub(crate) fn reap() {
    let mut reap = held(&SL_REAP);
    if reap.is_empty() {
        return;
    }
    let mut gone: Vec<_> = reap.extract_if(.., |(p, _)| p.done()).collect();
    drop(reap);
    // `reap()` can run inside `host::sweep()` on Present: transfer every
    // completed UI hold and any remaining UI resources off-Present to
    // `larp-ui-retire` before dropping `p`.
    for (p, _) in &mut gone {
        for l in &mut p.lists {
            if let Some(h) = l.ui_hold.take() {
                crate::overlay::batch::retire_hold_global(h);
            }
        }
        p.ui.detach_from_coordinator();
    }
    drop(gone);
}

/// Streamline's frame generation off; waits for our helper side lists on
/// `Presenting::fence` before dropping `SL_SIDE` and `SL_STRETCHED`.
fn streamline_off(vis: crate::overlay::Visible) {
    crate::streamline::dlssg(false, 1);
    SL_EACH.store(0, Relaxed);
    GENERATED_EACH.store(0, Relaxed);
    RUNNING.store(0, Relaxed);
    crate::overlay::perf::reset_timing(Some(vis));
    forget_inputs();
    *held(&SL_EARLIER) = None;
    let mut side = held(&SL_SIDE);
    // `SL_SIDE` runs via `Host::run_own` and signals `Presenting::fence`,
    // not the title submission counter tracked by `host::retire()`. Wait on
    // `Presenting::fence` (matching FSR teardown in `switch()`) so in-flight
    // lists and Streamline tag copies finish before dropping allocators,
    // lists, and `SL_STRETCHED`. If they have not finished by the wait's end,
    // both wait in `SL_REAP` until they have.
    let waited = side.as_ref().is_none_or(Presenting::wait);
    let gone = (side.take(), held(&SL_STRETCHED).take());
    drop(side);
    if waited {
        drop(gone);
    } else if let (Some(p), stretched) = gone {
        tracing::warn!("DLSS frame generation: off; its side lists had not run after 2 s, their memory goes once they have");
        held(&SL_REAP).push((p, stretched));
    }
    tracing::info!("DLSS frame generation: off; the title's frames are presented as they are");
}

/// The HUD-less picture for Streamline where the title's picture is
/// stretched to the window: a render target of the window's size and
/// format, in [`PICTURE_REST`] between uses, made again when either changes.
fn sl_stretched(side: &mut Presenting, window: [u32; 2], format: DXGI_FORMAT) -> Option<ID3D12Resource> {
    let mut made = held(&SL_STRETCHED);
    if let Some((t, w, f)) = made.as_ref()
        && *w == window
        && *f == format.0
    {
        return Some(t.clone());
    }
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Width: u64::from(window[0]),
        Height: window[1],
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Flags: windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
        ..Default::default()
    };
    let t = texture(&desc, PICTURE_REST)?;
    // The one made before may still be read by lists in flight.
    if let Some((old, _, _)) = made.replace((t.clone(), window, format.0)) {
        side.retire(Box::new(old));
    }
    Some(t)
}

/// How `streamline_frame` produces the HUD-less scene buffer tagged for DLSS-G.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HudlessMode {
    /// Non-HDR, picture already at window dimensions: raw `CopyResource` in `format`.
    Copy,
    /// Non-HDR, picture needs scaling to window: `planes::record` in `format`.
    Stretch,
    /// HDR output active (`crate::hdr::active()`): render the base scene alone
    /// through `hdr::record_hudless` into the swap chain's `back` format so
    /// format, transfer, gamut and paper-white match the back buffer Streamline
    /// sees at `Present`. If HDR conversion fails, the HUD-less tag is omitted
    /// rather than falling back to a non-HDR blit.
    Hdr,
}

fn sl_hudless_plan(
    size: [u32; 2],
    window: [u32; 2],
    format: DXGI_FORMAT,
    back: DXGI_FORMAT,
    hdr: bool,
) -> (HudlessMode, DXGI_FORMAT) {
    if hdr {
        (HudlessMode::Hdr, back)
    } else if size == window {
        (HudlessMode::Copy, format)
    } else {
        (HudlessMode::Stretch, format)
    }
}

/// Records the render-target HUD-less pass (`Hdr` or `Stretch`).
/// Under [`HudlessMode::Hdr`], a failed HDR conversion does not fall back to
/// `planes::record` and returns `false` so callers omit the HUD-less tag rather
/// than tagging a non-HDR picture as the HDR HUD-less buffer.
fn sl_hudless_render_rt(
    mode: HudlessMode,
    render_hdr: impl FnOnce() -> bool,
    render_planes: impl FnOnce() -> bool,
) -> bool {
    match mode {
        HudlessMode::Hdr => render_hdr(),
        HudlessMode::Stretch => render_planes(),
        HudlessMode::Copy => false,
    }
}

/// The title presents a frame with DLSS chosen, `count` frames to be
/// generated to each (0: off): its camera and inputs are given to Streamline
/// for the present the caller then makes as it always does (false: the
/// caller presents), which Streamline turns into the generated frames and
/// this one, each shown at its time. A frame without inputs (a menu, the
/// loading screen, one read back at once) has DLSS-G off for its present.
#[allow(clippy::too_many_arguments)]
fn streamline_frame(
    host: &Host,
    swap_chain: &IDXGISwapChain3,
    shown: &crate::resource::HostTexture,
    _over: &[Over],
    spaces: &[u32],
    size: [u32; 2],
    window: [u32; 2],
    format: DXGI_FORMAT,
    back: DXGI_FORMAT,
    plain: bool,
    count: u32,
    vis: crate::overlay::Visible,
) -> bool {
    let _zone = larp_tracy::zone!("frame generation: Streamline's inputs");
    if count != SL_EACH.load(Relaxed) {
        if count == 0 {
            streamline_off(vis);
            return false;
        }
        SL_EACH.store(count, Relaxed);
        GENERATED_EACH.store(count, Relaxed);
        RUNNING.store(Generator::Dlss.index() as u32 + 1, Relaxed);
        crate::overlay::perf::reset_timing(Some(vis));
        tracing::info!(
            generated_each = count,
            "DLSS frame generation: on, {count} generated to each frame of the title ({}x); Streamline presents \
             and paces",
            count + 1
        );
    }
    if count == 0 {
        return false;
    }
    // Collect completed retirements on every active present (preserving
    // quarantined entries and `dlss_inflight`) so early returns (`plain`,
    // `NO_INPUTS`, `NO_CAMERA`, `frame == 0`, failures) never strand the ring.
    let gone = held(&SL_SIDE).as_mut().map(Presenting::reap_retiring);
    drop(gone);
    TITLE_FRAMES.fetch_add(1, Relaxed);
    let inputs = held(&SUBMITTED).take();
    let frame = crate::reflex::presenting_frame();
    let mut earlier = held(&SL_EARLIER);
    let off = |earlier: &mut Option<View>, counter: &AtomicU64| {
        counter.fetch_add(1, Relaxed);
        *earlier = None;
        crate::streamline::dlssg(false, count);
        false
    };
    let early_off = |earlier: &mut Option<View>, counter: &AtomicU64| {
        // The previous frame's `Present` has already been queued on the FIFO
        // graphics queue. Retire any prior `dlss_inflight` pin behind a fresh
        // graphics-queue fence so skipped presents (`NO_INPUTS`, `plain`, etc.)
        // cannot hold the last ring slot indefinitely.
        if let Some(p) = held(&SL_SIDE).as_mut() {
            p.retire_dlss_inflight(host);
        }
        off(earlier, counter)
    };
    if plain {
        return early_off(&mut earlier, &STEPPED_ASIDE);
    }
    let Some(inputs) = inputs else { return early_off(&mut earlier, &NO_INPUTS) };
    let Some(view) = inputs.camera.as_ref().and_then(|camera| View::of(camera, &inputs)) else {
        return early_off(&mut earlier, &NO_CAMERA);
    };
    if frame == 0 {
        // No Reflex marker carries this present: its constants would
        // match none.
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Relaxed) {
            tracing::warn!("DLSS frame generation: a present without a Reflex frame; such frames are not generated to (said once)");
        }
        return early_off(&mut earlier, &FAILED[Generator::Dlss.index()]);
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
        return early_off(&mut earlier, &FAILED[Generator::Dlss.index()]);
    }
    let mut side = held(&SL_SIDE);
    if side.is_none() {
        // `SL_SIDE` records Streamline tag helper lists only; `Host::Presenter`
        // owns overlay compositing so skip retained UI allocation here.
        *side = Presenting::new(host, swap_chain, (window, back), false);
    }
    let Some(p) = side.as_mut() else { return off(&mut earlier, &FAILED[Generator::Dlss.index()]) };
    // The HUD-less colour, at the back buffer's size and format: the title's
    // picture before its interface planes and our panel go over it (rendered
    // through `hdr::record_hudless` under HDR output so format, transfer, gamut
    // and paper-white match the swap chain back buffer — or omitted if HDR
    // conversion fails; else copied at native size or stretched via
    // `planes::record`). With it DLSS-G leaves the interface and the panel out
    // of what it moves.
    let (hudless_mode, hudless_format) = sl_hudless_plan(size, window, format, back, crate::hdr::active());
    let hudless: Option<ID3D12Resource> = match hudless_mode {
        HudlessMode::Copy => p.pictures_for(size, hudless_format, 0, &[]).map(|pictures| pictures.kept.clone()),
        HudlessMode::Stretch | HudlessMode::Hdr => sl_stretched(p, window, hudless_format),
    };
    let mut tagged = false;
    let mut hudless_ready = false;
    // Depth and motion copies may have been written by a title list on the
    // compute queue; order the graphics queue behind them before tagging.
    host.graphics_after_compute();
    let ran = p.run(host, |list| {
        // SAFETY: an open list of ours; the title's picture read where its
        // layout holds a copy's read or bracketed to where one does; our
        // picture and input copies in their states of rest, left in them.
        unsafe {
            if let Some(kept) = &hudless {
                match hudless_mode {
                    HudlessMode::Hdr | HudlessMode::Stretch => {
                        let (read, unread) = crate::barriers::bracket(shown, crate::barriers::ACCESS_SHADER_RESOURCE);
                        crate::barriers::record_textures(list, &read);
                        crate::barriers::resource_barrier(
                            list,
                            &[transition(kept, PICTURE_REST, D3D12_RESOURCE_STATE_RENDER_TARGET)],
                        );
                        hudless_ready = sl_hudless_render_rt(
                            hudless_mode,
                            || {
                                let base_space = spaces.first().copied().unwrap_or(0);
                                let ok = crate::hdr::record_hudless(
                                    host,
                                    list,
                                    kept,
                                    window,
                                    hudless_format,
                                    (&shown.texture, format, base_space),
                                );
                                if !ok {
                                    static SAID: AtomicBool = AtomicBool::new(false);
                                    if !SAID.swap(true, Relaxed) {
                                        tracing::warn!(
                                            "DLSS frame generation: HDR HUD-less conversion unavailable; omitting HUD-less tag rather than tagging a non-HDR picture (said once)"
                                        );
                                    }
                                }
                                ok
                            },
                            || crate::planes::record(host, list, kept, window, hudless_format, &shown.texture, format, false),
                        );
                        crate::barriers::resource_barrier(
                            list,
                            &[transition(kept, D3D12_RESOURCE_STATE_RENDER_TARGET, PICTURE_REST)],
                        );
                        crate::barriers::record_textures(list, &unread);
                    }
                    HudlessMode::Copy => {
                        let (read, unread) = crate::barriers::bracket(shown, crate::barriers::ACCESS_COPY_SOURCE);
                        crate::barriers::record_textures(list, &read);
                        crate::barriers::resource_barrier(
                            list,
                            &[transition(kept, PICTURE_REST, D3D12_RESOURCE_STATE_COPY_DEST)],
                        );
                        list.CopyResource(kept, &shown.texture);
                        hudless_ready = true;
                        crate::barriers::resource_barrier(
                            list,
                            &[transition(kept, D3D12_RESOURCE_STATE_COPY_DEST, PICTURE_REST)],
                        );
                        crate::barriers::record_textures(list, &unread);
                    }
                }
            }
        }
        let extent = |w: u32, h: u32| crate::streamline::Extent { top: 0, left: 0, width: w, height: h };
        tagged = crate::streamline::tag(
            frame,
            list,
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
            hudless.as_ref().filter(|_| hudless_ready).map(|kept| crate::streamline::Tag {
                texture: kept,
                state: PICTURE_REST.0 as u32,
                extent: extent(window[0], window[1]),
            }),
        );
        true
    });
    let source = hudless.as_ref().map(|_| shown.texture.clone());
    let this_frame: Box<dyn std::any::Any + Send> = Box::new((hudless.clone(), inputs.copies.clone(), source));
    if ran {
        // `p.run()` just submitted on the FIFO graphics queue strictly after
        // the previous frame's `Present`, so `p.sent` now bounds Streamline's
        // reads of the previous frame's tagged depth/MVecs/HUD-less textures.
        Presenting::retire_inflight_at(
            &mut p.dlss_inflight,
            &mut p.retiring,
            Presenting::retirement_fence(p.sent, p.unsure),
        );
        if tagged {
            // Keep this frame's tagged inputs pinned past the upcoming
            // `Present` (which evaluates DLSS-G after `p.sent`) until the next
            // `p.run()` fence completes on the graphics queue.
            p.dlss_inflight = Some(this_frame);
        } else {
            p.retire(this_frame);
        }
    } else {
        p.retire(this_frame);
    }
    if !ran || !tagged {
        return off(&mut earlier, &FAILED[Generator::Dlss.index()]);
    }
    crate::streamline::dlssg(true, count);
    *earlier = Some(view);
    RESETS.fetch_add(u64::from(reset), Relaxed);
    GENERATED[Generator::Dlss.index()].fetch_add(u64::from(count), Relaxed);
    // How DLSS-G stands (as of the last present), each frame: a change of
    // status is said at once, the rest every ten seconds or so. As Darner
    // does: on, asked for 2 or more, yet showing one frame a present for
    // SL_STUCK_AFTER presents in a row, it is switched off (on again at the
    // next frame), at most SL_STUCK_TRIES times until it shows more again.
    if let Some((status, presented, most)) = crate::streamline::dlssg_state() {
        // The panel's shown rate (F9) counts the frames Streamline added to the last present.
        if vis.has_hud() {
            crate::overlay::perf::presented_more(u64::from(presented.saturating_sub(1)));
        }
        // What the menu offers and a count asked for is held to.
        DLSS_MOST.store(most, Relaxed);
        static STATUS: AtomicU32 = AtomicU32::new(0);
        if STATUS.swap(status, Relaxed) != status {
            tracing::warn!(
                status = format_args!("{status:#x}"),
                "DLSS frame generation: DLSS-G status changed (0 fine; bits: 1 resolution too low, \
                 2 Reflex not seen, 4 HDR format, 8 constants invalid, 16 GetCurrentBackBufferIndex not called)"
            );
        }
        static STUCK: AtomicU32 = AtomicU32::new(0);
        static TRIES: AtomicU32 = AtomicU32::new(0);
        const SL_STUCK_AFTER: u32 = 90;
        const SL_STUCK_TRIES: u32 = 3;
        if presented >= 2 {
            STUCK.store(0, Relaxed);
            TRIES.store(0, Relaxed);
        } else if TRIES.load(Relaxed) < SL_STUCK_TRIES {
            let stuck = STUCK.fetch_add(1, Relaxed) + 1;
            if stuck >= SL_STUCK_AFTER {
                STUCK.store(0, Relaxed);
                let tries = TRIES.fetch_add(1, Relaxed) + 1;
                crate::streamline::dlssg(false, count);
                tracing::warn!(
                    presents = SL_STUCK_AFTER,
                    tries,
                    status = format_args!("{status:#x}"),
                    "DLSS frame generation: showed one frame a present that long; switched off to be \
                     switched on again"
                );
            }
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
    false
}

/// The swap chain's buffers are about to be made again: nothing of ours
/// waits to be shown, and no list of ours that names a buffer still runs.
pub(crate) fn before_resize() {
    if crate::streamline::active() && SL_EACH.load(Relaxed) != 0 {
        // Off for the resize (DLSS-G presents on a thread of its own while
        // on); the next frame with inputs turns it on again.
        crate::streamline::dlssg(false, SL_EACH.load(Relaxed));
        *held(&SL_EARLIER) = None;
        if let Some(p) = held(&SL_SIDE).as_ref() {
            p.wait();
        }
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
        let due = presenting.as_ref().and_then(|p| p.waiting.front().map(|(at, _)| *at));
        presenting = match due {
            None => WAITING.wait(presenting).unwrap_or_else(|e| e.into_inner()),
            Some(at) => {
                let now = Instant::now();
                if at > now {
                    WAITING.wait_timeout(presenting, at - now).unwrap_or_else(|e| e.into_inner()).0
                } else {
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
                        p.show(host, shown, vis);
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
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_FORMAT_R10G10B10A2_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_R8G8B8A8_UNORM,
    };

    #[test]
    fn abandoned_recordings_release_the_oldest_pair_before_allocation() {
        // 7 abandoned recordings (`PENDING_MOST`) + 1 active Streamline
        // `dlss_inflight` pin occupy every slot of `RING_MOST = 8`.
        // `make_room` must still free the oldest abandoned pair before
        // allocation while preserving the active `dlss_inflight` pin.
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
        // 7 abandoned title lists + 1 active Streamline `dlss_inflight` pin
        // saturate `RING_MOST = 8`. Releasing those lists discards their
        // `PENDING` entries (freeing all 7 pairs) while preserving both
        // `dlss_inflight` and any separate GPU-flight reference on a submitted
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
    fn sl_hudless_plan_selects_hdr_back_format_and_preserves_sdr_paths() {
        // HDR active: always renders into swap chain `back` format even when size == window.
        assert_eq!(
            sl_hudless_plan([2560, 1440], [2560, 1440], DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_R10G10B10A2_UNORM, true),
            (HudlessMode::Hdr, DXGI_FORMAT_R10G10B10A2_UNORM)
        );
        assert_eq!(
            sl_hudless_plan([1920, 1080], [3840, 2160], DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_R10G10B10A2_UNORM, true),
            (HudlessMode::Hdr, DXGI_FORMAT_R10G10B10A2_UNORM)
        );
        // Non-HDR paths unchanged.
        assert_eq!(
            sl_hudless_plan([2560, 1440], [2560, 1440], DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM, false),
            (HudlessMode::Copy, DXGI_FORMAT_R8G8B8A8_UNORM)
        );
        assert_eq!(
            sl_hudless_plan([1920, 1080], [2560, 1440], DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM, false),
            (HudlessMode::Stretch, DXGI_FORMAT_R8G8B8A8_UNORM)
        );
    }

    #[test]
    fn sl_hudless_render_rt_never_falls_back_to_sdr_planes_on_hdr_failure() {
        let mut planes_called = false;
        let ready = sl_hudless_render_rt(
            HudlessMode::Hdr,
            || false,
            || {
                planes_called = true;
                true
            },
        );
        assert!(!ready, "failed HDR hudless conversion must not tag buffer");
        assert!(!planes_called, "failed HDR hudless conversion must not fall back to non-HDR planes::record");

        let mut planes_called = false;
        let ready = sl_hudless_render_rt(
            HudlessMode::Hdr,
            || true,
            || {
                planes_called = true;
                false
            },
        );
        assert!(ready);
        assert!(!planes_called);

        let mut hdr_called = false;
        assert!(sl_hudless_render_rt(
            HudlessMode::Stretch,
            || {
                hdr_called = true;
                true
            },
            || true,
        ));
        assert!(!hdr_called);
        assert!(!sl_hudless_render_rt(HudlessMode::Stretch, || true, || false));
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
        // Scenario 1: 6 completed retirements + 1 quarantined retirement + 1
        // Streamline `dlss_inflight` pin occupy every slot in `RING_MOST = 8`.
        // Reaping completed retirements on a `NO_INPUTS` present recovers the
        // completed slots without another `Presenting::run`, while keeping the
        // quarantined entry and `dlss_inflight` pin intact.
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

        // Scenario 2: 6 abandoned pending recordings + 1 completed retirement +
        // 1 `dlss_inflight` pin saturate the ring even with immediate fence
        // completion. Collecting completed retirements frees a slot for the
        // next dispatch without another generation submission.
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
    fn seven_live_host_lists_and_dlss_pin_recover_via_early_off_retirement() {
        // 7 unsubmitted but still-live title lists each hold their own
        // `HostList::hold()` reference alongside `PENDING` (strong_count == 3),
        // while the 8th pair sits in `dlss_inflight` (strong_count == 2).
        let ring: Vec<_> = (0..RING_MOST).map(Arc::new).collect();
        let host_lists: Vec<_> = ring[..PENDING_MOST].iter().cloned().collect();
        let mut pending: Vec<_> = ring[..PENDING_MOST].iter().cloned().enumerate().collect();
        let mut dlss_inflight = Some(ring[PENDING_MOST].clone());
        let mut retiring: Vec<(u64, Arc<usize>)> = Vec::new();
        assert!(ring[..PENDING_MOST].iter().all(|p| Arc::strong_count(p) == 3));
        assert_eq!(Arc::strong_count(&ring[PENDING_MOST]), 2);

        // `make_room` evicts the oldest `PENDING` entry (3 -> 2), yet the
        // live `HostList::hold()` reference still pins every recording pair.
        let evicted = make_room(&mut pending);
        drop(evicted);
        assert_eq!(Arc::strong_count(&ring[0]), 2);
        assert!(ring.iter().all(|p| Arc::strong_count(p) >= 2));

        // The skipped (`NO_INPUTS`) present retires the prior frame's
        // `dlss_inflight` pin behind a fresh confirmed FIFO graphics-queue
        // fence (11) strictly after its `Present`.
        super::Presenting::retire_inflight_at(&mut dlss_inflight, &mut retiring, 11);
        assert!(dlss_inflight.is_none());
        assert_eq!(retiring.len(), 1);
        assert_eq!(Arc::strong_count(&ring[PENDING_MOST]), 2);

        // Before fence 11 completes, the pair stays pinned for GPU safety.
        assert!(super::Presenting::take_ready_retirements(&mut retiring, 10).is_empty());
        assert_eq!(Arc::strong_count(&ring[PENDING_MOST]), 2);

        // Once fence 11 completes, reaping frees the 8th pair even while all
        // 7 live `HostList::hold()` references remain intact.
        let gone = super::Presenting::take_ready_retirements(&mut retiring, 11);
        assert_eq!(gone.len(), 1);
        drop(gone);
        assert!(retiring.is_empty());
        assert_eq!(Arc::strong_count(&ring[PENDING_MOST]), 1);
        assert_eq!(host_lists.len(), PENDING_MOST);
        assert!(ring[..PENDING_MOST].iter().all(|p| Arc::strong_count(p) >= 2));
    }
}
