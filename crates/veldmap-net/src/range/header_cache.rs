//! Storage-agnostic port trait ([`CogHeaderCache`]) for persisting remote COG
//! head probes (`cog_headers` in `catalog.sqlite3`), enabling zero-RTT warm
//! restarts and offline GeoTIFF IFD parsing while keeping `veldmap-net` and
//! `veldmap-storage` free of horizontal dependencies.

use thiserror::Error;
use veldmap_core::sync::CancelToken;

/// Cached remote COG head probe record keyed by sanitized `canonical_url`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CogHeaderCacheEntry {
    pub canonical_url: String,
    pub content_length: u64,
    pub strong_etag: String,
    pub fingerprint_hex: String,
    pub head_probe_bytes: Vec<u8>,
    pub fetched_at_unix_secs: i64,
}

/// Errors produced by [`CogHeaderCache`] backends.
#[derive(Debug, Error)]
pub enum CogHeaderCacheError {
    #[error("COG header cache backend error: {0}")]
    Backend(String),
}

/// Persistent remote COG head-probe cache port (implemented in `veldmap-app`
/// over `veldmap-storage::CatalogDiskCache`, keeping middle crates decoupled).
pub trait CogHeaderCache: Send + Sync {
    /// Look up a cached head probe for `canonical_url`.
    fn get(&self, canonical_url: &str) -> Result<Option<CogHeaderCacheEntry>, CogHeaderCacheError>;

    /// Persist a validated strong-ETag head probe, skipping the write when
    /// `cancel` is already cancelled.
    fn put(
        &self,
        entry: &CogHeaderCacheEntry,
        cancel: &CancelToken,
    ) -> Result<(), CogHeaderCacheError>;

    /// Invalidate any cached head probe for `canonical_url` (e.g. on HTTP
    /// `412 Precondition Failed`, `404 Not Found`, or corrupt header parsing).
    fn invalidate(&self, canonical_url: &str) -> Result<(), CogHeaderCacheError>;
}
