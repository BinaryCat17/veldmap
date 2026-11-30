//! Integration tests for runtime `Offline Mode` gating on [`NetContext`]
//! (`LiveTilePipeline` warm-cache preservation, `HttpRangeSource` cache/offline
//! split, and `StacClient` offline rejection).

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use veldmap_core::io::IoError;
use veldmap_core::sync::{CancelToken, Wakeup, lock_unpoisoned};
use veldmap_core::tile::{PlanetaryScheme, QuadTileId, TileKey};
use veldmap_net::test_support::{
    MockHttpResponse, MockHttpServer, ParsedByteRange, parse_byte_range, serve_byte_range,
    write_http_response, write_mock_response,
};
use veldmap_net::{
    BlobLease, BlobStoreError, CustomBasemapConfig, DecodeRequest, FetcherConfig, HttpRangeConfig,
    HttpRangeSource, LiveBasemapSpec, LiveTilePipeline, NetConfig, NetContext, RangeOpenError,
    StacCatalogConfig, StacClient, StacError, StacSearchQuery, TileBlobStore, TileDecodeExecutor,
};

fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    pred()
}

type BlobKey = (String, PlanetaryScheme, u8, u32, u32);

#[derive(Default)]
struct MemDiskStore {
    blobs: Mutex<HashMap<BlobKey, Vec<u8>>>,
}

impl MemDiskStore {
    fn seed(&self, source_key: &str, id: QuadTileId, bytes: Vec<u8>) {
        lock_unpoisoned(&self.blobs).insert(
            (source_key.to_owned(), id.scheme, id.level, id.x, id.y),
            bytes,
        );
    }
}

impl TileBlobStore for MemDiskStore {
    fn get(
        &self,
        source_key: &str,
        id: QuadTileId,
    ) -> Result<Option<(Vec<u8>, BlobLease)>, BlobStoreError> {
        let key = (source_key.to_owned(), id.scheme, id.level, id.x, id.y);
        let map = lock_unpoisoned(&self.blobs);
        Ok(map.get(&key).map(|b| (b.clone(), BlobLease::new(key))))
    }

    fn touch(&self, _lease: BlobLease) {}

    fn put(
        &self,
        source_key: &str,
        id: QuadTileId,
        payload: &[u8],
        _cancel: &CancelToken,
    ) -> Result<(), BlobStoreError> {
        self.seed(source_key, id, payload.to_vec());
        Ok(())
    }

    fn delete(&self, lease: BlobLease) -> Result<(), BlobStoreError> {
        if let Some(key) = lease.downcast::<BlobKey>() {
            lock_unpoisoned(&self.blobs).remove(&key);
        }
        Ok(())
    }
}

#[derive(Default)]
struct RecordingDecoder {
    decoded: Mutex<HashSet<TileKey>>,
}

impl RecordingDecoder {
    fn decoded_keys(&self) -> HashSet<TileKey> {
        lock_unpoisoned(&self.decoded).clone()
    }
}

impl TileDecodeExecutor for RecordingDecoder {
    fn submit(&self, req: DecodeRequest) -> bool {
        lock_unpoisoned(&self.decoded).insert(req.key);
        req.on_decoded.complete(Ok(()));
        true
    }
}

#[test]
fn runtime_offline_gate_preserves_warm_caches_and_blocks_http_across_subsystems() {
    let http_hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&http_hits);
    let tile_body: Arc<Vec<u8>> = Arc::new(b"LIVE_TILE_BYTES".to_vec());
    let tile_srv = Arc::clone(&tile_body);

    let server = MockHttpServer::start(move |req, mut stream, _stop| {
        let hits = Arc::clone(&hits_srv);
        let body = Arc::clone(&tile_srv);
        async move {
            hits.fetch_add(1, Ordering::SeqCst);
            if req.path_and_query.starts_with("/tiles/") {
                write_http_response(&mut stream, 200, "OK", "", &body).await;
            } else {
                write_http_response(&mut stream, 404, "Not Found", "", &[]).await;
            }
        }
    });

    let base = format!("http://{}", server.addr());
    let net = Arc::new(NetContext::new(NetConfig::default()).expect("net context"));
    let disk_store = Arc::new(MemDiskStore::default());
    let decoder = Arc::new(RecordingDecoder::default());
    let wakeup: Wakeup = Arc::new(|| {});

    let spec = LiveBasemapSpec::custom(CustomBasemapConfig {
        name: "MockTiles",
        url_template: &format!("{base}/tiles/{{z}}/{{x}}/{{y}}.bin"),
        api_key: "",
        tms_flip_y: false,
        max_level: 4,
        attribution: "Test",
    })
    .expect("custom spec");

    let cached_id = QuadTileId {
        scheme: PlanetaryScheme::WebMercator,
        level: 1,
        x: 0,
        y: 0,
    };
    let uncached_id = QuadTileId {
        scheme: PlanetaryScheme::WebMercator,
        level: 1,
        x: 1,
        y: 0,
    };
    let cached_key = spec.tile_key(cached_id);
    let uncached_key = spec.tile_key(uncached_id);
    disk_store.seed(spec.cache_key(), cached_id, b"WARM_DISK_BYTES".to_vec());

    let pipeline = LiveTilePipeline::spawn_with_context(
        Arc::clone(&net),
        FetcherConfig::default(),
        Some(disk_store),
        Arc::clone(&decoder) as _,
        wakeup,
    );
    pipeline.set_active_spec(Some(spec));

    // Flip Online -> Offline BEFORE requesting tiles.
    assert!(net.set_offline(true));
    pipeline.on_network_mode_changed();

    let wanted = HashSet::from([cached_key, uncached_key]);
    pipeline.reconcile_wanted(&wanted, |_| false);

    // Warm disk tile MUST still be served while offline!
    assert!(
        wait_until(Duration::from_secs(2), || {
            decoder.decoded_keys().contains(&cached_key)
        }),
        "warm disk cache tile must still decode in offline mode"
    );
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(
        http_hits.load(Ordering::SeqCst),
        0,
        "offline mode must issue zero HTTP requests for disk misses"
    );
    assert!(pipeline.status().offline);

    // STAC and HttpRangeSource also reject immediately with Offline (zero HTTP).
    let cancel = CancelToken::new();
    let stac = StacClient::new(Arc::clone(&net));
    let catalog = StacCatalogConfig {
        endpoint: base.clone(),
        collection: "sentinel-2-l2a".to_owned(),
        auth: veldmap_net::StacAuth::None,
    };
    let stac_err = net
        .handle()
        .block_on(stac.search_async(&catalog, &StacSearchQuery::default(), &cancel))
        .expect_err("stac offline");
    assert!(matches!(stac_err, StacError::Offline));

    let range_err = net
        .handle()
        .block_on(HttpRangeSource::open_async(
            Arc::clone(&net),
            &format!("{base}/cog.tif"),
            HttpRangeConfig::default(),
            &cancel,
        ))
        .expect_err("range offline");
    assert!(matches!(range_err, RangeOpenError::Offline));
    assert_eq!(http_hits.load(Ordering::SeqCst), 0);

    // Switching Offline -> Online immediately resumes the queued uncached tile!
    assert!(net.set_offline(false));
    pipeline.on_network_mode_changed();
    assert!(
        wait_until(Duration::from_secs(2), || {
            decoder.decoded_keys().contains(&uncached_key)
        }),
        "switching back online must resume queued HTTP tiles"
    );
    assert!(http_hits.load(Ordering::SeqCst) >= 1);

    pipeline.shutdown();
    net.shutdown();
}

#[test]
fn live_tile_pipeline_requeues_inflight_http_across_rapid_offline_online_toggle() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_srv = Arc::clone(&attempts);
    let first_started = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let first_started_srv = Arc::clone(&first_started);

    let server = MockHttpServer::start(move |_req, mut stream, stop| {
        let attempts = Arc::clone(&attempts_srv);
        let first_started = Arc::clone(&first_started_srv);
        async move {
            let n = attempts.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                first_started.store(true, Ordering::Release);
                // Hold the first request open until cancelled or stopped.
                tokio::select! {
                    _ = stop.cancelled() => return,
                    _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                }
            }
            write_http_response(&mut stream, 200, "OK", "", b"RECOVERED_TILE").await;
        }
    });

    let base = format!("http://{}", server.addr());
    let net = Arc::new(NetContext::new(NetConfig::default()).expect("net context"));
    let decoder = Arc::new(RecordingDecoder::default());
    let wakeup: Wakeup = Arc::new(|| {});

    let spec = LiveBasemapSpec::custom(CustomBasemapConfig {
        name: "RapidToggle",
        url_template: &format!("{base}/tiles/{{z}}/{{x}}/{{y}}.bin"),
        api_key: "",
        tms_flip_y: false,
        max_level: 4,
        attribution: "Test",
    })
    .expect("custom spec");

    let tile_id = QuadTileId {
        scheme: PlanetaryScheme::WebMercator,
        level: 1,
        x: 0,
        y: 0,
    };
    let tile_key = spec.tile_key(tile_id);

    let pipeline = LiveTilePipeline::spawn_with_context(
        Arc::clone(&net),
        FetcherConfig::default(),
        None,
        Arc::clone(&decoder) as _,
        wakeup,
    );
    pipeline.set_active_spec(Some(spec));

    let wanted = HashSet::from([tile_key]);
    pipeline.reconcile_wanted(&wanted, |_| false);

    assert!(
        wait_until(Duration::from_secs(2), || {
            first_started.load(Ordering::Acquire)
        }),
        "first HTTP tile request must start"
    );

    // Rapid Online -> Offline -> Online toggle while the first HTTP request is
    // mid-flight: the cancelled task must still requeue and complete on retry!
    assert!(net.set_offline(true));
    assert!(net.set_offline(false));
    pipeline.on_network_mode_changed();

    assert!(
        wait_until(Duration::from_secs(3), || {
            decoder.decoded_keys().contains(&tile_key)
        }),
        "tile cancelled by rapid Online -> Offline -> Online toggle must requeue and decode"
    );
    assert!(attempts.load(Ordering::SeqCst) >= 2);

    pipeline.shutdown();
    net.shutdown();
}

#[test]
fn http_range_source_classifies_rapid_offline_online_toggle_as_offline_and_recovers() {
    let payload: Arc<Vec<u8>> = Arc::new((0..(128 * 1024u32)).map(|i| (i % 251) as u8).collect());
    let range_attempts = Arc::new(AtomicUsize::new(0));
    let delayed_started = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let payload_srv = Arc::clone(&payload);
    let range_attempts_srv = Arc::clone(&range_attempts);
    let delayed_started_srv = Arc::clone(&delayed_started);

    let server = MockHttpServer::start(move |req, mut stream, stop| {
        let data = Arc::clone(&payload_srv);
        let range_attempts = Arc::clone(&range_attempts_srv);
        let delayed_started = Arc::clone(&delayed_started_srv);
        async move {
            let Some(range) = req.header("range") else {
                write_mock_response(&mut stream, &MockHttpResponse::bad_request(Vec::new())).await;
                return;
            };
            if let ParsedByteRange::Satisfied { start, .. } = parse_byte_range(range, data.len())
                && start >= 64 * 1024
            {
                let n = range_attempts.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    delayed_started.store(true, Ordering::Release);
                    tokio::select! {
                        _ = stop.cancelled() => return,
                        _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                    }
                }
            }
            let resp = serve_byte_range(&data, Some(range), Some("\"rapid-v1\""));
            write_mock_response(&mut stream, &resp).await;
        }
    });

    let net = Arc::new(NetContext::new(NetConfig::default()).expect("net context"));
    let url = format!("http://{}/cog.tif", server.addr());
    let cancel = CancelToken::new();
    let cfg = HttpRangeConfig {
        head_probe_bytes: 64 * 1024,
        ..HttpRangeConfig::default()
    };
    let src = HttpRangeSource::open(Arc::clone(&net), &url, cfg, &cancel).expect("open cog");

    // Start prefetch of block 1 (`offset = 64 KiB`), which blocks on the server.
    let src_bg = src.clone();
    let cancel_bg = cancel.clone();
    let task = net.handle().spawn(async move {
        src_bg
            .prefetch_ranges_async(&[(64 * 1024, 4096)], &cancel_bg)
            .await
    });

    assert!(
        wait_until(Duration::from_secs(2), || {
            delayed_started.load(Ordering::Acquire)
        }),
        "delayed block-1 range request must start"
    );

    // Rapid Online -> Offline -> Online toggle while the block-1 fetch is in
    // flight: even though `net.is_offline()` is already `false` again by the
    // time the leader task wakes up, the aborted flight must classify as
    // `IoError::Offline` (not user `IoError::Cancelled`).
    assert!(net.set_offline(true));
    assert!(net.set_offline(false));

    let res = net.handle().block_on(task).expect("join prefetch task");
    let err = res.err();
    assert!(
        matches!(err, Some(IoError::Offline)),
        "rapid Online -> Offline -> Online must classify aborted flight as IoError::Offline, got {err:?}"
    );

    // Subsequent online prefetch completes cleanly with the expected bytes.
    let pin = net
        .handle()
        .block_on(src.prefetch_ranges_async(&[(64 * 1024, 4096)], &cancel))
        .expect("online retry prefetch succeeds");
    drop(pin);
    assert!(range_attempts.load(Ordering::SeqCst) >= 2);

    net.shutdown();
}

#[test]
fn net_context_received_bytes_accumulates_across_tiles_range_and_stac() {
    let tile_body: Arc<Vec<u8>> = Arc::new(vec![0xAB; 256]);
    let cog_body: Arc<Vec<u8>> = Arc::new(vec![0xCD; 4096]);
    let stac_body: Arc<Vec<u8>> =
        Arc::new(br#"{"type":"FeatureCollection","features":[],"links":[]}"#.to_vec());

    let tile_srv = Arc::clone(&tile_body);
    let cog_srv = Arc::clone(&cog_body);
    let stac_srv = Arc::clone(&stac_body);
    let server = MockHttpServer::start(move |req, mut stream, _stop| {
        let tile = Arc::clone(&tile_srv);
        let cog = Arc::clone(&cog_srv);
        let stac = Arc::clone(&stac_srv);
        async move {
            if req.path_and_query.starts_with("/tiles/") {
                write_http_response(&mut stream, 200, "OK", "", &tile).await;
            } else if req.path_and_query.starts_with("/cog.tif") {
                let resp = serve_byte_range(&cog, req.header("range"), Some("\"rb-v1\""));
                write_mock_response(&mut stream, &resp).await;
            } else if req.path_and_query.starts_with("/search") {
                write_http_response(
                    &mut stream,
                    200,
                    "OK",
                    "Content-Type: application/json\r\n",
                    &stac,
                )
                .await;
            } else {
                write_http_response(&mut stream, 404, "Not Found", "", &[]).await;
            }
        }
    });

    let base = format!("http://{}", server.addr());
    let net = Arc::new(NetContext::new(NetConfig::default()).expect("net context"));
    assert_eq!(net.received_bytes(), 0);

    // 1. LiveTilePipeline fetch
    let decoder = Arc::new(RecordingDecoder::default());
    let wakeup: Wakeup = Arc::new(|| {});
    let spec = LiveBasemapSpec::custom(CustomBasemapConfig {
        name: "BytesTest",
        url_template: &format!("{base}/tiles/{{z}}/{{x}}/{{y}}.bin"),
        api_key: "",
        tms_flip_y: false,
        max_level: 4,
        attribution: "Test",
    })
    .expect("spec");
    let tile_key = spec.tile_key(QuadTileId {
        scheme: PlanetaryScheme::WebMercator,
        level: 1,
        x: 0,
        y: 0,
    });
    let pipeline = LiveTilePipeline::spawn_with_context(
        Arc::clone(&net),
        FetcherConfig::default(),
        None,
        Arc::clone(&decoder) as _,
        wakeup,
    );
    pipeline.set_active_spec(Some(spec));
    pipeline.reconcile_wanted(&HashSet::from([tile_key]), |_| false);
    assert!(wait_until(Duration::from_secs(2), || {
        decoder.decoded_keys().contains(&tile_key)
    }));
    let after_tile = net.received_bytes();
    assert_eq!(after_tile, tile_body.len() as u64);

    // 2. HttpRangeSource open probe
    let cancel = CancelToken::new();
    let _src = HttpRangeSource::open(
        Arc::clone(&net),
        &format!("{base}/cog.tif"),
        HttpRangeConfig::default(),
        &cancel,
    )
    .expect("open cog");
    let after_cog = net.received_bytes();
    assert_eq!(after_cog, after_tile + cog_body.len() as u64);

    // 3. StacClient search
    let stac = StacClient::new(Arc::clone(&net));
    let catalog = StacCatalogConfig {
        endpoint: base,
        collection: "sentinel-2-l2a".to_owned(),
        auth: veldmap_net::StacAuth::None,
    };
    let _res = net
        .handle()
        .block_on(stac.search_async(&catalog, &StacSearchQuery::default(), &cancel))
        .expect("stac search");
    let after_stac = net.received_bytes();
    assert_eq!(after_stac, after_cog + stac_body.len() as u64);

    // 4. Reset works cleanly.
    net.reset_received_bytes();
    assert_eq!(net.received_bytes(), 0);

    pipeline.shutdown();
    net.shutdown();
}
