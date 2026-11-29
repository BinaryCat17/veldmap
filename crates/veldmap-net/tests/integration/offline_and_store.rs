//! Integration tests for runtime `Offline Mode` gating on [`NetContext`]
//! (`LiveTilePipeline` warm-cache preservation, `HttpRangeSource` cache/offline
//! split, `StacClient` offline rejection) and [`HttpObjectStore`].

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::io::AsyncWriteExt;
use veldmap_core::io::{IoError, ObjectStore};
use veldmap_core::sync::{CancelToken, Wakeup, lock_unpoisoned};
use veldmap_core::tile::{PlanetaryScheme, QuadTileId, TileKey};
use veldmap_net::{
    BlobLease, BlobStoreError, CustomBasemapConfig, DecodeRequest, FetcherConfig, HttpObjectStore,
    HttpRangeConfig, HttpRangeSource, LiveBasemapSpec, LiveTilePipeline, NetConfig, NetContext,
    RangeOpenError, StacCatalogConfig, StacClient, StacError, StacSearchQuery, TileBlobStore,
    TileDecodeExecutor,
};

use crate::mock_http::MockHttpServer;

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
fn http_object_store_reads_ranges_prefetches_pins_and_enforces_offline_gate() {
    let payload: Arc<Vec<u8>> = Arc::new((0..2048u32).map(|i| (i % 251) as u8).collect());
    let hits = Arc::new(AtomicUsize::new(0));
    let payload_srv = Arc::clone(&payload);
    let hits_srv = Arc::clone(&hits);

    let server = MockHttpServer::start(move |req, mut stream, _stop| {
        let data = Arc::clone(&payload_srv);
        let hits = Arc::clone(&hits_srv);
        async move {
            hits.fetch_add(1, Ordering::SeqCst);
            let resp = match req.path_and_query.as_str() {
                "/store/zarr.json" => {
                    let body = br#"{"zarr_format":3}"#;
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    )
                    .into_bytes()
                    .into_iter()
                    .chain(body.iter().copied())
                    .collect::<Vec<u8>>()
                }
                "/store/bands/b04.bin" => {
                    if let Some(range) = req.header("range")
                        && let Some(span) = range.strip_prefix("bytes=")
                        && let Some((s, e)) = span.split_once('-')
                        && let (Ok(start), Ok(end_incl)) = (s.parse::<usize>(), e.parse::<usize>())
                    {
                        let end = (end_incl + 1).min(data.len());
                        let slice = &data[start..end];
                        let mut out = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{}/{}\r\nContent-Length: {}\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n",
                            end - 1,
                            data.len(),
                            slice.len()
                        )
                        .into_bytes();
                        out.extend_from_slice(slice);
                        out
                    } else {
                        let mut out = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            data.len()
                        )
                        .into_bytes();
                        out.extend_from_slice(&data);
                        out
                    }
                }
                _ => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_vec(),
            };
            let _ = stream.write_all(&resp).await;
        }
    });

    let net = Arc::new(NetContext::new(NetConfig::default()).expect("net context"));
    let base_url = format!("http://{}/store", server.addr());
    let store = HttpObjectStore::new(&net, &base_url, Vec::new()).expect("http object store");
    assert!(store.is_remote());
    let cancel = CancelToken::new();

    // 1. Direct get, range, 404, and open_byte_source.
    let meta = store
        .get("zarr.json", 1024, &cancel)
        .expect("get zarr.json")
        .expect("present");
    assert_eq!(meta, br#"{"zarr_format":3}"#);
    assert_eq!(store.get("missing.bin", 1024, &cancel).expect("404"), None);
    let sub = store
        .get_range("bands/b04.bin", 100, 16, &cancel)
        .expect("get_range")
        .expect("present");
    assert_eq!(sub.as_slice(), &payload[100..116]);

    let bs = store
        .open_byte_source("bands/b04.bin", &cancel)
        .expect("open byte source")
        .expect("present");
    assert_eq!(bs.len(), payload.len() as u64);
    let mut bbuf = [0u8; 8];
    bs.read_exact_at(16, &mut bbuf, &cancel).expect("read_at");
    assert_eq!(&bbuf, &payload[16..24]);

    // 2. Async prefetch pin serves subsequent reads with zero HTTP even while Offline Mode is on!
    let pin = net
        .handle()
        .block_on(store.prefetch_keys_async(&["bands/b04.bin".to_owned()], &cancel))
        .expect("prefetch pin");
    assert_eq!(pin.key_count(), 1);
    let hits_before_offline = hits.load(Ordering::SeqCst);

    assert!(net.set_offline(true));
    assert!(net.is_offline());

    let pinned_full = store
        .get("bands/b04.bin", 8192, &cancel)
        .expect("pinned get offline")
        .expect("present");
    assert_eq!(pinned_full.as_slice(), payload.as_slice());
    let pinned_range = store
        .get_range("bands/b04.bin", 50, 10, &cancel)
        .expect("pinned range offline")
        .expect("present");
    assert_eq!(pinned_range.as_slice(), &payload[50..60]);
    assert_eq!(
        hits.load(Ordering::SeqCst),
        hits_before_offline,
        "pinned reads must not issue HTTP while offline"
    );

    // Unpinned key fails with IoError::Offline while offline.
    assert!(matches!(
        store.get("zarr.json", 1024, &cancel),
        Err(IoError::Offline)
    ));
    drop(pin);

    // Traversal and list_prefix rejection.
    assert!(matches!(
        store.get("../escape", 64, &cancel),
        Err(IoError::InvalidInput(_))
    ));
    assert!(matches!(
        store.list_prefix("", &cancel),
        Err(IoError::InvalidInput(_))
    ));

    net.shutdown();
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
            let resp = if req.path_and_query.starts_with("/tiles/") {
                let mut out = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .into_bytes();
                out.extend_from_slice(&body);
                out
            } else {
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
            };
            let _ = stream.write_all(&resp).await;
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
fn http_object_store_dedups_prefetch_charges_budget_encodes_keys_and_rejects_non_206_range() {
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);
    let large_body: Arc<Vec<u8>> = Arc::new(vec![0xAB; 40 * 1024]);
    let large_srv = Arc::clone(&large_body);

    let server = MockHttpServer::start(move |req, mut stream, _stop| {
        let hits = Arc::clone(&hits_srv);
        let large = Arc::clone(&large_srv);
        async move {
            hits.fetch_add(1, Ordering::SeqCst);
            let resp = match req.path_and_query.as_str() {
                "/store/dup.bin?sig=secret-token" => {
                    let body = b"DUP_PAYLOAD";
                    let mut out = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    )
                    .into_bytes();
                    out.extend_from_slice(body);
                    out
                }
                "/store/dir/name%3Fv%3D1%23frag%20ok.bin?sig=secret-token" => {
                    let body = b"ENCODED_OK";
                    let mut out = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    )
                    .into_bytes();
                    out.extend_from_slice(body);
                    out
                }
                "/store/no_range.bin?sig=secret-token" => {
                    // Misbehaving server that ignores Range and returns 200 OK.
                    let body = b"0123456789abcdefghij";
                    let mut out = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    )
                    .into_bytes();
                    out.extend_from_slice(body);
                    out
                }
                "/store/big_a.bin?sig=secret-token" | "/store/big_b.bin?sig=secret-token" => {
                    let mut out = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        large.len()
                    )
                    .into_bytes();
                    out.extend_from_slice(&large);
                    out
                }
                _ => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_vec(),
            };
            let _ = stream.write_all(&resp).await;
        }
    });

    // Tight 64 KiB PrefetchBudget cap: two 40 KiB objects exceed cap (80 KiB > 64 KiB).
    let cfg = NetConfig {
        remote_prefetch_bytes: 64 * 1024,
        ..NetConfig::default()
    };
    let net = Arc::new(NetContext::new(cfg).expect("net context"));
    let base_url = format!("http://{}/store?sig=secret-token", server.addr());
    let store = HttpObjectStore::new(&net, &base_url, Vec::new()).expect("store");
    let cancel = CancelToken::new();

    // 1. Duplicate keys in one prefetch call must fetch over HTTP only once.
    let dup_pin = net
        .handle()
        .block_on(store.prefetch_keys_async(&["dup.bin".to_owned(), "dup.bin".to_owned()], &cancel))
        .expect("dedup prefetch");
    assert_eq!(dup_pin.key_count(), 1);
    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "duplicate keys must not trigger duplicate HTTP GETs"
    );
    drop(dup_pin);

    // 2. Keys with `?`, `#`, and spaces are percent-encoded cleanly alongside base_query.
    let encoded = store
        .get("dir/name?v=1#frag ok.bin", 1024, &cancel)
        .expect("encoded key get")
        .expect("present");
    assert_eq!(encoded, b"ENCODED_OK");

    // 3. Server returning 200 OK to a Range request must be rejected (no silent offset-0 corruption).
    let non_206 = store.get_range("no_range.bin", 10, 5, &cancel);
    assert!(
        matches!(non_206, Err(IoError::InvalidInput(_))),
        "200 OK response to Range GET must error instead of returning offset-0 bytes: {non_206:?}"
    );

    // 4. PrefetchBudget enforces cumulative byte cap (40 KiB + 40 KiB > 64 KiB).
    let over_cap = net.handle().block_on(
        store.prefetch_keys_async(&["big_a.bin".to_owned(), "big_b.bin".to_owned()], &cancel),
    );
    assert!(
        matches!(over_cap, Err(IoError::InvalidInput(_))),
        "prefetch exceeding PrefetchBudget cap must fail cleanly: {:?}",
        over_cap.err()
    );

    // Pinning 40 KiB holds PrefetchBudget until dropped; concurrent 40 KiB reserve
    // times out / cancels while pinned, then succeeds once pin is dropped.
    let pin_a = net
        .handle()
        .block_on(store.prefetch_keys_async(&["big_a.bin".to_owned()], &cancel))
        .expect("pin big_a (40 KiB)");
    let short_cancel = CancelToken::new();
    let short_cancel_bg = short_cancel.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(80));
        short_cancel_bg.cancel();
    });
    let blocked_b = net
        .handle()
        .block_on(store.prefetch_keys_async(&["big_b.bin".to_owned()], &short_cancel));
    assert!(
        matches!(blocked_b, Err(IoError::Cancelled)),
        "second 40 KiB pin must wait on PrefetchBudget while first 40 KiB pin is held"
    );
    drop(pin_a);
    let pin_b = net
        .handle()
        .block_on(store.prefetch_keys_async(&["big_b.bin".to_owned()], &cancel))
        .expect("big_b succeeds after pin_a releases PrefetchBudget");
    drop(pin_b);

    // 5. Offline `get_range(..., len = 0)` on an unpinned key returns Offline.
    net.set_offline(true);
    assert!(matches!(
        store.get_range("dup.bin", 0, 0, &cancel),
        Err(IoError::Offline)
    ));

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
            let body = b"RECOVERED_TILE";
            let mut out = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .into_bytes();
            out.extend_from_slice(body);
            let _ = stream.write_all(&out).await;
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
                let _ = stream
                    .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n")
                    .await;
                return;
            };
            let span = range.strip_prefix("bytes=").unwrap_or("0-0");
            let (s, e) = span.split_once('-').unwrap_or(("0", "0"));
            let start = s.parse::<usize>().unwrap_or(0);
            let end = (e.parse::<usize>().unwrap_or(0) + 1).min(data.len());
            if start >= 64 * 1024 {
                let n = range_attempts.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    delayed_started.store(true, Ordering::Release);
                    tokio::select! {
                        _ = stop.cancelled() => return,
                        _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                    }
                }
            }
            let slice = &data[start..end];
            let mut out = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{}/{}\r\nContent-Length: {}\r\nETag: \"rapid-v1\"\r\nConnection: close\r\n\r\n",
                end - 1,
                data.len(),
                slice.len()
            )
            .into_bytes();
            out.extend_from_slice(slice);
            let _ = stream.write_all(&out).await;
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
