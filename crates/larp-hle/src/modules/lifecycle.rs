//! The title's life cycle. A console title is never told it is closing:
//! quitting it or launching a new game first suspends it (its suspend
//! routines run, and it has a second to save) and then ends the process.
//! Closing the title's window does the same here; a new launch then starts
//! `larp` again, which waits for this process to be gone.
#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]
#![allow(clippy::too_many_arguments)]

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Condvar, LazyLock, Mutex};
use std::thread::ThreadId;
use std::time::Duration;

use windows_sys::Win32::Foundation::{
    GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, RECT, SetLastError, WPARAM,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
use windows_sys::Win32::UI::WindowsAndMessaging::{self as wm, HMENU};
use windows_sys::core::{PCSTR, PCWSTR, w};

use crate::{HleModule, hle_export};

type Routine = extern "system" fn(quiesced: u8, context: *mut c_void);

// Port of VIctory's constrained-before-quiesced delivery. A desktop host
// does not deliver the constrained notification on a title window close.
type Registration = (usize, Routine, usize);
struct Subscribers {
    entries: Vec<Registration>,
    running: Vec<(usize, ThreadId)>,
}
struct Notifications {
    subscribers: Mutex<Subscribers>,
    done: Condvar,
}
impl Notifications {
    const fn new() -> Self {
        Self { subscribers: Mutex::new(Subscribers { entries: Vec::new(), running: Vec::new() }), done: Condvar::new() }
    }

    fn register(&self, routine: Option<Routine>, context: *mut c_void, out: *mut usize) -> u32 {
        let Some(routine) = routine else { return ERROR_INVALID_PARAMETER };
        if out.is_null() { return ERROR_INVALID_PARAMETER; }
        static NEXT: AtomicUsize = AtomicUsize::new(1);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let mut state = self.subscribers.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: the title provides room for its token; publish it before the callback can run.
        unsafe { out.write(id) };
        state.entries.push((id, routine, context as usize));
        0
    }

    fn unregister(&self, id: usize) {
        let me = std::thread::current().id();
        let mut state = self.subscribers.lock().unwrap_or_else(|e| e.into_inner());
        state.entries.retain(|entry| entry.0 != id);
        while state.running.iter().any(|t| t.0 == id && t.1 != me) {
            state = self.done.wait(state).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn notify(&self) {
        let ids: Vec<_> = self.subscribers.lock().unwrap_or_else(|e| e.into_inner()).entries.iter().map(|e| e.0).collect();
        let me = std::thread::current().id();
        for id in ids {
            let mut state = self.subscribers.lock().unwrap_or_else(|e| e.into_inner());
            let Some((_, routine, context)) = state.entries.iter().find(|e| e.0 == id).copied() else { continue };
            state.running.push((id, me));
            drop(state);
            routine(1, context as *mut c_void);
            let mut state = self.subscribers.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(i) = state.running.iter().rposition(|v| *v == (id, me)) { state.running.swap_remove(i); }
            drop(state);
            self.done.notify_all();
        }
    }
}

static CONSTRAINED: Notifications = Notifications::new();
static ROUTINES: Notifications = Notifications::new();

fn constrain_then_suspend(constrained: &Notifications, suspend: &Notifications) {
    constrained.notify();
    suspend.notify();
}

#[cfg(test)]
mod suspend_tests {
    use super::*;

    #[test]
    fn constrain_precedes_quiesce_and_can_cancel_a_later_callback() {
        struct State { suspend: Notifications, cancel: usize, calls: Mutex<Vec<u8>> }
        extern "system" fn prepare(flag: u8, ctx: *mut c_void) {
            // SAFETY: these callbacks run on this test's thread while the state lives.
            let s = unsafe { &*ctx.cast::<State>() };
            s.calls.lock().unwrap().push(flag);
            s.suspend.unregister(s.cancel);
        }
        extern "system" fn save(flag: u8, ctx: *mut c_void) {
            // SAFETY: same caller-owned test context as `prepare`.
            unsafe { &*ctx.cast::<State>() }.calls.lock().unwrap().push(1 + flag);
        }
        let mut s = State { suspend: Notifications::new(), cancel: 0, calls: Default::default() };
        let ctx = std::ptr::from_mut(&mut s).cast();
        let constrained = Notifications::new();
        let mut id = 0;
        assert_eq!(constrained.register(Some(prepare), ctx, &mut id), 0);
        assert_eq!(s.suspend.register(Some(save), ctx, &mut s.cancel), 0);
        assert_eq!(s.suspend.register(Some(save), ctx, &mut id), 0);
        constrain_then_suspend(&constrained, &s.suspend);
        assert_eq!(*s.calls.lock().unwrap(), [1, 2]);
    }
}

/// How long the console lets suspend routines run before it ends the title.
const SUSPEND_DEADLINE: Duration = Duration::from_secs(1);

const ERROR_INVALID_PARAMETER: u32 = 87;

pub extern "system" fn RegisterAppStateChangeNotification(
    routine: Option<Routine>,
    context: *mut c_void,
    registration: *mut usize,
) -> u32 {
    ROUTINES.register(routine, context, registration)
}

pub extern "system" fn UnregisterAppStateChangeNotification(registration: usize) {
    ROUTINES.unregister(registration);
}

pub extern "system" fn RegisterAppConstrainedChangeNotification(
    routine: Option<Routine>, context: *mut c_void, registration: *mut usize,
) -> u32 {
    CONSTRAINED.register(routine, context, registration)
}

pub extern "system" fn UnregisterAppConstrainedChangeNotification(registration: usize) {
    CONSTRAINED.unregister(registration);
}

/// The window procedure each title window had before ours, by `hwnd`.
/// Kept here rather than in a window property: `SetPropW` takes a global
/// atom and fails when the session's atom table is full, and a window whose
/// procedure is lost never has a `WM_PAINT` validated, so the system posts it
/// again whenever the queue is empty and a title thread that drains its
/// messages never idles (#2155).
static TITLE_PROCS: LazyLock<Mutex<HashMap<usize, isize>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub extern "system" fn CreateWindowExW(
    ex_style: u32,
    class: PCWSTR,
    name: PCWSTR,
    style: u32,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    parent: HWND,
    menu: HMENU,
    instance: HINSTANCE,
    param: *const c_void,
) -> HWND {
    let top_level = parent.is_null();
    let name = if top_level { w!("mythical") } else { name };
    let (x, y, width, height) = fit(parent, x, y, width, height);
    // SAFETY: the title's own arguments, forwarded (size fitted, top-level title branded).
    let hwnd = unsafe {
        wm::CreateWindowExW(
            ex_style, class, name, style, x, y, width, height, parent, menu, instance, param,
        )
    };
    hook(hwnd, top_level);
    hwnd
}

/// See [`CreateWindowExW`].
pub extern "system" fn CreateWindowExA(
    ex_style: u32,
    class: PCSTR,
    name: PCSTR,
    style: u32,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    parent: HWND,
    menu: HMENU,
    instance: HINSTANCE,
    param: *const c_void,
) -> HWND {
    let top_level = parent.is_null();
    let name = if top_level { c"mythical".as_ptr().cast() } else { name };
    let (x, y, width, height) = fit(parent, x, y, width, height);
    // SAFETY: the title's own arguments, forwarded (size fitted, top-level title branded).
    let hwnd = unsafe {
        wm::CreateWindowExA(
            ex_style, class, name, style, x, y, width, height, parent, menu, instance, param,
        )
    };
    hook(hwnd, top_level);
    hwnd
}

/// A console title sizes its window to its render target (
/// the title: 3840x2160 on a Series X), which can exceed the host's screen.
/// A top-level window larger than the work area is shrunk to fit, keeping
/// its proportions, and centred; what it shows is scaled to it (the swap
/// chain stretches).
fn fit(parent: HWND, x: i32, y: i32, width: i32, height: i32) -> (i32, i32, i32, i32) {
    let mut area = RECT::default();
    // SAFETY: `area` receives the primary monitor's work area.
    let known =
        unsafe { wm::SystemParametersInfoW(wm::SPI_GETWORKAREA, 0, (&raw mut area).cast(), 0) };
    let fitted = fit_into(&area, width, height);
    if !parent.is_null() || known == 0 || fitted == (width, height) {
        return (x, y, width, height);
    }
    tracing::debug!(width, height, to = ?fitted, "title window: fitted to the screen");
    let (w, h) = fitted;
    let left = area.left + (area.right - area.left - w) / 2;
    let top = area.top + (area.bottom - area.top - h) / 2;
    (left, top, w, h)
}

/// `width` x `height` scaled down to fit `area`, or unchanged if it fits
/// (or is `CW_USEDEFAULT`).
fn fit_into(area: &RECT, width: i32, height: i32) -> (i32, i32) {
    let (aw, ah) = (area.right - area.left, area.bottom - area.top);
    if width <= 0 || height <= 0 || aw <= 0 || ah <= 0 || (width <= aw && height <= ah) {
        return (width, height);
    }
    let scale = f64::min(
        f64::from(aw) / f64::from(width),
        f64::from(ah) / f64::from(height),
    );
    (
        (f64::from(width) * scale) as i32,
        (f64::from(height) * scale) as i32,
    )
}

/// Puts our procedure in front of the title's.
fn hook(hwnd: HWND, top_level: bool) {
    if hwnd.is_null() {
        return;
    }
    let ours = window_proc as *const () as isize;
    // SAFETY: a window this thread just created. The title's procedure is
    // stored before ours can run.
    unsafe {
        let title = wm::GetWindowLongPtrW(hwnd, wm::GWLP_WNDPROC);
        if title == 0 || title == ours {
            return;
        }
        let procs = || TITLE_PROCS.lock().unwrap_or_else(|e| e.into_inner());
        procs().insert(hwnd as usize, title);
        SetLastError(0);
        let replaced = wm::SetWindowLongPtrW(hwnd, wm::GWLP_WNDPROC, ours);
        if replaced == 0 && GetLastError() != 0 {
            let error = std::io::Error::last_os_error();
            procs().remove(&(hwnd as usize));
            tracing::warn!(
                %error,
                "title window: our procedure could not be put in front of the title's"
            );
            return;
        }
        if replaced != 0 && replaced != title && replaced != ours {
            procs().insert(hwnd as usize, replaced);
        }
    }
    if top_level {
        set_window_icon(hwnd);
        if unsafe { wm::IsWindowVisible(hwnd) } != 0 {
            super::gameinput::mouse::register_raw_mouse(hwnd);
        }
    }
}

/// Applies the executable's embedded application icon (`RT_GROUP_ICON` #1) to `hwnd`.
fn set_window_icon(hwnd: HWND) {
    // SAFETY: `GetModuleHandleW(null)` returns the host executable (`larp.exe`);
    // `LoadImageW` with `LR_SHARED` returns a shared icon handle owned by the system.
    unsafe {
        let module = GetModuleHandleW(std::ptr::null());
        if module.is_null() {
            return;
        }
        let big = wm::LoadImageW(
            module,
            1usize as PCWSTR,
            wm::IMAGE_ICON,
            wm::GetSystemMetrics(wm::SM_CXICON),
            wm::GetSystemMetrics(wm::SM_CYICON),
            wm::LR_SHARED,
        );
        if !big.is_null() {
            wm::SendMessageW(hwnd, wm::WM_SETICON, wm::ICON_BIG as usize, big as isize);
        }
        let small = wm::LoadImageW(
            module,
            1usize as PCWSTR,
            wm::IMAGE_ICON,
            wm::GetSystemMetrics(wm::SM_CXSMICON),
            wm::GetSystemMetrics(wm::SM_CYSMICON),
            wm::LR_SHARED,
        );
        if !small.is_null() {
            wm::SendMessageW(hwnd, wm::WM_SETICON, wm::ICON_SMALL as usize, small as isize);
        }
    }
}

extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // A user close (close button, Alt+F4, window or taskbar menu); a
    // console title never sees one, nor a WM_CLOSE from it.
    if message == wm::WM_SYSCOMMAND && wparam & 0xFFF0 == wm::SC_CLOSE as usize {
        end_title("window closed", Box::new(|| {}));
        return 0;
    }
    // Alt or F10 puts a window into menu mode: the system runs a modal menu
    // loop on the thread that owns the window, which is the title's. The
    // title then stops (no frames, no input) until a key ends the loop, and
    // nothing shows it, since the window has no menu bar;
    // the title aborts itself about half a minute later. A console has no window
    // menu. The mouse still opens it from the title bar.
    if message == wm::WM_SYSCOMMAND && wparam & 0xFFF0 == wm::SC_KEYMENU as usize {
        return 0;
    }
    // Alt+Enter is the layer's (a console title has no such key): the
    // window the picture is shown in becomes a borderless one over its
    // monitor, or goes back.
    if larp_gpu::alt_enter(hwnd, message, wparam, lparam) {
        return 0;
    }
    if let Some(result) =
        super::gameinput::mouse::handle_window_message(hwnd, message, wparam, lparam)
    {
        return result;
    }
    let title = {
        let mut procs = TITLE_PROCS.lock().unwrap_or_else(|e| e.into_inner());
        if message == wm::WM_NCDESTROY {
            procs.remove(&(hwnd as usize))
        } else {
            procs.get(&(hwnd as usize)).copied()
        }
    };
    // SAFETY: the procedure (or the system's A/W call handle for it) `hook`
    // stored, called the way the system would. Without one the message goes
    // to the system's default procedure, which is what the title's window
    // class names as its procedure (`DefWindowProcA`), rather than being
    // dropped by `CallWindowProcW(NULL, ...)`.
    unsafe {
        match title {
            Some(title) => {
                let title = std::mem::transmute::<isize, wm::WNDPROC>(title);
                wm::CallWindowProcW(title, hwnd, message, wparam, lparam)
            }
            None => wm::DefWindowProcW(hwnd, message, wparam, lparam),
        }
    }
}

/// Set once the title is being ended (closed, quit or restarted).
static ENDING: AtomicBool = AtomicBool::new(false);

/// Whether the title is being ended: its suspend routines may already be
/// tearing down what it runs (audio, streaming), which is no fault then.
pub fn ending() -> bool {
    ENDING.load(Ordering::SeqCst)
}

/// Suspends the title as the console does when it ends it, runs `then`
/// (once), then ends the process. Returns at once; later calls do nothing.
pub(crate) fn end_title(why: &'static str, then: Box<dyn FnOnce() + Send>) {
    if ENDING.swap(true, Ordering::SeqCst) {
        return;
    }
    tracing::info!("title: constraining then suspending ({why})");
    // Whoever comes first (the routines or the deadline) runs `then`; the
    // other waits for it, so the process never ends halfway through.
    let then = std::sync::Arc::new(Mutex::new(Some(then)));
    let finish = move |how: &str| {
        let mut then = then.lock().unwrap_or_else(|e| e.into_inner());
        tracing::info!("title: ending ({how})");
        if let Some(then) = then.take() {
            then();
        }
        end();
    };
    let late = finish.clone();
    // Not on the calling thread: titles hand the suspend to their window
    // thread and wait for it inside the routine.
    std::thread::spawn(move || {
        larp_tracy::thread_name("larp: title suspend routines");
        super::placement::title_thread();
        constrain_then_suspend(&CONSTRAINED, &ROUTINES);
        finish("suspended");
    });
    std::thread::spawn(move || {
        std::thread::sleep(SUSPEND_DEADLINE);
        late("did not finish suspending in time");
    });
}

/// Set in the environment of a relaunched `larp`: an inherited handle
/// of the process it replaces.
const RELAUNCHED_FROM: &str = "LARP_RELAUNCHED_FROM";

/// Set by `gamescope-session.sh`: host-visible file where `XLaunchNewGame`
/// publishes the replacement `larp.exe` working directory and argv
/// (NUL-delimited: `cwd\0arg0\0arg1\0...`) so the session script runs the
/// replacement directly in the same gamescope window.
const RELAUNCH_ARGS_FILE: &str = "LARP_RELAUNCH_ARGS_FILE";

/// Set by `gamescope-session.sh` on a supervised `XLaunchNewGame` replacement:
/// the previous process's working directory to restore before reading `exe`.
const RELAUNCH_CWD: &str = "LARP_RELAUNCH_CWD";

fn relaunch_args_file() -> Option<std::path::PathBuf> {
    std::env::var_os(RELAUNCH_ARGS_FILE)
        .filter(|f| !f.is_empty())
        .map(std::path::PathBuf::from)
}

fn temp_sibling(path: &std::path::Path) -> std::path::PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(format!(".tmp.{}", std::process::id()));
    std::path::PathBuf::from(name)
}

fn write_relaunch_args(
    path: &std::path::Path,
    cwd: Option<&std::path::Path>,
    args: &[std::ffi::OsString],
) -> std::io::Result<()> {
    if args.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "relaunch argv is empty",
        ));
    }
    let mut payload = Vec::new();
    let cwd_text = match cwd {
        Some(dir) => {
            let Some(text) = dir.to_str() else {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "relaunch cwd is not valid UTF-8",
                ));
            };
            if text.as_bytes().contains(&0) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "relaunch cwd contains NUL",
                ));
            }
            text
        }
        None => "",
    };
    payload.extend_from_slice(cwd_text.as_bytes());
    payload.push(0);
    for arg in args {
        let Some(text) = arg.to_str() else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "relaunch argument is not valid UTF-8",
            ));
        };
        if text.as_bytes().contains(&0) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "relaunch argument contains NUL",
            ));
        }
        payload.extend_from_slice(text.as_bytes());
        payload.push(0);
    }
    let tmp = temp_sibling(path);
    if let Err(e) = std::fs::write(&tmp, &payload) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

/// Starts `larp` again with `args` (after the title has suspended); when
/// supervised by `gamescope-session.sh`, hands the replacement cwd and argv to
/// the session script so it runs the next copy directly; otherwise spawns a new
/// process that waits until this one has ended.
pub(crate) fn relaunch(args: Vec<std::ffi::OsString>) {
    if let Some(file) = relaunch_args_file() {
        let cwd = std::env::current_dir().ok();
        match write_relaunch_args(&file, cwd.as_deref(), &args) {
            Ok(()) => {
                tracing::info!(file = %file.display(), ?cwd, ?args, "relaunch: handed off to gamescope session");
            }
            Err(e) => {
                tracing::warn!(%e, file = %file.display(), "relaunch: failed to write session request, the title just ends");
            }
        }
        return;
    }
    use windows_sys::Win32::Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE};
    let mut me: HANDLE = std::ptr::null_mut();
    // SAFETY: an inheritable duplicate of our own process handle.
    let duplicated = unsafe {
        DuplicateHandle(
            GetCurrentProcess(),
            GetCurrentProcess(),
            GetCurrentProcess(),
            &mut me,
            0,
            1,
            DUPLICATE_SAME_ACCESS,
        )
    } != 0;
    let spawned = std::env::current_exe().and_then(|exe| {
        let mut command = std::process::Command::new(exe);
        command.args(&args);
        if duplicated {
            command.env(RELAUNCHED_FROM, (me as usize).to_string());
        }
        command.spawn()
    });
    match spawned {
        Ok(child) => tracing::info!(pid = child.id(), ?args, "relaunch: started"),
        Err(e) => tracing::warn!(%e, "relaunch: failed, the title just ends"),
    }
}

/// In a relaunched `larp`: restores the previous working directory when handed
/// off by `gamescope-session.sh`, and waits (30 s at most) for the process it
/// replaces to be gone, so the two never share the title's files.
pub fn wait_for_previous() {
    if let Some(cwd) = std::env::var_os(RELAUNCH_CWD) {
        // SAFETY: removing our own variable before any other thread reads it.
        unsafe { std::env::remove_var(RELAUNCH_CWD) };
        if !cwd.is_empty()
            && let Err(e) = std::env::set_current_dir(&cwd)
        {
            tracing::warn!(%e, ?cwd, "relaunch: failed to restore working directory");
        }
    }
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::Threading::WaitForSingleObject;
    let Some(handle) = std::env::var(RELAUNCHED_FROM)
        .ok()
        .and_then(|h| h.parse::<usize>().ok())
    else {
        return;
    };
    // SAFETY: removing our own variable before any other thread reads it.
    unsafe { std::env::remove_var(RELAUNCHED_FROM) };
    let handle = handle as HANDLE;
    // SAFETY: the inherited process handle the previous process gave us.
    unsafe {
        WaitForSingleObject(handle, 30_000);
        CloseHandle(handle);
    }
}

/// Set by the launcher: the file it looks for when the game has ended. With
/// `restart` or `safe` in it, the launcher starts again the way it was
/// started, or in its safe mode, instead of ending.
const RESTART_FILE: &str = "LARP_RESTART_FILE";

/// The launcher's restart file, when the game was started by a launcher
/// that restarts it.
fn restart_file() -> Option<std::path::PathBuf> {
    std::env::var_os(RESTART_FILE)
        .filter(|f| !f.is_empty())
        .map(std::path::PathBuf::from)
}

/// Whether a restart goes through the launcher (which a restart in safe
/// mode needs: the launcher's own options are among those left out).
pub(crate) fn launcher_restarts() -> bool {
    restart_file().is_some()
}

/// Ends the title as closing its window does, and has the game started
/// again: by the launcher, which then reads its options anew (`safe`: in
/// its safe mode), or, started without one, by this process with its own
/// arguments. `before` runs once the restart is sure to be asked for; its
/// error stops the restart. Returns at once.
pub(crate) fn restart(safe: bool, before: impl FnOnce() -> Result<(), String>) -> Result<(), String> {
    match restart_file() {
        Some(file) => {
            std::fs::write(&file, if safe { "safe\n" } else { "restart\n" })
                .map_err(|e| format!("{}: {e}", file.display()))?;
            if let Err(e) = before() {
                let _ = std::fs::remove_file(&file);
                return Err(e);
            }
            tracing::info!(file = %file.display(), safe, "restart: asked of the launcher");
            end_title("restart from the menu", Box::new(|| {}));
        }
        None if safe => {
            return Err("safe mode needs the launcher: start with ./start.sh --safe".to_owned());
        }
        None => {
            before()?;
            let args: Vec<_> = std::env::args_os().skip(1).collect();
            end_title("restart from the menu", Box::new(move || relaunch(args)));
        }
    }
    Ok(())
}

fn end() {
    larp_gpu::shutdown_for_exit();
    larp_loader::sony_pad::shutdown();
    // Compiled host pipelines kept for the next run.
    larp_gpu::pipeline::save_pipeline_cache();
    // SAFETY: ends this process, as the console ends a suspended title.
    unsafe { TerminateProcess(GetCurrentProcess(), 0) };
}

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "lifecycle",
        dlls: &[
            "api-ms-win-core-psm-appnotify-*",
            "ext-ms-win-rtcore-ntuser-window-*",
        ],
        exports: vec![
            hle_export!(RegisterAppStateChangeNotification),
            hle_export!(UnregisterAppStateChangeNotification),
            hle_export!(RegisterAppConstrainedChangeNotification),
            hle_export!(UnregisterAppConstrainedChangeNotification),
            hle_export!(CreateWindowExW),
            hle_export!(CreateWindowExA),
        ],
    }
}

#[cfg(test)]
mod wndproc_tests {
    use super::*;
    use std::ffi::CString;
    use windows_sys::Win32::Graphics::Gdi::{
        BeginPaint, EndPaint, GetUpdateRect, InvalidateRect, PAINTSTRUCT,
    };
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleA;

    const CUSTOM_MSG: u32 = wm::WM_APP + 0x42;
    static PAINT_COUNT: AtomicUsize = AtomicUsize::new(0);
    static CUSTOM_COUNT: AtomicUsize = AtomicUsize::new(0);

    extern "system" fn ansi_title_proc(
        hwnd: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if message == wm::WM_PAINT {
            PAINT_COUNT.fetch_add(1, Ordering::SeqCst);
            let mut ps = PAINTSTRUCT::default();
            // SAFETY: our test window, inside its WM_PAINT.
            unsafe {
                BeginPaint(hwnd, &mut ps);
                EndPaint(hwnd, &ps);
            }
            return 0;
        }
        if message == CUSTOM_MSG {
            CUSTOM_COUNT.fetch_add(1, Ordering::SeqCst);
            return 0x1234;
        }
        // SAFETY: the system's default for everything else.
        unsafe { wm::DefWindowProcA(hwnd, message, wparam, lparam) }
    }

    /// Whether `hwnd` has an update region.
    fn pending(hwnd: HWND) -> bool {
        let mut r = RECT::default();
        // SAFETY: our window, on this thread.
        unsafe { GetUpdateRect(hwnd, &mut r, 0) != 0 }
    }

    #[test]
    fn an_ansi_title_window_gets_its_messages_without_a_window_property() {
        PAINT_COUNT.store(0, Ordering::SeqCst);
        CUSTOM_COUNT.store(0, Ordering::SeqCst);
        let class = CString::new(format!("larp-wndproc-test-{}", std::process::id())).unwrap();
        // SAFETY: a class and window of this test's thread, destroyed here.
        unsafe {
            let instance = GetModuleHandleA(std::ptr::null());
            let wc = wm::WNDCLASSA {
                lpfnWndProc: Some(ansi_title_proc),
                hInstance: instance,
                lpszClassName: class.as_ptr().cast(),
                ..Default::default()
            };
            assert_ne!(wm::RegisterClassA(&wc), 0);
            // Hooked by our CreateWindowExA; GetWindowLongPtrW then hands
            // `hook` the system's A/W call handle for the ANSI procedure.
            let hwnd = CreateWindowExA(
                wm::WS_EX_TOOLWINDOW | wm::WS_EX_NOACTIVATE,
                class.as_ptr().cast(),
                c"".as_ptr().cast(),
                wm::WS_POPUP,
                -32000,
                -32000,
                64,
                64,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                instance,
                std::ptr::null(),
            );
            assert!(!hwnd.is_null());
            assert!(wm::GetPropW(hwnd, w!("larp.wndproc")).is_null());
            // Shown (a hidden window has no update region) but off every
            // monitor and never activated.
            wm::ShowWindow(hwnd, wm::SW_SHOWNOACTIVATE);

            InvalidateRect(hwnd, std::ptr::null(), 0);
            assert!(pending(hwnd));
            wm::SendMessageW(hwnd, wm::WM_PAINT, 0, 0);
            assert_eq!(PAINT_COUNT.load(Ordering::SeqCst), 1);
            assert!(!pending(hwnd));

            assert_eq!(wm::SendMessageW(hwnd, CUSTOM_MSG, 0, 0), 0x1234);
            assert_eq!(CUSTOM_COUNT.load(Ordering::SeqCst), 1);

            // Hooking it again changes nothing (no loop through ours).
            hook(hwnd, false);
            assert_eq!(wm::SendMessageW(hwnd, CUSTOM_MSG, 0, 0), 0x1234);
            assert_eq!(CUSTOM_COUNT.load(Ordering::SeqCst), 2);

            assert_ne!(wm::DestroyWindow(hwnd), 0);
            let procs = TITLE_PROCS.lock().unwrap_or_else(|e| e.into_inner());
            assert!(!procs.contains_key(&(hwnd as usize)));
            drop(procs);
            wm::UnregisterClassA(class.as_ptr().cast(), instance);
        }
    }

    #[test]
    fn a_window_whose_procedure_is_lost_still_has_its_paints_validated() {
        // SAFETY: a class and window of this test's thread, destroyed here.
        unsafe {
            let class = w!("larp-wndproc-lost-test");
            let wc = wm::WNDCLASSW {
                lpfnWndProc: Some(wm::DefWindowProcW),
                lpszClassName: class,
                ..Default::default()
            };
            wm::RegisterClassW(&wc);
            let hwnd = wm::CreateWindowExW(
                wm::WS_EX_TOOLWINDOW | wm::WS_EX_NOACTIVATE,
                class,
                w!(""),
                wm::WS_POPUP | wm::WS_VISIBLE,
                -32000,
                -32000,
                64,
                64,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null(),
            );
            assert!(!hwnd.is_null());
            hook(hwnd, false);
            // As if storing it had failed.
            TITLE_PROCS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&(hwnd as usize));
            InvalidateRect(hwnd, std::ptr::null(), 0);
            assert!(pending(hwnd));
            // Dropped, it would stay pending and come back whenever the
            // queue is empty.
            wm::SendMessageW(hwnd, wm::WM_PAINT, 0, 0);
            assert!(!pending(hwnd));
            assert_ne!(wm::DestroyWindow(hwnd), 0);
            wm::UnregisterClassW(class, std::ptr::null_mut());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_relaunch_args_publishes_nul_delimited_record_atomically() {
        let dir = std::env::temp_dir().join(format!(
            "larp-lifecycle-relaunch-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("relaunch-args");
        std::fs::write(&target, b"stale\0").unwrap();

        let args: Vec<std::ffi::OsString> = [
            "run",
            r"Z:\games\my title\game_scarlett_master.exe",
            "--execute",
            "--",
            "-arg",
            "two words",
        ]
        .into_iter()
        .map(Into::into)
        .collect();

        write_relaunch_args(
            &target,
            Some(std::path::Path::new(r"Z:\games\my title")),
            &args,
        )
        .unwrap();
        let raw = std::fs::read(&target).unwrap();
        assert_eq!(
            raw,
            b"Z:\\games\\my title\0run\0Z:\\games\\my title\\game_scarlett_master.exe\0--execute\0--\0-arg\0two words\0"
        );
        assert!(!temp_sibling(&target).exists());

        assert!(write_relaunch_args(&target, None, &[]).is_err());
        let with_nul = vec![std::ffi::OsString::from("bad\0arg")];
        assert!(write_relaunch_args(&target, None, &with_nul).is_err());
        assert!(
            write_relaunch_args(&target, Some(std::path::Path::new("bad\0dir")), &args).is_err()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
