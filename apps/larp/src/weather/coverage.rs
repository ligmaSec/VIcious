//! Optional A/B test of the rain coverage input proposed in Larpcity #5618.
//! Change only a single upload copy. The simulation owns the original bytes.
use super::{At, DateTime, WeatherEvalOut, get, snapshot, trial_clock, weather_tables_ready};
use larp_loader::callhook::{Regs, redirect_call};
use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

const SIZE: usize = 0xd60;
const OFFSET: usize = 0x82c;
static BLOCK: AtomicUsize = AtomicUsize::new(0);
static BOOST: AtomicBool = AtomicBool::new(false);
static ACTIVE: AtomicBool = AtomicBool::new(false);
static SAMPLE: AtomicU64 = AtomicU64::new(0);
static CALLS: AtomicU64 = AtomicU64::new(0);

#[repr(align(16))]
struct Scratch(UnsafeCell<[u8; SIZE]>);
thread_local! {
    static COPY: Scratch = const { Scratch(UnsafeCell::new([0; SIZE])) };
}

fn wet(free: bool, cur: WeatherEvalOut) -> bool {
    free && (0.0..=1.0).contains(&cur.interp)
        && ((cur.interp < 1.0 && matches!(cur.prev_type, 60 | 61))
            || (cur.interp > 0.0 && matches!(cur.next_type, 60 | 61)))
}

pub(super) fn reset() {
    ACTIVE.store(false, Ordering::Release);
}

/// Called by the schedule thread only. Render callbacks do not walk the
/// weather tables or call the game's preset functions.
pub(super) unsafe fn update(t: &At) {
    if !BOOST.load(Ordering::Relaxed) {
        return;
    }
    let g = &t.w.globals;
    let active = unsafe {
        weather_tables_ready(t) && trial_clock(&get::<DateTime>(t.g(g.clock)))
            && wet(snapshot(t).free_roam(), get(t.g(g.current)))
    };
    ACTIVE.store(active, Ordering::Release);
}

/// The checked call constructs a stack descriptor for a synchronous copy.
/// Its next use overwrites the source pointer before submitting it again.
unsafe fn prepare(desc: *mut u8, block: usize, active: bool) -> Option<(f32, f32)> {
    if desc.is_null() || block == 0 {
        return None;
    }
    // SAFETY: the matched instructions initialize all four descriptor fields.
    unsafe {
        let src = desc.add(8).cast::<usize>();
        if desc.cast::<u32>().read_unaligned() != 1
            || src.read_unaligned() != block
            || desc.add(16).cast::<usize>().read_unaligned() != SIZE
            || desc.add(24).cast::<usize>().read_unaligned() != 0
        {
            return None;
        }
        let base = block as *const u8;
        let raw = base.add(OFFSET).cast::<f32>().read_unaligned();
        if active && raw > 0.0 && raw < 1.0 {
            let value = raw.sqrt();
            // The upload copies the bytes on this thread before returning.
            // If TLS is unavailable, pass the original through unchanged.
            if COPY.try_with(|buf| {
                let out = buf.0.get().cast::<u8>();
                std::ptr::copy_nonoverlapping(base, out, SIZE);
                out.add(OFFSET).cast::<f32>().write_unaligned(value);
                src.write_unaligned(out as usize);
            }).is_ok() {
                return Some((raw, value));
            }
        }
        Some((raw, raw))
    }
}

unsafe extern "C" fn before(regs: *mut Regs) {
    let block = BLOCK.load(Ordering::Acquire);
    let active = ACTIVE.load(Ordering::Acquire);
    // SAFETY: only installed on this build's verified descriptor setup and call.
    if let Some((raw, sent)) = unsafe { prepare((*regs).r8 as *mut u8, block, active) } {
        SAMPLE.store((u64::from(raw.to_bits()) << 32) | u64::from(sent.to_bits()), Ordering::Relaxed);
        CALLS.fetch_add(1, Ordering::Release);
    }
}

pub(super) fn report() {
    if BLOCK.load(Ordering::Relaxed) == 0 {
        return;
    }
    let uploads = CALLS.swap(0, Ordering::Acquire);
    if uploads == 0 {
        tracing::info!("weather: no matching coverage upload since last report");
        return;
    }
    let pair = SAMPLE.load(Ordering::Relaxed);
    let raw = f32::from_bits((pair >> 32) as u32);
    let sent = f32::from_bits(pair as u32);
    tracing::info!(uploads, raw, sent, "weather: latest coverage upload");
}

pub(super) fn install(t: &At) {
    let Ok(mode) = std::env::var("LARP_WEATHER_COVERAGE") else { return };
    let boost = match mode.as_str() {
        "observe" => false,
        "boost" => true,
        "" | "0" | "off" => return,
        _ => {
            tracing::warn!("weather: expected LARP_WEATHER_COVERAGE=observe or boost, disabled");
            return;
        }
    };
    let c = t.w.coverage;
    for &(rva, bytes) in c.checks {
        // SAFETY: the build's hash selects only mapped code ranges before launch.
        if unsafe { std::slice::from_raw_parts(t.g(rva) as *const u8, bytes.len()) } != bytes {
            tracing::warn!("weather: coverage disabled, unexpected code at +{rva:#x}");
            return;
        }
    }
    // SAFETY: checked above. The loader also verifies the CALL destination.
    if let Err(e) = unsafe { redirect_call(t.g(c.site), t.g(c.upload), before) } {
        tracing::warn!("weather: coverage disabled, {e}");
        return;
    }
    BOOST.store(boost, Ordering::Relaxed);
    BLOCK.store(t.g(c.block), Ordering::Release);
    tracing::info!(%mode, "weather: rain coverage trial installed");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_contributing_free_roam_wet_type() {
        let mut cur = WeatherEvalOut { prev_type: 59, next_type: 61, interp: 0.0 };
        assert!(!wet(true, cur));
        cur.interp = 0.5;
        assert!(wet(true, cur));
        assert!(!wet(false, cur));
        cur.next_type = 52;
        assert!(!wet(true, cur));
        cur.prev_type = 60;
        assert!(wet(true, cur));
        for v in [1.0, -0.1, f32::NAN] {
            cur.interp = v;
            assert!(!wet(true, cur));
        }
    }

    #[test]
    fn only_the_private_copy_changes_and_only_at_the_checked_offset() {
        let mut buf = [0x55u8; SIZE];
        let block = buf.as_ptr() as usize;
        let mut desc = [1usize, block, SIZE, 0];
        let ptr = desc.as_mut_ptr().cast();
        for v in [0.0f32, 1.0, -0.01, 1.2, f32::INFINITY, f32::NAN] {
            buf[OFFSET..OFFSET + 4].copy_from_slice(&v.to_ne_bytes());
            assert_eq!(unsafe { prepare(ptr, block, true) }.unwrap().1.to_bits(), v.to_bits());
            assert_eq!(desc[1], block);
        }
        buf[OFFSET..OFFSET + 4].copy_from_slice(&0.6f32.to_ne_bytes());
        let original = buf;
        assert_eq!(unsafe { prepare(ptr, block, false) }, Some((0.6, 0.6)));
        assert_eq!(desc[1], block);
        for i in 0..4 {
            desc[i] ^= 1;
            assert_eq!(unsafe { prepare(ptr, block, true) }, None);
            desc[i] ^= 1;
        }
        assert_eq!(unsafe { prepare(ptr, block, true) }, Some((0.6, 0.6f32.sqrt())));
        assert_eq!(buf, original);
        let mut expected = original;
        expected[OFFSET..OFFSET + 4].copy_from_slice(&0.6f32.sqrt().to_ne_bytes());
        assert_ne!(desc[1], block);
        assert_eq!(unsafe { (desc[1] as *const [u8; SIZE]).read() }, expected);
    }
}
