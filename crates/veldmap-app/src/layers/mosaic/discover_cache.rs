//! Bounded monotonic-TTL Tier-1 discovery page cache (`DiscoverCache`) for
//! [`super::CatalogTemporalMosaic`], implementing true LRU eviction and
//! stale-while-revalidate so active-window months refresh automatically online
//! while offline mode never blanks an already-loaded mosaic.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use veldmap_net::{CatalogTickPage, EarthSearchCatalogConfig, YearMonth};

/// Compute the remaining monotonic TTL for a Tier-1 `(mgrs_tile, month)` page.
///
/// Uses [`EarthSearchCatalogConfig::ttl_secs_for_month`] for the base policy
/// (30 min inside the active 14-day window; 21 days for historical months).
/// When `fetched_at_unix_secs > 0`, subtracts elapsed wall-clock age clamping
/// remaining TTL to `1..=ttl_secs`; when `fetched_at_unix_secs <= 0`
/// (synthetic test pages), grants the full `ttl_secs`.
pub(super) fn remaining_ttl_for_page(
    month: YearMonth,
    fetched_at_unix_secs: i64,
    now_unix_secs: i64,
) -> Duration {
    let ttl_secs = EarthSearchCatalogConfig::default()
        .ttl_secs_for_month(month, now_unix_secs)
        .max(1);
    let remaining_secs = if fetched_at_unix_secs > 0 {
        let elapsed = now_unix_secs.saturating_sub(fetched_at_unix_secs).max(0) as u64;
        ttl_secs.saturating_sub(elapsed).clamp(1, ttl_secs)
    } else {
        ttl_secs
    };
    Duration::from_secs(remaining_secs)
}

struct DiscoverCacheEntry {
    page: Arc<CatalogTickPage>,
    expires_at: Instant,
    last_used: AtomicU64,
}

/// Bounded in-memory cache of Tier-1 `(mgrs_tile, month)` discovery pages with
/// true LRU eviction, monotonic `Instant` expiry, and stale-while-revalidate
/// reads.
pub(super) struct DiscoverCache {
    entries: HashMap<(String, YearMonth), DiscoverCacheEntry>,
    lru_clock: AtomicU64,
    max_entries: usize,
}

impl DiscoverCache {
    pub(super) fn new(max_entries: usize) -> Self {
        Self {
            entries: HashMap::new(),
            lru_clock: AtomicU64::new(1),
            max_entries: max_entries.max(1),
        }
    }

    fn next_tick(&self) -> u64 {
        self.lru_clock.fetch_add(1, Ordering::Relaxed)
    }

    /// Return `true` if `key` is present in the cache without updating LRU recency.
    pub(super) fn contains_key(&self, key: &(String, YearMonth)) -> bool {
        self.entries.contains_key(key)
    }

    /// Return the cached page for `key` (updating LRU recency) even if expired
    /// so scene selection stays populated (stale-while-revalidate) while a
    /// background refresh runs or while Offline Mode is enabled.
    pub(super) fn get(&self, key: &(String, YearMonth)) -> Option<&Arc<CatalogTickPage>> {
        let entry = self.entries.get(key)?;
        entry.last_used.store(self.next_tick(), Ordering::Relaxed);
        Some(&entry.page)
    }

    /// Iterate all cached Tier-1 discovery pages (used to project acquisition
    /// ticks and date bounds onto the global Timeline Ribbon).
    pub(super) fn iter(
        &self,
    ) -> impl Iterator<Item = (&(String, YearMonth), &Arc<CatalogTickPage>)> {
        self.entries.iter().map(|(key, entry)| (key, &entry.page))
    }

    /// Return `true` if `key` should trigger a Tier-1 discovery call at `now`.
    ///
    /// Missing entries always return `true` (so warm `catalog.sqlite3` pages
    /// can still be served while offline). Expired entries only trigger
    /// revalidation when `allow_network` is `true`.
    pub(super) fn needs_fetch(
        &self,
        key: &(String, YearMonth),
        now: Instant,
        allow_network: bool,
    ) -> bool {
        match self.entries.get(key) {
            None => true,
            Some(entry) => allow_network && now >= entry.expires_at,
        }
    }

    /// Insert or refresh a Tier-1 discovery page, computing its monotonic
    /// expiry relative to `(now, now_unix_secs)` and evicting the least
    /// recently used entry when at capacity.
    ///
    /// When `page.is_stale` is `true` (warm stale-while-revalidate hit from
    /// `catalog.sqlite3`), marks the entry immediately expired (`expires_at = now`)
    /// so ticks & scenes render at once while online callers immediately
    /// schedule a non-blocking background revalidation and offline/metered
    /// callers keep serving the cached page indefinitely.
    pub(super) fn insert(
        &mut self,
        key: (String, YearMonth),
        page: Arc<CatalogTickPage>,
        now: Instant,
        now_unix_secs: i64,
    ) {
        let ttl = if page.is_stale {
            Duration::ZERO
        } else {
            remaining_ttl_for_page(key.1, page.fetched_at_unix_secs, now_unix_secs)
        };
        let expires_at = now + ttl;
        let tick = self.next_tick();
        if !self.entries.contains_key(&key) {
            while self.entries.len() >= self.max_entries {
                let oldest_key = self
                    .entries
                    .iter()
                    .min_by_key(|(_, entry)| entry.last_used.load(Ordering::Relaxed))
                    .map(|(k, _)| k.clone());
                if let Some(old) = oldest_key {
                    self.entries.remove(&old);
                } else {
                    break;
                }
            }
        }
        self.entries.insert(
            key,
            DiscoverCacheEntry {
                page,
                expires_at,
                last_used: AtomicU64::new(tick),
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_page() -> Arc<CatalogTickPage> {
        Arc::new(CatalogTickPage {
            items: Vec::new(),
            fetched_at_unix_secs: 0,
            is_stale: false,
        })
    }

    #[test]
    fn discover_cache_evicts_least_recently_used_entry_not_fifo() {
        let mut cache = DiscoverCache::new(2);
        let now = Instant::now();
        let m1 = YearMonth::new(2025, 1).expect("m1");
        let m2 = YearMonth::new(2025, 2).expect("m2");
        let m3 = YearMonth::new(2025, 3).expect("m3");
        let k1 = ("32TLS".to_owned(), m1);
        let k2 = ("32TLS".to_owned(), m2);
        let k3 = ("32TLS".to_owned(), m3);

        cache.insert(k1.clone(), empty_page(), now, 1_750_000_000);
        cache.insert(k2.clone(), empty_page(), now, 1_750_000_000);

        // Touch k1 so k2 becomes the least recently used entry.
        assert!(cache.get(&k1).is_some());

        // Inserting k3 must evict k2 (LRU) and retain k1 (recently accessed).
        cache.insert(k3.clone(), empty_page(), now, 1_750_000_000);
        assert!(cache.contains_key(&k1), "recently accessed k1 must survive");
        assert!(
            !cache.contains_key(&k2),
            "least recently used k2 must be evicted"
        );
        assert!(cache.contains_key(&k3));
    }
}
