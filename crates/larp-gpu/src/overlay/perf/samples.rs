//! CPU time belongs to a thread, not to the wall interval between frame tokens.
//! Keep the sampling independent of the low latency provider and its counters.
use super::{GENERATION, MODE, Mode};
use std::cell::Cell;
use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

pub(crate) enum Role {
    Game,
    Render,
    Submit,
}
pub(super) static FRAMES: AtomicU64 = AtomicU64::new(0);
static BUSY: Mutex<[Option<(Instant, f32, u32)>; 3]> = Mutex::new([None; 3]);

fn detailed() -> bool {
    matches!(
        Mode::from_u8(MODE.load(Relaxed)),
        Mode::Standard | Mode::Full
    )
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

#[derive(Default)]
struct Stream {
    generation: u32,
    last: Option<Instant>,
    gaps: VecDeque<(Instant, f32, f32, u64, u64)>,
    wakes: VecDeque<(Instant, f32)>,
}
static OUTPUT: Mutex<Option<Stream>> = Mutex::new(None);

// Do not turn a missed callback into a fabricated double-length interval.
static MISSED: AtomicBool = AtomicBool::new(false);

pub(super) fn break_interval() {
    MISSED.store(true, Relaxed);
}

fn append(f: impl FnOnce(&mut Stream, Instant)) {
    if !detailed() {
        return;
    }
    // Never wait behind a reader on the pacing thread.
    if let Ok(mut held) = OUTPUT.try_lock() {
        let g = GENERATION.load(Relaxed);
        let data = held.get_or_insert_with(Default::default);
        if data.generation != g {
            *data = Stream {
                generation: g,
                ..Default::default()
            }
        }
        if MISSED.swap(false, Relaxed) {
            data.last = None;
        }
        f(data, Instant::now())
    } else {
        break_interval();
    }
}

pub(crate) fn returned(wait: Duration, late: u64, dropped: u64) {
    append(|s, now| {
        if let Some(at) = s.last.replace(now) {
            let dt = now.duration_since(at).as_secs_f32();
            if dt > 1.0 {
                s.gaps.clear();
                s.wakes.clear();
                return;
            }
            if s.gaps.len() == 4096 {
                s.gaps.pop_front();
            }
            s.gaps
                .push_back((now, dt * 1000., wait.as_secs_f32() * 1000., late, dropped));
        }
    })
}
pub(crate) fn woke(delay: Duration) {
    append(|s, now| {
        if s.wakes.len() == 4096 {
            s.wakes.pop_front();
        }
        s.wakes.push_back((now, delay.as_secs_f32() * 1000.));
    })
}

#[derive(Default)]
pub(super) struct Delivery {
    pub gaps: Vec<f32>,
    pub waits: Vec<f32>,
    pub wakes: Vec<f32>,
    pub late: u64,
    pub dropped: u64,
}

pub(super) fn delivery() -> Delivery {
    let mut d = Delivery::default();
    let mut held = OUTPUT.lock().unwrap_or_else(|e| e.into_inner());
    let Some(s) = held
        .as_mut()
        .filter(|s| s.generation == GENERATION.load(Relaxed))
    else {
        return d;
    };
    let now = Instant::now();
    if s.last
        .is_none_or(|t| now.duration_since(t) > Duration::from_secs(1))
    {
        return d;
    }
    let old = |t| now.duration_since(t) > Duration::from_secs(6);
    while s.gaps.front().is_some_and(|v| old(v.0)) {
        s.gaps.pop_front();
    }
    while s.wakes.front().is_some_and(|v| old(v.0)) {
        s.wakes.pop_front();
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
