//! Shared upload memory. Queue admission, arena cuts and maker election all
//! use one lock. Neither buffer creation nor retiring an arena needs that lock.

use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use super::PLACEMENT;

pub(super) const ARENA: u64 = 32 << 20;
const OWN_UPLOAD: u64 = 8 << 20;
/// Give one worker time to refill the arena before allowing a single
/// backup. Peers wait one more interval if both calls stall in the driver.
const BACKUP_AFTER: Duration = Duration::from_millis(500);

pub(super) enum Want {
    Own(u64),
    Arena,
}

/// The buffer, offset in it and mapped address of a private piece.
pub(super) type Cut<B> = (B, u64, *mut u8);

struct Arena<B> {
    buffer: B,
    data: *mut u8,
    used: u64,
}

// SAFETY: the mapping travels with its buffer. Cuts are disjoint, made
// under the queue lock and kept alive by their own buffer references.
unsafe impl<B: Send> Send for Arena<B> {}

struct State<Q, B> {
    queue: Q,
    arena: Option<Arena<B>>,
    creation: Creation,
}

impl<Q, B> State<Q, B> {
    fn fits(&self, len: u64) -> bool {
        self.arena.as_ref().is_some_and(|a| a.used + len <= ARENA)
    }
}

/// One slot per in-flight driver call. The time belongs to that call, so
/// successive healthy arenas never inherit time spent on earlier ones.
/// A slow maker surviving a successful backup keeps its original age.
#[derive(Default)]
struct Creation {
    backup_at: [Option<Instant>; 2],
    /// Shared deadline once the second attempt (retry or backup) starts.
    deadline: Option<Instant>,
    /// Waiters for a failed pair must not each start another pair.
    failures: u64,
}

#[derive(Debug, PartialEq, Eq)]
enum Next {
    Make { slot: usize, backup: bool },
    Wait(Duration),
    Expired,
}

impl Creation {
    /// Only a new request can reopen a failed backup slot, and only
    /// after the shared deadline. Wakeups from that group still fail.
    fn begin(&mut self) -> u64 {
        if let Some(end) = self.deadline
            && self.backup_at.contains(&None)
            && Instant::now() >= end
        {
            self.deadline = None;
            self.failures = self.failures.wrapping_add(1);
        }
        self.failures
    }

    fn reserve(&mut self, now: Instant) -> Next {
        if let Some(end) = self.deadline {
            return if now < end { Next::Wait(end - now) } else { Next::Expired };
        }
        let (slot, backup) = match self.backup_at {
            [None, None] => (0, false),
            [Some(at), None] | [None, Some(at)] if now < at => return Next::Wait(at - now),
            [Some(_), None] => (1, true),
            [None, Some(_)] => (0, true),
            [Some(_), Some(_)] => unreachable!("two makers always have a deadline"),
        };
        self.backup_at[slot] = Some(now + BACKUP_AFTER);
        if backup {
            self.deadline = self.backup_at[slot];
        }
        Next::Make { slot, backup }
    }

    fn finish(&mut self, slot: usize, success: bool) {
        self.backup_at[slot] = None;
        if success {
            self.deadline = None;
        } else if self.backup_at == [None, None] && self.deadline.take().is_some() {
            self.failures = self.failures.wrapping_add(1);
        }
    }
}

pub(super) struct UploadQueue<Q, B> {
    state: Mutex<State<Q, B>>,
    ready: Condvar,
}

/// Release a reservation even if the driver wrapper unwinds.
struct Maker<'a, Q, B> {
    owner: &'a UploadQueue<Q, B>,
    slot: Option<usize>,
}

impl<Q, B> Drop for Maker<'_, Q, B> {
    fn drop(&mut self) {
        if let Some(slot) = self.slot.take() {
            self.owner.lock().creation.finish(slot, false);
            self.owner.ready.notify_all();
        }
    }
}

impl<Q, B> UploadQueue<Q, B> {
    pub(super) fn new(queue: Q) -> Self {
        Self { state: Mutex::new(State { queue, arena: None, creation: Creation::default() }), ready: Condvar::new() }
    }

    fn lock(&self) -> MutexGuard<'_, State<Q, B>> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn with<R>(&self, f: impl FnOnce(&mut Q) -> R) -> R {
        f(&mut self.lock().queue)
    }
}

impl<Q, B: Clone> UploadQueue<Q, B> {
    /// Check the budget again after every wait and creation. Charge it
    /// (`then`) in the same critical section as the cut. Only requests
    /// that need a new shared arena wait for another worker.
    pub(super) fn upload<R>(
        &self,
        len: u64,
        may: impl Fn(&Q) -> bool,
        make: impl Fn(Want) -> Option<(B, *mut u8)>,
        then: impl FnOnce(&mut Q, Cut<B>) -> R,
    ) -> Option<R> {
        // Declared before the guard so a spare or replaced buffer is
        // released after unlocking, including on an early return.
        let mut spare;
        let mut maker = Maker { owner: self, slot: None };
        let mut g = self.lock();
        if len > OWN_UPLOAD {
            if !may(&g.queue) {
                return None;
            }
            drop(g);
            let (buffer, data) = make(Want::Own(len))?;
            let mut g = self.lock();
            if !may(&g.queue) {
                return None;
            }
            return Some(then(&mut g.queue, (buffer, 0, data)));
        }

        let len = len.next_multiple_of(PLACEMENT);
        let failures = g.creation.begin();
        loop {
            if !may(&g.queue) {
                return None;
            }
            if g.fits(len) {
                let a = g.arena.as_mut()?;
                let at = a.used;
                a.used += len;
                let cut = (a.buffer.clone(), at, a.data.wrapping_add(at as usize));
                return Some(then(&mut g.queue, cut));
            }

            if failures != g.creation.failures {
                return None;
            }
            let (slot, backup) = match g.creation.reserve(Instant::now()) {
                Next::Make { slot, backup } => (slot, backup),
                Next::Wait(wait) => {
                    (g, _) = self.ready.wait_timeout(g, wait).unwrap_or_else(|e| e.into_inner());
                    continue;
                }
                Next::Expired => {
                    drop(g);
                    super::arena_timeout(false);
                    return None;
                }
            };
            maker.slot = Some(slot);
            drop(g);
            if backup {
                super::arena_timeout(true);
            }
            let create = || make(Want::Arena).map(|(buffer, data)| Arena { buffer, data, used: 0 });
            spare = create();
            g = self.lock();
            // Keep the reservation for an immediate retry. If admission
            // changed, a peer succeeded, or we unwind, no unused attempt
            // remains charged to a future arena.
            if spare.is_none() && g.creation.deadline.is_none() && !g.fits(len) && may(&g.queue) {
                let due = g.creation.backup_at[slot].expect("reserved slot");
                g.creation.deadline = Some(due.max(Instant::now()) + BACKUP_AFTER);
                drop(g);
                spare = create();
                g = self.lock();
            }
            maker.slot = None;
            g.creation.finish(slot, spare.is_some());
            if spare.is_some() && !g.fits(len) {
                // Even if this worker lost admission, peers can use the
                // new arena. A late maker never displaces a fitting one.
                std::mem::swap(&mut g.arena, &mut spare);
            }
            self.ready.notify_all();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    use std::sync::{Barrier, mpsc};
    use std::thread;

    fn buffer(id: usize) -> Option<(usize, *mut u8)> {
        Some((id, std::ptr::null_mut()))
    }

    fn piece(_: &mut (), (id, offset, _): Cut<usize>) -> (usize, u64) {
        (id, offset)
    }

    #[test]
    fn a_smaller_cut_can_use_the_tail_during_a_refill() {
        let pool = UploadQueue::new(());
        for _ in 0..(ARENA / OWN_UPLOAD - 1) {
            pool.upload(OWN_UPLOAD, |_| true, |_| buffer(1), piece).unwrap();
        }
        pool.upload(OWN_UPLOAD - PLACEMENT, |_| true, |_| panic!("fits"), piece).unwrap();
        let next = pool.upload(
            OWN_UPLOAD,
            |_| true,
            |_| {
                let tail = pool.upload(1, |_| true, |_| panic!("fits while refilling"), piece);
                assert_eq!(tail, Some((1, ARENA - PLACEMENT)));
                buffer(2)
            },
            piece,
        );
        assert_eq!(next, Some((2, 0)));
    }

    #[test]
    fn one_retry_per_group_and_a_fresh_request_after_exhaustion() {
        const WORKERS: usize = 24;
        for misses in 0..=2 {
            let pool = UploadQueue::new(());
            let attempts = AtomicUsize::new(0);
            let start = Barrier::new(WORKERS);
            let (arrive, arrivals) = mpsc::channel();
            let arrivals = Mutex::new(arrivals);
            let results = thread::scope(|s| {
                let jobs: Vec<_> = (0..WORKERS)
                    .map(|_| {
                        s.spawn(|| {
                            start.wait();
                            let first = std::cell::Cell::new(true);
                            pool.upload(
                                1,
                                |_| {
                                    if first.replace(false) {
                                        arrive.send(()).unwrap();
                                    }
                                    true
                                },
                                |_| {
                                    let n = attempts.fetch_add(1, SeqCst);
                                    if n == 0 {
                                        // Every caller has observed the same generation.
                                        for _ in 0..WORKERS {
                                            arrivals.lock().unwrap().recv_timeout(Duration::from_secs(3)).unwrap();
                                        }
                                    }
                                    if n < misses { None } else { buffer(n) }
                                },
                                piece,
                            )
                        })
                    })
                    .collect();
                jobs.into_iter().map(|j| j.join().unwrap()).collect::<Vec<_>>()
            });
            assert_eq!(attempts.load(SeqCst), (misses + 1).min(2));
            if misses == 2 {
                assert!(results.iter().all(Option::is_none));
                assert_eq!(pool.upload(1, |_| true, |_| buffer(7), piece), Some((7, 0)));
            } else {
                let mut cuts: Vec<_> = results.into_iter().map(Option::unwrap).collect();
                cuts.sort_unstable();
                for (i, cut) in cuts.into_iter().enumerate() {
                    assert_eq!(cut, (misses, i as u64 * PLACEMENT));
                }
            }
        }
    }

    #[test]
    fn one_backup_and_a_deadline_even_if_both_makers_stall() {
        let pool = UploadQueue::new(());
        let (entered, calls) = mpsc::channel();
        thread::scope(|s| {
            let launch = |id| {
                let (release, wait) = mpsc::channel();
                let pool = &pool;
                let entered = &entered;
                let job = s.spawn(move || {
                    pool.upload(
                        512,
                        |_| true,
                        |_| {
                            entered.send(id).unwrap();
                            wait.recv_timeout(Duration::from_secs(5)).unwrap();
                            buffer(id)
                        },
                        piece,
                    )
                });
                assert_eq!(calls.recv_timeout(Duration::from_secs(3)).unwrap(), id);
                (release, job)
            };
            let (first, original) = launch(1);
            let (second, backup) = launch(2);
            assert_eq!(pool.upload(512, |_| true, |_| panic!("third maker"), piece), None);
            assert_eq!(
                pool.upload(
                    OWN_UPLOAD + 1,
                    |_| true,
                    |want| {
                        assert!(matches!(want, Want::Own(n) if n == OWN_UPLOAD + 1));
                        buffer(3)
                    },
                    piece
                ),
                Some((3, 0))
            );
            second.send(()).unwrap();
            assert_eq!(backup.join().unwrap(), Some((2, 0)));
            assert_eq!(pool.upload(1, |_| true, |_| panic!("fits"), piece), Some((2, 512)));
            first.send(()).unwrap();
            assert_eq!(original.join().unwrap(), Some((2, 1024)));
        });
    }

    #[test]
    fn backup_age_tracks_the_maker_across_successive_arenas() {
        let mut creation = Creation::default();
        let limit = BACKUP_AFTER;
        let mut now = Instant::now();
        // Four arenas, each healthy, together taking over a second.
        for _ in 0..4 {
            assert_eq!(creation.reserve(now), Next::Make { slot: 0, backup: false });
            now += Duration::from_millis(260);
            assert_eq!(creation.reserve(now), Next::Wait(Duration::from_millis(240)));
            creation.finish(0, true);
        }
        // An already slow call should not cost another 500 ms per arena.
        assert_eq!(creation.reserve(now), Next::Make { slot: 0, backup: false });
        now += Duration::from_millis(800);
        for _ in 0..3 {
            assert_eq!(creation.reserve(now), Next::Make { slot: 1, backup: true });
            assert_eq!(creation.reserve(now), Next::Wait(limit));
            creation.finish(1, true);
        }
        creation.finish(0, false);
        assert_eq!(creation.reserve(now), Next::Make { slot: 0, backup: false });
        assert_eq!(creation.reserve(now), Next::Wait(limit));
        assert_eq!(creation.reserve(now + limit), Next::Make { slot: 1, backup: true });
        assert_eq!(creation.reserve(now + 2 * limit), Next::Expired);
        assert_eq!(creation.reserve(now + 3 * limit), Next::Expired);
    }

    #[test]
    fn a_late_failure_or_lost_admission_cannot_consume_the_next_retry() {
        for lost in [false, true] {
            let pool = UploadQueue::new(());
            let admit = std::cell::Cell::new(true);
            let result = pool.upload(
                1,
                |_| admit.get(),
                |_| {
                    if lost {
                        admit.set(false);
                    } else {
                        // Simulate the backup winning while the original is in the driver.
                        pool.lock().creation.backup_at[0] = Some(Instant::now());
                        assert_eq!(pool.upload(1, |_| true, |_| buffer(2), piece), Some((2, 0)));
                    }
                    None
                },
                piece,
            );
            assert_eq!(result, (!lost).then_some((2, PLACEMENT)));
            if !lost {
                pool.lock().arena.as_mut().unwrap().used = ARENA;
            }
            let retry = std::cell::Cell::new(false);
            let next = pool.upload(
                1,
                |_| true,
                |_| {
                    if retry.replace(true) { buffer(3) } else { None }
                },
                piece,
            );
            assert_eq!(next, Some((3, 0)));
        }
    }

    #[test]
    fn rejected_dedicated_buffer_and_replaced_arena_drop_after_unlock() {
        use std::sync::{Arc, Weak};
        struct Buffer(Weak<UploadQueue<bool, Arc<Buffer>>>);
        impl Drop for Buffer {
            fn drop(&mut self) {
                if let Some(pool) = self.0.upgrade() {
                    assert!(pool.state.try_lock().is_ok());
                }
            }
        }
        let pool = Arc::new(UploadQueue::new(true));
        let make = |want| {
            if matches!(want, Want::Own(_)) {
                pool.with(|admit| *admit = false);
            }
            Some((Arc::new(Buffer(Arc::downgrade(&pool))), std::ptr::null_mut()))
        };
        for _ in 0..5 {
            pool.upload(OWN_UPLOAD, |q| *q, make, |_, _| ()).unwrap();
        }
        assert!(pool.upload(OWN_UPLOAD + 1, |q| *q, make, |_, _| ()).is_none());
    }

    #[test]
    fn fresh_request_can_replace_a_failed_backup_behind_a_stalled_original() {
        let pool = UploadQueue::new(());
        let limit = BACKUP_AFTER;
        let start = Instant::now() - 3 * limit;
        let previous = {
            let mut g = pool.lock();
            let c = &mut g.creation;
            let previous = c.begin();
            assert_eq!(c.reserve(start), Next::Make { slot: 0, backup: false });
            assert_eq!(c.reserve(start + limit), Next::Make { slot: 1, backup: true });
            c.finish(1, false);
            assert_eq!(c.reserve(start + limit), Next::Wait(limit));
            assert_eq!(c.reserve(start + 2 * limit), Next::Expired);
            previous
        };
        let cut = pool.upload(
            1,
            |_| true,
            |_| {
                let g = pool.lock();
                assert_ne!(g.creation.failures, previous);
                assert!(g.creation.backup_at.iter().all(Option::is_some));
                buffer(3)
            },
            piece,
        );
        assert_eq!(cut, Some((3, 0)));
        let mut g = pool.lock();
        assert_eq!(g.creation.backup_at, [Some(start + limit), None]);
        g.creation.finish(0, false);
        assert!(g.creation.deadline.is_none());
    }

    #[test]
    fn recheck_budget_after_creation_and_publish_for_peers() {
        let pool = UploadQueue::new(0);
        let got = pool.upload(
            32,
            |q| *q == 0,
            |_| {
                pool.with(|q| *q = 1);
                buffer(1)
            },
            |_, _| panic!("over budget"),
        );
        assert!(got.is_none());
        let cut = pool.upload(
            32,
            |_| true,
            |_| panic!("already made"),
            |q, (id, at, _)| {
                *q += 32;
                (id, at)
            },
        );
        assert_eq!(cut, Some((1, 0)));
        assert_eq!(pool.with(|q| *q), 33);
    }

    #[test]
    fn unwinding_releases_the_reservation_and_preserves_the_next_retry() {
        let pool = UploadQueue::new(());
        let attempts = AtomicUsize::new(0);
        let failure = std::panic::catch_unwind(|| pool.upload(1, |_| true, |_| panic!("driver"), piece));
        assert!(failure.is_err());
        assert_eq!(pool.lock().creation.backup_at, [None, None]);
        assert_eq!(
            pool.upload(1, |_| true, |_| { if attempts.fetch_add(1, SeqCst) == 0 { None } else { buffer(2) } }, piece),
            Some((2, 0))
        );
        assert_eq!(attempts.load(SeqCst), 2);
    }
}
