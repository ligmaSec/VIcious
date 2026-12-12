//! Optional tags for the title's frame trace. Forward the Win32 calls
//! unchanged, recording just the four known call sites on the matched image.
#![allow(non_snake_case)]

use crate::{HleModule, hle_export};
use larp_gpu::phases;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::WindowsAndMessaging::MSG;

static SYNC_BEGIN: AtomicUsize = AtomicUsize::new(0);
static SYNC_END: AtomicUsize = AtomicUsize::new(0);
static PEEK: AtomicUsize = AtomicUsize::new(0);
static FENCE: AtomicUsize = AtomicUsize::new(0);

/// # Safety
/// The executable identified by hash is loaded at base and remains mapped
/// throughout title execution. Called before any title thread runs.
pub unsafe fn install(hash: &str, base: usize) {
    if !phases::requested() {
        return;
    }
    let Some(s) = larp_game::hooks::hooks(hash).and_then(|h| h.frame_trace) else {
        tracing::warn!("frame phases: no trace layout for this image");
        return;
    };
    SYNC_BEGIN.store(base + s.sync_begin, Relaxed);
    SYNC_END.store(base + s.sync_end, Relaxed);
    PEEK.store(base + s.peek, Relaxed);
    FENCE.store(base + s.fence, Relaxed);
    // SAFETY: fixed, aligned globals in the matched image.
    unsafe { phases::install(base + s.ring, base + s.enabled, base + s.present_id) };
}

pub(super) fn sleep(caller: usize) {
    if caller == FENCE.load(Relaxed) {
        phases::fence_poll();
    }
}

// One argument. Win64 passes the added return address in the spare RDX.
#[unsafe(naked)]
extern "system" fn QueryPerformanceCounter(_out: *mut i64) -> i32 {
    core::arch::naked_asm!("mov rdx, [rsp]", "jmp {f}", f = sym counter)
}

extern "system" fn counter(out: *mut i64, caller: usize) -> i32 {
    // SAFETY: the title's original output pointer.
    let ok = unsafe { windows_sys::Win32::System::Performance::QueryPerformanceCounter(out) };
    let begin = caller == SYNC_BEGIN.load(Relaxed);
    if ok != 0 && (begin || caller == SYNC_END.load(Relaxed)) {
        // SAFETY: the call just populated this counter.
        phases::sync(begin, unsafe { out.read_unaligned() } as u64);
    }
    ok
}

// PeekMessageA has a fifth, stack argument. Tail jump without moving RSP
// or touching any argument register, even for an unrelated caller.
#[unsafe(naked)]
extern "system" fn PeekMessageA(_msg: *mut MSG, _window: HWND, _min: u32, _max: u32, _flags: u32) -> i32 {
    core::arch::naked_asm!(
        "mov rax, [rsp]",
        "cmp rax, [rip + {site}]",
        "je 2f",
        "jmp {normal}",
        "2: jmp {tagged}",
        site = sym PEEK, normal = sym peek, tagged = sym render_peek,
    )
}

extern "system" fn render_peek(msg: *mut MSG, window: HWND, min: u32, max: u32, flags: u32) -> i32 {
    phases::peek(|| peek(msg, window, min, max, flags))
}

extern "system" fn peek(msg: *mut MSG, window: HWND, min: u32, max: u32, flags: u32) -> i32 {
    // SAFETY: forwarded unchanged, including the title's message buffer.
    unsafe { windows_sys::Win32::UI::WindowsAndMessaging::PeekMessageA(msg, window, min, max, flags) }
}

pub(super) fn register(modules: &mut Vec<HleModule>) {
    if phases::requested() {
        modules.push(HleModule {
            name: "phase counter",
            dlls: &["api-ms-win-core-profile-*"],
            exports: vec![hle_export!(QueryPerformanceCounter)],
        });
        modules.push(HleModule {
            name: "phase message pump",
            dlls: &["ext-ms-win-rtcore-ntuser-message-ansi-*"],
            exports: vec![hle_export!(PeekMessageA)],
        });
    }
}

#[test]
fn forward_counter_and_preserve_message_removal_flag() {
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::WindowsAndMessaging::{PM_NOREMOVE, PM_REMOVE, PostThreadMessageA, WM_APP};
    let mut stamp = 0;
    assert_ne!(QueryPerformanceCounter(&mut stamp), 0);
    assert!(stamp > 0);
    let mut msg = MSG::default();
    let code = WM_APP + 107;
    let thread_only = -1isize as HWND;
    let poll = |msg: &mut MSG, flags| PeekMessageA(msg, thread_only, code, code, flags);
    assert_eq!(poll(&mut msg, PM_NOREMOVE), 0);
    // SAFETY: a private message on this test thread's own queue.
    assert_ne!(unsafe { PostThreadMessageA(GetCurrentThreadId(), code, 42, 0) }, 0);
    assert_ne!(poll(&mut msg, PM_NOREMOVE), 0);
    assert_ne!(poll(&mut msg, PM_REMOVE), 0);
    assert_eq!(msg.wParam, 42);
    assert_eq!(poll(&mut msg, PM_REMOVE), 0);
}

#[test]
fn phase_tags_follow_the_opt_in_on_the_matched_imports() {
    let mut modules = Vec::new();
    register(&mut modules);
    for (dll, name) in [
        ("api-ms-win-core-profile-l1-1-0.dll", "QueryPerformanceCounter"),
        ("ext-ms-win-rtcore-ntuser-message-ansi-l1-1-0.dll", "PeekMessageA"),
    ] {
        let matched = modules.iter().any(|m| m.serves(dll) && m.exports.iter().any(|e| e.name == name));
        assert_eq!(matched, phases::requested());
    }
}
