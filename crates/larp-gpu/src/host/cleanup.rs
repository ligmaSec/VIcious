//! Maintenance while earlier submissions are still running.
//! The caller owns the submission lock and PrepareGuard, never SweepGuard.
use crate::cardmem::{Figures, MARGIN_LEAST};
use std::sync::OnceLock;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Mode {
    Settle,
    Defer,
    Incremental,
}

pub(super) fn mode() -> Mode {
    static MODE: OnceLock<Mode> = OnceLock::new();
    *MODE.get_or_init(|| configured_mode(std::env::var_os("LARP_SWEEP_SETTLE").as_deref()))
}

fn configured_mode(value: Option<&std::ffi::OsStr>) -> Mode {
    match value {
        None => Mode::Incremental,
        Some(v) if v == "incremental" => Mode::Incremental,
        Some(v) if v == "0" => Mode::Defer,
        // Explicit 1 and unrecognised values retain the original behaviour.
        Some(_) => Mode::Settle,
    }
}

impl Mode {
    pub(super) fn log_decisions(self) -> bool {
        self == Self::Defer || (self == Self::Incremental && crate::hitch::enabled())
    }
}

// Limit retention of the caches whose descriptor rewrites still require
// full idle. Under pressure keep the existing deferred mode's upper bound.
const MAX_IDLE_MS: u64 = 120_000;
const MIN_RAM: u64 = 4 << 30;

fn deadline(age: u64, budget: Option<(Figures, u64)>, ram: Option<u64>) -> Result<u64, &'static str> {
    let (f, slack) = budget.ok_or("no budget")?;
    if ram.is_none_or(|bytes| bytes < MIN_RAM) {
        return Err("low or unknown system memory");
    }
    let limit = if f.used < f.target() {
        MAX_IDLE_MS
    } else {
        // Preserve the minimum physical margin even if every texture heap
        // is empty. Slack can be fragmented, so require a whole streaming
        // reserve plus the amount over target before delaying a full sweep.
        if f.budget.saturating_sub(f.used) <= MARGIN_LEAST {
            return Err("critical memory pressure");
        }
        if slack < f.reserve().saturating_add(f.used - f.target()) {
            return Err("low texture reserve");
        }
        super::SWEEP_MAX_MS
    };
    if age >= limit {
        return Err("full cleanup deadline");
    }
    Ok(limit)
}

/// Return the latest permitted full-sweep age, or ask the caller for
/// its regular relay wait and full sweep. Never release a live slot.
pub(super) fn maintain(age: u64, reason: &mut &'static str) -> Option<u64> {
    // Include both memory queries in the cost charged to this submission.
    let start = crate::hitch::enabled().then(std::time::Instant::now);
    let budget = crate::cardmem::sweep_budget();
    let limit = match deadline(age, budget, super::available_physical_ram()) {
        Err(why) => {
            if let Some(start) = start {
                let decision_us = start.elapsed().as_micros() as u64;
                crate::hitch::sweep(decision_us, None);
                tracing::info!(age_ms = age, decision_us, reason = why, "sweep: full cleanup needed");
            }
            *reason = why;
            return None;
        }
        Ok(ms) => ms,
    };
    if let Some((f, slack)) = budget {
        let released = reclaim_finished(f.used >= f.target());
        if let Some(start) = start {
            let us = start.elapsed().as_micros() as u64;
            crate::hitch::sweep(us, None);
            tracing::info!(
                age_ms = age, limit_ms = limit, cleanup_us = us, heaps_released = released,
                headroom_mib = f.budget.saturating_sub(f.used) >> 20, texture_free_mib = slack >> 20,
                "sweep: incremental cleanup"
            );
        }
    }
    Some(limit)
}

/// Small/copy lists, upload arenas and placed textures each check FINISHED
/// against their own last use. Empty heaps and spare scratch have no users.
/// Keep descriptor updates, RT remakes, numbered copies and loose shadows
/// exclusively in the quiescent sweep. Never advance FINISHED here.
fn reclaim_finished(pressure: bool) -> usize {
    crate::pipeline::save_lists_soon();
    super::sweep_lists();
    crate::shadow::trim_staging();
    crate::heapfeed::trim_staging();
    crate::resource::reclaim_placed();
    if pressure {
        super::trim_spare_scratch();
        return crate::heaps::trim_empty_card();
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    const MIB: u64 = 1 << 20;
    const RAM: Option<u64> = Some(8 << 30);

    #[test]
    fn default_is_incremental_and_explicit_modes_are_preserved() {
        assert_eq!(configured_mode(None), Mode::Incremental);
        assert_eq!(configured_mode(Some("incremental".as_ref())), Mode::Incremental);
        assert_eq!(configured_mode(Some("0".as_ref())), Mode::Defer);
        for value in ["1", "", "invalid"] {
            assert_eq!(configured_mode(Some(value.as_ref())), Mode::Settle);
        }
    }

    fn sample(room: u64, free: u64) -> Option<(Figures, u64)> {
        let budget = 14 << 30;
        Some((Figures { budget, system: budget, used: budget - room * MIB }, free * MIB))
    }

    #[test]
    fn slack_cannot_replace_the_physical_margin() {
        for room in [0, 100, 256] {
            assert!(deadline(5001, sample(room, 4096), RAM).is_err());
        }
        // 14 GiB has an 896 MiB target margin and reserve. At 400 MiB
        // remaining the texture pools need at least 896 + 496 MiB free.
        assert!(deadline(5001, sample(400, 1391), RAM).is_err());
        assert_eq!(deadline(5001, sample(400, 1392), RAM), Ok(30_000));
        assert!(deadline(5001, sample(896, 0), RAM).is_err());
        assert_eq!(deadline(5001, sample(897, 0), RAM), Ok(MAX_IDLE_MS));
    }

    #[test]
    fn missing_figures_low_ram_and_over_budget_require_full_cleanup() {
        assert!(deadline(5001, None, RAM).is_err());
        assert!(deadline(5001, sample(2000, 2000), None).is_err());
        assert!(deadline(5001, sample(2000, 2000), Some(MIN_RAM - 1)).is_err());
        let f = Figures { budget: 128 * MIB, system: 512 * MIB, used: 200 * MIB };
        assert!(deadline(5001, Some((f, u64::MAX)), RAM).is_err());
    }

    #[test]
    fn busy_passes_do_not_extend_full_cleanup_deadlines() {
        for (limit, room) in [(super::super::SWEEP_MAX_MS, 400), (MAX_IDLE_MS, 2048)] {
            let b = sample(room, 2048);
            for age in (5001..limit).step_by(1000) {
                assert_eq!(deadline(age, b, RAM), Ok(limit));
            }
            assert!(deadline(limit, b, RAM).is_err());
            assert!(deadline(limit + 1, b, RAM).is_err());
        }
        // Previously healthy, now under pressure.
        assert!(deadline(31_000, sample(400, 2048), RAM).is_err());
    }

    fn lease_count(stamp: u64) -> usize {
        crate::host::SMALL_LISTS.lock().unwrap().iter()
            .filter(|(n, lease, ..)| *n == stamp && lease.is_some()).count()
    }

    #[test]
    #[ignore = "requires an isolated D3D12 process with incremental cleanup and headroom"]
    fn incremental_submit_defers_a_due_sweep_without_waiting() {
        use crate::host::{self, wait_test_support::QueueGate};
        use std::{sync::atomic::Ordering::Relaxed, time::Duration};

        assert!(host::late());
        assert_eq!(mode(), Mode::Incremental);
        let gpu = host::host().expect("D3D12 host");
        let lists = [(); 3].map(|_| {
            let list = gpu.new_list().unwrap();
            list.close();
            list
        });
        // Let the host clock reach a representable due age before blocking
        // the GPU. Backdate only the sweep, never a submission or its fence.
        let due = host::SWEEP_SETTLE_MS + 1;
        std::thread::sleep(Duration::from_millis((due + 5).saturating_sub(host::now_ms())));
        deadline(due, crate::cardmem::sweep_budget(), host::available_physical_ram())
            .expect("test needs budget headroom");
        let gate = QueueGate::new(gpu, crate::queues::GRAPHICS, Duration::from_secs(3));
        let sent = gpu.execute_own(&lists[0]);
        let last = host::now_ms() - due;
        host::LAST_FULL_SWEEP.store(last, Relaxed);
        let next = gpu.execute_own(&lists[1]);
        let deferred = gate.is_closed() && host::finished() < sent;
        let swept = host::LAST_FULL_SWEEP.load(Relaxed);
        let recheck = host::SWEEP_RECHECK_AT.load(Relaxed);
        drop(gate);
        host::settle_now(host::WHY_SYNC);
        // Leave an empty list with a finished stamp. Wait out sweep()'s
        // one-second throttle, then verify the idle submit returns its lease.
        let done = gpu.small_list().unwrap();
        // SAFETY: this thread owns the open list.
        unsafe { done.1.Close().unwrap(); }
        host::keep_small(next, done, vec![]);
        assert!(lease_count(next) > 0);
        std::thread::sleep(Duration::from_millis(1010));
        let idle = gpu.execute_own(&lists[2]);
        host::settle_now(host::WHY_SYNC);
        for list in lists {
            list.release();
        }
        assert!(sent > 0 && next > sent && idle > next && host::finished() >= idle);
        assert!(deferred, "busy submit waited on the gated queue");
        assert_eq!(swept, last);
        assert!(recheck > last + due);
        assert_eq!(lease_count(next), 0);
        assert!(host::LAST_FULL_SWEEP.load(Relaxed) > last);
        assert_eq!(host::SWEEP_RECHECK_AT.load(Relaxed), 0);
    }

    #[test]
    #[ignore = "requires an isolated D3D12 process with incremental cleanup, changes the card budget"]
    fn incremental_submit_settles_under_critical_pressure() {
        use crate::host::{self, wait_test_support::QueueGate};
        use std::{sync::atomic::Ordering::Relaxed, time::Duration};

        assert!(host::late());
        assert_eq!(mode(), Mode::Incremental);
        let gpu = host::host().expect("D3D12 host");
        let lists = [(); 2].map(|_| {
            let list = gpu.new_list().unwrap();
            list.close();
            list
        });
        // Constrain the layer's budget without consuming device memory.
        // Let the budget sample expire and the clock reach a due age.
        crate::cardmem::ask(Some(128 * MIB));
        let due = host::SWEEP_SETTLE_MS + 1;
        std::thread::sleep(Duration::from_millis(due.saturating_sub(host::now_ms()) + 100));
        let budget = crate::cardmem::sweep_budget();
        assert_eq!(deadline(due, budget, RAM), Err("critical memory pressure"));
        let gate = QueueGate::new(gpu, crate::queues::GRAPHICS, Duration::from_secs(1));
        let sent = gpu.execute_own(&lists[0]);
        assert!(gate.is_closed() && host::finished() < sent);
        let last = host::now_ms() - due;
        host::LAST_FULL_SWEEP.store(last, Relaxed);
        // The second submission must wait for the watchdog to open the gate.
        let next = gpu.execute_own(&lists[1]);
        let settled = !gate.is_closed() && host::finished() >= sent;
        drop(gate);
        host::settle_now(host::WHY_SYNC);
        crate::cardmem::ask(None);
        for list in lists {
            list.release();
        }
        assert!(next > sent && host::finished() >= next);
        assert!(settled, "critical pressure left the earlier submission in flight");
        assert!(host::LAST_FULL_SWEEP.load(Relaxed) > last);
        assert_eq!(host::SWEEP_RECHECK_AT.load(Relaxed), 0);
    }

    #[test]
    #[ignore = "requires a D3D12 device and an isolated process with late submission"]
    fn incremental_cleanup_keeps_busy_leases_without_waiting() {
        use crate::host::{self, wait_test_support::QueueGate};
        use std::time::Duration;

        assert!(host::late());
        let gpu = host::host().expect("D3D12 host");
        let list = gpu.new_list().unwrap();
        list.close();
        // Hold one real flight in front of the relay. The watchdog releases
        // the gate even if a regression accidentally waits on the queue.
        let gate = QueueGate::new(gpu, crate::queues::GRAPHICS, Duration::from_secs(3));
        let sent = gpu.execute_own(&list);
        let before = host::finished();
        let observed = {
            let _lock = gpu.submitted.lock().unwrap();
            let _prepare = host::PrepareGuard::enter();
            // The test lists are empty. Give them the stamps of finished
            // and unfinished work so the exact same pool sees both.
            let done = gpu.small_list().unwrap();
            let busy = gpu.small_list().unwrap();
            // SAFETY: two open lists owned by this thread.
            unsafe { done.1.Close().unwrap(); busy.1.Close().unwrap(); }
            host::keep_small(before, done, vec![]);
            host::keep_small(sent, busy, vec![]);
            reclaim_finished(true);
            (gate.is_closed(), host::finished(), lease_count(before), lease_count(sent))
        };
        drop(gate);
        host::settle_now(host::WHY_SYNC);
        list.release();
        assert!(sent > before);
        assert!(observed.0 && observed.1 == before, "cleanup waited for the flight");
        assert_eq!(observed.2, 0);
        assert!(observed.3 > 0, "unfinished allocator lease was released");
        assert!(host::finished() >= sent);
        let _lock = gpu.submitted.lock().unwrap();
        reclaim_finished(false);
        assert_eq!(lease_count(sent), 0);
    }
}
