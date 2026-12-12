//! Dynamic weather progression and seasonal schedule fixes, installed before
//! the title runs (`larp_game::hooks::Weather`).
//!
//! All seasonal weather equivalences and cycle/subseason hashes are discovered
//! at runtime from the title's own loaded in-memory `SetEntry` / `CycleEntry` /
//! `DayPattern` tables — no title data tables or asset strings are embedded.
//!
//! Enabled by default on builds with a weather hook table; set
//! `LARP_WEATHER_FIX=0` to disable. `LARP_WEATHER_LOG=1` logs the weather
//! state at info level (with or without the fixes).

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use larp_game::hooks::{Function, Weather};

mod coverage;
mod preview;
mod sky;

const MAX_WEATHER_TYPES: usize = 256;
const MAX_SUBSEASONS: usize = 8;

const POST_MISSION_GRACE_SEC: f32 = 15.0;
const POST_SAVE_GRACE_SEC: f32 = 30.0;
const FREEROAM_TIMEOUT_SEC: f32 = 120.0;
const RECENT_WINDOW: Duration = Duration::from_secs(600);
const LOG_GAP: Duration = Duration::from_secs(5);
fn report_every() -> Duration {
    Duration::from_secs(if preview::enabled() { 2 } else { 60 })
}

/// Whether the fixes are installed; when only the state log is on, the
/// schedule update hook passes straight through to the title.
static FIX_ON: AtomicBool = AtomicBool::new(false);

/// A note about what the fixes did: debug, and with `LARP_WEATHER_LOG=1`
/// also info for the first 8 times and then at powers of two (some paths,
/// such as a finished script blend, repeat every frame).
macro_rules! note {
    ($($arg:tt)*) => {{
        static TIMES: AtomicU32 = AtomicU32::new(0);
        // Counted only while the log is on: with it off, a path that repeats
        // every frame pays no atomic for its note.
        let times = if log_enabled() { TIMES.fetch_add(1, Ordering::Relaxed).wrapping_add(1) } else { 0 };
        if times != 0 && (times <= 8 || times.is_power_of_two()) {
            tracing::info!(times, $($arg)*)
        } else {
            tracing::debug!($($arg)*)
        }
    }};
}

struct At {
    w: Weather,
    base: usize,
}

static AT: OnceLock<At> = OnceLock::new();

fn at() -> &'static At {
    AT.get().expect("weather hooks installed before title runs")
}

/// The code to run as the title's original function: the detour's
/// trampoline, or the function itself when its detour was not placed (it is
/// then unpatched). Hooks call each other's originals, and `install` goes on
/// past a detour that fails.
fn original(trampoline: &AtomicUsize, f: Function) -> usize {
    match trampoline.load(Ordering::Acquire) {
        0 => at().base + f.rva,
        t => t,
    }
}

// Original trampolines populated by `larp_loader::detour`.
static ORIG_CLEAR_WEATHER_PERSIST: AtomicUsize = AtomicUsize::new(0);
static ORIG_RESET_WEATHER_OVERRIDES: AtomicUsize = AtomicUsize::new(0);
static ORIG_FIND_WEATHER_IN_SEASON: AtomicUsize = AtomicUsize::new(0);
static ORIG_HANDOFF_TO_DYNAMIC: AtomicUsize = AtomicUsize::new(0);
static ORIG_EVAL_OFFSET_HOURS: AtomicUsize = AtomicUsize::new(0);
static ORIG_GET_PREV_DAY_PATTERN: AtomicUsize = AtomicUsize::new(0);
static ORIG_UPDATE_DYNAMIC: AtomicUsize = AtomicUsize::new(0);
static ORIG_UPDATE_OVERTIME: AtomicUsize = AtomicUsize::new(0);
static ORIG_WEATHER_CLOCK_SAVE: AtomicUsize = AtomicUsize::new(0);
static ORIG_WEATHER_CLOCK_LOAD: AtomicUsize = AtomicUsize::new(0);

// Runtime equivalence map built once from the title's loaded `DayPattern` tables.
struct RuntimeSeasonMap {
    /// Generic (`arr_a`) index for a given seasonal (`arr_b`) index, or `-1`.
    b_to_a: [i16; MAX_WEATHER_TYPES],
    /// Seasonal (`arr_b`) index for `(generic_idx, subseason_rank)`, or `-1`.
    a_to_b: [[i16; MAX_SUBSEASONS]; MAX_WEATHER_TYPES],
}

static SEASON_MAP: OnceLock<RuntimeSeasonMap> = OnceLock::new();

// Diagnostic counters (logged at powers of two / milestones).
static DAY0_WRAPS_FIXED: AtomicU32 = AtomicU32::new(0);

// Game-thread state.
static PENDING_SEASON_SYNC: AtomicBool = AtomicBool::new(true);

struct WatchdogState {
    last_story_rank: i32,
    prev_on_mission: u8,
    prev_active_presets: u32,
    mission_ended_at: Option<Instant>,
    last_save_at: Option<Instant>,
    clock_sample: Option<(ClockTick, Instant)>,
    lock_accum_sec: f32,
    tracked_lock_type: i32,
    tracked_frozen: u8,
}

impl Default for WatchdogState {
    fn default() -> Self {
        Self {
            last_story_rank: -2,
            prev_on_mission: 0,
            prev_active_presets: 0,
            mission_ended_at: None,
            last_save_at: None,
            clock_sample: None,
            lock_accum_sec: 0.0,
            tracked_lock_type: -2,
            tracked_frozen: 0,
        }
    }
}

static WATCHDOG: OnceLock<Mutex<WatchdogState>> = OnceLock::new();

fn watchdog() -> &'static Mutex<WatchdogState> {
    WATCHDOG.get_or_init(|| Mutex::new(WatchdogState::default()))
}

// ---------------------------------------------------------------------------
// Title binary layouts (verified against build b99f876b)
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct DateTime {
    weekday: i32,
    day: i32,    // 1..=31
    month: i32,  // 0..=11
    year: i32,   // >= 1970
    hour: i32,   // 0..=23
    minute: i32, // 0..=59
    second: i32, // 0..=59
    ms: i32,     // 0..=999
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct SeasonDayState {
    cycle_idx: u32,
    season_idx: u32,
    day_idx: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct WeatherEvalOut {
    prev_type: u32,
    next_type: u32,
    interp: f32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CycleEntry {
    hash: u32,
    day_of_year: i32,
    days: *const u32,
    count: u16,
    capacity: u16,
    _pad: [u8; 16],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SetEntry {
    hash: u32,
    _pad0: u32,
    cycles: *const CycleEntry,
    count: u16,
    capacity: u16,
    _pad1: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DayPattern {
    _header: [u8; 16],
    arr_a: *const u32,
    count_a: u16,
    _cap_a: u16,
    _pad_a: u32,
    arr_b: *const u32,
    count_b: u16,
    _cap_b: u16,
    _pad_b: u32,
    cum_times: *const f32,
    count_t: u16,
    _cap_t: u16,
    _pad_t: u32,
    _tail: [u8; 16],
}

const _: () = assert!(std::mem::size_of::<DateTime>() == 32);
const _: () = assert!(std::mem::size_of::<CycleEntry>() == 40);
const _: () = assert!(std::mem::size_of::<SetEntry>() == 24);
const _: () = assert!(std::mem::size_of::<DayPattern>() == 80);

// ---------------------------------------------------------------------------
// Memory & title call helpers
// ---------------------------------------------------------------------------

/// # Safety
/// `addr` must be readable for `T`.
unsafe fn get<T: Copy>(addr: usize) -> T {
    unsafe { (addr as *const T).read_unaligned() }
}

/// # Safety
/// `addr` must be writable for `T`.
unsafe fn put<T>(addr: usize, value: T) {
    unsafe { (addr as *mut T).write_unaligned(value) }
}

impl At {
    fn g(&self, rva: usize) -> usize {
        self.base + rva
    }

    fn f(&self, rva: usize) -> usize {
        self.base + rva
    }

    unsafe fn lock_mutex(&self) {
        let f: extern "system" fn(usize) = unsafe { std::mem::transmute(self.f(self.w.calls.lock_mutex)) };
        f(self.g(self.w.globals.script_mutex));
    }

    unsafe fn unlock_mutex(&self) {
        let f: extern "system" fn(usize) = unsafe { std::mem::transmute(self.f(self.w.calls.unlock_mutex)) };
        f(self.g(self.w.globals.script_mutex));
    }

    unsafe fn condition_is_active(&self, hash: u32) -> bool {
        let f: extern "system" fn(u32) -> u8 =
            unsafe { std::mem::transmute(self.f(self.w.calls.condition_is_active)) };
        f(hash) != 0
    }

    unsafe fn get_ms_per_game_min(&self) -> i32 {
        let f: extern "system" fn() -> i32 = unsafe { std::mem::transmute(self.f(self.w.calls.get_ms_per_game_min)) };
        f()
    }

    unsafe fn effective_ms_per_game_min(&self) -> i32 {
        let f: extern "system" fn() -> i32 =
            unsafe { std::mem::transmute(self.f(self.w.calls.effective_ms_per_game_min)) };
        f()
    }

    unsafe fn eval_dynamic_at_date(&self, dt: *mut DateTime, sd: *mut SeasonDayState, out: *mut WeatherEvalOut) {
        let f: extern "system" fn(*mut DateTime, *mut SeasonDayState, *mut WeatherEvalOut) -> u64 =
            unsafe { std::mem::transmute(self.f(self.w.calls.eval_dynamic_at_date)) };
        f(dt, sd, out);
    }

    unsafe fn set_weather_cycle_season(&self, cycle_hash: u32, season_hash: u32) {
        let f: extern "system" fn(u32, u32) =
            unsafe { std::mem::transmute(self.f(self.w.calls.set_weather_cycle_season)) };
        f(cycle_hash, season_hash);
    }

    unsafe fn clear_forced_weather(&self) {
        let f: extern "system" fn() -> u64 =
            unsafe { std::mem::transmute(self.f(self.w.calls.clear_forced_weather)) };
        f();
    }

    unsafe fn start_overtime_weather(&self, type_idx: u32, dur_sec: f32, persist_after: u8) {
        let f: extern "system" fn(u32, f32, u8) =
            unsafe { std::mem::transmute(self.f(self.w.calls.start_overtime_weather)) };
        f(type_idx, dur_sec, persist_after);
    }

    unsafe fn find_segment_end_time(&self, state: *const SeasonDayState, frac_day: f32) -> f32 {
        let f: extern "system" fn(*const SeasonDayState, f32) -> f32 =
            unsafe { std::mem::transmute(self.f(self.w.calls.find_segment_end_time)) };
        f(state, frac_day)
    }

    unsafe fn find_segment_start_time(&self, state: *const SeasonDayState, frac_day: f32) -> f32 {
        let f: extern "system" fn(*const SeasonDayState, f32) -> f32 =
            unsafe { std::mem::transmute(self.f(self.w.calls.find_segment_start_time)) };
        f(state, frac_day)
    }

    unsafe fn get_time_scale_for_tod(&self, frac_day: f32) -> f32 {
        let f: extern "system" fn(f32) -> f32 =
            unsafe { std::mem::transmute(self.f(self.w.calls.get_time_scale_for_tod)) };
        f(frac_day)
    }

    unsafe fn frac_day_to_hms(&self, frac_day: f32, h: *mut u32, m: *mut u32, s: *mut u32) {
        let f: extern "system" fn(f32, *mut u32, *mut u32, *mut u32) =
            unsafe { std::mem::transmute(self.f(self.w.calls.frac_day_to_hms)) };
        f(frac_day, h, m, s);
    }

    unsafe fn diff_seconds(&self, a: *const DateTime, b: *const DateTime) -> i32 {
        let f: extern "system" fn(*const DateTime, *const DateTime) -> i32 =
            unsafe { std::mem::transmute(self.f(self.w.calls.diff_seconds)) };
        f(a, b)
    }

    unsafe fn add_seconds(&self, dt: *mut DateTime, seconds: i32) {
        let f: extern "system" fn(*mut DateTime, i32) -> u64 =
            unsafe { std::mem::transmute(self.f(self.w.calls.add_seconds)) };
        f(dt, seconds);
    }

    unsafe fn add_days(&self, dt: *mut DateTime, days: i32) {
        let f: extern "system" fn(*mut DateTime, i32) -> u64 =
            unsafe { std::mem::transmute(self.f(self.w.calls.add_days)) };
        f(dt, days);
    }

    unsafe fn epoch_seconds(&self, dt: *const DateTime, epoch_year: u32) -> i32 {
        let f: extern "system" fn(*const DateTime, u32) -> i32 =
            unsafe { std::mem::transmute(self.f(self.w.calls.epoch_seconds)) };
        f(dt, epoch_year)
    }

    unsafe fn days_since_year(&self, dt: *const DateTime, epoch_year: u32) -> i32 {
        let f: extern "system" fn(*const DateTime, u32) -> i32 =
            unsafe { std::mem::transmute(self.f(self.w.calls.days_since_year)) };
        f(dt, epoch_year)
    }
}

fn time_of_day_fraction(dt: &DateTime) -> f32 {
    let h = dt.hour as f32
        + (dt.minute as f32) / 60.0
        + (dt.second as f32) / 3600.0
        + (dt.ms as f32) / 3_600_000.0;
    h / 24.0
}

fn clock_is_valid(c: &DateTime) -> bool {
    (1970..2600).contains(&c.year)
        && (0..12).contains(&c.month)
        && (1..=31).contains(&c.day)
        && (0..24).contains(&c.hour)
        && (0..60).contains(&c.minute)
        && (0..60).contains(&c.second)
}

// A complete but temporary schedule exists before the saved calendar loads.
fn trial_clock(c: &DateTime) -> bool {
    clock_is_valid(c) && (c.year, c.month, c.day) != (1970, 0, 1)
}

unsafe fn weather_tables_ready(t: &At) -> bool {
    let g = &t.w.globals;
    let set_count = unsafe { get::<u16>(t.g(g.weather_set_count)) };
    let pat_count = unsafe { get::<u16>(t.g(g.day_patterns_count)) };
    let sets = unsafe { get::<*const SetEntry>(t.g(g.weather_sets_ptr)) };
    let pats = unsafe { get::<*const DayPattern>(t.g(g.day_patterns_ptr)) };
    if set_count < 4 || pat_count == 0 || sets.is_null() || pats.is_null() {
        return false;
    }
    let ci = unsafe { get::<u32>(t.g(g.active_cycle_idx)) };
    let si = unsafe { get::<u32>(t.g(g.active_season_idx)) };
    if ci >= u32::from(set_count) {
        return false;
    }
    let set = unsafe { *sets.add(ci as usize) };
    if set.cycles.is_null() || si >= u32::from(set.count) {
        return false;
    }
    let cyc = unsafe { *set.cycles.add(si as usize) };
    !cyc.days.is_null() && cyc.count > 0
}

unsafe fn get_active_preset_count(t: &At) -> u32 {
    let mgr = unsafe { get::<usize>(t.g(t.w.globals.atmos_preset_mgr_ptr)) };
    if mgr == 0 {
        return 0;
    }
    unsafe { get::<u32>(mgr + 4) }
}

/// Builds the generic <-> seasonal weather equivalence map once from the
/// title's loaded in-memory `DayPattern` `arr_a` / `arr_b` pairs.
unsafe fn ensure_season_map(t: &At) -> &'static RuntimeSeasonMap {
    SEASON_MAP.get_or_init(|| {
        let mut map = RuntimeSeasonMap {
            b_to_a: [-1; MAX_WEATHER_TYPES],
            a_to_b: [[-1; MAX_SUBSEASONS]; MAX_WEATHER_TYPES],
        };
        let g = &t.w.globals;
        let set_count = unsafe { get::<u16>(t.g(g.weather_set_count)) }.min(4);
        let pat_count = usize::from(unsafe { get::<u16>(t.g(g.day_patterns_count)) });
        let sets = unsafe { get::<*const SetEntry>(t.g(g.weather_sets_ptr)) };
        let pats = unsafe { get::<*const DayPattern>(t.g(g.day_patterns_ptr)) };
        if sets.is_null() || pats.is_null() || pat_count == 0 {
            return map;
        }
        for ci in 0..usize::from(set_count) {
            let set = unsafe { *sets.add(ci) };
            if set.cycles.is_null() {
                continue;
            }
            let sub_count = usize::from(set.count).min(2);
            for si in 0..sub_count {
                let rank = ci * 2 + si;
                if rank >= MAX_SUBSEASONS {
                    continue;
                }
                let cyc = unsafe { *set.cycles.add(si) };
                if cyc.days.is_null() {
                    continue;
                }
                for d in 0..usize::from(cyc.count) {
                    let pat_idx = unsafe { *cyc.days.add(d) } as usize;
                    if pat_idx >= pat_count {
                        continue;
                    }
                    let pat = unsafe { *pats.add(pat_idx) };
                    if pat.arr_a.is_null() || pat.arr_b.is_null() {
                        continue;
                    }
                    let n = usize::from(pat.count_a.min(pat.count_b));
                    for j in 0..n {
                        let a = unsafe { *pat.arr_a.add(j) } as usize;
                        let b = unsafe { *pat.arr_b.add(j) } as usize;
                        if a < MAX_WEATHER_TYPES && b < MAX_WEATHER_TYPES {
                            if map.b_to_a[b] < 0 {
                                map.b_to_a[b] = a as i16;
                            }
                            if map.a_to_b[a][rank] < 0 {
                                map.a_to_b[a][rank] = b as i16;
                            }
                        }
                    }
                }
            }
        }
        map
    })
}

/// Scans the active subseason's generic `arr_a` slots directly for `type_idx`.
unsafe fn find_in_season_array_a(t: &At, type_idx: i32, out_day_off: *mut i32, out_time_off: *mut f32) -> bool {
    if type_idx < 0 || out_day_off.is_null() || out_time_off.is_null() || !unsafe { weather_tables_ready(t) } {
        return false;
    }
    let g = &t.w.globals;
    let ci = unsafe { get::<u32>(t.g(g.active_cycle_idx)) } as usize;
    let si = unsafe { get::<u32>(t.g(g.active_season_idx)) } as usize;
    let sets = unsafe { get::<*const SetEntry>(t.g(g.weather_sets_ptr)) };
    let pats = unsafe { get::<*const DayPattern>(t.g(g.day_patterns_ptr)) };
    let pat_count = usize::from(unsafe { get::<u16>(t.g(g.day_patterns_count)) });
    let cyc = unsafe { *(*sets.add(ci)).cycles.add(si) };
    let num_days = u32::from(cyc.count);
    if num_days == 0 {
        return false;
    }

    let clk = unsafe { get::<DateTime>(t.g(g.clock)) };
    if !clock_is_valid(&clk) {
        return false;
    }
    let raw_days = unsafe { t.days_since_year(&clk, 1970) }.max(0);
    let base_idx = (raw_days as u32) % num_days;
    let cur_frac = time_of_day_fraction(&clk);

    for d in 0..num_days {
        let idx = ((base_idx + d) % num_days) as usize;
        let pat_idx = unsafe { *cyc.days.add(idx) } as usize;
        if pat_idx >= pat_count {
            continue;
        }
        let pat = unsafe { *pats.add(pat_idx) };
        if pat.arr_a.is_null() || pat.cum_times.is_null() || pat.count_a == 0 || pat.count_t < pat.count_a {
            continue;
        }
        let mut found = false;
        let mut best_time = 0.0f32;
        let mut best_dist = 2.0f32;
        for j in 0..usize::from(pat.count_a) {
            if unsafe { *pat.arr_a.add(j) } as i32 == type_idx {
                let frac = unsafe { *pat.cum_times.add(j) };
                let dist = (frac - cur_frac).abs();
                if dist < best_dist {
                    best_dist = dist;
                    best_time = frac;
                    found = true;
                }
            }
        }
        if found {
            let mut diff = best_time - cur_frac;
            if diff.abs() < 0.01 {
                diff = 0.0;
            }
            unsafe {
                *out_day_off = d as i32;
                *out_time_off = diff;
            }
            return true;
        }
    }
    false
}

unsafe fn query_story_min_rank(t: &At) -> i32 {
    let g = &t.w.globals;
    let slots = unsafe { get::<u32>(t.g(g.story_cond_slots)) };
    let table = unsafe { get::<usize>(t.g(g.story_cond_table_ptr)) };
    if slots == 0 || table == 0 {
        return 0;
    }
    for &(cond_hash, ci, si) in &t.w.story_stages {
        if unsafe { t.condition_is_active(cond_hash) } {
            return (ci * 2 + si) as i32;
        }
    }
    0
}

// ---------------------------------------------------------------------------
// Detour implementations
// ---------------------------------------------------------------------------

/// Fix 2a: Season-suffix / runtime `DayPattern` lookup + non-negative `day_offset`.
extern "system" fn hook_find_weather_in_season(type_idx: i32, out_day_off: *mut i32, out_time_off: *mut f32) -> u8 {
    let t = at();
    let orig: extern "system" fn(i32, *mut i32, *mut f32) -> u8 =
        unsafe { std::mem::transmute(original(&ORIG_FIND_WEATHER_IN_SEASON, at().w.find_weather_in_season)) };
    let mut ok = orig(type_idx, out_day_off, out_time_off);

    unsafe {
        if ok == 0 && weather_tables_ready(t) {
            let g = &t.w.globals;
            let ci = get::<u32>(t.g(g.active_cycle_idx)) as usize;
            let si = get::<u32>(t.g(g.active_season_idx)) as usize;
            let rank = ci * 2 + si;

            // 1. Direct scan of the active subseason's generic `arr_a` slots.
            if find_in_season_array_a(t, type_idx, out_day_off, out_time_off) {
                ok = 1;
                note!("weather: matched type #{type_idx} via active subseason arr_a (cycle={ci}, sub={si})");
            }

            // 2. Runtime equivalence graph across loaded `DayPattern` tables.
            if ok == 0 && type_idx >= 0 && (type_idx as usize) < MAX_WEATHER_TYPES && rank < MAX_SUBSEASONS {
                let map = ensure_season_map(t);
                let mut candidate = i32::from(map.a_to_b[type_idx as usize][rank]);
                if candidate < 0 {
                    let canon = map.b_to_a[type_idx as usize];
                    if canon >= 0 && (canon as usize) < MAX_WEATHER_TYPES {
                        candidate = i32::from(map.a_to_b[canon as usize][rank]);
                        if candidate < 0 && find_in_season_array_a(t, i32::from(canon), out_day_off, out_time_off) {
                            ok = 1;
                            note!(
                                "weather: remapped type #{type_idx} via canonical #{canon} in arr_a (cycle={ci}, sub={si})"
                            );
                        }
                    }
                }
                if ok == 0 && candidate >= 0 && candidate != type_idx {
                    ok = orig(candidate, out_day_off, out_time_off);
                    if ok != 0 {
                        note!(
                            "weather: remapped type #{type_idx} -> #{candidate} (cycle={ci}, sub={si})"
                        );
                    }
                }
            }
        }

        // Keep `*out_day_off >= 0` so negative offsets never push 1970-01-XX
        // into 1969 inside `days_since_year(..., 1970)`.
        if ok != 0 && !out_day_off.is_null() && !out_time_off.is_null() && weather_tables_ready(t) {
            let g = &t.w.globals;
            let ci = get::<u32>(t.g(g.active_cycle_idx)) as usize;
            let si = get::<u32>(t.g(g.active_season_idx)) as usize;
            let sets = get::<*const SetEntry>(t.g(g.weather_sets_ptr));
            let num_days = i32::from((*(*sets.add(ci)).cycles.add(si)).count);
            if num_days > 0 {
                let mut day_off = *out_day_off;
                while day_off < 0 {
                    day_off += num_days;
                }
                let clk = get::<DateTime>(t.g(g.clock));
                if clock_is_valid(&clk) && t.days_since_year(&clk, 1970) + day_off <= 0 && *out_time_off < 0.0 {
                    day_off += num_days;
                }
                *out_day_off = day_off;
            }
        }
    }
    ok
}

/// Fix 2b: Never leave `force_type_idx` stuck when `allow_fallback == 0` fails lookup.
extern "system" fn hook_handoff_to_dynamic(type_idx: i32, allow_fallback: u8) {
    let t = at();
    let orig: extern "system" fn(i32, u8) =
        unsafe { std::mem::transmute(original(&ORIG_HANDOFF_TO_DYNAMIC, at().w.handoff_to_dynamic)) };
    orig(type_idx, allow_fallback);

    unsafe {
        let g = &t.w.globals;
        let force = get::<i32>(t.g(g.force_type_idx));
        let over = get::<i32>(t.g(g.over_type_idx));
        if allow_fallback == 0 && force >= 0 && over == -1 {
            note!("weather: unmapped handoff for type #{type_idx}, falling back to dynamic");
            orig(type_idx, 1);
            if get::<i32>(t.g(g.force_type_idx)) >= 0 && get::<i32>(t.g(g.over_type_idx)) == -1 {
                t.clear_forced_weather();
            }
        }
    }
}

/// Fix 2c: Also clear `persist_after_over` when `CLEAR_WEATHER_TYPE_PERSIST`
/// runs mid-overtime transition.
extern "system" fn hook_clear_weather_persist() {
    let t = at();
    unsafe {
        let g = &t.w.globals;
        let force = get::<i32>(t.g(g.force_type_idx));
        let over = get::<i32>(t.g(g.over_type_idx));
        let pers_after = get::<u8>(t.g(g.persist_after_over));
        if force < 0 && over != -1 && pers_after == 1 {
            put::<u8>(t.g(g.persist_after_over), 0);
            note!("weather: cleared mid-overtime persist flag for type #{over}");
        }
    }
    let orig: extern "system" fn() =
        unsafe { std::mem::transmute(original(&ORIG_CLEAR_WEATHER_PERSIST, at().w.clear_weather_persist)) };
    orig();
}

/// Fix 5: Implement `_RESET_WEATHER_OVERRIDES` (empty lock/unlock stub in this build).
extern "system" fn hook_reset_weather_overrides(ctx: usize) -> i64 {
    let t = at();
    let orig: extern "system" fn(usize) -> i64 =
        unsafe { std::mem::transmute(original(&ORIG_RESET_WEATHER_OVERRIDES, at().w.reset_weather_overrides)) };
    let ret = orig(ctx);
    if ctx == 0 {
        return ret;
    }

    unsafe {
        // Negative arg count at ctx+16 is a native-ID discovery query, not a script call.
        let arg_count = get::<i32>(ctx + 16);
        if arg_count < 0 {
            return ret;
        }
        t.lock_mutex();
        let g = &t.w.globals;
        let force = get::<i32>(t.g(g.force_type_idx));
        let over = get::<i32>(t.g(g.over_type_idx));
        let freeze = get::<u8>(t.g(g.freeze_weather));
        let pers_after = get::<u8>(t.g(g.persist_after_over));
        if force >= 0 || freeze != 0 || (over != -1 && pers_after == 1) {
            put::<u8>(t.g(g.freeze_weather), 0);
            if over != -1 && pers_after == 1 {
                put::<u8>(t.g(g.persist_after_over), 0);
            }
            hook_clear_weather_persist();
            if get::<i32>(t.g(g.force_type_idx)) >= 0 && get::<i32>(t.g(g.over_type_idx)) == -1 {
                t.clear_forced_weather();
            }
            note!("weather: _RESET_WEATHER_OVERRIDES cleared residual lock/freeze");
        }
        t.unlock_mutex();
    }
    ret
}

/// Fix 4: Fix unsigned `(day_idx - 1) % num_days` wraparound on day 0.
extern "system" fn hook_get_prev_day_pattern(state: *const SeasonDayState) -> usize {
    let t = at();
    let orig: extern "system" fn(*const SeasonDayState) -> usize =
        unsafe { std::mem::transmute(original(&ORIG_GET_PREV_DAY_PATTERN, at().w.get_prev_day_pattern)) };
    if state.is_null() || !unsafe { weather_tables_ready(t) } {
        return orig(state);
    }

    unsafe {
        let g = &t.w.globals;
        let s = *state;
        let set_count = get::<u16>(t.g(g.weather_set_count));
        if s.cycle_idx >= u32::from(set_count) {
            return orig(state);
        }
        let sets = get::<*const SetEntry>(t.g(g.weather_sets_ptr));
        let set = *sets.add(s.cycle_idx as usize);
        if set.cycles.is_null() || s.season_idx >= u32::from(set.count) {
            return orig(state);
        }
        let cyc = *set.cycles.add(s.season_idx as usize);
        let num_days = u32::from(cyc.count);
        if cyc.days.is_null() || num_days == 0 {
            return orig(state);
        }

        if s.day_idx == 0 {
            let n = DAY0_WRAPS_FIXED.fetch_add(1, Ordering::Relaxed) + 1;
            // Already rate limited by its own count: logged directly, not
            // through `note!`, whose count would thin it out a second time.
            if n == 1 || n.is_power_of_two() {
                if log_enabled() {
                    tracing::info!("weather: day-0 previous-day wraparound prevented ({n}x)");
                } else {
                    tracing::debug!("weather: day-0 previous-day wraparound prevented ({n}x)");
                }
            }
        }
        let prev_idx = (s.day_idx + num_days - 1) % num_days;
        let pat_idx = *cyc.days.add(prev_idx as usize) as usize;
        let pat_count = usize::from(get::<u16>(t.g(g.day_patterns_count)));
        if pat_idx >= pat_count {
            return orig(state);
        }
        let pat_base = get::<usize>(t.g(g.day_patterns_ptr));
        pat_base + pat_idx * std::mem::size_of::<DayPattern>()
    }
}

/// Fix 3c: Align forecast/check queries with `time_offset`.
extern "system" fn hook_eval_offset_hours(hours_ahead: f32, out: *mut WeatherEvalOut) {
    let t = at();
    let time_off_hours = unsafe { get::<f32>(t.g(t.w.globals.time_offset)) } * 24.0;
    let orig: extern "system" fn(f32, *mut WeatherEvalOut) =
        unsafe { std::mem::transmute(original(&ORIG_EVAL_OFFSET_HOURS, at().w.eval_offset_hours)) };
    orig(hours_ahead + time_off_hours, out);
}

/// Fix 3a: Align Stage-2 overtime release probe and `hold_until_epoch_sec` to
/// the shifted `(clock + day_offset + time_offset)` domain.
extern "system" fn hook_update_overtime(allow_complete: u8) -> u8 {
    let t = at();
    let orig: extern "system" fn(u8) -> u8 =
        unsafe { std::mem::transmute(original(&ORIG_UPDATE_OVERTIME, at().w.update_overtime)) };

    unsafe {
        let g = &t.w.globals;
        let over_before = get::<i32>(t.g(g.over_type_idx));
        if over_before == -1 {
            return 0;
        }

        // Guard against 0/0 NaN if duration <= 0 or NaN.
        let mut dur_ms = get::<f32>(t.g(g.over_dur_ms));
        if !(dur_ms > 0.0) {
            dur_ms = 1.0;
            put::<f32>(t.g(g.over_dur_ms), dur_ms);
            put::<f32>(t.g(g.over_rem_ms), 0.0);
        }

        let pers_before = get::<u8>(t.g(g.persist_after_over));
        let rel_pending_before = get::<u8>(t.g(g.release_pending));

        if allow_complete == 0 || rel_pending_before != 1 {
            let done = orig(allow_complete);
            // Fix 2b (overtime completion path): if Stage 1 finished with
            // persist_after_over == 0 and HandoffToDynamic(over_before, 0)
            // left force_type_idx set, release smoothly now that over_type_idx is -1.
            if done != 0
                && allow_complete != 0
                && rel_pending_before == 0
                && pers_before == 0
                && get::<i32>(t.g(g.force_type_idx)) >= 0
                && get::<i32>(t.g(g.over_type_idx)) == -1
            {
                let handoff: extern "system" fn(i32, u8) =
                    std::mem::transmute(original(&ORIG_HANDOFF_TO_DYNAMIC, at().w.handoff_to_dynamic));
                handoff(over_before, 1);
                if get::<i32>(t.g(g.force_type_idx)) >= 0 && get::<i32>(t.g(g.over_type_idx)) == -1 {
                    t.clear_forced_weather();
                }
                note!("weather: released unmapped overtime handoff for type #{over_before}");
            }
            return done;
        }

        let dt = get::<f32>(t.g(g.frame_dt));
        // Fused, as the title computes it (`vfmadd213ss`), so both agree on the
        // completion frame to the last bit.
        let next_rem = dt.mul_add(-1000.0, get::<f32>(t.g(g.over_rem_ms)));
        // Match the title's exact completion threshold (`1.0 - min(1.0, next_rem / dur_ms) >= 1.0`).
        if (1.0f32 - (next_rem / dur_ms).min(1.0f32)) < 1.0f32 {
            return orig(allow_complete);
        }

        // Let the title finish Stage 1 cleanly without running its mismatched Stage-2 block.
        let rel_dur = get::<f32>(t.g(g.release_dur));
        put::<u8>(t.g(g.release_pending), 0);
        let done = orig(allow_complete);
        if done == 0 {
            put::<u8>(t.g(g.release_pending), 1);
            return 0;
        }

        let cur_clock = get::<DateTime>(t.g(g.clock));
        if !clock_is_valid(&cur_clock) {
            return 1;
        }

        let mut ms_per_min = t.get_ms_per_game_min();
        if ms_per_min <= 0 {
            ms_per_min = 5000;
        }
        let base_game_sec = (rel_dur * 60_000.0) / (ms_per_min as f32);
        let mut cur_scale = get::<f32>(t.g(g.clock_time_scale));
        if cur_scale <= 0.0 {
            cur_scale = 1.0;
        }

        let day_off = get::<i32>(t.g(g.day_offset));
        let time_off = get::<f32>(t.g(g.time_offset));
        let time_off_sec = (time_off * 86_400.0) as i32;

        let mut probe = cur_clock;
        t.add_seconds(&mut probe, (cur_scale * base_game_sec) as i32);
        let future_scale = t.get_time_scale_for_tod(time_of_day_fraction(&probe));
        if future_scale > cur_scale {
            probe = cur_clock;
            t.add_seconds(&mut probe, (future_scale * base_game_sec) as i32);
        }

        // Include `time_offset` before probing dynamic weather.
        t.add_seconds(&mut probe, time_off_sec);
        let mut probe_copy = probe;
        let mut sd_state = SeasonDayState::default();
        let mut eval_out = WeatherEvalOut::default();
        t.eval_dynamic_at_date(&mut probe_copy, &mut sd_state, &mut eval_out);

        t.start_overtime_weather(eval_out.next_type, rel_dur, 0);
        put::<u8>(t.g(g.release_pending), 0);
        put::<i32>(t.g(g.hold_until_epoch_sec), 0);

        if eval_out.interp < 1.0 {
            let shifted_frac = time_of_day_fraction(&probe_copy);
            let seg_end = t.find_segment_end_time(&sd_state, shifted_frac);
            let seg_start = t.find_segment_start_time(&sd_state, shifted_frac);
            let trans_frac = get::<f32>(t.g(g.transition_frac));
            let hold_frac = (seg_start + trans_frac * (seg_end - seg_start)).clamp(0.0, 0.9999);

            let (mut h, mut m, mut s) = (0u32, 0u32, 0u32);
            t.frac_day_to_hms(hold_frac, &mut h, &mut m, &mut s);

            // Compute `hold_until` in the same shifted clock domain as expiry checks.
            let mut shifted_now = cur_clock;
            t.add_days(&mut shifted_now, day_off);
            t.add_seconds(&mut shifted_now, time_off_sec);

            let mut hold_date = shifted_now;
            hold_date.hour = h.min(23) as i32;
            hold_date.minute = m.min(59) as i32;
            hold_date.second = s.min(59) as i32;
            hold_date.ms = 0;

            if t.diff_seconds(&shifted_now, &hold_date) < 0 {
                t.add_days(&mut hold_date, 1);
            }
            put::<i32>(t.g(g.hold_until_epoch_sec), t.epoch_seconds(&hold_date, 1970));
        }

        note!(
            "weather: synced Stage-2 release -> type #{} (rel={rel_dur:.0}s, hold={})",
            eval_out.next_type,
            get::<i32>(t.g(g.hold_until_epoch_sec))
        );
    }
    1
}

extern "system" fn hook_weather_clock_save(save_buf: usize) -> i64 {
    let orig: extern "system" fn(usize) -> i64 =
        unsafe { std::mem::transmute(original(&ORIG_WEATHER_CLOCK_SAVE, at().w.weather_clock_save)) };
    let ret = orig(save_buf);
    if let Ok(mut wd) = watchdog().lock() {
        wd.last_save_at = Some(Instant::now());
    }
    ret
}

extern "system" fn hook_weather_clock_load(save_buf: usize) -> u64 {
    let orig: extern "system" fn(usize) -> u64 =
        unsafe { std::mem::transmute(original(&ORIG_WEATHER_CLOCK_LOAD, at().w.weather_clock_load)) };
    let ret = orig(save_buf);
    coverage::reset();
    sky::reset();
    preview::reset();
    PENDING_SEASON_SYNC.store(true, Ordering::Release);
    if let Ok(mut wd) = watchdog().lock() {
        wd.clock_sample = None;
        wd.lock_accum_sec = 0.0;
        wd.mission_ended_at = None;
    }
    ret
}

unsafe fn release_weather_lock_on_game_thread(t: &At, reason: &str) {
    unsafe {
        t.lock_mutex();
        let g = &t.w.globals;
        let old_force = get::<i32>(t.g(g.force_type_idx));
        let old_freeze = get::<u8>(t.g(g.freeze_weather));

        put::<u8>(t.g(g.freeze_weather), 0);
        put::<i32>(t.g(g.override_type_idx), -1);
        put::<u8>(t.g(g.release_pending), 0);
        if get::<i32>(t.g(g.over_type_idx)) != -1 && get::<u8>(t.g(g.persist_after_over)) == 1 {
            put::<u8>(t.g(g.persist_after_over), 0);
        }
        if get::<i32>(t.g(g.force_type_idx)) >= 0 {
            hook_clear_weather_persist();
            if get::<i32>(t.g(g.force_type_idx)) >= 0 && get::<i32>(t.g(g.over_type_idx)) == -1 {
                t.clear_forced_weather();
            }
        }
        t.unlock_mutex();
        tracing::info!("weather: released orphaned lock (force=#{old_force}, frozen={old_freeze}) — {reason}");
    }
}

unsafe fn sync_season_on_game_thread(t: &At, target_rank: i32) {
    if !(0..MAX_SUBSEASONS as i32).contains(&target_rank) {
        return;
    }
    let dst_ci = (target_rank as usize) / 2;
    let dst_si = (target_rank as usize) % 2;
    unsafe {
        let g = &t.w.globals;
        let set_count = usize::from(get::<u16>(t.g(g.weather_set_count)));
        let sets = get::<*const SetEntry>(t.g(g.weather_sets_ptr));
        if sets.is_null() || dst_ci >= set_count {
            return;
        }
        let set = *sets.add(dst_ci);
        if set.cycles.is_null() || dst_si >= usize::from(set.count) {
            return;
        }
        let cyc = *set.cycles.add(dst_si);
        let cur_ci = get::<u32>(t.g(g.active_cycle_idx));
        let cur_si = get::<u32>(t.g(g.active_season_idx));

        t.lock_mutex();
        t.set_weather_cycle_season(set.hash, cyc.hash);
        t.unlock_mutex();
        tracing::info!(
            "weather: synced season ({cur_ci}, {cur_si}) -> ({dst_ci}, {dst_si}) (DOY {})",
            cyc.day_of_year
        );
    }
}

/// Fix 3b (stale hold timer), Fix 6 (monotonic season sync), and Fix 7
/// (free-roam orphaned-lock watchdog).
extern "system" fn hook_update_dynamic() {
    let t = at();
    let fix = FIX_ON.load(Ordering::Relaxed);
    if fix {
        unsafe { clear_stale_hold(t) };
        // Inspect the previously displayed blend before the preview can
        // select a wet slot on its very first evaluation.
        if sky::enabled() {
            unsafe { sky::step(t) };
        }
    }

    if preview::enabled() {
        preview::begin();
    }
    let orig: extern "system" fn() =
        unsafe { std::mem::transmute(original(&ORIG_UPDATE_DYNAMIC, at().w.update_dynamic)) };
    orig();
    if preview::enabled() {
        preview::end();
    }

    if fix {
        unsafe { after_update_dynamic(t) };
        unsafe { coverage::update(t) };
    }
    if log_enabled() {
        unsafe { log_state(t) };
    }
}

/// Fix 3b: Clear expired or mismatched hold timer before dynamic evaluation.
unsafe fn clear_stale_hold(t: &At) {
    unsafe {
        let g = &t.w.globals;
        let hold = get::<i32>(t.g(g.hold_until_epoch_sec));
        if hold > 0 {
            let clk = get::<DateTime>(t.g(g.clock));
            if clock_is_valid(&clk) {
                let mut shifted = clk;
                let day_off = get::<i32>(t.g(g.day_offset));
                let time_off = get::<f32>(t.g(g.time_offset));
                t.add_days(&mut shifted, day_off);
                t.add_seconds(&mut shifted, (time_off * 86_400.0) as i32);
                let now_sec = i64::from(t.epoch_seconds(&shifted, 1970));
                let hold64 = i64::from(hold);
                if hold64 < now_sec || hold64 > now_sec + 86_400 {
                    put::<i32>(t.g(g.hold_until_epoch_sec), 0);
                    note!("weather: cleared stale/mismatched hold timer ({:+}h)", (hold64 - now_sec) / 3600);
                }
            }
        }
    }
}

/// The master clock writes whole seconds to DateTime and advances this
/// millisecond remainder even between those seconds. Pausing preserves it.
#[derive(Clone, Copy, PartialEq)]
struct ClockTick {
    minute: i32,
    remainder: u32,
}

impl ClockTick {
    unsafe fn read(t: &At, clk: &DateTime) -> Self {
        Self {
            minute: clk.hour * 60 + clk.minute,
            remainder: unsafe { get::<u32>(t.g(t.w.globals.clock_remainder)) },
        }
    }
}

/// Credit only observed clock progress. Discard gaps, reverse steps and
/// clock jumps. The saved cheat-use bit is unrelated to the clock.
fn advancing_seconds(last: &mut Option<(ClockTick, Instant)>, tick: ClockTick, now: Instant) -> f32 {
    let Some((prev, at)) = last.replace((tick, now)) else { return 0.0 };
    let elapsed = now.saturating_duration_since(at);
    let minutes = (tick.minute - prev.minute).rem_euclid(1440);
    if minutes > 1 || (minutes == 0 && tick.remainder <= prev.remainder) || elapsed >= Duration::from_secs(1) {
        return 0.0;
    }
    elapsed.as_secs_f32().min(0.25)
}

/// Fix 6 and Fix 7, after the title's schedule update.
unsafe fn after_update_dynamic(t: &At) {
    unsafe {
        if !weather_tables_ready(t) {
            return;
        }
        let g = &t.w.globals;
        let clk = get::<DateTime>(t.g(g.clock));
        if !clock_is_valid(&clk) {
            return;
        }

        // Prime the runtime `DayPattern` map once tables are populated.
        let _ = ensure_season_map(t);

        let now = Instant::now();
        let on_mission = get::<u8>(t.g(g.on_mission_flag));
        let active_presets = get_active_preset_count(t);
        let force_type = get::<i32>(t.g(g.force_type_idx));
        let over_type = get::<i32>(t.g(g.over_type_idx));
        let pers_after = get::<u8>(t.g(g.persist_after_over));
        let rel_pending = get::<u8>(t.g(g.release_pending));
        let frozen = get::<u8>(t.g(g.freeze_weather));
        let script_prev = get::<i32>(t.g(g.script_trans_prev));
        let script_next = get::<i32>(t.g(g.script_trans_next));
        let cur_ci = get::<u32>(t.g(g.active_cycle_idx));
        let cur_si = get::<u32>(t.g(g.active_season_idx));
        let cur_rank = (cur_ci * 2 + cur_si) as i32;
        let story_min_rank = query_story_min_rank(t);

        let release_in_flight = rel_pending != 0 || (over_type != -1 && pers_after == 0);
        let script_trans_active = script_prev != -1 && script_next != -1;

        let mut release_reason: Option<&'static str> = None;
        let mut sync_target: Option<i32> = None;

        if let Ok(mut wd) = watchdog().lock() {
            let elapsed_sec = advancing_seconds(&mut wd.clock_sample, ClockTick::read(t, &clk), now);

            if (wd.prev_on_mission != 0 && on_mission == 0)
                || (wd.prev_active_presets > 0 && active_presets == 0)
            {
                wd.mission_ended_at = Some(now);
                wd.lock_accum_sec = 0.0;
            }
            wd.prev_on_mission = on_mission;
            wd.prev_active_presets = active_presets;

            if story_min_rank != wd.last_story_rank {
                if wd.last_story_rank >= 0 && story_min_rank > wd.last_story_rank {
                    PENDING_SEASON_SYNC.store(true, Ordering::Release);
                }
                wd.last_story_rank = story_min_rank;
            }

            // Fix 6: Monotonic season reconciliation (never demotes subseasons).
            if PENDING_SEASON_SYNC.load(Ordering::Acquire) {
                if story_min_rank <= cur_rank {
                    PENDING_SEASON_SYNC.store(false, Ordering::Release);
                } else if on_mission == 0
                    && active_presets == 0
                    && force_type < 0
                    && frozen == 0
                    && over_type == -1
                    && !script_trans_active
                {
                    PENDING_SEASON_SYNC.store(false, Ordering::Release);
                    sync_target = Some(story_min_rank);
                }
            }

            // Fix 7: Free-roam orphaned-lock / freeze watchdog.
            let has_lock = force_type >= 0 || frozen != 0;
            let in_freeroam =
                on_mission == 0 && active_presets == 0 && !release_in_flight && !script_trans_active;
            if has_lock && in_freeroam {
                if force_type != wd.tracked_lock_type || frozen != wd.tracked_frozen {
                    wd.tracked_lock_type = force_type;
                    wd.tracked_frozen = frozen;
                    wd.lock_accum_sec = 0.0;
                }
                let recent_mission = wd
                    .mission_ended_at
                    .is_some_and(|t0| now.saturating_duration_since(t0) < RECENT_WINDOW);
                let recent_save = wd
                    .last_save_at
                    .is_some_and(|t0| now.saturating_duration_since(t0) < RECENT_WINDOW);
                let (target_sec, why) = if recent_mission {
                    (POST_MISSION_GRACE_SEC, "post-mission grace elapsed")
                } else if recent_save {
                    (POST_SAVE_GRACE_SEC, "post-save grace elapsed")
                } else {
                    (FREEROAM_TIMEOUT_SEC, "free-roam timeout elapsed")
                };
                if elapsed_sec > 0.0 {
                    wd.lock_accum_sec += elapsed_sec;
                    if wd.lock_accum_sec >= target_sec {
                        wd.lock_accum_sec = 0.0;
                        wd.tracked_lock_type = -2;
                        wd.tracked_frozen = 0;
                        wd.mission_ended_at = None;
                        release_reason = Some(why);
                    }
                }
            } else {
                wd.lock_accum_sec = 0.0;
                wd.tracked_lock_type = -2;
                wd.tracked_frozen = 0;
            }
        }

        if let Some(target_rank) = sync_target
            && season_sync_enabled()
        {
            sync_season_on_game_thread(t, target_rank);
        }
        if let Some(why) = release_reason {
            release_weather_lock_on_game_thread(t, why);
        }
    }
}

// ---------------------------------------------------------------------------
// State log (`LARP_WEATHER_LOG=1`)
// ---------------------------------------------------------------------------

/// The weather state the log compares frame to frame. Values that move every
/// frame (the blend, timers, wetness) are left out and shown in the report.
#[derive(Clone, Copy, PartialEq)]
struct Snapshot {
    prev: u32,
    next: u32,
    force: i32,
    frozen: u8,
    override_type: i32,
    script_prev: i32,
    script_next: i32,
    over_type: i32,
    over_persist: u8,
    release_pending: u8,
    hold: i32,
    day_offset: i32,
    time_offset_bits: u32,
    cycle: u32,
    season: u32,
    on_mission: u8,
    presets: u32,
    wet_override_bits: u32,
    wet_b_override_bits: u32,
}

impl Snapshot {
    fn free_roam(&self) -> bool {
        self.on_mission == 0 && self.presets == 0 && self.force == -1 && self.frozen == 0
            && self.override_type == -1 && self.script_prev == -1 && self.script_next == -1
            && self.over_type == -1 && self.release_pending == 0 && self.hold <= 0
            && f32::from_bits(self.wet_override_bits) < 0.0 && f32::from_bits(self.wet_b_override_bits) < 0.0
    }
}

#[derive(Default)]
struct ClockLog {
    last_update: Option<Instant>,
    last_change: Option<(ClockTick, Instant)>,
    stalled: bool,
}

impl ClockLog {
    fn observe(&mut self, now: Instant, tick: Option<ClockTick>) -> Option<String> {
        if let Some(prev) = self.last_update.replace(now) {
            let gap = now.saturating_duration_since(prev);
            if gap >= LOG_GAP {
                self.last_change = None;
                self.stalled = false;
                return Some(format!("schedule updates resumed after {:.1} s without a callback", gap.as_secs_f32()));
            }
        }
        let Some(tick) = tick else {
            self.last_change = None;
            self.stalled = false;
            return None;
        };
        if let Some((prev, at)) = self.last_change {
            let dur = now.saturating_duration_since(at);
            if prev == tick {
                if dur >= LOG_GAP && !self.stalled {
                    self.stalled = true;
                    return Some(format!("clock unchanged for {:.1} s during schedule updates", dur.as_secs_f32()));
                }
                return None;
            }
            if self.stalled {
                self.stalled = false;
                self.last_change = Some((tick, now));
                return Some(format!("clock changed after {:.1} s", dur.as_secs_f32()));
            }
        }
        self.last_change = Some((tick, now));
        None
    }
}

#[derive(Default)]
struct LogState {
    clock: ClockLog,
    last: Option<Snapshot>,
    last_report: Option<Instant>,
    /// Change lines in the current second, and those left out because a
    /// value kept flipping (more than `MAX_CHANGE_LINES_PER_SEC`).
    second_start: Option<Instant>,
    second_lines: u32,
    skipped: u32,
}

const MAX_CHANGE_LINES_PER_SEC: u32 = 10;

static LOG_STATE: std::sync::LazyLock<Mutex<LogState>> = std::sync::LazyLock::new(Mutex::default);

unsafe fn snapshot(t: &At) -> Snapshot {
    let g = &t.w.globals;
    unsafe {
        let cur = get::<WeatherEvalOut>(t.g(g.current));
        Snapshot {
            prev: cur.prev_type,
            next: cur.next_type,
            force: get::<i32>(t.g(g.force_type_idx)),
            frozen: get::<u8>(t.g(g.freeze_weather)),
            override_type: get::<i32>(t.g(g.override_type_idx)),
            script_prev: get::<i32>(t.g(g.script_trans_prev)),
            script_next: get::<i32>(t.g(g.script_trans_next)),
            over_type: get::<i32>(t.g(g.over_type_idx)),
            over_persist: get::<u8>(t.g(g.persist_after_over)),
            release_pending: get::<u8>(t.g(g.release_pending)),
            hold: get::<i32>(t.g(g.hold_until_epoch_sec)),
            day_offset: get::<i32>(t.g(g.day_offset)),
            time_offset_bits: get::<u32>(t.g(g.time_offset)),
            cycle: get::<u32>(t.g(g.active_cycle_idx)),
            season: get::<u32>(t.g(g.active_season_idx)),
            on_mission: get::<u8>(t.g(g.on_mission_flag)),
            presets: get_active_preset_count(t),
            wet_override_bits: get::<u32>(t.g(g.wetness_override)),
            wet_b_override_bits: get::<u32>(t.g(g.wetness_b_override)),
        }
    }
}

// The paired day-pattern index used for seasonal lookups can describe a
// different forecast. Read the actual forecast and sky keys only when logging.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Catalog {
    type_count: u32,
    sky_count: u32,
    info_count: u32,
    _pad: [u8; 8],
    sky_len: u32,
    skies: usize,
    _info_capacity: u32,
    info_len: u32,
    infos: usize,
    _type_capacity: u32,
    type_len: u32,
    types: usize,
}

const _: () = assert!(std::mem::offset_of!(Catalog, types) == 0x38);

/// Lower-case name hashes. These labels describe the forecast, not measured precipitation.
fn forecast(hash: u32) -> Option<&'static str> {
    Some(match hash {
        0x614a_1f91 => "Sunny",
        0x36a8_3d84 => "Clear",
        0x30fd_af5c => "Clouds",
        0x7e85_4040 => "Scattered clouds",
        0xbb89_8d2d => "Overcast",
        0x2547_e9ac => "Mist",
        0xd61b_de01 => "Fog",
        0xae73_7644 => "Foggy",
        0x995c_7f44 => "Drizzle",
        0xe726_79d5 => "Shower",
        0x54a6_9840 => "Rain",
        0x7d71_0bf6 => "Heavy rain",
        0xb677_829f => "Thunder",
        0x7c1c_4a13 => "Thunderstorm",
        0x606d_fa69 => "Thunder and lightning",
        0x6515_d1fa => "Tropical storm",
        0x320d_0951 => "Hurricane",
        _ => return None,
    })
}

fn in_table(ptr: usize, start: usize, count: u32, stride: usize) -> bool {
    start != 0 && ptr.checked_sub(start).is_some_and(|offset| {
        offset % stride == 0 && offset / stride < count as usize
    })
}

impl Catalog {
    /// # Safety
    /// The loaded title owns these tables for the duration of the update callback.
    unsafe fn describe(&self, idx: i64) -> String {
        if idx < 0 {
            return "none".into();
        }
        let mut text = format!("#{idx}");
        let counts = (self.type_count, self.sky_count, self.info_count);
        if counts != (168, 25, 26)
            || counts != (self.type_len, self.sky_len, self.info_len)
            || idx >= i64::from(self.type_count)
            || self.types == 0
        {
            return text;
        }
        // The title builds a 0x38-byte entry with two optional pointers.
        // Only follow them if they point at a record in the respective table.
        let entry = self.types + idx as usize * 0x38;
        let sky = unsafe { get::<usize>(entry + 0x28) };
        let info = unsafe { get::<usize>(entry + 0x30) };
        let key = if in_table(info, self.infos, self.info_count, 0x28) {
            unsafe { get::<u32>(info) }
        } else {
            // Base weather types have a name key of their own and no info.
            unsafe { get::<u32>(entry) }
        };
        match forecast(key) {
            Some(label) => text.push_str(&format!(" {label}")),
            None => text.push_str(&format!(" key={key:08x}")),
        }
        if in_table(sky, self.skies, self.sky_count, 0x170) {
            text.push_str(&format!(" [sky={:08x}]", unsafe { get::<u32>(sky) }));
        }
        text
    }
}

fn yes_no(b: bool) -> &'static str {
    if b { "yes" } else { "no" }
}

fn override_text(bits: u32) -> String {
    let v = f32::from_bits(bits);
    if v >= 0.0 { format!("{v:.2}") } else { "off".into() }
}

/// `13:05` for a fraction of a day.
fn day_frac_text(frac: f32) -> String {
    let min = (frac.rem_euclid(1.0) * 1440.0).round() as i32 % 1440;
    format!("{:02}:{:02}", min / 60, min % 60)
}

fn changes(a: &Snapshot, b: &Snapshot) -> String {
    let mut out = Vec::new();
    if (a.prev, a.next) != (b.prev, b.next) {
        out.push("types");
    }
    if a.force != b.force {
        out.push("forced type");
    }
    if a.frozen != b.frozen {
        out.push("freeze");
    }
    if a.override_type != b.override_type {
        out.push("override type");
    }
    if (a.script_prev, a.script_next) != (b.script_prev, b.script_next) {
        out.push("script blend");
    }
    if (a.over_type, a.over_persist, a.release_pending) != (b.over_type, b.over_persist, b.release_pending) {
        out.push("timed change");
    }
    if a.hold != b.hold {
        out.push("hold");
    }
    if (a.day_offset, a.time_offset_bits) != (b.day_offset, b.time_offset_bits) {
        out.push("schedule offset");
    }
    if (a.cycle, a.season) != (b.cycle, b.season) {
        out.push("season");
    }
    if a.on_mission != b.on_mission {
        out.push("mission");
    }
    if a.presets != b.presets {
        out.push("presets");
    }
    if (a.wet_override_bits, a.wet_b_override_bits) != (b.wet_override_bits, b.wet_b_override_bits) {
        out.push("wetness override");
    }
    out.join(", ")
}

/// The state in one line, without the per-frame values.
unsafe fn state_text(t: &At, s: &Snapshot) -> String {
    let g = &t.w.globals;
    let catalog = unsafe { get::<Catalog>(t.g(g.catalog)) };
    let type_name = |idx| unsafe { catalog.describe(idx) };
    let interp = unsafe { get::<WeatherEvalOut>(t.g(g.current)) }.interp;
    let timed = if s.over_type == -1 {
        "none".to_string()
    } else {
        let left_s = unsafe { get::<f32>(t.g(g.over_rem_ms)) } / 1000.0;
        let dur_s = unsafe { get::<f32>(t.g(g.over_dur_ms)) } / 1000.0;
        format!(
            "to {} ({left_s:.0} of {dur_s:.0} s left, then {})",
            type_name(i64::from(s.over_type)),
            if s.over_persist != 0 { "forced" } else { "back to the schedule" }
        )
    };
    let release = if s.release_pending != 0 {
        let rel_s = unsafe { get::<f32>(t.g(g.release_dur)) };
        format!(", then released to the schedule over {rel_s:.0} s")
    } else {
        String::new()
    };
    let script = if s.script_prev >= 0 && s.script_next >= 0 {
        format!("{} -> {}", type_name(i64::from(s.script_prev)), type_name(i64::from(s.script_next)))
    } else {
        "none".into()
    };
    let hold = if s.hold > 0 {
        let clk = unsafe { get::<DateTime>(t.g(g.clock)) };
        if clock_is_valid(&clk) {
            // The hold is in schedule time: the clock plus both offsets.
            let mut shifted = clk;
            unsafe {
                t.add_days(&mut shifted, s.day_offset);
                t.add_seconds(&mut shifted, (f32::from_bits(s.time_offset_bits) * 86_400.0) as i32);
            }
            let left_s = i64::from(s.hold) - i64::from(unsafe { t.epoch_seconds(&shifted, 1970) });
            format!("for {:.0} game min", left_s as f64 / 60.0)
        } else {
            "set".into()
        }
    } else {
        "none".into()
    };
    format!(
        "showing {} -> {} at {:.0}%; forced {}, frozen {}, override {}, script blend {}, timed change {}{}, \
         hold {}; schedule offset {:+} d {:+.0} min, season {}/{}, mission {}, presets {}, wetness override {}/{}",
        type_name(i64::from(s.prev)),
        type_name(i64::from(s.next)),
        interp * 100.0,
        type_name(i64::from(s.force)),
        yes_no(s.frozen != 0),
        type_name(i64::from(s.override_type)),
        script,
        timed,
        release,
        hold,
        s.day_offset,
        f32::from_bits(s.time_offset_bits) * 1440.0,
        s.cycle,
        s.season,
        yes_no(s.on_mission != 0),
        s.presets,
        override_text(s.wet_override_bits),
        override_text(s.wet_b_override_bits),
    )
}

/// What the schedule says for now, and when its current slot ends.
unsafe fn schedule_text(t: &At) -> String {
    let g = &t.w.globals;
    unsafe {
        let clk = get::<DateTime>(t.g(g.clock));
        if !clock_is_valid(&clk) || !weather_tables_ready(t) {
            return "schedule not loaded".into();
        }
        let catalog = get::<Catalog>(t.g(g.catalog));
        let type_name = |idx| catalog.describe(idx);
        let time_off = get::<f32>(t.g(g.time_offset));
        let mut probe = clk;
        t.add_seconds(&mut probe, (time_off * 24.0 * 3600.0) as i32);
        let mut speed = 1;
        let label = if let Some((extra, factor)) = preview::offset() {
            preview::shift(t, &mut probe, extra);
            speed = factor;
            format!(" [weather preview x{factor}]")
        } else {
            String::new()
        };
        let mut sd = SeasonDayState::default();
        let mut out = WeatherEvalOut::default();
        t.eval_dynamic_at_date(&mut probe, &mut sd, &mut out);
        let frac = time_of_day_fraction(&probe);
        // The schedule chooses the first end strictly after the clock,
        // while the bounds helpers accept equality. Only advance the
        // diagnostic lookup, leaving the clock and the actual blend alone.
        let lookup = frac.next_up().min(1.0);
        let start = t.find_segment_start_time(&sd, lookup);
        let end = t.find_segment_end_time(&sd, lookup);
        let blend_end = start + get::<f32>(t.g(g.transition_frac)) * (end - start);

        let mut left = end - frac;
        if left < 0.0 {
            left += 1.0;
        }
        let left_game_min = left * 1440.0;
        let ms_per_min = t.effective_ms_per_game_min();
        let scale = get::<f32>(t.g(g.clock_time_scale));
        let real = if ms_per_min > 0 {
            format!(" (about {:.1} min real)", left_game_min * ms_per_min as f32 / 60_000.0 / speed as f32)
        } else {
            String::new()
        };
        format!(
            "game time {:04}-{:02}-{:02} {:02}:{:02}, {} effective ms per game minute, time-of-day scale x{scale:.2}; \
             schedule day {} at {}: {} -> {} at {:.0}%, slot {}-{} blending until {}, slot ends in {:.0} game min{real}{label}",
            clk.year,
            clk.month + 1,
            clk.day,
            clk.hour,
            clk.minute,
            ms_per_min,
            sd.day_idx,
            day_frac_text(frac),
            type_name(i64::from(out.prev_type)),
            type_name(i64::from(out.next_type)),
            out.interp * 100.0,
            day_frac_text(start),
            day_frac_text(end),
            day_frac_text(blend_end),
            left_game_min,
        )
    }
}

/// Logs the weather state when it changes, and a report with the schedule
/// and wetness every `report_every()`. Runs on the game thread after the
/// schedule update.
unsafe fn log_state(t: &At) {
    let Ok(mut st) = LOG_STATE.lock() else { return };
    let now = Instant::now();
    let clock = unsafe { get::<DateTime>(t.g(t.w.globals.clock)) };
    let tick = clock_is_valid(&clock).then(|| unsafe { ClockTick::read(t, &clock) });
    if let Some(message) = st.clock.observe(now, tick) {
        tracing::info!("weather: {message}");
        st.last_report = None;
    }
    let snap = unsafe { snapshot(t) };
    match st.last {
        None => tracing::info!("weather: state at start: {}", unsafe { state_text(t, &snap) }),
        Some(last) if last != snap => {
            if st.second_start.is_none_or(|t0| now.saturating_duration_since(t0) >= Duration::from_secs(1)) {
                st.second_start = Some(now);
                st.second_lines = 0;
            }
            if st.second_lines < MAX_CHANGE_LINES_PER_SEC {
                st.second_lines += 1;
                tracing::info!("weather: {} changed: {}", changes(&last, &snap), unsafe { state_text(t, &snap) });
            } else {
                st.skipped += 1;
            }
        }
        _ => {}
    }
    st.last = Some(snap);

    if st.last_report.is_some_and(|t0| now.saturating_duration_since(t0) < report_every()) {
        return;
    }
    st.last_report = Some(now);
    let g = &t.w.globals;
    let (rain, wet, wet_b) = unsafe {
        (get::<f32>(t.g(g.rain_level)), get::<f32>(t.g(g.wetness)), get::<f32>(t.g(g.wetness_b)))
    };
    let skipped = std::mem::take(&mut st.skipped);
    let skipped = if skipped > 0 {
        format!("; {skipped} change lines left out (over {MAX_CHANGE_LINES_PER_SEC} a second), expected 0")
    } else {
        String::new()
    };
    tracing::info!(
        "weather: report every {} s: {}\n  rain level {rain:.2}, wetness {wet:.2}/{wet_b:.2}{skipped}\n  {}",
        report_every().as_secs(),
        unsafe { schedule_text(t) },
        unsafe { state_text(t, &snap) },
    );
    coverage::report();
}

// ---------------------------------------------------------------------------
// Installation
// ---------------------------------------------------------------------------

fn env_disabled() -> bool {
    matches!(
        std::env::var("LARP_WEATHER_FIX")
            .ok()
            .as_deref()
            .map(|s| s.trim().to_ascii_lowercase())
            .as_deref(),
        Some("0" | "off" | "false" | "no")
    )
}

/// `LARP_WEATHER_LOG=1`: log the weather state (`log_state`).
fn log_enabled() -> bool {
    if preview::enabled() {
        return true;
    }
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        matches!(
            std::env::var("LARP_WEATHER_LOG")
                .ok()
                .as_deref()
                .map(|s| s.trim().to_ascii_lowercase())
                .as_deref(),
            Some("1" | "on" | "true" | "yes")
        )
    })
}

/// Fix 6 moves a save's season forward to match story progress, and the
/// next save keeps it: a change to the player's save they did not ask for,
/// so it is opt-in (`LARP_WEATHER_SEASON_SYNC=1`).
fn season_sync_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        matches!(
            std::env::var("LARP_WEATHER_SEASON_SYNC")
                .ok()
                .as_deref()
                .map(|s| s.trim().to_ascii_lowercase())
                .as_deref(),
            Some("1" | "on" | "true" | "yes")
        )
    })
}

/// Installs the dynamic weather and season fixes in the mapped image at `base`
/// if this build has a weather hook table (`larp_game::hooks::Hooks::weather`).
/// Call before the title runs.
pub fn install(blake3_hex: &str, base: usize) {
    let fix = !env_disabled();
    if !fix {
        tracing::info!("weather: fixes disabled by LARP_WEATHER_FIX");
        if !log_enabled() {
            return;
        }
    }
    let Some(w) = larp_game::hooks::hooks(blake3_hex).and_then(|h| h.weather) else {
        tracing::debug!("weather: no hook table for this build");
        return;
    };

    let _ = AT.set(At { w, base });
    FIX_ON.store(fix, Ordering::Relaxed);

    if !fix {
        // Only the state log: the schedule update hook, passing through.
        let f = w.update_dynamic;
        let hook = hook_update_dynamic as *const () as usize;
        // SAFETY: as below.
        match unsafe { larp_loader::detour(base + f.rva, f.entry, f.rip_relative, hook, &ORIG_UPDATE_DYNAMIC) } {
            Ok(()) => tracing::info!("weather: state log on, report every {} s", report_every().as_secs()),
            Err(e) => tracing::warn!("weather: update_dynamic at title+{:#x} not detoured, no state log: {e}", f.rva),
        }
        return;
    }

    // Fix 1: 3-byte surgical patch (`mov r8b, 1` -> `mov r8b, bl`).
    let p = w.overtime_persist_patch;
    let mut placed = 0usize;
    // SAFETY: the table is for this exact image (its BLAKE3 hash), mapped at
    // `base`, and no title code runs yet; `patch` checks `p.old` before writing.
    match unsafe { larp_loader::patch(base + p.rva, p.old, p.new) } {
        Ok(()) => placed += 1,
        Err(e) => tracing::warn!("weather: overtime persist patch at title+{:#x} skipped: {e}", p.rva),
    }

    let detours: [(&str, Function, usize, &AtomicUsize); 10] = [
        (
            "clear_weather_persist",
            w.clear_weather_persist,
            hook_clear_weather_persist as *const () as usize,
            &ORIG_CLEAR_WEATHER_PERSIST,
        ),
        (
            "reset_weather_overrides",
            w.reset_weather_overrides,
            hook_reset_weather_overrides as *const () as usize,
            &ORIG_RESET_WEATHER_OVERRIDES,
        ),
        (
            "find_weather_in_season",
            w.find_weather_in_season,
            hook_find_weather_in_season as *const () as usize,
            &ORIG_FIND_WEATHER_IN_SEASON,
        ),
        (
            "handoff_to_dynamic",
            w.handoff_to_dynamic,
            hook_handoff_to_dynamic as *const () as usize,
            &ORIG_HANDOFF_TO_DYNAMIC,
        ),
        (
            "eval_offset_hours",
            w.eval_offset_hours,
            hook_eval_offset_hours as *const () as usize,
            &ORIG_EVAL_OFFSET_HOURS,
        ),
        (
            "get_prev_day_pattern",
            w.get_prev_day_pattern,
            hook_get_prev_day_pattern as *const () as usize,
            &ORIG_GET_PREV_DAY_PATTERN,
        ),
        (
            "update_dynamic",
            w.update_dynamic,
            hook_update_dynamic as *const () as usize,
            &ORIG_UPDATE_DYNAMIC,
        ),
        (
            "update_overtime",
            w.update_overtime,
            hook_update_overtime as *const () as usize,
            &ORIG_UPDATE_OVERTIME,
        ),
        (
            "weather_clock_save",
            w.weather_clock_save,
            hook_weather_clock_save as *const () as usize,
            &ORIG_WEATHER_CLOCK_SAVE,
        ),
        (
            "weather_clock_load",
            w.weather_clock_load,
            hook_weather_clock_load as *const () as usize,
            &ORIG_WEATHER_CLOCK_LOAD,
        ),
    ];

    let mut schedule_installed = false;
    for (name, f, hook, original) in detours {
        // SAFETY: exact build image mapped at `base`, before any title thread
        // starts; `detour` verifies `f.entry` before patching.
        match unsafe { larp_loader::detour(base + f.rva, f.entry, f.rip_relative, hook, original) } {
            Ok(()) => {
                placed += 1;
                schedule_installed |= f.rva == w.update_dynamic.rva;
            }
            Err(e) => tracing::warn!("weather: {name} at title+{:#x} not detoured: {e}", f.rva),
        }
    }

    if schedule_installed {
        preview::install(at());
        coverage::install(at());
    }
    tracing::info!("weather: dynamic weather & season fixes installed ({placed}/11 hooks)");
    // The state log runs from the schedule update's detour.
    if log_enabled() {
        if schedule_installed {
            tracing::info!("weather: state log on, report every {} s", report_every().as_secs());
        } else {
            tracing::warn!("weather: update_dynamic not detoured, no state log");
        }
    }
}

#[cfg(test)]
mod log_text_tests {
    use super::*;

    fn snap() -> Snapshot {
        Snapshot {
            prev: 1,
            next: 8,
            force: -1,
            frozen: 0,
            override_type: -1,
            script_prev: -1,
            script_next: -1,
            over_type: -1,
            over_persist: 0,
            release_pending: 0,
            hold: 0,
            day_offset: 0,
            time_offset_bits: 0,
            cycle: 0,
            season: 0,
            on_mission: 0,
            presets: 0,
            wet_override_bits: (-0.01f32).to_bits(),
            wet_b_override_bits: (-0.01f32).to_bits(),
        }
    }

    #[test]
    fn pre_load_placeholder_is_not_a_weather_test_session() {
        let mut clock = DateTime { year: 1970, day: 1, hour: 12, ..DateTime::default() };
        assert!(clock_is_valid(&clock));
        assert!(!trial_clock(&clock));
        clock.year = 2019;
        assert!(trial_clock(&clock));
    }

    #[test]
    fn skip_occupied_or_controlled_weather() {
        let mut s = snap();
        assert!(sky::inactive(&s));
        s.next = 61;
        assert!(!sky::inactive(&s));
        s.next = 8;
        s.prev = 60;
        assert!(!sky::inactive(&s));
        s.prev = 1;
        s.on_mission = 1;
        assert!(!sky::inactive(&s));
        s.on_mission = 0;
        s.force = 2;
        assert!(!sky::inactive(&s));
    }

    #[test]
    fn only_advancing_time_counts_towards_weather_release() {
        let start = Instant::now();
        let mut sample = None;
        let mut tick = |minute, remainder, wall_ms| {
            let time = ClockTick { minute, remainder };
            advancing_seconds(&mut sample, time, start + Duration::from_millis(wall_ms))
        };
        assert_eq!(tick(1439, 100, 0), 0.0);
        assert_eq!(tick(1439, 100, 75), 0.0);
        assert_eq!(tick(1439, 125, 100), 0.025);
        assert_eq!(tick(0, 0, 500), 0.25);
        assert_eq!(tick(0, 25, 5_000), 0.0);
        assert_eq!(tick(0, 125, 5_100), 0.1);
        assert_eq!(tick(0, 20, 5_200), 0.0);
        assert_eq!(tick(10, 0, 5_300), 0.0);
        assert_eq!(tick(8, 0, 5_400), 0.0);
    }

    #[test]
    fn slow_game_seconds_still_advance_the_watchdog_each_frame() {
        let start = Instant::now();
        for ms_per_sec in [500, 1000] {
            let mut last = None;
            let mut total = 0.0;
            for ms in (0..=ms_per_sec).step_by(25) {
                let tick = ClockTick { minute: 5, remainder: ms };
                let now = start + Duration::from_millis(ms as u64);
                total += advancing_seconds(&mut last, tick, now);
            }
            assert!((total - ms_per_sec as f32 / 1000.0).abs() < 1e-5);
        }
    }

    #[test]
    fn debug_distinguishes_stopped_clock_from_missing_updates() {
        let mut log = ClockLog::default();
        let start = Instant::now();
        let mut tick = |remainder, wall| {
            let clock = ClockTick { minute: 1, remainder };
            log.observe(start + Duration::from_secs(wall), Some(clock))
        };
        assert_eq!(tick(0, 0), None);
        assert_eq!(tick(0, 3), None);
        assert!(tick(0, 5).unwrap().contains("clock unchanged"));
        assert_eq!(tick(0, 6), None);
        assert!(tick(1, 7).unwrap().contains("clock changed"));
        assert!(tick(1, 97).unwrap().contains("without a callback"));
        assert_eq!(tick(1, 98), None);
    }

    #[test]
    fn forecast_and_sky_are_independent_and_missing_tables_are_safe() {
        let mut types = vec![0usize; 168 * 7];
        let mut info = vec![0u32; 26 * 10];
        let mut skies = vec![0u32; 25 * 92];
        info[10] = 0x36a8_3d84;
        info[20] = 0xe726_79d5;
        skies[92] = 0x1234;
        let mut c = Catalog {
            type_count: 168,
            sky_count: 25,
            info_count: 26,
            type_len: 168,
            sky_len: 25,
            info_len: 26,
            types: types.as_mut_ptr() as usize,
            infos: info.as_ptr() as usize,
            skies: skies.as_ptr() as usize,
            ..Default::default()
        };
        types[5] = c.skies + 0x170;
        types[6] = c.infos + 0x28;
        types[12] = types[5];
        types[13] = c.infos + 0x50;
        // SAFETY: the three buffers above outlive all reads below.
        unsafe {
            assert_eq!(c.describe(0), "#0 Clear [sky=00001234]");
            assert_eq!(c.describe(1), "#1 Shower [sky=00001234]");
            assert_eq!(c.describe(-1), "none");
            assert_eq!(c.describe(168), "#168");
            types[5] = c.skies + 1;
            types[6] = c.infos + 26 * 0x28;
            types[0] = 0x614a_1f91;
            assert_eq!(c.describe(0), "#0 Sunny");
            c.type_len = 0;
            assert_eq!(c.describe(0), "#0");
            c.type_len = 168;
            c.type_count = 1;
            assert_eq!(c.describe(0), "#0");
            assert_eq!(Catalog::default().describe(0), "#0");
        }
    }

    #[test]
    fn day_fractions_read_as_clock_times() {
        assert_eq!(day_frac_text(0.0), "00:00");
        assert_eq!(day_frac_text(0.5), "12:00");
        assert_eq!(day_frac_text(13.0 / 24.0 + 5.0 / 1440.0), "13:05");
        // The last half minute of a day rounds to midnight, not 24:00.
        assert_eq!(day_frac_text(1.0 - 0.1 / 1440.0), "00:00");
        assert_eq!(day_frac_text(-0.25), "18:00");
        assert_eq!(day_frac_text(1.25), "06:00");
        assert_eq!(day_frac_text(f32::NAN), "00:00");
    }

    #[test]
    fn negative_overrides_read_as_off() {
        assert_eq!(override_text((-0.01f32).to_bits()), "off");
        assert_eq!(override_text(0.0f32.to_bits()), "0.00");
        assert_eq!(override_text(0.75f32.to_bits()), "0.75");
    }

    #[test]
    fn changes_name_what_moved() {
        let a = snap();
        assert_eq!(changes(&a, &a), "");
        let b = Snapshot { next: 9, force: 8, wet_override_bits: 1.0f32.to_bits(), ..a };
        assert_eq!(changes(&a, &b), "types, forced type, wetness override");
    }
}
