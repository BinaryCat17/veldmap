//! Async singleflight and short-TTL coalescing cache for
//! [`StacClient::fetch_item_async`].

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use veldmap_core::sync::CancelToken;

use crate::singleflight::{FlightError, SingleflightTtlCache};

use super::client::StacClient;
use super::types::{StacAuth, StacError, StacItem};

/// Bounded maximum entries retained in [`StacItemFlightCache`] per epoch.
const MAX_ITEM_FLIGHT_CACHE_ENTRIES: usize = 64;

/// Default TTL for cached successful [`StacItem`] refreshes (`60 s`) so
/// concurrent bands of a restored recipe or timeline epoch coalesce without
/// replaying stale presigned asset URLs on long-lived sessions.
const DEFAULT_ITEM_FLIGHT_TTL: Duration = Duration::from_secs(60);

type ItemFlightKey = (u64, String, [u8; 32]);

/// Async singleflight & short-TTL coalescing cache for [`StacClient::fetch_item_async`].
///
/// Thin epoch-pruning wrapper over [`SingleflightTtlCache`] deduplicating
/// concurrent `401`/`403` `stac_item_href` refreshes across bands of a restored
/// `BandMath` recipe or timeline epoch keyed by
/// `(scope_epoch, item_href, auth_fingerprint)`.
#[derive(Clone)]
pub struct StacItemFlightCache {
    cache: SingleflightTtlCache<ItemFlightKey, StacItem, StacError>,
    last_epoch: Arc<AtomicU64>,
    ttl: Duration,
}

impl Default for StacItemFlightCache {
    fn default() -> Self {
        Self::new()
    }
}

impl StacItemFlightCache {
    pub fn new() -> Self {
        Self {
            cache: SingleflightTtlCache::with_config(MAX_ITEM_FLIGHT_CACHE_ENTRIES),
            last_epoch: Arc::new(AtomicU64::new(0)),
            ttl: DEFAULT_ITEM_FLIGHT_TTL,
        }
    }

    /// Construct a cache with a custom success-entry TTL.
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_ttl(ttl: Duration) -> Self {
        Self {
            cache: SingleflightTtlCache::with_config(MAX_ITEM_FLIGHT_CACHE_ENTRIES),
            last_epoch: Arc::new(AtomicU64::new(0)),
            ttl,
        }
    }

    fn advance_epoch(&self, scope_epoch: u64) {
        let prev = self.last_epoch.fetch_max(scope_epoch, Ordering::AcqRel);
        if scope_epoch > prev {
            self.cache.prune_completed(|(ep, _, _)| *ep >= scope_epoch);
        }
    }

    /// Fetch `item_href` coalesced across concurrent callers sharing the same
    /// `(scope_epoch, item_href, auth)` triple, serving recent `Ok` results
    /// within the cache TTL while never poisoning subsequent retries on error.
    pub async fn fetch_item_coalesced_async(
        &self,
        client: &StacClient,
        scope_epoch: u64,
        item_href: &str,
        auth: &StacAuth,
        cancel: &CancelToken,
    ) -> Result<Arc<StacItem>, Arc<StacError>> {
        if cancel.is_cancelled() {
            return Err(Arc::new(StacError::Cancelled));
        }
        self.advance_epoch(scope_epoch);
        let key: ItemFlightKey = (scope_epoch, item_href.to_owned(), auth.auth_fingerprint());
        match self
            .cache
            .get_or_fetch(key, self.ttl, cancel, || async move {
                match client.fetch_item_async(item_href, auth, cancel).await {
                    Ok(item) => Ok(item),
                    Err(err) if err.is_cancelled() => Err(FlightError::Cancelled),
                    Err(err) => Err(FlightError::inner(err)),
                }
            })
            .await
        {
            Ok(item) => Ok(item),
            Err(FlightError::Cancelled) => Err(Arc::new(StacError::Cancelled)),
            Err(FlightError::Inner(err)) => Err(err),
        }
    }
}
