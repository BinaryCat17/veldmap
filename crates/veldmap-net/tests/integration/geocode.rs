//! Mock-HTTP integration tests for [`GeocoderClient`] (opt-in default-off,
//! Offline Mode hard-block, Nominatim `format=jsonv2` request/response &
//! explicit `User-Agent`, `CatalogCacheStore` `"geocode:v1:<hash>"` persistence,
//! and minimum-interval pacing).

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use veldmap_core::sync::CancelToken;
use veldmap_net::test_support::{MockHttpServer, write_http_response};
use veldmap_net::{
    CatalogCacheEntry, CatalogCacheError, CatalogCacheStore, GEOCODE_CACHE_KEY_PREFIX,
    GeocodeConfig, GeocodeError, GeocoderClient, NetConfig, NetContext, geocode_cache_key,
};

#[derive(Default)]
struct InMemoryGeocodeCache {
    entries: Mutex<HashMap<String, CatalogCacheEntry>>,
    gets: AtomicUsize,
    puts: AtomicUsize,
}

impl CatalogCacheStore for InMemoryGeocodeCache {
    fn get(
        &self,
        key: &str,
        now_unix_secs: i64,
    ) -> Result<Option<CatalogCacheEntry>, CatalogCacheError> {
        self.gets.fetch_add(1, Ordering::SeqCst);
        let guard = self.entries.lock().expect("lock");
        let Some(entry) = guard.get(key) else {
            return Ok(None);
        };
        let expires_at = entry
            .fetched_at_unix_secs
            .saturating_add(entry.ttl_secs as i64);
        if expires_at <= now_unix_secs {
            return Ok(None);
        }
        Ok(Some(entry.clone()))
    }

    fn put(
        &self,
        key: &str,
        payload: &[u8],
        fetched_at_unix_secs: i64,
        ttl_secs: u64,
        cancel: &CancelToken,
    ) -> Result<(), CatalogCacheError> {
        if cancel.is_cancelled() {
            return Ok(());
        }
        self.puts.fetch_add(1, Ordering::SeqCst);
        self.entries.lock().expect("lock").insert(
            key.to_owned(),
            CatalogCacheEntry {
                payload: payload.to_vec(),
                fetched_at_unix_secs,
                ttl_secs,
            },
        );
        Ok(())
    }
}

#[test]
fn nominatim_jsonv2_sends_user_agent_caches_in_catalog_store_and_hard_blocks_offline() {
    let seen_paths: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_uas: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let paths_srv = Arc::clone(&seen_paths);
    let uas_srv = Arc::clone(&seen_uas);

    let server = MockHttpServer::start(move |req, mut stream, _stop| {
        let paths = Arc::clone(&paths_srv);
        let uas = Arc::clone(&uas_srv);
        async move {
            paths.lock().expect("lock").push(req.path_and_query.clone());
            uas.lock()
                .expect("lock")
                .push(req.header("user-agent").map(str::to_owned));
            let body = r#"[
                {
                    "place_id": 42,
                    "lat": "64.1466",
                    "lon": "-21.9426",
                    "display_name": "Reykjavik, Capital Region, Iceland",
                    "category": "place",
                    "type": "city",
                    "importance": 0.78,
                    "boundingbox": ["64.05", "64.25", "-22.10", "-21.75"]
                }
            ]"#;
            write_http_response(
                &mut stream,
                200,
                "OK",
                "Content-Type: application/json\r\n",
                body.as_bytes(),
            )
            .await;
        }
    });

    let net = Arc::new(NetContext::new(NetConfig::default()).expect("net"));
    let store = Arc::new(InMemoryGeocodeCache::default());
    let client = GeocoderClient::new(&net, Some(Arc::clone(&store) as Arc<dyn CatalogCacheStore>));
    let cancel = CancelToken::new();

    // 1. Disabled by default: zero HTTP requests.
    let disabled_cfg = GeocodeConfig {
        base_url: format!("http://{}", server.addr()),
        ..GeocodeConfig::default()
    };
    let err = net
        .handle()
        .block_on(client.search(&disabled_cfg, "Reykjavik", &cancel))
        .expect_err("disabled by default");
    assert_eq!(err, GeocodeError::Disabled);
    assert!(seen_paths.lock().expect("lock").is_empty());

    // 2. Enabled online: executes Nominatim `format=jsonv2` GET with explicit User-Agent.
    let mut cfg = GeocodeConfig {
        enabled: true,
        base_url: format!("http://{}", server.addr()),
        user_agent: "VeldMapTest/0.5 (+https://example.invalid)".to_owned(),
        limit: 5,
        min_interval: Duration::from_millis(10),
        ..GeocodeConfig::default()
    };
    let first = net
        .handle()
        .block_on(client.search(&cfg, "Reykjavik", &cancel))
        .expect("online lookup");
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].display_name, "Reykjavik, Capital Region, Iceland");
    assert!((first[0].lat_deg - 64.1466).abs() < 1e-6);
    assert!((first[0].lon_deg - (-21.9426)).abs() < 1e-6);
    assert!(net.received_bytes() > 0);

    {
        let paths = seen_paths.lock().expect("lock");
        assert_eq!(paths.len(), 1);
        assert!(paths[0].starts_with("/search?q=Reykjavik"));
        assert!(paths[0].contains("format=jsonv2"));
        assert!(paths[0].contains("limit=5"));
    }
    {
        let uas = seen_uas.lock().expect("lock");
        assert_eq!(
            uas[0].as_deref(),
            Some("VeldMapTest/0.5 (+https://example.invalid)")
        );
    }

    // Verify namespaced cache key stored in CatalogCacheStore.
    let expected_key = geocode_cache_key(&cfg.base_url, "reykjavik", 5);
    assert!(expected_key.starts_with(GEOCODE_CACHE_KEY_PREFIX));
    assert!(expected_key.len() <= 512);
    assert!(
        store
            .entries
            .lock()
            .expect("lock")
            .contains_key(&expected_key)
    );
    assert_eq!(store.puts.load(Ordering::SeqCst), 1);

    // 3. Second lookup hits CatalogCacheStore with zero HTTP traffic (even with 10 s pacer).
    cfg.min_interval = Duration::from_secs(10);
    let t0 = Instant::now();
    let second = net
        .handle()
        .block_on(client.search(&cfg, "  REYKJAVIK ", &cancel))
        .expect("cached lookup");
    assert_eq!(second, first);
    assert!(
        t0.elapsed() < Duration::from_secs(1),
        "cache hit must not wait on HTTP pacer"
    );
    assert_eq!(seen_paths.lock().expect("lock").len(), 1);

    // 4. Offline Mode hard-blocks online geocoder (even if enabled).
    net.set_offline(true);
    let offline_err = net
        .handle()
        .block_on(client.search(&cfg, "Reykjavik", &cancel))
        .expect_err("offline must hard-block");
    assert_eq!(offline_err, GeocodeError::Offline);
    assert_eq!(seen_paths.lock().expect("lock").len(), 1);

    net.shutdown();
    drop(server);
}

#[test]
fn geocode_pacer_enforces_minimum_interval_between_outgoing_http_requests() {
    let arrival_times: Arc<Mutex<Vec<Instant>>> = Arc::new(Mutex::new(Vec::new()));
    let times_srv = Arc::clone(&arrival_times);

    let server = MockHttpServer::start(move |_req, mut stream, _stop| {
        let times = Arc::clone(&times_srv);
        async move {
            times.lock().expect("lock").push(Instant::now());
            write_http_response(
                &mut stream,
                200,
                "OK",
                "Content-Type: application/json\r\n",
                b"[]",
            )
            .await;
        }
    });

    let net = Arc::new(NetContext::new(NetConfig::default()).expect("net"));
    let client = GeocoderClient::new(&net, None);
    let cancel = CancelToken::new();

    // Use a crisp 200 ms interval in the test while verifying default is 1 s.
    assert_eq!(
        GeocodeConfig::default().min_interval,
        Duration::from_secs(1)
    );
    let cfg = GeocodeConfig {
        enabled: true,
        base_url: format!("http://{}", server.addr()),
        min_interval: Duration::from_millis(200),
        ..GeocodeConfig::default()
    };

    let _ = net
        .handle()
        .block_on(client.search(&cfg, "alpha", &cancel))
        .expect("first");
    let _ = net
        .handle()
        .block_on(client.search(&cfg, "beta", &cancel))
        .expect("second");

    let times = arrival_times.lock().expect("lock");
    assert_eq!(times.len(), 2);
    let spacing = times[1].saturating_duration_since(times[0]);
    assert!(
        spacing >= Duration::from_millis(170),
        "expected >= ~200 ms pacing spacing, observed {spacing:?}"
    );

    net.shutdown();
    drop(server);
}
