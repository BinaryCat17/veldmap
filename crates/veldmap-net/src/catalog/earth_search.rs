//! Two-tier AWS Earth Search v1 (and STAC API Fields-compatible) catalog
//! provider with singleflight memory coalescing, persistent cell×month caching,
//! variable historical/active TTLs, and a dedicated STAC discovery semaphore.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Semaphore;
use veldmap_core::clock::{SECONDS_PER_DAY, current_unix_secs};
use veldmap_core::sync::CancelToken;

use crate::singleflight::{FlightError, SingleflightTtlCache};
use crate::stac::{
    MAX_STAC_PAGINATED_ITEMS, StacCatalogConfig, StacClient, StacError, StacItem, StacSearchQuery,
    StacSortBy,
};

use super::codec::{decode_tick_page, encode_tick_page};
use super::types::{
    CatalogBoxFuture, CatalogCacheStore, CatalogCell, CatalogPageKey, CatalogProvider,
    CatalogTickItem, CatalogTickPage, YearMonth,
};

/// Default STAC discovery concurrency permits (`2`), keeping shared-origin
/// `NetContext` per-host COG permits (`6`) unstarved during pan/zoom bursts.
pub const DEFAULT_STAC_DISCOVERY_PERMITS: usize = 2;

/// Default age threshold (in days) past month end after which a calendar month
/// is treated as historical (`14 d`).
pub const DEFAULT_ACTIVE_WINDOW_DAYS: u64 = 14;

/// Default persistent & in-memory TTL for historical months older than
/// [`DEFAULT_ACTIVE_WINDOW_DAYS`] (`21 d`, within the `14–30 d` policy).
pub const DEFAULT_HISTORICAL_TTL_SECS: u64 = 21 * (SECONDS_PER_DAY as u64);

/// Default persistent & in-memory TTL for the active 14-day window (`30 min`).
pub const DEFAULT_ACTIVE_WINDOW_TTL_SECS: u64 = 30 * 60;

/// Maximum in-memory singleflight catalog pages cached per provider.
const MAX_CATALOG_FLIGHT_CACHE_ENTRIES: usize = 256;

/// Maximum item IDs hydrated per batched Tier-2 `POST /search` request.
const MAX_HYDRATE_BATCH_IDS: usize = 100;

/// Maximum pagination requests followed for a single Tier-1 `(cell, month)` page.
const MAX_TIER1_PAGES: usize = 5;

/// Maximum pagination requests followed for a single Tier-2 hydration chunk
/// when a server enforces a smaller page limit than `MAX_HYDRATE_BATCH_IDS`.
const MAX_TIER2_CHUNK_PAGES: usize = 5;

/// STAC Fields extension inclusions for Tier-1 timeline tick discovery.
///
/// Explicitly including `"properties"` (plus `"properties.s2:nodata_pixel_percentage"`)
/// prevents Earth Search v1 / `stac-server` from falling back to its minimal
/// default whitelist (which keeps only `properties.datetime` and strips
/// `eo:cloud_cover`, `grid:code`, `platform`, `s2:product_type`, and
/// `s2:nodata_pixel_percentage`).
pub const TIER1_INCLUDED_FIELDS: &[&str] = &[
    "id",
    "collection",
    "bbox",
    "properties",
    "properties.s2:nodata_pixel_percentage",
];

/// STAC Fields extension exclusions for Tier-1 timeline tick discovery
/// (`~355 B`/item on AWS Earth Search v1).
pub const TIER1_EXCLUDED_FIELDS: &[&str] = &["assets", "geometry", "links", "stac_extensions"];

/// STAC Fields extension inclusions for Tier-2 batched active-scene hydration
/// (retains full `assets` and `properties` alongside `id`, `collection`, and
/// `bbox`).
pub const TIER2_INCLUDED_FIELDS: &[&str] = &["id", "collection", "bbox", "assets", "properties"];

/// STAC Fields extension exclusions for Tier-2 batched active-scene hydration
/// (retains full `assets` and `raster:bands` while dropping heavy polygon
/// geometry and link arrays).
///
/// Note: Excluding `"links"` omits `StacItem::self_href`, which is intentional
/// for zero-auth public S3 COGs (AWS Earth Search v1). Catalogs requiring
/// per-item `self_href` `401`/`403` URL refreshes should use a dedicated
/// provider or retain `"links"`.
pub const TIER2_EXCLUDED_FIELDS: &[&str] = &["geometry", "links", "stac_extensions"];

/// Configuration for [`EarthSearchCatalogProvider`].
#[derive(Clone, Debug)]
pub struct EarthSearchCatalogConfig {
    /// Stable provider identifier used in cache keys (e.g. `"earth-search-v1"`).
    pub provider_id: String,
    /// Target STAC endpoint, collection, and optional authentication.
    pub catalog: StacCatalogConfig,
    /// Maximum concurrent STAC discovery/hydration HTTP requests (`1..=2`
    /// recommended; clamped to `>= 1`).
    pub discovery_permits: usize,
    /// Days after month end during which a month uses `active_window_ttl_secs`.
    pub active_window_days: u64,
    /// TTL (seconds) for historical months older than `active_window_days`.
    pub historical_ttl_secs: u64,
    /// TTL (seconds) for months inside the active window (or current/future).
    pub active_window_ttl_secs: u64,
    /// Maximum in-memory cached pages in the singleflight layer.
    pub memory_cache_entries: usize,
}

impl Default for EarthSearchCatalogConfig {
    fn default() -> Self {
        Self {
            provider_id: "earth-search-v1".to_owned(),
            catalog: StacCatalogConfig::aws_sentinel2_l2a(),
            discovery_permits: DEFAULT_STAC_DISCOVERY_PERMITS,
            active_window_days: DEFAULT_ACTIVE_WINDOW_DAYS,
            historical_ttl_secs: DEFAULT_HISTORICAL_TTL_SECS,
            active_window_ttl_secs: DEFAULT_ACTIVE_WINDOW_TTL_SECS,
            memory_cache_entries: MAX_CATALOG_FLIGHT_CACHE_ENTRIES,
        }
    }
}

impl EarthSearchCatalogConfig {
    /// Compute the TTL (in seconds) for `month` relative to `now_unix_secs`.
    pub const fn ttl_secs_for_month(&self, month: YearMonth, now_unix_secs: i64) -> u64 {
        let days_i64 = if self.active_window_days > i64::MAX as u64 {
            i64::MAX
        } else {
            self.active_window_days as i64
        };
        let cutoff = month
            .end_unix_secs()
            .saturating_add(days_i64.saturating_mul(SECONDS_PER_DAY));
        if now_unix_secs > cutoff {
            self.historical_ttl_secs
        } else {
            self.active_window_ttl_secs
        }
    }
}

/// Two-tier STAC catalog provider for AWS Earth Search v1 (and compatible STAC
/// APIs supporting `ids` and `fields.include` / `fields.exclude`).
///
/// - **Tier 1 (`discover_month_ticks`):** `POST /search` per `(cell, month)`
///   including `id`, `collection`, `bbox`, and `properties` while excluding
///   `assets`, `geometry`, `links`, and `stac_extensions`, coalesced through
///   [`SingleflightTtlCache`] and persisted in [`CatalogCacheStore`] with
///   variable historical (`21 d`) vs. active (`30 min`) TTLs.
/// - **Tier 2 (`hydrate_items`):** Batched `POST /search` with `ids: [...]`
///   including `id`, `collection`, `bbox`, `assets`, and `properties` while
///   excluding `geometry`, `links`, and `stac_extensions` (avoiding uncached
///   per-item `GET`s).
/// - **Offline symmetry:** Accepts `Option<StacClient>` so startup-offline and
///   air-gapped sessions can still serve warm persistent [`CatalogCacheStore`]
///   pages without constructing `NetContext`, returning [`StacError::Offline`]
///   on cache miss.
/// - **Concurrency guard:** Acquires from a dedicated `1–2` permit discovery
///   semaphore so STAC bursts never starve `NetContext`'s per-host COG permits.
#[derive(Clone)]
pub struct EarthSearchCatalogProvider {
    client: Option<StacClient>,
    config: EarthSearchCatalogConfig,
    cache_store: Option<Arc<dyn CatalogCacheStore>>,
    flight_cache: SingleflightTtlCache<CatalogPageKey, CatalogTickPage, StacError>,
    discovery_semaphore: Arc<Semaphore>,
}

impl EarthSearchCatalogProvider {
    /// Construct a new provider with optional HTTP [`StacClient`] (`None` for
    /// cache-only air-gapped/offline startup) and optional persistent
    /// [`CatalogCacheStore`].
    pub fn new(
        client: Option<StacClient>,
        config: EarthSearchCatalogConfig,
        cache_store: Option<Arc<dyn CatalogCacheStore>>,
    ) -> Self {
        let permits = config.discovery_permits.max(1);
        let mem_cap = config.memory_cache_entries.max(1);
        Self {
            client,
            config,
            cache_store,
            flight_cache: SingleflightTtlCache::with_config(mem_cap),
            discovery_semaphore: Arc::new(Semaphore::new(permits)),
        }
    }

    /// Return the provider's configuration.
    pub fn config(&self) -> &EarthSearchCatalogConfig {
        &self.config
    }

    /// Clear completed in-memory singleflight pages (useful for manual refresh).
    pub fn clear_memory_cache(&self) {
        self.flight_cache.clear_completed();
    }

    async fn acquire_discovery_permit(
        &self,
        cancel: &CancelToken,
    ) -> Result<tokio::sync::OwnedSemaphorePermit, StacError> {
        if cancel.is_cancelled() {
            return Err(StacError::Cancelled);
        }
        let sem = Arc::clone(&self.discovery_semaphore);
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(StacError::Cancelled),
            res = sem.acquire_owned() => res.map_err(|_| StacError::Cancelled),
        }
    }

    async fn load_disk_page(
        &self,
        cache_key: String,
        now_unix_secs: i64,
    ) -> Option<(CatalogTickPage, Duration)> {
        let store = self.cache_store.as_ref().map(Arc::clone)?;
        let key_for_log = cache_key.clone();
        let res = tokio::task::spawn_blocking(move || store.get(&cache_key, now_unix_secs)).await;
        let entry = match res {
            Ok(Ok(Some(entry))) => entry,
            Ok(Ok(None)) => return None,
            Ok(Err(err)) => {
                tracing::debug!(error = %err, "Catalog disk cache read failed; falling back to network");
                return None;
            }
            Err(err) => {
                tracing::debug!(error = %err, "Catalog disk cache read task failed");
                return None;
            }
        };
        let expires_at = entry
            .fetched_at_unix_secs
            .saturating_add(i64::try_from(entry.ttl_secs).unwrap_or(i64::MAX));
        let remaining_secs = expires_at.saturating_sub(now_unix_secs);
        if remaining_secs <= 0 {
            return None;
        }
        // Bound in-memory TTL by `entry.ttl_secs` so backward wall-clock jumps
        // cannot pin stale active-window pages in RAM indefinitely.
        let bounded_remaining = (remaining_secs as u64).min(entry.ttl_secs);
        let Some(page) = decode_tick_page(&entry.payload, entry.fetched_at_unix_secs) else {
            tracing::debug!(
                cache_key = %key_for_log,
                "Ignoring corrupt or incompatible catalog disk cache payload"
            );
            return None;
        };
        Some((page, Duration::from_secs(bounded_remaining)))
    }

    async fn save_disk_page(
        &self,
        cache_key: String,
        page: &CatalogTickPage,
        ttl_secs: u64,
        cancel: &CancelToken,
    ) {
        if cancel.is_cancelled() || ttl_secs == 0 {
            return;
        }
        let Some(store) = self.cache_store.as_ref().map(Arc::clone) else {
            return;
        };
        let payload = match encode_tick_page(page) {
            Ok(bytes) => bytes,
            Err(err) => {
                tracing::debug!(error = %err, "Failed to encode catalog tick page");
                return;
            }
        };
        let fetched_at = page.fetched_at_unix_secs;
        let cancel_clone = cancel.clone();
        match tokio::task::spawn_blocking(move || {
            store.put(&cache_key, &payload, fetched_at, ttl_secs, &cancel_clone)
        })
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                tracing::debug!(error = %err, "Catalog disk cache write failed");
            }
            Err(err) => {
                tracing::debug!(error = %err, "Catalog disk cache write task failed");
            }
        }
    }

    async fn fetch_month_ticks_remote(
        &self,
        cell: &CatalogCell,
        month: YearMonth,
        fetched_at_unix_secs: i64,
        cancel: &CancelToken,
    ) -> Result<CatalogTickPage, StacError> {
        let Some(client) = &self.client else {
            return Err(StacError::Offline);
        };
        let query = build_tier1_query(cell, month);
        let mut items = Vec::new();
        let mut seen_ids = HashSet::new();

        // Hold one STAC discovery permit across the bounded paginated fetch of
        // this single `(cell, month)` page; permit drops before JSON caching.
        let _permit = self.acquire_discovery_permit(cancel).await?;

        let first = client
            .search_async(&self.config.catalog, &query, cancel)
            .await?;
        append_unique_ticks(&mut items, &mut seen_ids, first.items);
        let mut next_link = first.next_link;
        let mut page_count = 1usize;

        while let Some(link) = next_link {
            if page_count >= MAX_TIER1_PAGES || items.len() >= MAX_STAC_PAGINATED_ITEMS {
                break;
            }
            let page = client
                .search_next_async(&self.config.catalog, &query, &link, cancel)
                .await?;
            append_unique_ticks(&mut items, &mut seen_ids, page.items);
            next_link = page.next_link;
            page_count += 1;
        }

        Ok(CatalogTickPage {
            items,
            fetched_at_unix_secs,
        })
    }

    /// Discover Tier-1 ticks using an explicit `now_unix_secs` clock (used by
    /// unit/integration tests to verify historical vs. active TTL math
    /// deterministically).
    ///
    /// When `allow_network` is `false` (`Pause / Metered`), checks in-memory
    /// and persistent `CatalogCacheStore` pages only and returns
    /// [`StacError::Offline`] on miss without entering singleflight or issuing
    /// live STAC HTTP requests.
    pub async fn discover_month_ticks_at(
        &self,
        cell: CatalogCell,
        month: YearMonth,
        now_unix_secs: i64,
        allow_network: bool,
        cancel: &CancelToken,
    ) -> Result<Arc<CatalogTickPage>, StacError> {
        let page_key = CatalogPageKey {
            provider_id: self.config.provider_id.clone(),
            collection: self.config.catalog.collection.clone(),
            cell: cell.clone(),
            month,
        };
        let cache_key = page_key.cache_key();
        if !allow_network {
            if cancel.is_cancelled() {
                return Err(StacError::Cancelled);
            }
            if let Some(cached) = self.flight_cache.get_cached(&page_key) {
                return Ok(cached);
            }
            if let Some((cached_page, remaining_ttl)) =
                self.load_disk_page(cache_key, now_unix_secs).await
            {
                if cancel.is_cancelled() {
                    return Err(StacError::Cancelled);
                }
                let page = Arc::new(cached_page);
                self.flight_cache
                    .insert_cached(page_key, Arc::clone(&page), remaining_ttl);
                return Ok(page);
            }
            return Err(if cancel.is_cancelled() {
                StacError::Cancelled
            } else {
                StacError::Offline
            });
        }
        match self
            .flight_cache
            .get_or_fetch_with_ttl(page_key, cancel, || async move {
                if let Some((cached_page, remaining_ttl)) =
                    self.load_disk_page(cache_key.clone(), now_unix_secs).await
                {
                    return Ok((cached_page, remaining_ttl));
                }
                let page = match self
                    .fetch_month_ticks_remote(&cell, month, now_unix_secs, cancel)
                    .await
                {
                    Ok(page) => page,
                    Err(err) if err.is_cancelled() => return Err(FlightError::Cancelled),
                    Err(err) => return Err(FlightError::inner(err)),
                };
                let ttl_secs = self.config.ttl_secs_for_month(month, now_unix_secs);
                self.save_disk_page(cache_key, &page, ttl_secs, cancel)
                    .await;
                Ok((page, Duration::from_secs(ttl_secs)))
            })
            .await
        {
            Ok(page) => Ok(page),
            Err(FlightError::Cancelled) => Err(StacError::Cancelled),
            Err(FlightError::Inner(err)) => Err((*err).clone()),
        }
    }

    async fn hydrate_items_inner(
        &self,
        item_ids: &[String],
        cancel: &CancelToken,
    ) -> Result<Vec<StacItem>, StacError> {
        let mut deduped = Vec::with_capacity(item_ids.len());
        let mut seen = HashSet::with_capacity(item_ids.len());
        for raw in item_ids {
            let trimmed = raw.trim();
            if !trimmed.is_empty() && seen.insert(trimmed.to_owned()) {
                deduped.push(trimmed.to_owned());
            }
        }
        if deduped.is_empty() {
            return Ok(Vec::new());
        }
        let Some(client) = &self.client else {
            return Err(StacError::Offline);
        };

        let mut by_id: HashMap<String, StacItem> = HashMap::with_capacity(deduped.len());
        for chunk in deduped.chunks(MAX_HYDRATE_BATCH_IDS) {
            let query = StacSearchQuery {
                ids: Some(chunk.to_vec()),
                fields_include: TIER2_INCLUDED_FIELDS
                    .iter()
                    .map(|s| (*s).to_owned())
                    .collect(),
                fields_exclude: TIER2_EXCLUDED_FIELDS
                    .iter()
                    .map(|s| (*s).to_owned())
                    .collect(),
                limit: chunk.len(),
                ..StacSearchQuery::default()
            };
            let _permit = self.acquire_discovery_permit(cancel).await?;
            let first = client
                .search_async(&self.config.catalog, &query, cancel)
                .await?;
            let mut chunk_loaded = 0usize;
            for item in first.items {
                if by_id.insert(item.id.clone(), item).is_none() {
                    chunk_loaded += 1;
                }
            }
            let mut next_link = first.next_link;
            let mut page_count = 1usize;
            while let Some(link) = next_link {
                if chunk_loaded >= chunk.len() || page_count >= MAX_TIER2_CHUNK_PAGES {
                    break;
                }
                let page = client
                    .search_next_async(&self.config.catalog, &query, &link, cancel)
                    .await?;
                for item in page.items {
                    if by_id.insert(item.id.clone(), item).is_none() {
                        chunk_loaded += 1;
                    }
                }
                next_link = page.next_link;
                page_count += 1;
            }
            drop(_permit);
        }

        let mut ordered = Vec::with_capacity(by_id.len());
        for id in deduped {
            if let Some(item) = by_id.remove(&id) {
                ordered.push(item);
            }
        }
        Ok(ordered)
    }
}

impl CatalogProvider for EarthSearchCatalogProvider {
    fn provider_id(&self) -> &str {
        &self.config.provider_id
    }

    fn collection(&self) -> &str {
        &self.config.catalog.collection
    }

    fn discover_month_ticks<'a>(
        &'a self,
        cell: CatalogCell,
        month: YearMonth,
        allow_network: bool,
        cancel: &'a CancelToken,
    ) -> CatalogBoxFuture<'a, Result<Arc<CatalogTickPage>, StacError>> {
        Box::pin(async move {
            let now = current_unix_secs();
            self.discover_month_ticks_at(cell, month, now, allow_network, cancel)
                .await
        })
    }

    fn hydrate_items<'a>(
        &'a self,
        item_ids: &'a [String],
        cancel: &'a CancelToken,
    ) -> CatalogBoxFuture<'a, Result<Vec<StacItem>, StacError>> {
        Box::pin(self.hydrate_items_inner(item_ids, cancel))
    }

    fn clear_memory_cache(&self) {
        EarthSearchCatalogProvider::clear_memory_cache(self);
    }
}

fn build_tier1_query(cell: &CatalogCell, month: YearMonth) -> StacSearchQuery {
    let (bbox, grid_code) = match cell {
        CatalogCell::GeoCell1Deg { .. } => (cell.geo_bbox(), None),
        CatalogCell::MgrsTile(code) => {
            let upper = code.trim().to_ascii_uppercase();
            let stripped = upper.strip_prefix("MGRS-").unwrap_or(&upper);
            (None, Some(format!("MGRS-{stripped}")))
        }
    };
    StacSearchQuery {
        bbox,
        grid_code,
        datetime: Some(month.rfc3339_interval()),
        sort_by: Some(StacSortBy::Newest),
        fields_include: TIER1_INCLUDED_FIELDS
            .iter()
            .map(|s| (*s).to_owned())
            .collect(),
        fields_exclude: TIER1_EXCLUDED_FIELDS
            .iter()
            .map(|s| (*s).to_owned())
            .collect(),
        limit: 100,
        ..StacSearchQuery::default()
    }
}

fn append_unique_ticks(
    out: &mut Vec<CatalogTickItem>,
    seen: &mut HashSet<String>,
    items: Vec<StacItem>,
) {
    for item in items {
        if out.len() >= MAX_STAC_PAGINATED_ITEMS {
            break;
        }
        if seen.insert(item.id.clone()) {
            out.push(CatalogTickItem::from_stac_item(item));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ttl_policy_distinguishes_historical_and_active_months_and_guards_overflow() {
        let cfg = EarthSearchCatalogConfig::default();
        let july = YearMonth::new(2025, 7).expect("2025-07");
        let end_july = july.end_unix_secs();

        assert_eq!(
            cfg.ttl_secs_for_month(july, end_july + 10 * 86_400),
            DEFAULT_ACTIVE_WINDOW_TTL_SECS
        );
        assert_eq!(
            cfg.ttl_secs_for_month(july, end_july + 14 * 86_400),
            DEFAULT_ACTIVE_WINDOW_TTL_SECS
        );
        assert_eq!(
            cfg.ttl_secs_for_month(july, end_july + 14 * 86_400 + 1),
            DEFAULT_HISTORICAL_TTL_SECS
        );

        let extreme = EarthSearchCatalogConfig {
            active_window_days: u64::MAX,
            ..EarthSearchCatalogConfig::default()
        };
        assert_eq!(
            extreme.ttl_secs_for_month(july, end_july + 100 * 86_400),
            DEFAULT_ACTIVE_WINDOW_TTL_SECS
        );
    }

    #[test]
    fn mgrs_tier1_query_never_double_prefixes_mixed_or_direct_codes() {
        let july = YearMonth::new(2025, 7).expect("2025-07");
        let mixed = CatalogCell::mgrs_tile("Mgrs-32tls").expect("mixed");
        assert_eq!(mixed, CatalogCell::MgrsTile("32TLS".to_owned()));
        assert_eq!(
            build_tier1_query(&mixed, july).grid_code.as_deref(),
            Some("MGRS-32TLS")
        );

        let direct = CatalogCell::MgrsTile("MGRS-32TLS".to_owned());
        let direct_query = build_tier1_query(&direct, july);
        assert_eq!(direct_query.grid_code.as_deref(), Some("MGRS-32TLS"));
        assert_eq!(
            direct_query
                .fields_include
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            TIER1_INCLUDED_FIELDS
        );
        assert_eq!(
            direct_query
                .fields_exclude
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            TIER1_EXCLUDED_FIELDS
        );
    }
}
