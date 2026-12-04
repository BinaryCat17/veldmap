//! Thin adapter bridging `veldmap-storage`'s standalone [`CatalogDiskCache`]
//! (`catalog.sqlite3`) into `veldmap-net`'s storage-agnostic
//! [`CatalogCacheStore`] and [`CogHeaderCache`] ports, keeping middle crates
//! free of horizontal dependencies (mirroring `basemap/adapters.rs::SqliteBlobStore`).

use std::sync::Arc;

use veldmap_core::sync::CancelToken;
use veldmap_net::{
    CachedHydratedItem, CatalogCacheEntry, CatalogCacheError, CatalogCacheStore, CogHeaderCache,
    CogHeaderCacheEntry, CogHeaderCacheError,
};
use veldmap_storage::{CachedCogHeader, CatalogDiskCache, StorageError};

/// Adapter bridging `veldmap-storage`'s [`CatalogDiskCache`] into
/// `veldmap-net`'s [`CatalogCacheStore`] and [`CogHeaderCache`] traits.
pub(crate) struct SqliteCatalogCacheStore(Arc<CatalogDiskCache>);

impl SqliteCatalogCacheStore {
    pub(crate) fn new(cache: Arc<CatalogDiskCache>) -> Self {
        Self(cache)
    }

    fn map_catalog_err(err: StorageError) -> CatalogCacheError {
        CatalogCacheError::Backend(err.to_string())
    }

    fn map_cog_err(err: StorageError) -> CogHeaderCacheError {
        CogHeaderCacheError::Backend(err.to_string())
    }
}

impl CatalogCacheStore for SqliteCatalogCacheStore {
    fn get(
        &self,
        key: &str,
        now_unix_secs: i64,
    ) -> Result<Option<CatalogCacheEntry>, CatalogCacheError> {
        let Some(entry) = self.get_stale_ok(key, now_unix_secs)? else {
            return Ok(None);
        };
        if entry.is_stale {
            return Ok(None);
        }
        Ok(Some(entry))
    }

    fn get_stale_ok(
        &self,
        key: &str,
        now_unix_secs: i64,
    ) -> Result<Option<CatalogCacheEntry>, CatalogCacheError> {
        let Some(entry) = self
            .0
            .get(key, now_unix_secs)
            .map_err(Self::map_catalog_err)?
        else {
            return Ok(None);
        };
        Ok(Some(CatalogCacheEntry {
            payload: entry.payload,
            fetched_at_unix_secs: entry.fetched_at_unix_secs,
            ttl_secs: entry.ttl_secs,
            is_stale: entry.is_stale,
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
            .map_err(Self::map_catalog_err)
    }

    fn get_hydrated_items(
        &self,
        collection: &str,
        item_ids: &[String],
    ) -> Result<Vec<CachedHydratedItem>, CatalogCacheError> {
        let rows = self
            .0
            .get_stac_items(collection, item_ids)
            .map_err(Self::map_catalog_err)?;
        Ok(rows
            .into_iter()
            .map(|r| CachedHydratedItem {
                item_id: r.item_id,
                payload_json: r.payload_json,
                fetched_at_unix_secs: r.fetched_at_unix_secs,
            })
            .collect())
    }

    fn put_hydrated_items(
        &self,
        collection: &str,
        items: &[CachedHydratedItem],
        cancel: &CancelToken,
    ) -> Result<(), CatalogCacheError> {
        let refs: Vec<(&str, &[u8], i64)> = items
            .iter()
            .map(|i| {
                (
                    i.item_id.as_str(),
                    i.payload_json.as_slice(),
                    i.fetched_at_unix_secs,
                )
            })
            .collect();
        self.0
            .put_stac_items_if_uncancelled(collection, &refs, cancel)
            .map_err(Self::map_catalog_err)
    }
}

impl CogHeaderCache for SqliteCatalogCacheStore {
    fn get(&self, canonical_url: &str) -> Result<Option<CogHeaderCacheEntry>, CogHeaderCacheError> {
        let Some(row) = self
            .0
            .get_cog_header(canonical_url)
            .map_err(Self::map_cog_err)?
        else {
            return Ok(None);
        };
        Ok(Some(CogHeaderCacheEntry {
            canonical_url: row.canonical_url,
            content_length: row.content_length,
            strong_etag: row.strong_etag,
            fingerprint_hex: row.fingerprint_hex,
            head_probe_bytes: row.head_probe_bytes,
            fetched_at_unix_secs: row.fetched_at_unix_secs,
        }))
    }

    fn put(
        &self,
        entry: &CogHeaderCacheEntry,
        cancel: &CancelToken,
    ) -> Result<(), CogHeaderCacheError> {
        let storage_row = CachedCogHeader {
            canonical_url: entry.canonical_url.clone(),
            content_length: entry.content_length,
            strong_etag: entry.strong_etag.clone(),
            fingerprint_hex: entry.fingerprint_hex.clone(),
            head_probe_bytes: entry.head_probe_bytes.clone(),
            fetched_at_unix_secs: entry.fetched_at_unix_secs,
        };
        self.0
            .put_cog_header_if_uncancelled(&storage_row, cancel)
            .map_err(Self::map_cog_err)
    }

    fn invalidate(&self, canonical_url: &str) -> Result<(), CogHeaderCacheError> {
        let _ = self
            .0
            .delete_cog_header(canonical_url)
            .map_err(Self::map_cog_err)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::atomic::{AtomicUsize, Ordering};
    use veldmap_core::budget::MemoryBudget;
    use veldmap_net::test_support::{MockHttpResponse, MockHttpServer, serve_byte_range};
    use veldmap_net::{
        CatalogCell, CatalogProvider, EarthSearchCatalogConfig, EarthSearchCatalogProvider,
        HttpRangeConfig, HttpRangeSource, NetConfig, NetContext, StacAuth, StacCatalogConfig,
        StacClient, YearMonth,
    };
    use veldmap_raster::test_support::build_tiled_f32_epsg4326_point_cog_bytes;
    use veldmap_raster::{OpenRasterOptions, open_raster_with_options};
    use veldmap_storage::DEFAULT_CATALOG_CACHE_MAX_BYTES;
    use veldmap_storage::test_support::TestTempDir;

    #[test]
    fn sqlite_catalog_cache_store_bridges_earth_search_provider_end_to_end() {
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);
        let server = MockHttpServer::start_sync(move |req, _stop| {
            hits_srv.fetch_add(1, Ordering::SeqCst);
            let body = if req.body_string().contains("\"ids\"") {
                br#"{"type":"FeatureCollection","features":[{"type":"Feature","id":"S2A_BRIDGE_1","collection":"sentinel-2-l2a","bbox":[7.0,46.0,8.0,47.0],"properties":{"datetime":"2025-07-12T10:20:31Z","eo:cloud_cover":1.5,"grid:code":"MGRS-32TLS"},"assets":{"red":{"href":"https://sentinel-cogs.example/S2A_BRIDGE_1/B04.tif","type":"image/tiff; application=geotiff; profile=cloud-optimized","roles":["data"]}}}]}"#.to_vec()
            } else {
                br#"{"type":"FeatureCollection","features":[{"type":"Feature","id":"S2A_BRIDGE_1","collection":"sentinel-2-l2a","bbox":[7.0,46.0,8.0,47.0],"properties":{"datetime":"2025-07-12T10:20:31Z","eo:cloud_cover":1.5,"grid:code":"MGRS-32TLS"}}]}"#.to_vec()
            };
            let mut resp = MockHttpResponse::status(200, "OK", body);
            resp.headers
                .push(("Content-Type".to_owned(), "application/geo+json".to_owned()));
            Some(resp)
        });

        let disk = Arc::new(
            CatalogDiskCache::open_in_memory(DEFAULT_CATALOG_CACHE_MAX_BYTES).expect("mem db"),
        );
        let store: Arc<dyn CatalogCacheStore> =
            Arc::new(SqliteCatalogCacheStore::new(Arc::clone(&disk)));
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
        // with zero additional HTTP requests (even past TTL via stale-while-revalidate!).
        provider.clear_memory_cache();
        let second = net
            .handle()
            .block_on(provider.discover_month_ticks_at(cell, july, now + 60, false, &cancel))
            .expect("sqlite hit");
        assert_eq!(second.items.len(), 1);
        assert_eq!(second.items[0].id, "S2A_BRIDGE_1");
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // Tier-2 hydration populates `stac_items` on cold call, then serves
        // 100% offline with ZERO HTTP requests on warm call!
        let hydrated_cold = net
            .handle()
            .block_on(provider.hydrate_items(&["S2A_BRIDGE_1".to_owned()], &cancel))
            .expect("cold hydrate");
        assert_eq!(hydrated_cold.len(), 1);
        assert!(hydrated_cold[0].find_band_asset(&["red"]).is_some());
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        assert_eq!(disk.stats().expect("stats").stac_item_count, 1);

        net.set_offline(true);
        let hydrated_offline = net
            .handle()
            .block_on(provider.hydrate_items_with_policy(
                &["S2A_BRIDGE_1".to_owned()],
                false,
                &cancel,
            ))
            .expect("offline hydrate from stac_items");
        assert_eq!(hydrated_offline, hydrated_cold);
        assert_eq!(hits.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn sqlite_cog_header_cache_parses_geotiff_ifds_offline_with_zero_http_and_invalidates_on_412() {
        let dir = TestTempDir::new("sqlite-cog-header-ifd");
        let db_path = dir.path().join("catalog.sqlite3");
        // Build a synthetic COG whose IFD + GeoKeys sit inside the default 256 KiB
        // head probe while trailing payload bytes extend past 256 KiB so Step 3
        // triggers a genuine Range request with `If-Match` past the cached head.
        let mut raw_tif = build_tiled_f32_epsg4326_point_cog_bytes(47, 10, 64, 32, |lat, lon| {
            ((lat - 47.0) * 100.0 + (lon - 10.0) * 10.0) as f32
        })
        .expect("build synthetic tiled COG");
        assert!(
            raw_tif.len() < 256 * 1024,
            "base synthetic TIFF IFD must fit within the default 256 KiB head probe"
        );
        raw_tif.resize(320 * 1024, 0xA5);
        let tif_bytes = Arc::new(raw_tif);
        let etag = Arc::new(std::sync::Mutex::new("\"cog-sqlite-v1\"".to_owned()));
        let hits = Arc::new(AtomicUsize::new(0));

        let bytes_srv = Arc::clone(&tif_bytes);
        let etag_srv = Arc::clone(&etag);
        let hits_srv = Arc::clone(&hits);
        let server = MockHttpServer::start_sync(move |req, _stop| {
            hits_srv.fetch_add(1, Ordering::SeqCst);
            let cur_etag = etag_srv.lock().expect("lock").clone();
            if let Some(if_match) = req.header("if-match")
                && if_match != cur_etag
            {
                return Some(MockHttpResponse::status(
                    412,
                    "Precondition Failed",
                    Vec::new(),
                ));
            }
            Some(serve_byte_range(
                &bytes_srv,
                req.header("range"),
                Some(&cur_etag),
            ))
        });

        let disk = Arc::new(
            CatalogDiskCache::open(&db_path, DEFAULT_CATALOG_CACHE_MAX_BYTES).expect("open db"),
        );
        let adapter = Arc::new(SqliteCatalogCacheStore::new(Arc::clone(&disk)));
        let budget = MemoryBudget::default();
        let net = Arc::new(NetContext::new(NetConfig::from_budget(&budget)).expect("net"));
        net.set_cog_header_cache(Some(Arc::clone(&adapter) as Arc<dyn CogHeaderCache>));
        let cancel = CancelToken::new();
        let url = server.url("/scene/B04.tif");

        // 1. Cold open probes the default 256 KiB head over HTTP and persists
        //    the zstd-compressed `cog_headers` row.
        let cold_src =
            HttpRangeSource::open(Arc::clone(&net), &url, HttpRangeConfig::default(), &cancel)
                .expect("cold range open");
        let fp_cold = cold_src.fingerprint();
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(disk.stats().expect("stats").cog_header_count, 1);

        // 2. Flip OFFLINE and open fresh HttpRangeSource + parse GeoTIFF IFDs
        //    via SinglePassIfdReader (`open_raster_with_options`) with ZERO HTTP!
        net.set_offline(true);
        let warm_offline = HttpRangeSource::open(
            Arc::clone(&net),
            &url,
            HttpRangeConfig {
                allow_network: false,
                ..HttpRangeConfig::default()
            },
            &cancel,
        )
        .expect("warm offline open from cog_headers");
        assert_eq!(warm_offline.fingerprint(), fp_cold);
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        let opened = open_raster_with_options(
            Arc::new(warm_offline.clone()),
            warm_offline.fingerprint(),
            OpenRasterOptions::default(),
            &budget,
            &cancel,
        )
        .expect(
            "SinglePassIfdReader must parse GeoTIFF IFDs strictly from cached head probe offline",
        );
        assert_eq!(opened.source.description().width, 64);
        assert_eq!(opened.source.description().height, 64);
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "offline COG open + IFD parse must perform ZERO HTTP requests"
        );
        warm_offline.release_head_pin();

        // 3. Back online with rotated ETag: a range read past the cached head
        //    receives 412 and invalidates the SQLite `cog_headers` row!
        net.set_offline(false);
        *etag.lock().expect("lock") = "\"cog-sqlite-v2\"".to_owned();
        let mut tail = [0u8; 32];
        let err = veldmap_core::io::ByteSource::read_exact_at(
            &warm_offline,
            tif_bytes.len().saturating_sub(32) as u64,
            &mut tail,
            &cancel,
        )
        .expect_err("ETag mismatch must fail with 412");
        assert!(err.to_string().contains("412"), "got {err}");
        assert_eq!(
            disk.stats().expect("stats after 412").cog_header_count,
            0,
            "412 must delete stale cog_headers row from catalog.sqlite3"
        );

        net.shutdown();
    }
}
