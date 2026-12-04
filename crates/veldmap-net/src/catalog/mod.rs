//! Storage-agnostic spatial-temporal catalog discovery (`CatalogProvider`),
//! persistent page caching (`CatalogCacheStore`), and two-tier AWS Earth Search
//! v1 discovery (`EarthSearchCatalogProvider`).

mod codec;
mod earth_search;
mod types;

pub use self::earth_search::{
    DEFAULT_ACTIVE_WINDOW_DAYS, DEFAULT_ACTIVE_WINDOW_TTL_SECS, DEFAULT_HISTORICAL_TTL_SECS,
    DEFAULT_STAC_DISCOVERY_PERMITS, DEFAULT_STAC_ITEM_SOFT_TTL_SECS, EarthSearchCatalogConfig,
    EarthSearchCatalogProvider, TIER1_EXCLUDED_FIELDS, TIER1_INCLUDED_FIELDS,
    TIER2_EXCLUDED_FIELDS, TIER2_INCLUDED_FIELDS,
};
pub use self::types::{
    CachedHydratedItem, CatalogBoxFuture, CatalogCacheEntry, CatalogCacheError, CatalogCacheStore,
    CatalogCell, CatalogPageKey, CatalogProvider, CatalogTickItem, CatalogTickPage, YearMonth,
};
