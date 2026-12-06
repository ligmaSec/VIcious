//! Cleanup of old translated-shader generations and legacy flat shards.
//!
//! Kept in its own module outside `shader_cache.rs` because `shader_cache::build`
//! hashes `include_str!("shader_cache.rs")` into the translator build ID: edits
//! to GC policy or tests here never invalidate the shader translation cache.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::pipeline::cache_gc;

/// Older shader generations (and the legacy flat layout) are kept for at least
/// this long before removal so rollbacks and switch experiments stay warm.
const SHADER_GRACE: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// Marker recording when legacy flat `shaders/<2 hex>` shards were first seen
/// (or last modified by a pre-patch rollback).
const LEGACY_SEEN_FILE: &str = ".legacy-first-seen";

/// Prunes old shader generations and expired legacy flat shards after warm-up.
/// Called on `cache_gc`'s low-priority background thread.
pub(crate) fn prune_after_warmup() {
    if cache_gc::gc_disabled_by_env() {
        return;
    }
    let Some((root, current)) = crate::shader_cache::gc_target() else {
        return;
    };
    prune_generations_at(root, current, SystemTime::now(), SHADER_GRACE);
}

fn read_legacy_anchor(root: &Path) -> Option<SystemTime> {
    let marker = root.join(LEGACY_SEEN_FILE);
    if !cache_gc::is_safe_file(&marker) {
        return None;
    }
    std::fs::read_to_string(&marker)
        .ok()
        .and_then(|text| text.lines().next().and_then(|l| l.trim().parse::<u64>().ok()))
        .and_then(|secs| UNIX_EPOCH.checked_add(Duration::from_secs(secs)))
}

fn write_legacy_anchor(root: &Path, when: SystemTime) {
    if let Ok(secs) = when.duration_since(UNIX_EPOCH).map(|d| d.as_secs()) {
        let _ = cache_gc::write_atomic(&root.join(LEGACY_SEEN_FILE), format!("{secs}\n").as_bytes());
    }
}

/// Removes older shader build folders (keeping `current`, the most recently
/// used other generation unconditionally for rollback, any generation used
/// within `grace`, and any generation actively locked by another process), and
/// removes legacy flat `shaders/<2 hex>` shards only after `grace` has elapsed
/// since they were first seen or last modified by a pre-patch rollback.
fn prune_generations_at(root: &Path, current: &str, now: SystemTime, grace: Duration) {
    if !cache_gc::is_safe_dir(root) {
        return;
    }
    let Ok(entries) = std::fs::read_dir(root) else { return };
    let mut older: Vec<(Option<SystemTime>, String, PathBuf)> = Vec::new();
    let mut flat: Vec<(Option<SystemTime>, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name == current {
            continue;
        }
        let path = entry.path();
        if !cache_gc::is_safe_dir(&path) {
            continue;
        }
        if cache_gc::is_hex(name, 2) {
            let modified = std::fs::symlink_metadata(&path).and_then(|m| m.modified()).ok();
            flat.push((modified, path));
        } else if cache_gc::is_hex(name, 64) {
            older.push((cache_gc::read_last_used(&path), name.to_owned(), path));
        }
    }

    // Newest last-used first, with deterministic name tie-break.
    older.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let mut removed_generations = 0usize;
    for (_, name, path) in older.into_iter().skip(1) {
        let Some(_lock) = cache_gc::try_lock_exclusive(root, &name) else {
            tracing::debug!(folder = %path.display(), "shader cache: older generation is active, kept");
            continue;
        };
        if !cache_gc::is_safe_dir(&path) {
            continue;
        }
        // Unstamped generations get stamped on first sight instead of being
        // deleted immediately.
        let Some(last_used) = cache_gc::read_stamped_last_used(&path) else {
            cache_gc::stamp_last_used_at(&path, now);
            continue;
        };
        let Ok(age) = now.duration_since(last_used) else {
            continue;
        };
        if age <= grace {
            continue;
        }
        if std::fs::remove_dir_all(&path).is_ok() {
            removed_generations += 1;
        }
    }

    let mut removed_flat = 0usize;
    if !flat.is_empty() {
        let newest_flat = flat.iter().filter_map(|(m, _)| *m).max();
        match read_legacy_anchor(root) {
            None => {
                // First time seeing legacy flat shards: start the rollback grace
                // window instead of wiping them on first launch.
                write_legacy_anchor(root, now);
            }
            Some(first_seen) => {
                let anchor = match newest_flat {
                    Some(m) if m > first_seen => {
                        write_legacy_anchor(root, m);
                        m
                    }
                    _ => first_seen,
                };
                if now.duration_since(anchor).is_ok_and(|age| age > grace)
                    && let Some(_lock) = cache_gc::try_lock_exclusive(root, "flat")
                {
                    let mut all_removed = true;
                    for (_, path) in flat {
                        if !cache_gc::is_safe_dir(&path) {
                            continue;
                        }
                        if std::fs::remove_dir_all(&path).is_ok() {
                            removed_flat += 1;
                        } else {
                            all_removed = false;
                        }
                    }
                    if all_removed {
                        let _ = std::fs::remove_file(root.join(LEGACY_SEEN_FILE));
                    }
                }
            }
        }
    } else {
        let _ = std::fs::remove_file(root.join(LEGACY_SEEN_FILE));
    }

    if removed_generations > 0 || removed_flat > 0 {
        tracing::info!(
            generations = removed_generations,
            flat_buckets = removed_flat,
            "shader cache: the entries of older builds are removed"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, FileTimes};
    use std::sync::atomic::{AtomicU64, Ordering};

    fn temp(what: &str) -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "larp-shader-cache-gc-{}-{}-{what}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn generations_use_last_used_grace_rollback_and_active_locks() {
        let root = temp("gens");
        let now = SystemTime::now();
        let current = "a".repeat(64);
        let rollback = "b".repeat(64);
        let stale = "d".repeat(64);
        let active_stale = "e".repeat(64);

        for name in [&current, &rollback, &stale, &active_stale] {
            fs::create_dir_all(root.join(name)).unwrap();
        }
        cache_gc::stamp_last_used_at(&root.join(&current), now);
        cache_gc::stamp_last_used_at(&root.join(&rollback), now - Duration::from_secs(9 * 86_400));
        cache_gc::stamp_last_used_at(&root.join(&stale), now - Duration::from_secs(15 * 86_400));
        cache_gc::stamp_last_used_at(&root.join(&active_stale), now - Duration::from_secs(15 * 86_400));

        let _active = cache_gc::lock_shared(&root, &active_stale).unwrap();

        prune_generations_at(&root, &current, now, SHADER_GRACE);

        assert!(root.join(&current).is_dir());
        assert!(root.join(&rollback).is_dir(), "newest other generation kept for rollback even past grace");
        assert!(!root.join(&stale).exists(), "stale unused generation removed");
        assert!(root.join(&active_stale).is_dir(), "active locked generation never removed");

        // Multiple recent generations within SHADER_GRACE are all kept.
        let recent_1 = "1".repeat(64);
        let recent_2 = "2".repeat(64);
        for name in [&recent_1, &recent_2] {
            fs::create_dir_all(root.join(name)).unwrap();
        }
        cache_gc::stamp_last_used_at(&root.join(&recent_1), now - Duration::from_secs(86_400));
        cache_gc::stamp_last_used_at(&root.join(&recent_2), now - Duration::from_secs(3 * 86_400));
        prune_generations_at(&root, &current, now, SHADER_GRACE);
        assert!(root.join(&recent_1).is_dir());
        assert!(root.join(&recent_2).is_dir(), "second recent generation kept within grace");
        assert!(!root.join(&rollback).exists(), "older generation past grace removed once superseded");

        drop(_active);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn legacy_flat_layout_waits_for_grace_before_removal() {
        let root = temp("flat");
        let now = SystemTime::now();
        let current = "a".repeat(64);
        fs::create_dir_all(root.join(&current)).unwrap();
        let flat = root.join("ab");
        fs::create_dir_all(&flat).unwrap();
        fs::write(flat.join("entry"), b"x").unwrap();

        prune_generations_at(&root, &current, now, SHADER_GRACE);
        assert!(flat.is_dir(), "flat layout must survive the first upgraded run");
        assert!(root.join(LEGACY_SEEN_FILE).is_file());

        prune_generations_at(&root, &current, now + Duration::from_secs(3 * 86_400), SHADER_GRACE);
        assert!(flat.is_dir(), "flat layout kept during grace window");

        let old = now - Duration::from_secs(10 * 86_400);
        write_legacy_anchor(&root, old);
        let entry = fs::OpenOptions::new().write(true).open(flat.join("entry")).unwrap();
        entry.set_times(FileTimes::new().set_modified(old)).unwrap();
        prune_generations_at(&root, &current, now + Duration::from_secs(10 * 86_400), SHADER_GRACE);
        assert!(!flat.exists(), "flat layout removed once grace period has elapsed");
        assert!(!root.join(LEGACY_SEEN_FILE).exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn overflow_timestamp_in_legacy_anchor_does_not_panic() {
        let root = temp("overflow");
        fs::write(root.join(LEGACY_SEEN_FILE), format!("{}\n", u64::MAX)).unwrap();
        assert!(read_legacy_anchor(&root).is_none());
        let _ = fs::remove_dir_all(&root);
    }
}
