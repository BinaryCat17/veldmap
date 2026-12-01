//! Bounded monotonic-TTL Tier-1 discovery page cache (`DiscoverCache`) for
//! [`super::CatalogTemporalMosaic`], implementing stale-while-revalidate so
//! active-window months refresh automatically online while offline mode never
//! blanks an already-loaded mosaic.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use veldmap_net::{CatalogTickPage, EarthSearchCatalogConfig, YearMonth};

/// Current wall-clock UTC timestamp in seconds since `1970-01-01T00:00:00Z`.
pub(super) fn current_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs().min(i64::MAX as u64) as i64)
}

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
}

/// Bounded in-memory cache of Tier-1 `(mgrs_tile, month)` discovery pages with
/// monotonic `Instant` expiry and stale-while-revalidate reads.
pub(super) struct DiscoverCache {
    entries: HashMap<(String, YearMonth), DiscoverCacheEntry>,
    order: VecDeque<(String, YearMonth)>,
    max_entries: usize,
}

impl DiscoverCache {
    pub(super) fn new(max_entries: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            max_entries: max_entries.max(1),
        }
    }

    /// Return the cached page for `key` even if expired so scene selection
    /// stays populated (stale-while-revalidate) while a background refresh runs
    /// or while Offline Mode is enabled.
    pub(super) fn get(&self, key: &(String, YearMonth)) -> Option<&Arc<CatalogTickPage>> {
        self.entries.get(key).map(|entry| &entry.page)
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
    /// expiry relative to `(now, now_unix_secs)`.
    pub(super) fn insert(
        &mut self,
        key: (String, YearMonth),
        page: Arc<CatalogTickPage>,
        now: Instant,
        now_unix_secs: i64,
    ) {
        let ttl = remaining_ttl_for_page(key.1, page.fetched_at_unix_secs, now_unix_secs);
        let expires_at = now + ttl;
        if !self.entries.contains_key(&key) {
            while self.order.len() >= self.max_entries {
                if let Some(old) = self.order.pop_front() {
                    self.entries.remove(&old);
                }
            }
            self.order.push_back(key.clone());
        }
        self.entries
            .insert(key, DiscoverCacheEntry { page, expires_at });
    }
}
