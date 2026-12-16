//! CPU time belongs to a thread, not to the wall interval between frame tokens.
//! Keep the sampling independent of the low latency provider and its counters.
use super::ring::SpscRing;
use super::GENERATION;
#[cfg(test)]
use super::Mode;
use std::cell::Cell;
use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

pub(crate) enum Role {
    Game,
    Render,
    Submit,
}
pub(super) static FRAMES: AtomicU64 = AtomicU64::new(0);
static BUSY: Mutex<[Option<(Instant, f32, u32)>; 3]> = Mutex::new([None; 3]);

fn detailed() -> bool {
    super::super::visible().has_hud_detailed()
}

pub(crate) fn thread(role: Role) {
    if !detailed() {
        return;
    }
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::{GetCurrentThread, GetThreadTimes};
    type Sample = Option<(Instant, u64, u64, u32)>;
    thread_local! { static LAST: [Cell<Sample>;3] = const { [const { Cell::new(None) };3] }; }
    let i = role as usize;
    LAST.with(|all| {
        let old = all[i].get();
        let now = Instant::now();
        if old.is_some_and(|(at, ..)| now.duration_since(at) < Duration::from_millis(500)) {
            return;
        }
        let t = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let (mut created, mut exited, mut kernel, mut user) = (t, t, t, t);
        // SAFETY: pseudo-handle for this thread only and four valid out parameters.
        if unsafe {
            GetThreadTimes(
                GetCurrentThread(),
                &mut created,
                &mut exited,
                &mut kernel,
                &mut user,
            )
        } == 0
        {
            return;
        }
        let ticks = |v: FILETIME| u64::from(v.dwLowDateTime) | (u64::from(v.dwHighDateTime) << 32);
        let cpu = ticks(kernel) + ticks(user);
        let frames = FRAMES.load(Relaxed);
        let generation = GENERATION.load(Relaxed);
        all[i].set(Some((now, cpu, frames, generation)));
        if let Some((at, before, f, g)) = old
            && g == generation
            && frames > f
            && cpu >= before
            && now.duration_since(at) < Duration::from_secs(2)
        {
            let ms = (cpu - before) as f32 / 10_000.0 / (frames - f) as f32;
            BUSY.lock().unwrap_or_else(|e| e.into_inner())[i] = Some((now, ms, g));
        }
    })
}

pub(super) fn busy() -> [Option<f32>; 3] {
    BUSY.lock().unwrap_or_else(|e| e.into_inner()).map(|v| {
        v.filter(|(at, _, g)| {
            at.elapsed() < Duration::from_secs(2) && *g == GENERATION.load(Relaxed)
        })
        .map(|(_, ms, _)| ms)
    })
}

#[derive(Clone, Copy)]
struct ReturnSample {
    at: Instant,
    generation: u32,
    break_seq: u64,
    wait_ms: f32,
    late: u64,
    dropped: u64,
}

#[derive(Clone, Copy)]
struct WakeSample {
    at: Instant,
    generation: u32,
    delay_ms: f32,
}

// Single-producer serialization invariant: `RETURN_RING` is pushed exclusively
// by the active presenter (`Host::present` when local FG is off, or under the
// `PRESENTING` lock after `switch()` transfers ownership when local FG is on);
// `WAKE_RING` is pushed exclusively by the single `larp-frame-pacer` thread.
static RETURN_RING: SpscRing<ReturnSample, 2048> = SpscRing::new();
static WAKE_RING: SpscRing<WakeSample, 2048> = SpscRing::new();
// Monotonic discontinuity counter so mode transitions never fabricate a false gap.
static BREAK_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Default)]
struct Stream {
    generation: u32,
    break_seq: u64,
    last: Option<Instant>,
    gaps: VecDeque<(Instant, f32, f32, u64, u64)>,
    wakes: VecDeque<(Instant, f32)>,
}
static OUTPUT: Mutex<Option<Stream>> = Mutex::new(None);

pub(super) fn break_interval() {
    BREAK_SEQ.fetch_add(1, Relaxed);
}

/// Lock-free, allocation-free Present return recorder using caller's visibility snapshot.
pub(crate) fn returned_with_vis(vis: super::super::Visible, wait: Duration, late: u64, dropped: u64) {
    if !vis.has_hud_detailed() {
        return;
    }
    let _ = RETURN_RING.try_push(ReturnSample {
        at: Instant::now(),
        generation: GENERATION.load(Relaxed),
        break_seq: BREAK_SEQ.load(Relaxed),
        wait_ms: wait.as_secs_f32() * 1000.0,
        late,
        dropped,
    });
}

/// Lock-free, allocation-free pacer wake recorder using caller's visibility snapshot.
pub(crate) fn woke_with_vis(vis: super::super::Visible, delay: Duration) {
    if !vis.has_hud_detailed() {
        return;
    }
    let _ = WAKE_RING.try_push(WakeSample {
        at: Instant::now(),
        generation: GENERATION.load(Relaxed),
        delay_ms: delay.as_secs_f32() * 1000.0,
    });
}

#[cfg(test)]
pub(crate) fn returned(wait: Duration, late: u64, dropped: u64) {
    returned_with_vis(super::super::visible(), wait, late, dropped);
}

#[derive(Default)]
pub(super) struct Delivery {
    pub gaps: Vec<f32>,
    pub waits: Vec<f32>,
    pub wakes: Vec<f32>,
    pub late: u64,
    pub dropped: u64,
}

fn drain_into_stream(s: &mut Stream, cur_gen: u32) -> Instant {
    if s.generation != cur_gen {
        *s = Stream {
            generation: cur_gen,
            break_seq: BREAK_SEQ.load(Relaxed),
            ..Default::default()
        };
    }
    let _ = RETURN_RING.drain(|ev, discontinuous| {
        if ev.generation != cur_gen {
            return;
        }
        if discontinuous || ev.break_seq != s.break_seq {
            s.break_seq = ev.break_seq;
            s.last = Some(ev.at);
            return;
        }
        if let Some(at) = s.last.replace(ev.at) {
            let dt = ev.at.saturating_duration_since(at).as_secs_f32();
            if dt > 1.0 {
                s.gaps.clear();
                s.wakes.clear();
                return;
            }
            if s.gaps.len() == 4096 {
                s.gaps.pop_front();
            }
            s.gaps.push_back((ev.at, dt * 1000.0, ev.wait_ms, ev.late, ev.dropped));
        }
    });
    let _ = WAKE_RING.drain(|ev, _| {
        if ev.generation != cur_gen {
            return;
        }
        if s.wakes.len() == 4096 {
            s.wakes.pop_front();
        }
        s.wakes.push_back((ev.at, ev.delay_ms));
    });
    let now = Instant::now();
    let old = |t| now.saturating_duration_since(t) > Duration::from_secs(6);
    while s.gaps.front().is_some_and(|v| old(v.0)) {
        s.gaps.pop_front();
    }
    while s.wakes.front().is_some_and(|v| old(v.0)) {
        s.wakes.pop_front();
    }
    now
}

/// Drain and prune both delivery/wake rings on every detailed HUD worker tick
/// (Standard, Full, Slim, Pacing, Threads, Ribbon, Combined) so `RETURN_RING`
/// never fills silently while non-Pacing detailed views are displayed.
pub(super) fn drain_delivery() {
    let cur_gen = GENERATION.load(Relaxed);
    let mut held = OUTPUT.lock().unwrap_or_else(|e| e.into_inner());
    let s = held.get_or_insert_with(|| Stream {
        generation: cur_gen,
        ..Default::default()
    });
    let _ = drain_into_stream(s, cur_gen);
}

/// Drains lock-free delivery/wake rings on the off-thread HUD worker and returns
/// the active 6-second pacing window.
pub(super) fn delivery() -> Delivery {
    let mut d = Delivery::default();
    let cur_gen = GENERATION.load(Relaxed);
    let mut held = OUTPUT.lock().unwrap_or_else(|e| e.into_inner());
    let s = held.get_or_insert_with(|| Stream {
        generation: cur_gen,
        ..Default::default()
    });
    let now = drain_into_stream(s, cur_gen);
    if s.last
        .is_none_or(|t| now.saturating_duration_since(t) > Duration::from_secs(1))
    {
        return d;
    }
    for &(_, ms, w, _, _) in &s.gaps {
        d.gaps.push(ms);
        d.waits.push(w);
    }
    d.wakes.extend(s.wakes.iter().map(|v| v.1));
    if let (Some(a), Some(b)) = (s.gaps.front(), s.gaps.back()) {
        d.late = b.3.saturating_sub(a.3);
        d.dropped = b.4.saturating_sub(a.4);
    }
    d
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::overlay::perf;

    #[test]
    fn compact_dwell_does_not_make_a_present_gap() {
        perf::select(Mode::Full as u8);
        let generation = GENERATION.load(Relaxed);
        returned(Duration::ZERO, 0, 0);
        returned(Duration::ZERO, 0, 0);
        assert_eq!(delivery().gaps.len(), 1);
        perf::select(Mode::Bar as u8);
        returned(Duration::ZERO, 0, 0);
        perf::select(Mode::Full as u8);
        returned(Duration::ZERO, 0, 0);
        assert_eq!(delivery().gaps.len(), 1);
        returned(Duration::ZERO, 0, 0);
        assert_eq!(delivery().gaps.len(), 2);
        assert_eq!(GENERATION.load(Relaxed), generation);
        perf::select(Mode::Off as u8);
    }
}
