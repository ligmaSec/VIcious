//! Reflex (NVIDIA's low latency mode): the driver holds the title's update
//! thread at the start of a game tick until the card can take the frame that
//! tick makes, so the frame's input is read as late as it can be and no
//! frame waits in the queue behind another.
//!
//! The driver needs two things from an application: a call in which it may
//! sleep, just before a frame's simulation reads its input, and markers that
//! say where a frame's simulation, its submission and its present begin and
//! end, each with the frame's number. The title has neither (a console has
//! no such driver), so the layer gives both from what it knows of the
//! title's frame:
//!
//! - The sleep and the simulation's markers stand around the title's
//!   in-game tick (`larp_game::hooks::Hooks::ingame_tick`), on its update
//!   thread: the tick runs the job graph that reads the pads, updates the
//!   game, then waits for the render thread and builds the frame's draws.
//! - The submission begins where the title's submit thread begins a frame
//!   (the origin event, [`crate::frame`]) and ends at its present; the
//!   present's markers stand around the layer's present of it. With frame
//!   generation that is where the frame is handed over: the driver puts the
//!   number on the swap chain's next present, whichever picture that shows.
//!
//! A frame's number is given at its tick and has to stand on its present,
//! which another thread makes a tick or two later. It goes there with the
//! frame, by the three places where the title hands a frame on:
//!
//! - The update thread flips the frame heaps once in the tick, when the
//!   render thread has finished the frame before and before it is let into
//!   this one ([`frame_built`]): the tick's number waits there for the
//!   render thread. A number still waiting from an earlier flip is of a
//!   frame the render thread never began.
//! - The render thread begins a frame by posting its token item to the
//!   submit thread ([`frame_posted`], `Hooks::post_frame_token`): the
//!   number joins a queue in the items' order, or with no number waiting
//!   (a frame no tick built: the loading screen) a new one does.
//! - The submit thread runs that item as the origin event and takes the
//!   queue's oldest number; the present that follows carries it.
//!
//! A tick that builds no frame (a change of the game's state) marks a
//! simulation whose number no present takes.
//!
//! The calls are NVAPI's (`nvapi64.dll`): the driver's own on Windows, and
//! under Proton dxvk-nvapi's, which hands them to vkd3d-proton's low latency
//! device (`VK_NV_low_latency2`). dxvk-nvapi numbers the frames anew in the
//! order it first sees each; vkd3d-proton takes the number 0 as none,
//! expects the presents' numbers to rise, and gives each submission the
//! lowest number of a simulation start above the last present's end. Numbers
//! from one counter, first marked at their ticks and presented in the ticks'
//! order, meet all of it; where frames of ticks and frames of none mix (into
//! and out of the loading screen) a present can come out of order, and
//! vkd3d-proton then leaves it without a number.
//!
//! The mode is asked for ([`set`]: off, on, or on with boost, which also
//! holds the card at its highest clock whatever the load) by the layer's
//! settings, at the start and from its menu while the title runs. What is
//! asked for is given to the driver by the title's thread that next comes
//! to a tick, an origin event or a present, so these calls are first made
//! where the host device is sure to be there. Under Proton NVAPI is not
//! loaded at all while the mode stays off; on Windows the driver profile
//! has loaded it before the device (`crate::nvprofile`).
//!
//! While Intel's XeSS frame generation presents (`crate::xefg`), the same
//! places go to its latency reduction, XeLL, which it needs, whatever the
//! mode asked for: XeLL's sleep at the tick (its first call for the
//! frame's number), the simulation's markers, and the submission's start
//! for a frame a tick gave; the end of the submission and the present's
//! markers are XeSS's own, around its list and its Present. The number is
//! also XeSS's present ID for the frame. Intel requires every other latency
//! reduction off beside XeLL, so NVIDIA's mode is turned off then.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::atomic::{
    AtomicBool, AtomicU8, AtomicU64,
    Ordering::{Acquire, Relaxed, Release},
};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::Instant;

use windows::core::Interface;

/// NVAPI's functions, by their numbers for `nvapi_QueryInterface`.
const INITIALIZE: u32 = 0x0150_E828;
const SET_SLEEP_MODE: u32 = 0xAC1C_A9E0;
const SLEEP: u32 = 0x852C_D1D2;
const SET_LATENCY_MARKER: u32 = 0xD998_4C05;

/// `NV_SET_SLEEP_MODE_PARAMS_V1`.
#[repr(C)]
struct SleepMode {
    version: u32,
    low_latency: u8,
    boost: u8,
    /// The shortest frame the driver's sleep allows, 0 for no limit.
    minimum_interval_us: u32,
    use_markers: u8,
    use_min_queue_time: u8,
    reserved: [u8; 30],
}

/// `NV_LATENCY_MARKER_PARAMS_V1`.
#[repr(C)]
struct Marker {
    version: u32,
    frame: u64,
    kind: u32,
    reserved0: u64,
    reserved: [u8; 56],
}

const _: () = assert!(size_of::<SleepMode>() == 44 && size_of::<Marker>() == 88);

/// A structure's version word: its size, and version 1 above it.
pub(crate) const fn version<T>() -> u32 {
    size_of::<T>() as u32 | 1 << 16
}

/// `NV_LATENCY_MARKER_TYPE`.
#[derive(Clone, Copy)]
#[repr(u32)]
enum Kind {
    SimulationStart = 0,
    SimulationEnd = 1,
    SubmitStart = 2,
    SubmitEnd = 3,
    PresentStart = 4,
    PresentEnd = 5,
}

struct Api {
    /// The host device (it lives as long as the process), as NVAPI takes it.
    device: usize,
    set_sleep_mode: unsafe extern "C" fn(*mut c_void, *mut SleepMode) -> i32,
    sleep: unsafe extern "C" fn(*mut c_void) -> i32,
    marker: unsafe extern "C" fn(*mut c_void, *mut Marker) -> i32,
}

/// What the driver's low latency mode is asked to be.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum Mode {
    Off = 0,
    On = 1,
    /// On, and the card held at its highest clock.
    Boost = 2,
}

/// NVAPI's calls, or why there are none; looked for when the mode is first
/// asked to be on.
static API: OnceLock<Result<Api, String>> = OnceLock::new();
/// The mode asked for, the one last given to the driver (`NONE` before the
/// first), and whether the driver has the mode on.
static WANTED: AtomicU8 = AtomicU8::new(Mode::On as u8);
static GIVEN: AtomicU8 = AtomicU8::new(NONE);
static ACTIVE: AtomicBool = AtomicBool::new(false);
const NONE: u8 = u8::MAX;

/// Asks for `mode`, from any thread at any time.
pub fn set(mode: Mode) {
    WANTED.store(mode as u8, Relaxed);
}

/// The mode given to the driver: the one asked for on an NVIDIA card (held at
/// least `Mode::On` while Streamline DLSS-G is active, since DLSS-G requires
/// Reflex and stops generating with status `0x2` when Reflex is off); off on
/// another maker's card unless every maker's features are shown
/// (`crate::vendor::nvidia_features`).
fn wanted() -> u8 {
    wanted_effective(WANTED.load(Relaxed), crate::vendor::nvidia_features(), crate::dlssfg::dlss_needs_reflex())
}

fn wanted_effective(asked: u8, nvidia: bool, dlss_fg: bool) -> u8 {
    if !nvidia {
        return Mode::Off as u8;
    }
    if dlss_fg && asked == Mode::Off as u8 {
        Mode::On as u8
    } else {
        asked
    }
}

/// For the settings menu: how the mode stands now.
pub fn status() -> String {
    if crate::xefg::live() {
        return "Off in this run: XeSS frame generation paces the frames with Intel's XeLL, and no other latency \
                reduction may run beside it."
            .to_owned();
    }
    let asked = WANTED.load(Relaxed);
    let dlss_fg = crate::dlssfg::dlss_needs_reflex();
    let wanted = wanted_effective(asked, crate::vendor::nvidia_features(), dlss_fg);
    if GIVEN.load(Relaxed) != wanted {
        return "Given to the driver at the title's next frame.".to_owned();
    }
    if dlss_fg && asked == Mode::Off as u8 && wanted != Mode::Off as u8 && ACTIVE.load(Relaxed) {
        return "On while DLSS frame generation runs: DLSS-G requires Reflex.".to_owned();
    }
    match API.get() {
        Some(Err(why)) if wanted != Mode::Off as u8 => format!("Not there: {why}."),
        _ if wanted != Mode::Off as u8 && !ACTIVE.load(Relaxed) => "The driver refused the mode.".to_owned(),
        _ => String::new(),
    }
}

/// Where the calls go: Streamline's where it is set up
/// (`crate::streamline`: DLSS frame generation needs Reflex to go through
/// it), else NVAPI's.
#[derive(Clone, Copy)]
enum Backend {
    Nvapi(&'static Api),
    Streamline,
    /// Intel's XeLL, while XeSS frame generation presents (`crate::xefg`).
    Xell,
}

/// The calls while the mode is on, or while XeSS frame generation presents
/// (XeLL's). A change of what is asked for is given to the driver first.
fn api() -> Option<Backend> {
    if crate::xefg::live() {
        nvapi_off_for_xell();
        return Some(Backend::Xell);
    }
    let wanted = wanted();
    if GIVEN.load(Relaxed) != wanted {
        give(wanted);
    }
    if !ACTIVE.load(Relaxed) {
        return None;
    }
    if crate::streamline::active() {
        return Some(Backend::Streamline);
    }
    API.get()?.as_ref().ok().map(Backend::Nvapi)
}

/// The frame the present being made carries (0: none), for its constants
/// (`crate::dlssfg`, with Streamline).
static PRESENTING: AtomicU64 = AtomicU64::new(0);

pub(crate) fn presenting_frame() -> u64 {
    PRESENTING.load(Relaxed)
}

/// The frame the present being made carries, and whether a tick gave it
/// (XeLL slept before it). A proxy created during the first Present
/// still needs an ID from the same sequence, but gets no markers.
pub(crate) fn xess_present_id() -> (u64, bool) {
    let frame = presenting_frame();
    if frame == 0 { (number(), false) } else { (frame, PRESENTING_TICKED.load(Relaxed)) }
}

static PRESENTING_TICKED: AtomicBool = AtomicBool::new(false);

/// The mode is being given to the driver, or taken from it for XeLL.
static GIVING: Mutex<()> = Mutex::new(());
/// True between [`present_begin`] claiming a non-XeLL Reflex frame and
/// [`present_end`] closing its markers, synchronized under [`GIVING`] so a
/// concurrent update-thread call cannot switch the driver to `Mode::Off`
/// before the claimed present's `SubmitEnd`/`PresentStart`/`PresentEnd` close.
static PRESENT_CLAIMED: AtomicBool = AtomicBool::new(false);

const fn should_defer_off(wanted: u8, present_claimed: bool) -> bool {
    wanted == Mode::Off as u8 && present_claimed
}

/// XeSS frame generation presents: NVIDIA's mode goes off (Intel: no other
/// latency reduction beside XeLL), once, said in the log. Given again as
/// asked for if XeSS is given up ([`GIVEN`] is cleared).
fn nvapi_off_for_xell() {
    static DONE: AtomicBool = AtomicBool::new(false);
    if DONE.load(Relaxed) {
        return;
    }
    let _one = GIVING.lock().unwrap_or_else(PoisonError::into_inner);
    if DONE.swap(true, Relaxed) {
        return;
    }
    let was_on = ACTIVE.swap(false, Relaxed);
    if was_on && let Some(Ok(api)) = API.get() {
        let mut mode = SleepMode {
            version: version::<SleepMode>(),
            low_latency: 0,
            boost: 0,
            minimum_interval_us: 0,
            use_markers: 0,
            use_min_queue_time: 0,
            reserved: [0; 30],
        };
        // SAFETY: the host device and a structure of the version it names.
        let status = unsafe { (api.set_sleep_mode)(api.device as *mut c_void, &mut mode) };
        if status != 0 {
            tracing::warn!(status, "Reflex: NvAPI_D3D_SetSleepMode did not turn the low latency mode off for XeLL");
        }
    }
    GIVEN.store(NONE, Relaxed);
    tracing::info!(
        was_on,
        "Reflex: NVIDIA's low latency mode is off while XeSS frame generation presents; Intel's XeLL paces the \
         frames (Intel requires other latency reduction off beside it)"
    );
}

/// Gives the mode asked for to the driver: one thread at a time.
#[cold]
fn give(wanted: u8) {
    let _one = GIVING.lock().unwrap_or_else(PoisonError::into_inner);
    give_locked(wanted);
}

/// Caller must hold [`GIVING`].
fn give_locked(wanted: u8) {
    // XeSS's swap chain was made meanwhile (XeLL's turn), or a claimed present
    // has not yet closed its markers (defer `Mode::Off` until `present_end`).
    if GIVEN.load(Relaxed) == wanted || crate::xefg::live() || should_defer_off(wanted, PRESENT_CLAIMED.load(Acquire)) {
        return;
    }
    let on = wanted != Mode::Off as u8;
    if crate::streamline::active() {
        // Through Streamline: turn Reflex on (and keep ACTIVE true) whenever
        // requested or required by DLSS-G; when off and DLSS-G is inactive,
        // stop issuing `slReflexSleep` and `slPCLSetMarker` per frame so raw
        // and non-FG runs pay zero Streamline Reflex overhead.
        let given = crate::streamline::reflex_mode(u32::from(wanted));
        let active = given && on;
        if given {
            if active {
                let forced_by_dlss_fg =
                    WANTED.load(Relaxed) == Mode::Off as u8 && crate::dlssfg::dlss_needs_reflex();
                tracing::info!(
                    mode = ?[Mode::Off, Mode::On, Mode::Boost][usize::from(wanted.min(2))],
                    forced_by_dlss_fg,
                    "Reflex: through Streamline; the update thread sleeps before each game tick as it says"
                );
            } else {
                tracing::info!("Reflex: off through Streamline; no sleep and no markers");
            }
        } else {
            tracing::warn!("Reflex: Streamline refused the mode; no sleep and no markers");
        }
        ACTIVE.store(active, Relaxed);
        GIVEN.store(wanted, Relaxed);
        return;
    }
    // Off with NVAPI never loaded: nothing to tell the driver.
    let api = if on { Some(API.get_or_init(load)) } else { API.get() };
    let active = match api {
        None => false,
        Some(Err(why)) => {
            if on {
                tracing::info!("Reflex: not available: {why}");
            }
            false
        }
        Some(Ok(api)) => {
            let boost = wanted == Mode::Boost as u8;
            let mut mode = SleepMode {
                version: version::<SleepMode>(),
                low_latency: u8::from(on),
                boost: u8::from(boost),
                minimum_interval_us: 0,
                use_markers: 1,
                use_min_queue_time: 0,
                reserved: [0; 30],
            };
            // SAFETY: the host device and a structure of the version it
            // names. The mode is the device's: a swap chain made later
            // takes it.
            let status = unsafe { (api.set_sleep_mode)(api.device as *mut c_void, &mut mode) };
            if status != 0 {
                tracing::warn!(status, "Reflex: NvAPI_D3D_SetSleepMode refused the low latency mode (status -3: the driver has none)");
                false
            } else if on {
                tracing::info!(
                    boost,
                    "Reflex: low latency mode on; the update thread sleeps before each game tick for as long as the driver says"
                );
                true
            } else {
                tracing::info!("Reflex: low latency mode off");
                false
            }
        }
    };
    ACTIVE.store(active, Relaxed);
    GIVEN.store(wanted, Relaxed);
}

/// NVAPI's one export, which takes a function's number and returns the
/// function or null.
pub(crate) type Query = unsafe extern "C" fn(u32) -> *mut c_void;

/// NVAPI (`nvapi64.dll`), loaded and initialised: its export, for this
/// module's calls and the driver profile's (`crate::nvprofile`). `Err`
/// where the library or its driver is not there.
pub(crate) fn interface() -> Result<Query, String> {
    static QUERY: OnceLock<Result<Query, String>> = OnceLock::new();
    QUERY
        .get_or_init(|| {
            use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
            let name: Vec<u16> = "nvapi64.dll\0".encode_utf16().collect();
            // SAFETY: a terminated name.
            let module = unsafe { LoadLibraryW(name.as_ptr()) };
            if module.is_null() {
                return Err("no nvapi64.dll: the card's driver is not NVIDIA's".into());
            }
            // SAFETY: a loaded module and a terminated name.
            let query = unsafe { GetProcAddress(module, c"nvapi_QueryInterface".as_ptr().cast()) }
                .ok_or("nvapi64.dll has no nvapi_QueryInterface")?;
            // SAFETY: the export is of that signature.
            let query: Query = unsafe { std::mem::transmute(query) };
            // SAFETY: as above.
            let initialize = unsafe { query(INITIALIZE) };
            if initialize.is_null() {
                return Err("NVAPI has no NvAPI_Initialize".into());
            }
            // SAFETY: NVAPI's initialisation, which takes nothing.
            let status = unsafe { std::mem::transmute::<*mut c_void, unsafe extern "C" fn() -> i32>(initialize)() };
            if status != 0 {
                return Err(format!("NvAPI_Initialize: status {status}"));
            }
            Ok(query)
        })
        .clone()
}

fn load() -> Result<Api, String> {
    let host = crate::host::host().ok_or("no host device")?;
    let query = interface()?;
    let find = |id: u32, name: &str| {
        // SAFETY: NVAPI's export ([`Query`]).
        let f = unsafe { query(id) };
        if f.is_null() { Err(format!("NVAPI has no {name}")) } else { Ok(f) }
    };
    // SAFETY: each is NVAPI's function of that number, with its signature
    // from NVAPI's header.
    let (set_sleep_mode, sleep, marker) = unsafe {
        (
            std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*mut c_void, *mut SleepMode) -> i32>(find(
                SET_SLEEP_MODE,
                "NvAPI_D3D_SetSleepMode",
            )?),
            std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*mut c_void) -> i32>(find(SLEEP, "NvAPI_D3D_Sleep")?),
            std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*mut c_void, *mut Marker) -> i32>(find(
                SET_LATENCY_MARKER,
                "NvAPI_D3D_SetLatencyMarker",
            )?),
        )
    };
    Ok(Api { device: host.device.as_raw() as usize, set_sleep_mode, sleep, marker })
}

/// The counter the frames' numbers come from (the first is 1).
static LAST: AtomicU64 = AtomicU64::new(0);

fn number() -> u64 {
    LAST.fetch_add(1, Relaxed) + 1
}

/// The frame of the tick being run (only the update thread ticks), and the
/// last one whose heaps flipped.
// Ticks queued before the proxy was created did not sleep through XeLL.
static FIRST_XELL: AtomicU64 = AtomicU64::new(u64::MAX);
static TICK: AtomicU64 = AtomicU64::new(0);
static FLIPPED: AtomicU64 = AtomicU64::new(0);

/// The frame the update thread has built and the render thread has not
/// begun, 0 for none.
static BUILT: AtomicU64 = AtomicU64::new(0);

/// A frame's number, and whether a tick gave it.
type Frame = (u64, bool);

/// Frames whose token item the render thread has posted and the submit
/// thread has not run, oldest first, and the frame the submit thread is in.
#[derive(Default)]
struct Submitting {
    posted: VecDeque<Frame>,
    current: Option<Frame>,
    origin: u64,
}

/// The render thread ends a frame only when the submit thread has made the
/// present before last (one present is in flight), so more posted frames
/// than this are of items that did not come to the origin event.
const POSTED: usize = 4;

fn submitting() -> std::sync::MutexGuard<'static, Submitting> {
    static SUBMITTING: OnceLock<Mutex<Submitting>> = OnceLock::new();
    SUBMITTING.get_or_init(Mutex::default).lock().unwrap_or_else(PoisonError::into_inner)
}

/// Since the last line: sleeps, their microseconds and the longest; presents
/// that carried a tick's number and those that carried their own; built
/// frames the render thread did not begin and posted ones the submit thread
/// did not; calls NVAPI refused.
static SLEEPS: AtomicU64 = AtomicU64::new(0);
static SLEPT_US: AtomicU64 = AtomicU64::new(0);
static LONGEST_US: AtomicU64 = AtomicU64::new(0);
static OF_A_TICK: AtomicU64 = AtomicU64::new(0);
static OF_THEIR_OWN: AtomicU64 = AtomicU64::new(0);
static NOT_BEGUN: AtomicU64 = AtomicU64::new(0);
static NOT_RUN: AtomicU64 = AtomicU64::new(0);
static REFUSED: AtomicU64 = AtomicU64::new(0);

fn mark(api: Backend, frame: u64, kind: Kind) {
    let given = match api {
        Backend::Streamline => crate::streamline::marker(kind as u32, frame),
        // `xell_latency_marker_type_t` has NVIDIA's numbers.
        Backend::Xell => crate::xefg::xell_mark(frame, kind as u32),
        Backend::Nvapi(api) => {
            let mut marker = Marker { version: version::<Marker>(), frame, kind: kind as u32, reserved0: 0, reserved: [0; 56] };
            // SAFETY: the host device and a structure of the version it names.
            unsafe { (api.marker)(api.device as *mut c_void, &mut marker) == 0 }
        }
    };
    if !given {
        REFUSED.fetch_add(1, Relaxed);
    }
}

/// The title's update thread is about to run a game tick: the driver's
/// sleep, then the simulation of a new frame begins.
pub fn tick_begin() {
    crate::overlay::perf::samples::thread(crate::overlay::perf::samples::Role::Game);
    let Some(api) = api() else { return };
    // Numbered first: Streamline's sleep is for the frame about to begin.
    let frame = number();
    {
        let _zone = larp_tracy::zone!("Reflex: the driver's sleep before the game tick");
        let before = Instant::now();
        let slept_ok = match api {
            Backend::Streamline => crate::streamline::reflex_sleep(frame),
            Backend::Xell => crate::xefg::xell_sleep(frame),
            // SAFETY: the host device.
            Backend::Nvapi(api) => unsafe { (api.sleep)(api.device as *mut c_void) == 0 },
        };
        if !slept_ok {
            REFUSED.fetch_add(1, Relaxed);
            if matches!(api, Backend::Xell) {
                // XeLL must accept the sleep before any marker for this ID.
                TICK.store(0, Relaxed);
                BUILT.store(0, Relaxed);
                return;
            }
        } else if matches!(api, Backend::Xell) {
            FIRST_XELL.fetch_min(frame, Relaxed);
        }
        let slept = before.elapsed().as_micros() as u64;
        SLEEPS.fetch_add(1, Relaxed);
        SLEPT_US.fetch_add(slept, Relaxed);
        LONGEST_US.fetch_max(slept, Relaxed);
    }
    TICK.store(frame, Relaxed);
    mark(api, frame, Kind::SimulationStart);
}

/// The game tick [`tick_begin`] opened has returned.
pub fn tick_end() {
    let frame = TICK.swap(0, Relaxed);
    if frame != 0
        && let Some(api) = api()
    {
        if !matches!(api, Backend::Xell) || frame >= FIRST_XELL.load(Relaxed) {
            mark(api, frame, Kind::SimulationEnd);
        }
    }
}

/// The update thread flips the frame heaps: the tick it is in has a frame
/// for the render thread. Outside a tick (the title's start and end) and at
/// a tick's second flip, nothing.
pub fn frame_built() {
    let frame = TICK.load(Relaxed);
    if frame != 0 && FLIPPED.swap(frame, Relaxed) != frame && BUILT.swap(frame, Relaxed) != 0 {
        NOT_BEGUN.fetch_add(1, Relaxed);
    }
}

impl Submitting {
    // A blocking ORIGIN can precede the render thread's post. Match that
    // token exactly. A reused or already consumed token starts no new tick.
    fn attach_tick(&mut self, token: u64, built: u64) -> bool {
        if built == 0 || token != self.origin || !matches!(self.current, Some((_, false))) {
            return false;
        }
        self.current = Some((built, true));
        true
    }
}

/// A zero token will acquire an origin on the submit thread. A frame
/// carrying a token may already have acquired its origin.
pub fn frame_posted(token: u64) {
    crate::overlay::perf::samples::thread(crate::overlay::perf::samples::Role::Render);
    let built = BUILT.swap(0, Relaxed);
    if token != 0 {
        if crate::xefg::live() && built >= FIRST_XELL.load(Relaxed) && submitting().attach_tick(token, built) {
            mark(Backend::Xell, built, Kind::SubmitStart);
        } else if built != 0 {
            NOT_BEGUN.fetch_add(1, Relaxed);
        }
        return;
    }
    if !ACTIVE.load(Relaxed) && !crate::xefg::live() {
        return;
    }
    let frame = if built != 0 { (built, true) } else { (number(), false) };
    let mut submitting = submitting();
    submitting.posted.push_back(frame);
    while submitting.posted.len() > POSTED {
        submitting.posted.pop_front();
        NOT_RUN.fetch_add(1, Relaxed);
    }
}

/// The title's submit thread begins a frame at the origin event: the oldest
/// posted one, or with none posted one of its own.
pub(crate) fn submit_begin(origin: u64) {
    crate::overlay::perf::samples::thread(crate::overlay::perf::samples::Role::Submit);
    let Some(api) = api() else { return };
    let (frame, ticked) = {
        let mut submitting = submitting();
        let frame = submitting.posted.pop_front()
            .filter(|&(id, _)| !matches!(api, Backend::Xell) || id >= FIRST_XELL.load(Relaxed))
            .unwrap_or_else(|| (number(), false));
        submitting.origin = origin;
        submitting.current = Some(frame);
        frame
    };
    // XeLL takes no marker for a frame it did not sleep before.
    if ticked || !matches!(api, Backend::Xell) {
        mark(api, frame, Kind::SubmitStart);
    }
}

const PHASE_IDLE: u8 = 0;
const PHASE_BEGUN: u8 = 1;
const PHASE_SUBMITTED: u8 = 2;
const PHASE_PRESENTING: u8 = 3;
const PHASE_ENDED: u8 = 4;

const BACKEND_NONE: u8 = 0;
const BACKEND_NVAPI: u8 = 1;
const BACKEND_STREAMLINE: u8 = 2;
const BACKEND_XELL: u8 = 3;

/// Phase and claimed backend of the active present's Reflex markers
/// (`PHASE_IDLE..=PHASE_ENDED`), ensuring `SubmitEnd` runs after the present's
/// command list submits, `PresentStart`/`PresentEnd` tightly bracket
/// `IDXGISwapChain::Present`, and a live DLSS-G shutdown or generator switch
/// mid-present still closes all remaining markers on the claimed backend before
/// applying `Mode::Off`.
static PRESENT_PHASE: AtomicU8 = AtomicU8::new(PHASE_IDLE);
static PRESENT_BACKEND: AtomicU8 = AtomicU8::new(BACKEND_NONE);

fn backend_tag(api: Backend) -> u8 {
    match api {
        Backend::Nvapi(_) => BACKEND_NVAPI,
        Backend::Streamline => BACKEND_STREAMLINE,
        Backend::Xell => BACKEND_XELL,
    }
}

fn backend_from_tag(tag: u8) -> Option<Backend> {
    match tag {
        BACKEND_STREAMLINE => crate::streamline::active().then_some(Backend::Streamline),
        BACKEND_NVAPI => API.get()?.as_ref().ok().map(Backend::Nvapi),
        BACKEND_XELL => Some(Backend::Xell),
        _ => None,
    }
}

fn phase_markers(from: u8, to: u8) -> &'static [Kind] {
    match (from, to) {
        (PHASE_BEGUN, PHASE_SUBMITTED) => &[Kind::SubmitEnd],
        (PHASE_BEGUN, PHASE_PRESENTING) => &[Kind::SubmitEnd, Kind::PresentStart],
        (PHASE_BEGUN, PHASE_ENDED) => &[Kind::SubmitEnd, Kind::PresentStart, Kind::PresentEnd],
        (PHASE_SUBMITTED, PHASE_PRESENTING) => &[Kind::PresentStart],
        (PHASE_SUBMITTED, PHASE_ENDED) => &[Kind::PresentStart, Kind::PresentEnd],
        (PHASE_PRESENTING, PHASE_ENDED) => &[Kind::PresentEnd],
        _ => &[],
    }
}

/// Pure state step for present marker progression, independent of live driver
/// state so mid-present mode changes cannot drop markers for an already-claimed
/// frame.
fn step_present_markers(phase: &mut u8, claimed_backend: u8, target: u8) -> (u8, &'static [Kind]) {
    if *phase == PHASE_IDLE || *phase >= target {
        return (BACKEND_NONE, &[]);
    }
    let prev = *phase;
    *phase = target;
    if claimed_backend == BACKEND_NONE || claimed_backend == BACKEND_XELL {
        return (BACKEND_NONE, &[]);
    }
    (claimed_backend, phase_markers(prev, target))
}

fn advance_present_phase(frame: u64, target: u8) {
    if frame == 0 {
        return;
    }
    let mut phase = PRESENT_PHASE.load(Relaxed);
    let claimed = PRESENT_BACKEND.load(Relaxed);
    let (emit_backend, kinds) = step_present_markers(&mut phase, claimed, target);
    PRESENT_PHASE.store(phase, Relaxed);
    if !kinds.is_empty()
        && let Some(api) = backend_from_tag(emit_backend)
    {
        for &kind in kinds {
            mark(api, frame, kind);
        }
    }
}

/// The title presents: claims the frame's Reflex number and backend for the
/// present path (0 without the mode). `SubmitEnd`, `PresentStart` and
/// `PresentEnd` are emitted around the present's command-list submission and
/// `Present` call by [`submit_end`], [`present_starting`], [`present_ending`]
/// and [`present_end`].
pub(crate) fn present_begin() -> u64 {
    let api = if crate::xefg::live() {
        nvapi_off_for_xell();
        Backend::Xell
    } else {
        let _one = GIVING.lock().unwrap_or_else(PoisonError::into_inner);
        let wanted = wanted();
        if GIVEN.load(Relaxed) != wanted {
            give_locked(wanted);
        }
        if !ACTIVE.load(Relaxed) {
            return 0;
        }
        let Some(backend) = (if crate::streamline::active() {
            Some(Backend::Streamline)
        } else {
            API.get().and_then(|r| r.as_ref().ok()).map(Backend::Nvapi)
        }) else {
            return 0;
        };
        PRESENT_CLAIMED.store(true, Release);
        backend
    };
    let (frame, ticked) = submitting().current.take().unwrap_or_else(|| (number(), false));
    let ticked = ticked && (!matches!(api, Backend::Xell) || frame >= FIRST_XELL.load(Relaxed));
    if ticked { &OF_A_TICK } else { &OF_THEIR_OWN }.fetch_add(1, Relaxed);
    PRESENTING_TICKED.store(ticked && matches!(api, Backend::Xell), Relaxed);
    PRESENTING.store(frame, Relaxed);
    PRESENT_BACKEND.store(backend_tag(api), Relaxed);
    PRESENT_PHASE.store(PHASE_BEGUN, Relaxed);
    frame
}

/// The present's command list (the frame's last GPU submission) has been sent
/// to the graphics queue.
pub(crate) fn submit_end() {
    let frame = PRESENTING.load(Relaxed);
    if frame != 0 {
        advance_present_phase(frame, PHASE_SUBMITTED);
    }
}

/// Immediately before `IDXGISwapChain::Present`.
pub(crate) fn present_starting() {
    let frame = PRESENTING.load(Relaxed);
    if frame != 0 {
        advance_present_phase(frame, PHASE_PRESENTING);
    }
}

/// Immediately after `IDXGISwapChain::Present`.
pub(crate) fn present_ending() {
    let frame = PRESENTING.load(Relaxed);
    if frame != 0 {
        advance_present_phase(frame, PHASE_ENDED);
    }
}

/// The present [`present_begin`] opened has returned; closes any markers not
/// yet emitted (e.g. FSR/ANR pacer hand-off or early return) on the claimed
/// backend, clears the active presenting frame, and applies any deferred mode
/// change (such as turning Reflex off after DLSS-G shut down mid-present).
pub(crate) fn present_end(frame: u64) {
    if frame != 0 {
        advance_present_phase(frame, PHASE_ENDED);
    }
    PRESENTING.store(0, Relaxed);
    PRESENTING_TICKED.store(false, Relaxed);
    PRESENT_BACKEND.store(BACKEND_NONE, Relaxed);
    PRESENT_PHASE.store(PHASE_IDLE, Relaxed);
    if PRESENT_CLAIMED.load(Relaxed) {
        let _one = GIVING.lock().unwrap_or_else(PoisonError::into_inner);
        PRESENT_CLAIMED.store(false, Release);
        if !crate::xefg::live() {
            let wanted = wanted();
            if GIVEN.load(Relaxed) != wanted {
                give_locked(wanted);
            }
        }
    }
}

/// The log's line of what was counted since the last, while the mode is on.
pub(crate) fn line() {
    if !ACTIVE.load(Relaxed) && !crate::xefg::live() {
        return;
    }
    let sleeps = SLEEPS.swap(0, Relaxed);
    let slept = SLEPT_US.swap(0, Relaxed);
    tracing::debug!(
        "Reflex since the last line: {} sleeps before a game tick, {:.1} ms on average, the longest {:.1} ms; presents with a tick's frame number {} and with one of their own {}; built frames the render thread did not begin {} and posted ones the submit thread did not {}; calls refused {}",
        sleeps,
        slept as f64 / 1e3 / sleeps.max(1) as f64,
        LONGEST_US.swap(0, Relaxed) as f64 / 1e3,
        OF_A_TICK.swap(0, Relaxed),
        OF_THEIR_OWN.swap(0, Relaxed),
        NOT_BEGUN.swap(0, Relaxed),
        NOT_RUN.swap(0, Relaxed),
        REFUSED.swap(0, Relaxed),
    );
}

#[cfg(test)]
mod tests {
    use super::{
        BACKEND_NONE, BACKEND_STREAMLINE, BACKEND_XELL, Kind, Mode, PHASE_BEGUN, PHASE_ENDED, PHASE_IDLE,
        PHASE_PRESENTING, PHASE_SUBMITTED, phase_markers, should_defer_off, step_present_markers, wanted_effective,
    };

    #[test]
    fn early_origin_only_accepts_its_own_tick_once() {
        let mut s = super::Submitting { origin: 17, current: Some((20, false)), ..Default::default() };
        assert!(!s.attach_tick(16, 19));
        assert!(!s.attach_tick(17, 0));
        assert!(s.attach_tick(17, 19));
        assert!(!s.attach_tick(17, 21));
        assert_eq!(s.current.take(), Some((19, true)));
        assert!(!s.attach_tick(17, 22));
    }

    #[test]
    fn the_mode_is_off_on_another_makers_card() {
        for mode in [Mode::Off, Mode::On, Mode::Boost] {
            assert_eq!(wanted_effective(mode as u8, true, false), mode as u8);
            assert_eq!(wanted_effective(mode as u8, false, false), Mode::Off as u8, "{mode:?}: not tried off NVIDIA");
            assert_eq!(wanted_effective(mode as u8, false, true), Mode::Off as u8, "{mode:?}: not tried off NVIDIA");
        }
    }

    #[test]
    fn dlss_fg_holds_reflex_at_least_on_without_downgrading_boost() {
        assert_eq!(wanted_effective(Mode::Off as u8, true, true), Mode::On as u8);
        assert_eq!(wanted_effective(Mode::On as u8, true, true), Mode::On as u8);
        assert_eq!(wanted_effective(Mode::Boost as u8, true, true), Mode::Boost as u8);
        assert_eq!(wanted_effective(Mode::Off as u8, true, false), Mode::Off as u8);
    }

    #[test]
    fn present_phase_emits_ordered_markers_without_duplicates() {
        let as_u32 = |ks: &[Kind]| ks.iter().map(|&k| k as u32).collect::<Vec<_>>();
        assert_eq!(as_u32(phase_markers(PHASE_BEGUN, PHASE_SUBMITTED)), vec![Kind::SubmitEnd as u32]);
        assert_eq!(as_u32(phase_markers(PHASE_SUBMITTED, PHASE_PRESENTING)), vec![Kind::PresentStart as u32]);
        assert_eq!(as_u32(phase_markers(PHASE_PRESENTING, PHASE_ENDED)), vec![Kind::PresentEnd as u32]);
        // Early return straight from begun closes all three in order.
        assert_eq!(
            as_u32(phase_markers(PHASE_BEGUN, PHASE_ENDED)),
            vec![Kind::SubmitEnd as u32, Kind::PresentStart as u32, Kind::PresentEnd as u32]
        );
        // Idle or already-ended transitions emit nothing.
        assert!(phase_markers(PHASE_IDLE, PHASE_ENDED).is_empty());
        assert!(phase_markers(PHASE_ENDED, PHASE_ENDED).is_empty());
    }

    #[test]
    fn live_dlss_fg_shutdown_and_fsr_handoff_finish_claimed_markers_before_off() {
        let as_u32 = |ks: &[Kind]| ks.iter().map(|&k| k as u32).collect::<Vec<_>>();

        // Case 1: Forced-On (Reflex=Off + DLSS-G on) -> user disables DLSS-G
        // mid-present (wanted_effective drops to Off before copy submit).
        // All three markers still emit on the claimed Streamline backend.
        assert_eq!(wanted_effective(Mode::Off as u8, true, true), Mode::On as u8);
        let claimed = BACKEND_STREAMLINE;
        let mut phase = PHASE_BEGUN;
        assert_eq!(wanted_effective(Mode::Off as u8, true, false), Mode::Off as u8);

        let (b1, m1) = step_present_markers(&mut phase, claimed, PHASE_SUBMITTED);
        assert_eq!((b1, as_u32(m1)), (BACKEND_STREAMLINE, vec![Kind::SubmitEnd as u32]));
        let (b2, m2) = step_present_markers(&mut phase, claimed, PHASE_PRESENTING);
        assert_eq!((b2, as_u32(m2)), (BACKEND_STREAMLINE, vec![Kind::PresentStart as u32]));
        let (b3, m3) = step_present_markers(&mut phase, claimed, PHASE_ENDED);
        assert_eq!((b3, as_u32(m3)), (BACKEND_STREAMLINE, vec![Kind::PresentEnd as u32]));
        // Closing present_end does not duplicate markers.
        let (b4, m4) = step_present_markers(&mut phase, claimed, PHASE_ENDED);
        assert_eq!((b4, as_u32(m4)), (BACKEND_NONE, vec![]));

        // Case 2: Forced-On -> direct switch to FSR/ANR (dlssfg::present
        // returns true, skipping submit_end/present_starting/present_ending).
        // present_end still closes all three markers on Streamline in order.
        let mut phase = PHASE_BEGUN;
        let (b, m) = step_present_markers(&mut phase, BACKEND_STREAMLINE, PHASE_ENDED);
        assert_eq!(
            (b, as_u32(m)),
            (BACKEND_STREAMLINE, vec![Kind::SubmitEnd as u32, Kind::PresentStart as u32, Kind::PresentEnd as u32])
        );

        // XeLL frames emit no Reflex markers through this tracker.
        let mut phase = PHASE_BEGUN;
        let (b, m) = step_present_markers(&mut phase, BACKEND_XELL, PHASE_ENDED);
        assert_eq!((b, as_u32(m)), (BACKEND_NONE, vec![]));

        // Case 3: Intervening update-thread mode request (`tick_begin` /
        // `tick_end`) asks for `Mode::Off` after `streamline_off` clears
        // `SL_EACH` while a claimed present is still open. `should_defer_off`
        // holds the driver at `Mode::On` until `present_end` clears the claim.
        let mut driver_mode = Mode::On as u8;
        let mut present_claimed = true;
        let requested_by_update_thread = wanted_effective(Mode::Off as u8, true, false);
        assert_eq!(requested_by_update_thread, Mode::Off as u8);
        if !should_defer_off(requested_by_update_thread, present_claimed) {
            driver_mode = requested_by_update_thread;
        }
        assert_eq!(driver_mode, Mode::On as u8, "update thread must not disable Reflex mid-present");
        // Upgrading On -> Boost is not deferred.
        assert!(!should_defer_off(Mode::Boost as u8, present_claimed));
        // Once present_end closes markers and clears the claim, Off applies.
        present_claimed = false;
        if !should_defer_off(requested_by_update_thread, present_claimed) {
            driver_mode = requested_by_update_thread;
        }
        assert_eq!(driver_mode, Mode::Off as u8);
    }
}
