//! Skips uploads of a buffer object's or taken buffer's bytes when its host
//! copy on the card already holds identical bytes (`LARP_SKIP_SAME_UPLOADS`,
//! on by default; set `0` or `off` to disable).
//!
//! Closing a write lock on a buffer object or taken buffer re-uploads the full
//! range (`crate::shadow`'s owned uploads) whether or not the bytes changed,
//! consuming staging memory, copy-queue work, and a `Host::behind_copies`
//! barrier ahead of the next submission.
//!
//! **When an upload is skipped.** Only a write-lock close (`Upload::Written`,
//! never a first upload or a readback object's), only when the 128-bit BLAKE3
//! digest of the bytes matches the digest of the last upload sent to the copy,
//! and only while nothing else has written the copy since:
//! - any GPU write declared to the copy ([`Same::gpu_wrote`], from
//!   `Shadow::gpu_writes` and `Shadow::disable_same_upload`, e.g. RT scratch,
//!   writable raw-address directory views, or writable buffer UAVs) permanently
//!   disables skipping for that copy (sticky: a recorded GPU write may run
//!   after a later upload);
//! - an unhashed upload forgets the last digest ([`Same::forget`]);
//! - a copy backed by shared alias-pool memory never skips ([`Same::never`]).
//!
//! Ported from VictoryArch (`VA-2.0.4-P` `9aaef24`, GPL-3.0-or-later).

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Whether same-bytes uploads are skipped: on by default; `0` or `off`
/// (trimmed, case-insensitive) turns it off.
pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = skip_on(std::env::var("LARP_SKIP_SAME_UPLOADS").ok().as_deref());
        tracing::info!(on, "uploads of bytes a copy holds already skipped (LARP_SKIP_SAME_UPLOADS)");
        on
    })
}

/// `[skipped_uploads, skipped_bytes, hashed_uploads, hashed_bytes]`.
pub(crate) static SKIPPED: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// 128-bit BLAKE3 digest of an upload's bytes.
pub(crate) type Hash = [u8; 16];

pub(crate) fn hash(bytes: &[u8]) -> Hash {
    let mut out = [0u8; 16];
    out.copy_from_slice(&blake3::hash(bytes).as_bytes()[..16]);
    out
}

/// Tracks what an owned host buffer copy on the card is known to hold.
#[derive(Default)]
pub(crate) struct Same {
    /// Digest of the last bytes sent to the copy, while nothing else wrote it.
    last: Mutex<Option<Hash>>,
    /// Something unhashed wrote the copy (GPU write or alias-pool sharing):
    /// permanently disabled for this copy.
    written: AtomicBool,
}

impl Same {
    /// Whether skipping has been permanently disabled for this copy (sticky).
    pub(crate) fn disabled(&self) -> bool {
        self.written.load(Ordering::Acquire)
    }

    /// Whether an upload of bytes with digest `hash` matches what the copy
    /// already holds.
    pub(crate) fn holds(&self, hash: &Hash) -> bool {
        if self.written.load(Ordering::SeqCst) {
            return false;
        }
        let last = self.last.lock().unwrap_or_else(|e| e.into_inner());
        !self.written.load(Ordering::SeqCst) && last.as_ref() == Some(hash)
    }

    /// Records that bytes with digest `hash` were queued for the copy.
    pub(crate) fn sent(&self, hash: Hash) {
        let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
        *last = (!self.written.load(Ordering::SeqCst)).then_some(hash);
    }

    /// Forgets the last known digest after an unhashed upload.
    pub(crate) fn forget(&self) {
        *self.last.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// A list declared a GPU write to the copy: never skip uploads to it again.
    pub(crate) fn gpu_wrote(&self) {
        self.written.store(true, Ordering::SeqCst);
        self.forget();
    }

    /// The copy shares memory with other resources (alias pool): never skip.
    pub(crate) fn never(&self) {
        self.gpu_wrote();
    }
}

/// Parses `LARP_SKIP_SAME_UPLOADS`: unset is on; `0` or `off` is off.
fn skip_on(v: Option<&str>) -> bool {
    v.is_none_or(|v| {
        let v = v.trim();
        v != "0" && !v.eq_ignore_ascii_case("off")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_same_bytes_again_are_held() {
        let s = Same::default();
        let a = hash(b"object bytes");
        assert!(!s.holds(&a), "nothing put in yet");
        s.sent(a);
        assert!(s.holds(&a));
        assert!(!s.holds(&hash(b"object bytez")), "other bytes go up");
    }

    #[test]
    fn other_bytes_replace_what_is_held() {
        let s = Same::default();
        let (a, b) = (hash(b"a"), hash(b"b"));
        s.sent(a);
        s.sent(b);
        assert!(s.holds(&b) && !s.holds(&a));
    }

    #[test]
    fn a_gpu_write_between_equal_uploads_sends_the_second() {
        let s = Same::default();
        let a = hash(b"taken buffer bytes");
        s.sent(a);
        s.gpu_wrote();
        assert!(s.disabled());
        assert!(!s.holds(&a), "GPU wrote the copy: the same bytes must go up again");
    }

    #[test]
    fn after_a_gpu_write_nothing_is_skipped_again() {
        let s = Same::default();
        let a = hash(b"x");
        s.gpu_wrote();
        s.sent(a);
        assert!(!s.holds(&a));
        s.sent(a);
        assert!(!s.holds(&a));
    }

    #[test]
    fn an_unhashed_upload_forgets_what_is_held() {
        let s = Same::default();
        let a = hash(b"y");
        s.sent(a);
        s.forget();
        assert!(!s.holds(&a));
        s.sent(a);
        assert!(s.holds(&a), "hashed uploads after it are known again");
    }

    #[test]
    fn shared_memory_is_never_skipped() {
        let s = Same::default();
        s.never();
        assert!(s.disabled());
        let a = hash(b"z");
        s.sent(a);
        assert!(!s.holds(&a));
    }

    #[test]
    fn unset_skips_and_zero_or_off_does_not() {
        assert!(skip_on(None));
        assert!(skip_on(Some("1")));
        assert!(skip_on(Some("on")));
        assert!(!skip_on(Some("0")));
        assert!(!skip_on(Some(" 0 ")));
        assert!(!skip_on(Some(" OFF ")));
        assert!(!skip_on(Some("off")));
    }
}
