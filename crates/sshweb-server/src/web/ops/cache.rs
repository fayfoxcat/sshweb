//! Bounded single-flight TTL cache and `/proc/diskstats` delta tracker for
//! monitoring probes (`host-detail`, `host-services`, `host-containers`,
//! `host-connections`, `disk-detail`).
//!
//! Concurrent requests for the same `(endpoint, target)` coalesce behind a
//! per-key async mutex so N concurrent polls only trigger **one** probe.

use std::future::Future;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use dashmap::DashMap;
use parking_lot::Mutex;

/// Maximum cached entries per cache instance (prevents unbounded growth if many
/// distinct hosts or disk mounts are queried over long server uptimes).
const MAX_CACHE_ENTRIES: usize = 256;

struct CacheEntry {
    stored_at: Instant,
    payload: Arc<String>,
}

/// Async single-flight TTL cache storing serialized JSON payloads (or probe
/// stdout). Using `Arc<String>` lets `get_or_fetch` stay zero-copy across
/// coalesced callers and return `application/json` directly without
/// re-encoding.
pub(super) struct SingleFlightCache {
    entries: DashMap<String, CacheEntry>,
    locks: DashMap<String, Arc<tokio::sync::Mutex<()>>>,
}

impl SingleFlightCache {
    pub(super) fn new() -> Self {
        Self {
            entries: DashMap::new(),
            locks: DashMap::new(),
        }
    }

    /// Return a fresh cached value for `key` if younger than `ttl`; otherwise
    /// coalesce concurrent callers on `key` so only one invokes `fetch`.
    pub(super) async fn get_or_fetch<E, F, Fut>(
        &self,
        key: &str,
        ttl: Duration,
        fetch: F,
    ) -> Result<Arc<String>, E>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<String, E>>,
    {
        if let Some(hit) = self.fresh(key, ttl) {
            return Ok(hit);
        }

        let key_lock = self
            .locks
            .entry(key.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone();
        let _guard = key_lock.lock().await;

        // Re-check after acquiring the per-key lock: an earlier concurrent
        // caller likely just populated the cache.
        if let Some(hit) = self.fresh(key, ttl) {
            return Ok(hit);
        }

        let value = Arc::new(fetch().await?);
        if self.entries.len() >= MAX_CACHE_ENTRIES {
            self.evict_stale(ttl);
        }
        self.entries.insert(
            key.to_string(),
            CacheEntry {
                stored_at: Instant::now(),
                payload: Arc::clone(&value),
            },
        );
        Ok(value)
    }

    /// Drop cached entries whose key starts with `prefix` (e.g. after a service
    /// or container start/stop/restart mutation).
    pub(super) fn invalidate_prefix(&self, prefix: &str) {
        self.entries.retain(|k, _| !k.starts_with(prefix));
    }

    fn fresh(&self, key: &str, ttl: Duration) -> Option<Arc<String>> {
        let entry = self.entries.get(key)?;
        if entry.stored_at.elapsed() < ttl {
            Some(Arc::clone(&entry.payload))
        } else {
            None
        }
    }

    fn evict_stale(&self, ttl: Duration) {
        self.entries.retain(|_, v| v.stored_at.elapsed() < ttl);
        if self.entries.len() >= MAX_CACHE_ENTRIES {
            self.entries.clear();
        }
        if self.locks.len() > MAX_CACHE_ENTRIES * 2 {
            self.locks
                .retain(|k, v| self.entries.contains_key(k) || Arc::strong_count(v) > 1);
        }
    }
}

/// Process-wide monitoring response cache shared across all ops endpoints.
pub(super) fn ops_cache() -> &'static SingleFlightCache {
    static CACHE: OnceLock<SingleFlightCache> = OnceLock::new();
    CACHE.get_or_init(SingleFlightCache::new)
}

#[derive(Clone, Copy)]
struct DiskIoSample {
    read_sectors: u64,
    write_sectors: u64,
    at: Instant,
}

/// Tracks previous `(read_sectors, write_sectors, Instant)` per target host so
/// Linux `host-detail` computes real disk I/O bytes/sec without blocking on
/// `sleep 0.2`.
pub(super) struct DiskIoTracker {
    prev: DashMap<String, Mutex<DiskIoSample>>,
}

impl DiskIoTracker {
    fn new() -> Self {
        Self {
            prev: DashMap::new(),
        }
    }

    /// Record a new cumulative `(read_sectors, write_sectors)` reading for
    /// `target` and return `(read_bps, write_bps)` since the previous reading.
    pub(super) fn record(&self, target: &str, read_sectors: u64, write_sectors: u64) -> (u64, u64) {
        let now = Instant::now();
        if self.prev.len() > MAX_CACHE_ENTRIES {
            self.prev.clear();
        }
        let entry = self.prev.entry(target.to_string()).or_insert_with(|| {
            Mutex::new(DiskIoSample {
                read_sectors,
                write_sectors,
                at: now,
            })
        });
        let mut guard = entry.lock();
        let prev = *guard;
        *guard = DiskIoSample {
            read_sectors,
            write_sectors,
            at: now,
        };
        let dt_ms = now.duration_since(prev.at).as_millis() as u64;
        if dt_ms == 0 {
            return (0, 0);
        }
        let dr = read_sectors.saturating_sub(prev.read_sectors);
        let dw = write_sectors.saturating_sub(prev.write_sectors);
        let read_bps = (dr as u128 * 512 * 1000 / dt_ms as u128) as u64;
        let write_bps = (dw as u128 * 512 * 1000 / dt_ms as u128) as u64;
        (read_bps, write_bps)
    }
}

pub(super) fn disk_io_tracker() -> &'static DiskIoTracker {
    static TRACKER: OnceLock<DiskIoTracker> = OnceLock::new();
    TRACKER.get_or_init(DiskIoTracker::new)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    use super::*;

    #[tokio::test]
    async fn single_flight_coalesces_concurrent_callers() {
        let cache = Arc::new(SingleFlightCache::new());
        let calls = Arc::new(AtomicUsize::new(0));

        let mut handles = Vec::new();
        for _ in 0..16 {
            let cache = Arc::clone(&cache);
            let calls = Arc::clone(&calls);
            handles.push(tokio::spawn(async move {
                cache
                    .get_or_fetch::<(), _, _>("host-detail:local", Duration::from_secs(2), || {
                        let calls = Arc::clone(&calls);
                        async move {
                            calls.fetch_add(1, Ordering::SeqCst);
                            tokio::time::sleep(Duration::from_millis(25)).await;
                            Ok("{\"ok\":true}".to_string())
                        }
                    })
                    .await
                    .unwrap()
            }));
        }
        for h in handles {
            assert_eq!(h.await.unwrap().as_str(), "{\"ok\":true}");
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Invalidation forces next fetch to execute again.
        cache.invalidate_prefix("host-detail:");
        let res = cache
            .get_or_fetch::<(), _, _>("host-detail:local", Duration::from_secs(2), || {
                let calls = Arc::clone(&calls);
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Ok("{\"ok\":2}".to_string())
                }
            })
            .await
            .unwrap();
        assert_eq!(res.as_str(), "{\"ok\":2}");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn disk_io_tracker_computes_delta_without_sleep() {
        let tracker = DiskIoTracker::new();
        assert_eq!(tracker.record("t1", 1000, 2000), (0, 0));
        std::thread::sleep(Duration::from_millis(20));
        let (r, w) = tracker.record("t1", 1020, 2040);
        assert!(r > 0 && w > 0);
        // Write delta (40 sectors) is ~2x read delta (20 sectors).
        assert!(w >= r);
    }
}
