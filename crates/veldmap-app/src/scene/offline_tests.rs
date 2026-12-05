use std::sync::Arc;

use veldmap_core::budget::MemoryBudget;
use veldmap_core::sync::Wakeup;
use veldmap_core::tile::SourceId;
use veldmap_net::test_support::{
    MockHttpServer, ParsedByteRange, parse_byte_range, serve_byte_range,
};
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
        storage.catalog_cache(),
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
    // AirGapped also ignores Pause / Metered and never constructs NetContext.
    assert_eq!(scene.set_scene_clock_paused(true), Ok(false));
    assert!(!scene.has_net_context());
    assert!(scene.is_offline());

    scene.begin_shutdown();
    storage.begin_shutdown();
    scene.close_uploads();
    scene.finish_shutdown();
    storage.finish_shutdown();
}

#[test]
fn runtime_offline_starts_gated_and_preserves_cache_across_offline_online_toggles() {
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
        storage.catalog_cache(),
        wakeup,
        &budget,
        OfflinePolicy::RuntimeOffline,
    )
    .expect("scene init");

    // RuntimeOffline starts with an offline-gated NetContext (zero HTTP/DNS)
    // so warm SQLite caches stay readable and toggling back online requires no
    // hot-plugging.
    assert!(scene.has_net_context());
    assert!(scene.net.as_ref().expect("net").is_offline());
    assert!(scene.is_offline());
    assert!(!scene.is_offline_locked());
    let live_src = scene.basemap.active_source();
    assert_ne!(
        live_src,
        SourceId::BUNDLED_BASEMAP,
        "RuntimeOffline startup must keep persisted EOX live basemap active for warm SQLite hits"
    );
    assert_eq!(scene.received_bytes(), 0);

    // Switching Offline -> Online opens the NetworkGate cleanly.
    assert_eq!(scene.set_offline_mode(false), Ok(true));
    assert!(scene.has_net_context());
    assert!(!scene.is_offline());
    assert!(!scene.basemap.status_snapshot().offline_mode);
    assert_eq!(scene.basemap.active_source(), live_src);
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

    let server = MockHttpServer::start_sync(move |req, stop| {
        let range_start = req
            .header("range")
            .and_then(|hdr| match parse_byte_range(hdr, tif_srv.len()) {
                ParsedByteRange::Satisfied { start, .. } => Some(start),
                _ => None,
            })
            .unwrap_or(0);
        if range_start >= 256 * 1024 {
            let hit = slow_hits_srv.fetch_add(1, Ordering::SeqCst);
            if hit == 0 {
                slow_started_srv.store(true, Ordering::Release);
                // Hold the first post-head range request open briefly so the
                // rapid Online -> Offline -> Online toggle aborts it mid-flight.
                let wait_until = Instant::now() + Duration::from_secs(3);
                while Instant::now() < wait_until && !stop.is_cancelled() {
                    std::thread::sleep(Duration::from_millis(10));
                }
                return None;
            }
        }
        Some(serve_byte_range(
            &tif_srv,
            req.header("range"),
            Some("\"e2e-v1\""),
        ))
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
        None,
        wakeup,
        &budget,
        OfflinePolicy::Online,
    )
    .expect("scene init");

    let url = server.url("/sci_dem.tif");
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
            visible: true,
            opacity: 1.0,
            style: None,
            local_lens: None,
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
        let _ = scene.snapshot_for_frame(camera, 320, 240, 1.0, false, false);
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
    let server = MockHttpServer::start_sync(move |req, _stop| {
        Some(serve_byte_range(
            &tif_srv,
            req.header("range"),
            Some("\"e2e-v1\""),
        ))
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
        None,
        wakeup,
        &budget,
        OfflinePolicy::RuntimeOffline,
    )
    .expect("scene init");

    let url = server.url("/epoch1.tif");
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
                },
            }],
            recipe_id: None,
            qa_schema: None,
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
    let deferred_offline = scene.overlays().layer_summaries().into_iter().any(|s| {
        s.id == layer_id
            && matches!(
                s.kind,
                LayerSummaryKind::Timeline(tl)
                    if tl.epochs[tl.active_idx].load_state == TimelineEpochLoadState::Unloaded
            )
    });
    assert!(
        deferred_offline,
        "remote Timeline epoch should remain cleanly Unloaded (deferred, not sticky Failed) while offline"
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
        "switching Offline -> Online must automatically retry and load deferred remote Timeline epochs"
    );

    scene.begin_shutdown();
    storage.begin_shutdown();
    scene.close_uploads();
    scene.finish_shutdown();
    storage.finish_shutdown();
}

#[test]
fn scene_clock_syncs_nasa_gibs_local_dated_timeline_and_pause_metered_gate() {
    use std::path::PathBuf;
    use veldmap_core::clock::{SceneTemporalMode, UtcDate};

    use crate::layers::{
        LayerSummaryKind, TimelineEpochSourceSpec, TimelineEpochSpec, TimelineOpenRequest,
    };

    let dir = TestTempDir::new("scene-clock-sync");
    let paths = StoragePaths::with_root(dir.path());
    let mut initial = AppSettings::default();
    initial.active_basemap = BasemapSelection::NasaGibsViirs;
    initial.save_for_test(&paths).expect("save settings");

    let wakeup: Wakeup = Arc::new(|| {});
    let mut storage = AppStorage::open(Arc::clone(&wakeup), Some(paths));
    let budget = MemoryBudget::default();

    let mut scene = SceneState::new(
        storage.settings().basemap_config(),
        None,
        storage.disk_cache(),
        storage.catalog_cache(),
        wakeup,
        &budget,
        OfflinePolicy::Online,
    )
    .expect("scene init");

    // Runtime SceneState::new() must boot on SceneClock::recent_live() (never 2024-07-01!).
    assert_eq!(
        scene.scene_clock(),
        veldmap_core::clock::SceneClock::recent_live()
    );
    assert_ne!(scene.scene_clock().active_date_iso(), "2024-07-01");
    assert_eq!(
        scene.scene_clock().mode(),
        SceneTemporalMode::cloud_free_composite(14)
    );

    let june1 = UtcDate::new(2024, 6, 1).expect("june 1");
    assert!(scene.set_scene_clock_date(june1));
    assert_eq!(scene.scene_clock().active_date_iso(), "2024-06-01");
    let src_june1 = scene.basemap.active_source();
    assert!(
        scene
            .basemap
            .attribution()
            .is_some_and(|a| a.contains("2024-06-01")),
        "NASA GIBS VIIRS attribution must reflect initial SceneClock date"
    );

    // Open a local dated-folder Timeline with 3 chronological epochs.
    let make_local = |date: &str| TimelineEpochSpec {
        label: format!("local_{date}"),
        date_label: date.to_owned(),
        sort_key: format!("0:{date}:local_{date}.tif"),
        cloud_cover: None,
        source: TimelineEpochSourceSpec::LocalSingle {
            path: PathBuf::from(format!("{date}.tif")),
            crs_override: None,
        },
    };
    let req = TimelineOpenRequest {
        active_idx: Some(2),
        fly_to: false,
        ..TimelineOpenRequest::new_default(
            "Local Dated Folder".to_owned(),
            vec![
                make_local("2024-05-01"),
                make_local("2024-06-10"),
                make_local("2024-07-20"),
            ],
        )
    };
    let layer_id = scene.open_timeline(req).expect("open local timeline");

    // Scrubbing global SceneClock to 2024-06-12 updates BOTH NASA GIBS VIIRS
    // (new SourceId + attribution) AND snaps the local dated Timeline to 2024-06-10 (idx 1).
    let target = UtcDate::new(2024, 6, 12).expect("2024-06-12");
    assert!(scene.set_scene_clock_date(target));
    assert_eq!(scene.scene_clock().active_date(), target);
    assert_ne!(
        scene.basemap.active_source(),
        src_june1,
        "NASA GIBS VIIRS must switch SourceId when SceneClock date changes"
    );
    assert!(
        scene
            .basemap
            .attribution()
            .is_some_and(|a| a.contains("2024-06-12")),
        "NASA GIBS VIIRS attribution must update to 2024-06-12"
    );
    let active_idx = scene
        .overlays()
        .layer_summaries()
        .into_iter()
        .find_map(|s| match s.kind {
            LayerSummaryKind::Timeline(tl) if s.id == layer_id => Some(tl.active_idx),
            _ => None,
        })
        .expect("timeline summary");
    assert_eq!(
        active_idx, 1,
        "local dated Timeline must snap to nearest epoch (2024-06-10)"
    );

    // Explicit provenance mode toggle works cleanly (boots in CloudFreeComposite(14)).
    assert!(scene.set_scene_clock_mode(SceneTemporalMode::SinglePass));
    assert_eq!(scene.scene_clock().mode(), SceneTemporalMode::SinglePass);
    assert!(scene.set_scene_clock_mode(SceneTemporalMode::cloud_free_composite(14)));
    assert_eq!(scene.scene_clock().mode().window_days(), Some(14));

    // Pause / Metered halts background auto-streaming WITHOUT flipping
    // `NetContext::set_offline` or `is_offline()`, reporting `streaming_paused`
    // (never false `offline_mode`) on basemap status snapshots.
    assert!(!scene.is_offline());
    assert!(!scene.scene_clock().auto_stream_paused());
    assert_eq!(scene.set_scene_clock_paused(true), Ok(true));
    assert!(
        !scene.is_offline(),
        "Pause/Metered must not overwrite Offline Mode"
    );
    assert!(
        !scene.net.as_ref().expect("net retained").is_offline(),
        "Pause/Metered must keep NetContext online for explicit user actions"
    );
    assert!(scene.scene_clock().auto_stream_paused());
    assert!(!scene.basemap.status_snapshot().offline_mode);
    assert!(scene.basemap.status_snapshot().streaming_paused);

    // Resuming Pause / Metered clears `streaming_paused` cleanly.
    assert_eq!(scene.set_scene_clock_paused(false), Ok(true));
    assert!(!scene.scene_clock().auto_stream_paused());
    assert!(!scene.basemap.status_snapshot().offline_mode);
    assert!(!scene.basemap.status_snapshot().streaming_paused);

    scene.begin_shutdown();
    storage.begin_shutdown();
    scene.close_uploads();
    scene.finish_shutdown();
    storage.finish_shutdown();
}

#[test]
fn offline_mode_blocks_all_http_while_pause_metered_halts_background_and_allows_explicit_actions() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use veldmap_core::geo::{Camera, GeoPoint};
    use veldmap_net::test_support::MockHttpResponse;
    use veldmap_raster::test_support::build_tiled_f32_epsg4326_point_cog_bytes;

    use crate::analytics::AnalyticsMetric;
    use crate::export::{GeoTiffCompressionChoice, GeoTiffExportBounds};
    use crate::layers::{
        CursorReadoutValue, LayerSummaryKind, OverlayIoEvent, RemoteCogRequest,
        RemoteCogSourceSpec, StacCogAuthMode, TimelineEpochLoadState, TimelineEpochSourceSpec,
        TimelineEpochSpec, TimelineOpenRequest,
    };
    use crate::scene::SceneIoEvent;
    use crate::stac::{StacCatalogPreset, StacSearchRequest, StacSortOption};
    use crate::storage::settings::{StacProfile, StacSettings, XyzProfile, XyzSettings};

    let tif_bytes = Arc::new(
        build_tiled_f32_epsg4326_point_cog_bytes(47, 10, 512, 128, |lat, lon| {
            ((lat - 47.0) * 100.0 + (lon - 10.0) * 10.0 + 50.0) as f32
        })
        .expect("build 512x512 tiled f32 cog"),
    );
    assert!(tif_bytes.len() > 300 * 1024);
    let png_bytes =
        Arc::new(veldmap_raster::encode_png_rgba8(2, 2, &[255; 16]).expect("encode 2x2 png"));

    let tile_hits = Arc::new(AtomicUsize::new(0));
    let bg_cog_hits = Arc::new(AtomicUsize::new(0));
    let explicit_cog_hits = Arc::new(AtomicUsize::new(0));
    let timeline_hits = Arc::new(AtomicUsize::new(0));
    let stac_hits = Arc::new(AtomicUsize::new(0));
    let geocode_hits = Arc::new(AtomicUsize::new(0));

    let tif_srv = Arc::clone(&tif_bytes);
    let png_srv = Arc::clone(&png_bytes);
    let tile_hits_srv = Arc::clone(&tile_hits);
    let bg_cog_hits_srv = Arc::clone(&bg_cog_hits);
    let explicit_cog_hits_srv = Arc::clone(&explicit_cog_hits);
    let timeline_hits_srv = Arc::clone(&timeline_hits);
    let stac_hits_srv = Arc::clone(&stac_hits);
    let geocode_hits_srv = Arc::clone(&geocode_hits);

    let server = MockHttpServer::start_sync(move |req, _stop| {
        if req.path_and_query.starts_with("/tiles/") {
            tile_hits_srv.fetch_add(1, Ordering::AcqRel);
            Some(MockHttpResponse {
                status: 200,
                reason: "OK".to_owned(),
                headers: vec![("Content-Type".to_owned(), "image/png".to_owned())],
                body: (*png_srv).clone(),
            })
        } else if req.path_and_query.starts_with("/bg_cog.tif") {
            bg_cog_hits_srv.fetch_add(1, Ordering::AcqRel);
            Some(serve_byte_range(
                &tif_srv,
                req.header("range"),
                Some("\"bg-v1\""),
            ))
        } else if req.path_and_query.starts_with("/explicit_cog.tif") {
            explicit_cog_hits_srv.fetch_add(1, Ordering::AcqRel);
            Some(serve_byte_range(
                &tif_srv,
                req.header("range"),
                Some("\"ex-v1\""),
            ))
        } else if req.path_and_query.starts_with("/tl_epoch.tif") {
            timeline_hits_srv.fetch_add(1, Ordering::AcqRel);
            Some(serve_byte_range(
                &tif_srv,
                req.header("range"),
                Some("\"tl-v1\""),
            ))
        } else if req.path_and_query.starts_with("/stac/search") {
            stac_hits_srv.fetch_add(1, Ordering::AcqRel);
            let body = r#"{"type":"FeatureCollection","features":[{"type":"Feature","id":"S2_TEST_1","collection":"sentinel-2-l2a","bbox":[10.0,47.0,11.0,48.0],"properties":{"datetime":"2024-07-15T10:00:00Z","eo:cloud_cover":5.0},"assets":{}}]}"#;
            Some(MockHttpResponse {
                status: 200,
                reason: "OK".to_owned(),
                headers: vec![("Content-Type".to_owned(), "application/geo+json".to_owned())],
                body: body.as_bytes().to_vec(),
            })
        } else if req.path_and_query.starts_with("/search") {
            geocode_hits_srv.fetch_add(1, Ordering::AcqRel);
            let body = r#"[{"display_name":"Innsbruck, Austria","lat":"47.2692","lon":"11.4041","class":"place","type":"city","boundingbox":["47.2","47.3","11.3","11.5"]}]"#;
            Some(MockHttpResponse {
                status: 200,
                reason: "OK".to_owned(),
                headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
                body: body.as_bytes().to_vec(),
            })
        } else {
            Some(MockHttpResponse {
                status: 404,
                reason: "Not Found".to_owned(),
                headers: Vec::new(),
                body: Vec::new(),
            })
        }
    });

    let dir = TestTempDir::new("scene-offline-vs-pause-e2e");
    let paths = StoragePaths::with_root(dir.path());
    let mut initial = AppSettings::default();
    initial.offline_mode = true;
    initial.active_basemap = BasemapSelection::CustomXyz;
    initial.xyz = XyzSettings::from_single_profile(XyzProfile {
        name: "Loopback Tiles".to_owned(),
        url_template: format!("{}/tiles/{{z}}/{{x}}/{{y}}.png", server.base_url()),
        max_level: 4,
        api_key: String::new(),
        attribution: "Loopback".to_owned(),
        tms_flip_y: false,
    });
    initial.save_for_test(&paths).expect("save settings");
    let wakeup: Wakeup = Arc::new(|| {});
    let mut storage = AppStorage::open(Arc::clone(&wakeup), Some(paths));
    let budget = MemoryBudget::default();

    let mut scene = SceneState::new(
        storage.settings().basemap_config(),
        None,
        storage.disk_cache(),
        storage.catalog_cache(),
        wakeup,
        &budget,
        OfflinePolicy::RuntimeOffline,
    )
    .expect("scene init");

    let stac_settings = StacSettings::from_single_profile(StacProfile {
        name: "Local STAC".to_owned(),
        endpoint: format!("{}/stac", server.base_url()),
        collection: "sentinel-2-l2a".to_owned(),
        ..StacProfile::default()
    });
    let stac_req = StacSearchRequest {
        preset: StacCatalogPreset::CustomProfile(0),
        collection_override: String::new(),
        datetime_input: String::new(),
        filter_clouds: false,
        max_cloud_cover: 100.0,
        sort_by: StacSortOption::default(),
        limit: 10,
    };
    let geocode_cfg = veldmap_net::GeocodeConfig {
        enabled: true,
        base_url: server.base_url(),
        user_agent: "VeldMap-Test/0.5".to_owned(),
        ..veldmap_net::GeocodeConfig::default()
    };

    // --- Phase A: Hard Offline Mode blocks ALL outgoing HTTP ---
    let over_cog_camera = Camera::at(47.5, 10.5, 120_000.0);
    let _ = scene.snapshot_for_frame(over_cog_camera, 320, 240, 1.0, false, false);
    assert!(
        scene
            .mutate_stac(|s| s.begin_search(&stac_req, &stac_settings))
            .is_err(),
        "STAC search must be rejected under Offline Mode"
    );
    assert!(scene.submit_online_geocode("Innsbruck", geocode_cfg.clone()));
    assert!(
        matches!(
            scene.geocoder().status_for_query("Innsbruck"),
            crate::omnibar::OnlineGeocodeStatus::Error(ref msg) if msg.contains("Offline Mode")
        ),
        "Enter-only geocode must report Offline Mode error without issuing HTTP"
    );
    assert!(
        scene
            .begin_open_remote_cog(RemoteCogRequest {
                title: "Blocked Remote".to_owned(),
                remote: RemoteCogSourceSpec {
                    url: server.url("/explicit_cog.tif"),
                    auth_mode: StacCogAuthMode::None,
                    extra_headers: Vec::new(),
                    external_bands: Vec::new(),
                    stac_item_href: None,
                    asset_key: None,
                    refresh_policy: None,
                },
                visible: true,
                opacity: 1.0,
                style: None,
                local_lens: None,
                fly_to: false,
                restore_id: None,
            })
            .is_err(),
        "Open Remote URL must be blocked under Offline Mode"
    );
    assert_eq!(tile_hits.load(Ordering::Acquire), 0);
    assert_eq!(stac_hits.load(Ordering::Acquire), 0);
    assert_eq!(geocode_hits.load(Ordering::Acquire), 0);
    assert_eq!(explicit_cog_hits.load(Ordering::Acquire), 0);

    // --- Phase B: Engage Pause / Metered, then switch Online ---
    assert_eq!(scene.set_scene_clock_paused(true), Ok(true));
    assert_eq!(scene.set_offline_mode(false), Ok(true));

    // 1. Explicit Open Remote URL succeeds while paused, while background
    //    basemap tiles, remote COG tile prefetch, and background `BandStats`
    //    stay halted!
    scene
        .begin_open_remote_cog(RemoteCogRequest {
            title: "Explicit Remote".to_owned(),
            remote: RemoteCogSourceSpec {
                url: server.url("/bg_cog.tif"),
                auth_mode: StacCogAuthMode::None,
                extra_headers: Vec::new(),
                external_bands: Vec::new(),
                stac_item_href: None,
                asset_key: None,
                refresh_policy: None,
            },
            visible: true,
            opacity: 1.0,
            style: None,
            local_lens: None,
            fly_to: false,
            restore_id: None,
        })
        .expect("explicit Open Remote URL must succeed while Pause / Metered is engaged");

    let open_deadline = Instant::now() + Duration::from_secs(5);
    let mut remote_layer_id = None;
    while remote_layer_id.is_none() {
        assert!(
            Instant::now() < open_deadline,
            "timed out opening remote COG while paused"
        );
        let (events, _) = scene.poll_io_events();
        for ev in events {
            if let SceneIoEvent::Raster(OverlayIoEvent::RemoteOpened { id, .. }) = ev {
                remote_layer_id = Some(id);
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let layer_id = remote_layer_id.expect("opened remote layer id");
    let hits_after_open = bg_cog_hits.load(Ordering::Acquire);
    assert!(hits_after_open >= 1, "head probe should have succeeded");

    // Pump camera frames directly over the COG while paused: background remote
    // tiles, basemap tiles, and background BandStats must issue ZERO additional
    // HTTP requests and must NOT spin re-admitting!
    for _ in 0..5 {
        let _ = scene.poll_io_events();
        let _ = scene.snapshot_for_frame(over_cog_camera, 320, 240, 1.0, false, false);
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        tile_hits.load(Ordering::Acquire),
        0,
        "camera-driven basemap tiles must issue 0 HTTP requests while paused"
    );
    assert_eq!(
        bg_cog_hits.load(Ordering::Acquire),
        hits_after_open,
        "camera-driven remote COG tiles and BandStats must issue 0 HTTP requests while paused"
    );
    let stats_loaded_while_paused = scene.overlays().layer_summaries().into_iter().any(|s| {
        s.id == layer_id
            && matches!(
                s.kind,
                LayerSummaryKind::SingleRaster(sr)
                    if sr.scientific.as_ref().is_some_and(|sci| sci.stats.is_some())
            )
    });
    assert!(
        !stats_loaded_while_paused,
        "background BandStats must stay deferred while paused"
    );

    // --- Phase A2: With live NetContext + open remote COG, hard Offline Mode
    //     (`offline_mode = true, auto_stream_paused = false`) must issue ZERO
    //     HTTP across tiles, STAC, cold Click-to-Inspect, and geocoding ---
    assert_eq!(scene.set_offline_mode(true), Ok(true));
    assert_eq!(scene.set_scene_clock_paused(false), Ok(true));
    let _ = scene.snapshot_for_frame(over_cog_camera, 320, 240, 1.0, false, false);
    assert!(
        scene
            .mutate_stac(|s| s.begin_search(&stac_req, &stac_settings))
            .is_err()
    );
    assert!(scene.submit_online_geocode("Innsbruck", geocode_cfg.clone()));
    // Click on a cold pixel well past the 256 KiB head probe (lat 47.15 => row ~435).
    scene.start_click_inspect(GeoPoint::new(47.15, 10.15), 500.0, None);
    let offline_inspect_deadline = Instant::now() + Duration::from_secs(3);
    let mut offline_inspect_done = false;
    while Instant::now() < offline_inspect_deadline {
        let _ = scene.poll_io_events();
        if let Some((_, entries, _)) = scene.click_inspect_state()
            && entries.iter().any(|e| {
                e.layer_id == layer_id && matches!(e.readout.value, CursorReadoutValue::Unavailable)
            })
        {
            offline_inspect_done = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        offline_inspect_done,
        "cold Click-to-Inspect must settle without hanging under Offline Mode"
    );
    std::thread::sleep(Duration::from_millis(60));
    assert_eq!(
        tile_hits.load(Ordering::Acquire),
        0,
        "Offline Mode with live NetContext must issue 0 basemap tile HTTP requests"
    );
    assert_eq!(
        bg_cog_hits.load(Ordering::Acquire),
        hits_after_open,
        "Offline Mode must issue 0 HTTP requests for cold Click-to-Inspect or COG tiles"
    );
    assert_eq!(stac_hits.load(Ordering::Acquire), 0);
    assert_eq!(geocode_hits.load(Ordering::Acquire), 0);
    scene.clear_click_inspect();

    // Return to Pause / Metered (`auto_stream_paused = true, offline_mode = false`)
    // without leaking background tiles.
    assert_eq!(scene.set_scene_clock_paused(true), Ok(true));
    assert_eq!(scene.set_offline_mode(false), Ok(true));

    // 2. Background remote Timeline epoch open must stay deferred (`Unloaded`, 0 HTTP) while paused.
    let tl_id = scene
        .open_timeline(TimelineOpenRequest {
            title: "Paused Remote Timeline".to_owned(),
            visible: true,
            opacity: 1.0,
            epochs: vec![TimelineEpochSpec {
                label: "2024-06-01".to_owned(),
                date_label: "2024-06-01".to_owned(),
                sort_key: "0:2024-06-01".to_owned(),
                cloud_cover: None,
                source: TimelineEpochSourceSpec::RemoteSingle {
                    remote: RemoteCogSourceSpec {
                        url: server.url("/tl_epoch.tif"),
                        auth_mode: StacCogAuthMode::None,
                        extra_headers: Vec::new(),
                        external_bands: Vec::new(),
                        stac_item_href: None,
                        asset_key: None,
                        refresh_policy: None,
                    },
                },
            }],
            recipe_id: None,
            qa_schema: None,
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
        .expect("open remote timeline while paused");
    std::thread::sleep(Duration::from_millis(60));
    let _ = scene.poll_io_events();
    assert_eq!(
        timeline_hits.load(Ordering::Acquire),
        0,
        "remote Timeline background epoch open must issue 0 HTTP while paused"
    );

    // 3. Explicit STAC Search succeeds while paused.
    scene
        .mutate_stac(|s| s.begin_search(&stac_req, &stac_settings))
        .expect("explicit STAC search must succeed while paused");
    let stac_deadline = Instant::now() + Duration::from_secs(3);
    while scene.stac().view_snapshot(&stac_settings).items.is_empty()
        && Instant::now() < stac_deadline
    {
        let _ = scene.poll_io_events();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        scene.stac().view_snapshot(&stac_settings).items.len(),
        1,
        "explicit STAC search must complete while paused"
    );
    assert_eq!(stac_hits.load(Ordering::Acquire), 1);

    // 4. Explicit Enter-only Geocode succeeds while paused.
    assert!(scene.submit_online_geocode("Innsbruck", geocode_cfg));
    let geo_deadline = Instant::now() + Duration::from_secs(3);
    while scene.geocoder().results_for_query("Innsbruck").is_empty()
        && Instant::now() < geo_deadline
    {
        let _ = scene.poll_io_events();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(scene.geocoder().results_for_query("Innsbruck").len(), 1);
    assert_eq!(geocode_hits.load(Ordering::Acquire), 1);

    // 5. Explicit Click-to-Inspect succeeds while paused (probing remote COG chunks).
    scene.start_click_inspect(GeoPoint::new(47.5, 10.5), 500.0, None);
    let inspect_deadline = Instant::now() + Duration::from_secs(5);
    let mut inspect_ready = false;
    while Instant::now() < inspect_deadline {
        let _ = scene.poll_io_events();
        if let Some((_, entries, _)) = scene.click_inspect_state()
            && entries.iter().any(|e| {
                e.layer_id == layer_id
                    && matches!(e.readout.value, CursorReadoutValue::Scalar { .. })
            })
        {
            inspect_ready = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        inspect_ready,
        "explicit Click-to-Inspect must succeed while Pause / Metered is engaged"
    );

    // 6. Explicit Pixel Analytics succeeds while paused.
    scene
        .start_pixel_analytics(
            layer_id,
            GeoPoint::new(47.5, 10.5),
            AnalyticsMetric::Default,
            crate::analytics::SeriesRangePreset::Days90,
        )
        .expect("start pixel analytics while paused");
    let ana_deadline = Instant::now() + Duration::from_secs(5);
    while scene.analytics().result().is_none() && Instant::now() < ana_deadline {
        let _ = scene.poll_io_events();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        scene.analytics().result().is_some(),
        "explicit Analytics must succeed while Pause / Metered is engaged"
    );

    // 7. Explicit Float32 GeoTIFF Export succeeds while paused.
    let export_path = dir.path().join("paused_export.tif");
    scene
        .start_geotiff_export(
            layer_id,
            export_path.clone(),
            GeoTiffExportBounds::FullExtent,
            GeoTiffCompressionChoice::Uncompressed,
            None,
        )
        .expect("start GeoTIFF export while paused");
    let exp_deadline = Instant::now() + Duration::from_secs(5);
    let mut exported = false;
    while Instant::now() < exp_deadline {
        let (events, _) = scene.poll_io_events();
        for ev in events {
            if let SceneIoEvent::GeoTiffExported(Ok(_)) = ev {
                exported = true;
            }
        }
        if exported {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        exported && export_path.is_file(),
        "explicit Float32 GeoTIFF Export must succeed while Pause / Metered is engaged"
    );
    assert_eq!(
        tile_hits.load(Ordering::Acquire),
        0,
        "background basemap tiles must remain halted across all explicit user actions while paused"
    );

    // --- Phase C: Unpausing clears deferred state and resumes background streaming ---
    assert_eq!(scene.set_scene_clock_paused(false), Ok(true));
    let resume_deadline = Instant::now() + Duration::from_secs(6);
    let mut resumed_tl = false;
    let mut resumed_stats = false;
    let mut resumed_tiles = false;
    while Instant::now() < resume_deadline {
        let _ = scene.poll_io_events();
        let _ = scene.snapshot_for_frame(over_cog_camera, 320, 240, 1.0, false, false);
        if tile_hits.load(Ordering::Acquire) > 0 {
            resumed_tiles = true;
        }
        for s in scene.overlays().layer_summaries() {
            if s.id == tl_id
                && matches!(
                    &s.kind,
                    LayerSummaryKind::Timeline(tl)
                        if tl.epochs[tl.active_idx].load_state == TimelineEpochLoadState::Ready
                )
            {
                resumed_tl = true;
            }
            if s.id == layer_id
                && matches!(
                    &s.kind,
                    LayerSummaryKind::SingleRaster(sr)
                        if sr.scientific.as_ref().is_some_and(|sci| sci.stats.is_some())
                )
            {
                resumed_stats = true;
            }
        }
        if resumed_tl && resumed_stats && resumed_tiles {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        resumed_tiles,
        "unpausing must resume deferred background basemap tile streaming"
    );
    assert!(
        resumed_tl,
        "unpausing must resume deferred remote Timeline epoch"
    );
    assert!(
        resumed_stats,
        "unpausing must resume deferred background BandStats"
    );

    scene.begin_shutdown();
    storage.begin_shutdown();
    scene.close_uploads();
    scene.finish_shutdown();
    storage.finish_shutdown();
}

#[test]
fn warm_restart_catalog_mosaic_opens_and_renders_offline_with_zero_http() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use veldmap_core::clock::{SceneTemporalMode, UtcDate};
    use veldmap_core::geo::{Camera, wgs84_to_mgrs_tile};
    use veldmap_net::test_support::MockHttpResponse;
    use veldmap_net::{
        CatalogCacheStore, CatalogProvider, EarthSearchCatalogConfig, EarthSearchCatalogProvider,
        StacAuth, StacCatalogConfig, StacClient,
    };
    use veldmap_raster::test_support::build_tiled_f32_epsg4326_point_cog_bytes;

    use crate::layers::{CatalogMosaicLens, CatalogMosaicOpenRequest, LayerSummaryKind};
    use crate::stac::SqliteCatalogCacheStore;

    let tif_bytes = Arc::new(
        build_tiled_f32_epsg4326_point_cog_bytes(47, 10, 64, 32, |lat, lon| {
            ((lat - 47.0) * 100.0 + (lon - 10.0) * 10.0) as f32
        })
        .expect("build synthetic tiled COG"),
    );
    let center_mgrs = wgs84_to_mgrs_tile(47.5, 10.5).expect("center mgrs");
    let center_grid_code = format!("MGRS-{center_mgrs}");

    let http_hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&http_hits);
    let bytes_srv = Arc::clone(&tif_bytes);
    let grid_srv = center_grid_code.clone();
    let server = MockHttpServer::start_sync(move |req, _stop| {
        hits_srv.fetch_add(1, Ordering::SeqCst);
        if req.path().ends_with("/visual.tif") {
            return Some(serve_byte_range(
                &bytes_srv,
                req.header("range"),
                Some("\"s2-visual-e2e-v1\""),
            ));
        }
        if req.path().ends_with("/search") {
            let parsed: serde_json::Value =
                serde_json::from_str(&req.body_string()).unwrap_or(serde_json::Value::Null);
            let is_tier2 = parsed.get("ids").is_some();
            let matches_tile = parsed
                .get("query")
                .and_then(|q| q.get("grid:code"))
                .and_then(|g| g.get("eq"))
                .and_then(serde_json::Value::as_str)
                .is_some_and(|code| code == grid_srv);

            let features = if is_tier2 {
                serde_json::json!([{
                    "type": "Feature",
                    "id": "S2A_OFFLINE_E2E_1",
                    "collection": "sentinel-2-l2a",
                    "bbox": [10.0, 47.0, 11.0, 48.0],
                    "properties": {
                        "datetime": "2025-07-15T10:20:00Z",
                        "eo:cloud_cover": 2.0,
                        "s2:nodata_pixel_percentage": 0.0,
                        "grid:code": grid_srv
                    },
                    "assets": {
                        "visual": {
                            "href": format!("{}/visual.tif", req.base_url()),
                            "type": "image/tiff; application=geotiff; profile=cloud-optimized",
                            "roles": ["visual"]
                        }
                    }
                }])
            } else if matches_tile {
                serde_json::json!([{
                    "type": "Feature",
                    "id": "S2A_OFFLINE_E2E_1",
                    "collection": "sentinel-2-l2a",
                    "bbox": [10.0, 47.0, 11.0, 48.0],
                    "properties": {
                        "datetime": "2025-07-15T10:20:00Z",
                        "eo:cloud_cover": 2.0,
                        "s2:nodata_pixel_percentage": 0.0,
                        "grid:code": grid_srv
                    }
                }])
            } else {
                serde_json::json!([])
            };
            let body = serde_json::json!({
                "type": "FeatureCollection",
                "features": features
            })
            .to_string()
            .into_bytes();
            let mut resp = MockHttpResponse::status(200, "OK", body);
            resp.headers
                .push(("Content-Type".to_owned(), "application/geo+json".to_owned()));
            return Some(resp);
        }
        Some(MockHttpResponse::status(404, "Not Found", Vec::new()))
    });

    let dir = TestTempDir::new("scene-warm-offline-mosaic");
    let paths = StoragePaths::with_root(dir.path());
    let budget = MemoryBudget::default();
    let target_date = UtcDate::new(2025, 7, 15).expect("date");
    let camera = Camera::at(47.5, 10.5, 45_000.0);
    let endpoint = format!("http://{}/v1", server.addr());

    // --- Session 1 (Online): warm catalog_pages, stac_items, cog_headers, and tiles.sqlite3 ---
    {
        let wakeup: Wakeup = Arc::new(|| {});
        let mut storage = AppStorage::open(Arc::clone(&wakeup), Some(paths.clone()));
        let catalog_disk = storage.catalog_cache().expect("catalog cache");
        let tile_disk = storage.disk_cache().expect("tile cache");

        let mut scene = SceneState::new(
            storage.settings().basemap_config(),
            None,
            Some(Arc::clone(&tile_disk)),
            Some(Arc::clone(&catalog_disk)),
            wakeup,
            &budget,
            OfflinePolicy::Online,
        )
        .expect("online scene");

        let store: Arc<dyn CatalogCacheStore> =
            Arc::new(SqliteCatalogCacheStore::new(Arc::clone(&catalog_disk)));
        let provider: Arc<dyn CatalogProvider> = Arc::new(EarthSearchCatalogProvider::new(
            scene.net.as_ref().map(|n| StacClient::new(Arc::clone(n))),
            EarthSearchCatalogConfig {
                catalog: StacCatalogConfig {
                    endpoint: endpoint.clone(),
                    collection: "sentinel-2-l2a".to_owned(),
                    auth: StacAuth::None,
                },
                ..EarthSearchCatalogConfig::default()
            },
            Some(store),
        ));
        scene.set_catalog_provider(provider);
        let _ = scene.set_scene_clock_date(target_date);
        let _ = scene.set_scene_clock_mode(SceneTemporalMode::SinglePass);

        let layer_id = scene
            .open_catalog_mosaic(CatalogMosaicOpenRequest {
                lens: CatalogMosaicLens::TrueColor,
                qa_mask_enabled: false,
                ..CatalogMosaicOpenRequest::default()
            })
            .expect("open online mosaic");

        let deadline = Instant::now() + Duration::from_secs(8);
        let mut warmed = false;
        while Instant::now() < deadline {
            let _ = scene.poll_io_events();
            let _ = scene.snapshot_for_frame(camera, 640, 480, 1.0, false, false);
            let open_ready = scene.overlays().layer_summaries().into_iter().any(|s| {
                s.id == layer_id
                    && matches!(
                        s.kind,
                        LayerSummaryKind::CatalogMosaic(cm) if cm.visible_open_scenes >= 1
                    )
            });
            let tile_cached = tile_disk.stats().is_ok_and(|st| st.tile_count >= 1);
            if open_ready && tile_cached {
                warmed = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            warmed,
            "online session must open mosaic scene and persist at least one tile into tiles.sqlite3"
        );
        let cstats = catalog_disk.stats().expect("catalog stats");
        assert!(cstats.page_count >= 1, "catalog_pages must be populated");
        assert!(cstats.stac_item_count >= 1, "stac_items must be populated");
        assert!(
            cstats.cog_header_count >= 1,
            "cog_headers must be populated"
        );

        scene.begin_shutdown();
        storage.begin_shutdown();
        scene.close_uploads();
        scene.finish_shutdown();
        storage.finish_shutdown();
    }

    let hits_after_online = http_hits.load(Ordering::SeqCst);
    assert!(hits_after_online >= 3, "online warm-up must have used HTTP");

    // --- Session 2 (Warm Restart in RuntimeOffline): ZERO HTTP across all 4 tiers! ---
    {
        let wakeup: Wakeup = Arc::new(|| {});
        let mut storage = AppStorage::open(Arc::clone(&wakeup), Some(paths));
        let catalog_disk = storage.catalog_cache().expect("reopen catalog cache");
        let tile_disk = storage.disk_cache().expect("reopen tile cache");

        let mut scene = SceneState::new(
            storage.settings().basemap_config(),
            None,
            Some(tile_disk),
            Some(Arc::clone(&catalog_disk)),
            wakeup,
            &budget,
            OfflinePolicy::RuntimeOffline,
        )
        .expect("offline warm restart scene");
        assert!(scene.is_offline());

        let store: Arc<dyn CatalogCacheStore> =
            Arc::new(SqliteCatalogCacheStore::new(Arc::clone(&catalog_disk)));
        let provider: Arc<dyn CatalogProvider> = Arc::new(EarthSearchCatalogProvider::new(
            scene.net.as_ref().map(|n| StacClient::new(Arc::clone(n))),
            EarthSearchCatalogConfig {
                catalog: StacCatalogConfig {
                    endpoint,
                    collection: "sentinel-2-l2a".to_owned(),
                    auth: StacAuth::None,
                },
                ..EarthSearchCatalogConfig::default()
            },
            Some(store),
        ));
        scene.set_catalog_provider(provider);
        let _ = scene.set_scene_clock_date(target_date);
        let _ = scene.set_scene_clock_mode(SceneTemporalMode::SinglePass);

        let layer_id = scene
            .open_catalog_mosaic(CatalogMosaicOpenRequest {
                lens: CatalogMosaicLens::TrueColor,
                qa_mask_enabled: false,
                ..CatalogMosaicOpenRequest::default()
            })
            .expect("open offline mosaic");

        let deadline = Instant::now() + Duration::from_secs(8);
        let mut rendered_offline = false;
        while Instant::now() < deadline {
            let _ = scene.poll_io_events();
            let _ = scene.snapshot_for_frame(camera, 640, 480, 1.0, false, false);
            let open_ready = scene.overlays().layer_summaries().into_iter().any(|s| {
                s.id == layer_id
                    && matches!(
                        s.kind,
                        LayerSummaryKind::CatalogMosaic(cm) if cm.visible_open_scenes >= 1
                    )
            });
            let uploaded_overlay_tile = scene
                .pending_uploads
                .queued_keys_snapshot()
                .iter()
                .any(|k| k.source != SourceId::BUNDLED_BASEMAP);
            if open_ready && uploaded_overlay_tile {
                rendered_offline = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            rendered_offline,
            "warm offline restart must discover, hydrate, open COG IFDs, and queue cached tiles strictly from SQLite"
        );
        assert_eq!(
            http_hits.load(Ordering::SeqCst),
            hits_after_online,
            "warm offline restart must issue ZERO HTTP requests across all layers"
        );

        scene.begin_shutdown();
        storage.begin_shutdown();
        scene.close_uploads();
        scene.finish_shutdown();
        storage.finish_shutdown();
    }
}

#[test]
fn warm_restart_catalog_mosaic_opens_and_renders_air_gapped_with_no_net_context() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use veldmap_core::clock::{SceneTemporalMode, UtcDate};
    use veldmap_core::geo::{Camera, wgs84_to_mgrs_tile};
    use veldmap_net::test_support::MockHttpResponse;
    use veldmap_net::{
        CatalogCacheStore, CatalogProvider, EarthSearchCatalogConfig, EarthSearchCatalogProvider,
        StacAuth, StacCatalogConfig, StacClient,
    };
    use veldmap_raster::test_support::build_tiled_f32_epsg4326_point_cog_bytes;

    use crate::layers::{CatalogMosaicLens, CatalogMosaicOpenRequest, LayerSummaryKind};
    use crate::stac::SqliteCatalogCacheStore;

    let tif_bytes = Arc::new(
        build_tiled_f32_epsg4326_point_cog_bytes(47, 10, 64, 32, |lat, lon| {
            ((lat - 47.0) * 100.0 + (lon - 10.0) * 10.0) as f32
        })
        .expect("build synthetic tiled COG"),
    );
    let center_mgrs = wgs84_to_mgrs_tile(47.5, 10.5).expect("center mgrs");
    let center_grid_code = format!("MGRS-{center_mgrs}");

    let http_hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&http_hits);
    let bytes_srv = Arc::clone(&tif_bytes);
    let grid_srv = center_grid_code.clone();
    let server = MockHttpServer::start_sync(move |req, _stop| {
        hits_srv.fetch_add(1, Ordering::SeqCst);
        if req.path().ends_with("/visual.tif") {
            return Some(serve_byte_range(
                &bytes_srv,
                req.header("range"),
                Some("\"s2-airgap-e2e-v1\""),
            ));
        }
        if req.path().ends_with("/search") {
            let parsed: serde_json::Value =
                serde_json::from_str(&req.body_string()).unwrap_or(serde_json::Value::Null);
            let is_tier2 = parsed.get("ids").is_some();
            let matches_tile = parsed
                .get("query")
                .and_then(|q| q.get("grid:code"))
                .and_then(|g| g.get("eq"))
                .and_then(serde_json::Value::as_str)
                .is_some_and(|code| code == grid_srv);

            let features = if is_tier2 {
                serde_json::json!([{
                    "type": "Feature",
                    "id": "S2A_AIRGAP_E2E_1",
                    "collection": "sentinel-2-l2a",
                    "bbox": [10.0, 47.0, 11.0, 48.0],
                    "properties": {
                        "datetime": "2025-07-15T10:20:00Z",
                        "eo:cloud_cover": 2.0,
                        "s2:nodata_pixel_percentage": 0.0,
                        "grid:code": grid_srv
                    },
                    "assets": {
                        "visual": {
                            "href": format!("{}/visual.tif", req.base_url()),
                            "type": "image/tiff; application=geotiff; profile=cloud-optimized",
                            "roles": ["visual"]
                        }
                    }
                }])
            } else if matches_tile {
                serde_json::json!([{
                    "type": "Feature",
                    "id": "S2A_AIRGAP_E2E_1",
                    "collection": "sentinel-2-l2a",
                    "bbox": [10.0, 47.0, 11.0, 48.0],
                    "properties": {
                        "datetime": "2025-07-15T10:20:00Z",
                        "eo:cloud_cover": 2.0,
                        "s2:nodata_pixel_percentage": 0.0,
                        "grid:code": grid_srv
                    }
                }])
            } else {
                serde_json::json!([])
            };
            let body = serde_json::json!({
                "type": "FeatureCollection",
                "features": features
            })
            .to_string()
            .into_bytes();
            let mut resp = MockHttpResponse::status(200, "OK", body);
            resp.headers
                .push(("Content-Type".to_owned(), "application/geo+json".to_owned()));
            return Some(resp);
        }
        Some(MockHttpResponse::status(404, "Not Found", Vec::new()))
    });

    let dir = TestTempDir::new("scene-warm-airgap-mosaic");
    let paths = StoragePaths::with_root(dir.path());
    let budget = MemoryBudget::default();
    let target_date = UtcDate::new(2025, 7, 15).expect("date");
    let camera = Camera::at(47.5, 10.5, 45_000.0);
    let endpoint = format!("http://{}/v1", server.addr());

    // --- Session 1 (Online): populate catalog_pages, stac_items, cog_headers, tiles.sqlite3 ---
    {
        let wakeup: Wakeup = Arc::new(|| {});
        let mut storage = AppStorage::open(Arc::clone(&wakeup), Some(paths.clone()));
        let catalog_disk = storage.catalog_cache().expect("catalog cache");
        let tile_disk = storage.disk_cache().expect("tile cache");

        let mut scene = SceneState::new(
            storage.settings().basemap_config(),
            None,
            Some(Arc::clone(&tile_disk)),
            Some(Arc::clone(&catalog_disk)),
            wakeup,
            &budget,
            OfflinePolicy::Online,
        )
        .expect("online scene");

        let store: Arc<dyn CatalogCacheStore> =
            Arc::new(SqliteCatalogCacheStore::new(Arc::clone(&catalog_disk)));
        let provider: Arc<dyn CatalogProvider> = Arc::new(EarthSearchCatalogProvider::new(
            scene.net.as_ref().map(|n| StacClient::new(Arc::clone(n))),
            EarthSearchCatalogConfig {
                catalog: StacCatalogConfig {
                    endpoint: endpoint.clone(),
                    collection: "sentinel-2-l2a".to_owned(),
                    auth: StacAuth::None,
                },
                ..EarthSearchCatalogConfig::default()
            },
            Some(store),
        ));
        scene.set_catalog_provider(provider);
        let _ = scene.set_scene_clock_date(target_date);
        let _ = scene.set_scene_clock_mode(SceneTemporalMode::SinglePass);

        let layer_id = scene
            .open_catalog_mosaic(CatalogMosaicOpenRequest {
                lens: CatalogMosaicLens::TrueColor,
                qa_mask_enabled: false,
                ..CatalogMosaicOpenRequest::default()
            })
            .expect("open online mosaic");

        let deadline = Instant::now() + Duration::from_secs(8);
        let mut warmed = false;
        while Instant::now() < deadline {
            let _ = scene.poll_io_events();
            let _ = scene.snapshot_for_frame(camera, 640, 480, 1.0, false, false);
            let open_ready = scene.overlays().layer_summaries().into_iter().any(|s| {
                s.id == layer_id
                    && matches!(
                        s.kind,
                        LayerSummaryKind::CatalogMosaic(cm) if cm.visible_open_scenes >= 1
                    )
            });
            let tile_cached = tile_disk.stats().is_ok_and(|st| st.tile_count >= 1);
            if open_ready && tile_cached {
                warmed = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(warmed, "online warm-up must populate all 4 cache tiers");

        scene.begin_shutdown();
        storage.begin_shutdown();
        scene.close_uploads();
        scene.finish_shutdown();
        storage.finish_shutdown();
    }

    let hits_after_online = http_hits.load(Ordering::SeqCst);
    assert!(hits_after_online >= 3, "online warm-up must have used HTTP");

    // --- Session 2 (Warm Restart in `--offline` AirGapped mode: net == None!) ---
    {
        let wakeup: Wakeup = Arc::new(|| {});
        let mut storage = AppStorage::open(Arc::clone(&wakeup), Some(paths));
        let catalog_disk = storage.catalog_cache().expect("reopen catalog cache");
        let tile_disk = storage.disk_cache().expect("reopen tile cache");

        let mut scene = SceneState::new(
            storage.settings().basemap_config(),
            None,
            Some(tile_disk),
            Some(Arc::clone(&catalog_disk)),
            wakeup,
            &budget,
            OfflinePolicy::AirGapped,
        )
        .expect("air-gapped warm restart scene");
        assert!(
            !scene.has_net_context(),
            "AirGapped warm restart must NEVER construct NetContext or Tokio"
        );
        assert!(scene.is_offline());
        assert!(scene.is_offline_locked());

        let store: Arc<dyn CatalogCacheStore> =
            Arc::new(SqliteCatalogCacheStore::new(Arc::clone(&catalog_disk)));
        let provider: Arc<dyn CatalogProvider> = Arc::new(EarthSearchCatalogProvider::new(
            None,
            EarthSearchCatalogConfig {
                catalog: StacCatalogConfig {
                    endpoint,
                    collection: "sentinel-2-l2a".to_owned(),
                    auth: StacAuth::None,
                },
                ..EarthSearchCatalogConfig::default()
            },
            Some(store),
        ));
        scene.set_catalog_provider(provider);
        let _ = scene.set_scene_clock_date(target_date);
        let _ = scene.set_scene_clock_mode(SceneTemporalMode::SinglePass);

        let layer_id = scene
            .open_catalog_mosaic(CatalogMosaicOpenRequest {
                lens: CatalogMosaicLens::TrueColor,
                qa_mask_enabled: false,
                ..CatalogMosaicOpenRequest::default()
            })
            .expect("open air-gapped mosaic");

        let deadline = Instant::now() + Duration::from_secs(8);
        let mut rendered_airgap = false;
        while Instant::now() < deadline {
            let _ = scene.poll_io_events();
            let _ = scene.snapshot_for_frame(camera, 640, 480, 1.0, false, false);
            let ticks_and_scene_ready = scene.overlays().layer_summaries().into_iter().any(|s| {
                s.id == layer_id
                    && matches!(
                        s.kind,
                        LayerSummaryKind::CatalogMosaic(cm)
                            if !cm.discovered_ticks.is_empty() && cm.visible_open_scenes >= 1
                    )
            });
            let uploaded_overlay_tile = scene
                .pending_uploads
                .queued_keys_snapshot()
                .iter()
                .any(|k| k.source != SourceId::BUNDLED_BASEMAP);
            if ticks_and_scene_ready && uploaded_overlay_tile {
                rendered_airgap = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            rendered_airgap,
            "AirGapped warm restart (net=None) must discover ticks, hydrate items, open cached COG IFDs, and queue tiles.sqlite3 tiles with zero NetContext"
        );
        assert_eq!(
            http_hits.load(Ordering::SeqCst),
            hits_after_online,
            "AirGapped warm restart must issue ZERO HTTP requests"
        );

        // Scrubbing to an uncached month in AirGapped mode must settle cleanly
        // without panicking or spinning.
        let uncached_date = UtcDate::new(2024, 1, 15).expect("uncached date");
        let _ = scene.set_scene_clock_date(uncached_date);
        for _ in 0..5 {
            let _ = scene.poll_io_events();
            let _ = scene.snapshot_for_frame(camera, 640, 480, 1.0, false, false);
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(http_hits.load(Ordering::SeqCst), hits_after_online);

        scene.begin_shutdown();
        storage.begin_shutdown();
        scene.close_uploads();
        scene.finish_shutdown();
        storage.finish_shutdown();
    }
}

#[test]
fn bare_basemap_click_does_not_open_point_readout_while_alt_click_and_vector_hit_do() {
    use veldmap_core::geo::{GeoPoint, Polygon, Ring};

    let dir = TestTempDir::new("scene-bare-basemap-click-inspect");
    let paths = StoragePaths::with_root(dir.path());
    let wakeup: Wakeup = Arc::new(|| {});
    let mut storage = AppStorage::open(Arc::clone(&wakeup), Some(paths));
    let budget = MemoryBudget::default();
    let mut scene = SceneState::new(
        storage.settings().basemap_config(),
        None,
        storage.disk_cache(),
        storage.catalog_cache(),
        wakeup,
        &budget,
        OfflinePolicy::AirGapped,
    )
    .expect("scene init");

    let pt = GeoPoint::new(47.235, 39.715);

    // 1. Plain click on bare basemap (zero raster/vector hits) must NOT spawn Point Readout.
    assert!(
        !scene.start_click_inspect_if_hit(pt, 500.0, None, false),
        "plain click on bare basemap must return false"
    );
    assert!(
        scene.click_inspect_state().is_none(),
        "bare basemap click must not populate click_inspect_state"
    );

    // 2. Explicit Alt+Click (`open_if_empty == true`) DOES open Point Readout on bare basemap.
    assert!(
        scene.start_click_inspect_if_hit(pt, 500.0, None, true),
        "Alt+Click must explicitly open Point Readout"
    );
    assert!(scene.click_inspect_state().is_some());

    // 3. Subsequent plain click on bare basemap dismisses the open Point Readout cleanly.
    assert!(!scene.start_click_inspect_if_hit(pt, 500.0, None, false));
    assert!(
        scene.click_inspect_state().is_none(),
        "plain bare-basemap click must dismiss any open Point Readout"
    );

    // 4. Plain click hitting a visible vector polygon DOES open Point Readout with the hit!
    let poly = Polygon {
        exterior: Ring {
            points: vec![
                GeoPoint::new(47.20, 39.68),
                GeoPoint::new(47.20, 39.76),
                GeoPoint::new(47.28, 39.76),
                GeoPoint::new(47.28, 39.68),
                GeoPoint::new(47.20, 39.68),
            ],
        },
        holes: Vec::new(),
    };
    let _ = scene.add_drawn_polygon_aoi(veldmap_core::geo::GeoJsonGeometry::Polygon(poly));
    assert!(
        scene.start_click_inspect_if_hit(pt, 500.0, None, false),
        "plain click hitting a vector polygon must open Point Readout"
    );
    let (_, _, vectors) = scene
        .click_inspect_state()
        .expect("Point Readout must be open on vector hit");
    assert_eq!(vectors.len(), 1);

    scene.begin_shutdown();
    storage.begin_shutdown();
    scene.close_uploads();
    scene.finish_shutdown();
    storage.finish_shutdown();
}

#[test]
fn warm_restart_dem_mosaic_opens_and_renders_air_gapped_and_runtime_offline_with_zero_http() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use veldmap_core::geo::Camera;
    use veldmap_net::test_support::MockHttpResponse;
    use veldmap_raster::test_support::build_tiled_f32_epsg4326_point_cog_bytes;

    use crate::layers::{DemMosaicOpenRequest, GeocellCoord, LayerSummaryKind};

    let n47_e010 = Arc::new(
        build_tiled_f32_epsg4326_point_cog_bytes(47, 10, 64, 32, |lat, lon| {
            (1200.0 + (lat - 47.0) * 500.0 + (lon - 10.0) * 200.0) as f32
        })
        .expect("build N47 E010 synthetic DEM COG"),
    );
    let n46_e008 = Arc::new(
        build_tiled_f32_epsg4326_point_cog_bytes(46, 8, 64, 32, |lat, lon| {
            (1800.0 + (lat - 46.0) * 400.0 + (lon - 8.0) * 150.0) as f32
        })
        .expect("build N46 E008 synthetic DEM COG"),
    );
    let n44_e005 = Arc::new(
        build_tiled_f32_epsg4326_point_cog_bytes(44, 5, 64, 32, |lat, lon| {
            (900.0 + (lat - 44.0) * 300.0 + (lon - 5.0) * 100.0) as f32
        })
        .expect("build N44 E005 synthetic DEM COG"),
    );

    let url_suffix = |lat: i16, lon: i16| {
        GeocellCoord::new(lat, lon)
            .expect("valid geocell")
            .cop_dem_glo30_url("")
    };
    let path_n47_e010 = url_suffix(47, 10);
    let path_n46_e008 = url_suffix(46, 8);
    let path_n44_e005 = url_suffix(44, 5);

    let http_hits = Arc::new(AtomicUsize::new(0));
    let n47_hits = Arc::new(AtomicUsize::new(0));
    let n44_hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&http_hits);
    let n47_hits_srv = Arc::clone(&n47_hits);
    let n44_hits_srv = Arc::clone(&n44_hits);
    let b47_srv = Arc::clone(&n47_e010);
    let b46_srv = Arc::clone(&n46_e008);
    let b44_srv = Arc::clone(&n44_e005);
    let p47_srv = path_n47_e010;
    let p46_srv = path_n46_e008;
    let p44_srv = path_n44_e005;

    let server = MockHttpServer::start_sync(move |req, _stop| {
        hits_srv.fetch_add(1, Ordering::SeqCst);
        let p = req.path();
        if p == p47_srv {
            n47_hits_srv.fetch_add(1, Ordering::SeqCst);
            return Some(serve_byte_range(
                &b47_srv,
                req.header("range"),
                Some("\"cop-dem-n47e010-v1\""),
            ));
        }
        if p == p46_srv {
            return Some(serve_byte_range(
                &b46_srv,
                req.header("range"),
                Some("\"cop-dem-n46e008-v1\""),
            ));
        }
        if p == p44_srv {
            n44_hits_srv.fetch_add(1, Ordering::SeqCst);
            return Some(serve_byte_range(
                &b44_srv,
                req.header("range"),
                Some("\"cop-dem-n44e005-v1\""),
            ));
        }
        Some(MockHttpResponse::status(404, "Not Found", Vec::new()))
    });

    let dir = TestTempDir::new("scene-warm-offline-dem-mosaic");
    let paths = StoragePaths::with_root(dir.path());
    let budget = MemoryBudget::default();
    let base_url = server.base_url();
    let cam_cached = Camera::at(47.5, 10.5, 45_000.0);
    let cam_uncached_airgap = Camera::at(45.5, 6.5, 45_000.0);
    let cam_uncached_runtime = Camera::at(46.5, 8.5, 45_000.0);
    let cam_uncached_paused = Camera::at(44.5, 5.5, 45_000.0);

    let make_dem_req = || DemMosaicOpenRequest {
        custom_base_url: Some(base_url.clone()),
        ..DemMosaicOpenRequest::cop_dem_glo30()
    };

    // --- Session 1 (Online): warm `cog_headers` and `tiles.sqlite3` for N47 E010 ---
    {
        let wakeup: Wakeup = Arc::new(|| {});
        let mut storage = AppStorage::open(Arc::clone(&wakeup), Some(paths.clone()));
        let catalog_disk = storage.catalog_cache().expect("catalog cache");
        let tile_disk = storage.disk_cache().expect("tile cache");

        let mut scene = SceneState::new(
            storage.settings().basemap_config(),
            None,
            Some(Arc::clone(&tile_disk)),
            Some(Arc::clone(&catalog_disk)),
            wakeup,
            &budget,
            OfflinePolicy::Online,
        )
        .expect("online scene");

        let layer_id = scene
            .open_dem_mosaic(make_dem_req())
            .expect("open online dem mosaic");

        let deadline = Instant::now() + Duration::from_secs(8);
        let mut warmed = false;
        while Instant::now() < deadline {
            let _ = scene.poll_io_events();
            let _ = scene.snapshot_for_frame(cam_cached, 640, 480, 1.0, false, false);
            let open_ready = scene.overlays().layer_summaries().into_iter().any(|s| {
                s.id == layer_id
                    && matches!(
                        s.kind,
                        LayerSummaryKind::DemMosaic(dm) if dm.visible_open_geocells >= 1
                    )
            });
            let tile_cached = tile_disk.stats().is_ok_and(|st| st.tile_count >= 1);
            if open_ready && tile_cached {
                warmed = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            warmed,
            "online session must open COP-DEM geocell and persist at least one tile into tiles.sqlite3"
        );
        let cstats = catalog_disk.stats().expect("catalog stats");
        assert!(
            cstats.cog_header_count >= 1,
            "cog_headers must be populated by online DemMosaic open"
        );

        scene.begin_shutdown();
        storage.begin_shutdown();
        scene.close_uploads();
        scene.finish_shutdown();
        storage.finish_shutdown();
    }

    let hits_after_online = http_hits.load(Ordering::SeqCst);
    assert!(
        hits_after_online >= 1,
        "online DEM warm-up must have used HTTP"
    );

    // --- Session 2 (Warm Restart in `--offline` AirGapped mode: net == None!) ---
    {
        let wakeup: Wakeup = Arc::new(|| {});
        let mut storage = AppStorage::open(Arc::clone(&wakeup), Some(paths.clone()));
        let catalog_disk = storage.catalog_cache().expect("reopen catalog cache");
        let tile_disk = storage.disk_cache().expect("reopen tile cache");

        let mut scene = SceneState::new(
            storage.settings().basemap_config(),
            None,
            Some(tile_disk),
            Some(catalog_disk),
            wakeup,
            &budget,
            OfflinePolicy::AirGapped,
        )
        .expect("air-gapped warm restart scene");
        assert!(
            !scene.has_net_context(),
            "AirGapped warm restart must NEVER construct NetContext"
        );
        assert!(scene.is_offline());

        let layer_id = scene
            .open_dem_mosaic(make_dem_req())
            .expect("open air-gapped dem mosaic");

        // Cached geocell N47 E010 must open from `cog_headers` and queue tile upload from `tiles.sqlite3` with 0 HTTP!
        let deadline = Instant::now() + Duration::from_secs(8);
        let mut rendered_airgap = false;
        while Instant::now() < deadline {
            let _ = scene.poll_io_events();
            let _ = scene.snapshot_for_frame(cam_cached, 640, 480, 1.0, false, false);
            let open_ready = scene.overlays().layer_summaries().into_iter().any(|s| {
                s.id == layer_id
                    && matches!(
                        s.kind,
                        LayerSummaryKind::DemMosaic(dm)
                            if dm.visible_open_geocells >= 1 && dm.is_offline && dm.failed_geocells == 0
                    )
            });
            let uploaded_dem_tile = scene
                .pending_uploads
                .queued_keys_snapshot()
                .iter()
                .any(|k| k.source != SourceId::BUNDLED_BASEMAP);
            if open_ready && uploaded_dem_tile {
                rendered_airgap = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            rendered_airgap,
            "AirGapped warm restart (net=None) must open cached DEM geocell from cog_headers and queue tiles.sqlite3 tiles"
        );
        assert_eq!(
            http_hits.load(Ordering::SeqCst),
            hits_after_online,
            "AirGapped DEM warm restart must issue ZERO HTTP requests"
        );

        // Panning to an uncached geocell under AirGapped must settle into `offline_missed`
        // (0 loading, 0 failed, 0 visible open, is_offline=true) with 0 HTTP and zero spinning.
        let miss_deadline = Instant::now() + Duration::from_secs(5);
        let mut settled_miss = false;
        while Instant::now() < miss_deadline {
            let _ = scene.poll_io_events();
            let _ = scene.snapshot_for_frame(cam_uncached_airgap, 640, 480, 1.0, false, false);
            let settled = scene.overlays().layer_summaries().into_iter().any(|s| {
                s.id == layer_id
                    && matches!(
                        s.kind,
                        LayerSummaryKind::DemMosaic(dm)
                            if dm.visible_geocells >= 1
                                && dm.visible_open_geocells == 0
                                && dm.loading_geocells == 0
                                && dm.failed_geocells == 0
                                && dm.is_offline
                    )
            });
            if settled {
                settled_miss = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            settled_miss,
            "uncached AirGapped DEM geocell must settle cleanly into offline_missed without errors or stuck loading"
        );
        // Pump several more frames to ensure `offline_missed` suppresses re-spawns.
        for _ in 0..4 {
            let _ = scene.poll_io_events();
            let _ = scene.snapshot_for_frame(cam_uncached_airgap, 640, 480, 1.0, false, false);
            let still_idle = scene.overlays().layer_summaries().into_iter().any(|s| {
                s.id == layer_id
                    && matches!(
                        s.kind,
                        LayerSummaryKind::DemMosaic(dm) if dm.loading_geocells == 0
                    )
            });
            assert!(
                still_idle,
                "offline_missed must prevent per-frame re-spawning while offline"
            );
            std::thread::sleep(Duration::from_millis(15));
        }
        assert_eq!(http_hits.load(Ordering::SeqCst), hits_after_online);

        scene.begin_shutdown();
        storage.begin_shutdown();
        scene.close_uploads();
        scene.finish_shutdown();
        storage.finish_shutdown();
    }

    // --- Session 3 (Warm Restart in RuntimeOffline -> Online -> Pause/Metered -> Resume) ---
    {
        let wakeup: Wakeup = Arc::new(|| {});
        let mut storage = AppStorage::open(Arc::clone(&wakeup), Some(paths));
        let catalog_disk = storage.catalog_cache().expect("reopen catalog cache");
        let tile_disk = storage.disk_cache().expect("reopen tile cache");

        let mut scene = SceneState::new(
            storage.settings().basemap_config(),
            None,
            Some(tile_disk),
            Some(catalog_disk),
            wakeup,
            &budget,
            OfflinePolicy::RuntimeOffline,
        )
        .expect("runtime offline warm restart scene");
        assert!(scene.has_net_context());
        assert!(scene.is_offline());

        let layer_id = scene
            .open_dem_mosaic(make_dem_req())
            .expect("open runtime-offline dem mosaic");

        // 1. Warm cached N47 E010 opens and queues tiles.sqlite3 tiles with ZERO HTTP.
        let deadline = Instant::now() + Duration::from_secs(8);
        let mut rendered_offline = false;
        while Instant::now() < deadline {
            let _ = scene.poll_io_events();
            let _ = scene.snapshot_for_frame(cam_cached, 640, 480, 1.0, false, false);
            let open_ready = scene.overlays().layer_summaries().into_iter().any(|s| {
                s.id == layer_id
                    && matches!(
                        s.kind,
                        LayerSummaryKind::DemMosaic(dm)
                            if dm.visible_open_geocells >= 1 && dm.is_offline && dm.failed_geocells == 0
                    )
            });
            let uploaded_dem_tile = scene
                .pending_uploads
                .queued_keys_snapshot()
                .iter()
                .any(|k| k.source != SourceId::BUNDLED_BASEMAP);
            if open_ready && uploaded_dem_tile {
                rendered_offline = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            rendered_offline,
            "RuntimeOffline warm restart must open cached DEM geocell and queue tiles.sqlite3 tiles"
        );
        assert_eq!(
            http_hits.load(Ordering::SeqCst),
            hits_after_online,
            "RuntimeOffline warm restart must issue ZERO HTTP requests"
        );

        // 2. Pan to uncached N46 E008 while still RuntimeOffline -> settles cleanly in offline_missed (0 HTTP).
        let miss_deadline = Instant::now() + Duration::from_secs(5);
        let mut runtime_miss_settled = false;
        while Instant::now() < miss_deadline {
            let _ = scene.poll_io_events();
            let _ = scene.snapshot_for_frame(cam_uncached_runtime, 640, 480, 1.0, false, false);
            let settled = scene.overlays().layer_summaries().into_iter().any(|s| {
                s.id == layer_id
                    && matches!(
                        s.kind,
                        LayerSummaryKind::DemMosaic(dm)
                            if dm.visible_geocells >= 1
                                && dm.visible_open_geocells == 0
                                && dm.loading_geocells == 0
                                && dm.failed_geocells == 0
                                && dm.is_offline
                    )
            });
            if settled {
                runtime_miss_settled = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            runtime_miss_settled,
            "RuntimeOffline uncached geocell must settle cleanly into offline_missed"
        );
        assert_eq!(http_hits.load(Ordering::SeqCst), hits_after_online);

        // 3. Switch Offline -> Online WITHOUT moving the camera: `clear_offline_misses()`
        //    automatically opens N46 E008 over HTTP!
        assert_eq!(scene.set_offline_mode(false), Ok(true));
        let online_deadline = Instant::now() + Duration::from_secs(8);
        let mut recovered_online = false;
        while Instant::now() < online_deadline {
            let _ = scene.poll_io_events();
            let _ = scene.snapshot_for_frame(cam_uncached_runtime, 640, 480, 1.0, false, false);
            let open_ready = scene.overlays().layer_summaries().into_iter().any(|s| {
                s.id == layer_id
                    && matches!(
                        s.kind,
                        LayerSummaryKind::DemMosaic(dm)
                            if dm.visible_open_geocells >= 1 && !dm.is_offline
                    )
            });
            if open_ready {
                recovered_online = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            recovered_online,
            "returning Online must clear offline_missed and open deferred DEM geocell automatically"
        );

        // 4. Engage Pause / Metered: a fresh DemMosaic over cached N47 E010 opens from
        //    `cog_headers` with 0 HTTP, while uncached N44 E005 settles cleanly into
        //    `offline_missed` with 0 HTTP and `auto_stream_paused = true`, then unpausing
        //    automatically fetches N44 E005.
        assert_eq!(scene.set_scene_clock_paused(true), Ok(true));
        let n47_before_pause = n47_hits.load(Ordering::SeqCst);
        let paused_layer_id = scene
            .open_dem_mosaic(make_dem_req())
            .expect("open paused dem mosaic");
        let paused_cache_deadline = Instant::now() + Duration::from_secs(5);
        let mut paused_cache_opened = false;
        while Instant::now() < paused_cache_deadline {
            let _ = scene.poll_io_events();
            let _ = scene.snapshot_for_frame(cam_cached, 640, 480, 1.0, false, false);
            let open_ready = scene.overlays().layer_summaries().into_iter().any(|s| {
                s.id == paused_layer_id
                    && matches!(
                        s.kind,
                        LayerSummaryKind::DemMosaic(dm)
                            if dm.visible_open_geocells >= 1 && dm.auto_stream_paused
                    )
            });
            if open_ready {
                paused_cache_opened = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            paused_cache_opened,
            "Pause/Metered DemMosaic must still open cached geocells from cog_headers"
        );
        assert_eq!(
            n47_hits.load(Ordering::SeqCst),
            n47_before_pause,
            "Pause/Metered cached DEM open must issue ZERO HTTP requests for N47 E010"
        );

        let pause_miss_deadline = Instant::now() + Duration::from_secs(5);
        let mut paused_miss_settled = false;
        while Instant::now() < pause_miss_deadline {
            let _ = scene.poll_io_events();
            let _ = scene.snapshot_for_frame(cam_uncached_paused, 640, 480, 1.0, false, false);
            let settled = scene.overlays().layer_summaries().into_iter().any(|s| {
                s.id == layer_id
                    && matches!(
                        s.kind,
                        LayerSummaryKind::DemMosaic(dm)
                            if dm.visible_geocells >= 1
                                && dm.visible_open_geocells == 0
                                && dm.loading_geocells == 0
                                && dm.failed_geocells == 0
                                && dm.auto_stream_paused
                    )
            });
            if settled {
                paused_miss_settled = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            paused_miss_settled,
            "Pause/Metered uncached DEM geocell must settle cleanly into offline_missed"
        );
        assert_eq!(
            n44_hits.load(Ordering::SeqCst),
            0,
            "Pause/Metered uncached DEM geocell must issue ZERO HTTP requests"
        );

        assert_eq!(scene.set_scene_clock_paused(false), Ok(true));
        let unpause_deadline = Instant::now() + Duration::from_secs(8);
        let mut recovered_unpause = false;
        while Instant::now() < unpause_deadline {
            let _ = scene.poll_io_events();
            let _ = scene.snapshot_for_frame(cam_uncached_paused, 640, 480, 1.0, false, false);
            let open_ready = scene.overlays().layer_summaries().into_iter().any(|s| {
                s.id == layer_id
                    && matches!(
                        s.kind,
                        LayerSummaryKind::DemMosaic(dm)
                            if dm.visible_open_geocells >= 1 && !dm.auto_stream_paused
                    )
            });
            if open_ready {
                recovered_unpause = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            recovered_unpause,
            "unpausing Pause/Metered must clear offline_missed and open deferred DEM geocell"
        );

        scene.begin_shutdown();
        storage.begin_shutdown();
        scene.close_uploads();
        scene.finish_shutdown();
        storage.finish_shutdown();
    }
}
