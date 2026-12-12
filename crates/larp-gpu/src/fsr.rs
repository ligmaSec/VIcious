//! AMD FSR in place of the title's FidelityFX upscaler: the second answer
//! of [`crate::dlss`], whose four entry points pass a context made for FSR
//! here. The title's descriptions are FidelityFX's public API, the same
//! structures AMD's PC runtime takes ([`crate::ffx`]), so FSR is the title's
//! own calls passed on with what names the console replaced by the host's:
//! the backend description, the command list and the resources.
//!
//! The runtime picks the newest upscaler the card has (FSR 4 on the AMD
//! cards that have it, else FSR 3.1); [`version`] says which.
//! `LARP_FSR_VERSION` names another of those it offers ([`pinned_provider`]).
//!
//! `LARP_FSR_DEBUG=upscaler` has the upscaler draw its debug view over
//! the picture ([`create_flags`], [`dispatch_flags`], [`sharpening`]).
//!
//! FSR 3.1 has five tuning values a program may set on a context
//! (`ffx_upscale.h`, `FfxApiConfigureUpscaleKey`); the title sets none (it
//! does not import `ffxConfigure`). The layer's settings pick a set of them
//! ([`Tuning`]), sent to the context before its next dispatch.
//!
//! AMD's documents ask that every input be readable by a compute shader
//! when the dispatch is recorded, and the output writable
//! (`super-resolution-upscaler.md`, "Input resources"). A title texture's
//! host texture is driven by enhanced barriers alone (`crate::barriers`),
//! and is in the layout the title's barriers leave it in: the state the
//! title states in the description. So each resource is stated as the
//! title states it where that holds the read or unordered access the
//! runtime needs; one stated without (the title's reactive and
//! transparency masks, left as its mask pass wrote them,
//! `gctx_ffx_dispatch_pass_q`) is moved for the
//! dispatch and back by a transition of the title's kind
//! ([`crate::barriers::title_transition`]). Not known, the SDK having no
//! backend source: whether the runtime records barriers of its own on what
//! it is handed.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock};

use windows::core::Interface;

use crate::ffx::{self, Header};
use crate::object::This;

/// `ffxCreateContextDescUpscale`.
#[repr(C)]
#[derive(Clone, Copy)]
struct CreateUpscale {
    header: Header,
    flags: u32,
    max_render: [u32; 2],
    max_upscale: [u32; 2],
    message: Option<Message>,
}

/// `ffxCreateContextDescUpscaleVersion`: the version of the headers the
/// descriptions' layout is from.
#[repr(C)]
struct UpscaleVersion {
    header: Header,
    version: u32,
}

/// `ffxApiMessage`.
type Message = unsafe extern "C" fn(kind: u32, text: *const u16);

/// `ffxDispatchDescUpscale` (its booleans as bytes, as the title writes
/// them).
#[repr(C)]
#[derive(Clone, Copy)]
struct DispatchUpscale {
    header: Header,
    command_list: *mut c_void,
    /// Colour, depth, motion vectors, exposure, reactive, transparency and
    /// composition, output.
    resources: [ffx::Resource; 7],
    jitter: [f32; 2],
    vectors_scale: [f32; 2],
    render: [u32; 2],
    upscale: [u32; 2],
    sharpen: u8,
    sharpness: f32,
    frame_ms: f32,
    pre_exposure: f32,
    reset: u8,
    planes: [f32; 2],
    fov: f32,
    meters: f32,
    flags: u32,
}

const _: () = {
    assert!(std::mem::size_of::<ffx::Resource>() == 0x30);
    assert!(std::mem::size_of::<CreateUpscale>() == 0x30);
    assert!(std::mem::offset_of!(DispatchUpscale, jitter) == 0x168);
    assert!(std::mem::offset_of!(DispatchUpscale, sharpness) == 0x18C);
    assert!(std::mem::offset_of!(DispatchUpscale, reset) == 0x198);
    assert!(std::mem::size_of::<DispatchUpscale>() == 0x1B0);
};

/// `ffxConfigureDescUpscaleKeyValue`: one tuning value of a context, by
/// its key. For the keys here the value is a float the runtime reads
/// through `ptr` during the call (`ffxFsr3UpscalerSetConstant`,
/// `ffx_fsr3upscaler.cpp`: `*(static_cast<float*>(valuePtr))`), not a
/// number put in the pointer's place: it borrows the float.
#[repr(C)]
struct KeyValue<'a> {
    header: Header,
    key: u64,
    number: u64,
    ptr: *const f32,
    value: std::marker::PhantomData<&'a f32>,
}

const _: () = {
    assert!(std::mem::offset_of!(KeyValue, key) == 0x10);
    assert!(std::mem::offset_of!(KeyValue, number) == 0x18);
    assert!(std::mem::offset_of!(KeyValue, ptr) == 0x20);
    assert!(std::mem::size_of::<KeyValue>() == 0x28);
};

/// The description that sets the tuning value of `key` to `value`, which
/// it points at.
fn key_value(key: u64, value: &f32) -> KeyValue<'_> {
    KeyValue {
        header: Header::new(ffx::CONFIGURE_UPSCALE_KEYVALUE),
        key,
        number: 0,
        ptr: value,
        value: std::marker::PhantomData,
    }
}

/// FSR 3.1's tuning, as the layer's settings name it (`fsr3_tuning`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Tuning {
    /// AMD's own values.
    Off = 0,
    /// Steadier fine detail, at some more ghosting.
    Stability = 1,
    /// Fewer trails behind what moves, at some more flicker.
    Motion = 2,
}

impl Tuning {
    fn of(n: u8) -> Tuning {
        match n {
            1 => Tuning::Stability,
            2 => Tuning::Motion,
            _ => Tuning::Off,
        }
    }

    /// Its values, by key (`FfxApiConfigureUpscaleKey`): 0 the velocity
    /// factor (0 to 1), 1 the reactiveness scale and 2 the shading change
    /// scale (0 and up), 3 the accumulation added per frame (0 to 1), 4 the
    /// least disocclusion accumulation (-1 to 1). Off: the defaults the
    /// header states. The other two: OptiScaler's "Stability" and "Motion"
    /// presets. The reactiveness scale scales the reactive mask, so it
    /// changes nothing while the title passes none (it does not by
    /// default).
    const fn values(self) -> [f32; 5] {
        match self {
            Tuning::Off => [1.0, 1.0, 1.0, 0.333, -0.333],
            Tuning::Stability => [0.5, 0.333, 0.5, 0.333, 0.0],
            Tuning::Motion => [1.0, 0.666, 1.0, 0.166, 0.0],
        }
    }
}

/// The tuning asked for ([`Tuning`] as a number).
static TUNING: AtomicU8 = AtomicU8::new(Tuning::Off as u8);

/// Asks for a tuning: 0 off, 1 stability, 2 motion; sent to the title's
/// context before its next dispatch.
pub fn ask_tuning(tuning: u32) {
    TUNING.store(Tuning::of(tuning.min(255) as u8) as u8, Relaxed);
}

/// The tuning asked for.
pub fn tuning() -> Tuning {
    Tuning::of(TUNING.load(Relaxed))
}

/// The tuning keys an upscaler of this version takes, by the header: none
/// but on FSR 3.1, the velocity factor (key 0) from 3.1.1, the other four
/// from 3.1.4. FSR 4 and FSR 2 are sent nothing.
fn tuning_keys(version: Option<(u32, u32, u32)>) -> std::ops::Range<usize> {
    match version {
        Some((3, 1, patch)) if patch >= 4 => 0..5,
        Some((3, 1, patch)) if patch >= 1 => 0..1,
        _ => 0..0,
    }
}

/// The tuning one context was last sent. A context has AMD's values when
/// it is made, and the title makes a new one at every frame reset: this is
/// kept with the context, not for the run, so a new context is sent what
/// is asked again.
struct Tuned(AtomicU8);

impl Tuned {
    /// A new context's: AMD's values.
    fn new() -> Tuned {
        Tuned(AtomicU8::new(Tuning::Off as u8))
    }

    /// What to send the context, of the version it runs, for it to have
    /// the tuning `asked`: each key it takes with its value, or nothing
    /// where it has that tuning already. So off sends AMD's values, and
    /// only to a context sent others before. What is asked is remembered
    /// as sent.
    fn to_send(&self, version: Option<(u32, u32, u32)>, asked: Tuning) -> Vec<(u64, f32)> {
        if Tuning::of(self.0.swap(asked as u8, Relaxed)) == asked {
            return Vec::new();
        }
        let values = asked.values();
        tuning_keys(version).map(|key| (key as u64, values[key])).collect()
    }
}

/// For the settings menu: whether the tuning asked for is in effect, and
/// on which FSR.
pub fn tuning_status() -> String {
    if tuning() == Tuning::Off {
        return "Off.".to_owned();
    }
    if crate::dlss::upscaler() != crate::dlss::FSR {
        return "Not in effect: FSR is not the upscaler.".to_owned();
    }
    let running = RUNNING.lock().unwrap_or_else(|e| e.into_inner()).clone();
    tuning_status_on(running.as_deref())
}

/// [`tuning_status`] while FSR upscales with a tuning asked for: by the
/// version the last context made runs (`None`: none made yet).
fn tuning_status_on(running: Option<&str>) -> String {
    let Some(running) = running else {
        return "Sent when FSR 3.1 makes the title's context.".to_owned();
    };
    match tuning_keys(ffx::version_numbers(running)).len() {
        0 => format!("Not in effect: FSR {running} runs, and only FSR 3.1 takes it."),
        5 => format!("In effect on FSR {running}."),
        _ => format!("FSR {running} takes the velocity factor of it only."),
    }
}

const OUTPUT: usize = 6;
/// The inputs the dispatch cannot do without: colour, depth, motion
/// vectors.
const REQUIRED: [usize; 3] = [0, 1, 2];

/// `FFX_UPSCALE_ENABLE_*` create flags the frame generation is told.
const DISPLAY_RESOLUTION_MV: u32 = 1 << 1;
const MV_JITTERED: u32 = 1 << 2;
const DEPTH_INVERTED: u32 = 1 << 3;
/// `FFX_UPSCALE_ENABLE_DEBUG_VISUALIZATION`: a context that may draw its
/// debug view (it takes more of the card).
const DEBUG_VISUALIZATION: u32 = 1 << 9;
/// `FFX_UPSCALE_FLAG_DRAW_DEBUG_VIEW`: a dispatch that draws it into the
/// output.
const DRAW_DEBUG_VIEW: u32 = 1 << 0;

/// The flags a context is made with: the title's, and the debug view
/// allowed where `LARP_FSR_DEBUG` asks for the upscaler's
/// ([`ffx::debug_marks`]).
fn create_flags(title: u32, debug_view: bool) -> u32 {
    if debug_view { title | DEBUG_VISUALIZATION } else { title }
}

/// The flags of a dispatch: the title's, and the debug view drawn where
/// it was asked for (the context was made for it: [`create_flags`]).
fn dispatch_flags(title: u32, debug_view: bool) -> u32 {
    if debug_view { title | DRAW_DEBUG_VIEW } else { title }
}

/// The sharpening a dispatch asks for (whether, and its strength): the
/// layer's (`asked`, [`crate::sharpen`]; 0 is none). With the debug view
/// drawn, FSR 4.0.2 and newer crash where no sharpening is asked (the view
/// reads the sharpening pass's output), so a strength of 0.01 is asked
/// there, as OptiScaler does; also where the version is not known, since
/// the cost of asking is next to nothing and the cost of not asking is a
/// crash.
fn sharpening(asked: f32, debug_view: bool, version: Option<(u32, u32, u32)>) -> (bool, f32) {
    if asked > 0.0 {
        (true, asked)
    } else if debug_view && version.is_none_or(|v| v >= (4, 0, 2)) {
        (true, 0.01)
    } else {
        (false, asked)
    }
}

/// The runtime's answer, at the first ask.
static PREPARED: OnceLock<Result<String, String>> = OnceLock::new();

/// Makes the runtime ready ([`crate::ffx::prepare`]) and checks that it
/// offers an upscaler on the host device. Ok: the line to print; Err: why
/// FSR is not used.
pub fn prepare() -> Result<String, String> {
    PREPARED
        .get_or_init(|| {
            let line = ffx::prepare()?;
            if ffx::versions(ffx::CREATE_UPSCALE).is_empty() {
                return Err(format!("the FidelityFX runtime offers no upscaler on this device ({line})"));
            }
            Ok(line)
        })
        .clone()
}

/// FSR can answer: [`prepare`] found the runtime and an upscaler.
pub fn ready() -> bool {
    PREPARED.get().is_some_and(Result::is_ok)
}

/// The version the last context made runs, as the runtime names it.
static RUNNING: Mutex<Option<String>> = Mutex::new(None);

/// The FSR version that answers: the one the last context made runs, else
/// the newest the runtime offers (the one it picks).
pub fn version() -> Option<String> {
    let running = RUNNING.lock().unwrap_or_else(|e| e.into_inner()).clone();
    running.or_else(|| if ready() { ffx::versions(ffx::CREATE_UPSCALE).into_iter().next().map(|v| v.1) } else { None })
}

/// `LARP_FSR_VERSION`: the upscaler the title's context is made on in
/// place of the newest, a version (`3.1`, `3.1.6`, `4`: the first offered
/// of it) or a provider's id (`id:<hex>`, as the start-up line gives them:
/// two are named 4.1.2). Read once. `None`: unset or empty.
fn version_asked() -> Option<&'static str> {
    static ASKED: OnceLock<Option<String>> = OnceLock::new();
    ASKED.get_or_init(|| std::env::var("LARP_FSR_VERSION").ok().filter(|v| !v.trim().is_empty())).as_deref()
}

/// The provider [`create`] names to the runtime (`ffxOverrideVersion`) in
/// place of its own pick: what `LARP_FSR_VERSION` names among the
/// upscalers offered ([`ffx::pinned`]). `None`: no pin, or one that names
/// none offered (said once), and the runtime picks the newest.
///
/// It asks the runtime for its list: call it where the context is made,
/// under the same [`ffx::WithoutFp8Emulation`] (the list is asked as the
/// context is made, and that guard is not one to nest).
fn pinned_provider() -> Option<(u64, String)> {
    let asked = version_asked()?;
    static SAID: AtomicBool = AtomicBool::new(false);
    match ffx::pinned(Some(asked), &ffx::versions(ffx::CREATE_UPSCALE)) {
        Ok(pick) => {
            if let Some((id, name)) = &pick
                && !SAID.swap(true, Relaxed)
            {
                tracing::info!(
                    asked,
                    version = %name,
                    id = format_args!("{id:#x}"),
                    "FSR: LARP_FSR_VERSION names the upscaler the title's context is made on (said once)"
                );
            }
            pick
        }
        Err(why) => {
            if !SAID.swap(true, Relaxed) {
                tracing::warn!("FSR: LARP_FSR_VERSION {why}; the runtime picks the newest (said once)");
            }
            None
        }
    }
}

/// The runtime's context. Destroyed when the last share goes: the title's
/// context's, and each host list's that recorded a dispatch of it
/// ([`crate::host::HostList::hold`]), let go once it has run: the runtime
/// releases its resources at once.
struct Runtime {
    /// One caller at a time (`crate::ffx::Api`).
    context: Mutex<ffx::Context>,
    /// The version it runs, in numbers (`None`: not said).
    version: Option<(u32, u32, u32)>,
    /// The tuning it was last sent.
    tuned: Tuned,
}

// SAFETY: the runtime's handle, used under its lock.
unsafe impl Send for Runtime {}
// SAFETY: as above.
unsafe impl Sync for Runtime {}

impl Drop for Runtime {
    fn drop(&mut self) {
        let Some(api) = ffx::api() else { return };
        let context = self.context.get_mut().unwrap_or_else(|e| e.into_inner());
        // SAFETY: a context the runtime made, used by nothing still to run.
        let result = unsafe { (api.destroy)(context, std::ptr::null()) };
        if result != ffx::OK {
            tracing::warn!(result, "FSR: a context could not be destroyed");
        }
        DESTROYED.fetch_add(1, Relaxed);
    }
}

/// The FSR side of a context the title made: the runtime's, if it made one.
pub(crate) struct Context {
    runtime: Option<Arc<Runtime>>,
}

/// Since the start: contexts made and destroyed, and refused.
static CREATED: AtomicU64 = AtomicU64::new(0);
static DESTROYED: AtomicU64 = AtomicU64::new(0);
static REFUSED: AtomicU64 = AtomicU64::new(0);
/// Since the last report: dispatches recorded, failed, and with nothing
/// recorded (no host list, resource or context).
static EVALUATED: AtomicU64 = AtomicU64::new(0);
static FAILED: AtomicU64 = AtomicU64::new(0);
static SKIPPED: AtomicU64 = AtomicU64::new(0);

/// The runtime's messages, the first 50.
unsafe extern "C" fn message(kind: u32, text: *const u16) {
    static SAID: AtomicU64 = AtomicU64::new(0);
    if text.is_null() || SAID.fetch_add(1, Relaxed) >= 50 {
        return;
    }
    let mut len = 0;
    // SAFETY: the runtime passes a terminated string, valid for the call.
    while unsafe { text.add(len).read() } != 0 {
        len += 1;
    }
    // SAFETY: `len` characters, read above.
    let text = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text, len) });
    let kind = if kind == 0 { "error" } else { "warning" };
    tracing::warn!(kind, "FSR: the runtime says: {}", text.trim_end());
}

/// The version description in the chain of the title's creation, if it has
/// one.
fn title_version(desc: *const u8) -> Option<u32> {
    // SAFETY: the title's description, its header first.
    let mut next = unsafe { desc.cast::<Header>().read_unaligned() }.next;
    // (The title chains two: its console backend's and the version.)
    for _ in 0..8 {
        if next.is_null() {
            return None;
        }
        // SAFETY: a description of the title's chain.
        let header = unsafe { next.read_unaligned() };
        if header.kind == ffx::CREATE_UPSCALE_VERSION {
            // SAFETY: `ffxCreateContextDescUpscaleVersion`.
            return Some(unsafe { next.cast::<UpscaleVersion>().read_unaligned() }.version);
        }
        next = header.next;
    }
    None
}

/// The title's `ffxCreateContextDescUpscale` made on the PC runtime: its
/// flags and sizes, its version description, the host device's backend in
/// place of its console's, and a message callback of ours (the title gives
/// none); on the provider `LARP_FSR_VERSION` names, if it names one
/// ([`pinned_provider`]), and on the runtime's own pick if that one is
/// refused. Returns the context and the runtime's result; a refused context
/// has no runtime, and its dispatches record nothing.
pub(crate) fn create(desc: *const u8) -> (Context, u32) {
    let _zone = larp_tracy::zone!("upscaler: FSR context");
    // SAFETY: the title's description of this type.
    let title = unsafe { desc.cast::<CreateUpscale>().read_unaligned() };
    let refused = |why: &str, result: u32| {
        REFUSED.fetch_add(1, Relaxed);
        crate::dlss::missing(crate::dlss::FSR, why);
        tracing::error!(
            result,
            "FSR: the title's upscaler context was not made: {why}; its dispatches record nothing and the output keeps \
             what it had"
        );
        (Context { runtime: None }, if result == ffx::OK { ffx::ERROR } else { result })
    };
    let Some(api) = ffx::api() else { return refused("no FidelityFX runtime", ffx::ERROR) };
    let Some(backend) = ffx::backend() else { return refused("no host device", ffx::ERROR) };
    let version = title_version(desc);
    // The title's flags and sizes, its version, the host device's backend
    // and, where given, the provider to make it on.
    let flags = create_flags(title.flags, ffx::debug_marks().upscaler);
    let make = |pin: Option<u64>| -> (u32, ffx::Context) {
        let mut backend = backend;
        let mut version_desc =
            UpscaleVersion { header: Header::new(ffx::CREATE_UPSCALE_VERSION), version: version.unwrap_or(0) };
        let mut pinned = ffx::OverrideVersion { header: Header::new(ffx::OVERRIDE_VERSION), id: pin.unwrap_or(0) };
        if pin.is_some() {
            version_desc.header.next = &raw mut pinned.header;
        }
        backend.header.next = match (version.is_some(), pin.is_some()) {
            (true, _) => &raw mut version_desc.header,
            (false, true) => &raw mut pinned.header,
            (false, false) => std::ptr::null_mut(),
        };
        let mut create = CreateUpscale {
            header: Header { kind: ffx::CREATE_UPSCALE, next: &raw mut backend.header },
            flags,
            max_render: title.max_render,
            max_upscale: title.max_upscale,
            message: Some(message as Message),
        };
        let mut context: ffx::Context = std::ptr::null_mut();
        // SAFETY: the runtime's call with a chain of our descriptions,
        // alive for the call.
        let result = unsafe { (api.create)(&mut context, &mut create.header, std::ptr::null()) };
        (result, context)
    };
    // (What the context takes of the card is in no pool of the account:
    // the system's figures around its making say it.)
    let memory = |when| {
        if let Some(host) = crate::host::host() {
            host.log_video_memory(when);
        }
    };
    memory("right before the FSR context is made");
    // The runtime may make its pipelines here: the watchdog is fed. The
    // list the pin is picked from is asked under the guard the context is
    // made under, taken once (it does not count overlapping uses).
    let (result, mut context, pin) = {
        let _fed = crate::pipeline::Feeding::new();
        let _int8 = ffx::WithoutFp8Emulation::new();
        let mut pin = pinned_provider();
        let (mut result, mut context) = make(pin.as_ref().map(|p| p.0));
        if let Some((id, name)) = pin.take_if(|_| result != ffx::OK || context.is_null()) {
            tracing::warn!(
                result,
                version = %name,
                id = format_args!("{id:#x}"),
                "FSR: the runtime refused the upscaler LARP_FSR_VERSION names; the context is made on its own pick"
            );
            if !context.is_null() {
                // SAFETY: what the runtime handed back from a failed creation.
                unsafe { (api.destroy)(&mut context, std::ptr::null()) };
            }
            (result, context) = make(None);
        }
        if result != ffx::OK && !context.is_null() {
            // SAFETY: release a partial context while still inside the creation guard.
            unsafe { (api.destroy)(&mut context, std::ptr::null()) };
        }
        (result, context, pin)
    };
    memory("right after the FSR context is made");
    if result != ffx::OK || context.is_null() {
        return refused("the runtime refused it", result);
    }
    CREATED.fetch_add(1, Relaxed);
    let running = ffx::provider_id(&mut context);
    if let (Some((asked, name)), Some((runs, _))) = (&pin, &running)
        && asked != runs
    {
        tracing::warn!(
            asked = format_args!("{name} (id {asked:#x})"),
            "FSR: the context does not run the upscaler LARP_FSR_VERSION names (see the next line)"
        );
    }
    tracing::info!(
        flags = format_args!("{flags:#x}"),
        max_render = format_args!("{}x{}", title.max_render[0], title.max_render[1]),
        max_upscale = format_args!("{}x{}", title.max_upscale[0], title.max_upscale[1]),
        headers = version.map_or("none".to_owned(), |v| format!("{}.{}.{}", v >> 22, (v >> 12) & 0x3FF, v & 0xFFF)),
        runs = running.as_ref().map_or("?", |(_, name)| name.as_str()),
        id = running.as_ref().map_or("?".to_owned(), |(id, _)| format!("{id:#x}")),
        "FSR: the title's upscaler context made"
    );
    let running = running.map(|(_, name)| name);
    let version = running.as_deref().and_then(ffx::version_numbers);
    *RUNNING.lock().unwrap_or_else(|e| e.into_inner()) = running;
    (Context { runtime: Some(Arc::new(Runtime { context: Mutex::new(context), version, tuned: Tuned::new() })) }, ffx::OK)
}

/// `ffxQuery` on an FSR context: the jitter phase count, jitter offset and
/// memory queries passed to the runtime on its context, with no chain (each
/// is a header, plain values and out pointers into the title's memory).
/// None: not passed (no runtime context, or another query), for
/// [`crate::dlss::query`] to answer.
pub(crate) fn query(ctx: &Context, desc: *mut u8) -> Option<u32> {
    let runtime = ctx.runtime.as_ref()?;
    let api = ffx::api()?;
    // SAFETY: the title's description, its header first.
    let kind = unsafe { desc.cast::<Header>().read_unaligned() }.kind;
    let size = match kind {
        ffx::QUERY_UPSCALE_JITTER_PHASE_COUNT => 0x20,
        ffx::QUERY_UPSCALE_JITTER_OFFSET => 0x28,
        ffx::QUERY_UPSCALE_GPU_MEMORY => 0x18,
        _ => return None,
    };
    let mut copy = [0u64; 5];
    // SAFETY: the title's description of `size` bytes, into ours of 40.
    unsafe { std::ptr::copy_nonoverlapping(desc.cast_const(), copy.as_mut_ptr().cast::<u8>(), size) };
    copy[1] = 0;
    let mut context = runtime.context.lock().unwrap_or_else(|e| e.into_inner());
    // SAFETY: the runtime's context and a description of the type it names.
    Some(unsafe { (api.query)(&mut *context, copy.as_mut_ptr().cast()) })
}

/// `FfxApiResourceState` bits as the legacy D3D12 states the runtime's
/// barriers give them (`ffxGetDX12StateFromResourceState`).
pub(crate) fn legacy_state(state: u32) -> u32 {
    const MAP: [(u32, u32); 9] = [
        (ffx::STATE_UNORDERED_ACCESS, 0x8),
        (ffx::STATE_COMPUTE_READ, 0x40),
        (1 << 3, 0x80),   // pixel read
        (1 << 4, 0x800),  // copy source
        (1 << 5, 0x400),  // copy destination
        (1 << 6, 0x200),  // indirect argument
        (1 << 8, 0x4),    // render target
        (1 << 9, 0x10),   // depth attachment
        (1 << 0, 0),      // common
    ];
    MAP.iter().filter(|(bit, _)| state & bit != 0).fold(0, |s, (_, legacy)| s | legacy)
}

fn once_failed(what: &str, result: u32) {
    FAILED.fetch_add(1, Relaxed);
    static SAID: AtomicBool = AtomicBool::new(false);
    if !SAID.swap(true, Relaxed) {
        tracing::error!(
            what,
            result,
            "FSR: a call failed; the title's upscaled picture is not written (said once; counted)"
        );
    }
}

/// `ffxDispatch` on an FSR context: the title's description recorded by the
/// runtime into the title's host list where the dispatch stands, with the
/// host list and host resources in place of the title's (each described as
/// the host texture is, the runtime's views being made of it), and the
/// layer's sharpening ([`crate::sharpen`]; the title asks none).
pub(crate) fn dispatch(ctx: &Context, ctx_flags: u32, desc: *const u8, title_list: This) -> u32 {
    let _zone = larp_tracy::zone!("upscaler: FSR dispatch");
    // SAFETY: the title's description of this type.
    let title = unsafe { desc.cast::<DispatchUpscale>().read_unaligned() };
    let Some(api) = ffx::api() else { return ffx::ERROR };
    let Some(runtime) = ctx.runtime.clone() else {
        SKIPPED.fetch_add(1, Relaxed);
        return ffx::ERROR;
    };
    let mut code = ffx::ERROR;
    let mut ran = false;
    crate::list::with_state(title_list, |list, state| {
        ran = true;
        let named = title.resources.map(|r| r.resource as This);
        // Each resource stated as the title states it, where that holds
        // the runtime's use; else moved for the dispatch (module comment).
        let needs = |i: usize| if i == OUTPUT { ffx::STATE_UNORDERED_ACCESS } else { ffx::STATE_COMPUTE_READ };
        let moved: Vec<(usize, u32, u32)> = (0..7)
            .filter(|&i| !named[i].is_null() && crate::resource::host_side(named[i]).is_some())
            .filter(|&i| title.resources[i].state & needs(i) == 0)
            .map(|i| (i, legacy_state(title.resources[i].state), legacy_state(needs(i))))
            .collect();
        for &(i, from, to) in &moved {
            crate::barriers::title_transition(list, named[i] as usize, u32::MAX, from, to);
        }
        let host: Vec<_> = (0..7)
            .map(|i| match i {
                OUTPUT => crate::dlss::output_resource(list, named[i]),
                _ => crate::dlss::input_resource(list, named[i]),
            })
            .collect();
        let missing: Vec<usize> = REQUIRED.into_iter().chain([OUTPUT]).filter(|&i| host[i].is_none()).collect();
        let mut result = None;
        if missing.is_empty() {
            let mut d = title;
            d.header.next = std::ptr::null_mut();
            d.command_list = list.list.as_raw();
            for (i, resource) in d.resources.iter_mut().enumerate() {
                let stated = if moved.iter().any(|m| m.0 == i) { needs(i) } else { title.resources[i].state };
                *resource = match &host[i] {
                    Some(h) => ffx::resource(h, stated),
                    None => ffx::Resource::NONE,
                };
            }
            let debug_view = ffx::debug_marks().upscaler;
            d.flags = dispatch_flags(title.flags, debug_view);
            let (sharpen, sharpness) = sharpening(crate::sharpen::strength(), debug_view, runtime.version);
            d.sharpen = u8::from(sharpen);
            d.sharpness = sharpness;
            let mut context = runtime.context.lock().unwrap_or_else(|e| e.into_inner());
            // The tuning asked for, where this context does not have it
            // yet (FSR 3.1 alone takes any).
            for (key, value) in runtime.tuned.to_send(runtime.version, tuning()) {
                let set = key_value(key, &value);
                // SAFETY: the runtime's context, and a description that
                // lives, with the float it points at, until the call
                // returns.
                let result = unsafe { (api.configure)(&mut *context, &set.header) };
                static SAID: AtomicBool = AtomicBool::new(false);
                if result != ffx::OK && !SAID.swap(true, Relaxed) {
                    tracing::warn!(key, value, result, "FSR: the runtime refused a tuning value (said once)");
                }
            }
            // The runtime makes its pipelines at the first dispatch: the
            // watchdog is fed.
            let _fed = crate::pipeline::Feeding::new();
            crate::cardzones::own(list, "layer: FSR upscaling");
            // SAFETY: the runtime's context, an open host list and live
            // host resources.
            result = Some(unsafe { (api.dispatch)(&mut *context, &d.header) });
            crate::cardzones::own(list, "layer: after upscaling");
        } else {
            SKIPPED.fetch_add(1, Relaxed);
            static SAID: AtomicBool = AtomicBool::new(false);
            if !SAID.swap(true, Relaxed) {
                tracing::warn!(
                    missing = ?missing,
                    "FSR: a dispatch recorded nothing; a resource the title named (by its place: colour 0, depth 1, \
                     motion vectors 2, output 6) has no host copy, and the output keeps what it had (said once; counted)"
                );
            }
        }
        if let Some(result) = result {
            // The runtime left the list in a state of its own.
            state.after_foreign(list);
            // The list's run needs the context: destroyed only after it.
            list.hold(Box::new(runtime.clone()));
            if result != ffx::OK {
                once_failed("dispatching", result);
            } else {
                EVALUATED.fetch_add(1, Relaxed);
                code = ffx::OK;
                // The frame's depth, motion vectors and camera, for the frame
                // generated at its present.
                crate::dlssfg::dispatched(
                    list,
                    title_list,
                    &crate::dlssfg::Dispatched {
                        depth: named[1],
                        vectors: named[2],
                        render: title.render,
                        upscale: title.upscale,
                        vectors_scale: title.vectors_scale,
                        jitter: title.jitter,
                        reset: title.reset != 0,
                        planes: title.planes,
                        fov: title.fov,
                        depth_inverted: ctx_flags & DEPTH_INVERTED != 0,
                        vectors_jittered: ctx_flags & MV_JITTERED != 0,
                        vectors_at_output: ctx_flags & DISPLAY_RESOLUTION_MV != 0,
                    },
                );
            }
        }
        // Keep the readable depth and motion layouts through the FG copies.
        for &(i, from, to) in &moved {
            crate::barriers::title_transition(list, named[i] as usize, u32::MAX, to, from);
        }
    });
    if !ran {
        SKIPPED.fetch_add(1, Relaxed);
    }
    code
}

/// The FSR part of the upscaler's report line (diagnostics builds).
#[cfg(feature = "diagnostics")]
pub(crate) fn report(frames: f64) -> String {
    let per = |v: &AtomicU64| v.swap(0, Relaxed) as f64 / frames;
    format!(
        "FSR {:.2} dispatched, {:.2} failed, {:.2} with nothing recorded (no host list, resource or context); since \
         the start {} contexts made, {} destroyed, {} refused",
        per(&EVALUATED),
        per(&FAILED),
        per(&SKIPPED),
        CREATED.load(Relaxed),
        DESTROYED.load(Relaxed),
        REFUSED.load(Relaxed),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const FSR316: Option<(u32, u32, u32)> = Some((3, 1, 6));

    #[test]
    fn the_debug_view_is_a_create_flag_and_a_dispatch_flag() {
        // Not asked: the title's flags as they are (0x29 at creation).
        assert_eq!(create_flags(0x29, false), 0x29);
        assert_eq!(dispatch_flags(0, false), 0);
        assert_eq!(dispatch_flags(0x6, false), 0x6);
        // Asked: `FFX_UPSCALE_ENABLE_DEBUG_VISUALIZATION` (1 << 9) on the
        // context and `FFX_UPSCALE_FLAG_DRAW_DEBUG_VIEW` (1 << 0) on each
        // dispatch, the title's kept.
        assert_eq!(create_flags(0x29, true), 0x229);
        assert_eq!(create_flags(0, true), 0x200);
        assert_eq!(dispatch_flags(0, true), 0x1);
        assert_eq!(dispatch_flags(0x6, true), 0x7);
        // Only the word for the upscaler asks for it.
        assert!(ffx::DebugMarks::parse("upscaler").0.upscaler);
        assert!(!ffx::DebugMarks::parse("tear,reset,view,pacing").0.upscaler);
    }

    #[test]
    fn the_debug_view_forces_a_little_sharpening_on_fsr_4_0_2_and_newer() {
        // No debug view: the layer's sharpening as it is, on any version.
        for version in [Some((4, 1, 2)), Some((4, 0, 2)), FSR316, None] {
            assert_eq!(sharpening(0.0, false, version), (false, 0.0), "{version:?}");
            assert_eq!(sharpening(0.4, false, version), (true, 0.4), "{version:?}");
        }
        // The view on, no sharpening asked: 0.01 from FSR 4.0.2 on.
        for version in [(4, 0, 2), (4, 0, 3), (4, 1, 0), (4, 1, 2), (5, 0, 0)] {
            assert_eq!(sharpening(0.0, true, Some(version)), (true, 0.01), "{version:?}");
        }
        // Older ones draw it without: nothing is forced.
        for version in [(4, 0, 1), (4, 0, 0), (3, 1, 6), (3, 1, 0), (2, 3, 4)] {
            assert_eq!(sharpening(0.0, true, Some(version)), (false, 0.0), "{version:?}");
        }
        // A version the runtime did not say is treated as one that needs it.
        assert_eq!(sharpening(0.0, true, None), (true, 0.01));
        // Sharpening already asked is left as asked.
        assert_eq!(sharpening(0.4, true, Some((4, 1, 2))), (true, 0.4));
        assert_eq!(sharpening(1.0, true, FSR316), (true, 1.0));
    }

    #[test]
    fn a_tuning_value_is_a_float_the_description_points_at() {
        let value = 0.5f32;
        let set = key_value(3, &value);
        assert_eq!(set.header.kind, 0x0001_0007);
        assert!(set.header.next.is_null());
        assert_eq!(set.key, 3);
        assert_eq!(set.number, 0);
        // The runtime reads the float through the pointer
        // (`*(static_cast<float*>(valuePtr))`): the pointer is the float's
        // address, not its bits.
        assert_eq!(set.ptr, std::ptr::from_ref(&value));
        assert_ne!(set.ptr as usize, value.to_bits() as usize);
        // SAFETY: the pointer the description holds, to a live float.
        assert_eq!(unsafe { set.ptr.read() }, 0.5);
        // As the runtime sees it: a pointer at +0x20 of the description.
        let raw = std::ptr::from_ref(&set).cast::<u8>();
        // SAFETY: the description's own bytes, and the float it points at.
        let through = unsafe { raw.add(0x20).cast::<*const f32>().read().read() };
        assert_eq!(through.to_bits(), 0.5f32.to_bits());
        // Every value of every preset comes back through its description.
        // (A context sent another set before: one sent the same gets
        // nothing, and no value would be read.)
        for tuning in [Tuning::Off, Tuning::Stability, Tuning::Motion] {
            let before = if tuning == Tuning::Off { Tuning::Stability } else { Tuning::Off };
            let sent = Tuned(AtomicU8::new(before as u8)).to_send(FSR316, tuning);
            assert_eq!(sent.len(), 5, "{tuning:?}");
            for (key, value) in sent {
                let set = key_value(key, &value);
                // SAFETY: as above.
                assert_eq!(unsafe { set.ptr.read() }, tuning.values()[key as usize], "{tuning:?} key {key}");
            }
        }
    }

    #[test]
    fn the_presets_are_optiscalers_and_off_is_amds_defaults() {
        assert_eq!(Tuning::Off.values(), [1.0, 1.0, 1.0, 0.333, -0.333]);
        assert_eq!(Tuning::Stability.values(), [0.5, 0.333, 0.5, 0.333, 0.0]);
        assert_eq!(Tuning::Motion.values(), [1.0, 0.666, 1.0, 0.166, 0.0]);
        // Inside the ranges the header states, so the runtime clamps none.
        for tuning in [Tuning::Off, Tuning::Stability, Tuning::Motion] {
            let v = tuning.values();
            assert!((0.0..=1.0).contains(&v[0]) && v[1] >= 0.0 && v[2] >= 0.0, "{tuning:?}");
            assert!((0.0..=1.0).contains(&v[3]) && (-1.0..=1.0).contains(&v[4]), "{tuning:?}");
        }
        assert_eq!(Tuning::of(0), Tuning::Off);
        assert_eq!(Tuning::of(1), Tuning::Stability);
        assert_eq!(Tuning::of(2), Tuning::Motion);
        assert_eq!(Tuning::of(3), Tuning::Off);
    }

    #[test]
    fn each_context_is_sent_the_tuning_asked_once() {
        let keyed = |values: [f32; 5]| -> Vec<(u64, f32)> { (0..5).map(|k| (k as u64, values[k])).collect() };
        // A new context has AMD's values: off sends it nothing.
        let first = Tuned::new();
        assert_eq!(first.to_send(FSR316, Tuning::Off), []);
        // A preset is sent once, then not again while it stays.
        assert_eq!(first.to_send(FSR316, Tuning::Stability), keyed(Tuning::Stability.values()));
        assert_eq!(first.to_send(FSR316, Tuning::Stability), []);
        assert_eq!(first.to_send(FSR316, Tuning::Motion), keyed(Tuning::Motion.values()));
        // Off sends AMD's values to a context sent others before.
        assert_eq!(first.to_send(FSR316, Tuning::Off), keyed(Tuning::Off.values()));
        assert_eq!(first.to_send(FSR316, Tuning::Off), []);
        // The title's frame reset makes a new context: it is sent the
        // preset again, though the last one had it.
        assert_eq!(first.to_send(FSR316, Tuning::Stability).len(), 5);
        let second = Tuned::new();
        assert_eq!(second.to_send(FSR316, Tuning::Stability), keyed(Tuning::Stability.values()));
        assert_eq!(second.to_send(FSR316, Tuning::Stability), []);
        assert_eq!(first.to_send(FSR316, Tuning::Stability), []);
    }

    #[test]
    fn only_fsr_3_1_is_sent_tuning_and_only_the_keys_it_has() {
        let sent = |version| Tuned::new().to_send(version, Tuning::Stability);
        assert_eq!(sent(Some((3, 1, 6))).len(), 5);
        assert_eq!(sent(Some((3, 1, 4))).len(), 5);
        // The velocity factor alone, from 3.1.1.
        for patch in 1..4 {
            assert_eq!(sent(Some((3, 1, patch))), [(0, 0.5)], "3.1.{patch}");
        }
        // Nothing on 3.1.0, FSR 4, FSR 2, or a version not said.
        for version in [Some((3, 1, 0)), Some((4, 1, 2)), Some((4, 0, 2)), Some((2, 3, 4)), Some((3, 0, 6)), Some((3, 2, 0)), None] {
            assert_eq!(sent(version), [], "{version:?}");
        }
    }

    #[test]
    fn the_status_says_whether_the_tuning_is_in_effect_and_which_fsr_runs() {
        assert_eq!(tuning_status_on(Some("3.1.6")), "In effect on FSR 3.1.6.");
        assert_eq!(tuning_status_on(Some("4.1.2")), "Not in effect: FSR 4.1.2 runs, and only FSR 3.1 takes it.");
        assert_eq!(tuning_status_on(Some("2.3.4")), "Not in effect: FSR 2.3.4 runs, and only FSR 3.1 takes it.");
        assert_eq!(tuning_status_on(Some("3.1.2")), "FSR 3.1.2 takes the velocity factor of it only.");
        assert_eq!(tuning_status_on(None), "Sent when FSR 3.1 makes the title's context.");
    }
}
