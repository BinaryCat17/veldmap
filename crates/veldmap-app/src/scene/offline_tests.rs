use std::sync::Arc;

use veldmap_core::budget::MemoryBudget;
use veldmap_core::sync::Wakeup;
use veldmap_core::tile::SourceId;
use veldmap_storage::StoragePaths;
use veldmap_storage::test_support::TestTempDir;

use super::{OfflinePolicy, SceneState};
use crate::storage::AppStorage;
use crate::storage::settings::{AppSettings, BasemapSelection};

#[test]
fn air_gapped_startup_never_constructs_net_context_and_blocks_online_toggle() {
    let dir = TestTempDir::new("scene-airgap");
    let paths = StoragePaths::with_root(dir.path());
    let mut initial = AppSettings::default();
    initial.active_basemap = BasemapSelection::EoxSentinel2Cloudless;
    initial.save_for_test(&paths).expect("save settings");

    let wakeup: Wakeup = Arc::new(|| {});
    let mut storage = AppStorage::open(Arc::clone(&wakeup), Some(paths));
    let budget = MemoryBudget::default();

    let mut scene = SceneState::new(
        storage.settings().basemap_config(),
        None,
        storage.disk_cache(),
        wakeup,
        &budget,
        OfflinePolicy::AirGapped,
    )
    .expect("scene init");

    assert!(
        !scene.has_net_context(),
        "AirGapped startup must never construct NetContext"
    );
    assert!(scene.is_offline());
    assert!(scene.is_offline_locked());
    assert!(
        scene
            .basemap
            .attribution()
            .is_some_and(|a| a.contains("NASA Blue Marble")),
        "live basemap degrades cleanly to bundled attribution when air-gapped"
    );
    assert!(
        scene.basemap.status_snapshot().offline_mode,
        "basemap status snapshot must report offline_mode=true"
    );
    assert!(
        scene
            .basemap
            .status_snapshot()
            .live_pipeline_error
            .is_none(),
        "offline startup must not report a spurious TLS/network init error"
    );

    // Staying offline is a no-op; switching online must be refused with Err.
    assert_eq!(scene.set_offline_mode(true), Ok(false));
    assert!(
        scene.set_offline_mode(false).is_err(),
        "AirGapped scene must refuse runtime transition to online"
    );
    assert!(!scene.has_net_context());
    assert!(scene.is_offline());

    scene.begin_shutdown();
    storage.begin_shutdown();
    scene.close_uploads();
    scene.finish_shutdown();
    storage.finish_shutdown();
}

#[test]
fn runtime_offline_defers_net_context_attaches_on_online_and_preserves_cache_on_offline_toggle() {
    let dir = TestTempDir::new("scene-runtime-offline");
    let paths = StoragePaths::with_root(dir.path());
    let mut initial = AppSettings::default();
    initial.active_basemap = BasemapSelection::EoxSentinel2Cloudless;
    initial.offline_mode = true;
    initial.save_for_test(&paths).expect("save settings");

    let wakeup: Wakeup = Arc::new(|| {});
    let mut storage = AppStorage::open(Arc::clone(&wakeup), Some(paths));
    let budget = MemoryBudget::default();

    let mut scene = SceneState::new(
        storage.settings().basemap_config(),
        None,
        storage.disk_cache(),
        wakeup,
        &budget,
        OfflinePolicy::RuntimeOffline,
    )
    .expect("scene init");

    // Deferred NetContext creation at startup when settings.offline_mode = true.
    assert!(
        !scene.has_net_context(),
        "RuntimeOffline startup must defer NetContext creation"
    );
    assert!(scene.is_offline());
    assert!(!scene.is_offline_locked());
    assert_eq!(scene.basemap.active_source(), SourceId::BUNDLED_BASEMAP);

    // Switching Offline -> Online lazily creates NetContext and attaches it to
    // BasemapManager, OverlayManager, and StacSession, promoting the pending
    // live basemap spec.
    assert_eq!(scene.set_offline_mode(false), Ok(true));
    assert!(scene.has_net_context());
    assert!(!scene.is_offline());
    assert!(!scene.basemap.status_snapshot().offline_mode);
    let live_src = scene.basemap.active_source();
    assert_ne!(
        live_src,
        SourceId::BUNDLED_BASEMAP,
        "attaching NetContext must promote pending EOX live basemap spec"
    );
    assert!(
        scene
            .basemap
            .attribution()
            .is_some_and(|a| a.contains("CC BY-NC-SA 4.0 (Non-Commercial)")),
        "EOX attribution must reflect CC BY-NC-SA 4.0 (Non-Commercial)"
    );

    // Switching Online -> Offline flips the NetworkGate without tearing down
    // NetContext or discarding the live basemap source so warm SQLite caches
    // continue serving tiles offline.
    assert_eq!(scene.set_offline_mode(true), Ok(true));
    assert!(scene.has_net_context());
    assert!(scene.is_offline());
    assert!(scene.basemap.status_snapshot().offline_mode);
    assert_eq!(
        scene.basemap.active_source(),
        live_src,
        "Online -> Offline must preserve active live basemap source for warm cache hits"
    );
    assert!(
        scene.net.as_ref().expect("net retained").is_offline(),
        "NetContext network gate must be closed after Online -> Offline toggle"
    );

    // Switching back Online reopens the existing NetContext gate.
    assert_eq!(scene.set_offline_mode(false), Ok(true));
    assert!(!scene.net.as_ref().expect("net retained").is_offline());

    scene.begin_shutdown();
    storage.begin_shutdown();
    scene.close_uploads();
    scene.finish_shutdown();
    storage.finish_shutdown();
}

struct RangeTestServer {
    addr: std::net::SocketAddr,
    stop: Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl RangeTestServer {
    fn start<F>(handler: F) -> Self
    where
        F: Fn(&str, std::net::TcpStream, &Arc<std::sync::atomic::AtomicBool>)
            + Send
            + Sync
            + 'static,
    {
        use std::io::Read;
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Duration;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind range test server");
        let addr = listener.local_addr().expect("local addr");
        listener.set_nonblocking(true).expect("set_nonblocking");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let handler = Arc::new(handler);
        let handle = std::thread::spawn(move || {
            let mut workers = Vec::new();
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let stop_conn = Arc::clone(&stop_bg);
                        let handler_conn = Arc::clone(&handler);
                        workers.push(std::thread::spawn(move || {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                            let mut buf = [0u8; 4096];
                            let n = stream.read(&mut buf).unwrap_or(0);
                            if n > 0 {
                                let req = String::from_utf8_lossy(&buf[..n]);
                                handler_conn(&req, stream, &stop_conn);
                            }
                        }));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            for w in workers {
                let _ = w.join();
            }
        });
        Self {
            addr,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for RangeTestServer {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn serve_range_bytes(req: &str, mut stream: std::net::TcpStream, data: &[u8]) {
    use std::io::Write;
    let range_hdr = req.lines().find_map(|line| {
        let (k, v) = line.split_once(':')?;
        k.eq_ignore_ascii_case("range").then_some(v.trim())
    });
    if let Some(span) = range_hdr.and_then(|v| v.strip_prefix("bytes="))
        && let Some((s, e)) = span.split_once('-')
        && let (Ok(start), Ok(end_incl)) = (s.parse::<usize>(), e.parse::<usize>())
    {
        let end = (end_incl + 1).min(data.len());
        if start < end {
            let slice = &data[start..end];
            let hdr = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{}/{}\r\nContent-Length: {}\r\nETag: \"e2e-v1\"\r\nConnection: close\r\n\r\n",
                end - 1,
                data.len(),
                slice.len()
            );
            let _ = stream.write_all(hdr.as_bytes());
            let _ = stream.write_all(slice);
            return;
        }
    }
    let hdr = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        data.len()
    );
    let _ = stream.write_all(hdr.as_bytes());
    let _ = stream.write_all(data);
}

#[test]
fn rapid_online_offline_online_toggle_recovers_remote_band_stats_without_camera_move() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use veldmap_core::geo::Camera;
    use veldmap_raster::test_support::build_tiled_f32_epsg4326_point_cog_bytes;

    use crate::layers::{
        LayerSummaryKind, OverlayIoEvent, RemoteCogRequest, RemoteCogSourceSpec, StacCogAuthMode,
    };
    use crate::scene::SceneIoEvent;

    // 512x512 F32 tiled COG (~1 MiB) so tile payloads extend well past the
    // 256 KiB open probe and `band_stats` must issue real HTTP 206 Range GETs.
    let tif_bytes = Arc::new(
        build_tiled_f32_epsg4326_point_cog_bytes(47, 10, 512, 128, |lat, lon| {
            ((lat - 47.0) * 100.0 + (lon - 10.0) * 10.0 + 50.0) as f32
        })
        .expect("build 512x512 tiled f32 cog"),
    );
    assert!(tif_bytes.len() > 300 * 1024);

    let slow_started = Arc::new(AtomicBool::new(false));
    let slow_hits = Arc::new(AtomicUsize::new(0));
    let tif_srv = Arc::clone(&tif_bytes);
    let slow_started_srv = Arc::clone(&slow_started);
    let slow_hits_srv = Arc::clone(&slow_hits);

    let server = RangeTestServer::start(move |req, stream, stop| {
        let range_start = req
            .lines()
            .find_map(|line| {
                let (k, v) = line.split_once(':')?;
                if !k.eq_ignore_ascii_case("range") {
                    return None;
                }
                let span = v.trim().strip_prefix("bytes=")?;
                span.split_once('-')?.0.parse::<usize>().ok()
            })
            .unwrap_or(0);
        if range_start >= 256 * 1024 {
            let hit = slow_hits_srv.fetch_add(1, Ordering::SeqCst);
            if hit == 0 {
                slow_started_srv.store(true, Ordering::Release);
                // Hold the first post-head range request open briefly so the
                // rapid Online -> Offline -> Online toggle aborts it mid-flight.
                let wait_until = Instant::now() + Duration::from_secs(3);
                while Instant::now() < wait_until && !stop.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(10));
                }
                return;
            }
        }
        serve_range_bytes(req, stream, &tif_srv);
    });

    let dir = TestTempDir::new("scene-rapid-toggle-band-stats");
    let paths = StoragePaths::with_root(dir.path());
    let wakeup: Wakeup = Arc::new(|| {});
    let mut storage = AppStorage::open(Arc::clone(&wakeup), Some(paths));
    let budget = MemoryBudget::default();

    let mut scene = SceneState::new(
        storage.settings().basemap_config(),
        None,
        None,
        wakeup,
        &budget,
        OfflinePolicy::Online,
    )
    .expect("scene init");

    let url = format!("http://{}/sci_dem.tif", server.addr);
    scene
        .begin_open_remote_cog(RemoteCogRequest {
            title: "Remote Sci COG".to_owned(),
            remote: RemoteCogSourceSpec {
                url,
                auth_mode: StacCogAuthMode::None,
                extra_headers: Vec::new(),
                external_bands: Vec::new(),
                stac_item_href: None,
                asset_key: None,
                refresh_policy: None,
            },
            is_scl: false,
            visible: true,
            opacity: 1.0,
            style: None,
            fly_to: false,
            restore_id: None,
        })
        .expect("begin open remote cog");

    // Wait for the remote COG to open and launch its background `band_stats` job.
    let open_deadline = Instant::now() + Duration::from_secs(5);
    let mut opened_id = None;
    while opened_id.is_none() {
        assert!(
            Instant::now() < open_deadline,
            "timed out opening remote COG"
        );
        let (events, _) = scene.poll_io_events();
        for ev in events {
            if let SceneIoEvent::Raster(OverlayIoEvent::RemoteOpened { id, .. }) = ev {
                opened_id = Some(id);
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let layer_id = opened_id.expect("remote layer id");

    // Wait until `band_stats`'s real remote HTTP Range prefetch is in flight.
    let inflight_deadline = Instant::now() + Duration::from_secs(5);
    while !slow_started.load(Ordering::Acquire) {
        assert!(
            Instant::now() < inflight_deadline,
            "timed out waiting for band_stats remote HTTP 206 fetch to start"
        );
        std::thread::sleep(Duration::from_millis(5));
    }

    // Rapid Online -> Offline -> Online toggle while `band_stats` is in flight:
    // `on_offline_mode_changed(false)` runs BEFORE `BandStatsOutcome::Cancelled`
    // is drained by `poll_io_events`.
    assert_eq!(scene.set_offline_mode(true), Ok(true));
    assert_eq!(scene.set_offline_mode(false), Ok(true));

    // Pump fixed-camera `poll_io_events()` + `snapshot_for_frame()` without
    // moving the camera; `Cancelled` must bump `scene_generation` so
    // `build_and_schedule` reschedules `band_stats` and completes with stats!
    let camera = Camera::default();
    let stats_deadline = Instant::now() + Duration::from_secs(8);
    let mut stats_ready = false;
    while Instant::now() < stats_deadline {
        let _ = scene.poll_io_events();
        let _ = scene.snapshot_for_frame(camera, 320, 240, 1.0, false);
        let ready = scene.overlays().layer_summaries().into_iter().any(|s| {
            s.id == layer_id
                && matches!(
                    s.kind,
                    LayerSummaryKind::SingleRaster(sr)
                        if sr.scientific.as_ref().is_some_and(|sci| sci.stats.is_some())
                )
        });
        if ready {
            stats_ready = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        stats_ready,
        "band_stats must reschedule and reach Ready after rapid Online -> Offline -> Online without camera move"
    );

    scene.begin_shutdown();
    storage.begin_shutdown();
    scene.close_uploads();
    scene.finish_shutdown();
    storage.finish_shutdown();
}

#[test]
fn runtime_offline_to_online_retries_failed_remote_timeline_epochs() {
    use std::time::{Duration, Instant};

    use veldmap_raster::test_support::build_tiled_f32_epsg4326_point_cog_bytes;

    use crate::layers::{
        LayerSummaryKind, RemoteCogSourceSpec, StacCogAuthMode, TimelineEpochLoadState,
        TimelineEpochSourceSpec, TimelineEpochSpec, TimelineOpenRequest,
    };

    let tif_bytes = Arc::new(
        build_tiled_f32_epsg4326_point_cog_bytes(47, 10, 64, 32, |_, _| 42.0)
            .expect("build small tiled cog"),
    );
    let tif_srv = Arc::clone(&tif_bytes);
    let server = RangeTestServer::start(move |req, stream, _| {
        serve_range_bytes(req, stream, &tif_srv);
    });

    let dir = TestTempDir::new("scene-offline-timeline-retry");
    let paths = StoragePaths::with_root(dir.path());
    let wakeup: Wakeup = Arc::new(|| {});
    let mut storage = AppStorage::open(Arc::clone(&wakeup), Some(paths));
    let budget = MemoryBudget::default();

    // Start in runtime Offline Mode so initial remote Timeline epoch fails offline.
    let mut scene = SceneState::new(
        storage.settings().basemap_config(),
        None,
        None,
        wakeup,
        &budget,
        OfflinePolicy::RuntimeOffline,
    )
    .expect("scene init");

    let url = format!("http://{}/epoch1.tif", server.addr);
    let layer_id = scene
        .open_timeline(TimelineOpenRequest {
            title: "Remote Timeline".to_owned(),
            visible: true,
            opacity: 1.0,
            epochs: vec![TimelineEpochSpec {
                label: "2024-06-01".to_owned(),
                date_label: "2024-06-01".to_owned(),
                sort_key: "0:2024-06-01".to_owned(),
                cloud_cover: None,
                source: TimelineEpochSourceSpec::RemoteSingle {
                    remote: RemoteCogSourceSpec {
                        url,
                        auth_mode: StacCogAuthMode::None,
                        extra_headers: Vec::new(),
                        external_bands: Vec::new(),
                        stac_item_href: None,
                        asset_key: None,
                        refresh_policy: None,
                    },
                    is_scl: false,
                },
            }],
            recipe_preset: None,
            band_math_style: None,
            single_style: None,
            active_idx: Some(0),
            compare: None,
            max_cloud_cover: None,
            diff_colormap: None,
            diff_invert_colormap: false,
            diff_stretch_min: None,
            diff_stretch_max: None,
            fly_to: false,
        })
        .expect("open timeline");

    // Confirm the remote epoch failed while offline.
    let failed_offline = scene.overlays().layer_summaries().into_iter().any(|s| {
        s.id == layer_id
            && matches!(
                s.kind,
                LayerSummaryKind::Timeline(tl)
                    if tl.epochs[tl.active_idx].load_state == TimelineEpochLoadState::Failed
            )
    });
    assert!(
        failed_offline,
        "remote Timeline epoch should be marked Failed while offline"
    );

    // Switching Offline -> Online must automatically retry and load the epoch.
    assert_eq!(scene.set_offline_mode(false), Ok(true));

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut epoch_ready = false;
    while Instant::now() < deadline {
        let _ = scene.poll_io_events();
        let ready = scene.overlays().layer_summaries().into_iter().any(|s| {
            s.id == layer_id
                && matches!(
                    s.kind,
                    LayerSummaryKind::Timeline(tl)
                        if tl.epochs[tl.active_idx].load_state == TimelineEpochLoadState::Ready
                )
        });
        if ready {
            epoch_ready = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        epoch_ready,
        "switching Offline -> Online must automatically retry and load failed remote Timeline epochs"
    );

    scene.begin_shutdown();
    storage.begin_shutdown();
    scene.close_uploads();
    scene.finish_shutdown();
    storage.finish_shutdown();
}
