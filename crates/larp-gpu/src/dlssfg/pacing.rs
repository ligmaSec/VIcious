//! Timing of the local FSR 2x presenter only. An SDK proxy owns its own
//! deadlines. Never use Present returns as a clock for display scanout.
use std::sync::OnceLock;
use std::time::{Duration, Instant};

#[derive(Clone, Copy)]
pub(super) struct Call {
    pub entered: Instant,
    pub returned: Instant,
}

/// vkd3d-proton queues the picture inside Present before its latency wait.
/// A slow return is not extra preparation. Reclaim at most a quarter step
/// and never postpone catch-up if the old deadline has already passed.
fn deadline(origin: Instant, step: Duration, first: Option<Call>, trial: bool) -> Instant {
    let due = origin + step;
    match first {
        Some(call) if trial && call.returned < due => {
            due + call.entered.saturating_duration_since(origin).min(step / 4)
        }
        _ => due,
    }
}

fn trial() -> bool {
    static TRIAL: OnceLock<bool> = OnceLock::new();
    *TRIAL.get_or_init(|| std::env::var("LARP_FSR_FG_PACING").is_ok_and(|v| v == "present"))
}

#[derive(Clone, Copy)]
struct Pair {
    arrival: Instant,
    generated: Call,
    due: Instant,
    kept: Option<Call>,
}

// Only the presenting side accesses these figures, under its existing lock.
// Aggregate instead of logging per frame or taking another lock on the pacer.
#[derive(Default)]
pub(super) struct Pacing {
    previous: Option<Pair>,
    since: Option<Instant>,
    n: u32,
    totals: [u64; 9],
    maxima: [u64; 9],
}

impl Pacing {
    // A cut breaks the current pair. Keep completed samples so frequent
    // cuts cannot silently erase an entire reporting window.
    pub(super) fn discontinuity(&mut self) {
        self.previous = None;
    }

    pub(super) fn kept(&mut self, call: Option<Call>) {
        if let Some(pair) = &mut self.previous {
            pair.kept = call;
        }
    }

    pub(super) fn generated(
        &mut self,
        arrival: Instant,
        origin: Instant,
        step: Duration,
        first: Option<Call>,
    ) -> Instant {
        let trial = trial();
        let due = deadline(origin, step, first, trial);
        if !crate::cardzones::times() {
            return due;
        }
        let Some(generated) = first else {
            self.discontinuity();
            return due;
        };
        let next = Pair {
            arrival,
            generated,
            due,
            kept: None,
        };
        self.push(next, trial);
        due
    }

    fn push(&mut self, next: Pair, trial: bool) {
        if let Some(prev) = self.previous.replace(next) {
            self.collect(prev, next, trial);
        }
    }

    fn collect(&mut self, prev: Pair, next: Pair, trial: bool) {
        let Some(kept) = prev.kept else { return };
        let base = next.arrival.duration_since(prev.arrival);
        if base >= Duration::from_millis(250) {
            return;
        }
        let first = prev.generated;
        let last = next.generated;
        let before = kept.entered.duration_since(first.entered);
        let after = last.entered.duration_since(kept.entered);
        let values = [
            base,
            first.entered.duration_since(prev.arrival),
            first.returned.duration_since(first.entered),
            kept.returned.duration_since(kept.entered),
            kept.entered.saturating_duration_since(prev.due),
            before,
            after,
            before.abs_diff(after),
            kept.returned
                .duration_since(first.returned)
                .abs_diff(last.returned.duration_since(kept.returned)),
        ];
        for (i, d) in values.into_iter().enumerate() {
            let us = super::micros(d) as u64;
            self.totals[i] += us;
            self.maxima[i] = self.maxima[i].max(us);
        }
        self.n += 1;
        let start = *self.since.get_or_insert(prev.arrival);
        if next.arrival.duration_since(start) >= Duration::from_secs(5) {
            let n = self.n;
            let mode = if trial { "present" } else { "baseline" };
            let [
                base,
                lead,
                gen_wait,
                real_wait,
                late,
                first,
                second,
                entry,
                returned,
            ] = self.totals.map(|v| v as f64 / (1000. * f64::from(n)));
            let max = self.maxima.map(|v| v as f64 / 1000.);
            tracing::info!(
                "FSR 2x pacing ({mode}), {n} complete pairs, mean ms: arrival interval {base:.2}, to first Present {lead:.2}, \
                 waits generated {gen_wait:.2} kept {real_wait:.2}, kept past due {late:.2}, call gaps generated-kept {first:.2} \
                 kept-generated {second:.2}, absolute gap difference at entry {entry:.2} at return {returned:.2}; \
                 max ms: arrival interval {:.2}, to first Present {:.2}, kept past due {:.2}, difference at entry {:.2} at return {:.2}",
                max[0],
                max[1],
                max[4],
                max[7],
                max[8]
            );
            self.since = Some(next.arrival);
            self.n = 0;
            self.totals = [0; 9];
            self.maxima = [0; 9];
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn trial_recovers_preparation_without_adding_the_present_wait() {
        let t = Instant::now();
        let ms = Duration::from_millis;
        let call = |a, b| {
            Some(Call {
                entered: t + ms(a),
                returned: t + ms(b),
            })
        };
        let due = |c, trial| deadline(t, ms(12), c, trial).duration_since(t);
        assert_eq!(due(call(2, 9), false), ms(12));
        assert_eq!(due(call(2, 9), true), ms(14));
        assert_eq!(due(call(2, 3), true), ms(14));
        assert_eq!(due(call(7, 8), true), ms(15));
        assert_eq!(due(call(2, 12), true), ms(12));
        assert_eq!(due(call(19, 20), true), ms(12));
        assert_eq!(due(None, true), ms(12));
    }

    #[test]
    fn separate_call_and_return_asymmetry_and_skip_missing_pairs() {
        let t = Instant::now();
        let at = |ms| t + Duration::from_millis(ms);
        let call = |a, b| Call {
            entered: at(a),
            returned: at(b),
        };
        let first = Pair {
            arrival: t,
            generated: call(2, 9),
            due: at(14),
            kept: Some(call(14, 15)),
        };
        let next = Pair {
            arrival: at(24),
            generated: call(26, 33),
            due: at(38),
            kept: None,
        };
        let mut p = Pacing::default();
        p.collect(first, next, false);
        assert_eq!(
            p.totals,
            [24000, 2000, 7000, 1000, 0, 12000, 12000, 0, 12000]
        );
        p.collect(
            Pair {
                kept: None,
                ..first
            },
            next,
            false,
        );
        p.collect(
            first,
            Pair {
                arrival: at(500),
                ..next
            },
            false,
        );
        assert_eq!(p.n, 1);
        p.push(first, false);
        p.discontinuity();
        p.push(next, false);
        assert_eq!(p.n, 1);
        assert_eq!(p.since, Some(t));
        assert_eq!(p.totals[0], 24_000);
    }
}
