//! Debug the natural sequence of weather without speeding up the world.
//! Intercept only the schedule's own evaluation. Keep its day, offsets and
//! clock intact and ask the same evaluator for the alternate blend.

use super::{At, DateTime, SeasonDayState, SetEntry, WeatherEvalOut, at, trial_clock, get, snapshot, weather_tables_ready};
use std::sync::{Mutex, OnceLock};
use std::sync::atomic::{AtomicUsize, Ordering};

const DAY: i64 = 86_400;
static ORIGINAL: AtomicUsize = AtomicUsize::new(0);
static CONFIG: OnceLock<Config> = OnceLock::new();
static CLOCK: Mutex<Option<Clock>> = Mutex::new(None);

#[derive(Clone, Copy, Debug)]
struct Config {
    speed: i64,
    start: Option<i64>,
}

fn parse(speed: &str, start: Option<&str>) -> Option<Config> {
    let speed = speed.parse().ok()?;
    if !(1..=240).contains(&speed) {
        return None;
    }
    let start = if let Some(text) = start {
        let (day, hm) = text.split_once('@')?;
        let (h, m) = hm.split_once(':')?;
        let (day, h, m) = (day.parse::<u16>().ok()?, h.parse::<u8>().ok()?, m.parse::<u8>().ok()?);
        if h >= 24 || m >= 60 {
            return None;
        }
        Some(i64::from(day) * DAY + i64::from(h) * 3600 + i64::from(m) * 60)
    } else {
        None
    };
    Some(Config { speed, start })
}

struct Clock {
    cycle: (u32, u32),
    previous: i64,
    extra: i64,
    held: bool,
}

impl Config {
    fn advance(self, clock: &mut Option<Clock>, cycle: (u32, u32), period: i64, current: i64) -> Option<i64> {
        if period <= 0 || self.start.is_some_and(|s| s >= period) {
            *clock = None;
            return None;
        }
        let c = clock.get_or_insert(Clock {
            cycle, previous: current, extra: self.start.unwrap_or(current) - current, held: false,
        });
        let delta = (current - c.previous).rem_euclid(period);
        if c.held && c.cycle == cycle {
            // Resume at the exact weather position before the interruption.
            c.extra += c.previous - current;
        } else if c.cycle != cycle || delta > 120 {
            c.extra = self.start.unwrap_or(current) - current;
        } else {
            c.extra += delta * (self.speed - 1);
        }
        c.cycle = cycle;
        c.held = false;
        c.previous = current;
        c.extra = c.extra.rem_euclid(period);
        Some(c.extra)
    }
}

pub(super) fn reset() {
    if let Ok(mut clock) = CLOCK.lock() {
        *clock = None;
    }
}

pub(super) fn enabled() -> bool {
    CONFIG.get().is_some()
}

pub(super) fn install(t: &At) {
    let speed = std::env::var("LARP_WEATHER_SPEED").unwrap_or_else(|_| "1".into());
    let start = std::env::var("LARP_WEATHER_START").ok();
    let Some(config) = parse(&speed, start.as_deref()) else {
        tracing::warn!("weather: invalid preview speed or start, using normal schedule");
        return;
    };
    if config.speed == 1 && config.start.is_none() {
        return;
    }
    let f = t.w.eval_schedule;
    // SAFETY: exact image table, checked prologue, before title startup.
    match unsafe { larp_loader::detour(t.f(f.rva), f.entry, f.rip_relative, evaluate as *const () as usize, &ORIGINAL) } {
        Ok(()) => {
            let _ = CONFIG.set(config);
            tracing::info!(speed = config.speed, ?start, "weather: free-roam schedule preview enabled");
        }
        Err(e) => tracing::warn!("weather: preview unavailable, using normal schedule: {e}"),
    }
}

// One update thread. The log reads this immediately after the original update.
// Clear it before every update, including updates that skip evaluation entirely.
thread_local! {
    static OFFSET: std::cell::Cell<Option<i64>> = const { std::cell::Cell::new(None) };
}

pub(super) fn begin() {
    OFFSET.set(None);
}

// A script, preset or freeze may skip the evaluator entirely.
pub(super) fn end() {
    if OFFSET.get().is_none() && let Ok(mut clock) = CLOCK.lock() && let Some(c) = clock.as_mut() {
        c.held = true;
    }
}

pub(super) fn offset() -> Option<(i64, i64)> {
    Some((OFFSET.get()?, CONFIG.get()?.speed))
}

pub(super) unsafe fn shift(t: &At, date: &mut DateTime, seconds: i64) {
    unsafe {
        t.add_days(date, (seconds / DAY) as i32);
        t.add_seconds(date, (seconds % DAY) as i32);
    }
}

extern "system" fn evaluate(hours: f32, state: *mut SeasonDayState, out: *mut WeatherEvalOut) -> u64 {
    // SAFETY: the two indexed callers supply the same three arguments.
    let orig: extern "system" fn(f32, *mut SeasonDayState, *mut WeatherEvalOut) -> u64 =
        unsafe { std::mem::transmute(ORIGINAL.load(Ordering::Acquire)) };
    let result = orig(hours, state, out);
    let t = at();
    let g = &t.w.globals;
    if state as usize != t.g(g.active_cycle_idx) || out as usize != t.g(g.current) {
        return result; // A forecast query, with its own local state.
    }
    let Some(config) = CONFIG.get() else { return result };
    // SAFETY: only the title's own dynamic update writes these two globals
    // together. The original just populated them from the loaded tables.
    unsafe {
        let mut date = get::<DateTime>(t.g(g.clock));
        if !trial_clock(&date) || !weather_tables_ready(t) || !snapshot(t).free_roam() || !hours.is_finite() {
            return result;
        }
        let sd = get::<SeasonDayState>(state as usize);
        let sets = get::<*const SetEntry>(t.g(g.weather_sets_ptr));
        let cycle = *(*sets.add(sd.cycle_idx as usize)).cycles.add(sd.season_idx as usize);
        if sd.day_idx >= u32::from(cycle.count) {
            return result;
        }
        t.add_seconds(&mut date, (hours * 3600.0) as i32);
        let seconds = i64::from(date.hour * 3600 + date.minute * 60 + date.second);
        let current = i64::from(sd.day_idx) * DAY + seconds;
        let Ok(mut clock) = CLOCK.lock() else { return result };
        let Some(extra) = config.advance(&mut clock, (sd.cycle_idx, sd.season_idx), i64::from(cycle.count) * DAY, current) else {
            static WARN: std::sync::Once = std::sync::Once::new();
            WARN.call_once(|| tracing::warn!(days = cycle.count, "weather: preview day outside this calendar, keeping normal schedule"));
            return result;
        };
        drop(clock);
        shift(t, &mut date, extra);
        let mut local = SeasonDayState::default();
        t.eval_dynamic_at_date(&mut date, &mut local, out);
        OFFSET.set(Some(extra));
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_tracks_clock_pause_midnight_and_cycle_wrap() {
        let cfg = parse("12", Some("33@05:30")).unwrap();
        let mut clock = None;
        let period = 54 * DAY;
        let mut at = |now| (now + cfg.advance(&mut clock, (0, 1), period, now).unwrap()) % period;
        let start = 33 * DAY + 19_800;
        assert_eq!(at(period - 1), start);
        assert_eq!(at(period - 1), start);
        assert_eq!(at(0), start + 12);
        assert_eq!(at(10), start + 132);
        assert_eq!(at(500), start);
    }

    #[test]
    fn wet_start_and_short_presets_do_not_rewind_the_preview() {
        let cfg = parse("10", Some("33@06:30")).unwrap();
        let mut clock = None;
        let start = 33 * DAY + 23_400;
        let period = 54 * DAY;
        let at = |c: &mut Option<Clock>, now| (now + cfg.advance(c, (0, 1), period, now).unwrap()) % period;
        assert_eq!(at(&mut clock, 0), start);
        assert_eq!(at(&mut clock, 6), start + 60);
        for now in [8, 16, 200] {
            clock.as_mut().unwrap().held = true;
            assert_eq!(at(&mut clock, now), start + 60);
        }
        assert_eq!(at(&mut clock, 202), start + 80);
    }

    #[test]
    fn reject_invalid_or_out_of_season_preview_and_reset_on_switch() {
        for input in ["1@24:00", "1@12:60", "1@-1:00", "missing"] {
            assert!(parse("20", Some(input)).is_none());
        }
        for speed in ["0", "-2", "1.5", "241"] {
            assert!(parse(speed, None).is_none());
        }
        let cfg = parse("60", Some("33@05:30")).unwrap();
        assert_eq!(cfg.advance(&mut None, (0, 1), 33 * DAY, 0), None);
        let cfg = parse("60", None).unwrap();
        let mut clock = None;
        assert_eq!(cfg.advance(&mut clock, (0, 1), 54 * DAY, 1), Some(0));
        assert_eq!(cfg.advance(&mut clock, (0, 1), 54 * DAY, 2), Some(59));
        assert_eq!(cfg.advance(&mut clock, (1, 0), 54 * DAY, 3), Some(0));
    }
}
