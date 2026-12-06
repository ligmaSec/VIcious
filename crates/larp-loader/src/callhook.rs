//! Small hooks in the title's code: a `call rel32` redirected to a thunk
//! (call-site redirect), or a function entry turned into a jump to one
//! (entry hook).
//!
//! Ported from Darner (`darner-loader/src/callhook.rs`) / parent `larp`.

use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Result, bail};
use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
use windows_sys::Win32::System::Memory::{PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE, VirtualProtect};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

/// The general registers as the thunk saved them, lowest address first;
/// `ret` is the return address on the stack (writable).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Regs {
    pub r11: u64,
    pub r10: u64,
    pub r9: u64,
    pub r8: u64,
    pub rdx: u64,
    pub rcx: u64,
    pub rax: u64,
    pub flags: u64,
    pub ret: u64,
}

/// Called before the hooked code, with the saved registers.
pub type Before = unsafe extern "C" fn(*mut Regs);
/// Called when a function whose return an [`after_stub`] took returns:
/// its `rax`, and the slot to write the real return address into.
pub type After = unsafe extern "C" fn(u64, *mut u64);

/// Whether `code` (5 bytes at address `site`) is `call target`.
pub fn is_call_to(code: &[u8], site: usize, target: usize) -> bool {
    code.len() >= 5
        && code[0] == 0xE8
        && (site as i64 + 5 + i64::from(i32::from_le_bytes([code[1], code[2], code[3], code[4]])))
            as usize
            == target
}

/// The thunk: saves, calls `before`, restores, runs `replaced`, jumps to `resume`.
fn before_thunk(before: usize, replaced: &[u8], resume: usize) -> Vec<u8> {
    let mut c = vec![
        0x9C, 0x50, 0x51, 0x52, 0x41, 0x50, 0x41, 0x51, 0x41, 0x52, 0x41, 0x53,
    ];
    c.extend([0x48, 0x81, 0xEC, 0x88, 0, 0, 0]); // sub rsp, 0x88
    for x in 0..6u8 {
        c.extend([0xF3, 0x0F, 0x7F, 0x44 | x << 3, 0x24, 0x20 + 0x10 * x]); // movdqu [rsp+..], xmmN
    }
    c.extend([0x48, 0x8D, 0x8C, 0x24, 0x88, 0, 0, 0]); // lea rcx, [rsp+0x88]
    c.extend([0x48, 0xB8]);
    c.extend((before as u64).to_le_bytes()); // mov rax, before
    c.extend([0xFF, 0xD0]); // call rax
    for x in 0..6u8 {
        c.extend([0xF3, 0x0F, 0x6F, 0x44 | x << 3, 0x24, 0x20 + 0x10 * x]); // movdqu xmmN, [rsp+..]
    }
    c.extend([0x48, 0x81, 0xC4, 0x88, 0, 0, 0]); // add rsp, 0x88
    c.extend([
        0x41, 0x5B, 0x41, 0x5A, 0x41, 0x59, 0x41, 0x58, 0x5A, 0x59, 0x58, 0x9D,
    ]);
    c.extend(replaced);
    c.extend([0xFF, 0x25, 0, 0, 0, 0]); // jmp [rip]
    c.extend((resume as u64).to_le_bytes());
    c
}

/// The stub a function returns to when a [`Before`] routine took its return.
fn after_code(after: usize) -> Vec<u8> {
    let mut c = vec![0x48, 0x83, 0xEC, 0x08, 0x50, 0x48, 0x83, 0xEC, 0x30];
    c.extend([0xF3, 0x0F, 0x7F, 0x44, 0x24, 0x20]); // movdqu [rsp+0x20], xmm0
    c.extend([0x48, 0x89, 0xC1, 0x48, 0x8D, 0x54, 0x24, 0x38]); // mov rcx, rax; lea rdx, [rsp+0x38]
    c.extend([0x48, 0xB8]);
    c.extend((after as u64).to_le_bytes());
    c.extend([0xFF, 0xD0]); // call rax
    c.extend([0xF3, 0x0F, 0x6F, 0x44, 0x24, 0x20]); // movdqu xmm0, [rsp+0x20]
    c.extend([0x48, 0x83, 0xC4, 0x30, 0x58, 0xC3]); // add rsp,0x30; pop rax; ret
    c
}

/// Places `code` on a fresh executable page within rel32 reach of `near_to`.
fn place(near_to: usize, code: &[u8]) -> Result<usize> {
    if code.len() > 4096 {
        bail!("hook thunk too large");
    }
    let page = crate::tls::near(near_to, 0)?;
    // SAFETY: a fresh writable page of ours, 4096 bytes.
    unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), page, code.len()) };
    let mut old = 0;
    // SAFETY: our page.
    if unsafe { VirtualProtect(page as _, 4096, PAGE_EXECUTE_READ, &mut old) } == 0 {
        bail!(
            "VirtualProtect(hook thunk) failed: {}",
            std::io::Error::last_os_error()
        );
    }
    Ok(page as usize)
}

/// Writes `bytes` over the code at `at`.
///
/// # Safety
/// `at..at + bytes.len()` is mapped code no thread is running.
unsafe fn write_code(at: usize, bytes: &[u8]) -> Result<()> {
    let mut old = 0;
    // SAFETY: the caller's range.
    if unsafe { VirtualProtect(at as _, bytes.len(), PAGE_EXECUTE_READWRITE, &mut old) } == 0 {
        bail!(
            "VirtualProtect(code) failed: {}",
            std::io::Error::last_os_error()
        );
    }
    // SAFETY: writable now; see the caller's promise.
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), at as *mut u8, bytes.len());
        VirtualProtect(at as _, bytes.len(), old, &mut old);
        FlushInstructionCache(GetCurrentProcess(), at as _, bytes.len());
    }
    Ok(())
}

fn rel32(from_end: usize, to: usize) -> Result<[u8; 4]> {
    let rel = to as i64 - from_end as i64;
    match i32::try_from(rel) {
        Ok(r) => Ok(r.to_le_bytes()),
        Err(_) => bail!("hook thunk out of rel32 reach"),
    }
}

/// Redirects the `call target` at `site` to a thunk that runs `before`, then `target`.
///
/// # Safety
/// `site` is mapped title code that no thread runs yet.
pub unsafe fn redirect_call(site: usize, target: usize, before: Before) -> Result<()> {
    // SAFETY: the caller's mapped code.
    let found = unsafe { std::slice::from_raw_parts(site as *const u8, 5) };
    if !is_call_to(found, site, target) {
        bail!("bytes at {site:#x} are {found:02x?}, not a call to {target:#x}");
    }
    let thunk = place(site, &before_thunk(before as usize, &[], target))?;
    let mut call = vec![0xE8];
    call.extend(rel32(site + 5, thunk)?);
    // SAFETY: the caller's promise.
    unsafe { write_code(site, &call) }
}

/// Turns the function entry at `entry` into a jump to a thunk that runs `before`,
/// then `prologue`, then resumes at `entry + prologue.len()`.
///
/// # Safety
/// `entry` is mapped title code that no thread runs yet, and no code jumps
/// into the middle of the prologue.
pub unsafe fn hook_entry(entry: usize, prologue: &[u8], before: Before) -> Result<()> {
    if prologue.len() < 5 {
        bail!(
            "a prologue of {} bytes has no room for a jump",
            prologue.len()
        );
    }
    // SAFETY: the caller's mapped code.
    let found = unsafe { std::slice::from_raw_parts(entry as *const u8, prologue.len()) };
    if found != prologue {
        bail!("bytes at {entry:#x} are {found:02x?}, expected {prologue:02x?}");
    }
    let thunk = place(
        entry,
        &before_thunk(before as usize, prologue, entry + prologue.len()),
    )?;
    let mut jump = vec![0xE9];
    jump.extend(rel32(entry + 5, thunk)?);
    jump.resize(prologue.len(), 0x90);
    // SAFETY: the caller's promise.
    unsafe { write_code(entry, &jump) }
}

/// Returns the address of a stub that calls `after`; one per routine, made once.
pub fn after_stub(after: After) -> Result<usize> {
    static MADE: std::sync::Mutex<Vec<(usize, usize)>> = std::sync::Mutex::new(Vec::new());
    static NEAR: AtomicUsize = AtomicUsize::new(0);
    let mut made = MADE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(&(_, stub)) = made.iter().find(|m| m.0 == after as usize) {
        return Ok(stub);
    }
    let near_to = match NEAR.load(Ordering::Relaxed) {
        0 => after as usize,
        n => n,
    };
    let stub = place(near_to, &after_code(after as usize))?;
    NEAR.store(stub, Ordering::Relaxed);
    made.push((after as usize, stub));
    Ok(stub)
}
