//! Apex Neural Rendering's frame generation (ANR FG), through the provider's
//! own NGX-compatible D3D12 exports: the third of [`crate::dlssfg`]'s
//! generators.
//!
//! The provider is user-installed and never fetched or bundled: the
//! `Apex Neural Rendering FG/dlssg` folder of the official FG-V.B20 add-on
//! (`anr-fg-V.B20-addon.zip`, SHA-256
//! `750885d982b0e58e815004da698999f3b85f20c84a28c33cc15ae54e555f70ae`),
//! copied whole and unchanged to the folder `LARP_ANR_PATH` names, else
//! `anr\dlssg` beside the program. The provider keeps its own name,
//! `nvngx_dlssg.dll`; its settings (`nr_fg.ini`), model packs and logs
//! (`nr_fg-*.log`) are beside it, where it looks for them itself.
//!
//! The DLL is loaded from that one folder by its full path, with
//! `LoadLibraryExW` limited to its own folder and System32 (no current
//! folder, no `PATH`). Nothing of NVIDIA's NGX core is used: the
//! provider's exports are bound by name from that module ([`prepare`]), and
//! the parameter map it reads and writes is ours ([`MsvcParams`]), laid
//! out as MSVC lays out a `NVSDK_NGX_Parameter`. Because the provider has
//! the name of NVIDIA's DLSS-G model, [`crate::dlssfg`] does not offer it
//! in a run that has Streamline set up, which loads NVIDIA's.
//!
//! The provider's calls are not thread-safe: every call, and every touch of
//! a map it holds, goes under one lock of this module ([`LOCK`]), distinct
//! from the NGX core's ([`crate::dlss::lock`]).

use std::collections::HashMap;
use std::ffi::{CStr, c_char, c_void};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};

use windows::Win32::Graphics::Direct3D12::{ID3D12Device, ID3D12GraphicsCommandList, ID3D12Resource};
use windows::core::Interface;

use crate::dlss::Params;

/// The provider's file name in its folder: the add-on's own.
pub(crate) const PROVIDER_FILE: &str = "nvngx_dlssg.dll";

/// `NVSDK_NGX_Result_Success`, which a getter of our map answers.
const NGX_SUCCESS: u32 = 0x1;

/// `NVSDK_NGX_Result_Fail`, which our map answers for a value it cannot give.
const NGX_FAIL: u32 = 0xBAD0_0000;

/// `NVSDK_NGX_Version_API`.
const NGX_VERSION_API: u32 = 0x15;

/// `NVSDK_NGX_Feature_FrameGeneration`.
const NGX_FEATURE_FRAME_GENERATION: i32 = 11;

/// The application ID Apex's own replay host gives a provider: a project ID
/// needs NVIDIA's updater, which a Wine prefix does not have.
const APP_ID: u64 = 1;

/// The most generated frames one real frame may carry (a 6x rate), the most
/// the provider's `DLSSG.MultiFrameCountMax` is taken at.
const MOST_GENERATED: u32 = 5;

/// `NVSDK_NGX_SUCCEED`.
fn succeeded(result: u32) -> bool {
    result & 0xFFF0_0000 != 0xBAD0_0000
}

// The provider's exports (`nvsdk_ngx.h`; `__cdecl`, the Win64 convention).
type InitExt = unsafe extern "C" fn(u64, *const u16, *mut c_void, u32, *const c_void) -> u32;
type PopulateParameters = unsafe extern "C" fn(*mut Params) -> u32;
type CreateFeature = unsafe extern "C" fn(*mut c_void, i32, *mut Params, *mut *mut c_void) -> u32;
type EvaluateFeature = unsafe extern "C" fn(*mut c_void, *const c_void, *const Params, *const c_void) -> u32;
type ReleaseFeature = unsafe extern "C" fn(*mut c_void) -> u32;

/// The folder the provider is in: `folder` (`LARP_ANR_PATH`, a Windows
/// path) where it is set, else `anr\dlssg` beside the program `exe`.
fn provider_folder(folder: Option<&str>, exe: &Path) -> Result<PathBuf, String> {
    match folder.map(str::trim).filter(|f| !f.is_empty()) {
        Some(folder) => {
            let folder = PathBuf::from(folder.trim_end_matches(['\\', '/']));
            if !folder.is_absolute() {
                return Err(format!("LARP_ANR_PATH={} is not a full path", folder.display()));
            }
            Ok(folder)
        }
        None => exe
            .parent()
            .map(|dir| dir.join("anr").join("dlssg"))
            .ok_or_else(|| "the program has no folder".to_owned()),
    }
}

/// Where the provider must be: its file in [`provider_folder`]. Err: why it
/// is not there, with where to get it.
pub(crate) fn provider_path() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| format!("the program's folder is not known ({e})"))?;
    let folder = provider_folder(std::env::var("LARP_ANR_PATH").ok().as_deref(), &exe)?;
    let path = folder.join(PROVIDER_FILE);
    if !path.is_file() {
        return Err(format!(
            "no ANR provider at {}: copy the dlssg folder of Apex's anr-fg-V.B20-addon.zip \
             (github.com/apex-compute/ANR, release FG-V.B20) there unchanged",
            path.display()
        ));
    }
    Ok(path)
}

/// The loaded provider and what its DLL exports.
struct Provider {
    /// Kept for the process's lifetime: an initialised provider is never
    /// unloaded.
    _library: Library,
    create: CreateFeature,
    evaluate: EvaluateFeature,
    release: ReleaseFeature,
    populate: Option<PopulateParameters>,
    /// The generated frames one real frame may carry ([`cap`]).
    cap: u32,
}

/// A module `LoadLibraryExW` loaded, freed when this drops.
struct Library(windows_sys::Win32::Foundation::HMODULE);

impl Drop for Library {
    fn drop(&mut self) {
        // SAFETY: this owns the reference `LoadLibraryExW` took.
        unsafe { windows_sys::Win32::Foundation::FreeLibrary(self.0) };
    }
}

// SAFETY: a module handle and function pointers into it, which stay valid
// while it is loaded (an initialised one for the rest of the process).
unsafe impl Send for Library {}
// SAFETY: as above.
unsafe impl Sync for Library {}
// SAFETY: as above; calls into the provider go under [`LOCK`].
unsafe impl Send for Provider {}
// SAFETY: as above.
unsafe impl Sync for Provider {}

static PROVIDER: OnceLock<Result<Provider, String>> = OnceLock::new();

/// [`Provider::cap`] once [`prepare`] succeeded; 0 before.
static CAP: AtomicU32 = AtomicU32::new(0);

/// Every call into the provider, and every touch of a map it holds.
static LOCK: Mutex<()> = Mutex::new(());

fn lock() -> MutexGuard<'static, ()> {
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Loads and initialises the provider on the host's `device` (once a run:
/// a failure is answered again to every caller) and returns the generated
/// frames one real frame may carry. No file is read after the first call.
pub(crate) fn prepare(device: &ID3D12Device) -> Result<u32, String> {
    match PROVIDER.get_or_init(|| load(device)) {
        Ok(provider) => {
            CAP.store(provider.cap, Ordering::Release);
            Ok(provider.cap)
        }
        Err(why) => Err(why.clone()),
    }
}

/// The cap [`prepare`] found; None before it succeeded.
pub(crate) fn max_generated() -> Option<u32> {
    match CAP.load(Ordering::Acquire) {
        0 => None,
        cap => Some(cap),
    }
}

fn prepared() -> Result<&'static Provider, String> {
    match PROVIDER.get() {
        Some(Ok(provider)) => Ok(provider),
        Some(Err(why)) => Err(why.clone()),
        None => Err("the ANR provider was not prepared".to_owned()),
    }
}

fn load(device: &ID3D12Device) -> Result<Provider, String> {
    let path = provider_path()?;
    let at = |why: String| format!("{}: {why}", path.display());
    let _held = lock();
    let library = Library(load_module(&path).map_err(at)?);
    let module = library.0;
    let init = export::<InitExt>(module, c"NVSDK_NGX_D3D12_Init_Ext").map_err(at)?;
    let create = export::<CreateFeature>(module, c"NVSDK_NGX_D3D12_CreateFeature").map_err(at)?;
    let evaluate = export::<EvaluateFeature>(module, c"NVSDK_NGX_D3D12_EvaluateFeature").map_err(at)?;
    let release = export::<ReleaseFeature>(module, c"NVSDK_NGX_D3D12_ReleaseFeature").map_err(at)?;
    // Optional: without it the provider is given the creation values alone
    // and taken to make one frame to each real one.
    let populate = export::<PopulateParameters>(module, c"NVSDK_NGX_D3D12_PopulateParameters_Impl").ok();
    let temp = wide(&std::env::temp_dir());
    // SAFETY: the provider's export of this signature; the device is the
    // host's live one and the path lives for the call. No feature info, as
    // Apex's replay host gives a provider.
    let result = unsafe { init(APP_ID, temp.as_ptr(), device.as_raw(), NGX_VERSION_API, std::ptr::null()) };
    if !succeeded(result) {
        // The provider was entered: what it set up in the process is not
        // undone by unloading it.
        std::mem::forget(library);
        return Err(at(format!("Init_Ext failed ({result:#x})")));
    }
    let cap = cap(populate.and_then(|populate| {
        let map = MsvcParams::new();
        // SAFETY: the provider's export and a live map of ours; under the lock.
        succeeded(unsafe { populate(map.raw()) }).then(|| map.number(c"DLSSG.MultiFrameCountMax")).flatten()
    }));
    tracing::info!(
        provider = %path.display(),
        most_generated = cap,
        populate = populate.is_some(),
        "ANR frame generation: provider loaded and initialised"
    );
    Ok(Provider { _library: library, create, evaluate, release, populate, cap })
}

/// The frames ANR generates to one real frame at most, from the count the
/// provider reports: none, zero or a failure is one; more than
/// [`MOST_GENERATED`] is that.
fn cap(reported: Option<f64>) -> u32 {
    match reported {
        Some(n) if n.is_finite() && n >= 1.0 => (n.min(f64::from(MOST_GENERATED))) as u32,
        _ => 1,
    }
}

fn load_module(path: &Path) -> Result<windows_sys::Win32::Foundation::HMODULE, String> {
    use windows_sys::Win32::System::LibraryLoader::{
        LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
    };
    let file = wide(path);
    // SAFETY: a terminated full path. What it imports is looked for in its
    // own folder and System32 only.
    let module = unsafe {
        LoadLibraryExW(file.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32)
    };
    if module.is_null() {
        return Err(format!("did not load ({})", std::io::Error::last_os_error()));
    }
    Ok(module)
}

/// The export `name` of `module`, as `T`, the header's signature for it.
fn export<T: Copy>(module: windows_sys::Win32::Foundation::HMODULE, name: &CStr) -> Result<T, String> {
    use windows_sys::Win32::System::LibraryLoader::GetProcAddress;
    // SAFETY: a loaded module and a terminated name.
    let found = unsafe { GetProcAddress(module, name.as_ptr().cast()) }
        .ok_or_else(|| format!("it has no {}", name.to_string_lossy()))?;
    debug_assert_eq!(std::mem::size_of::<T>(), std::mem::size_of_val(&found));
    // SAFETY: a function pointer; the export of that name has signature `T`.
    Ok(unsafe { std::mem::transmute_copy::<_, T>(&found) })
}

fn wide(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str().encode_wide().chain(Some(0)).collect()
}

/// The provider's feature: the map its calls go through, its handle, and
/// the picture it writes the real frame to.
pub(crate) struct Feature {
    /// Boxed, so its address holds while the provider has it.
    map: Box<MsvcParams>,
    handle: *mut c_void,
    provider: &'static Provider,
    real: ID3D12Resource,
    picture: (u32, u32, i32),
}

// SAFETY: the map is touched and the provider called only under [`LOCK`];
// the handle is the provider's and the resource is free-threaded. A feature
// may be let go on the pacer's thread.
unsafe impl Send for Feature {}
// SAFETY: as above.
unsafe impl Sync for Feature {}

impl Feature {
    /// Makes the provider's feature on the open `list` for pictures of
    /// `picture` (width, height and `DXGI_FORMAT`) from inputs of `render`,
    /// with HDR colours when `hdr`; `real` takes the real frame where the
    /// provider writes it. Err: the list may hold commands of the failed
    /// creation, and must not run.
    pub(crate) fn make(
        list: &ID3D12GraphicsCommandList,
        picture: (u32, u32, i32),
        render: [u32; 2],
        hdr: bool,
        real: ID3D12Resource,
    ) -> Result<Self, String> {
        let provider = prepared()?;
        let _held = lock();
        let map = Box::new(MsvcParams::new());
        if let Some(populate) = provider.populate {
            // SAFETY: the provider's export and a live map of ours.
            if !succeeded(unsafe { populate(map.raw()) }) {
                // Optional: what it wrote before failing is dropped, and
                // the values below stand alone.
                map.values().clear();
            }
        }
        {
            let mut w = Writer(map.values());
            w.u32(c"CreationNodeMask", 1);
            w.u32(c"VisibilityNodeMask", 1);
            w.u32(c"Width", picture.0);
            w.u32(c"Height", picture.1);
            w.u32(c"DLSSG.Width", picture.0);
            w.u32(c"DLSSG.Height", picture.1);
            w.u32(c"DLSSG.BackbufferFormat", picture.2 as u32);
            w.u32(c"DLSSG.InternalWidth", render[0]);
            w.u32(c"DLSSG.InternalHeight", render[1]);
            w.u32(c"DLSSG.DynamicResolution", 0);
            w.u32(c"DLSSG.ColorBuffersHDR", u32::from(hdr));
        }
        let mut handle = std::ptr::null_mut();
        // SAFETY: an open list of ours, the feature kind, a live map and its
        // out pointer; under the lock.
        let result =
            unsafe { (provider.create)(list.as_raw(), NGX_FEATURE_FRAME_GENERATION, map.raw(), &mut handle) };
        if !succeeded(result) || handle.is_null() {
            if !handle.is_null() {
                // SAFETY: a handle the provider gave, released once; its
                // failed creation's commands are never run.
                unsafe { (provider.release)(handle) };
            }
            return Err(format!("ANR frame generation: CreateFeature failed ({result:#x})"));
        }
        Ok(Self { map, handle, provider, real, picture })
    }

    /// The picture the provider writes the real frame to.
    pub(crate) fn real_output(&self) -> &ID3D12Resource {
        &self.real
    }

    /// Lets `write` give the frame's values, then asks the provider for
    /// generated frame `index` on `list`; the result code. The picture's
    /// size and format and the real output are written after `write`, so
    /// nothing there displaces them.
    ///
    /// # Safety
    /// The list must be open. Every resource and pointer `write` puts in
    /// the map must live until that list has run on the card or was thrown
    /// away unrun, and so must the feature.
    pub(crate) unsafe fn evaluate(&self, list: &ID3D12GraphicsCommandList, write: impl FnOnce(&mut Writer)) -> u32 {
        let _held = lock();
        {
            let mut w = Writer(self.map.values());
            write(&mut w);
            w.u32(c"Width", self.picture.0);
            w.u32(c"Height", self.picture.1);
            w.u32(c"DLSSG.Width", self.picture.0);
            w.u32(c"DLSSG.Height", self.picture.1);
            w.u32(c"DLSSG.BackbufferFormat", self.picture.2 as u32);
            w.resource(c"DLSSG.OutputReal", Some(&self.real));
        }
        // SAFETY: an open list of ours, a live feature and its map; what the
        // map points to lives as long as the caller promised.
        unsafe { (self.provider.evaluate)(list.as_raw(), self.handle, self.map.raw(), std::ptr::null()) }
    }
}

impl Drop for Feature {
    fn drop(&mut self) {
        let _held = lock();
        // SAFETY: a live feature of this provider, released once, after the
        // lists that name it ran ([`crate::dlssfg`] retires it behind its fence).
        unsafe { (self.provider.release)(self.handle) };
        // The map and the real picture go after the provider let go of them.
    }
}

/// What a parameter holds: a number, or a pointer of one kind or of none in
/// particular.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Number,
    D3d11,
    D3d12,
    Any,
}

#[derive(Clone, Copy, Debug)]
struct Value {
    kind: Kind,
    /// Every NGX number type converts to and from `f64` without loss of
    /// what the provider exchanges (counts, sizes, formats, flags, floats).
    number: f64,
    pointer: *mut c_void,
}

impl Value {
    fn number(number: f64) -> Self {
        Self { kind: Kind::Number, number, pointer: std::ptr::null_mut() }
    }

    fn pointer(pointer: *mut c_void, kind: Kind) -> Self {
        Self { kind, number: 0.0, pointer }
    }
}

/// The frame's values, written into a feature's map under its lock.
pub(crate) struct Writer<'a>(&'a mut HashMap<Vec<u8>, Value>);

impl Writer<'_> {
    fn put(&mut self, name: &CStr, value: Value) {
        put(self.0, name.to_bytes(), value);
    }

    pub(crate) fn u32(&mut self, name: &CStr, value: u32) {
        self.put(name, Value::number(f64::from(value)));
    }

    pub(crate) fn f32(&mut self, name: &CStr, value: f32) {
        self.put(name, Value::number(f64::from(value)));
    }

    /// A D3D12 resource, or none (null).
    pub(crate) fn resource(&mut self, name: &CStr, value: Option<&ID3D12Resource>) {
        self.put(name, Value::pointer(value.map_or(std::ptr::null_mut(), Interface::as_raw), Kind::D3d12));
    }

    /// Any other pointer (the camera's matrices).
    pub(crate) fn pointer(&mut self, name: &CStr, value: *const c_void) {
        self.put(name, Value::pointer(value.cast_mut(), Kind::Any));
    }
}

fn put(values: &mut HashMap<Vec<u8>, Value>, name: &[u8], value: Value) {
    match values.get_mut(name) {
        Some(slot) => *slot = value,
        None => {
            values.insert(name.to_vec(), value);
        }
    }
}

/// A host-owned `NVSDK_NGX_Parameter`: its table first, then the values by
/// name. The provider writes and reads it through [`VTABLE`], the overloads
/// in the order MSVC lays them out ([`crate::dlss`]'s first layout); we
/// write it directly. The layout is not probed as the NGX core's is: a
/// provider of the MSVC C++ ABI (the B20 one is linked by an MSVC-ABI
/// linker, and its populate writes through this table as expected) has
/// this order and no other.
#[repr(C)]
struct MsvcParams {
    vtable: *const Vtbl,
    values: std::cell::UnsafeCell<HashMap<Vec<u8>, Value>>,
}

impl MsvcParams {
    fn new() -> Self {
        Self { vtable: &VTABLE, values: std::cell::UnsafeCell::new(HashMap::new()) }
    }

    /// The map as the provider is given it.
    fn raw(&self) -> *mut Params {
        std::ptr::from_ref(self).cast_mut().cast()
    }

    /// The values, for the one who holds [`LOCK`] (or owns the map alone).
    #[allow(clippy::mut_from_ref)]
    fn values(&self) -> &mut HashMap<Vec<u8>, Value> {
        // SAFETY: every touch of a map is under [`LOCK`] or before the map
        // is shared, and none keeps a reference past its call.
        unsafe { &mut *self.values.get() }
    }

    /// A number the provider wrote.
    fn number(&self, name: &CStr) -> Option<f64> {
        match self.values().get(name.to_bytes()) {
            Some(Value { kind: Kind::Number, number, .. }) => Some(*number),
            _ => None,
        }
    }
}

type SetU64 = unsafe extern "C" fn(*mut Params, *const c_char, u64);
type SetF32 = unsafe extern "C" fn(*mut Params, *const c_char, f32);
type SetF64 = unsafe extern "C" fn(*mut Params, *const c_char, f64);
type SetU32 = unsafe extern "C" fn(*mut Params, *const c_char, u32);
type SetI32 = unsafe extern "C" fn(*mut Params, *const c_char, i32);
type SetPointer = unsafe extern "C" fn(*mut Params, *const c_char, *mut c_void);
type GetU64 = unsafe extern "C" fn(*const Params, *const c_char, *mut u64) -> u32;
type GetF32 = unsafe extern "C" fn(*const Params, *const c_char, *mut f32) -> u32;
type GetF64 = unsafe extern "C" fn(*const Params, *const c_char, *mut f64) -> u32;
type GetU32 = unsafe extern "C" fn(*const Params, *const c_char, *mut u32) -> u32;
type GetI32 = unsafe extern "C" fn(*const Params, *const c_char, *mut i32) -> u32;
type GetPointer = unsafe extern "C" fn(*const Params, *const c_char, *mut *mut c_void) -> u32;
type Reset = unsafe extern "C" fn(*mut Params);

/// `NVSDK_NGX_Parameter`'s virtuals as MSVC places them: the eight `Set`
/// overloads in the reverse of their declaration order (void pointer,
/// D3D12, D3D11, i32, u32, f64, f32, u64), the eight `Get` the same, then
/// `Reset`.
#[repr(C)]
struct Vtbl {
    set_pointer: SetPointer,
    set_d3d12: SetPointer,
    set_d3d11: SetPointer,
    set_i32: SetI32,
    set_u32: SetU32,
    set_f64: SetF64,
    set_f32: SetF32,
    set_u64: SetU64,
    get_pointer: GetPointer,
    get_d3d12: GetPointer,
    get_d3d11: GetPointer,
    get_i32: GetI32,
    get_u32: GetU32,
    get_f64: GetF64,
    get_f32: GetF32,
    get_u64: GetU64,
    reset: Reset,
}

static VTABLE: Vtbl = Vtbl {
    set_pointer,
    set_d3d12,
    set_d3d11,
    set_i32,
    set_u32,
    set_f64,
    set_f32,
    set_u64,
    get_pointer,
    get_d3d12,
    get_d3d11,
    get_i32,
    get_u32,
    get_f64,
    get_f32,
    get_u64,
    reset,
};

/// The values of the map `this`, for one of the provider's calls.
///
/// # Safety
/// `this` is null or one of our [`MsvcParams`]; the provider calls under
/// [`LOCK`] (it is only ever called by us, under it).
unsafe fn values_of<'a>(this: *const Params) -> Option<&'a mut HashMap<Vec<u8>, Value>> {
    // SAFETY: the caller's contract.
    (!this.is_null()).then(|| unsafe { (*this.cast::<MsvcParams>()).values() })
}

/// # Safety
/// As [`values_of`]; `name` is null or terminated.
unsafe fn set(this: *mut Params, name: *const c_char, value: Value) {
    // SAFETY: the caller's contract.
    if let (Some(values), false) = (unsafe { values_of(this) }, name.is_null()) {
        // SAFETY: a terminated name.
        put(values, unsafe { CStr::from_ptr(name) }.to_bytes(), value);
    }
}

/// The value `name` of `this`, if there is one.
///
/// # Safety
/// As [`set`].
unsafe fn get(this: *const Params, name: *const c_char) -> Option<Value> {
    if name.is_null() {
        return None;
    }
    // SAFETY: the caller's contract.
    let values = unsafe { values_of(this) }?;
    // SAFETY: a terminated name.
    values.get(unsafe { CStr::from_ptr(name) }.to_bytes()).copied()
}

/// A number's getter: a missing value, or a pointer, answers
/// `NVSDK_NGX_Result_Fail` and leaves `out` alone.
///
/// # Safety
/// As [`set`]; `out` is null or writable.
unsafe fn read_number<T>(this: *const Params, name: *const c_char, out: *mut T, convert: fn(f64) -> T) -> u32 {
    if out.is_null() {
        return NGX_FAIL;
    }
    // SAFETY: the caller's contract.
    match unsafe { get(this, name) } {
        Some(Value { kind: Kind::Number, number, .. }) => {
            // SAFETY: the caller's writable `out`.
            unsafe { out.write(convert(number)) };
            NGX_SUCCESS
        }
        _ => NGX_FAIL,
    }
}

/// A pointer's getter: one of the kind asked for, or of no kind in
/// particular, or any kind where none is asked; a pointer set to null is a
/// value.
///
/// # Safety
/// As [`read_number`].
unsafe fn read_pointer(this: *const Params, name: *const c_char, out: *mut *mut c_void, asked: Kind) -> u32 {
    if out.is_null() {
        return NGX_FAIL;
    }
    // SAFETY: the caller's contract.
    match unsafe { get(this, name) } {
        Some(Value { kind, pointer, .. })
            if kind != Kind::Number && (asked == Kind::Any || kind == Kind::Any || kind == asked) =>
        {
            // SAFETY: the caller's writable `out`.
            unsafe { out.write(pointer) };
            NGX_SUCCESS
        }
        _ => NGX_FAIL,
    }
}

// SAFETY (all below): called by the provider with one of our maps, under
// [`LOCK`], terminated names and writable outs ([`set`], [`read_number`]).
unsafe extern "C" fn set_pointer(this: *mut Params, name: *const c_char, value: *mut c_void) {
    unsafe { set(this, name, Value::pointer(value, Kind::Any)) }
}
unsafe extern "C" fn set_d3d12(this: *mut Params, name: *const c_char, value: *mut c_void) {
    unsafe { set(this, name, Value::pointer(value, Kind::D3d12)) }
}
unsafe extern "C" fn set_d3d11(this: *mut Params, name: *const c_char, value: *mut c_void) {
    unsafe { set(this, name, Value::pointer(value, Kind::D3d11)) }
}
unsafe extern "C" fn set_i32(this: *mut Params, name: *const c_char, value: i32) {
    unsafe { set(this, name, Value::number(f64::from(value))) }
}
unsafe extern "C" fn set_u32(this: *mut Params, name: *const c_char, value: u32) {
    unsafe { set(this, name, Value::number(f64::from(value))) }
}
unsafe extern "C" fn set_f64(this: *mut Params, name: *const c_char, value: f64) {
    unsafe { set(this, name, Value::number(value)) }
}
unsafe extern "C" fn set_f32(this: *mut Params, name: *const c_char, value: f32) {
    unsafe { set(this, name, Value::number(f64::from(value))) }
}
unsafe extern "C" fn set_u64(this: *mut Params, name: *const c_char, value: u64) {
    unsafe { set(this, name, Value::number(value as f64)) }
}
unsafe extern "C" fn get_pointer(this: *const Params, name: *const c_char, out: *mut *mut c_void) -> u32 {
    unsafe { read_pointer(this, name, out, Kind::Any) }
}
unsafe extern "C" fn get_d3d12(this: *const Params, name: *const c_char, out: *mut *mut c_void) -> u32 {
    unsafe { read_pointer(this, name, out, Kind::D3d12) }
}
unsafe extern "C" fn get_d3d11(this: *const Params, name: *const c_char, out: *mut *mut c_void) -> u32 {
    unsafe { read_pointer(this, name, out, Kind::D3d11) }
}
unsafe extern "C" fn get_i32(this: *const Params, name: *const c_char, out: *mut i32) -> u32 {
    unsafe { read_number(this, name, out, |n| n as i32) }
}
unsafe extern "C" fn get_u32(this: *const Params, name: *const c_char, out: *mut u32) -> u32 {
    unsafe { read_number(this, name, out, |n| n as u32) }
}
unsafe extern "C" fn get_f64(this: *const Params, name: *const c_char, out: *mut f64) -> u32 {
    unsafe { read_number(this, name, out, |n| n) }
}
unsafe extern "C" fn get_f32(this: *const Params, name: *const c_char, out: *mut f32) -> u32 {
    unsafe { read_number(this, name, out, |n| n as f32) }
}
unsafe extern "C" fn get_u64(this: *const Params, name: *const c_char, out: *mut u64) -> u32 {
    unsafe { read_number(this, name, out, |n| n as u64) }
}
unsafe extern "C" fn reset(this: *mut Params) {
    // SAFETY: as above.
    if let Some(values) = unsafe { values_of(this) } {
        values.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The function at absolute slot `index` of `map`'s table, as `F`:
    /// how the provider, built against NVIDIA's header, reaches it.
    ///
    /// # Safety
    /// `F` is the signature of that slot.
    unsafe fn slot<F: Copy>(map: &MsvcParams, index: usize) -> F {
        let table = map.vtable.cast::<*const c_void>();
        // SAFETY: the table has 17 entries; the caller names the signature.
        unsafe { std::mem::transmute_copy(&table.add(index).read()) }
    }

    #[test]
    fn the_table_is_laid_out_as_msvc_lays_out_ngx_parameter() {
        assert_eq!(std::mem::size_of::<Vtbl>(), 17 * std::mem::size_of::<usize>());
        let map = MsvcParams::new();
        let this = map.raw();
        // SAFETY: the slots of the Win64 NGX ABI with their signatures, a
        // live map and terminated names.
        unsafe {
            slot::<SetU32>(&map, 4)(this, c"count".as_ptr(), 7);
            slot::<SetF32>(&map, 6)(this, c"half".as_ptr(), 2.5);
            slot::<SetI32>(&map, 3)(this, c"minus".as_ptr(), -3);
            slot::<SetU64>(&map, 7)(this, c"big".as_ptr(), 1 << 40);
            slot::<SetF64>(&map, 5)(this, c"fine".as_ptr(), 0.125);
            let (mut count, mut half, mut minus, mut big, mut fine, mut as_float) = (0u32, 0u32, 0i32, 0u64, 0f64, 0f32);
            assert_eq!(slot::<GetU32>(&map, 12)(this, c"count".as_ptr(), &mut count), NGX_SUCCESS);
            assert_eq!(slot::<GetF32>(&map, 14)(this, c"count".as_ptr(), &mut as_float), NGX_SUCCESS);
            assert_eq!(slot::<GetU32>(&map, 12)(this, c"half".as_ptr(), &mut half), NGX_SUCCESS);
            assert_eq!(slot::<GetI32>(&map, 11)(this, c"minus".as_ptr(), &mut minus), NGX_SUCCESS);
            assert_eq!(slot::<GetU64>(&map, 15)(this, c"big".as_ptr(), &mut big), NGX_SUCCESS);
            assert_eq!(slot::<GetF64>(&map, 13)(this, c"fine".as_ptr(), &mut fine), NGX_SUCCESS);
            assert_eq!((count, as_float, half, minus, big, fine), (7, 7.0, 2, -3, 1 << 40, 0.125));
            slot::<Reset>(&map, 16)(this);
            assert_eq!(slot::<GetU32>(&map, 12)(this, c"count".as_ptr(), &mut count), NGX_FAIL, "reset empties");
        }
    }

    #[test]
    fn pointers_keep_their_kind_and_a_null_one_is_a_value() {
        let map = MsvcParams::new();
        let this = map.raw();
        let (d3d12, d3d11, any) = (0x1200 as *mut c_void, 0x1100 as *mut c_void, 0x9900 as *mut c_void);
        // SAFETY: the slots of the Win64 NGX ABI, a live map, terminated
        // names and live outs.
        unsafe {
            slot::<SetPointer>(&map, 0)(this, c"any".as_ptr(), any);
            slot::<SetPointer>(&map, 1)(this, c"twelve".as_ptr(), d3d12);
            slot::<SetPointer>(&map, 2)(this, c"eleven".as_ptr(), d3d11);
            slot::<SetPointer>(&map, 1)(this, c"none".as_ptr(), std::ptr::null_mut());
            let (get_any, get_12, get_11) =
                (slot::<GetPointer>(&map, 8), slot::<GetPointer>(&map, 9), slot::<GetPointer>(&map, 10));
            for (get, name, expected) in [
                (get_any, c"twelve", d3d12),
                (get_any, c"eleven", d3d11),
                (get_12, c"twelve", d3d12),
                (get_11, c"eleven", d3d11),
                (get_12, c"any", any),
                (get_11, c"any", any),
                (get_12, c"none", std::ptr::null_mut()),
            ] {
                let mut out = std::ptr::dangling_mut();
                assert_eq!(get(this, name.as_ptr(), &mut out), NGX_SUCCESS, "{name:?}");
                assert_eq!(out, expected, "{name:?}");
            }
            let mut out = std::ptr::dangling_mut::<c_void>();
            assert_eq!(get_12(this, c"eleven".as_ptr(), &mut out), NGX_FAIL);
            assert_eq!(get_11(this, c"twelve".as_ptr(), &mut out), NGX_FAIL);
            assert_eq!(get_12(this, c"missing".as_ptr(), &mut out), NGX_FAIL);
            assert_eq!(out, std::ptr::dangling_mut(), "a failed get leaves the out alone");
            let mut number = 5u32;
            assert_eq!(slot::<GetU32>(&map, 12)(this, c"twelve".as_ptr(), &mut number), NGX_FAIL);
            assert_eq!(number, 5, "a pointer is no number");
        }
    }

    #[test]
    fn our_writes_are_what_the_provider_reads() {
        let map = MsvcParams::new();
        let this = map.raw();
        let matrix = [1.0f32; 16];
        {
            let mut w = Writer(map.values());
            w.u32(c"DLSSG.MultiFrameCount", 2);
            w.f32(c"DLSSG.JitterOffsetX", -0.25);
            w.pointer(c"DLSSG.CameraViewToClip", matrix.as_ptr().cast());
            w.resource(c"DLSSG.HUDLess", None);
        }
        // SAFETY: a live map, terminated names and live outs.
        unsafe {
            let (mut count, mut jitter, mut at, mut hudless) =
                (0u32, 0f32, std::ptr::null_mut(), std::ptr::dangling_mut::<c_void>());
            assert_eq!((VTABLE.get_u32)(this, c"DLSSG.MultiFrameCount".as_ptr(), &mut count), NGX_SUCCESS);
            assert_eq!((VTABLE.get_f32)(this, c"DLSSG.JitterOffsetX".as_ptr(), &mut jitter), NGX_SUCCESS);
            assert_eq!((VTABLE.get_pointer)(this, c"DLSSG.CameraViewToClip".as_ptr(), &mut at), NGX_SUCCESS);
            assert_eq!((VTABLE.get_d3d12)(this, c"DLSSG.HUDLess".as_ptr(), &mut hudless), NGX_SUCCESS);
            assert_eq!((count, jitter, at.cast_const(), hudless), (2, -0.25, matrix.as_ptr().cast(), std::ptr::null_mut()));
        }
    }

    #[test]
    fn the_cap_is_one_without_a_count_and_five_at_most() {
        for (reported, expected) in [
            (None, 1),
            (Some(0.0), 1),
            (Some(-3.0), 1),
            (Some(f64::NAN), 1),
            (Some(1.0), 1),
            (Some(2.0), 2),
            (Some(5.0), 5),
            (Some(6.0), 5),
            (Some(f64::from(u32::MAX)), 5),
        ] {
            assert_eq!(cap(reported), expected, "{reported:?}");
        }
    }

    #[test]
    fn the_folder_is_the_variable_s_or_beside_the_program() {
        let exe = Path::new(r"C:\game\bin\larp.exe");
        assert_eq!(provider_folder(None, exe).unwrap(), PathBuf::from(r"C:\game\bin\anr\dlssg"));
        assert_eq!(provider_folder(Some("  "), exe).unwrap(), PathBuf::from(r"C:\game\bin\anr\dlssg"));
        assert_eq!(provider_folder(Some(r"Z:\home\me\anr\"), exe).unwrap(), PathBuf::from(r"Z:\home\me\anr"));
        assert!(provider_folder(Some(r"anr\dlssg"), exe).is_err(), "a relative folder would follow the current one");
    }

    /// The official add-on's provider, where `LARP_TEST_ANR_DLL` names it
    /// (not shipped; run by hand): it loads by our restricted search and
    /// has every export we bind. It is not initialised (no device here).
    #[test]
    fn the_installed_provider_has_the_exports_bound() {
        let Some(path) = std::env::var_os("LARP_TEST_ANR_DLL") else { return };
        let module = load_module(Path::new(&path)).expect("the provider loads");
        for name in [
            c"NVSDK_NGX_D3D12_Init_Ext",
            c"NVSDK_NGX_D3D12_CreateFeature",
            c"NVSDK_NGX_D3D12_EvaluateFeature",
            c"NVSDK_NGX_D3D12_ReleaseFeature",
            c"NVSDK_NGX_D3D12_PopulateParameters_Impl",
        ] {
            export::<ReleaseFeature>(module, name).unwrap_or_else(|why| panic!("{why}"));
        }
        // Its populate writes through our table: what it reports is read
        // back as the cap.
        let populate = export::<PopulateParameters>(module, c"NVSDK_NGX_D3D12_PopulateParameters_Impl").unwrap();
        let map = MsvcParams::new();
        let _held = lock();
        // SAFETY: the provider's export and a live map of ours, under the lock.
        let result = unsafe { populate(map.raw()) };
        let reported = map.number(c"DLSSG.MultiFrameCountMax");
        eprintln!("PopulateParameters_Impl: {result:#x}, {} values, MultiFrameCountMax {reported:?}", map.values().len());
        if succeeded(result) {
            assert!(cap(reported) >= 1);
        }
        // Left loaded: the module may have started threads of its own.
    }
}
