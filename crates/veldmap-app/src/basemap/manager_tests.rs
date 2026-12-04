use std::collections::HashSet;

use veldmap_core::budget::MemoryBudget;
use veldmap_core::geo::Camera;
use veldmap_core::tile::{
    DecodedTile, GlobeScheme, PixelFormat, TilePriority, TileScheme, traverse,
};
use veldmap_net::test_support::decode_completion_channel;
use veldmap_net::{DecodeFailure, DecodeRequest, NetConfig, NetContext};
use veldmap_raster::{DecodePool, DecodePoolConfig, TwoLaneDecodePool, TwoLaneDecodePoolConfig};
use veldmap_storage::StoragePaths;
use veldmap_storage::test_support::TestTempDir;

use super::super::adapters::RasterDecodeExecutor;
use super::super::policy::{bundled_tile_key, source_tile_key};
use super::super::{XyzOverlayEdit, XyzOverlayOpenSpec};
use super::*;
use crate::storage::AppStorage;
use crate::storage::settings::{AppSettings, XyzProfile};

struct BasemapTestHarness {
    _root: Option<TestTempDir>,
    storage: Option<AppStorage>,
    net: Option<Arc<NetContext>>,
    pending: PendingUploads,
    tx: UploadSender,
    decode_shutdown: CancelToken,
    decode_pool: Option<TwoLaneDecodePool>,
    manager: TileStreamManager,
}

impl BasemapTestHarness {
    fn with_storage(label: &str, initial: Option<&AppSettings>) -> Self {
        let root = TestTempDir::new(label);
        let paths = StoragePaths::with_root(root.path());
        if let Some(settings) = initial {
            settings
                .save_for_test(&paths)
                .expect("save initial settings");
        }
        let wakeup: Wakeup = Arc::new(|| {});
        let storage = AppStorage::open(Arc::clone(&wakeup), Some(paths));
        let net = Arc::new(NetContext::new(NetConfig::default()).expect("net context"));
        let pending = PendingUploads::new();
        let tx = pending.sender().expect("sender");
        let decode_shutdown = CancelToken::new();
        let decode_pool = TwoLaneDecodePool::spawn(
            TwoLaneDecodePoolConfig::from_budget(&MemoryBudget::default()),
            decode_shutdown.clone(),
        );
        let manager = TileStreamManager::new(TileStreamManagerDeps {
            config: storage.settings().basemap_config(),
            gibs_date: "2024-07-01",
            disk_cache: storage.disk_cache(),
            tile_writer: None,
            net: Some(Arc::clone(&net)),
            net_init_error: None,
            offline_mode: false,
            done_tx: tx.clone(),
            wakeup,
            decode_handle: decode_pool.fast_handle(),
            decode_shutdown: decode_shutdown.clone(),
        });
        Self {
            _root: Some(root),
            storage: Some(storage),
            net: Some(net),
            pending,
            tx,
            decode_shutdown,
            decode_pool: Some(decode_pool),
            manager,
        }
    }

    fn without_storage(settings: &AppSettings) -> Self {
        let wakeup: Wakeup = Arc::new(|| {});
        let net = Arc::new(NetContext::new(NetConfig::default()).expect("net context"));
        let pending = PendingUploads::new();
        let tx = pending.sender().expect("sender");
        let decode_shutdown = CancelToken::new();
        let decode_pool = TwoLaneDecodePool::spawn(
            TwoLaneDecodePoolConfig::from_budget(&MemoryBudget::default()),
            decode_shutdown.clone(),
        );
        let manager = TileStreamManager::new(TileStreamManagerDeps {
            config: settings.basemap_config(),
            gibs_date: "2024-07-01",
            disk_cache: None,
            tile_writer: None,
            net: Some(Arc::clone(&net)),
            net_init_error: None,
            offline_mode: false,
            done_tx: tx.clone(),
            wakeup,
            decode_handle: decode_pool.fast_handle(),
            decode_shutdown: decode_shutdown.clone(),
        });
        Self {
            _root: None,
            storage: None,
            net: Some(net),
            pending,
            tx,
            decode_shutdown,
            decode_pool: Some(decode_pool),
            manager,
        }
    }
}

impl Drop for BasemapTestHarness {
    fn drop(&mut self) {
        self.manager.begin_shutdown();
        if let Some(net) = &self.net {
            net.signal_shutdown();
        }
        if let Some(storage) = &mut self.storage {
            storage.begin_shutdown();
        }
        self.decode_shutdown.cancel();
        self.pending.close();
        if let Some(pool) = self.decode_pool.take() {
            pool.shutdown();
        }
        self.manager.finish_shutdown();
        if let Some(net) = self.net.take() {
            net.shutdown();
        }
        if let Some(storage) = &mut self.storage {
            storage.finish_shutdown();
        }
    }
}

fn settings_with_basemap(active_basemap: BasemapSelection) -> AppSettings {
    let mut settings = AppSettings::default();
    settings.active_basemap = active_basemap;
    settings
}

#[test]
fn ellipsoid_only_avoids_bundled_decode_and_invalid_configs_fall_back() {
    let initial = settings_with_basemap(BasemapSelection::EllipsoidOnly);
    let mut h = BasemapTestHarness::with_storage("ellipsoid-and-errors", Some(&initial));
    let storage = h.storage.as_mut().expect("storage");

    assert!(!h.manager.is_textured());
    assert_eq!(h.manager.attribution(), None);
    assert_eq!(
        h.manager.bundled_provider.in_flight_count(),
        0,
        "EllipsoidOnly must not seed bundled roots"
    );
    assert!(
        !h.manager.bundled_provider.is_basemap_decoded(),
        "EllipsoidOnly must not eagerly decode bundled JPEG"
    );

    storage.mutate_settings(|s| {
        *s = initial.clone();
        s.active_basemap = BasemapSelection::NasaGibsViirs;
    });
    let _ = h.manager.sync_gibs_date("2024-02-30");
    let outcome = h.manager.sync_settings(storage.settings().basemap_config());
    assert!(outcome.changed);
    assert_eq!(outcome.evict_source, None);
    assert!(h.manager.status_snapshot().config_error.is_some());
    assert_eq!(h.manager.active_source(), SourceId::BUNDLED_BASEMAP);
    assert_eq!(
        h.manager.attribution().as_deref(),
        Some(BUNDLED_ATTRIBUTION)
    );

    storage.mutate_settings(|s| {
        *s = initial;
        s.active_basemap = BasemapSelection::CustomXyz;
        s.xyz = XyzSettings::from_single_profile(XyzProfile {
            url_template: "ftp://bad/{z}/{x}/{y}".to_owned(),
            ..XyzProfile::default()
        });
    });
    let outcome = h.manager.sync_settings(storage.settings().basemap_config());
    assert!(outcome.changed);
    assert!(h.manager.status_snapshot().config_error.is_some());
    assert_eq!(h.manager.active_source(), SourceId::BUNDLED_BASEMAP);
}

#[test]
fn unavailable_live_pipeline_degrades_cleanly_to_full_bundled_basemap() {
    let decode_shutdown = CancelToken::new();
    let decode_pool = DecodePool::spawn(
        DecodePoolConfig {
            worker_count: 1,
            ..DecodePoolConfig::default()
        },
        decode_shutdown.clone(),
    );
    let mut pending = PendingUploads::new();
    let tx = pending.sender().expect("sender");
    let polar_rim = Arc::new(PolarRimTracker::new());
    let bundled_provider = BundledBasemapProvider::new(
        decode_pool.handle(),
        tx,
        Arc::new(|| {}),
        decode_shutdown.clone(),
        Arc::clone(&polar_rim),
    );
    let mut manager = TileStreamManager {
        active_basemap: BasemapSelection::EoxSentinel2Cloudless,
        gibs_date: "2024-07-01".to_owned(),
        bundled_provider,
        live_pipeline: None,
        live_pipeline_error: Some("simulated TLS init failure".to_owned()),
        offline_mode: false,
        streaming_paused: false,
        active_live_spec: None,
        config_error: None,
        observed_live_tile_bytes: 0,
        xyz_overlays: Vec::new(),
        next_xyz_overlay_id: 1,
        polar_rim,
        polar_revs: [0, 0],
        polar_fallback_revs: [0, 0],
        wanted_bundled: HashMap::new(),
        wanted_live: HashMap::new(),
    };

    let settings = settings_with_basemap(BasemapSelection::EoxSentinel2Cloudless);
    manager.sync_active_spec(settings.basemap_config());

    assert_eq!(manager.active_source(), SourceId::BUNDLED_BASEMAP);
    assert_eq!(manager.attribution().as_deref(), Some(BUNDLED_ATTRIBUTION));
    let qcfg = manager.quadtree_config();
    assert_eq!(qcfg.scheme, GlobeScheme::Geodetic);
    assert_eq!(qcfg.max_tex_level, BUNDLED_MAX_LEVEL);
    assert!(manager.status_snapshot().live_pipeline_error.is_some());

    let gpu_cache = GpuTileCache::new(64 * 1024 * 1024);
    let visible = traverse(&Camera::at(0.0, 0.0, 1_500_000.0), 800, 600, &qcfg);
    let weight = manager.appetite_weight_bytes();
    let appetite = gpu_cache.proportional_pyramid_byte_cap(weight, weight);
    manager.schedule_for_tiles(
        visible.iter().map(|v| v.tex_id),
        &gpu_cache,
        &pending,
        appetite,
    );
    assert!(manager.wanted_live.is_empty());
    assert!(
        manager.wanted_bundled.keys().any(|k| k.level >= 2),
        "unavailable live pipeline must allow full z=0..3 bundled fallback instead of z<=1 cap"
    );

    manager.begin_shutdown();
    decode_shutdown.cancel();
    pending.close();
    decode_pool.shutdown();
    manager.finish_shutdown();
}

#[test]
fn schedule_for_tiles_enforces_polar_exclusion_max_level_and_source_switch_eviction_intent() {
    let mut h = BasemapTestHarness::with_storage("schedule", None);
    let gpu_cache = GpuTileCache::new(64 * 1024 * 1024);

    let storage = h.storage.as_mut().expect("storage");
    storage.mutate_settings(|s| s.active_basemap = BasemapSelection::NasaGibsBlueMarble);
    let first_switch = h.manager.sync_settings(storage.settings().basemap_config());
    assert!(first_switch.changed);
    assert_eq!(first_switch.evict_source, None);
    let gibs_source = h.manager.active_source();
    assert_ne!(gibs_source, SourceId::BUNDLED_BASEMAP);

    let qcfg = h.manager.quadtree_config();
    let visible = traverse(&Camera::at(-86.0, 0.0, 3_000_000.0), 800, 600, &qcfg);
    let weight = h.manager.appetite_weight_bytes();
    let appetite = gpu_cache.proportional_pyramid_byte_cap(weight, weight);
    h.manager.schedule_for_tiles(
        visible.iter().map(|v| v.tex_id),
        &gpu_cache,
        &h.pending,
        appetite,
    );

    assert!(
        h.manager
            .wanted_live
            .keys()
            .all(|k| !matches!(k.scheme, TileScheme::PolarCap { .. }) && k.level <= 8),
        "wanted_live must never include PolarCap or levels above max_level"
    );
    assert!(
        h.manager
            .wanted_bundled
            .keys()
            .any(|k| matches!(k.scheme, TileScheme::PolarCap { north: false })),
        "South PolarCap must be scheduled on bundled offline provider"
    );

    let stale_key = source_tile_key(
        gibs_source,
        QuadTileId {
            scheme: PlanetaryScheme::WebMercator,
            level: 1,
            x: 0,
            y: 0,
        },
    );
    h.tx.send((
        stale_key,
        DecodedTile::try_new(1, 1, PixelFormat::Rgba8UnormSrgb, vec![0, 0, 0, 255])
            .expect("valid tile"),
    ))
    .expect("send stale");
    h.manager.record_upload_report(&UploadBatchReport {
        uploaded: 1,
        max_tile_bytes_by_stream: vec![(StreamKey::display(gibs_source), 2 * 1024 * 1024)],
        ..UploadBatchReport::default()
    });
    assert_eq!(h.manager.observed_live_tile_bytes, 2 * 1024 * 1024);

    storage.mutate_settings(|s| s.active_basemap = BasemapSelection::EoxSentinel2Cloudless);
    let second_switch = h.manager.sync_settings(storage.settings().basemap_config());
    assert!(second_switch.changed);
    assert_eq!(second_switch.evict_source, Some(gibs_source));
    if let Some(evict) = second_switch.evict_source {
        h.pending.clear_source(evict);
    }
    assert!(!h.pending.contains(&stale_key));
    assert_eq!(h.manager.observed_live_tile_bytes, 0);
}

#[test]
fn rejected_or_cancelled_decode_request_signals_aborted() {
    let uploads = PendingUploads::new();
    let done_tx = uploads.sender().expect("sender");
    let shutdown = CancelToken::new();
    let pool = DecodePool::spawn(
        DecodePoolConfig {
            worker_count: 1,
            max_pending_jobs: 1,
            max_pending_bytes: 1024,
        },
        shutdown.clone(),
    );
    let executor = RasterDecodeExecutor {
        pool: pool.handle(),
        done_tx,
        wakeup: Arc::new(|| {}),
        shutdown: shutdown.clone(),
        polar_rim: Arc::new(PolarRimTracker::new()),
    };

    let cancel = CancelToken::new();
    cancel.cancel();
    let (on_decoded, mut rx) = decode_completion_channel();
    let key = bundled_tile_key(QuadTileId {
        scheme: PlanetaryScheme::WebMercator,
        level: 0,
        x: 0,
        y: 0,
    });
    let accepted = executor.submit(DecodeRequest {
        key,
        priority: TilePriority::default(),
        bytes: Arc::from([0u8; 4]),
        premultiplied_alpha: false,
        cancel,
        on_decoded,
    });
    assert!(!accepted);
    assert_eq!(
        rx.try_recv(),
        Some(Err(DecodeFailure::Aborted)),
        "rejected decode job must drop its completion handle as Aborted"
    );
    shutdown.cancel();
    pool.shutdown();
}

#[test]
fn in_place_custom_xyz_spec_edit_marks_changed_without_evicting_source() {
    let mut settings = settings_with_basemap(BasemapSelection::CustomXyz);
    settings.xyz = XyzSettings::from_single_profile(XyzProfile {
        name: "Custom Test".to_string(),
        url_template: "https://tiles.example.test/{z}/{x}/{y}.png?key={key}".to_string(),
        max_level: 10,
        api_key: "old-secret".to_string(),
        attribution: "Example v1".to_string(),
        tms_flip_y: false,
    });

    let mut h = BasemapTestHarness::without_storage(&settings);
    let initial_source = h.manager.active_source();
    assert_ne!(initial_source, SourceId::BUNDLED_BASEMAP);

    // Editing max_level / api_key / attribution preserves `SourceId` (derived
    // from template + tms_flip_y) while mutating `LiveBasemapSpec`. Sync must
    // report `changed = true` so `SceneState` invalidates its cached snapshot
    // and re-schedules tiles, without evicting cached tiles for the same source.
    let prof = settings.xyz.ensure_active_profile_mut();
    prof.max_level = 14;
    prof.api_key = "new-secret".to_string();
    prof.attribution = "Example v2".to_string();
    let outcome = h.manager.sync_settings(settings.basemap_config());
    assert_eq!(h.manager.active_source(), initial_source);
    assert!(
        outcome.changed,
        "in-place CustomXyz spec edit must mark scene dirty"
    );
    assert_eq!(
        outcome.evict_source, None,
        "same SourceId must not evict cached tiles"
    );
    assert_eq!(h.manager.quadtree_config().max_tex_level, 14);

    // Repeating sync with identical settings must be a no-op.
    let noop = h.manager.sync_settings(settings.basemap_config());
    assert!(!noop.changed);
    assert_eq!(noop.evict_source, None);
}

#[test]
fn tight_live_budget_prioritizes_center_tiles_and_rim_ingestion_bumps_polar_rev() {
    let settings = settings_with_basemap(BasemapSelection::NasaGibsBlueMarble);
    let mut h = BasemapTestHarness::without_storage(&settings);
    let gpu_cache = GpuTileCache::new(64 * 1024 * 1024);
    let live_src = h.manager.active_source();

    // Horizon z=3 tile (dist_sq = 1e12) vs two screen-center z=5 tiles
    // (dist_sq = 10.0, 25.0). With `tile_bytes * 4`, bundled fallback is
    // capped at 25% (1 tile) and live streaming retains 75% (`live_tile_cap = 3`:
    // 1 root + 2 screen-center leaves, plus progressive z=2/z=4 carriers for
    // admitted leaves) while the distant horizon tile waits behind.
    let horizon_coarse = QuadTileId {
        scheme: PlanetaryScheme::WebMercator,
        level: 3,
        x: 0,
        y: 0,
    };
    let center_fine = QuadTileId {
        scheme: PlanetaryScheme::WebMercator,
        level: 5,
        x: 16,
        y: 16,
    };
    let center_neighbor = QuadTileId {
        scheme: PlanetaryScheme::WebMercator,
        level: 5,
        x: 17,
        y: 16,
    };
    let tile_bytes = TileStreamManager::bundled_tile_byte_size();
    h.manager.schedule_for_prioritized_tiles(
        [
            (horizon_coarse, 1e12),
            (center_fine, 10.0),
            (center_neighbor, 25.0),
        ],
        Vec::new(),
        &gpu_cache,
        &h.pending,
        tile_bytes * 4,
    );
    let center_key = source_tile_key(live_src, center_fine);
    let center_z2_key = source_tile_key(live_src, center_fine.clamp_to_level(2).0);
    let center_z4_key = source_tile_key(live_src, center_fine.clamp_to_level(4).0);
    let horizon_key = source_tile_key(live_src, horizon_coarse);
    let horizon_z2_key = source_tile_key(live_src, horizon_coarse.clamp_to_level(2).0);
    assert!(
        h.manager.wanted_live.contains_key(&center_key),
        "screen-center tile must be admitted ahead of distant horizon tile; wanted={:?}",
        h.manager.wanted_live
    );
    assert!(
        h.manager.wanted_live.contains_key(&center_z2_key),
        "z=2 progressive carrier for center tile must be admitted; wanted={:?}",
        h.manager.wanted_live
    );
    assert!(
        h.manager.wanted_live.contains_key(&center_z4_key),
        "z=4 progressive intermediate ancestor for center tile must be admitted; wanted={:?}",
        h.manager.wanted_live
    );
    assert!(
        !h.manager.wanted_live.contains_key(&horizon_key),
        "distant horizon leaf tile must wait behind screen-center tiles under tight budget"
    );
    assert!(
        !h.manager.wanted_live.contains_key(&horizon_z2_key),
        "progressive ancestors of non-admitted horizon tiles must not be admitted"
    );

    // Ingesting a South polar-rim live WebMercator tile bumps south polar rev
    // (leaving north polar rev at 0), and a second update within the debounce
    // window reports a non-None `polar_rim_retry_delay` so idle UI flushes it.
    let south_rim_id = QuadTileId {
        scheme: PlanetaryScheme::WebMercator,
        level: 2,
        x: 1,
        y: 3,
    };
    let rim_tile_a = DecodedTile::try_new(
        4,
        4,
        PixelFormat::Rgba8UnormSrgb,
        [220, 230, 240, 255].repeat(16),
    )
    .expect("valid tile");
    assert!(
        h.manager
            .polar_rim
            .ingest_live_tile(live_src, south_rim_id, &rim_tile_a)
    );
    assert_eq!(h.manager.sync_polar_rim(&gpu_cache), (true, true));
    assert_eq!(h.manager.polar_revs[0], 0);
    assert_eq!(h.manager.polar_revs[1], 1);
    assert!(h.manager.polar_rim_retry_delay().is_none());

    // Second rim tile with higher level within 250ms debounce sets dirty + retry delay.
    let south_rim_fine = QuadTileId {
        scheme: PlanetaryScheme::WebMercator,
        level: 3,
        x: 2,
        y: 7,
    };
    let rim_tile_b = DecodedTile::try_new(
        4,
        4,
        PixelFormat::Rgba8UnormSrgb,
        [180, 190, 200, 255].repeat(16),
    )
    .expect("valid tile");
    assert!(
        h.manager
            .polar_rim
            .ingest_live_tile(live_src, south_rim_fine, &rim_tile_b)
    );
    assert!(
        h.manager.polar_rim_retry_delay().is_some(),
        "debounced polar rim update must expose a flush delay for idle UI repaint"
    );

    // Switching live basemaps allocates strictly monotonic revision IDs (never
    // reusing rev=1 across sources, eliminating cross-source ABA).
    let next_settings = settings_with_basemap(BasemapSelection::EoxSentinel2Cloudless);
    let outcome = h.manager.sync_settings(next_settings.basemap_config());
    assert!(outcome.evict_polar_revs);
    assert_eq!(h.manager.polar_revs, [0, 0]);
    let eox_src = h.manager.active_source();
    assert!(
        h.manager
            .polar_rim
            .ingest_live_tile(eox_src, south_rim_id, &rim_tile_a)
    );
    assert_eq!(h.manager.sync_polar_rim(&gpu_cache), (true, true));
    assert_eq!(
        h.manager.polar_revs[1], 2,
        "new live source must receive monotonic rev=2 instead of reusing rev=1"
    );
}

#[test]
fn runtime_offline_startup_keeps_live_spec_gated_and_preserves_warm_cache_across_toggles() {
    let settings = settings_with_basemap(BasemapSelection::EoxSentinel2Cloudless);
    let wakeup: Wakeup = Arc::new(|| {});
    let mut pending = PendingUploads::new();
    let tx = pending.sender().expect("sender");
    let decode_shutdown = CancelToken::new();
    let decode_pool = TwoLaneDecodePool::spawn(
        TwoLaneDecodePoolConfig::from_budget(&MemoryBudget::default()),
        decode_shutdown.clone(),
    );

    let cfg = NetConfig {
        start_offline: true,
        ..NetConfig::default()
    };
    let net = Arc::new(NetContext::new(cfg).expect("net context"));
    assert!(net.is_offline());

    let mut manager = TileStreamManager::new(TileStreamManagerDeps {
        config: settings.basemap_config(),
        gibs_date: "2024-07-01",
        disk_cache: None,
        tile_writer: None,
        net: Some(Arc::clone(&net)),
        net_init_error: None,
        offline_mode: true,
        done_tx: tx,
        wakeup,
        decode_handle: decode_pool.fast_handle(),
        decode_shutdown: decode_shutdown.clone(),
    });

    let live_src = manager.active_source();
    assert_ne!(live_src, SourceId::BUNDLED_BASEMAP);
    assert!(manager.status_snapshot().offline_mode);
    assert!(manager.status_snapshot().live_pipeline_error.is_none());

    // Switching Offline -> Online opens the gate on the existing pipeline.
    net.set_offline(false);
    manager.set_offline_mode(false);
    assert_eq!(manager.active_source(), live_src);
    assert!(!manager.status_snapshot().offline_mode);

    // Toggling Online -> Offline keeps the live pipeline and active source so
    // warm disk/GPU caches remain servable.
    net.set_offline(true);
    manager.set_offline_mode(true);
    assert!(manager.status_snapshot().offline_mode);
    assert_eq!(manager.active_source(), live_src);

    manager.begin_shutdown();
    net.signal_shutdown();
    decode_shutdown.cancel();
    pending.close();
    decode_pool.shutdown();
    manager.finish_shutdown();
    net.shutdown();
}

#[test]
fn ellipsoid_only_schedules_pass2_xyz_overlays_with_independent_high_zoom_and_premul_partition() {
    let settings = settings_with_basemap(BasemapSelection::EllipsoidOnly);
    let mut h = BasemapTestHarness::without_storage(&settings);
    let mut gpu_cache = GpuTileCache::new(64 * 1024 * 1024);

    assert!(!h.manager.is_textured());
    assert!(!h.manager.has_any_active_tiles());
    assert_eq!(h.manager.appetite_weight_bytes(), 0);

    let xyz_settings = XyzSettings::from_single_profile(XyzProfile {
        name: "Cadastral".to_owned(),
        url_template: "https://cad.example.test/{z}/{x}/{y}.webp?layers=parcels&key={key}"
            .to_owned(),
        api_key: "secret-key".to_owned(),
        tms_flip_y: false,
        max_level: 18,
        attribution: "Cadastre Overlay".to_owned(),
    });
    let ov_id = h.manager.add_xyz_overlay(
        XyzOverlayOpenSpec::from_profile(xyz_settings.active_profile().expect("profile")),
        &xyz_settings,
    );

    assert!(!h.manager.is_textured());
    assert!(h.manager.has_active_xyz_overlays());
    assert!(h.manager.has_any_active_tiles());
    assert!(
        h.manager.appetite_weight_bytes() > 0,
        "EllipsoidOnly with active Pass-2 XYZ overlay must report non-zero VRAM appetite"
    );
    assert_eq!(h.manager.attribution().as_deref(), Some("Cadastre Overlay"));

    // Zoomed-in nadir camera (~300 m altitude): independent WebMercator
    // traversal must reach high zoom (> 14, unconstrained by Geodetic z=0..3),
    // skip PolarCap completely, and partition keys with PASS2_XYZ_DECODE_REV.
    let cam = Camera::at(50.0, 10.0, 300.0);
    let mut carrier_keys = HashSet::new();
    let (_draws, pass2_candidates) =
        h.manager
            .build_xyz_overlay_draws(&cam, 1280, 720, 16, &mut gpu_cache, &mut carrier_keys);
    assert!(!pass2_candidates.is_empty());
    assert!(
        pass2_candidates.iter().all(|(k, _)| {
            k.scheme == TileScheme::WebMercator
                && k.decode_rev == super::super::PASS2_XYZ_DECODE_REV
                && k.level <= 18
        }),
        "Pass-2 candidates must be non-polar WebMercator with PASS2_XYZ_DECODE_REV"
    );
    assert!(
        pass2_candidates.iter().any(|(k, _)| k.level >= 15),
        "Pass-2 WebMercator traversal must reach fine cadastral zoom independent of Pass-1"
    );

    let appetite = gpu_cache.proportional_pyramid_byte_cap(
        h.manager.appetite_weight_bytes(),
        h.manager.appetite_weight_bytes(),
    );
    h.manager.schedule_for_prioritized_tiles(
        std::iter::empty(),
        pass2_candidates,
        &gpu_cache,
        &h.pending,
        appetite,
    );
    assert!(
        !h.manager.wanted_live.is_empty(),
        "EllipsoidOnly must NOT early-return before admitting Pass-2 live candidates"
    );
    assert!(
        h.manager.wanted_bundled.is_empty(),
        "Pass-2 XYZ overlays must never request BundledBlueMarble fallback"
    );

    // Removing the Pass-2 overlay returns its SourceId for Pass-2 eviction.
    let mut_out = h.manager.edit_xyz_overlay(ov_id, XyzOverlayEdit::Remove);
    assert!(mut_out.changed);
    assert!(mut_out.evict_pass2_source.is_some());
    assert!(!h.manager.has_active_xyz_overlays());
    assert_eq!(h.manager.appetite_weight_bytes(), 0);
    assert!(
        h.manager.wanted_live.is_empty(),
        "removing Pass-2 overlay must prune its PASS2_XYZ_DECODE_REV keys from wanted_live"
    );
}

#[test]
fn hiding_or_removing_shared_source_pass2_overlay_prunes_only_pass2_wanted_keys() {
    let profile = XyzProfile {
        name: "Shared Feed".to_owned(),
        url_template: "https://shared.example.test/{z}/{x}/{y}.png".to_owned(),
        api_key: String::new(),
        tms_flip_y: false,
        max_level: 14,
        attribution: "Shared".to_owned(),
    };
    let mut settings = settings_with_basemap(BasemapSelection::CustomXyz);
    settings.xyz = XyzSettings::from_single_profile(profile.clone());
    let mut h = BasemapTestHarness::without_storage(&settings);
    let shared_src = h.manager.active_source();

    let ov_id = h
        .manager
        .add_xyz_overlay(XyzOverlayOpenSpec::from_profile(&profile), &settings.xyz);
    let tile_id = QuadTileId {
        scheme: PlanetaryScheme::WebMercator,
        level: 4,
        x: 8,
        y: 5,
    };
    let pass1_key = source_tile_key(shared_src, tile_id);
    let pass2_key = super::super::policy::pass2_xyz_tile_key(shared_src, tile_id);
    h.manager
        .wanted_live
        .insert(pass1_key, TilePriority::LEAF_DEFAULT);
    h.manager
        .wanted_live
        .insert(pass2_key, TilePriority::LEAF_DEFAULT);

    // Hiding the Pass-2 overlay prunes PASS2_XYZ_DECODE_REV without touching Pass-1.
    assert!(
        h.manager
            .edit_xyz_overlay(ov_id, XyzOverlayEdit::SetVisible(false))
            .changed
    );
    assert!(h.manager.wanted_live.contains_key(&pass1_key));
    assert!(!h.manager.wanted_live.contains_key(&pass2_key));

    // Re-showing and removing likewise prunes only Pass-2 keys on the shared SourceId.
    assert!(
        h.manager
            .edit_xyz_overlay(ov_id, XyzOverlayEdit::SetVisible(true))
            .changed
    );
    h.manager
        .wanted_live
        .insert(pass2_key, TilePriority::LEAF_DEFAULT);
    let mut_out = h.manager.edit_xyz_overlay(ov_id, XyzOverlayEdit::Remove);
    assert_eq!(mut_out.evict_pass2_source, Some(shared_src));
    assert!(h.manager.wanted_live.contains_key(&pass1_key));
    assert!(!h.manager.wanted_live.contains_key(&pass2_key));
}

#[test]
fn pass2_premultiplied_decode_skips_polar_rim_and_preserves_decode_rev_partition() {
    let png_bytes = veldmap_raster::encode_png_rgba8(
        2,
        2,
        &[255, 255, 255, 128, 255, 0, 0, 0, 0, 255, 0, 255, 0, 0, 0, 0],
    )
    .expect("encode png");

    let uploads = PendingUploads::new();
    let done_tx = uploads.sender().expect("sender");
    let shutdown = CancelToken::new();
    let pool = DecodePool::spawn(
        DecodePoolConfig {
            worker_count: 1,
            ..DecodePoolConfig::default()
        },
        shutdown.clone(),
    );
    let polar_rim = Arc::new(PolarRimTracker::new());
    let src = SourceId::from_stable_key("test-pass2-src");
    polar_rim.reset_for_source(Some(src));
    let executor = RasterDecodeExecutor {
        pool: pool.handle(),
        done_tx,
        wakeup: Arc::new(|| {}),
        shutdown: shutdown.clone(),
        polar_rim: Arc::clone(&polar_rim),
    };

    let rim_id = QuadTileId {
        scheme: PlanetaryScheme::WebMercator,
        level: 2,
        x: 1,
        y: 3, // south polar rim row
    };
    let key = super::super::policy::pass2_xyz_tile_key(src, rim_id);
    assert_eq!(key.decode_rev, super::super::PASS2_XYZ_DECODE_REV);
    let (on_decoded, mut rx) = decode_completion_channel();
    assert!(executor.submit(DecodeRequest {
        key,
        priority: TilePriority::default(),
        bytes: Arc::from(png_bytes),
        premultiplied_alpha: true,
        cancel: CancelToken::new(),
        on_decoded,
    }));

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(res) = rx.try_recv() {
            assert_eq!(res, Ok(()));
            break;
        }
        assert!(Instant::now() < deadline, "timed out waiting for decode");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        polar_rim.poll_revision(false, Instant::now()),
        0,
        "Pass-2 premultiplied tiles must never ingest into PolarRimTracker"
    );
    assert!(
        uploads.contains(&key),
        "decoded Pass-2 tile must enqueue under its PASS2_XYZ_DECODE_REV key"
    );
    assert!(
        !uploads.contains(&source_tile_key(src, rim_id)),
        "Pass-2 decode must not collide with Pass-1 decode_rev=0 key"
    );

    shutdown.cancel();
    pool.shutdown();
}

#[test]
fn runtime_offline_to_online_while_streaming_paused_preserves_pause_and_reports_paused_status() {
    let mut settings = settings_with_basemap(BasemapSelection::CustomXyz);
    settings.xyz = XyzSettings::from_single_profile(XyzProfile {
        name: "Local Mock".to_owned(),
        url_template: "https://tiles.example.org/base/{z}/{x}/{y}.png".to_owned(),
        max_level: 4,
        api_key: String::new(),
        attribution: "Mock".to_owned(),
        tms_flip_y: false,
    });

    let mut pending = PendingUploads::new();
    let tx = pending.sender().expect("sender");
    let decode_shutdown = CancelToken::new();
    let decode_pool = TwoLaneDecodePool::spawn(
        TwoLaneDecodePoolConfig::from_budget(&MemoryBudget::default()),
        decode_shutdown.clone(),
    );
    let cfg = NetConfig {
        start_offline: true,
        ..NetConfig::default()
    };
    let net = Arc::new(NetContext::new(cfg).expect("net context"));
    let mut manager = TileStreamManager::new(TileStreamManagerDeps {
        config: settings.basemap_config(),
        gibs_date: "2024-07-01",
        disk_cache: None,
        tile_writer: None,
        net: Some(Arc::clone(&net)),
        net_init_error: None,
        offline_mode: true,
        done_tx: tx,
        wakeup: Arc::new(|| {}),
        decode_handle: decode_pool.fast_handle(),
        decode_shutdown: decode_shutdown.clone(),
    });
    let _ov_id = manager.add_xyz_overlay(
        XyzOverlayOpenSpec {
            profile_name: None,
            name: "Pass2 Mock".to_owned(),
            url_template: "https://tiles.example.org/overlay/{z}/{x}/{y}.png".to_owned(),
            tms_flip_y: false,
            max_level: 4,
            attribution: "Mock".to_owned(),
            visible: true,
            opacity: 0.7,
        },
        &settings.xyz,
    );

    // Engage Pause / Metered BEFORE switching from Offline -> Online.
    manager.set_streaming_paused(true);
    net.set_offline(false);
    manager.set_offline_mode(false);

    let snap = manager.status_snapshot();
    assert!(!snap.offline_mode);
    assert!(snap.streaming_paused);
    assert!(
        manager
            .live_pipeline
            .as_ref()
            .expect("live pipeline attached")
            .is_streaming_paused(),
        "LiveTilePipeline must remain paused across Offline -> Online toggle"
    );
    let ovs = manager.xyz_overlay_summaries();
    assert_eq!(ovs.len(), 1);
    assert!(!ovs[0].offline_mode);
    assert!(ovs[0].streaming_paused);

    // Unpausing immediately clears `streaming_paused` on pipeline, basemap, and overlays.
    manager.set_streaming_paused(false);
    assert!(
        !manager
            .live_pipeline
            .as_ref()
            .expect("live pipeline attached")
            .is_streaming_paused(),
        "unpausing must clear streaming_paused on LiveTilePipeline"
    );
    assert!(!manager.status_snapshot().streaming_paused);
    assert!(!manager.xyz_overlay_summaries()[0].streaming_paused);

    manager.begin_shutdown();
    net.signal_shutdown();
    decode_shutdown.cancel();
    pending.close();
    decode_pool.shutdown();
    manager.finish_shutdown();
    net.shutdown();
}

#[test]
fn pass1_switch_to_bundled_blue_marble_preserves_pass2_xyz_keys_and_seeds_geodetic_roots() {
    use super::super::policy::PASS2_XYZ_DECODE_REV;

    let mut h = BasemapTestHarness::with_storage("pass1_switch_bundled", None);
    let storage = h.storage.as_mut().expect("storage");

    // 1. Start on live WebMercator EOX Sentinel-2 Cloudless and attach a visible Pass-2 XYZ overlay.
    storage.mutate_settings(|s| s.active_basemap = BasemapSelection::EoxSentinel2Cloudless);
    let to_eox = h.manager.sync_settings(storage.settings().basemap_config());
    assert!(to_eox.changed);
    let eox_source = h.manager.active_source();
    assert_ne!(eox_source, SourceId::BUNDLED_BASEMAP);
    assert_eq!(h.manager.quadtree_config().scheme, GlobeScheme::WebMercator);
    let _ov_id = h.manager.add_xyz_overlay(
        XyzOverlayOpenSpec {
            profile_name: None,
            name: "Pass2 Labels".to_owned(),
            url_template: "https://tiles.example.org/labels/{z}/{x}/{y}.png".to_owned(),
            tms_flip_y: false,
            max_level: 8,
            attribution: "Mock".to_owned(),
            visible: true,
            opacity: 0.85,
        },
        &storage.settings().xyz,
    );
    let ov_source = h.manager.xyz_overlays[0]
        .active_spec
        .as_ref()
        .expect("active pass-2 spec")
        .source_id();

    // Populate one Pass-1 live key and one Pass-2 XYZ overlay key in `wanted_live`.
    let pass1_key = source_tile_key(
        eox_source,
        QuadTileId {
            scheme: PlanetaryScheme::WebMercator,
            level: 2,
            x: 1,
            y: 1,
        },
    );
    let mut pass2_key = source_tile_key(
        ov_source,
        QuadTileId {
            scheme: PlanetaryScheme::WebMercator,
            level: 3,
            x: 2,
            y: 3,
        },
    );
    pass2_key.decode_rev = PASS2_XYZ_DECODE_REV;
    h.manager
        .wanted_live
        .insert(pass1_key, TilePriority::LEAF_DEFAULT);
    h.manager
        .wanted_live
        .insert(pass2_key, TilePriority::LEAF_DEFAULT);

    // 2. Switch Pass-1 basemap to BundledBlueMarble (Geodetic).
    storage.mutate_settings(|s| s.active_basemap = BasemapSelection::BundledBlueMarble);
    let to_bundled = h.manager.sync_settings(storage.settings().basemap_config());
    assert!(to_bundled.changed);
    assert_eq!(to_bundled.evict_source, Some(eox_source));
    assert_eq!(h.manager.active_source(), SourceId::BUNDLED_BASEMAP);
    assert_eq!(h.manager.quadtree_config().scheme, GlobeScheme::Geodetic);

    // Pass-1 EOX key must be removed from wanted_live, while Pass-2 XYZ key survives intact!
    assert!(
        !h.manager.wanted_live.contains_key(&pass1_key),
        "stale Pass-1 EOX key must be removed from wanted_live"
    );
    assert!(
        h.manager.wanted_live.contains_key(&pass2_key),
        "Pass-2 XYZ overlay key must be preserved across Pass-1 basemap transitions"
    );

    // Newly seeded Geodetic bundled roots (z=0 Geodetic + PolarCap) must already be tracked in `wanted_bundled`.
    assert!(
        h.manager
            .wanted_bundled
            .keys()
            .any(|k| k.scheme == TileScheme::Geodetic && k.level == 0)
            && h.manager.wanted_bundled.keys().all(|k| matches!(
                k.scheme,
                TileScheme::Geodetic | TileScheme::PolarCap { .. }
            ) && k.level == 0),
        "switching to Geodetic BundledBlueMarble must immediately track Geodetic + PolarCap root keys in wanted_bundled: {:?}",
        h.manager.wanted_bundled
    );
}

#[test]
fn scheduler_emits_progressive_intermediate_ancestors_bundled_z3_and_pass2_xyz_ancestors() {
    let settings = settings_with_basemap(BasemapSelection::EoxSentinel2Cloudless);
    let mut h = BasemapTestHarness::without_storage(&settings);
    let mut gpu_cache = GpuTileCache::new(64 * 1024 * 1024);
    let live_src = h.manager.active_source();

    // Two visible z=10 leaves sharing the same z=2..z=8 ancestor chain:
    // center leaf (dist_sq = 25.0) and slightly offset sibling (dist_sq = 400.0).
    let leaf_center = QuadTileId {
        scheme: PlanetaryScheme::WebMercator,
        level: 10,
        x: 512,
        y: 340,
    };
    let leaf_sibling = QuadTileId {
        scheme: PlanetaryScheme::WebMercator,
        level: 10,
        x: 513,
        y: 340,
    };
    let appetite = 32 * 1024 * 1024;
    h.manager.schedule_for_prioritized_tiles(
        [(leaf_sibling, 400.0), (leaf_center, 25.0)],
        Vec::new(),
        &gpu_cache,
        &h.pending,
        appetite,
    );

    // 1. Progressive intermediate ancestors z0 -> z2 -> z4 -> z6 -> z8 -> z10
    //    must ALL be scheduled, with shared ancestors inheriting the closest
    //    (center leaf's) dist_rank and `is_coarse_ancestor = true`.
    let expected_center_rank = TilePriority::dist_rank_from_dist_sq(25.0);
    let root_key = source_tile_key(live_src, leaf_center.clamp_to_level(0).0);
    assert_eq!(
        h.manager.wanted_live.get(&root_key),
        Some(&TilePriority::PINNED_ROOT)
    );
    for rung in [2u8, 4, 6, 8] {
        let anc_key = source_tile_key(live_src, leaf_center.clamp_to_level(rung).0);
        assert_eq!(
            h.manager.wanted_live.get(&anc_key),
            Some(&TilePriority::coarse_ancestor(expected_center_rank)),
            "missing or wrongly prioritized progressive ancestor at z={rung}"
        );
    }
    let leaf_center_key = source_tile_key(live_src, leaf_center);
    assert_eq!(
        h.manager.wanted_live.get(&leaf_center_key),
        Some(&TilePriority::leaf(expected_center_rank))
    );

    // 2. Bundled offline fallback must unlock up to BUNDLED_MAX_LEVEL (z = 3),
    //    not stay clamped to z = 2.
    let bundled_z3_key = bundled_tile_key(leaf_center.clamp_to_level(BUNDLED_MAX_LEVEL).0);
    assert_eq!(bundled_z3_key.level, 3);
    assert!(
        h.manager.wanted_bundled.contains_key(&bundled_z3_key),
        "live fallback must unlock bundled z=3 (BUNDLED_MAX_LEVEL); wanted_bundled={:?}",
        h.manager.wanted_bundled
    );

    // 3. Pass-2 transparent XYZ overlay must emit coarse ancestors (z=2 plus
    //    intermediate rungs z=4, z=6, ...) when not resident in VRAM.
    let xyz_settings = XyzSettings::default();
    let _ov_id = h.manager.add_xyz_overlay(
        XyzOverlayOpenSpec {
            profile_name: None,
            name: "Pass2 Progressive".to_owned(),
            url_template: "https://overlay.example.test/{z}/{x}/{y}.png".to_owned(),
            tms_flip_y: false,
            max_level: 14,
            attribution: "Overlay".to_owned(),
            visible: true,
            opacity: 0.8,
        },
        &xyz_settings,
    );
    let cam = Camera::at(48.0, 11.0, 40_000.0);
    let mut carrier_keys = HashSet::new();
    let (_draws, pass2_candidates) =
        h.manager
            .build_xyz_overlay_draws(&cam, 1280, 720, 16, &mut gpu_cache, &mut carrier_keys);
    let max_pass2_level = pass2_candidates
        .iter()
        .map(|(k, _)| k.level)
        .max()
        .expect("non-empty pass2 candidates");
    assert!(
        max_pass2_level >= 8,
        "camera at 40 km should traverse high Pass-2 zoom, got max z={max_pass2_level}"
    );
    assert!(
        pass2_candidates
            .iter()
            .any(|(k, p)| k.level == 2 && p.is_coarse_ancestor),
        "Pass-2 XYZ must emit z=2 coarse ancestor"
    );
    assert!(
        pass2_candidates
            .iter()
            .any(|(k, p)| k.level >= 4 && k.level < max_pass2_level && p.is_coarse_ancestor),
        "Pass-2 XYZ must emit intermediate coarse ancestor rungs below leaves"
    );
}

#[test]
fn tight_live_tile_cap_smaller_than_roots_plus_ancestors_still_admits_screen_center_leaf() {
    let settings = settings_with_basemap(BasemapSelection::EoxSentinel2Cloudless);
    let mut h = BasemapTestHarness::without_storage(&settings);
    let gpu_cache = GpuTileCache::new(64 * 1024 * 1024);
    let live_src = h.manager.active_source();

    // 1 screen-center z=10 leaf (4 progressive ancestors: z=2, 4, 6, 8) +
    // 4 distant horizon z=6 leaves in distinct quadrants (8 more distinct
    // coarse ancestors: z=2, 4 x 4) -> 1 root + 12 coarse ancestors = 13 tiles!
    let center_leaf = QuadTileId {
        scheme: PlanetaryScheme::WebMercator,
        level: 10,
        x: 512,
        y: 340,
    };
    let horizon_leaves = [
        QuadTileId {
            scheme: PlanetaryScheme::WebMercator,
            level: 6,
            x: 0,
            y: 0,
        },
        QuadTileId {
            scheme: PlanetaryScheme::WebMercator,
            level: 6,
            x: 63,
            y: 0,
        },
        QuadTileId {
            scheme: PlanetaryScheme::WebMercator,
            level: 6,
            x: 0,
            y: 63,
        },
        QuadTileId {
            scheme: PlanetaryScheme::WebMercator,
            level: 6,
            x: 63,
            y: 63,
        },
    ];

    let visible = [
        (horizon_leaves[0], 1.0e12),
        (horizon_leaves[1], 1.2e12),
        (horizon_leaves[2], 1.4e12),
        (horizon_leaves[3], 1.6e12),
        (center_leaf, 10.0),
    ];

    // Tight budget: `tile_bytes * 2` -> `bundled` gets 0 tiles, `live_tile_cap = 2`
    // (strictly smaller than 1 root + 4 center ancestors = 5, and far smaller
    // than 1 root + 12 all visible coarse ancestors = 13!).
    let tile_bytes = TileStreamManager::bundled_tile_byte_size();
    h.manager.schedule_for_prioritized_tiles(
        visible,
        Vec::new(),
        &gpu_cache,
        &h.pending,
        tile_bytes * 2,
    );

    let root_key = source_tile_key(live_src, center_leaf.clamp_to_level(0).0);
    let center_key = source_tile_key(live_src, center_leaf);
    let center_z2 = source_tile_key(live_src, center_leaf.clamp_to_level(2).0);
    let center_z4 = source_tile_key(live_src, center_leaf.clamp_to_level(4).0);
    let expected_center_rank = TilePriority::dist_rank_from_dist_sq(10.0);

    assert_eq!(
        h.manager.wanted_live.get(&root_key),
        Some(&TilePriority::PINNED_ROOT)
    );
    assert_eq!(
        h.manager.wanted_live.get(&center_key),
        Some(&TilePriority::leaf(expected_center_rank)),
        "screen-center leaf MUST stay admitted even when live_tile_cap < roots + coarse ancestors; wanted={:?}",
        h.manager.wanted_live
    );
    assert_eq!(
        h.manager.wanted_live.get(&center_z2),
        Some(&TilePriority::coarse_ancestor(expected_center_rank)),
        "nearest missing progressive rung (z=2) for admitted center leaf must be scheduled"
    );
    assert_eq!(
        h.manager.wanted_live.get(&center_z4),
        Some(&TilePriority::coarse_ancestor(expected_center_rank)),
        "second progressive rung (z=4) within sub-budget must be scheduled"
    );
    for h_leaf in horizon_leaves {
        let h_key = source_tile_key(live_src, h_leaf);
        let h_z2 = source_tile_key(live_src, h_leaf.clamp_to_level(2).0);
        assert!(
            !h.manager.wanted_live.contains_key(&h_key),
            "distant horizon leaf {h_leaf:?} must not displace screen-center leaf"
        );
        assert!(
            !h.manager.wanted_live.contains_key(&h_z2),
            "peripheral horizon ancestor {h_z2:?} must not be admitted when its leaf is not admitted"
        );
    }
}
