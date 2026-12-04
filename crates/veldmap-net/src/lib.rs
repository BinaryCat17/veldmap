//! Asynchronous HTTP networking for VeldMap: shared [`NetContext`], live
//! basemap streaming ([`LiveTilePipeline`]), HTTP Range COG random-access
//! reading ([`HttpRangeSource`]), and zero-auth/custom-auth STAC search
//! ([`StacClient`]).
//!
//! Uses `reqwest` + `rustls` with the explicit `ring` cryptography provider
//! (zero OpenSSL or `aws-lc-sys` CMake/NASM build requirements), enforces
//! per-host concurrency and rate-limit cooldowns, supports immediate
//! `CancelToken` abort, stays decoupled from `veldmap-storage` via
//! [`TileBlobStore`], and stays decoupled from `veldmap-raster` codecs via
//! [`TileDecodeExecutor`].
//!
//! ## Internal Modules
//! - `basemap` — Live WMTS/XYZ/TMS URL templates and validation specs.
//! - `catalog` — Storage-agnostic `CatalogProvider` / `CatalogCacheStore` ports
//!   and two-tier Earth Search discovery.
//! - `context` — Shared `NetContext` owning the `tokio` runtime, split HTTP
//!   clients, host limiters, `RangeBlockPool`, and `PrefetchBudget`.
//! - `fetcher` — Two-stage disk/HTTP live basemap scheduler and worker pool.
//! - `geocode` — Strictly opt-in Enter-only Nominatim `format=jsonv2` online
//!   geocoder with `1 req/s` pacing and `CatalogCacheStore` persistence.
//! - `http` — Custom header validation and redirect/transport safety policies.
//! - `limiter` — Per-host concurrency permits and rate-limit cooldown tracking.
//! - `range` — 1-RTT HTTP Range `ByteSource`, 64 KiB O(1) LRU block pool /
//!   pinned-prefetch budget tracker, and singleflight coalesced prefetching.
//! - `redact` — Credential, userinfo, and query-string display redaction.
//! - `singleflight` — Generic async singleflight and variable-TTL coalescing
//!   cache.
//! - `stac` — STAC search/pagination client, auth modes, and singleflight item
//!   refresh cache.
//! - `url` — URL authority, origin comparison, canonicalization, and presigned
//!   query detection.

#![forbid(unsafe_code)]

use thiserror::Error;

mod basemap;
mod catalog;
mod context;
mod fetcher;
mod geocode;
mod http;
mod limiter;
mod range;
mod redact;
mod singleflight;
mod stac;
mod url;

pub use basemap::{
    CUSTOM_MAX_LEVEL_MAX, CUSTOM_MAX_LEVEL_MIN, CustomBasemapConfig, LiveBasemapSpec,
    is_valid_gibs_date, same_xyz_template_origin, sanitize_xyz_url_template_for_persistence,
    validate_custom_url_template,
};
pub use catalog::{
    CachedHydratedItem, CatalogBoxFuture, CatalogCacheEntry, CatalogCacheError, CatalogCacheStore,
    CatalogCell, CatalogPageKey, CatalogProvider, CatalogTickItem, CatalogTickPage,
    DEFAULT_ACTIVE_WINDOW_DAYS, DEFAULT_ACTIVE_WINDOW_TTL_SECS, DEFAULT_HISTORICAL_TTL_SECS,
    DEFAULT_STAC_DISCOVERY_PERMITS, DEFAULT_STAC_ITEM_SOFT_TTL_SECS, EarthSearchCatalogConfig,
    EarthSearchCatalogProvider, TIER1_EXCLUDED_FIELDS, TIER1_INCLUDED_FIELDS,
    TIER2_EXCLUDED_FIELDS, TIER2_INCLUDED_FIELDS, YearMonth,
};
pub use context::{NetConfig, NetContext};
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
pub use fetcher::{
    BlobLease, BlobStoreError, DecodeCompletion, DecodeFailure, DecodeRequest, FetcherConfig,
    LiveTilePipeline, NetworkStatus, TileBlobStore, TileDecodeExecutor,
};
pub use geocode::{
    DEFAULT_GEOCODE_CACHE_TTL_SECS, DEFAULT_GEOCODE_LIMIT, DEFAULT_GEOCODE_MIN_INTERVAL,
    DEFAULT_NOMINATIM_BASE_URL, GEOCODE_CACHE_KEY_PREFIX, GeocodeConfig, GeocodeError,
    GeocodeResult, GeocoderClient, MAX_GEOCODE_LIMIT, geocode_cache_key, is_valid_user_agent,
    parse_nominatim_jsonv2,
};
pub use http::is_valid_custom_header_name;
pub use range::{
    CachedHeadByteSource, CogHeaderCache, CogHeaderCacheEntry, CogHeaderCacheError,
    HttpRangeConfig, HttpRangeSource, PrefetchPin, RANGE_BLOCK_SIZE, RangeOpenError,
};
pub use redact::sanitize_url_for_display;
pub use singleflight::{DEFAULT_SINGLEFLIGHT_MAX_ENTRIES, FlightError, SingleflightTtlCache};
pub use stac::{
    MAX_STAC_PAGINATED_ITEMS, StacAsset, StacAuth, StacCatalogConfig, StacClient, StacError,
    StacItem, StacItemFlightCache, StacNextLink, StacNextMethod, StacRasterBandMeta,
    StacSearchQuery, StacSearchResult, StacSortBy,
};
pub use url::{
    is_https_downgrade, is_valid_http_endpoint, same_http_origin, sanitize_url_for_persistence,
    url_has_presigned_query, url_has_userinfo,
};

/// Errors produced by live basemap configuration and HTTP streaming pipeline
/// setup.
#[derive(Debug, Error)]
pub enum NetError {
    #[error("invalid custom tile URL template: {0}")]
    InvalidUrlTemplate(String),
    #[error("invalid UTC date '{0}' (expected YYYY-MM-DD)")]
    InvalidDate(String),
    #[error("failed to initialize HTTP client: {0}")]
    HttpClient(String),
    #[error("failed to initialize tokio runtime: {0}")]
    Runtime(#[from] std::io::Error),
}
