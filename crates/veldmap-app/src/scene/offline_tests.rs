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
        storage.catalog_cache(),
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
            is_scl: false,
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
                    is_scl: false,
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
    initial.gibs_date = "2024-06-01".to_owned();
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

    // Explicit provenance mode toggle works cleanly.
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
fn runtime_offline_to_online_while_paused_attaches_net_without_leaking_background_tiles() {
    use crate::storage::settings::{XyzProfile, XyzSettings};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};
    use veldmap_core::geo::Camera;
    use veldmap_net::test_support::{MockHttpResponse, MockHttpServer};

    let tile_hits = Arc::new(AtomicUsize::new(0));
    let geocode_hits = Arc::new(AtomicUsize::new(0));
    let tile_hits_srv = Arc::clone(&tile_hits);
    let geocode_hits_srv = Arc::clone(&geocode_hits);
    let png_bytes =
        Arc::new(veldmap_raster::encode_png_rgba8(2, 2, &[255; 16]).expect("encode 2x2 png"));
    let server = MockHttpServer::start_sync(move |req, _stop| {
        if req.path_and_query.starts_with("/tiles/") {
            tile_hits_srv.fetch_add(1, Ordering::AcqRel);
            Some(MockHttpResponse {
                status: 200,
                reason: "OK".to_owned(),
                headers: vec![("Content-Type".to_owned(), "image/png".to_owned())],
                body: (*png_bytes).clone(),
            })
        } else if req.path_and_query.starts_with("/search") {
            geocode_hits_srv.fetch_add(1, Ordering::AcqRel);
            let body = r#"[{"display_name":"Bern, Switzerland","lat":"46.9480","lon":"7.4474","class":"place","type":"city","boundingbox":["46.90","47.00","7.35","7.55"]}]"#;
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

    let dir = TestTempDir::new("scene-offline-pause-combo");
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

    // 1. AirGapped ignores Pause / Metered and never constructs NetContext.
    let mut airgap = SceneState::new(
        storage.settings().basemap_config(),
        None,
        storage.disk_cache(),
        storage.catalog_cache(),
        Arc::clone(&wakeup),
        &budget,
        OfflinePolicy::AirGapped,
    )
    .expect("airgap init");
    assert_eq!(airgap.set_scene_clock_paused(true), Ok(false));
    assert!(!airgap.has_net_context());
    airgap.begin_shutdown();
    airgap.close_uploads();
    airgap.finish_shutdown();

    // 2. RuntimeOffline + Pause/Metered: switching Offline Mode OFF while Paused
    //    must attach NetContext cleanly with `streaming_paused` applied BEFORE
    //    `sync_pipeline_specs()` (zero leaked background tiles) while immediately
    //    enabling explicit user actions (e.g. Enter-only Geocode).
    let mut scene = SceneState::new(
        storage.settings().basemap_config(),
        None,
        storage.disk_cache(),
        storage.catalog_cache(),
        wakeup,
        &budget,
        OfflinePolicy::RuntimeOffline,
    )
    .expect("runtime offline init");
    assert!(!scene.has_net_context());
    assert_eq!(scene.set_scene_clock_paused(true), Ok(true));
    assert!(!scene.has_net_context());

    assert_eq!(scene.set_offline_mode(false), Ok(true));
    assert!(
        scene.has_net_context(),
        "switching RuntimeOffline -> Online while paused must lazily attach NetContext"
    );
    assert!(!scene.is_offline());
    assert!(scene.basemap.status_snapshot().streaming_paused);
    assert!(!scene.basemap.status_snapshot().offline_mode);

    let camera = Camera::at(46.948, 7.447, 4_000_000.0);
    let _ = scene.snapshot_for_frame(camera, 320, 240, 1.0, false);
    std::thread::sleep(Duration::from_millis(120));
    assert_eq!(
        tile_hits.load(Ordering::Acquire),
        0,
        "attaching NetContext while Pause/Metered is engaged must leak 0 background tile fetches"
    );

    // Explicit Enter-only Geocode must succeed immediately while paused!
    let geocode_cfg = veldmap_net::GeocodeConfig {
        enabled: true,
        base_url: server.base_url(),
        user_agent: "VeldMap-Test/0.5".to_owned(),
        ..veldmap_net::GeocodeConfig::default()
    };
    assert!(scene.submit_online_geocode("Bern", geocode_cfg));
    let geo_deadline = Instant::now() + Duration::from_secs(3);
    while scene.geocoder().results_for_query("Bern").is_empty() && Instant::now() < geo_deadline {
        let _ = scene.poll_io_events();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        scene.geocoder().results_for_query("Bern").len(),
        1,
        "explicit Enter-only geocode must succeed while Pause/Metered is active"
    );
    assert_eq!(geocode_hits.load(Ordering::Acquire), 1);
    assert_eq!(
        tile_hits.load(Ordering::Acquire),
        0,
        "background tiles must remain halted while explicit geocode runs"
    );

    // 3. Unpausing must clear `streaming_paused` and resume basemap tiles cleanly.
    assert_eq!(scene.set_scene_clock_paused(false), Ok(true));
    assert!(!scene.basemap.status_snapshot().streaming_paused);
    let tile_deadline = Instant::now() + Duration::from_secs(3);
    while tile_hits.load(Ordering::Acquire) == 0 && Instant::now() < tile_deadline {
        let _ = scene.snapshot_for_frame(camera, 320, 240, 1.0, false);
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        tile_hits.load(Ordering::Acquire) > 0,
        "unpausing must resume background basemap tile streaming"
    );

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
    let _ = scene.snapshot_for_frame(over_cog_camera, 320, 240, 1.0, false);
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
                is_scl: false,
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
            is_scl: false,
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
        let _ = scene.snapshot_for_frame(over_cog_camera, 320, 240, 1.0, false);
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
    let _ = scene.snapshot_for_frame(over_cog_camera, 320, 240, 1.0, false);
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
                    is_scl: false,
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
        let _ = scene.snapshot_for_frame(over_cog_camera, 320, 240, 1.0, false);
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
