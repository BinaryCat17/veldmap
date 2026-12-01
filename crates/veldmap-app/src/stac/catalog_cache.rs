//! Thin adapter bridging `veldmap-storage`'s standalone [`CatalogDiskCache`]
//! (`catalog.sqlite3`) into `veldmap-net`'s storage-agnostic
//! [`CatalogCacheStore`] port, keeping middle crates free of horizontal
//! dependencies (mirroring `basemap/adapters.rs::SqliteBlobStore`).

use std::sync::Arc;

use veldmap_core::sync::CancelToken;
use veldmap_net::{CatalogCacheEntry, CatalogCacheError, CatalogCacheStore};
use veldmap_storage::{CatalogDiskCache, StorageError};

/// Adapter bridging `veldmap-storage`'s [`CatalogDiskCache`] into
/// `veldmap-net`'s [`CatalogCacheStore`] trait.
pub(crate) struct SqliteCatalogCacheStore(Arc<CatalogDiskCache>);

impl SqliteCatalogCacheStore {
    pub(crate) fn new(cache: Arc<CatalogDiskCache>) -> Self {
        Self(cache)
    }

    fn map_err(err: StorageError) -> CatalogCacheError {
        CatalogCacheError::Backend(err.to_string())
    }
}

impl CatalogCacheStore for SqliteCatalogCacheStore {
    fn get(
        &self,
        key: &str,
        now_unix_secs: i64,
    ) -> Result<Option<CatalogCacheEntry>, CatalogCacheError> {
        let Some(entry) = self.0.get(key, now_unix_secs).map_err(Self::map_err)? else {
            return Ok(None);
        };
        Ok(Some(CatalogCacheEntry {
            payload: entry.payload,
            fetched_at_unix_secs: entry.fetched_at_unix_secs,
            ttl_secs: entry.ttl_secs,
        }))
    }

    fn put(
        &self,
        key: &str,
        payload: &[u8],
        fetched_at_unix_secs: i64,
        ttl_secs: u64,
        cancel: &CancelToken,
    ) -> Result<(), CatalogCacheError> {
        self.0
            .put_if_uncancelled(key, payload, fetched_at_unix_secs, ttl_secs, cancel)
            .map_err(Self::map_err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::atomic::{AtomicUsize, Ordering};
    use veldmap_net::test_support::{MockHttpResponse, MockHttpServer};
    use veldmap_net::{
        CatalogCell, EarthSearchCatalogConfig, EarthSearchCatalogProvider, NetConfig, NetContext,
        StacAuth, StacCatalogConfig, StacClient, YearMonth,
    };
    use veldmap_storage::DEFAULT_CATALOG_CACHE_MAX_BYTES;

    #[test]
    fn sqlite_catalog_cache_store_bridges_earth_search_provider_end_to_end() {
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);
        let server = MockHttpServer::start_sync(move |_req, _stop| {
            hits_srv.fetch_add(1, Ordering::SeqCst);
            let body = br#"{"type":"FeatureCollection","features":[{"type":"Feature","id":"S2A_BRIDGE_1","collection":"sentinel-2-l2a","bbox":[7.0,46.0,8.0,47.0],"properties":{"datetime":"2025-07-12T10:20:31Z","eo:cloud_cover":1.5,"grid:code":"MGRS-32TLS"}}]}"#;
            let mut resp = MockHttpResponse::status(200, "OK", body.to_vec());
            resp.headers
                .push(("Content-Type".to_owned(), "application/geo+json".to_owned()));
            Some(resp)
        });

        let disk = Arc::new(
            CatalogDiskCache::open_in_memory(DEFAULT_CATALOG_CACHE_MAX_BYTES).expect("mem db"),
        );
        let store: Arc<dyn CatalogCacheStore> = Arc::new(SqliteCatalogCacheStore::new(disk));
        let net = Arc::new(NetContext::new(NetConfig::default()).expect("net"));
        let provider = EarthSearchCatalogProvider::new(
            Some(StacClient::new(Arc::clone(&net))),
            EarthSearchCatalogConfig {
                catalog: StacCatalogConfig {
                    endpoint: format!("http://{}/v1", server.addr()),
                    collection: "sentinel-2-l2a".to_owned(),
                    auth: StacAuth::None,
                },
                ..EarthSearchCatalogConfig::default()
            },
            Some(store),
        );

        let cell = CatalogCell::geo_1deg(46, 7).expect("cell");
        let july = YearMonth::new(2025, 7).expect("2025-07");
        let now = july.end_unix_secs() + 20 * 86_400;
        let cancel = CancelToken::new();

        let first = net
            .handle()
            .block_on(provider.discover_month_ticks_at(cell.clone(), july, now, true, &cancel))
            .expect("first fetch");
        assert_eq!(first.items.len(), 1);
        assert_eq!(first.items[0].id, "S2A_BRIDGE_1");
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // Drop memory cache; second call must hit SQLite via SqliteCatalogCacheStore
        // with zero additional HTTP requests.
        provider.clear_memory_cache();
        let second = net
            .handle()
            .block_on(provider.discover_month_ticks_at(cell, july, now + 60, false, &cancel))
            .expect("sqlite hit");
        assert_eq!(second.items.len(), 1);
        assert_eq!(second.items[0].id, "S2A_BRIDGE_1");
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }
}
