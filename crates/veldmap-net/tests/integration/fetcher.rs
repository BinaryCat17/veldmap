use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use veldmap_core::sync::Wakeup;
use veldmap_core::tile::{
    DecodedTile, PixelFormat, PlanetaryScheme, QuadTileId, TileKey, TilePriority,
};

fn wanted_map(keys: impl IntoIterator<Item = TileKey>) -> HashMap<TileKey, TilePriority> {
    keys.into_iter()
        .map(|k| (k, TilePriority::LEAF_DEFAULT))
        .collect()
}
use veldmap_net::{
    CustomBasemapConfig, DecodeFailure, DecodeRequest, FetcherConfig, LiveBasemapSpec,
    LiveTilePipeline, NetConfig, NetContext, TileBlobStore, TileDecodeExecutor,
};

use veldmap_net::test_support::{MockHttpServer, write_http_response};

use crate::common::InMemoryBlobStore;

const TEST_TILE_MAGIC: &[u8] = b"VELDMAP_TEST_TILE_8X8";

/// Lightweight test [`TileDecodeExecutor`] keeping `veldmap-net` integration
/// tests completely independent of `veldmap-raster` and `image`.
struct TestDecodeExecutor {
    done_tx: mpsc::Sender<(TileKey, DecodedTile)>,
    wakeup: Wakeup,
}

impl TileDecodeExecutor for TestDecodeExecutor {
    fn submit(&self, req: DecodeRequest) -> bool {
        if req.cancel.is_cancelled() {
            return false;
        }
        if req.bytes.starts_with(TEST_TILE_MAGIC) {
            let tile = DecodedTile::try_with_mips(
                8,
                8,
                PixelFormat::Rgba8UnormSrgb,
                vec![128u8; 8 * 8 * 4],
                vec![
                    vec![128u8; 4 * 4 * 4],
                    vec![128u8; 2 * 2 * 4],
                    vec![128u8; 4],
                ],
            )
            .expect("synthetic tile");
            if self.done_tx.send((req.key, tile)).is_ok() {
                req.on_decoded.complete(Ok(()));
                (self.wakeup)();
            }
        } else {
            req.on_decoded.complete(Err(DecodeFailure::InvalidPayload(
                "corrupt test tile payload".to_owned(),
            )));
        }
        true
    }
}

fn make_valid_tile_bytes(tag: u8) -> Vec<u8> {
    let mut out = TEST_TILE_MAGIC.to_vec();
    out.push(tag);
    out
}

struct MockServer {
    hits: Arc<AtomicUsize>,
    max_concurrent: Arc<AtomicUsize>,
    server: MockHttpServer,
}

#[derive(Clone)]
struct MockResponse {
    status: u16,
    headers: String,
    body: Vec<u8>,
    delay: Duration,
}

impl MockResponse {
    fn ok_tile(body: Vec<u8>, delay: Duration) -> Self {
        Self {
            status: 200,
            headers: "Content-Type: image/png\r\n".to_owned(),
            body,
            delay,
        }
    }
}

fn spawn_mock_server<F>(handler: F) -> MockServer
where
    F: Fn(&str, usize) -> MockResponse + Send + Sync + 'static,
{
    let hits = Arc::new(AtomicUsize::new(0));
    let active = Arc::new(AtomicUsize::new(0));
    let max_concurrent = Arc::new(AtomicUsize::new(0));

    let hits_c = Arc::clone(&hits);
    let active_c = Arc::clone(&active);
    let max_c = Arc::clone(&max_concurrent);
    let handler = Arc::new(handler);

    let server = MockHttpServer::start(move |req, mut socket, stop_t| {
        let hits_t = Arc::clone(&hits_c);
        let active_t = Arc::clone(&active_c);
        let max_t = Arc::clone(&max_c);
        let handler_t = Arc::clone(&handler);
        async move {
            let hit_no = hits_t.fetch_add(1, Ordering::AcqRel) + 1;
            let cur = active_t.fetch_add(1, Ordering::AcqRel) + 1;
            max_t.fetch_max(cur, Ordering::AcqRel);

            let resp = handler_t(&req.path_and_query, hit_no);
            if !resp.delay.is_zero() {
                tokio::select! {
                    _ = stop_t.cancelled() => {
                        active_t.fetch_sub(1, Ordering::AcqRel);
                        return;
                    }
                    _ = tokio::time::sleep(resp.delay) => {}
                }
            }

            let reason = match resp.status {
                200 => "OK",
                204 => "No Content",
                401 => "Unauthorized",
                404 => "Not Found",
                429 => "Too Many Requests",
                500 => "Internal Server Error",
                _ => "Status",
            };
            write_http_response(&mut socket, resp.status, reason, &resp.headers, &resp.body).await;
            active_t.fetch_sub(1, Ordering::AcqRel);
        }
    });

    MockServer {
        hits,
        max_concurrent,
        server,
    }
}

fn custom_spec(addr: std::net::SocketAddr, max_level: u8) -> LiveBasemapSpec {
    LiveBasemapSpec::custom(CustomBasemapConfig {
        name: "Local Test",
        url_template: &format!("http://{addr}/{{z}}/{{x}}/{{y}}.png"),
        api_key: "",
        tms_flip_y: false,
        max_level,
        attribution: "Test",
    })
    .expect("custom spec")
}

/// RAII harness owning a [`LiveTilePipeline`], its shared [`NetContext`], and
/// its loopback [`MockServer`], guaranteeing `pipeline` shuts down before
/// `net` and `net` shuts down before `server` even on panic.
struct TestPipelineHarness {
    pipeline: Option<LiveTilePipeline>,
    net: Option<Arc<NetContext>>,
    server: Option<MockServer>,
    spec: LiveBasemapSpec,
    store: Option<Arc<InMemoryBlobStore>>,
    done_rx: mpsc::Receiver<(TileKey, DecodedTile)>,
    wakes: Arc<AtomicUsize>,
}

impl TestPipelineHarness {
    fn spawn<F>(
        max_concurrent_per_host: usize,
        cfg: FetcherConfig,
        with_disk_cache: bool,
        max_level: u8,
        handler: F,
    ) -> Self
    where
        F: Fn(&str, usize) -> MockResponse + Send + Sync + 'static,
    {
        Self::spawn_with_decoder(
            max_concurrent_per_host,
            cfg,
            with_disk_cache,
            max_level,
            handler,
            |done_tx, wakeup| Arc::new(TestDecodeExecutor { done_tx, wakeup }),
        )
    }

    fn spawn_with_decoder<F, D>(
        max_concurrent_per_host: usize,
        cfg: FetcherConfig,
        with_disk_cache: bool,
        max_level: u8,
        handler: F,
        make_decoder: D,
    ) -> Self
    where
        F: Fn(&str, usize) -> MockResponse + Send + Sync + 'static,
        D: FnOnce(mpsc::Sender<(TileKey, DecodedTile)>, Wakeup) -> Arc<dyn TileDecodeExecutor>,
    {
        let server = spawn_mock_server(handler);
        let spec = custom_spec(server.server.addr(), max_level);
        let store = with_disk_cache.then(|| Arc::new(InMemoryBlobStore::default()));
        let disk_cache = store
            .as_ref()
            .map(|s| Arc::clone(s) as Arc<dyn TileBlobStore>);
        let (done_tx, done_rx) = mpsc::channel();
        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_c = Arc::clone(&wakes);
        let wakeup: Wakeup = Arc::new(move || {
            wakes_c.fetch_add(1, Ordering::AcqRel);
        });
        let decoder = make_decoder(done_tx, Arc::clone(&wakeup));
        let net = Arc::new(
            NetContext::new(NetConfig {
                max_concurrent_per_host,
                ..NetConfig::default()
            })
            .expect("net context"),
        );
        let pipeline = LiveTilePipeline::spawn_with_context(
            Arc::clone(&net),
            cfg,
            disk_cache,
            decoder,
            wakeup,
        );
        pipeline.set_active_specs([spec.clone()]);

        Self {
            pipeline: Some(pipeline),
            net: Some(net),
            server: Some(server),
            spec,
            store,
            done_rx,
            wakes,
        }
    }

    fn pipeline(&self) -> &LiveTilePipeline {
        self.pipeline.as_ref().expect("pipeline active")
    }

    fn server(&self) -> &MockServer {
        self.server.as_ref().expect("server active")
    }

    fn store(&self) -> &Arc<InMemoryBlobStore> {
        self.store.as_ref().expect("disk cache enabled")
    }

    fn wm_key(&self, level: u8, x: u32, y: u32) -> TileKey {
        self.spec.tile_key(QuadTileId {
            scheme: PlanetaryScheme::WebMercator,
            level,
            x,
            y,
        })
    }

    fn shutdown_pipeline(&mut self) {
        if let Some(pipeline) = self.pipeline.take() {
            pipeline.shutdown();
        }
        if let Some(net) = self.net.take() {
            net.shutdown();
        }
    }
}

impl Drop for TestPipelineHarness {
    fn drop(&mut self) {
        self.shutdown_pipeline();
        drop(self.server.take());
    }
}

#[test]
fn streams_mipmapped_tiles_enforces_host_limit_max_level_polar_and_disk_cache() {
    let payload = make_valid_tile_bytes(1);
    let payload_c = payload.clone();
    let h = TestPipelineHarness::spawn(2, FetcherConfig::default(), true, 2, move |_, _| {
        MockResponse::ok_tile(payload_c.clone(), Duration::from_millis(25))
    });

    let valid_keys: Vec<TileKey> = (0..4u32).map(|x| h.wm_key(2, x, 0)).collect();
    let forbidden_polar = h.spec.tile_key(QuadTileId {
        scheme: PlanetaryScheme::PolarCap { north: true },
        level: 0,
        x: 0,
        y: 0,
    });
    let forbidden_above_max = h.wm_key(3, 0, 0);

    let mut wanted = wanted_map(valid_keys.iter().copied());
    wanted.insert(forbidden_polar, TilePriority::LEAF_DEFAULT);
    wanted.insert(forbidden_above_max, TilePriority::LEAF_DEFAULT);
    h.pipeline().reconcile_wanted(&wanted, |_| false);

    let mut received = HashMap::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    while received.len() < 4 && Instant::now() < deadline {
        if let Ok((k, tile)) = h.done_rx.recv_timeout(Duration::from_millis(100)) {
            received.insert(k, tile);
        }
    }
    assert_eq!(received.len(), 4, "expected 4 valid live tiles");
    assert!(!received.contains_key(&forbidden_polar));
    assert!(!received.contains_key(&forbidden_above_max));

    for tile in received.values() {
        assert_eq!(tile.mip_level_count(), 4);
    }
    assert_eq!(h.server().hits.load(Ordering::Acquire), 4);
    assert!(
        h.server().max_concurrent.load(Ordering::Acquire) <= 2,
        "exceeded per-host limit: {}",
        h.server().max_concurrent.load(Ordering::Acquire)
    );
    let settle_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < settle_deadline {
        let all_cached = valid_keys.iter().all(|k| {
            h.store()
                .has_entry(h.spec.cache_key(), k.quad_id().expect("quad"))
        });
        if h.wakes.load(Ordering::Acquire) >= 4
            && h.pipeline().status().completed_from_net == 4
            && all_cached
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(h.wakes.load(Ordering::Acquire) >= 4);
    assert_eq!(h.pipeline().status().completed_from_net, 4);

    let hits_before_cache = h.server().hits.load(Ordering::Acquire);
    let single_wanted = wanted_map([valid_keys[0]]);
    h.pipeline().reconcile_wanted(&single_wanted, |_| false);
    let (cached_key, cached_tile) = h
        .done_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("receive disk-cached tile");
    assert_eq!(cached_key, valid_keys[0]);
    assert_eq!(cached_tile.mip_level_count(), 4);
    assert_eq!(
        h.server().hits.load(Ordering::Acquire),
        hits_before_cache,
        "disk cache hit must trigger 0 HTTP requests"
    );
    let disk_deadline = Instant::now() + Duration::from_secs(2);
    while h.pipeline().status().completed_from_disk < 1 && Instant::now() < disk_deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(h.pipeline().status().completed_from_disk >= 1);
}

#[test]
fn corrupt_disk_blob_self_heals_from_http_and_cached_tiles_do_not_starve_behind_slow_http() {
    let payload = make_valid_tile_bytes(2);
    let payload_c = payload.clone();
    let h = TestPipelineHarness::spawn(1, FetcherConfig::default(), true, 2, move |path, _| {
        if path.contains("/2/1/0") {
            MockResponse::ok_tile(payload_c.clone(), Duration::from_secs(5))
        } else {
            MockResponse::ok_tile(payload_c.clone(), Duration::ZERO)
        }
    });

    let k_corrupt = h.wm_key(2, 0, 0);
    let k_slow = h.wm_key(2, 1, 0);
    let k_cached = h.wm_key(2, 2, 0);

    h.store().seed(
        h.spec.cache_key(),
        k_corrupt.quad_id().expect("quad"),
        b"not-a-valid-tile",
    );
    h.store().seed(
        h.spec.cache_key(),
        k_cached.quad_id().expect("quad"),
        &payload,
    );

    h.pipeline()
        .reconcile_wanted(&wanted_map([k_corrupt]), |_| false);
    let (healed_key, _) = h
        .done_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("corrupt disk tile should self-heal from HTTP");
    assert_eq!(healed_key, k_corrupt);

    h.pipeline()
        .reconcile_wanted(&wanted_map([k_slow]), |_| false);
    let wait_slow = Instant::now() + Duration::from_secs(2);
    while h.server().hits.load(Ordering::Acquire) < 2 && Instant::now() < wait_slow {
        std::thread::sleep(Duration::from_millis(5));
    }

    let start = Instant::now();
    h.pipeline()
        .reconcile_wanted(&wanted_map([k_slow, k_cached]), |_| false);
    let (fast_key, _) = h
        .done_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("disk hit must not starve behind slow HTTP");
    assert_eq!(fast_key, k_cached);
    assert!(start.elapsed() < Duration::from_secs(1));
}

#[test]
fn handles_http_204_404_corrupt_200_idle_retry_and_resets_failed_count() {
    let payload = make_valid_tile_bytes(3);
    let payload_c = payload.clone();
    let flaky_hits = Arc::new(AtomicUsize::new(0));
    let flaky_c = Arc::clone(&flaky_hits);
    let cfg = FetcherConfig {
        transient_retry_backoff: Duration::from_millis(80),
        ..FetcherConfig::default()
    };
    let h = TestPipelineHarness::spawn(4, cfg, true, 2, move |path, _| {
        if path.contains("/1/0/0") {
            MockResponse {
                status: 204,
                headers: String::new(),
                body: Vec::new(),
                delay: Duration::ZERO,
            }
        } else if path.contains("/1/1/0") {
            MockResponse::ok_tile(b"<html>captive portal</html>".to_vec(), Duration::ZERO)
        } else if path.contains("/1/0/1") {
            let n = flaky_c.fetch_add(1, Ordering::AcqRel);
            if n == 0 {
                MockResponse {
                    status: 500,
                    headers: String::new(),
                    body: Vec::new(),
                    delay: Duration::ZERO,
                }
            } else {
                MockResponse::ok_tile(payload_c.clone(), Duration::ZERO)
            }
        } else {
            MockResponse {
                status: 404,
                headers: String::new(),
                body: Vec::new(),
                delay: Duration::ZERO,
            }
        }
    });

    let k_204 = h.wm_key(1, 0, 0);
    let k_corrupt = h.wm_key(1, 1, 0);
    let k_flaky = h.wm_key(1, 0, 1);

    h.pipeline()
        .reconcile_wanted(&wanted_map([k_204]), |_| false);
    let d1 = Instant::now() + Duration::from_secs(2);
    while {
        let st = h.pipeline().status();
        (st.in_flight + st.queued > 0 || h.server().hits.load(Ordering::Acquire) < 1)
            && Instant::now() < d1
    } {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(h.pipeline().status().failed_count, 0);
    assert!(h.pipeline().status().last_error.is_none());
    let hits_after_204 = h.server().hits.load(Ordering::Acquire);
    h.pipeline()
        .reconcile_wanted(&wanted_map([k_204]), |_| false);
    std::thread::sleep(Duration::from_millis(40));
    assert_eq!(h.server().hits.load(Ordering::Acquire), hits_after_204);

    h.pipeline()
        .reconcile_wanted(&wanted_map([k_corrupt]), |_| false);
    let d2 = Instant::now() + Duration::from_secs(2);
    while h.pipeline().status().failed_count == 0 && Instant::now() < d2 {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(h.pipeline().status().failed_count, 1);
    assert!(
        !h.store()
            .has_entry(h.spec.cache_key(), k_corrupt.quad_id().expect("quad"))
    );

    h.pipeline()
        .reconcile_wanted(&wanted_map([k_flaky]), |_| false);
    let (retried_key, _) = h
        .done_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("flaky tile must succeed on automatic idle backoff retry");
    assert_eq!(retried_key, k_flaky);
    assert_eq!(flaky_hits.load(Ordering::Acquire), 2);

    h.pipeline().retry_failed();
    assert_eq!(h.pipeline().status().failed_count, 0);
    assert!(h.pipeline().status().last_error.is_none());
}

#[test]
fn cancel_token_aborts_slow_inflight_request_promptly_on_shutdown() {
    let payload = make_valid_tile_bytes(4);
    let mut h = TestPipelineHarness::spawn(
        NetConfig::default().max_concurrent_per_host,
        FetcherConfig::default(),
        false,
        1,
        move |_, _| MockResponse::ok_tile(payload.clone(), Duration::from_secs(10)),
    );

    let k0 = h.wm_key(0, 0, 0);
    h.pipeline().reconcile_wanted(&wanted_map([k0]), |_| false);

    let wait_hit = Instant::now() + Duration::from_secs(2);
    while h.server().hits.load(Ordering::Acquire) == 0 && Instant::now() < wait_hit {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(h.server().hits.load(Ordering::Acquire), 1);

    let start = Instant::now();
    h.shutdown_pipeline();
    let elapsed = start.elapsed();
    assert!(
        elapsed < Duration::from_millis(800),
        "shutdown should abort slow HTTP promptly, took {elapsed:?}"
    );
}

struct DropFirstDecodeExecutor {
    dropped_once: AtomicUsize,
    inner: TestDecodeExecutor,
}

impl TileDecodeExecutor for DropFirstDecodeExecutor {
    fn submit(&self, req: DecodeRequest) -> bool {
        if self.dropped_once.fetch_add(1, Ordering::AcqRel) == 0 {
            // Simulate post-acceptance queue eviction or panic dropping `DecodeRequest`.
            drop(req);
            return true;
        }
        self.inner.submit(req)
    }
}

#[test]
fn dropped_or_evicted_decode_request_requeues_instead_of_orphaning() {
    let payload = make_valid_tile_bytes(5);
    let h = TestPipelineHarness::spawn_with_decoder(
        NetConfig::default().max_concurrent_per_host,
        FetcherConfig::default(),
        false,
        1,
        move |_, _| MockResponse::ok_tile(payload.clone(), Duration::ZERO),
        |done_tx, wakeup| {
            Arc::new(DropFirstDecodeExecutor {
                dropped_once: AtomicUsize::new(0),
                inner: TestDecodeExecutor { done_tx, wakeup },
            })
        },
    );

    let k0 = h.wm_key(0, 0, 0);
    h.pipeline().reconcile_wanted(&wanted_map([k0]), |_| false);

    let (got_key, _) = h
        .done_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("evicted decode must re-queue via backoff and complete");
    assert_eq!(got_key, k0);
    assert_eq!(h.pipeline().status().failed_count, 0);
}

#[test]
fn streaming_paused_cancels_inflight_http_serves_disk_cache_and_resumes_cleanly() {
    let payload = make_valid_tile_bytes(6);
    let payload_c = payload.clone();
    let slow_hits = Arc::new(AtomicUsize::new(0));
    let slow_hits_srv = Arc::clone(&slow_hits);
    let h = TestPipelineHarness::spawn(2, FetcherConfig::default(), true, 2, move |path, _| {
        if path.contains("/2/0/0") {
            let hit = slow_hits_srv.fetch_add(1, Ordering::AcqRel);
            let delay = if hit == 0 {
                Duration::from_secs(5)
            } else {
                Duration::ZERO
            };
            MockResponse::ok_tile(payload_c.clone(), delay)
        } else {
            MockResponse::ok_tile(payload_c.clone(), Duration::ZERO)
        }
    });

    let k_slow = h.wm_key(2, 0, 0);
    let k_cached = h.wm_key(2, 1, 0);
    let k_cold = h.wm_key(2, 2, 0);

    h.store().seed(
        h.spec.cache_key(),
        k_cached.quad_id().expect("quad"),
        &payload,
    );

    // 1. Start slow HTTP fetch for `k_slow`.
    h.pipeline()
        .reconcile_wanted(&wanted_map([k_slow]), |_| false);
    let hit_deadline = Instant::now() + Duration::from_secs(2);
    while slow_hits.load(Ordering::Acquire) < 1 && Instant::now() < hit_deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(slow_hits.load(Ordering::Acquire), 1);

    // 2. Engage Pause / Metered (`set_streaming_paused(true)`) while NetContext
    //    stays online: in-flight HTTP must cancel promptly without marking
    //    `status().offline == true` or incrementing `failed_count`.
    h.pipeline().set_streaming_paused(true);
    let cancel_deadline = Instant::now() + Duration::from_secs(2);
    while h.pipeline().status().in_flight > 0 && Instant::now() < cancel_deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    let paused_status = h.pipeline().status();
    assert_eq!(
        paused_status.in_flight, 0,
        "pausing must abort in-flight HTTP immediately"
    );
    assert!(
        !paused_status.offline,
        "Pause / Metered must not mark NetworkStatus::offline = true"
    );
    assert_eq!(paused_status.failed_count, 0);

    // 3. While paused, warm disk-cache hits (`k_cached`) must still serve while
    //    cold keys (`k_cold`, `k_slow`) issue ZERO new HTTP requests.
    let hits_while_paused = h.server().hits.load(Ordering::Acquire);
    h.pipeline()
        .reconcile_wanted(&wanted_map([k_slow, k_cached, k_cold]), |_| false);
    let (got_cached, _) = h
        .done_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("warm disk cache must still serve while paused");
    assert_eq!(got_cached, k_cached);
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(
        h.server().hits.load(Ordering::Acquire),
        hits_while_paused,
        "paused pipeline must issue 0 HTTP requests for cold/re-queued tiles"
    );
    assert!(
        h.done_rx.try_recv().is_err(),
        "only the disk-cached tile should complete while paused"
    );

    // 4. Resuming (`set_streaming_paused(false)`) must immediately drain both
    //    re-queued `k_slow` and queued `k_cold` from HTTP.
    h.pipeline().set_streaming_paused(false);
    let mut resumed = HashSet::new();
    let resume_deadline = Instant::now() + Duration::from_secs(3);
    while resumed.len() < 2 && Instant::now() < resume_deadline {
        if let Ok((k, _)) = h.done_rx.recv_timeout(Duration::from_millis(100)) {
            resumed.insert(k);
        }
    }
    assert!(resumed.contains(&k_slow), "re-queued k_slow must resume");
    assert!(resumed.contains(&k_cold), "queued k_cold must resume");
}

#[test]
fn live_pipeline_dispatches_center_first_and_retains_mid_zoom_in_flight_ancestor() {
    use std::sync::Mutex;

    // Part 1: Center-first dispatch ordering with max_concurrent_per_host = 1.
    let payload = make_valid_tile_bytes(7);
    let gate_open = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let gate_open_srv = Arc::clone(&gate_open);
    let request_order: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let order_srv = Arc::clone(&request_order);
    let payload_srv = payload.clone();

    let server = MockHttpServer::start(move |req, mut socket, stop_t| {
        let gate_t = Arc::clone(&gate_open_srv);
        let order_t = Arc::clone(&order_srv);
        let body = payload_srv.clone();
        async move {
            order_t
                .lock()
                .expect("order lock")
                .push(req.path_and_query.clone());
            if req.path_and_query.contains("/1/0/0") {
                while !gate_t.load(Ordering::Acquire) {
                    tokio::select! {
                        _ = stop_t.cancelled() => return,
                        _ = tokio::time::sleep(Duration::from_millis(5)) => {}
                    }
                }
            }
            write_http_response(&mut socket, 200, "OK", "Content-Type: image/png\r\n", &body).await;
        }
    });

    let spec = custom_spec(server.addr(), 12);
    let (done_tx, done_rx) = mpsc::channel();
    let wakeup: Wakeup = Arc::new(|| {});
    let decoder: Arc<dyn TileDecodeExecutor> = Arc::new(TestDecodeExecutor {
        done_tx,
        wakeup: Arc::clone(&wakeup),
    });
    let net = Arc::new(
        NetContext::new(NetConfig {
            max_concurrent_per_host: 1,
            ..NetConfig::default()
        })
        .expect("net context"),
    );
    let pipeline = LiveTilePipeline::spawn_with_context(
        Arc::clone(&net),
        FetcherConfig::default(),
        None,
        decoder,
        wakeup,
    );
    pipeline.set_active_specs([spec.clone()]);

    let gate_key = spec.tile_key(QuadTileId {
        scheme: PlanetaryScheme::WebMercator,
        level: 1,
        x: 0,
        y: 0,
    });
    let coarse_z4 = spec.tile_key(QuadTileId {
        scheme: PlanetaryScheme::WebMercator,
        level: 4,
        x: 8,
        y: 8,
    });
    let center_z10 = spec.tile_key(QuadTileId {
        scheme: PlanetaryScheme::WebMercator,
        level: 10,
        x: 512,
        y: 512,
    });
    let peripheral_z8 = spec.tile_key(QuadTileId {
        scheme: PlanetaryScheme::WebMercator,
        level: 8,
        x: 2,
        y: 2,
    });

    // Hold the single per-host permit with `gate_key` so the prioritized batch
    // queues up together before dispatch.
    pipeline.reconcile_wanted(
        &HashMap::from([(gate_key, TilePriority::PINNED_ROOT)]),
        |_| false,
    );
    let wait_gate = Instant::now() + Duration::from_secs(2);
    while request_order.lock().expect("order").is_empty() && Instant::now() < wait_gate {
        std::thread::sleep(Duration::from_millis(5));
    }

    let r_center = TilePriority::dist_rank_from_dist_sq(10.0);
    let r_far = TilePriority::dist_rank_from_dist_sq(1.0e12);
    pipeline.reconcile_wanted(
        &HashMap::from([
            (gate_key, TilePriority::PINNED_ROOT),
            (peripheral_z8, TilePriority::leaf(r_far)),
            (center_z10, TilePriority::leaf(r_center)),
            (coarse_z4, TilePriority::coarse_ancestor(r_center)),
        ]),
        |_| false,
    );
    gate_open.store(true, Ordering::Release);

    let mut received = HashSet::new();
    let deadline = Instant::now() + Duration::from_secs(4);
    while received.len() < 4 && Instant::now() < deadline {
        if let Ok((k, _)) = done_rx.recv_timeout(Duration::from_millis(100)) {
            received.insert(k);
        }
    }
    assert_eq!(received.len(), 4);
    let recorded = request_order.lock().expect("order").clone();
    assert_eq!(
        recorded,
        vec!["/1/0/0.png", "/4/8/8.png", "/10/512/512.png", "/8/2/2.png",],
        "HTTP dispatch must send coarse ancestor, then center z=10 leaf ahead of peripheral z=8 leaf"
    );

    pipeline.shutdown();
    net.shutdown();
    drop(server);

    // Part 2: Mid-zoom in-flight ancestor retention vs unrelated sibling cancellation.
    let zoom_gate = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let zoom_gate_srv = Arc::clone(&zoom_gate);
    let z5_hits = Arc::new(AtomicUsize::new(0));
    let z5_hits_srv = Arc::clone(&z5_hits);
    let payload2 = make_valid_tile_bytes(8);

    let server2 = MockHttpServer::start(move |req, mut socket, stop_t| {
        let gate_t = Arc::clone(&zoom_gate_srv);
        let hits_t = Arc::clone(&z5_hits_srv);
        let body = payload2.clone();
        async move {
            if req.path_and_query.starts_with("/5/") {
                hits_t.fetch_add(1, Ordering::AcqRel);
                while !gate_t.load(Ordering::Acquire) {
                    tokio::select! {
                        _ = stop_t.cancelled() => return,
                        _ = tokio::time::sleep(Duration::from_millis(5)) => {}
                    }
                }
            }
            write_http_response(&mut socket, 200, "OK", "Content-Type: image/png\r\n", &body).await;
        }
    });

    let spec2 = custom_spec(server2.addr(), 12);
    let (done_tx2, done_rx2) = mpsc::channel();
    let wakeup2: Wakeup = Arc::new(|| {});
    let decoder2: Arc<dyn TileDecodeExecutor> = Arc::new(TestDecodeExecutor {
        done_tx: done_tx2,
        wakeup: Arc::clone(&wakeup2),
    });
    let net2 = Arc::new(
        NetContext::new(NetConfig {
            max_concurrent_per_host: 3,
            ..NetConfig::default()
        })
        .expect("net context"),
    );
    let pipeline2 = LiveTilePipeline::spawn_with_context(
        Arc::clone(&net2),
        FetcherConfig::default(),
        None,
        decoder2,
        wakeup2,
    );
    pipeline2.set_active_specs([spec2.clone()]);

    let anc_z5 = spec2.tile_key(QuadTileId {
        scheme: PlanetaryScheme::WebMercator,
        level: 5,
        x: 16,
        y: 10,
    });
    let unrelated_z5 = spec2.tile_key(QuadTileId {
        scheme: PlanetaryScheme::WebMercator,
        level: 5,
        x: 0,
        y: 0,
    });
    let leaf_z10 = spec2.tile_key(QuadTileId {
        scheme: PlanetaryScheme::WebMercator,
        level: 10,
        x: 16 << 5,
        y: 10 << 5,
    });

    pipeline2.reconcile_wanted(&wanted_map([anc_z5, unrelated_z5]), |_| false);
    let wait_z5 = Instant::now() + Duration::from_secs(2);
    while z5_hits.load(Ordering::Acquire) < 2 && Instant::now() < wait_z5 {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(z5_hits.load(Ordering::Acquire), 2);

    // Rapidly zoom to z=10 (dropping both z=5 keys from wanted): `anc_z5` must
    // stay alive while `unrelated_z5` is cancelled.
    pipeline2.reconcile_wanted(&HashMap::from([(leaf_z10, TilePriority::leaf(10))]), |_| {
        false
    });
    let mut got2 = HashSet::new();
    // Wait for leaf_z10 first (immediate response) so unrelated_z5 cancel has settled.
    let (first_k, _) = done_rx2
        .recv_timeout(Duration::from_secs(2))
        .expect("receive leaf_z10");
    got2.insert(first_k);
    zoom_gate.store(true, Ordering::Release);

    let deadline2 = Instant::now() + Duration::from_secs(2);
    while !got2.contains(&anc_z5) && Instant::now() < deadline2 {
        if let Ok((k, _)) = done_rx2.recv_timeout(Duration::from_millis(100)) {
            got2.insert(k);
        }
    }
    // Give any unexpected cancelled response a brief window to prove it was dropped.
    if let Ok((k, _)) = done_rx2.recv_timeout(Duration::from_millis(80)) {
        got2.insert(k);
    }
    assert!(got2.contains(&leaf_z10), "wanted z=10 leaf must complete");
    assert!(
        got2.contains(&anc_z5),
        "in-flight z=5 ancestor must be retained and delivered mid-zoom"
    );
    assert!(
        !got2.contains(&unrelated_z5),
        "unrelated z=5 in-flight sibling must be cancelled mid-zoom"
    );

    pipeline2.shutdown();
    net2.shutdown();
    drop(server2);
}

#[test]
fn host_429_without_retry_after_escalates_across_fresh_tiles_and_resets_on_success() {
    use std::sync::Mutex;

    let payload = make_valid_tile_bytes(9);
    let payload_srv = payload.clone();
    let hit_times: Arc<Mutex<Vec<(Instant, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let hit_times_srv = Arc::clone(&hit_times);

    // Base = 100ms, max = 800ms -> host cooldown progression: 100ms -> 250ms -> 600ms -> 800ms.
    let cfg = FetcherConfig {
        transient_retry_backoff: Duration::from_millis(100),
        max_transient_retry_backoff: Duration::from_millis(800),
        ..FetcherConfig::default()
    };
    let h = TestPipelineHarness::spawn(1, cfg, false, 8, move |path, hit_no| {
        hit_times_srv
            .lock()
            .expect("hit_times")
            .push((Instant::now(), path.to_owned()));
        // Hits 1, 2 -> 429 without Retry-After (escalates 100ms -> 250ms).
        // Hit 3 -> 200 OK (resets host rate-limit attempt to 0).
        // Hit 4 -> 429 without Retry-After (must restart at 100ms, NOT 600ms!).
        // Hit 5+ -> 200 OK.
        if matches!(hit_no, 1 | 2 | 4) {
            MockResponse {
                status: 429,
                headers: String::new(),
                body: Vec::new(),
                delay: Duration::ZERO,
            }
        } else {
            MockResponse::ok_tile(payload_srv.clone(), Duration::ZERO)
        }
    });

    let tile_a = h.wm_key(4, 0, 0);
    let tile_b = h.wm_key(4, 1, 0);
    let tile_c = h.wm_key(4, 2, 0);
    let tile_d = h.wm_key(4, 3, 0);
    let tile_e = h.wm_key(4, 4, 0);

    let wait_hits = |target: usize| {
        let deadline = Instant::now() + Duration::from_secs(3);
        while hit_times.lock().expect("hit_times").len() < target && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            hit_times.lock().expect("hit_times").len() >= target,
            "timed out waiting for {target} HTTP hits"
        );
    };

    // Wait until the server recorded `target_hits` AND the client processed the
    // 429 response inside `PipelineState`'s mutex (incrementing `failed_count`
    // atomically under the same lock as `host_limiters.record_rate_limit_backoff`)
    // so panning to the next fresh tile never cancels the in-flight request
    // before its 429 cooldown is applied.
    let wait_429_settled = |target_hits: usize, expected_429s: u64| {
        wait_hits(target_hits);
        let deadline = Instant::now() + Duration::from_secs(3);
        while h.pipeline().status().failed_count < expected_429s && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        let actual = h.pipeline().status().failed_count;
        assert!(
            actual >= expected_429s,
            "timed out waiting for client to process 429 hit {target_hits} (failed_count={actual}, expected>={expected_429s})"
        );
    };

    // Wave 1: fresh tile_a hits 429 (attempt 0 -> 100ms host cooldown).
    h.pipeline()
        .reconcile_wanted(&wanted_map([tile_a]), |_| false);
    wait_429_settled(1, 1);

    // Wave 2: pan onto brand-new tile_b (tile_attempt = 0) -> hits 429 after ~100ms
    // and escalates host cooldown to attempt 1 (250ms)!
    h.pipeline()
        .reconcile_wanted(&wanted_map([tile_b]), |_| false);
    wait_429_settled(2, 2);

    // Wave 3: pan onto brand-new tile_c (tile_attempt = 0) -> must wait for the
    // escalated ~250ms host cooldown, then succeed with 200 OK (resetting escalation!).
    h.pipeline()
        .reconcile_wanted(&wanted_map([tile_c]), |_| false);
    let (got_c, _) = h
        .done_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("tile_c should complete after escalated cooldown");
    assert_eq!(got_c, tile_c);
    wait_hits(3);

    // Wave 4: fresh tile_d hits 429 again -> since hit 3 returned 200 OK, host
    // escalation must have reset back to attempt 0 (~100ms, NOT ~600ms!).
    h.pipeline()
        .reconcile_wanted(&wanted_map([tile_d]), |_| false);
    wait_429_settled(4, 3);

    h.pipeline()
        .reconcile_wanted(&wanted_map([tile_e]), |_| false);
    let (got_e, _) = h
        .done_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("tile_e should complete after reset 100ms cooldown");
    assert_eq!(got_e, tile_e);
    wait_hits(5);

    let recorded = hit_times.lock().expect("hit_times").clone();
    let gap_1_to_2 = recorded[1].0.saturating_duration_since(recorded[0].0);
    let gap_2_to_3 = recorded[2].0.saturating_duration_since(recorded[1].0);
    let gap_4_to_5 = recorded[4].0.saturating_duration_since(recorded[3].0);
    assert!(
        gap_1_to_2 >= Duration::from_millis(75),
        "first 429 cooldown should be ~100ms, got {gap_1_to_2:?}"
    );
    assert!(
        gap_2_to_3 >= Duration::from_millis(190),
        "second 429 on fresh tile must escalate host cooldown to ~250ms instead of resetting to 100ms, got {gap_2_to_3:?}"
    );
    assert!(
        gap_4_to_5 >= Duration::from_millis(75),
        "reset 429 cooldown must still enforce ~100ms delay, got {gap_4_to_5:?}"
    );
    assert!(
        gap_4_to_5 < Duration::from_millis(450),
        "successful 200 OK must reset host escalation back to ~100ms (not ~600ms), got {gap_4_to_5:?}"
    );
}
