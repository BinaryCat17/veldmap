//! Mock HTTP integration tests for [`EarthSearchCatalogProvider`] two-tier
//! discovery, singleflight coalescing, variable historical/active TTL caching,
//! offline disk-cache fallback, MGRS `grid:code` queries, pagination, batched
//! `ids` hydration, and dedicated STAC discovery concurrency permits.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;
use veldmap_core::sync::CancelToken;
use veldmap_net::test_support::{MockHttpServer, write_http_response};
use veldmap_net::{
    CatalogCacheStore, CatalogCell, CatalogPageKey, CatalogProvider,
    DEFAULT_ACTIVE_WINDOW_TTL_SECS, DEFAULT_HISTORICAL_TTL_SECS, EarthSearchCatalogConfig,
    EarthSearchCatalogProvider, NetConfig, NetContext, StacAuth, StacCatalogConfig, StacClient,
    StacError, TIER1_EXCLUDED_FIELDS, TIER1_INCLUDED_FIELDS, TIER2_EXCLUDED_FIELDS,
    TIER2_INCLUDED_FIELDS, YearMonth,
};

use crate::common::InMemoryCatalogStore;

fn tier1_feature_collection(id: &str, datetime: &str, cloud: f64) -> String {
    serde_json::json!({
        "type": "FeatureCollection",
        "features": [{
            "type": "Feature",
            "id": id,
            "collection": "sentinel-2-l2a",
            "bbox": [7.0, 46.0, 8.0, 47.0],
            "properties": {
                "datetime": datetime,
                "eo:cloud_cover": cloud,
                "platform": "sentinel-2a",
                "grid:code": "MGRS-32TLS"
            }
        }]
    })
    .to_string()
}

fn tier2_hydrated_collection(ids: &[String], next_url: Option<&str>) -> String {
    let features: Vec<Value> = ids
        .iter()
        .map(|id| {
            serde_json::json!({
                "type": "Feature",
                "id": id,
                "collection": "sentinel-2-l2a",
                "bbox": [7.0, 46.0, 8.0, 47.0],
                "properties": {
                    "datetime": "2025-07-12T10:20:31Z",
                    "eo:cloud_cover": 5.0,
                    "grid:code": "MGRS-32TLS"
                },
                "assets": {
                    "red": {
                        "href": format!("https://sentinel-cogs.example/{id}/B04.tif"),
                        "type": "image/tiff; application=geotiff; profile=cloud-optimized",
                        "roles": ["data"],
                        "raster:bands": [{ "scale": 0.0001, "offset": -0.1, "nodata": 0 }]
                    },
                    "nir": {
                        "href": format!("https://sentinel-cogs.example/{id}/B08.tif"),
                        "type": "image/tiff; application=geotiff; profile=cloud-optimized",
                        "roles": ["data"],
                        "raster:bands": [{ "scale": 0.0001, "offset": -0.1, "nodata": 0 }]
                    }
                }
            })
        })
        .collect();
    let mut root = serde_json::json!({
        "type": "FeatureCollection",
        "features": features
    });
    if let Some(href) = next_url {
        root["links"] = serde_json::json!([{ "rel": "next", "href": href, "method": "GET" }]);
    }
    root.to_string()
}

#[test]
fn tier1_discovery_sends_fields_exclude_caches_with_variable_ttl_and_serves_offline() {
    let bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let bodies_srv = Arc::clone(&bodies);
    let server = MockHttpServer::start(move |req, mut stream, _stop| {
        let bodies = Arc::clone(&bodies_srv);
        async move {
            let parsed: Value = serde_json::from_str(&req.body_string()).expect("valid json");
            bodies.lock().expect("lock").push(parsed);
            let resp =
                tier1_feature_collection("S2A_32TLS_20250712_0_L2A", "2025-07-12T10:20:31Z", 3.2);
            write_http_response(
                &mut stream,
                200,
                "OK",
                "Content-Type: application/geo+json\r\n",
                resp.as_bytes(),
            )
            .await;
        }
    });

    let net = Arc::new(NetContext::new(NetConfig::default()).expect("net"));
    let store = Arc::new(InMemoryCatalogStore::default());
    let cfg = EarthSearchCatalogConfig {
        catalog: StacCatalogConfig {
            endpoint: format!("http://{}/v1", server.addr()),
            collection: "sentinel-2-l2a".to_owned(),
            auth: StacAuth::None,
        },
        ..EarthSearchCatalogConfig::default()
    };
    let provider = EarthSearchCatalogProvider::new(
        Some(StacClient::new(Arc::clone(&net))),
        cfg.clone(),
        Some(Arc::clone(&store) as Arc<dyn CatalogCacheStore>),
    );

    let cell = CatalogCell::geo_1deg(46, 7).expect("cell");
    let july = YearMonth::new(2025, 7).expect("2025-07");
    let historical_now = july.end_unix_secs() + 20 * 86_400;
    let cancel = CancelToken::new();

    let page = net
        .handle()
        .block_on(provider.discover_month_ticks_at(
            cell.clone(),
            july,
            historical_now,
            true,
            &cancel,
        ))
        .expect("tier1 historical");
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].id, "S2A_32TLS_20250712_0_L2A");
    assert_eq!(page.items[0].cloud_cover, Some(3.2));
    assert_eq!(store.puts(), 1);

    let recorded = bodies.lock().expect("lock").clone();
    assert_eq!(recorded.len(), 1);
    let included = recorded[0]["fields"]["include"]
        .as_array()
        .expect("fields.include array");
    let included_strs: Vec<&str> = included.iter().filter_map(Value::as_str).collect();
    assert_eq!(included_strs, TIER1_INCLUDED_FIELDS);
    let excluded = recorded[0]["fields"]["exclude"]
        .as_array()
        .expect("fields.exclude array");
    let excluded_strs: Vec<&str> = excluded.iter().filter_map(Value::as_str).collect();
    assert_eq!(excluded_strs, TIER1_EXCLUDED_FIELDS);
    assert_eq!(
        recorded[0]["bbox"],
        serde_json::json!([7.0, 46.0, 8.0, 47.0])
    );

    let cache_key = CatalogPageKey {
        provider_id: cfg.provider_id.clone(),
        collection: cfg.catalog.collection.clone(),
        cell: cell.clone(),
        month: july,
    }
    .cache_key();
    let stored = store.get_raw(&cache_key).expect("stored entry");
    assert_eq!(stored.ttl_secs, DEFAULT_HISTORICAL_TTL_SECS);

    let aug = YearMonth::new(2025, 8).expect("2025-08");
    let active_now = aug.end_unix_secs() - 3 * 86_400;
    let _ = net
        .handle()
        .block_on(provider.discover_month_ticks_at(cell.clone(), aug, active_now, true, &cancel))
        .expect("tier1 active");
    let aug_key = CatalogPageKey {
        provider_id: cfg.provider_id.clone(),
        collection: cfg.catalog.collection.clone(),
        cell: cell.clone(),
        month: aug,
    }
    .cache_key();
    assert_eq!(
        store.get_raw(&aug_key).expect("aug stored").ttl_secs,
        DEFAULT_ACTIVE_WINDOW_TTL_SECS
    );

    // Pause / Metered (`allow_network = false` while NetContext remains online):
    // warm disk cache serves July with zero HTTP, while cold Sep returns
    // StacError::Offline without issuing any live STAC HTTP.
    provider.clear_memory_cache();
    let sep = YearMonth::new(2025, 9).expect("2025-09");
    let paused_warm = net
        .handle()
        .block_on(provider.discover_month_ticks_at(
            cell.clone(),
            july,
            historical_now + 50,
            false,
            &cancel,
        ))
        .expect("paused warm disk cache hit");
    assert_eq!(paused_warm.items.len(), 1);
    assert_eq!(bodies.lock().expect("lock").len(), 2);
    let paused_miss = net
        .handle()
        .block_on(provider.discover_month_ticks_at(cell.clone(), sep, active_now, false, &cancel))
        .expect_err("paused cold miss must not hit network");
    assert!(matches!(paused_miss, StacError::Offline));
    assert_eq!(
        bodies.lock().expect("lock").len(),
        2,
        "allow_network=false must issue zero STAC HTTP requests"
    );

    // Clear memory cache AND flip NetContext offline: warm disk cache must serve
    // July with zero HTTP calls, while cold Sep returns StacError::Offline
    // without poisoning subsequent online retries.
    provider.clear_memory_cache();
    net.set_offline(true);
    let offline_page = net
        .handle()
        .block_on(provider.discover_month_ticks_at(
            cell.clone(),
            july,
            historical_now + 100,
            true,
            &cancel,
        ))
        .expect("offline disk cache hit");
    assert_eq!(offline_page.items.len(), 1);
    assert_eq!(bodies.lock().expect("lock").len(), 2);

    let miss_err = net
        .handle()
        .block_on(provider.discover_month_ticks_at(cell.clone(), sep, active_now, true, &cancel))
        .expect_err("offline miss");
    assert!(matches!(miss_err, StacError::Offline));

    // Also verify a startup-offline (client = None) provider serves warm cache
    // hits and returns StacError::Offline on cold keys.
    let cache_only = EarthSearchCatalogProvider::new(
        None,
        cfg,
        Some(Arc::clone(&store) as Arc<dyn CatalogCacheStore>),
    );
    let warm_offline = net
        .handle()
        .block_on(cache_only.discover_month_ticks_at(
            cell.clone(),
            july,
            historical_now + 200,
            true,
            &cancel,
        ))
        .expect("cache-only hit");
    assert_eq!(warm_offline.items[0].id, "S2A_32TLS_20250712_0_L2A");
    assert_eq!(warm_offline.items[0].cloud_cover, Some(3.2));
    assert!(matches!(
        net.handle().block_on(cache_only.discover_month_ticks_at(
            cell.clone(),
            sep,
            active_now,
            true,
            &cancel
        )),
        Err(StacError::Offline)
    ));

    // Flipping back online must immediately succeed for Sep.
    net.set_offline(false);
    let sep_ok = net
        .handle()
        .block_on(provider.discover_month_ticks_at(cell, sep, active_now, true, &cancel))
        .expect("sep online retry");
    assert_eq!(sep_ok.items.len(), 1);
}

#[test]
fn corrupt_disk_cache_payload_falls_back_to_network_and_overwrites_entry() {
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);
    let server = MockHttpServer::start(move |_req, mut stream, _stop| {
        let hits = Arc::clone(&hits_srv);
        async move {
            hits.fetch_add(1, Ordering::SeqCst);
            let resp = tier1_feature_collection("S2A_FRESH", "2025-07-15T10:00:00Z", 1.0);
            write_http_response(
                &mut stream,
                200,
                "OK",
                "Content-Type: application/geo+json\r\n",
                resp.as_bytes(),
            )
            .await;
        }
    });

    let net = Arc::new(NetContext::new(NetConfig::default()).expect("net"));
    let store = Arc::new(InMemoryCatalogStore::default());
    let cfg = EarthSearchCatalogConfig {
        catalog: StacCatalogConfig {
            endpoint: format!("http://{}/v1", server.addr()),
            collection: "sentinel-2-l2a".to_owned(),
            auth: StacAuth::None,
        },
        ..EarthSearchCatalogConfig::default()
    };
    let cell = CatalogCell::geo_1deg(46, 7).expect("cell");
    let july = YearMonth::new(2025, 7).expect("2025-07");
    let now = july.end_unix_secs() + 20 * 86_400;
    let key = CatalogPageKey {
        provider_id: cfg.provider_id.clone(),
        collection: cfg.catalog.collection.clone(),
        cell: cell.clone(),
        month: july,
    }
    .cache_key();
    store.seed_raw(&key, br#"{"v":99,"items":[]}"#, now - 10, 86_400);

    let provider = EarthSearchCatalogProvider::new(
        Some(StacClient::new(Arc::clone(&net))),
        cfg,
        Some(Arc::clone(&store) as Arc<dyn CatalogCacheStore>),
    );
    let cancel = CancelToken::new();
    let page = net
        .handle()
        .block_on(provider.discover_month_ticks_at(cell, july, now, true, &cancel))
        .expect("recovered from corrupt cache");
    assert_eq!(page.items[0].id, "S2A_FRESH");
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert_eq!(store.puts(), 1);
}

#[test]
fn mgrs_cell_sends_grid_code_filter_and_tier1_follows_bounded_pagination() {
    let bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let bodies_srv = Arc::clone(&bodies);
    let server = MockHttpServer::start(move |req, mut stream, _stop| {
        let bodies = Arc::clone(&bodies_srv);
        async move {
            let parsed: Value = if req.body().is_empty() {
                Value::Null
            } else {
                serde_json::from_str(&req.body_string()).expect("valid json")
            };
            bodies.lock().expect("lock").push(parsed.clone());
            let page_num = parsed.get("next").and_then(Value::as_u64).unwrap_or(1);
            // Emit 1 unique item per page + 1 duplicate from page 1 to test dedup
            // and MAX_TIER1_PAGES (5) cap across an infinite next-link chain.
            let id = format!("S2A_P{page_num}");
            let body = serde_json::json!({
                "type": "FeatureCollection",
                "features": [
                    {
                        "type": "Feature",
                        "id": id,
                        "collection": "sentinel-2-l2a",
                        "properties": { "datetime": "2025-07-10T10:00:00Z", "grid:code": "MGRS-32TLS" }
                    },
                    {
                        "type": "Feature",
                        "id": "S2A_P1",
                        "collection": "sentinel-2-l2a",
                        "properties": { "datetime": "2025-07-10T10:00:00Z", "grid:code": "MGRS-32TLS" }
                    }
                ],
                "links": [{
                    "rel": "next",
                    "href": format!("{}/v1/search", req.base_url()),
                    "method": "POST",
                    "merge": true,
                    "body": { "next": page_num + 1 }
                }]
            })
            .to_string();
            write_http_response(
                &mut stream,
                200,
                "OK",
                "Content-Type: application/geo+json\r\n",
                body.as_bytes(),
            )
            .await;
        }
    });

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
        None,
    );

    let cell = CatalogCell::mgrs_tile("Mgrs-32tls").expect("mixed mgrs");
    let july = YearMonth::new(2025, 7).expect("2025-07");
    let cancel = CancelToken::new();
    let page = net
        .handle()
        .block_on(provider.discover_month_ticks(cell, july, true, &cancel))
        .expect("mgrs discover");

    // Must stop at MAX_TIER1_PAGES (5) and deduplicate repeated "S2A_P1".
    let ids: Vec<&str> = page.items.iter().map(|i| i.id.as_str()).collect();
    assert_eq!(ids, vec!["S2A_P1", "S2A_P2", "S2A_P3", "S2A_P4", "S2A_P5"]);

    let recorded = bodies.lock().expect("lock");
    assert_eq!(recorded.len(), 5);
    assert!(recorded[0].get("bbox").is_none());
    assert_eq!(
        recorded[0]["query"]["grid:code"],
        serde_json::json!({ "eq": "MGRS-32TLS" })
    );
}

#[test]
fn tier2_hydrate_items_batches_chunks_follows_next_preserves_order_and_handles_empty() {
    let bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let bodies_srv = Arc::clone(&bodies);
    let server = MockHttpServer::start(move |req, mut stream, _stop| {
        let bodies = Arc::clone(&bodies_srv);
        async move {
            if req.path().ends_with("/page2") {
                let tail: Vec<String> = (50..100).map(|i| format!("ITEM_{i:03}")).collect();
                let resp = tier2_hydrated_collection(&tail, None);
                write_http_response(
                    &mut stream,
                    200,
                    "OK",
                    "Content-Type: application/geo+json\r\n",
                    resp.as_bytes(),
                )
                .await;
                return;
            }
            let parsed: Value = serde_json::from_str(&req.body_string()).expect("valid json");
            bodies.lock().expect("lock").push(parsed.clone());
            let req_ids: Vec<String> = parsed["ids"]
                .as_array()
                .expect("ids array")
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect();
            let resp = if req_ids.len() == 100 {
                // Simulate a server returning 50 items per page + next link.
                let mut first_half: Vec<String> = req_ids[..50].to_vec();
                first_half.reverse();
                let next_url = format!("{}/v1/page2", req.base_url());
                tier2_hydrated_collection(&first_half, Some(&next_url))
            } else {
                let mut rev = req_ids;
                rev.reverse();
                tier2_hydrated_collection(&rev, None)
            };
            write_http_response(
                &mut stream,
                200,
                "OK",
                "Content-Type: application/geo+json\r\n",
                resp.as_bytes(),
            )
            .await;
        }
    });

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
        None,
    );

    let cancel = CancelToken::new();
    // Empty/whitespace input issues zero HTTP requests.
    let empty = net
        .handle()
        .block_on(provider.hydrate_items(&["  ".to_owned()], &cancel))
        .expect("empty ok");
    assert!(empty.is_empty());
    assert!(bodies.lock().expect("lock").is_empty());

    // 105 unique IDs + 2 duplicates -> 2 POST batches (100 + 5) + 1 next page.
    let mut ids: Vec<String> = (0..105).map(|i| format!("ITEM_{i:03}")).collect();
    ids.push("ITEM_000".to_owned());
    ids.push("ITEM_042".to_owned());

    let hydrated = net
        .handle()
        .block_on(provider.hydrate_items(&ids, &cancel))
        .expect("hydrate 105");
    assert_eq!(hydrated.len(), 105);
    for (i, item) in hydrated.iter().enumerate() {
        assert_eq!(item.id, format!("ITEM_{i:03}"));
    }
    assert!(hydrated[0].find_band_asset(&["red"]).is_some());
    assert!(hydrated[0].find_band_asset(&["nir"]).is_some());
    assert_eq!(hydrated[0].cloud_cover, Some(5.0));

    let recorded = bodies.lock().expect("lock");
    assert_eq!(
        recorded.len(),
        2,
        "105 IDs must batch into 2 POST /search calls"
    );
    assert_eq!(recorded[0]["ids"].as_array().expect("batch 1").len(), 100);
    assert_eq!(recorded[1]["ids"].as_array().expect("batch 2").len(), 5);
    let included: Vec<&str> = recorded[0]["fields"]["include"]
        .as_array()
        .expect("fields.include")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(included, TIER2_INCLUDED_FIELDS);
    let excluded: Vec<&str> = recorded[0]["fields"]["exclude"]
        .as_array()
        .expect("fields.exclude")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(excluded, TIER2_EXCLUDED_FIELDS);
}

#[test]
fn stac_discovery_semaphore_caps_concurrent_in_flight_requests() {
    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let total = Arc::new(AtomicUsize::new(0));

    let active_srv = Arc::clone(&active);
    let peak_srv = Arc::clone(&peak);
    let total_srv = Arc::clone(&total);
    let server = MockHttpServer::start(move |_req, mut stream, _stop| {
        let active = Arc::clone(&active_srv);
        let peak = Arc::clone(&peak_srv);
        let total = Arc::clone(&total_srv);
        async move {
            let now_active = active.fetch_add(1, Ordering::SeqCst) + 1;
            peak.fetch_max(now_active, Ordering::SeqCst);
            total.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(45)).await;
            active.fetch_sub(1, Ordering::SeqCst);
            let resp = tier1_feature_collection("S2A_ITEM", "2025-07-10T10:00:00Z", 0.0);
            write_http_response(
                &mut stream,
                200,
                "OK",
                "Content-Type: application/geo+json\r\n",
                resp.as_bytes(),
            )
            .await;
        }
    });

    let net = Arc::new(NetContext::new(NetConfig::default()).expect("net"));
    let provider = Arc::new(EarthSearchCatalogProvider::new(
        Some(StacClient::new(Arc::clone(&net))),
        EarthSearchCatalogConfig {
            catalog: StacCatalogConfig {
                endpoint: format!("http://{}/v1", server.addr()),
                collection: "sentinel-2-l2a".to_owned(),
                auth: StacAuth::None,
            },
            discovery_permits: 2,
            ..EarthSearchCatalogConfig::default()
        },
        None,
    ));

    let july = YearMonth::new(2025, 7).expect("2025-07");
    net.handle().block_on(async {
        let mut handles = Vec::new();
        for lon in [0i16, 0, 1, 2, 3, 4, 5, 0] {
            let prov = Arc::clone(&provider);
            handles.push(tokio::spawn(async move {
                let cancel = CancelToken::new();
                let cell = CatalogCell::geo_1deg(46, lon).expect("cell");
                prov.discover_month_ticks(cell, july, true, &cancel).await
            }));
        }
        for h in handles {
            let page = h.await.expect("join").expect("discover ok");
            assert_eq!(page.items.len(), 1);
        }
    });

    assert_eq!(
        total.load(Ordering::SeqCst),
        6,
        "duplicate requests for cell 0 must coalesce via singleflight"
    );
    assert!(
        peak.load(Ordering::SeqCst) <= 2,
        "peak concurrent STAC discovery requests ({}) exceeded 2-permit cap",
        peak.load(Ordering::SeqCst)
    );
}

#[test]
fn earth_search_fields_semantics_preserve_cloud_cover_and_invalidate_v1_cache() {
    // Simulate Earth Search v1 / stac-server `fields` behavior: when `fields`
    // is present without `"properties"` in `fields.include`, non-datetime
    // properties (`eo:cloud_cover`, `grid:code`, `platform`) are stripped.
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);
    let server = MockHttpServer::start(move |req, mut stream, _stop| {
        let hits = Arc::clone(&hits_srv);
        async move {
            hits.fetch_add(1, Ordering::SeqCst);
            let parsed: Value = serde_json::from_str(&req.body_string()).expect("valid json");
            let includes_properties = parsed
                .get("fields")
                .and_then(|f| f.get("include"))
                .and_then(Value::as_array)
                .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some("properties")));
            let is_tier2 = parsed.get("ids").is_some();

            let props = if includes_properties {
                serde_json::json!({
                    "datetime": "2025-07-12T10:20:31Z",
                    "eo:cloud_cover": 12.5,
                    "platform": "sentinel-2b",
                    "grid:code": "MGRS-32TLS"
                })
            } else {
                serde_json::json!({
                    "datetime": "2025-07-12T10:20:31Z"
                })
            };

            let mut feature = serde_json::json!({
                "type": "Feature",
                "id": "S2B_32TLS_20250712_0_L2A",
                "collection": "sentinel-2-l2a",
                "bbox": [7.0, 46.0, 8.0, 47.0],
                "properties": props
            });
            if is_tier2 {
                feature["assets"] = serde_json::json!({
                    "red": {
                        "href": "https://sentinel-cogs.example/S2B/B04.tif",
                        "type": "image/tiff; application=geotiff; profile=cloud-optimized",
                        "roles": ["data"]
                    }
                });
            }
            let body = serde_json::json!({
                "type": "FeatureCollection",
                "features": [feature]
            })
            .to_string();
            write_http_response(
                &mut stream,
                200,
                "OK",
                "Content-Type: application/geo+json\r\n",
                body.as_bytes(),
            )
            .await;
        }
    });

    let net = Arc::new(NetContext::new(NetConfig::default()).expect("net"));
    let store = Arc::new(InMemoryCatalogStore::default());
    let cfg = EarthSearchCatalogConfig {
        catalog: StacCatalogConfig {
            endpoint: format!("http://{}/v1", server.addr()),
            collection: "sentinel-2-l2a".to_owned(),
            auth: StacAuth::None,
        },
        ..EarthSearchCatalogConfig::default()
    };
    let cell = CatalogCell::geo_1deg(46, 7).expect("cell");
    let july = YearMonth::new(2025, 7).expect("2025-07");
    let now = july.end_unix_secs() + 20 * 86_400;
    let cache_key = CatalogPageKey {
        provider_id: cfg.provider_id.clone(),
        collection: cfg.catalog.collection.clone(),
        cell: cell.clone(),
        month: july,
    }
    .cache_key();

    // Seed a warm legacy v1 cache entry missing `cloud_cover`.
    store.seed_raw(
        &cache_key,
        br#"{"v":1,"items":[{"id":"S2B_32TLS_20250712_0_L2A","datetime":"2025-07-12T10:20:31Z"}]}"#,
        now - 60,
        DEFAULT_HISTORICAL_TTL_SECS,
    );

    let provider = EarthSearchCatalogProvider::new(
        Some(StacClient::new(Arc::clone(&net))),
        cfg,
        Some(Arc::clone(&store) as Arc<dyn CatalogCacheStore>),
    );
    let cancel = CancelToken::new();

    // Tier-1 must reject v1 cache, refetch with `fields.include` containing
    // `"properties"`, preserve `eo:cloud_cover`, and overwrite with v2 cache.
    let page = net
        .handle()
        .block_on(provider.discover_month_ticks_at(cell, july, now, true, &cancel))
        .expect("tier1 refetch after v1 invalidation");
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].cloud_cover, Some(12.5));
    assert_eq!(page.items[0].platform.as_deref(), Some("sentinel-2b"));
    assert_eq!(page.items[0].mgrs_tile.as_deref(), Some("MGRS-32TLS"));
    assert_eq!(store.puts(), 1);

    // Tier-2 hydration must also send `fields.include` with `"properties"` and
    // preserve `eo:cloud_cover` alongside `assets`.
    let hydrated = net
        .handle()
        .block_on(provider.hydrate_items(&["S2B_32TLS_20250712_0_L2A".to_owned()], &cancel))
        .expect("tier2 hydrate");
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    assert_eq!(hydrated.len(), 1);
    assert_eq!(hydrated[0].cloud_cover, Some(12.5));
    assert_eq!(hydrated[0].platform.as_deref(), Some("sentinel-2b"));
    assert_eq!(hydrated[0].mgrs_tile.as_deref(), Some("MGRS-32TLS"));
    assert!(hydrated[0].find_band_asset(&["red"]).is_some());
}
