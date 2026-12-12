//! Optional diagnostics at the same return boundary as the interval meter.
//! Work on different threads can overlap. These are clues, not a sum.
use crate::framewaits::Call;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

fn threshold() -> u64 {
    static US: OnceLock<u64> = OnceLock::new();
    *US.get_or_init(|| {
        let ms = std::env::var("LARP_HITCH_MS").ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
        ms.saturating_mul(1000)
    })
}

pub(crate) fn enabled() -> bool {
    threshold() != 0
}

static EXECUTE: AtomicU64 = AtomicU64::new(0);
static EVENT: AtomicU64 = AtomicU64::new(0);
static QUEUE: AtomicU64 = AtomicU64::new(0);
static PAGER_NS: AtomicU64 = AtomicU64::new(0);
static SWEEP: AtomicU64 = AtomicU64::new(0);
static DRAIN: AtomicU64 = AtomicU64::new(0);
static FORCED: AtomicU64 = AtomicU64::new(0);

pub(crate) fn call(which: Call, us: u64) {
    let count = match which {
        Call::Execute => &EXECUTE,
        Call::EventWait | Call::EventPoll => &EVENT,
        Call::Wait | Call::Signal => &QUEUE,
        Call::Present => return,
    };
    count.fetch_add(us, Relaxed);
}

pub(crate) fn pager(ns: u64) {
    if enabled() {
        PAGER_NS.fetch_add(ns, Relaxed);
    }
}

pub(crate) fn sweep(us: u64, drain: Option<u64>) {
    SWEEP.fetch_add(us, Relaxed);
    if let Some(wait) = drain {
        DRAIN.fetch_add(wait, Relaxed);
        FORCED.fetch_add(1, Relaxed);
    }
}

#[derive(Default)]
pub(crate) struct Meter {
    since: Option<Instant>,
    lines: u32,
    skipped: u32,
    made: u64,
    misses: u64,
}

impl Meter {
    fn allow(&mut self, now: Instant, elapsed: Option<Duration>, limit: u64) -> bool {
        if self.since.is_none_or(|start| now.duration_since(start) >= Duration::from_secs(1)) {
            if self.skipped != 0 {
                tracing::info!(skipped = self.skipped, "hitch: rate limited");
            }
            self.since = Some(now);
            self.lines = 0;
            self.skipped = 0;
        }
        if limit == 0 || !elapsed.is_some_and(|dt| dt.as_micros() >= u128::from(limit)) {
            return false;
        }
        if self.lines >= 8 {
            self.skipped += 1;
            return false;
        }
        self.lines += 1;
        true
    }

    /// The first frame establishes baselines even if the threshold is tiny.
    /// d is the same interval delta as the profiler's plots.
    pub(crate) fn frame(&mut self, at: Instant, elapsed: Option<Duration>, frame: u64, d: &[f64]) -> bool {
        let [made, _, making, queued] = crate::pipeline::host_counts();
        let new = made.saturating_sub(std::mem::replace(&mut self.made, made));
        let misses = crate::shader_cache::counts().1;
        let translations = misses.saturating_sub(std::mem::replace(&mut self.misses, misses));
        let [execute, event, queue, pager, cleanup, drain, forced] =
            [&EXECUTE, &EVENT, &QUEUE, &PAGER_NS, &SWEEP, &DRAIN, &FORCED].map(|c| c.swap(0, Relaxed));
        let present = crate::framewaits::present_us(at);
        let report = self.allow(at, elapsed, threshold());
        if report || forced != 0 {
            tracing::info!(
                frame, hitch = report, interval_us = elapsed.map(|t| t.as_micros() as u64), present_us = present,
                execute_us = execute, event_us = event, queue_us = queue, pager_us = pager / 1000,
                forced, drain_us = drain, cleanup_us = cleanup,
                draws = d[0] as u64, dispatches = d[1] as u64, dropped = d[2] as u64, submissions = d[3] as u64,
                prepare_us = d[4] as u64, card_wait_us = d[5] as u64, copy_us = d[6] as u64, copy_bytes = d[7] as u64,
                readback_us = d[8] as u64, readback_bytes = d[9] as u64, pso_new = new, making, queued, translations,
                "hitch: title present"
            );
        }
        report
    }
}

#[test]
fn first_frame_threshold_and_rate_limit() {
    let mut meter = Meter::default();
    let t = Instant::now();
    let dt = Some(Duration::from_micros(40_000));
    assert!(!meter.allow(t, None, 1));
    assert!(!meter.allow(t, dt, 0));
    assert!(!meter.allow(t, dt, 40_001));
    for _ in 0..8 {
        assert!(meter.allow(t, dt, 40_000));
    }
    assert!(!meter.allow(t, dt, 40_000));
    assert!(meter.allow(t + Duration::from_secs(1), dt, 40_000));
}
