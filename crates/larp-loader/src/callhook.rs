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

/// Saved full 256-bit AVX registers (`ymm0..=ymm15`) and key pointer registers
/// passed to an [`XmmHook`] callback. Mutating `ymm` updates the registers
/// restored on exit (for example [`XmmRegs::set_xmm_f32`] writes the scalar
/// float and zeroes bits `255:32`, matching `vmovss` semantics); all GPRs,
/// flags, and untouched 256-bit YMM registers are preserved verbatim.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct XmmRegs {
    pub ymm: [[u8; 32]; 16],
    pub rcx: u64,
    pub rdx: u64,
    pub rsi: u64,
    pub rdi: u64,
    pub r12: u64,
    pub r14: u64,
    pub rbx: u64,
}

impl XmmRegs {
    pub fn xmm_f32(&self, reg: usize) -> f32 {
        f32::from_le_bytes([
            self.ymm[reg][0],
            self.ymm[reg][1],
            self.ymm[reg][2],
            self.ymm[reg][3],
        ])
    }

    pub fn set_xmm_f32(&mut self, reg: usize, value: f32) {
        self.ymm[reg] = [0; 32];
        self.ymm[reg][..4].copy_from_slice(&value.to_le_bytes());
    }

    /// Updates only the low 32-bit scalar lane (`bits 31:0`), preserving
    /// bits `255:32` produced by an already-executed instruction (such as `vmulss`).
    pub fn set_xmm_f32_low(&mut self, reg: usize, value: f32) {
        self.ymm[reg][..4].copy_from_slice(&value.to_le_bytes());
    }
}

/// Called before the hooked code, with the saved registers.
pub type Before = unsafe extern "C" fn(*mut Regs);
/// Called with saved full 256-bit `ymm0..=ymm15` and key GPRs; may update `ymm`.
pub type XmmHook = unsafe extern "C" fn(*mut XmmRegs);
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

/// The thunk: optionally runs `prefix_replaced`, saves volatile GPRs/flags and
/// all sixteen full 256-bit AVX registers (`ymm0..=ymm15`), aligns `rsp` to 32
/// bytes, runs `vzeroupper` before calling `cb(&mut XmmRegs)`, reloads all
/// sixteen `ymm0..=ymm15` (reflecting any mutations made through `XmmRegs`),
/// restores GPRs/flags, and jumps to `resume`.
fn xmm_thunk(cb: usize, prefix_replaced: &[u8], resume: usize) -> Vec<u8> {
    let mut c = Vec::with_capacity(420);
    c.extend_from_slice(prefix_replaced);
    c.extend_from_slice(&[
        0x9C, 0x50, 0x51, 0x52, 0x41, 0x50, 0x41, 0x51, 0x41, 0x52, 0x41, 0x53,
        0x55,                                     // push rbp
        0x48, 0x89, 0xE5,                         // mov rbp, rsp
        0x48, 0x83, 0xE4, 0xE0,                   // and rsp, -32
        0x48, 0x81, 0xEC, 0x60, 0x02, 0x00, 0x00, // sub rsp, 0x260 (0x20 shadow + 0x238 XmmRegs + 0x08 pad)
    ]);
    // Save full 256-bit ymm0..=ymm15 at [rsp + 0x20 + 0x20 * y].
    for y in 0..16u8 {
        let vex2 = if y < 8 { 0xFE } else { 0x7E };
        let modrm = 0x84 | ((y & 7) << 3);
        let disp = (0x20u32 + 0x20 * u32::from(y)).to_le_bytes();
        c.extend_from_slice(&[0xC5, vex2, 0x7F, modrm, 0x24]); // vmovdqu [rsp + disp32], ymmN
        c.extend_from_slice(&disp);
    }
    // Saved on rbp frame: +0x00=rbp, +0x08=r11, +0x10=r10, +0x18=r9, +0x20=r8,
    // +0x28=rdx, +0x30=rcx, +0x38=rax, +0x40=flags.
    c.extend_from_slice(&[
        0x48, 0x8B, 0x45, 0x30,                         // mov rax, [rbp + 0x30] (rcx)
        0x48, 0x89, 0x84, 0x24, 0x20, 0x02, 0x00, 0x00, // mov [rsp + 0x220], rax
        0x48, 0x8B, 0x45, 0x28,                         // mov rax, [rbp + 0x28] (rdx)
        0x48, 0x89, 0x84, 0x24, 0x28, 0x02, 0x00, 0x00, // mov [rsp + 0x228], rax
        0x48, 0x89, 0xB4, 0x24, 0x30, 0x02, 0x00, 0x00, // mov [rsp + 0x230], rsi
        0x48, 0x89, 0xBC, 0x24, 0x38, 0x02, 0x00, 0x00, // mov [rsp + 0x238], rdi
        0x4C, 0x89, 0xA4, 0x24, 0x40, 0x02, 0x00, 0x00, // mov [rsp + 0x240], r12
        0x4C, 0x89, 0xB4, 0x24, 0x48, 0x02, 0x00, 0x00, // mov [rsp + 0x248], r14
        0x48, 0x89, 0x9C, 0x24, 0x50, 0x02, 0x00, 0x00, // mov [rsp + 0x250], rbx
        0x48, 0x8D, 0x4C, 0x24, 0x20,                   // lea rcx, [rsp + 0x20]
        0xC5, 0xF8, 0x77,                               // vzeroupper
        0x48, 0xB8,                                     // mov rax, cb
    ]);
    c.extend_from_slice(&(cb as u64).to_le_bytes());
    c.extend_from_slice(&[0xFF, 0xD0]); // call rax
    // Restore all sixteen 256-bit ymm0..=ymm15 from [rsp + 0x20 + 0x20 * y].
    for y in 0..16u8 {
        let vex2 = if y < 8 { 0xFE } else { 0x7E };
        let modrm = 0x84 | ((y & 7) << 3);
        let disp = (0x20u32 + 0x20 * u32::from(y)).to_le_bytes();
        c.extend_from_slice(&[0xC5, vex2, 0x6F, modrm, 0x24]); // vmovdqu ymmN, [rsp + disp32]
        c.extend_from_slice(&disp);
    }
    c.extend_from_slice(&[
        0x48, 0x89, 0xEC, // mov rsp, rbp
        0x5D,             // pop rbp
        0x41, 0x5B, 0x41, 0x5A, 0x41, 0x59, 0x41, 0x58, 0x5A, 0x59, 0x58, 0x9D,
        0xFF, 0x25, 0x00, 0x00, 0x00, 0x00, // jmp [rip]
    ]);
    c.extend_from_slice(&(resume as u64).to_le_bytes());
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

/// Redirects the `call target` at `site` to a thunk that calls `cb(&mut XmmRegs)`
/// before jumping to `target`.
///
/// # Safety
/// `site` is mapped title code that no thread runs yet.
pub unsafe fn redirect_call_xmm(site: usize, target: usize, cb: XmmHook) -> Result<()> {
    // SAFETY: the caller's mapped code.
    let found = unsafe { std::slice::from_raw_parts(site as *const u8, 5) };
    if !is_call_to(found, site, target) {
        bail!("bytes at {site:#x} are {found:02x?}, not a call to {target:#x}");
    }
    let thunk = place(site, &xmm_thunk(cb as usize, &[], target))?;
    let mut call = vec![0xE8];
    call.extend(rel32(site + 5, thunk)?);
    // SAFETY: the caller's promise.
    unsafe { write_code(site, &call) }
}

/// Replaces `expected` (>= 5 bytes, no interior branch targets) at `site` with a
/// jump to a thunk that optionally executes `expected` first (only valid when
/// `expected` has no RIP-relative operands), runs `cb(&mut XmmRegs)`, and
/// resumes at `site + expected.len()`.
///
/// # Safety
/// `site` is mapped title code that no thread runs yet, no branch lands inside
/// `site + 1 .. site + expected.len()`, and `run_replaced` is false whenever
/// `expected` uses RIP-relative addressing.
pub unsafe fn hook_xmm_site(
    site: usize,
    expected: &[u8],
    run_replaced: bool,
    cb: XmmHook,
) -> Result<()> {
    if expected.len() < 5 {
        bail!("site of {} bytes has no room for a jump", expected.len());
    }
    // SAFETY: the caller's mapped code.
    let found = unsafe { std::slice::from_raw_parts(site as *const u8, expected.len()) };
    if found != expected {
        bail!("bytes at {site:#x} are {found:02x?}, expected {expected:02x?}");
    }
    let prefix = if run_replaced { expected } else { &[] };
    let thunk = place(site, &xmm_thunk(cb as usize, prefix, site + expected.len()))?;
    let mut jump = vec![0xE9];
    jump.extend(rel32(site + 5, thunk)?);
    jump.resize(expected.len(), 0x90);
    // SAFETY: the caller's promise.
    unsafe { write_code(site, &jump) }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xmm_regs_layout_matches_thunk_offsets() {
        assert_eq!(std::mem::size_of::<XmmRegs>(), 0x238);
        assert_eq!(std::mem::offset_of!(XmmRegs, ymm), 0x000);
        assert_eq!(std::mem::offset_of!(XmmRegs, rcx), 0x200);
        assert_eq!(std::mem::offset_of!(XmmRegs, rdx), 0x208);
        assert_eq!(std::mem::offset_of!(XmmRegs, rsi), 0x210);
        assert_eq!(std::mem::offset_of!(XmmRegs, rdi), 0x218);
        assert_eq!(std::mem::offset_of!(XmmRegs, r12), 0x220);
        assert_eq!(std::mem::offset_of!(XmmRegs, r14), 0x228);
        assert_eq!(std::mem::offset_of!(XmmRegs, rbx), 0x230);

        let mut regs = XmmRegs {
            ymm: [[0x5Au8; 32]; 16],
            rcx: 0,
            rdx: 0,
            rsi: 0,
            rdi: 0,
            r12: 0,
            r14: 0,
            rbx: 0,
        };
        regs.set_xmm_f32_low(2, 0.75);
        assert_eq!(regs.xmm_f32(2), 0.75);
        assert_eq!(&regs.ymm[2][4..], &[0x5Au8; 28]);
    }

    #[test]
    fn xmm_hooks_update_target_xmm_and_preserve_registers() {
        use std::sync::atomic::{AtomicU64, Ordering};

        static SEEN_RSI: AtomicU64 = AtomicU64::new(0);
        static SEEN_RBX: AtomicU64 = AtomicU64::new(0);
        static SEEN_RCX: AtomicU64 = AtomicU64::new(0);
        static SEEN_R12: AtomicU64 = AtomicU64::new(0);

        unsafe extern "C" fn bump_xmm0(regs: *mut XmmRegs) {
            // SAFETY: thunk passes a valid stack-allocated XmmRegs.
            let r = unsafe { &mut *regs };
            SEEN_RSI.store(r.rsi, Ordering::Relaxed);
            SEEN_RBX.store(r.rbx, Ordering::Relaxed);
            r.set_xmm_f32(0, r.xmm_f32(0) * 4.0);
        }

        unsafe extern "C" fn load_const_xmm3(regs: *mut XmmRegs) {
            // SAFETY: thunk passes a valid stack-allocated XmmRegs.
            let r = unsafe { &mut *regs };
            SEEN_RCX.store(r.rcx, Ordering::Relaxed);
            r.set_xmm_f32(3, 16384.0);
        }

        unsafe extern "C" fn clamp_call_xmm2(regs: *mut XmmRegs) {
            // SAFETY: thunk passes a valid stack-allocated XmmRegs.
            let r = unsafe { &mut *regs };
            SEEN_R12.store(r.r12, Ordering::Relaxed);
            r.set_xmm_f32(2, r.xmm_f32(2).max(0.1));
        }

        unsafe extern "system" fn callee_returns_xmm2(_a: u64, _b: u64, zoom: f32) -> f32 {
            zoom
        }

        let page = crate::tls::near(callee_returns_xmm2 as *const () as usize, 0).unwrap();
        let base = page as usize;

        // Function A (inline load with run_replaced=true):
        //   push rsi; push rbx; mov rsi, rcx; mov rbx, rdx; movss xmm0, [rsi]; nop; pop rbx; pop rsi; ret
        //   site at +8: F3 0F 10 06 (4 bytes) -> pad with 1 NOP to 5 bytes: F3 0F 10 06 90
        let fn_a: [u8; 16] = [
            0x56,                   // push rsi
            0x53,                   // push rbx
            0x48, 0x89, 0xCE,       // mov rsi, rcx
            0x48, 0x89, 0xD3,       // mov rbx, rdx
            0xF3, 0x0F, 0x10, 0x06, // movss xmm0, [rsi]
            0x90,                   // nop
            0x5B,                   // pop rbx
            0x5E,                   // pop rsi
            0xC3,                   // ret
        ];
        // Function B (replaced load with run_replaced=false):
        //   rcx = tag, rdx = in_ymm7 (32B), r8 = out_ymm7 (32B), r9 = out_ymm3 (32B)
        //   Preserves Win64 callee-saved xmm7 on the stack, loads the full 256-bit
        //   pattern into ymm7 and ymm3, runs the replaced 8-byte slot writing
        //   ymm3 = 16384.0f (zeroing bits 255:32), stores ymm7 -> [r8] and
        //   ymm3 -> [r9], runs vzeroupper, restores xmm7, and returns.
        let fn_b: [u8; 49] = [
            0x48, 0x83, 0xEC, 0x18,                         // sub rsp, 0x18
            0xF3, 0x0F, 0x7F, 0x3C, 0x24,                   // movdqu [rsp], xmm7
            0xC5, 0xFE, 0x6F, 0x3A,                         // vmovdqu ymm7, [rdx]
            0xC5, 0xFE, 0x6F, 0x1A,                         // vmovdqu ymm3, [rdx]
            0x0F, 0x57, 0xDB, 0x90, 0x90, 0x90, 0x90, 0x90, // +17: 8 bytes replaced without running
            0xC4, 0xC1, 0x7E, 0x7F, 0x38,                   // vmovdqu [r8], ymm7
            0xC4, 0xC1, 0x7E, 0x7F, 0x19,                   // vmovdqu [r9], ymm3
            0xC5, 0xF8, 0x77,                               // vzeroupper
            0xF3, 0x0F, 0x6F, 0x3C, 0x24,                   // movdqu xmm7, [rsp]
            0x48, 0x83, 0xC4, 0x18,                         // add rsp, 0x18
            0xC3, 0x90,                                     // ret; nop
        ];
        // Function C (redirect_call_xmm):
        //   push r12; sub rsp, 0x20; mov r12, rcx; call callee_returns_xmm2; add rsp, 0x20; pop r12; ret
        let fn_c_off = 0x100usize;
        let call_site_addr = base + fn_c_off + 9;
        let rel = rel32(call_site_addr + 5, callee_returns_xmm2 as *const () as usize).unwrap();
        let mut fn_c = vec![
            0x41, 0x54,             // push r12
            0x48, 0x83, 0xEC, 0x20, // sub rsp, 0x20
            0x49, 0x89, 0xCC,       // mov r12, rcx
            0xE8,                   // call rel32
        ];
        fn_c.extend_from_slice(&rel);
        fn_c.extend_from_slice(&[
            0x48, 0x83, 0xC4, 0x20, // add rsp, 0x20
            0x41, 0x5C,             // pop r12
            0xC3,                   // ret
        ]);

        // SAFETY: freshly allocated 4096-byte page owned by this test.
        unsafe {
            std::ptr::copy_nonoverlapping(fn_a.as_ptr(), page, fn_a.len());
            std::ptr::copy_nonoverlapping(fn_b.as_ptr(), page.add(0x80), fn_b.len());
            std::ptr::copy_nonoverlapping(fn_c.as_ptr(), page.add(fn_c_off), fn_c.len());
            let mut old = 0;
            assert_ne!(VirtualProtect(page as _, 4096, PAGE_EXECUTE_READ, &mut old), 0);

            hook_xmm_site(base + 8, &fn_a[8..13], true, bump_xmm0).unwrap();
            hook_xmm_site(base + 0x80 + 17, &fn_b[17..25], false, load_const_xmm3).unwrap();
            redirect_call_xmm(
                call_site_addr,
                callee_returns_xmm2 as *const () as usize,
                clamp_call_xmm2,
            )
            .unwrap();

            let val: f32 = 0.05;
            let f_a: unsafe extern "system" fn(*const f32, u64) -> f32 = std::mem::transmute(base);
            assert_eq!(f_a(&val, 0xCAFE_BABE_1234_5678), 0.2);
            assert_eq!(SEEN_RSI.load(Ordering::Relaxed), (&val as *const f32) as u64);
            assert_eq!(SEEN_RBX.load(Ordering::Relaxed), 0xCAFE_BABE_1234_5678);

            let pattern: [u8; 32] = std::array::from_fn(|i| 0xA0u8.wrapping_add(i as u8));
            let mut out_ymm7 = [0u8; 32];
            let mut out_ymm3 = [0xFFu8; 32];
            let f_b: unsafe extern "system" fn(u64, *const u8, *mut u8, *mut u8) =
                std::mem::transmute(base + 0x80);
            f_b(0xDEAD_BEEF, pattern.as_ptr(), out_ymm7.as_mut_ptr(), out_ymm3.as_mut_ptr());
            assert_eq!(SEEN_RCX.load(Ordering::Relaxed), 0xDEAD_BEEF);
            // Full 256-bit YMM7 (including upper 128 bits) must survive the Rust callback.
            assert_eq!(out_ymm7, pattern);
            // Replaced load sets scalar f32 and zeroes bits 255:32, matching `vmovss`.
            assert_eq!(&out_ymm3[..4], &16384.0f32.to_le_bytes());
            assert_eq!(&out_ymm3[4..], &[0u8; 28]);

            let f_c: unsafe extern "system" fn(u64, u64, f32) -> f32 =
                std::mem::transmute(base + fn_c_off);
            assert_eq!(f_c(0x1234_5678, 0, 0.05), 0.1);
            assert_eq!(SEEN_R12.load(Ordering::Relaxed), 0x1234_5678);
            assert_eq!(f_c(0x1234_5678, 0, 0.25), 0.25);
        }
    }
}
