use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use veldmap_core::budget::MemoryBudget;
use veldmap_core::io::testing::MemoryByteSource;
use veldmap_core::sync::{CancelToken, Wakeup, lock_unpoisoned};
use veldmap_core::tile::{BandKey, PixelFormat, SourceFingerprint, TileKey};
use veldmap_raster::test_support::build_tiled_f32_epsg4326_point_cog_bytes;
use veldmap_raster::{
    DecodeJob, DecodeJobKey, DecodePool, DecodePoolConfig, RasterSource, TiffSource,
    TwoLaneDecodePool, TwoLaneDecodePoolConfig, frame_from_description, stream_spec_for_band,
};

use crate::gpu_tiles::{GpuTileCache, PendingUploads};
use crate::layers::LayerId;
use crate::layers::asset::{GeoBinding, LayerOrigin, RasterAsset};
use crate::layers::dem_mosaic::DemMosaicOpenRequest;
use crate::layers::layer::OverlayLayer;
use crate::layers::runtime::{OverlayRuntime, OverlayRuntimeDeps};

use super::{ScheduledAssetWork, schedule_assets_two_sweep_round_robin_with};

fn make_test_runtime(
    remote_max_pending: usize,
) -> (Arc<OverlayRuntime>, PendingUploads, CancelToken) {
    let budget = MemoryBudget::default();
    let shutdown = CancelToken::new();
    let wakeup: Wakeup = Arc::new(|| {});
    let pending = PendingUploads::with_max_queued_bytes(budget.queued_upload_bytes);
    let done_tx = pending.sender().expect("upload sender");
    let two_lane = TwoLaneDecodePool::spawn(
        TwoLaneDecodePoolConfig::from_budget(&budget),
        shutdown.clone(),
    );
    let remote_pool = DecodePool::spawn_named(
        "test-remote-io",
        DecodePoolConfig {
            worker_count: 1,
            max_pending_jobs: remote_max_pending,
            max_pending_bytes: 8 * 1024 * 1024,
        },
        shutdown.clone(),
    );
    let rt = Arc::new(OverlayRuntime::new(OverlayRuntimeDeps {
        fast_pool: two_lane.fast_handle(),
        bulk_pool: two_lane.bulk_handle(),
        remote_pool: remote_pool.handle(),
        done_tx,
        disk_cache: None,
        tile_writer: None,
        net: None,
        cog_header_cache: None,
        wakeup,
        budget,
        shutdown: shutdown.clone(),
    }));
    // Detach pools cleanly when shutdown token cancels at test end.
    std::mem::forget(two_lane);
    std::mem::forget(remote_pool);
    (rt, pending, shutdown)
}

fn make_multi_level_asset(tag: u8, label: &str) -> RasterAsset {
    let budget = MemoryBudget::default();
    let cancel = CancelToken::new();
    // 1024x1024 tiled COG gives 2 pyramid levels: level 1 (1x1 root) & level 0 (2x2 fine).
    let bytes = build_tiled_f32_epsg4326_point_cog_bytes(47, 10, 1024, 256, |_, _| 1.0)
        .expect("build 1024x1024 cog");
    let byte_src: Arc<dyn veldmap_core::io::ByteSource> =
        Arc::new(MemoryByteSource::new(bytes.into()));
    let mut digest = [0u8; 32];
    digest[0] = tag;
    let tiff = Arc::new(
        TiffSource::open(
            byte_src,
            SourceFingerprint::from_digest(digest),
            &budget,
            &cancel,
        )
        .expect("open tiff"),
    );
    let src: Arc<dyn RasterSource> = tiff;
    let desc = src.description();
    let frame = frame_from_description(desc).expect("frame");
    let spec = stream_spec_for_band(BandKey::Index(0), PixelFormat::R32Float);
    let meta = src.pyramid_meta(spec).expect("meta");
    assert!(
        meta.max_level() >= 1,
        "1024x1024 asset must have at least 2 pyramid levels (root + fine)"
    );
    let geo = GeoBinding::new(
        frame,
        desc.width,
        desc.height,
        meta.max_level(),
        None,
        u64::from(tag) + 1,
    );
    RasterAsset::new(
        label.to_owned(),
        LayerOrigin::Local {
            path: PathBuf::from(format!("{label}.tif")),
        },
        src,
        geo,
        meta,
    )
}

#[test]
fn two_sweep_round_robin_schedules_coarse_roots_across_all_bands_and_scl_before_finer_rungs() {
    let (rt, pending, shutdown) = make_test_runtime(8);
    let gpu_cache = GpuTileCache::new(64 * 1024 * 1024);

    let b0 = make_multi_level_asset(1, "B04");
    let b1 = make_multi_level_asset(2, "B08");
    let scl = make_multi_level_asset(3, "SCL");
    let pref = make_multi_level_asset(4, "PREF");
    let root_lvl = b0.meta().max_level();

    let ladder_with_fine = vec![
        (root_lvl, vec![(0, 0)]),
        (0u8, vec![(0, 0), (1, 0), (0, 1), (1, 1)]),
    ];
    let work = vec![
        ScheduledAssetWork {
            asset: &pref,
            ladder_cells: ladder_with_fine.clone(),
            is_prefetch: true,
        },
        ScheduledAssetWork {
            asset: &b0,
            ladder_cells: ladder_with_fine.clone(),
            is_prefetch: false,
        },
        ScheduledAssetWork {
            asset: &b1,
            ladder_cells: ladder_with_fine.clone(),
            is_prefetch: false,
        },
        ScheduledAssetWork {
            asset: &scl,
            ladder_cells: ladder_with_fine,
            is_prefetch: false,
        },
    ];

    let submitted: Mutex<Vec<(String, TileKey)>> = Mutex::new(Vec::new());
    schedule_assets_two_sweep_round_robin_with(
        &work,
        &rt,
        &gpu_cache,
        &pending,
        |asset, tile, _rt| {
            lock_unpoisoned(&submitted).push((asset.label().to_owned(), tile.key));
            true
        },
    );

    let order = lock_unpoisoned(&submitted).clone();
    // Sweep 1 submits coarse roots for all primary assets (B04, B08, SCL) BEFORE
    // any adjacent prefetch asset (PREF), and blocks finer rungs until roots land!
    assert_eq!(order.len(), 4);
    assert_eq!(order[0].0, "B04");
    assert_eq!(order[0].1.level, root_lvl);
    assert_eq!(order[1].0, "B08");
    assert_eq!(order[1].1.level, root_lvl);
    assert_eq!(order[2].0, "SCL");
    assert_eq!(order[2].1.level, root_lvl);
    assert_eq!(order[3].0, "PREF");
    assert_eq!(order[3].1.level, root_lvl);

    // Clean up admitted in-flight entries and shut down test pools.
    rt.cancel_sources([
        b0.source_id(),
        b1.source_id(),
        scl.source_id(),
        pref.source_id(),
    ]);
    shutdown.cancel();
}

#[test]
fn two_sweep_round_robin_interleaves_fine_tiles_and_cancels_unsubmitted_on_saturation() {
    let (rt, pending, shutdown) = make_test_runtime(8);
    let gpu_cache = GpuTileCache::new(64 * 1024 * 1024);

    let s1 = make_multi_level_asset(11, "Scene1");
    let s2 = make_multi_level_asset(12, "Scene2");

    // Supply level-0 fine cells directly as depth-0 rung (4 cells each) to test
    // 1-tile-per-asset round-robin interleaving + saturation cancellation.
    let work = vec![
        ScheduledAssetWork {
            asset: &s1,
            ladder_cells: vec![(0u8, vec![(0, 0), (1, 0), (0, 1), (1, 1)])],
            is_prefetch: false,
        },
        ScheduledAssetWork {
            asset: &s2,
            ladder_cells: vec![(0u8, vec![(0, 0), (1, 0), (0, 1), (1, 1)])],
            is_prefetch: false,
        },
    ];

    let mut seen: Vec<(String, u32, u32)> = Vec::new();
    let mut accepted = 0usize;
    schedule_assets_two_sweep_round_robin_with(
        &work,
        &rt,
        &gpu_cache,
        &pending,
        |asset, tile, rt| {
            if accepted < 3 {
                accepted += 1;
                seen.push((asset.label().to_owned(), tile.key.x, tile.key.y));
                true
            } else {
                // Simulate pool saturation rejecting the 4th tile.
                let _ = rt.cancel_pointwise_in_flight(&tile.key, tile.job_id);
                false
            }
        },
    );

    // Must interleave Scene1(0,0), Scene2(0,0), Scene1(1,0) before saturation!
    assert_eq!(
        seen,
        vec![
            ("Scene1".to_owned(), 0, 0),
            ("Scene2".to_owned(), 0, 0),
            ("Scene1".to_owned(), 1, 0),
        ]
    );
    // Only the 3 accepted tiles may remain in_flight; the 5 rejected/unsubmitted
    // tiles must have been cancelled cleanly with zero TileScheduler leaks!
    let total_in_flight = rt.active_in_flight_for_stream(s1.meta().stream_key())
        + rt.active_in_flight_for_stream(s2.meta().stream_key());
    assert_eq!(total_in_flight, 3);

    rt.cancel_sources([s1.source_id(), s2.source_id()]);
    shutdown.cancel();
}

#[test]
fn remote_io_queue_full_arms_backoff_and_reports_is_full_reason() {
    let (rt, _pending, shutdown) = make_test_runtime(1);
    let blocker = Arc::new(std::sync::Barrier::new(2));
    let b1 = Arc::clone(&blocker);

    // 1. Occupy the single worker thread.
    let c1 = CancelToken::new();
    assert!(rt.try_submit_guarded(
        &rt.remote_pool,
        DecodeJob {
            key: DecodeJobKey::Open(1),
            priority: veldmap_core::tile::TilePriority::default(),
            queued_bytes: 1024,
            cancel: c1,
            work: Box::new(move || {
                b1.wait();
            }),
        },
        false,
        || panic!("worker slot should accept first job"),
    ));

    // Give the worker a moment to dequeue job 1, then fill the 1-slot queue.
    std::thread::sleep(std::time::Duration::from_millis(20));
    let c2 = CancelToken::new();
    assert!(rt.try_submit_guarded(
        &rt.remote_pool,
        DecodeJob {
            key: DecodeJobKey::Open(2),
            priority: veldmap_core::tile::TilePriority::default(),
            queued_bytes: 1024,
            cancel: c2,
            work: Box::new(|| {}),
        },
        false,
        || panic!("queue slot should accept second job"),
    ));

    // 3rd job hits SubmitError::Full -> reports `is_full == true` and arms submit backoff.
    let mut saw_full = None;
    let c3 = CancelToken::new();
    let ok = rt.try_submit_guarded_with_reason(
        &rt.remote_pool,
        DecodeJob {
            key: DecodeJobKey::Open(3),
            priority: veldmap_core::tile::TilePriority::default(),
            queued_bytes: 1024,
            cancel: c3,
            work: Box::new(|| {}),
        },
        true,
        |is_full| {
            saw_full = Some(is_full);
        },
    );
    assert!(!ok);
    assert_eq!(saw_full, Some(true));
    assert!(rt.is_submit_backoff_active());
    assert!(rt.retry_delay().is_some());

    blocker.wait();
    shutdown.cancel();
}

#[test]
fn dem_mosaic_layer_never_requests_automatic_band_stats() {
    let layer = OverlayLayer::from_dem_mosaic(
        LayerId::from_raw_for_test(42),
        DemMosaicOpenRequest::cop_dem_glo30(),
    );
    assert!(layer.stats_target_asset().is_none());
    assert!(layer.needs_band_stats().is_none());
}

#[test]
fn two_sweep_round_robin_isolates_remote_saturation_from_local_assets() {
    use veldmap_net::test_support::{MockHttpServer, serve_byte_range};
    use veldmap_net::{NetConfig, NetContext};

    use crate::layers::asset::{RemoteAssetMeta, StacCogAuthMode};
    use crate::layers::prefetch::RemotePrefetcher;

    let (rt, pending, shutdown) = make_test_runtime(8);
    let gpu_cache = GpuTileCache::new(64 * 1024 * 1024);

    // Build a genuine remote COG asset served over a local mock HTTP server.
    let bytes = Arc::new(
        build_tiled_f32_epsg4326_point_cog_bytes(47, 10, 1024, 256, |_, _| 2.0)
            .expect("build 1024x1024 cog"),
    );
    let bytes_srv = Arc::clone(&bytes);
    let server = MockHttpServer::start_sync(move |req, _stop| {
        Some(serve_byte_range(
            &bytes_srv,
            req.header("range"),
            Some("\"cog-v1\""),
        ))
    });
    let net = Arc::new(NetContext::new(NetConfig::default()).expect("net context"));
    let url = format!("{}/remote.tif", server.base_url());
    let prefetcher = RemotePrefetcher::open_http_range_blocking(&net, &url, Vec::new(), &shutdown)
        .expect("open remote prefetcher");
    let budget = MemoryBudget::default();
    let tiff = Arc::new(
        TiffSource::open(
            prefetcher.as_byte_source(),
            prefetcher.fingerprint(),
            &budget,
            &shutdown,
        )
        .expect("open remote tiff"),
    );
    let src: Arc<dyn RasterSource> = tiff;
    let desc = src.description();
    let frame = frame_from_description(desc).expect("frame");
    let spec = stream_spec_for_band(BandKey::Index(0), PixelFormat::R32Float);
    let meta = src.pyramid_meta(spec).expect("meta");
    let geo = GeoBinding::new(frame, desc.width, desc.height, meta.max_level(), None, 99);
    let remote = RasterAsset::new(
        "RemoteCOG".to_owned(),
        LayerOrigin::remote(
            RemoteAssetMeta {
                canonical_url: url.clone(),
                display_url: url,
                auth_mode: StacCogAuthMode::None,
                external_bands: Vec::new(),
                stac_item_href: None,
                asset_key: None,
                refresh_policy: None,
            },
            prefetcher,
            Arc::clone(&src),
        ),
        src,
        geo,
        meta,
    );
    assert!(remote.is_remote());

    let local = make_multi_level_asset(77, "LocalCOG");
    assert!(!local.is_remote());

    let work = vec![
        ScheduledAssetWork {
            asset: &remote,
            ladder_cells: vec![(0u8, vec![(0, 0), (1, 0)])],
            is_prefetch: false,
        },
        ScheduledAssetWork {
            asset: &local,
            ladder_cells: vec![(0u8, vec![(0, 0), (1, 0)])],
            is_prefetch: false,
        },
    ];

    let mut submitted_local = 0usize;
    schedule_assets_two_sweep_round_robin_with(
        &work,
        &rt,
        &gpu_cache,
        &pending,
        |asset, tile, rt| {
            if asset.is_remote() {
                // Simulate remote pool saturation rejecting the first remote tile.
                let _ = rt.cancel_pointwise_in_flight(&tile.key, tile.job_id);
                false
            } else {
                submitted_local += 1;
                true
            }
        },
    );

    assert_eq!(
        submitted_local, 2,
        "remote saturation must not block local asset submission"
    );
    assert_eq!(
        rt.active_in_flight_for_stream(remote.meta().stream_key()),
        0,
        "all unsubmitted remote tiles must be cancelled cleanly"
    );
    assert_eq!(rt.active_in_flight_for_stream(local.meta().stream_key()), 2);

    rt.cancel_sources([remote.source_id(), local.source_id()]);
    shutdown.cancel();
    if let Ok(net) = Arc::try_unwrap(net) {
        net.shutdown();
    }
    drop(server);
}
