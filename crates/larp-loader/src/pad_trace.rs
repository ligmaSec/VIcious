//! Per-frame instrumentation for PS5-parity work. Off unless `LARP_PAD_TRACE=1`.
//!
//! Lines go to the `pad_trace` target, one per event, so they can be
//! grepped apart from the rest of the log:
//! - `title`: the title's raw motor request (slot 0, 16-bit per motor)
//! - `split`: the PS5 split of one single-strength rumble call (strength, emitter id, large, small)
//! - `wire`: the motor and trigger bytes actually written to the pad
//! - `haptics`: peak and RMS of each PadHaptics frame, per channel

use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

static ON: LazyLock<bool> =
    LazyLock::new(|| crate::sony_pad::env_var("PAD_TRACE").is_some_and(|v| v.trim() == "1"));
static START: LazyLock<Instant> = LazyLock::new(Instant::now);
static EVENTS: AtomicU64 = AtomicU64::new(0);

/// Whether tracing is on. Callers check this before doing any work.
pub fn on() -> bool {
    *ON
}

fn stamp() -> f64 {
    EVENTS.fetch_add(1, Ordering::Relaxed);
    START.elapsed().as_secs_f64() * 1000.0
}

/// The title's raw motor request for slot 0, before any PS5 path.
pub fn title(low: u16, high: u16) {
    if !on() {
        return;
    }
    tracing::info!(target: "pad_trace", kind = "title", t_ms = format_args!("{:.2}", stamp()), low, high);
}

/// One split of a single-strength rumble call on the PS5 curve.
pub fn split(strength: f32, id: u32, large: f32, small: f32) {
    if !on() {
        return;
    }
    tracing::info!(
        target: "pad_trace",
        kind = "split",
        t_ms = format_args!("{:.2}", stamp()),
        id = format_args!("{id:#x}"),
        strength = format_args!("{strength:.4}"),
        large = format_args!("{large:.4}"),
        small = format_args!("{small:.4}"),
    );
}

/// The bytes written to the pad in one report.
pub fn wire(out: &crate::sony_pad::Output, low: u8, high: u8, rumble_sent: bool) {
    if !on() {
        return;
    }
    tracing::info!(
        target: "pad_trace",
        kind = "wire",
        t_ms = format_args!("{:.2}", stamp()),
        large_motor = low,
        small_motor = high,
        rumble_sent,
        left_trigger = ?out.triggers[0],
        right_trigger = ?out.triggers[1],
        light_bar = ?out.light_bar,
    );
}

/// Peak and RMS of one PadHaptics frame, per channel.
pub fn haptics(left: &[f32], right: &[f32]) {
    if !on() {
        return;
    }
    fn stats(s: &[f32]) -> (f32, f32) {
        let peak = s.iter().fold(0.0f32, |m, v| m.max(v.abs()));
        let rms = if s.is_empty() {
            0.0
        } else {
            (s.iter().map(|v| v * v).sum::<f32>() / s.len() as f32).sqrt()
        };
        (peak, rms)
    }
    let (lp, lr) = stats(left);
    let (rp, rr) = stats(right);
    tracing::info!(
        target: "pad_trace",
        kind = "haptics",
        t_ms = format_args!("{:.2}", stamp()),
        left_peak = format_args!("{lp:.4}"),
        left_rms = format_args!("{lr:.4}"),
        right_peak = format_args!("{rp:.4}"),
        right_rms = format_args!("{rr:.4}"),
    );
}
