//! Lock-free single-producer, single-consumer fixed ring buffer for off-thread
//! HUD telemetry. Zero allocation, zero locks, drop-newest on overflow with a
//! discontinuity counter so missed samples never synthesize fake hitches.

use std::cell::UnsafeCell;
use std::mem::MaybeUninit;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;

#[repr(align(64))]
struct CachePadded<T>(T);

/// Fixed power-of-two SPSC ring buffer.
///
/// Safety invariant: at most one thread calls [`try_push`] at a time, and at
/// most one thread calls [`drain`] at a time.
pub(crate) struct SpscRing<T: Copy, const N: usize> {
    head: CachePadded<AtomicUsize>,
    tail: CachePadded<AtomicUsize>,
    dropped: CachePadded<AtomicU64>,
    pending_gap: CachePadded<AtomicBool>,
    pushing: CachePadded<AtomicBool>,
    draining: CachePadded<AtomicBool>,
    buf: [UnsafeCell<MaybeUninit<(T, bool)>>; N],
}

struct BusyGuard<'a>(&'a AtomicBool);

impl Drop for BusyGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

// SAFETY: Concurrent access is strictly serialized: `pushing` guarantees at most
// one active writer on `head`/`buf[head]`, `draining` guarantees at most one
// active consumer (`drain` or `clear`) on `tail`/`buf[tail]`, and Release/Acquire
// on `head` and `tail` synchronizes slot ownership between writer and consumer.
unsafe impl<T: Copy + Send, const N: usize> Sync for SpscRing<T, N> {}
unsafe impl<T: Copy + Send, const N: usize> Send for SpscRing<T, N> {}

impl<T: Copy, const N: usize> SpscRing<T, N> {
    pub(crate) const fn new() -> Self {
        assert!(N.is_power_of_two() && N >= 2, "SpscRing capacity must be a power of two >= 2");
        Self {
            head: CachePadded(AtomicUsize::new(0)),
            tail: CachePadded(AtomicUsize::new(0)),
            dropped: CachePadded(AtomicU64::new(0)),
            pending_gap: CachePadded(AtomicBool::new(false)),
            pushing: CachePadded(AtomicBool::new(false)),
            draining: CachePadded(AtomicBool::new(false)),
            buf: [const { UnsafeCell::new(MaybeUninit::uninit()) }; N],
        }
    }

    /// Producer nonblocking push. Drops newest on overflow (or rare producer
    /// overlap during mode switch), records the loss, and stamps the exact next
    /// successfully published entry with `discontinuous = true` so the consumer
    /// breaks its interval at the exact post-loss boundary.
    #[inline]
    pub(crate) fn try_push(&self, value: T) -> bool {
        if self.pushing.0.swap(true, Ordering::Acquire) {
            self.dropped.0.fetch_add(1, Ordering::Relaxed);
            self.pending_gap.0.store(true, Ordering::Relaxed);
            return false;
        }
        let _guard = BusyGuard(&self.pushing.0);
        let head = self.head.0.load(Ordering::Relaxed);
        let tail = self.tail.0.load(Ordering::Acquire);
        if head.wrapping_sub(tail) >= N {
            self.dropped.0.fetch_add(1, Ordering::Relaxed);
            self.pending_gap.0.store(true, Ordering::Relaxed);
            return false;
        }
        let discontinuous = self.pending_gap.0.swap(false, Ordering::Relaxed);
        let idx = head & (N - 1);
        // SAFETY: slot `idx` is exclusively owned by this producer until `head` advances with Release.
        unsafe {
            (*self.buf[idx].get()).write((value, discontinuous));
        }
        self.head.0.store(head.wrapping_add(1), Ordering::Release);
        true
    }

    /// Nonblocking consumer drain of all currently published entries into `f(item, discontinuous)`.
    /// Guarded against concurrent or reentrant consumer overlap so `Sync` is sound
    /// through safe Rust; returns `(0, 0)` if another consumer is already draining.
    #[inline]
    pub(crate) fn drain(&self, mut f: impl FnMut(T, bool)) -> (usize, u64) {
        if self.draining.0.swap(true, Ordering::Acquire) {
            return (0, 0);
        }
        let _guard = BusyGuard(&self.draining.0);
        let mut tail = self.tail.0.load(Ordering::Relaxed);
        let head = self.head.0.load(Ordering::Acquire);
        let mut count = 0usize;
        while tail != head {
            let idx = tail & (N - 1);
            // SAFETY: `head` was observed with Acquire and `draining` excludes other consumers.
            let (val, discontinuous) = unsafe { (*self.buf[idx].get()).assume_init_read() };
            f(val, discontinuous);
            tail = tail.wrapping_add(1);
            count += 1;
        }
        if count > 0 {
            self.tail.0.store(tail, Ordering::Release);
        }
        let dropped = self.dropped.0.swap(0, Ordering::Relaxed);
        (count, dropped)
    }

    /// Nonblocking discard of all queued entries (used when starting a fresh HUD session).
    /// Guarded against concurrent or reentrant consumer overlap.
    pub(crate) fn clear(&self) {
        if self.draining.0.swap(true, Ordering::Acquire) {
            return;
        }
        let _guard = BusyGuard(&self.draining.0);
        let head = self.head.0.load(Ordering::Acquire);
        self.tail.0.store(head, Ordering::Release);
        self.dropped.0.store(0, Ordering::Relaxed);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum EventKind {
    Real = 0,
    Presented = 1,
    ProxyExtra = 2,
    Returned = 3,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct FrameEvent {
    pub(crate) at: Instant,
    pub(crate) generation: u32,
    pub(crate) kind: EventKind,
    pub(crate) us: u32,
    pub(crate) extra: u32,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spsc_ring_preserves_order_and_stamps_exact_post_loss_boundary() {
        let ring: SpscRing<u32, 4> = SpscRing::new();
        assert!(ring.try_push(10));
        assert!(ring.try_push(20));
        assert!(ring.try_push(30));
        assert!(ring.try_push(40));
        // Overflow drops 50 & 60; pre-loss items 10..40 must NOT be marked discontinuous.
        assert!(!ring.try_push(50));
        assert!(!ring.try_push(60));

        let mut out = Vec::new();
        let (n, dropped) = ring.drain(|v, gap| out.push((v, gap)));
        assert_eq!(n, 4);
        assert_eq!(dropped, 2);
        assert_eq!(out, [(10, false), (20, false), (30, false), (40, false)]);

        // First successful push after loss MUST carry `discontinuous = true`,
        // and the subsequent push must clear it back to `false`.
        assert!(ring.try_push(99));
        assert!(ring.try_push(100));
        out.clear();
        let (n, dropped) = ring.drain(|v, gap| out.push((v, gap)));
        assert_eq!((n, dropped), (2, 0));
        assert_eq!(out, [(99, true), (100, false)]);
    }

    #[test]
    fn spsc_ring_guards_reentrant_drain_and_clear() {
        let ring: SpscRing<u32, 4> = SpscRing::new();
        assert!(ring.try_push(1));
        assert!(ring.try_push(2));
        let mut seen = Vec::new();
        let (n, _) = ring.drain(|v, _| {
            // Reentrant drain & clear while already draining must no-op safely.
            let (nested_n, _) = ring.drain(|_, _| panic!("reentrant drain ran"));
            assert_eq!(nested_n, 0);
            ring.clear();
            seen.push(v);
        });
        assert_eq!(n, 2);
        assert_eq!(seen, [1, 2]);
    }
}
