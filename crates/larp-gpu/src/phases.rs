//! Read-only title timing. The submit thread marks phase 6 after Present
//! returns, so consume frame N at Present N+1. Never guess a frame from
//! the current origin token or infer a wait from CPU utilisation.

use std::cell::Cell;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering::Acquire};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows_sys::Win32::System::Performance::QueryPerformanceFrequency;

struct Sites {
    ring: usize,
    enabled: usize,
    id: usize,
    hz: u64,
}

static SITES: OnceLock<Sites> = OnceLock::new();

pub fn requested() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("LARP_FRAME_PHASES").as_deref() == Ok("1"))
}

/// # Safety
/// Addresses from the matched title image. The 16 records of 0x90 bytes,
/// flag and aligned frame id must remain mapped while the title presents.
pub unsafe fn install(ring: usize, enabled: usize, id: usize) {
    let mut hz = 0;
    // SAFETY: local output.
    if unsafe { QueryPerformanceFrequency(&mut hz) } == 0 || hz <= 0 {
        tracing::warn!("frame phases: no performance counter frequency");
        return;
    }
    if SITES.set(Sites { ring, enabled, id, hz: hz as u64 }).is_ok() {
        tracing::info!(hz, "frame phases: observing title records, one present behind");
    }
}

#[derive(Clone, Copy)]
enum Tag {
    Empty,
    Sync(u64, u64),
    Peek(u64),
    Fence(u64),
}

// Only one sync pair and the last message pump / first fence poll per
// render are needed. Never take the history lock on every fence poll.
struct Tags {
    ring: [Tag; 96],
    cursor: usize,
}

impl Tags {
    const fn new() -> Self {
        Self { ring: [Tag::Empty; 96], cursor: 0 }
    }

    fn push(&mut self, tag: Tag) {
        self.ring[self.cursor] = tag;
        self.cursor = (self.cursor + 1) % self.ring.len();
    }
}

static TAGS: Mutex<Tags> = Mutex::new(Tags::new());

thread_local! {
    static START: Cell<u64> = const { Cell::new(0) };
    static POLLING: Cell<bool> = const { Cell::new(false) };
    static HITCH: Cell<u64> = const { Cell::new(0) };
}

fn tag(event: Tag) {
    TAGS.lock().unwrap_or_else(|e| e.into_inner()).push(event);
}

/// Called only at the two counter reads bracketing the game thread's sync.
pub fn sync(start: bool, at: u64) {
    if start {
        START.set(at);
    } else {
        let began = START.replace(0);
        if began > 0 && began <= at {
            tag(Tag::Sync(began, at));
        }
    }
}

/// Only the empty return ends the message pump. A burst of messages must
/// not overwrite a preceding frame's tags. Keep the time at call entry.
pub fn peek(forward: impl FnOnce() -> i32) -> i32 {
    let at = crate::queue::system_timestamp();
    let result = forward();
    if result == 0 {
        POLLING.set(true);
        tag(Tag::Peek(at));
    }
    result
}

/// First Sleep(0) on the same thread after the message pump.
pub fn fence_poll() {
    if POLLING.replace(false) {
        tag(Tag::Fence(crate::queue::system_timestamp()));
    }
}

pub(crate) fn hitch(frame: u64) {
    HITCH.set(frame);
}

#[derive(Clone, Copy)]
pub(crate) struct Entry {
    game: u64,
    at: u64,
    active: bool,
}

#[derive(Clone, Copy)]
struct Mark {
    entry: Entry,
    frame: u64,
    token: u64,
    hitch: bool,
}

fn word(addr: usize) -> u64 {
    // SAFETY: only aligned qwords in the fixed title storage from install.
    unsafe { AtomicU64::from_ptr(addr as *mut u64).load(Acquire) }
}

pub(crate) fn capture() -> Option<Entry> {
    let sites = SITES.get()?;
    let at = crate::queue::system_timestamp();
    // SAFETY: the title's own trace-enable byte. Never enable it here.
    let active = unsafe { AtomicU8::from_ptr(sites.enabled as *mut u8).load(Acquire) } == 1;
    Some(Entry { at, active, game: word(sites.id) })
}

type Record = [u64; 18];
const N: usize = 11;
type Times = [Option<u64>; N];

/// The render end and submit timestamps belong to different threads.
/// Require order on each track separately, never across overlapping work.
fn decode(m: Mark, a: &Record, b: &Record, tags: &Tags, hz: u64) -> Result<Times, &'static str> {
    if !m.entry.active || m.entry.game == u64::MAX {
        return Err("untraced");
    }
    if a != b || a[0] != m.entry.game {
        return Err("unstable or reused record");
    }
    if a[1] != 0 && a[1] != m.token {
        return Err("token mismatch");
    }
    let mode = (a[4] >> 32) as u8;
    let [p1, p2, p3, p4, p5, p6] = [a[6], a[7], a[8], a[9], a[10], a[11]];
    if mode > 1 || p3 == 0 || p3 >= p4 || p5 == 0 || p5 >= p6 || !(p5..=p6).contains(&m.entry.at)
        || (mode == 1 && (p1 == 0 || p1 >= p2 || p2 > p3))
    {
        return Err("missing or unordered stamps");
    }
    let us = |start: u64, end: u64| {
        (start != 0 && start <= end).then(|| ((end - start) as u128 * 1_000_000 / u128::from(hz)) as u64)
    };
    let mut t = [None; N];
    if mode == 1 {
        for &event in &tags.ring {
            if let Tag::Sync(start, end) = event && p1 < start && start <= end && end <= p2 {
                t[0] = us(p1, start);
                t[1] = us(start, end);
                t[2] = us(end, p2);
                break;
            }
        }
        t[3] = us(p2, p3);
        t[9] = us(a[17], p1);
    }
    let peek = tags.ring.iter().filter_map(|&event| match event {
        Tag::Peek(at) if (p3..=p4).contains(&at) => Some(at),
        _ => None,
    }).max();
    if let Some(peek) = peek {
        let wait = tags.ring.iter().filter_map(|&event| match event {
            Tag::Fence(at) if (peek..=p4).contains(&at) => Some(at),
            _ => None,
        }).min().unwrap_or(p4);
        t[4] = us(p3, peek);
        t[5] = us(peek, wait);
        t[6] = us(wait, p4);
        t[10] = us(peek, p5);
    }
    t[7] = us(p5, m.entry.at);
    t[8] = us(m.entry.at, p6);
    Ok(t)
}

#[derive(Default)]
struct Summary {
    pending: Option<Mark>,
    since: Option<Instant>,
    good: u64,
    rejected: u64,
    totals: [(u64, u64, u64); N],
}

const NAMES: [&str; N] = [
    "game", "sync", "handoff", "render_start", "record", "render_submit",
    "fence_poll", "flip", "presentx", "preupdate", "submit_pickup",
];

impl Summary {
    fn record(&mut self, m: Mark, result: Result<Times, &'static str>, token_unset: bool) {
        match result {
            Ok(times) => {
                self.good += 1;
                for (sum, us) in self.totals.iter_mut().zip(times) {
                    if let Some(us) = us {
                        sum.0 += 1;
                        sum.1 += us;
                        sum.2 = sum.2.max(us);
                    }
                }
                if m.hitch {
                    let [game_us, sync_us, handoff_us, render_start_us, record_us, render_submit_us,
                        fence_poll_us, flip_us, presentx_us, preupdate_us, submit_pickup_us] = times;
                    tracing::info!(frame = m.frame, game_frame = m.entry.game, token_unset, preupdate_us,
                        game_us, sync_us, handoff_us, render_start_us, record_us, render_submit_us,
                        fence_poll_us, submit_pickup_us, flip_us, presentx_us, "frame phases: hitch");
                }
            }
            Err(reason) => {
                self.rejected += 1;
                if m.hitch || self.rejected == 1 {
                    tracing::info!(frame = m.frame, game_frame = m.entry.game, reason, "frame phases: unavailable");
                }
            }
        }
        let now = Instant::now();
        if now.duration_since(*self.since.get_or_insert(now)) >= Duration::from_secs(5) {
            use std::fmt::Write;
            let mut line = String::new();
            for (name, (n, sum, max)) in NAMES.into_iter().zip(self.totals) {
                if n != 0 {
                    let _ = write!(line, " {name}={}/{max}/{n}", sum / n);
                }
            }
            tracing::info!(valid = self.good, rejected = self.rejected, "frame phases: mean_us/max_us/samples{line}");
            *self = Self { pending: self.pending, since: Some(now), ..Self::default() };
        }
    }
}

pub(crate) fn presented(entry: Entry, frame: u64, token: u64) {
    static STATS: std::sync::LazyLock<Mutex<Summary>> = std::sync::LazyLock::new(Mutex::default);
    let Some(sites) = SITES.get() else { return };
    let mut stats = STATS.lock().unwrap_or_else(|e| e.into_inner());
    let mark = Mark { entry, frame, token, hitch: HITCH.replace(0) == frame };
    let Some(prev) = stats.pending.replace(mark) else { return };
    let base = sites.ring + (prev.entry.game as usize & 15) * 0x90;
    let read = || std::array::from_fn(|i| word(base + i * 8));
    let a: Record = read();
    let b: Record = read();
    let times = decode(prev, &a, &b, &TAGS.lock().unwrap_or_else(|e| e.into_inner()), sites.hz);
    stats.record(prev, times, a[1] == 0);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (Mark, Record, Tags) {
        let mut r = [0; 18];
        r[0] = 17;
        r[1] = 47;
        r[4] = 1 << 32 | 2;
        r[17] = 80;
        r[6..12].copy_from_slice(&[100, 200, 201, 400, 360, 500]);
        let m = Mark { entry: Entry { game: 17, at: 410, active: true }, frame: 23, token: 47, hitch: true };
        let mut tags = Tags::new();
        for tag in [Tag::Sync(10, 30), Tag::Sync(160, 190), Tag::Peek(270), Tag::Peek(300),
            Tag::Fence(280), Tag::Fence(340), Tag::Fence(350), Tag::Peek(410)] {
            tags.push(tag);
        }
        (m, r, tags)
    }

    #[test]
    fn one_render_tag_per_message_burst() {
        let start = TAGS.lock().unwrap().cursor;
        for _ in 0..256 {
            assert_eq!(peek(|| 1), 1);
        }
        assert_eq!(TAGS.lock().unwrap().cursor, start);
        assert_eq!(peek(|| 0), 0);
        fence_poll();
        fence_poll();
        let tags = TAGS.lock().unwrap();
        assert_eq!(tags.cursor, (start + 2) % tags.ring.len());
        assert!(matches!(tags.ring[start], Tag::Peek(_)));
        assert!(matches!(tags.ring[(start + 1) % tags.ring.len()], Tag::Fence(_)));
    }

    #[test]
    fn splits_game_and_render_even_when_submit_overlaps_render() {
        let (m, r, tags) = fixture();
        assert_eq!(decode(m, &r, &r, &tags, 10_000_000).unwrap(), [6, 3, 1, 0, 9, 4, 6, 5, 9, 2, 6].map(Some));
    }

    #[test]
    fn rejects_reused_mismatched_and_reversed_records() {
        let (m, r, tags) = fixture();
        for (i, v) in [(0, 33), (1, 46), (4, 2 << 32), (7, 300), (8, 0), (9, 200), (10, 411), (11, 409)] {
            let mut changed = r;
            changed[i] = v;
            assert!(decode(m, &changed, &changed, &tags, 1_000_000).is_err());
            assert!(decode(m, &r, &changed, &tags, 1_000_000).is_err());
        }
    }

    #[test]
    fn loading_and_missing_markers_never_invent_game_work() {
        let (m, mut r, tags) = fixture();
        r[4] = 2;
        r[1] = 0;
        let t = decode(m, &r, &r, &tags, 1_000_000).unwrap();
        assert_eq!(&t[..4], &[None; 4]);
        assert_eq!(t[4], Some(99));
        let t = decode(m, &r, &r, &Tags::new(), 1_000_000).unwrap();
        assert_eq!(&t[..7], &[None; 7]);
    }
}
