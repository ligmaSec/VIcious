//! Bounded 16-shard in-memory LRU cache for file-backed DirectStorage zlib
//! inflations (`LARP_DSTORAGE_INFLATE_CACHE_MB`, default `128` MiB; `0`
//! disables).
//!
//! Rapid camera/ADS zoom and streaming bursts re-request identical zlib chunks
//! from read-only game archives. Because [`super::store`] only caches BCPack
//! requests, pure zlib chunks were previously re-read from disk and re-inflated
//! on CPU on every burst. Caching the raw inflated bytes (before prompt-icon
//! post-processing) avoids repeated file I/O and zlib CPU work while staying
//! strictly bounded in memory and preserving dynamic prompt style switches.
//!
//! Inspired by `skuza-oss/vodka` `v0.6.1`/`v0.6.2` (`a3afc7a`, `bc10254`,
//! GPL-3.0-or-later).

use std::collections::{BTreeMap, HashMap};
use std::hash::{BuildHasherDefault, Hash, Hasher};
#[cfg(feature = "diagnostics")]
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock};

/// Number of independent cache shards to avoid cross-worker lock contention.
const SHARDS: usize = 16;
/// Default total memory cap across all shards (128 MiB -> 8 MiB per shard).
const DEFAULT_CAP_MB: u64 = 128;
/// Hard ceiling on total cache size (1 GiB) so an oversized env value cannot OOM.
const MAX_CAP_MB: u64 = 1024;
/// Maximum size of a single cached inflated payload (4 MiB).
const MAX_ENTRY_BYTES: usize = 4 << 20;
/// Maximum total entries across all shards (4,096 -> 256 per shard).
const MAX_ENTRIES: usize = 4096;

#[cfg(feature = "diagnostics")]
static HITS: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "diagnostics")]
static HIT_BYTES: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "diagnostics")]
static MISSES: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "diagnostics")]
static EVICTIONS: AtomicU64 = AtomicU64::new(0);

/// Cache lookup key for a file-backed zlib chunk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CacheKey {
    /// 128-bit BLAKE3 digest of the opened file's normalized path, size, and mtime.
    file_digest: [u8; 16],
    offset: u64,
    source_size: u32,
    destination_size: u32,
}

impl CacheKey {
    pub(crate) fn new(
        file_digest: [u8; 16],
        offset: u64,
        source_size: u32,
        destination_size: u32,
    ) -> Self {
        Self {
            file_digest,
            offset,
            source_size,
            destination_size,
        }
    }

    #[inline]
    fn shard_index(&self) -> usize {
        let lo = u64::from_le_bytes(self.file_digest[..8].try_into().unwrap_or_default());
        let mix = lo
            ^ self.offset.rotate_left(13)
            ^ (u64::from(self.source_size) << 32)
            ^ u64::from(self.destination_size);
        let h = mix.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        ((h >> 60) as usize) & (SHARDS - 1)
    }
}

impl Hash for CacheKey {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        let a = u64::from_le_bytes(self.file_digest[..8].try_into().unwrap_or_default());
        let b = u64::from_le_bytes(self.file_digest[8..16].try_into().unwrap_or_default());
        state.write_u64(a);
        state.write_u64(b);
        state.write_u64(self.offset);
        state.write_u64((u64::from(self.source_size) << 32) | u64::from(self.destination_size));
    }
}

#[derive(Default)]
struct FastKeyHasher(u64);

impl Hasher for FastKeyHasher {
    #[inline]
    fn finish(&self) -> u64 {
        let mut h = self.0;
        h ^= h >> 33;
        h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
        h ^= h >> 33;
        h
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.0 = (self.0.rotate_left(5) ^ i).wrapping_mul(0x517c_c1b7_2722_0a95);
    }

    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0 ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
        }
    }
}

type ShardMap = HashMap<CacheKey, Entry, BuildHasherDefault<FastKeyHasher>>;

struct Entry {
    bytes: Arc<[u8]>,
    stamp: u64,
}

struct Shard {
    map: ShardMap,
    /// Ordered by monotonically increasing access stamp for O(log n) exact LRU eviction.
    lru: BTreeMap<u64, CacheKey>,
    bytes: usize,
    clock: u64,
    max_bytes: usize,
    max_entries: usize,
}

impl Shard {
    fn new(max_bytes: usize, max_entries: usize) -> Self {
        Self {
            map: ShardMap::default(),
            lru: BTreeMap::new(),
            bytes: 0,
            clock: 0,
            max_bytes,
            max_entries,
        }
    }

    fn next_stamp(&mut self) -> u64 {
        if let Some(next) = self.clock.checked_add(1) {
            self.clock = next;
            return next;
        }
        // Renumber existing entries in exact LRU order so stamps stay strictly
        // ordered even across a hypothetical `u64::MAX` rollover.
        let ordered: Vec<CacheKey> = self.lru.values().copied().collect();
        self.lru.clear();
        self.clock = 0;
        for key in ordered {
            self.clock += 1;
            if let Some(entry) = self.map.get_mut(&key) {
                entry.stamp = self.clock;
                self.lru.insert(self.clock, key);
            }
        }
        self.clock += 1;
        self.clock
    }

    fn get(&mut self, key: &CacheKey) -> Option<Arc<[u8]>> {
        let old_stamp = self.map.get(key)?.stamp;
        self.lru.remove(&old_stamp);
        let new_stamp = self.next_stamp();
        let entry = self.map.get_mut(key)?;
        entry.stamp = new_stamp;
        self.lru.insert(new_stamp, *key);
        Some(entry.bytes.clone())
    }

    fn insert(&mut self, key: CacheKey, bytes: Arc<[u8]>) -> u64 {
        let len = bytes.len();
        if len == 0 || len > MAX_ENTRY_BYTES || len > self.max_bytes || self.max_entries == 0 {
            return 0;
        }
        let mut evicted = 0u64;
        if let Some(prev) = self.map.remove(&key) {
            self.lru.remove(&prev.stamp);
            self.bytes = self.bytes.saturating_sub(prev.bytes.len());
        }
        while self.map.len() >= self.max_entries || self.bytes.saturating_add(len) > self.max_bytes {
            let Some((_, old_key)) = self.lru.pop_first() else {
                break;
            };
            if let Some(old) = self.map.remove(&old_key) {
                self.bytes = self.bytes.saturating_sub(old.bytes.len());
                evicted += 1;
            }
        }
        if self.map.len() >= self.max_entries || self.bytes.saturating_add(len) > self.max_bytes {
            return evicted;
        }
        let stamp = self.next_stamp();
        self.bytes += len;
        self.lru.insert(stamp, key);
        self.map.insert(key, Entry { bytes, stamp });
        evicted
    }
}

struct InflateCache {
    shards: [Mutex<Shard>; SHARDS],
    max_entry_bytes: usize,
}

impl InflateCache {
    fn new(total_bytes: usize, total_entries: usize) -> Self {
        let per_shard_bytes = total_bytes / SHARDS;
        let per_shard_entries = (total_entries / SHARDS).max(1);
        Self {
            shards: std::array::from_fn(|_| Mutex::new(Shard::new(per_shard_bytes, per_shard_entries))),
            max_entry_bytes: MAX_ENTRY_BYTES.min(per_shard_bytes),
        }
    }

    #[inline]
    fn max_entry_bytes(&self) -> usize {
        self.max_entry_bytes
    }

    fn get(&self, key: &CacheKey) -> Option<Arc<[u8]>> {
        let mut shard = self.shards[key.shard_index()]
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        shard.get(key)
    }

    fn insert(&self, key: CacheKey, bytes: Arc<[u8]>) -> u64 {
        let mut shard = self.shards[key.shard_index()]
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        shard.insert(key, bytes)
    }
}

fn cache() -> Option<&'static InflateCache> {
    static CACHE: OnceLock<Option<InflateCache>> = OnceLock::new();
    CACHE
        .get_or_init(|| {
            let mb = std::env::var("LARP_DSTORAGE_INFLATE_CACHE_MB")
                .ok()
                .and_then(|v| v.trim().parse::<u64>().ok())
                .unwrap_or(DEFAULT_CAP_MB)
                .min(MAX_CAP_MB);
            if mb == 0 {
                tracing::info!("dstorage: in-memory zlib inflate cache disabled");
                return None;
            }
            let total_bytes = (mb as usize).saturating_mul(1 << 20);
            tracing::debug!(
                cap_mb = mb,
                shards = SHARDS,
                max_entries = MAX_ENTRIES,
                "dstorage: in-memory zlib inflate cache active"
            );
            Some(InflateCache::new(total_bytes, MAX_ENTRIES))
        })
        .as_ref()
}

/// Returns whether a request may hit or populate the cache (checked before
/// disk read/inflate; actual inflated length is additionally checked against
/// the effective per-shard cap by [`snapshot`] so short streams can still fit
/// under small cache configurations without allocating unretainable payloads).
#[inline]
pub(crate) fn eligible(source_size: u32, destination_size: u32) -> bool {
    source_size > 0
        && destination_size > 0
        && (destination_size as usize) <= MAX_ENTRY_BYTES
        && cache().is_some_and(|c| c.max_entry_bytes() > 0)
}

/// Copies `data` once into an owned `Arc<[u8]>` outside any shard lock when
/// `data` fits within the effective per-shard cap.
pub(crate) fn snapshot(data: &[u8]) -> Option<Arc<[u8]>> {
    let cache = cache()?;
    if data.is_empty() || data.len() > cache.max_entry_bytes() {
        return None;
    }
    Some(Arc::from(data))
}

/// Looks up cached raw inflated bytes for `key`.
pub(crate) fn get(key: &CacheKey) -> Option<Arc<[u8]>> {
    let cache = cache()?;
    let found = cache.get(key);
    #[cfg(feature = "diagnostics")]
    match &found {
        Some(bytes) => {
            HITS.fetch_add(1, Relaxed);
            HIT_BYTES.fetch_add(bytes.len() as u64, Relaxed);
        }
        None => {
            MISSES.fetch_add(1, Relaxed);
        }
    }
    found
}

/// Transfers ownership of snapshotted raw inflated bytes into the cache
/// (no allocation or copy while holding the shard mutex).
pub(crate) fn insert(key: CacheKey, bytes: Arc<[u8]>) {
    let Some(cache) = cache() else { return };
    let _evicted = cache.insert(key, bytes);
    #[cfg(feature = "diagnostics")]
    if _evicted > 0 {
        EVICTIONS.fetch_add(_evicted, Relaxed);
    }
}

/// Counts since the last diagnostics report: `(hits, hit_bytes, misses, evictions)`.
#[cfg(feature = "diagnostics")]
pub(crate) fn take_counts() -> (u64, u64, u64, u64) {
    (
        HITS.swap(0, Relaxed),
        HIT_BYTES.swap(0, Relaxed),
        MISSES.swap(0, Relaxed),
        EVICTIONS.swap(0, Relaxed),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(id: u8, offset: u64, dest: u32) -> CacheKey {
        CacheKey::new([id; 16], offset, 64, dest)
    }

    #[test]
    fn lru_evicts_least_recently_used_on_byte_cap() {
        let mut shard = Shard::new(100, 16);
        let k1 = key(1, 0, 40);
        let k2 = key(2, 0, 40);
        let k3 = key(3, 0, 40);
        assert_eq!(shard.insert(k1, Arc::from(&[1u8; 40][..])), 0);
        assert_eq!(shard.insert(k2, Arc::from(&[2u8; 40][..])), 0);
        // Touch k1 so k2 becomes the least recently used entry.
        assert_eq!(shard.get(&k1).as_deref(), Some(&[1u8; 40][..]));
        // Inserting k3 (40 B) exceeds 100 B cap -> must evict k2, keeping k1 and k3.
        assert_eq!(shard.insert(k3, Arc::from(&[3u8; 40][..])), 1);
        assert!(shard.get(&k2).is_none());
        assert_eq!(shard.get(&k1).as_deref(), Some(&[1u8; 40][..]));
        assert_eq!(shard.get(&k3).as_deref(), Some(&[3u8; 40][..]));
        assert_eq!(shard.bytes, 80);
    }

    #[test]
    fn entry_cap_and_oversize_bounds_are_enforced() {
        let mut shard = Shard::new(1024, 2);
        let k1 = key(1, 0, 16);
        let k2 = key(2, 0, 16);
        let k3 = key(3, 0, 16);
        assert_eq!(shard.insert(k1, Arc::from(&[1u8; 16][..])), 0);
        assert_eq!(shard.insert(k2, Arc::from(&[2u8; 16][..])), 0);
        assert_eq!(shard.insert(k3, Arc::from(&[3u8; 16][..])), 1);
        assert!(shard.get(&k1).is_none());
        assert_eq!(shard.map.len(), 2);

        // Oversized payload (> shard cap) is rejected without evicting existing entries.
        let big: Arc<[u8]> = Arc::from(vec![0xAAu8; 2048]);
        assert_eq!(shard.insert(key(4, 0, 2048), big), 0);
        assert_eq!(shard.map.len(), 2);
        assert!(shard.get(&k2).is_some());
        assert!(shard.get(&k3).is_some());

        // Empty payload is ignored.
        assert_eq!(shard.insert(key(5, 0, 0), Arc::from(&[][..])), 0);
        assert_eq!(shard.map.len(), 2);
    }

    #[test]
    fn overwrite_updates_bytes_and_payload_cleanly() {
        let mut shard = Shard::new(128, 4);
        let k = key(9, 1024, 32);
        assert_eq!(shard.insert(k, Arc::from(&[1u8; 32][..])), 0);
        assert_eq!(shard.bytes, 32);
        assert_eq!(shard.insert(k, Arc::from(&[2u8; 48][..])), 0);
        assert_eq!(shard.bytes, 48);
        assert_eq!(shard.get(&k).as_deref(), Some(&[2u8; 48][..]));
    }

    #[test]
    fn sharded_cache_distributes_and_round_trips() {
        let cache = InflateCache::new(16 * 1024, 64);
        let mut touched_shards = [false; SHARDS];
        for i in 0..128u64 {
            let k = CacheKey::new([(i as u8); 16], i * 4096, 128, 256);
            touched_shards[k.shard_index()] = true;
            let payload: Arc<[u8]> = Arc::from(vec![i as u8; 64]);
            cache.insert(k, payload.clone());
            assert_eq!(cache.get(&k).as_deref(), Some(payload.as_ref()));
        }
        assert!(touched_shards.iter().filter(|&&t| t).count() >= 12);
    }

    #[test]
    fn small_cap_respects_per_shard_limit_and_keeps_short_streams() {
        // 1 MiB total -> 64 KiB per shard.
        let cache = InflateCache::new(1 << 20, MAX_ENTRIES);
        assert_eq!(cache.max_entry_bytes(), 64 << 10);

        // Short stream (32 KiB actual output for a 128 KiB destination) fits cleanly.
        let k_short = CacheKey::new([7u8; 16], 0, 4096, 128 << 10);
        let short_data: Arc<[u8]> = Arc::from(vec![0x5Au8; 32 << 10]);
        cache.insert(k_short, short_data.clone());
        assert_eq!(cache.get(&k_short).as_deref(), Some(short_data.as_ref()));

        // Full 128 KiB payload exceeds the 64 KiB per-shard cap and is skipped.
        let k_big = CacheKey::new([7u8; 16], 4096, 4096, 128 << 10);
        let big_data: Arc<[u8]> = Arc::from(vec![0xA5u8; 128 << 10]);
        cache.insert(k_big, big_data);
        assert!(cache.get(&k_big).is_none());
    }

    #[test]
    fn clock_rollover_preserves_lru_ordering() {
        let mut shard = Shard::new(96, 16);
        let k1 = key(1, 0, 32);
        let k2 = key(2, 0, 32);
        let k3 = key(3, 0, 32);
        shard.clock = u64::MAX - 2;
        assert_eq!(shard.insert(k1, Arc::from(&[1u8; 32][..])), 0); // stamp MAX - 1
        assert_eq!(shard.insert(k2, Arc::from(&[2u8; 32][..])), 0); // stamp MAX
        // Touching k1 triggers clock rollover + renumbering; k2 must become LRU.
        assert_eq!(shard.get(&k1).as_deref(), Some(&[1u8; 32][..]));
        // Inserting k3 (32 B) with k1+k2 already at 64 B fits (96 B cap);
        // then inserting k4 (32 B) must evict k2 (oldest), keeping k1, k3, k4.
        assert_eq!(shard.insert(k3, Arc::from(&[3u8; 32][..])), 0);
        let k4 = key(4, 0, 32);
        assert_eq!(shard.insert(k4, Arc::from(&[4u8; 32][..])), 1);
        assert!(shard.get(&k2).is_none());
        assert!(shard.get(&k1).is_some());
        assert!(shard.get(&k3).is_some());
        assert!(shard.get(&k4).is_some());
    }

    #[test]
    fn key_fields_are_isolated() {
        let cache = InflateCache::new(64 * 1024, 64);
        let base = CacheKey::new([1u8; 16], 100, 50, 200);
        let diff_file = CacheKey::new([2u8; 16], 100, 50, 200);
        let diff_off = CacheKey::new([1u8; 16], 101, 50, 200);
        let diff_src = CacheKey::new([1u8; 16], 100, 51, 200);
        let diff_dst = CacheKey::new([1u8; 16], 100, 50, 201);
        cache.insert(base, Arc::from(&[0x11u8; 16][..]));
        assert!(cache.get(&base).is_some());
        assert!(cache.get(&diff_file).is_none());
        assert!(cache.get(&diff_off).is_none());
        assert!(cache.get(&diff_src).is_none());
        assert!(cache.get(&diff_dst).is_none());
    }
}
