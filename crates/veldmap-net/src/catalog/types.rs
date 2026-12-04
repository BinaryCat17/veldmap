//! Core spatial-temporal catalog keys, Tier-1 tick summaries, and
//! storage-agnostic port traits ([`CatalogProvider`] and [`CatalogCacheStore`]).

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use thiserror::Error;
use veldmap_core::clock::{SECONDS_PER_DAY, UtcDate, days_from_civil};
use veldmap_core::sync::CancelToken;

use crate::stac::{StacError, StacItem};

/// Heap-allocated `Send` future returned by object-safe [`CatalogProvider`]
/// methods.
pub type CatalogBoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Discrete spatial grid cell used to partition cached catalog pages.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum CatalogCell {
    /// `1° × 1°` geographic grid cell spanning
    /// `[lon_floor, lat_floor, lon_floor + 1, lat_floor + 1]`.
    GeoCell1Deg { lat_floor: i16, lon_floor: i16 },
    /// Canonical uppercase MGRS 100 km tile identifier (e.g. `"32TLS"`, without
    /// a `"MGRS-"` prefix).
    MgrsTile(String),
}

impl CatalogCell {
    /// Construct a validated `1° × 1°` geographic cell (`lat_floor` in
    /// `-90..=89`, `lon_floor` in `-180..=179`).
    pub const fn geo_1deg(lat_floor: i16, lon_floor: i16) -> Option<Self> {
        if lat_floor < -90 || lat_floor > 89 || lon_floor < -180 || lon_floor > 179 {
            return None;
        }
        Some(Self::GeoCell1Deg {
            lat_floor,
            lon_floor,
        })
    }

    /// Construct a canonicalized MGRS tile cell (stripping any ASCII
    /// case-insensitive `"MGRS-"` prefix and uppercasing ASCII characters).
    /// Returns `None` if empty or containing whitespace/control characters.
    pub fn mgrs_tile(raw: &str) -> Option<Self> {
        let upper = raw.trim().to_ascii_uppercase();
        let stripped = upper.strip_prefix("MGRS-").unwrap_or(&upper);
        if stripped.is_empty()
            || !stripped
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return None;
        }
        Some(Self::MgrsTile(stripped.to_owned()))
    }

    /// Return the WGS84 `[west, south, east, north]` bounding box for
    /// [`Self::GeoCell1Deg`].
    pub const fn geo_bbox(&self) -> Option<[f64; 4]> {
        match *self {
            Self::GeoCell1Deg {
                lat_floor,
                lon_floor,
            } => Some([
                lon_floor as f64,
                lat_floor as f64,
                (lon_floor as f64) + 1.0,
                (lat_floor as f64) + 1.0,
            ]),
            Self::MgrsTile(_) => None,
        }
    }

    /// Return the canonical cache-key segment for this cell.
    pub fn cache_key_part(&self) -> String {
        match self {
            Self::GeoCell1Deg {
                lat_floor,
                lon_floor,
            } => format!("g1:{lat_floor:+03}:{lon_floor:+04}"),
            Self::MgrsTile(code) => format!("mgrs:{code}"),
        }
    }
}

/// Calendar year and month (`month` in `1..=12`) partitioning temporal catalog
/// pages.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct YearMonth {
    year: i32,
    month: u8,
}

impl YearMonth {
    /// Construct a validated [`YearMonth`] (`year` in `1970..=9999`, `month` in
    /// `1..=12`).
    pub const fn new(year: i32, month: u8) -> Option<Self> {
        if year < 1970 || year > 9999 || month < 1 || month > 12 {
            return None;
        }
        Some(Self { year, month })
    }

    /// Return the four-digit calendar year.
    pub const fn year(self) -> i32 {
        self.year
    }

    /// Return the 1-based calendar month (`1..=12`).
    pub const fn month(self) -> u8 {
        self.month
    }

    /// Return the number of calendar days in this month (Gregorian leap rules).
    pub const fn days_in_month(self) -> u8 {
        veldmap_core::clock::days_in_month(self.year, self.month)
    }

    /// Format this month as an inclusive UTC RFC 3339 STAC interval
    /// (`"YYYY-MM-01T00:00:00Z/YYYY-MM-DDT23:59:59Z"`).
    pub fn rfc3339_interval(self) -> String {
        let last_day = self.days_in_month();
        format!(
            "{:04}-{:02}-01T00:00:00Z/{:04}-{:02}-{:02}T23:59:59Z",
            self.year, self.month, self.year, self.month, last_day
        )
    }

    /// Return the canonical `"YYYY-MM"` cache-key segment.
    pub fn cache_key_part(self) -> String {
        format!("{:04}-{:02}", self.year, self.month)
    }

    /// Return the Unix timestamp (seconds since `1970-01-01T00:00:00Z`) of the
    /// final second of this calendar month (`YYYY-MM-DDT23:59:59Z`).
    pub const fn end_unix_secs(self) -> i64 {
        let days = days_from_civil(
            self.year as i64,
            self.month as i64,
            self.days_in_month() as i64,
        );
        (days + 1) * SECONDS_PER_DAY - 1
    }

    /// Construct a [`YearMonth`] from a [`UtcDate`].
    pub const fn from_utc_date(date: UtcDate) -> Option<Self> {
        Self::new(date.year(), date.month())
    }

    /// Return the immediately preceding calendar month, or `None` before
    /// `1970-01`.
    pub const fn prev_month(self) -> Option<Self> {
        if self.month > 1 {
            Self::new(self.year, self.month - 1)
        } else {
            Self::new(self.year - 1, 12)
        }
    }

    /// Return the immediately following calendar month, or `None` after
    /// `9999-12`.
    pub const fn next_month(self) -> Option<Self> {
        if self.month < 12 {
            Self::new(self.year, self.month + 1)
        } else {
            Self::new(self.year + 1, 1)
        }
    }

    /// Enumerate all calendar months intersecting the inclusive date window
    /// `[start, end]` in ascending chronological order (clamped to at most 24
    /// months).
    pub fn months_covering(start: UtcDate, end: UtcDate) -> Vec<Self> {
        let (lo, hi) = if start <= end {
            (start, end)
        } else {
            (end, start)
        };
        let (Some(mut cur), Some(last)) = (Self::from_utc_date(lo), Self::from_utc_date(hi)) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        while cur <= last && out.len() < 24 {
            out.push(cur);
            match cur.next_month() {
                Some(next) => cur = next,
                None => break,
            }
        }
        out
    }
}

/// Unique spatial-temporal key identifying one cached Tier-1 catalog page.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct CatalogPageKey {
    pub provider_id: String,
    pub collection: String,
    pub cell: CatalogCell,
    pub month: YearMonth,
}

impl CatalogPageKey {
    /// Construct a deterministic UTF-8 key suitable for [`CatalogCacheStore`].
    pub fn cache_key(&self) -> String {
        format!(
            "v1|{}|{}|{}|{}",
            self.provider_id,
            self.collection,
            self.cell.cache_key_part(),
            self.month.cache_key_part()
        )
    }
}

/// Lightweight Tier-1 catalog tick summary (`assets`, `geometry`, `links`, and
/// `stac_extensions` excluded on the wire).
#[derive(Clone, Debug, PartialEq)]
pub struct CatalogTickItem {
    pub id: String,
    pub collection: Option<String>,
    pub datetime: Option<String>,
    pub cloud_cover: Option<f32>,
    /// Optional Sentinel-2 `properties["s2:nodata_pixel_percentage"]` (`0..=100`).
    pub nodata_percentage: Option<f32>,
    /// Optional Sentinel-2 `properties["s2:snow_ice_percentage"]` (`0..=100`).
    pub snow_ice_percentage: Option<f32>,
    /// Optional Sentinel-2 `properties["s2:thin_cirrus_percentage"]` (`0..=100`).
    pub thin_cirrus_percentage: Option<f32>,
    /// Optional Sentinel-2 `properties["s2:cloud_shadow_percentage"]` (`0..=100`).
    pub cloud_shadow_percentage: Option<f32>,
    pub platform: Option<String>,
    pub mgrs_tile: Option<String>,
    pub processing_level: Option<String>,
    pub bbox: Option<[f64; 4]>,
}

impl CatalogTickItem {
    /// Project a parsed [`StacItem`] into a lightweight [`CatalogTickItem`].
    pub fn from_stac_item(item: StacItem) -> Self {
        Self {
            id: item.id,
            collection: item.collection,
            datetime: item.datetime,
            cloud_cover: item.cloud_cover,
            nodata_percentage: item.nodata_percentage,
            snow_ice_percentage: item.snow_ice_percentage,
            thin_cirrus_percentage: item.thin_cirrus_percentage,
            cloud_shadow_percentage: item.cloud_shadow_percentage,
            platform: item.platform,
            mgrs_tile: item.mgrs_tile,
            processing_level: item.processing_level,
            bbox: item.bbox,
        }
    }
}

/// Cached Tier-1 discovery page for one `(provider, collection, cell, month)`.
#[derive(Clone, Debug, PartialEq)]
pub struct CatalogTickPage {
    pub items: Vec<CatalogTickItem>,
    pub fetched_at_unix_secs: i64,
    /// `true` when served from a persistent disk cache row whose soft TTL has
    /// elapsed (stale-while-revalidate online or indefinite Offline serving).
    pub is_stale: bool,
}

/// Raw cached page entry returned by [`CatalogCacheStore::get`] and
/// [`CatalogCacheStore::get_stale_ok`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CatalogCacheEntry {
    pub payload: Vec<u8>,
    pub fetched_at_unix_secs: i64,
    pub ttl_secs: u64,
    pub is_stale: bool,
}

/// Raw cached Tier-2 hydrated STAC item entry persisted in `stac_items`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CachedHydratedItem {
    pub item_id: String,
    pub payload_json: Vec<u8>,
    pub fetched_at_unix_secs: i64,
}

/// Errors produced by [`CatalogCacheStore`] backends.
#[derive(Debug, Error)]
pub enum CatalogCacheError {
    #[error("catalog cache backend error: {0}")]
    Backend(String),
}

/// Storage-agnostic persistent catalog page cache port (implemented in
/// `veldmap-app` over `veldmap-storage::CatalogDiskCache`, keeping middle
/// crates free of horizontal dependencies).
///
/// Mirrors [`crate::TileBlobStore`]: passes raw UTF-8/JSON byte payloads and
/// primitive timestamp/TTL metadata so `veldmap-net` and `veldmap-storage`
/// remain cleanly decoupled.
pub trait CatalogCacheStore: Send + Sync {
    /// Load a non-expired cached page for `key` relative to `now_unix_secs`.
    fn get(
        &self,
        key: &str,
        now_unix_secs: i64,
    ) -> Result<Option<CatalogCacheEntry>, CatalogCacheError>;

    /// Load a cached page for `key` relative to `now_unix_secs`, returning
    /// expired rows with `is_stale = true` rather than deleting or hiding them
    /// (for stale-while-revalidate and Offline Mode).
    fn get_stale_ok(
        &self,
        key: &str,
        now_unix_secs: i64,
    ) -> Result<Option<CatalogCacheEntry>, CatalogCacheError> {
        self.get(key, now_unix_secs)
    }

    /// Persist `payload` under `key` with soft expiration
    /// `fetched_at_unix_secs + ttl_secs`, skipping the write when `cancel` is
    /// already cancelled.
    fn put(
        &self,
        key: &str,
        payload: &[u8],
        fetched_at_unix_secs: i64,
        ttl_secs: u64,
        cancel: &CancelToken,
    ) -> Result<(), CatalogCacheError>;

    /// Batch-load cached Tier-2 hydrated STAC item payloads for `collection`.
    fn get_hydrated_items(
        &self,
        _collection: &str,
        _item_ids: &[String],
    ) -> Result<Vec<CachedHydratedItem>, CatalogCacheError> {
        Ok(Vec::new())
    }

    /// Persist a batch of Tier-2 hydrated STAC item payloads for `collection`,
    /// skipping the write when `cancel` is already cancelled.
    fn put_hydrated_items(
        &self,
        _collection: &str,
        _items: &[CachedHydratedItem],
        _cancel: &CancelToken,
    ) -> Result<(), CatalogCacheError> {
        Ok(())
    }
}

/// Object-safe async catalog discovery and batch-hydration port consumed by
/// live catalog mosaics and future mission providers (e.g. CDSE).
pub trait CatalogProvider: Send + Sync {
    /// Stable provider identifier used in cache keys (e.g. `"earth-search-v1"`).
    fn provider_id(&self) -> &str;

    /// Target collection identifier (e.g. `"sentinel-2-l2a"`).
    fn collection(&self) -> &str;

    /// Discover Tier-1 lightweight acquisition ticks for one spatial `cell` and
    /// calendar `month`, coalesced via singleflight and backed by persistent
    /// cache storage when configured.
    ///
    /// When `allow_network` is `false` (e.g. `Pause / Metered`), warm in-memory
    /// and persistent `CatalogCacheStore` pages (including stale rows) are
    /// still served while cache misses return [`StacError::Offline`] without
    /// issuing live STAC HTTP.
    fn discover_month_ticks<'a>(
        &'a self,
        cell: CatalogCell,
        month: YearMonth,
        allow_network: bool,
        cancel: &'a CancelToken,
    ) -> CatalogBoxFuture<'a, Result<Arc<CatalogTickPage>, StacError>>;

    /// Discover Tier-1 acquisition ticks with explicit stale-while-revalidate
    /// control:
    /// - `revalidate == false`: return a cached page immediately even if
    ///   expired (`page.is_stale == true`) so UI mosaics render at once.
    /// - `revalidate == true`: bypass stale disk rows and refresh from the
    ///   network (only when `allow_network == true`).
    fn discover_month_ticks_swr<'a>(
        &'a self,
        cell: CatalogCell,
        month: YearMonth,
        allow_network: bool,
        _revalidate: bool,
        cancel: &'a CancelToken,
    ) -> CatalogBoxFuture<'a, Result<Arc<CatalogTickPage>, StacError>> {
        self.discover_month_ticks(cell, month, allow_network, cancel)
    }

    /// Hydrate full [`StacItem`] asset metadata for specific `item_ids` using
    /// persistent `stac_items` cache first and batched `/search` POST calls for
    /// cache misses.
    fn hydrate_items<'a>(
        &'a self,
        item_ids: &'a [String],
        cancel: &'a CancelToken,
    ) -> CatalogBoxFuture<'a, Result<Vec<StacItem>, StacError>>;

    /// Hydrate full [`StacItem`] asset metadata honoring `allow_network`: when
    /// `allow_network` is `false` (Offline / Metered), serves all cached
    /// `stac_items` regardless of soft TTL without issuing HTTP, returning
    /// [`StacError::Offline`] only when zero items hit cache.
    fn hydrate_items_with_policy<'a>(
        &'a self,
        item_ids: &'a [String],
        allow_network: bool,
        cancel: &'a CancelToken,
    ) -> CatalogBoxFuture<'a, Result<Vec<StacItem>, StacError>> {
        if !allow_network {
            return Box::pin(async { Err(StacError::Offline) });
        }
        self.hydrate_items(item_ids, cancel)
    }

    /// Clear any completed in-memory singleflight discovery pages (called when
    /// the user clears disk caches).
    fn clear_memory_cache(&self) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn year_month_calendar_math_handles_leap_years_and_unix_epoch() {
        let jan1970 = YearMonth::new(1970, 1).expect("1970-01");
        assert_eq!(jan1970.days_in_month(), 31);
        assert_eq!(jan1970.end_unix_secs(), 31 * 86_400 - 1);
        assert_eq!(
            jan1970.rfc3339_interval(),
            "1970-01-01T00:00:00Z/1970-01-31T23:59:59Z"
        );

        assert_eq!(
            YearMonth::new(2024, 2).expect("2024-02").days_in_month(),
            29
        );
        assert_eq!(
            YearMonth::new(2025, 2).expect("2025-02").days_in_month(),
            28
        );
        assert_eq!(
            YearMonth::new(2100, 2).expect("2100-02").days_in_month(),
            28
        );
        assert_eq!(
            YearMonth::new(2000, 2).expect("2000-02").days_in_month(),
            29
        );
        assert!(YearMonth::new(2025, 0).is_none());
        assert!(YearMonth::new(2025, 13).is_none());

        let dec2024 = YearMonth::new(2024, 12).expect("2024-12");
        let jan2025 = YearMonth::new(2025, 1).expect("2025-01");
        assert_eq!(dec2024.next_month(), Some(jan2025));
        assert_eq!(jan2025.prev_month(), Some(dec2024));
        assert_eq!(jan1970.prev_month(), None);

        let start = UtcDate::new(2024, 12, 25).expect("date");
        let end = UtcDate::new(2025, 2, 3).expect("date");
        assert_eq!(
            YearMonth::months_covering(start, end),
            vec![dec2024, jan2025, YearMonth::new(2025, 2).expect("2025-02"),]
        );
    }

    #[test]
    fn catalog_cell_normalizes_keys_and_bounds() {
        let g = CatalogCell::geo_1deg(46, 7).expect("valid geo cell");
        assert_eq!(g.geo_bbox(), Some([7.0, 46.0, 8.0, 47.0]));
        assert_eq!(g.cache_key_part(), "g1:+46:+007");
        assert!(CatalogCell::geo_1deg(90, 0).is_none());
        assert!(CatalogCell::geo_1deg(0, 180).is_none());

        let m = CatalogCell::mgrs_tile(" mgrs-32tls ").expect("valid mgrs");
        assert_eq!(m, CatalogCell::MgrsTile("32TLS".to_owned()));
        assert_eq!(m.cache_key_part(), "mgrs:32TLS");
        assert!(CatalogCell::mgrs_tile("  ").is_none());
        assert!(CatalogCell::mgrs_tile("32T LS").is_none());
    }
}
