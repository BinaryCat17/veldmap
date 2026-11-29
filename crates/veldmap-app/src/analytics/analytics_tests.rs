//! Comprehensive end-to-end unit & integration tests for Slice 5B-2b:
//! - Mixed-GSD `BandMath` (10 m NIR + 20 m Red) + 20 m `SCL` (`GDAL_NODATA = 0`
//!   & cloud class `9`) multi-polygon AOI zonal statistics with interior holes,
//!   comparing `Unweighted` vs `CosLat` weighting.
//! - Multi-epoch `Timeline` 1D pixel & zonal time-series with unopened epoch
//!   streaming, partial-failure resilience, and `CancelToken` cancellation.
//! - Remote HTTP Range COG chunk-batched zonal scan inside a tight
//!   `PrefetchBudget` (`cap = 128 KiB`, batch `<= 64 KiB`) + `401` STAC item
//!   refresh retry preserving workspace `scope_epoch` on `StacItemFlightCache`.
//! - RFC 4180 CSV export for 1D pixel series and multi-polygon zonal series.
//! - `AnalyticsController` background worker lifecycle, linked highlight, and
//!   deterministic shutdown join.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use veldmap_core::budget::MemoryBudget;
use veldmap_core::geo::{
    Frame, GeoJsonFeature, GeoJsonFeatureCollection, GeoJsonGeometry, GeoPoint, Polygon,
    Projection, Ring,
};
use veldmap_core::sync::{CancelToken, Wakeup};
use veldmap_net::{NetConfig, NetContext, StacAuth};
use veldmap_raster::test_support::{write_tiled_f32_geotiff, write_tiled_scl_u8_geotiff};
use veldmap_raster::{TwoLaneDecodePool, TwoLaneDecodePoolConfig};

use crate::band_math::BandMathFormula;
use crate::gpu_tiles::PendingUploads;
use crate::layers::{
    LayerId, LocalBandMathInput, LocalBandMathSpec, OpenOverlayRequest, OverlayManager,
    OverlayManagerDeps, RemoteCogSourceSpec, StacCogAuthMode, StacItemRefreshPolicy,
    TimelineEpochSourceSpec, TimelineEpochSpec, TimelineOpenRequest,
};

use super::{
    AnalyticsController, AnalyticsResult, EpochRowStatus, WeightMode, export_pixel_series_csv,
    export_zonal_series_csv, run_pixel_series_job, run_zonal_series_job,
};

struct TestHarness {
    overlays: OverlayManager,
    decode_pool: Option<TwoLaneDecodePool>,
    net: Arc<NetContext>,
    shutdown: CancelToken,
    tmp_dir: PathBuf,
}

impl TestHarness {
    fn new(tag: &str, remote_prefetch_bytes: usize) -> Self {
        let tmp_dir =
            std::env::temp_dir().join(format!("veldmap_5b2b_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        std::fs::create_dir_all(&tmp_dir).expect("create test temp dir");

        let budget = MemoryBudget {
            remote_prefetch_bytes,
            ..MemoryBudget::default()
        };
        let net =
            Arc::new(NetContext::new(NetConfig::from_budget(&budget)).expect("init NetContext"));
        let shutdown = CancelToken::new();
        let decode_pool = TwoLaneDecodePool::spawn(
            TwoLaneDecodePoolConfig::from_budget(&budget),
            shutdown.clone(),
        );
        let pending = PendingUploads::with_max_queued_bytes(budget.queued_upload_bytes);
        let done_tx = pending.sender().expect("upload sender");
        let wakeup: Wakeup = Arc::new(|| {});
        let overlays = OverlayManager::new(OverlayManagerDeps {
            budget,
            disk_cache: None,
            net: Some(Arc::clone(&net)),
            fast_pool: decode_pool.fast_handle(),
            bulk_pool: decode_pool.bulk_handle(),
            done_tx,
            wakeup,
            shutdown: shutdown.clone(),
        });
        Self {
            overlays,
            decode_pool: Some(decode_pool),
            net,
            shutdown,
            tmp_dir,
        }
    }

    fn open_local_sync(&mut self, path: &std::path::Path) -> LayerId {
        self.overlays
            .begin_open_file(OpenOverlayRequest {
                path,
                fly_to: false,
                visible: true,
                opacity: 1.0,
                crs_override: None,
                style: None,
                restore_id: None,
            })
            .expect("queue local open");
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let (events, _) = self.overlays.poll_io_events();
            for ev in events {
                if let crate::layers::OverlayIoEvent::Opened { id, .. } = ev {
                    return id;
                }
                if let crate::layers::OverlayIoEvent::Failed { error, .. } = ev {
                    panic!("local open failed: {error}");
                }
            }
            assert!(
                Instant::now() < deadline,
                "timed out opening {}",
                path.display()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for TestHarness {
    fn drop(&mut self) {
        self.overlays.begin_shutdown();
        self.shutdown.cancel();
        self.net.signal_shutdown();
        if let Some(pool) = self.decode_pool.take() {
            pool.shutdown();
        }
        self.overlays.finish_shutdown();
        self.net.shutdown();
        let _ = std::fs::remove_dir_all(&self.tmp_dir);
    }
}

fn utm37_frame(width: u32, height: u32, scale_m: f64) -> Frame {
    let proj = Projection::from_epsg(32637).expect("UTM 37N");
    Frame::from_pixel_affine(
        proj,
        [scale_m, 0.0, 500_000.0, 0.0, -scale_m, 5_250_000.0],
        width,
        height,
    )
    .expect("valid UTM frame")
}

fn rect_ring_on_frame(frame: &Frame, w: u32, h: u32, x0: f64, y0: f64, x1: f64, y1: f64) -> Ring {
    let pt = |px: f64, py: f64| {
        let (lat, lon) = frame.geodetic(px / f64::from(w), py / f64::from(h));
        GeoPoint::new(lat, lon)
    };
    Ring {
        points: vec![pt(x0, y0), pt(x1, y0), pt(x1, y1), pt(x0, y1)],
    }
}

#[test]
fn mixed_gsd_band_math_with_scl_mask_and_holes_zonal_stats_and_csv() {
    let mut h = TestHarness::new("mixed_gsd_zonal", 2 * 1024 * 1024);

    // 10 m NIR (32x32) = 0.8 everywhere except pixel (1,1) = nodata (-9999).
    let nir_path = h.tmp_dir.join("nir_10m.tif");
    write_tiled_f32_geotiff(&nir_path, 32, 32, 16, 10.0, Some(-9999.0), None, |x, y| {
        if x == 1 && y == 1 { -9999.0 } else { 0.8 }
    })
    .expect("write NIR");

    // 20 m Red (16x16, covering exact same 320x320 m extent) = 0.2 everywhere.
    // NDVI = (0.8 - 0.2) / (0.8 + 0.2) = 0.6.
    let red_path = h.tmp_dir.join("red_20m.tif");
    write_tiled_f32_geotiff(&red_path, 16, 16, 16, 20.0, None, None, |_, _| 0.2)
        .expect("write Red");

    // 20 m SCL (16x16, GDAL_NODATA = 0):
    // - column sx == 0 (10 m px in 0..2) -> class 0 (ESA No Data, masked by bit 0)
    // - column sx == 1 (10 m px in 2..4) -> class 9 (Cloud High Prob, masked by bit 9)
    // - all other columns -> class 4 (Vegetation, unmasked)
    let scl_path = h.tmp_dir.join("scl_20m.tif");
    write_tiled_scl_u8_geotiff(&scl_path, 16, 16, 16, 20.0, |sx, _| match sx {
        0 => 0,
        1 => 9,
        _ => 4,
    })
    .expect("write SCL");

    let nir_id = h.open_local_sync(&nir_path);
    let red_id = h.open_local_sync(&red_path);
    let scl_id = h.open_local_sync(&scl_path);

    let (bm_id, _, _) = h
        .overlays
        .create_band_math_from_loaded(LocalBandMathSpec {
            title: "Mixed-GSD NDVI".to_owned(),
            formula: BandMathFormula::NormalizedDiff,
            inputs: vec![
                LocalBandMathInput {
                    layer_id: nir_id,
                    band_index: 0,
                    label: "NIR".to_owned(),
                },
                LocalBandMathInput {
                    layer_id: red_id,
                    band_index: 0,
                    label: "Red".to_owned(),
                },
            ],
            scl: Some(LocalBandMathInput {
                layer_id: scl_id,
                band_index: 0,
                label: "SCL".to_owned(),
            }),
        })
        .expect("create BandMath");

    let frame = utm37_frame(32, 32, 10.0);

    // Parcel 1: 10 m pixels [0..10) x [0..10) = 100 px, minus hole [4..8) x [4..8) = 16 px -> 84 px.
    // Within those 84 px:
    // - x in 0..4 (4 cols * 10 rows = 40 px): SCL class 0 (x=0,1) or 9 (x=2,3) -> ALL 40 SCL masked!
    //   (Notice pixel (1,1) is also NIR nodata, and SCL mask takes canonical precedence over nodata!)
    // - x in 4..10 minus hole [4..8)x[4..8) = 60 - 16 = 44 valid pixels, each NDVI = 0.6!
    let p1 = Polygon {
        exterior: rect_ring_on_frame(&frame, 32, 32, 0.0, 0.0, 10.0, 10.0),
        holes: vec![rect_ring_on_frame(&frame, 32, 32, 4.0, 4.0, 8.0, 8.0)],
    };
    // Parcel 2: 10 m pixels [0..2) x [10..14) = 8 px, ALL on SCL class 0 -> entirely SCL masked!
    let p2 = Polygon {
        exterior: rect_ring_on_frame(&frame, 32, 32, 0.0, 10.0, 2.0, 14.0),
        holes: Vec::new(),
    };
    let collection = GeoJsonFeatureCollection {
        features: vec![
            GeoJsonFeature::new(Some("North Plot".into()), GeoJsonGeometry::Polygon(p1))
                .with_id("PARCEL-1"),
            GeoJsonFeature::new(Some("Clouded Strip".into()), GeoJsonGeometry::Polygon(p2))
                .with_id("PARCEL-2"),
        ],
    };

    let target = h
        .overlays
        .snapshot_analytics_target(bm_id)
        .expect("snapshot target");
    let cancel = CancelToken::new();
    let res = run_zonal_series_job(
        &target,
        "test_parcels.geojson",
        &collection,
        WeightMode::Unweighted,
        &cancel,
        |_| {},
    )
    .expect("zonal stats succeeded");

    assert_eq!(res.rows.len(), 2);
    let r1 = &res.rows[0];
    assert_eq!(r1.polygon_id, "PARCEL-1");
    assert_eq!(r1.status, EpochRowStatus::Ok);
    assert_eq!(r1.stats.valid_px, 44);
    assert_eq!(r1.stats.scl_masked_px, 40);
    assert_eq!(r1.stats.nodata_px, 0);
    assert!((r1.stats.mean.expect("mean") - 0.6).abs() < 1e-6);
    assert!((r1.stats.median.expect("median") - 0.6).abs() < 1e-6);
    assert!(r1.stats.area_m2 > 7_500.0 && r1.stats.area_m2 < 9_200.0);

    let r2 = &res.rows[1];
    assert_eq!(r2.polygon_id, "PARCEL-2");
    assert_eq!(r2.status, EpochRowStatus::SclMasked);
    assert_eq!(r2.stats.valid_px, 0);
    assert_eq!(r2.stats.scl_masked_px, 8);
    assert_eq!(r2.stats.mean, None);

    // Latitude-varying raster verifies CosLat actually differs from Unweighted.
    let grad_path = h.tmp_dir.join("lat_gradient.tif");
    write_tiled_f32_geotiff(&grad_path, 16, 16, 16, 10_000.0, None, None, |_x, y| {
        (y as f32) * 10.0
    })
    .expect("write lat gradient");
    let grad_id = h.open_local_sync(&grad_path);
    let grad_target = h
        .overlays
        .snapshot_analytics_target(grad_id)
        .expect("snapshot gradient");
    let grad_frame = utm37_frame(16, 16, 10_000.0);
    let grad_col = GeoJsonFeatureCollection {
        features: vec![GeoJsonFeature::new(
            Some("Full".into()),
            GeoJsonGeometry::Polygon(Polygon {
                exterior: rect_ring_on_frame(&grad_frame, 16, 16, 0.0, 0.0, 16.0, 16.0),
                holes: Vec::new(),
            }),
        )],
    };
    let unw = run_zonal_series_job(
        &grad_target,
        "grad",
        &grad_col,
        WeightMode::Unweighted,
        &cancel,
        |_| {},
    )
    .expect("unweighted grad");
    let cos = run_zonal_series_job(
        &grad_target,
        "grad",
        &grad_col,
        WeightMode::CosLat,
        &cancel,
        |_| {},
    )
    .expect("cos_lat grad");
    // Northern rows (smaller y, lower values) have smaller cos(lat) than
    // southern rows (larger y, higher values), so CosLat mean > Unweighted mean.
    assert!(
        cos.rows[0].stats.mean.expect("cos mean")
            > unw.rows[0].stats.mean.expect("unweighted mean") + 0.05
    );

    // RFC 4180 CSV export preserves SCL-masked empty stats + audit counts + provenance.
    let csv = export_zonal_series_csv(&res);
    assert!(csv.contains("\r\n"));
    assert!(csv.contains("PARCEL-1,North Plot,0,,ok,44,40,0,"));
    assert!(csv.contains("PARCEL-2,Clouded Strip,0,,scl_masked,0,8,0,"));
    assert!(csv.contains("unweighted,false,0.60000000"));
    assert!(csv.contains("EPSG:32637"));
}

#[test]
fn timeline_streams_unopened_epochs_handles_partial_failure_and_cancellation() {
    let mut h = TestHarness::new("timeline_partial", 2 * 1024 * 1024);

    let ep0_path = h.tmp_dir.join("2025-05-01.tif");
    let ep1_missing = h.tmp_dir.join("2025-06-01_missing.tif");
    let ep2_path = h.tmp_dir.join("2025-07-01.tif");

    write_tiled_f32_geotiff(
        &ep0_path,
        16,
        16,
        16,
        10.0,
        None,
        Some((1.0, 0.0, "m")),
        |_, _| 10.0,
    )
    .expect("write ep0");
    write_tiled_f32_geotiff(
        &ep2_path,
        16,
        16,
        16,
        10.0,
        None,
        Some((1.0, 0.0, "m")),
        |_, _| 25.0,
    )
    .expect("write ep2");

    let (tl_id, _) = h
        .overlays
        .open_timeline(TimelineOpenRequest {
            title: "Season Series".to_owned(),
            epochs: vec![
                TimelineEpochSpec {
                    label: "2025-05-01".to_owned(),
                    date_label: "2025-05-01".to_owned(),
                    sort_key: "2025-05-01".to_owned(),
                    cloud_cover: Some(5.0),
                    source: TimelineEpochSourceSpec::LocalSingle {
                        path: ep0_path,
                        crs_override: None,
                    },
                },
                TimelineEpochSpec {
                    label: "2025-06-01".to_owned(),
                    date_label: "2025-06-01".to_owned(),
                    sort_key: "2025-06-01".to_owned(),
                    cloud_cover: Some(12.0),
                    source: TimelineEpochSourceSpec::LocalSingle {
                        path: ep1_missing,
                        crs_override: None,
                    },
                },
                TimelineEpochSpec {
                    label: "2025-07-01".to_owned(),
                    date_label: "2025-07-01".to_owned(),
                    sort_key: "2025-07-01".to_owned(),
                    cloud_cover: Some(2.0),
                    source: TimelineEpochSourceSpec::LocalSingle {
                        path: ep2_path,
                        crs_override: None,
                    },
                },
            ],
            recipe_preset: None,
            band_math_style: None,
            single_style: None,
            active_idx: None,
            compare: None,
            max_cloud_cover: None,
            diff_colormap: None,
            diff_invert_colormap: false,
            diff_stretch_min: None,
            diff_stretch_max: None,
            visible: true,
            opacity: 1.0,
            fly_to: false,
        })
        .expect("open timeline");

    let target = h
        .overlays
        .snapshot_analytics_target(tl_id)
        .expect("snapshot timeline");
    let frame = utm37_frame(16, 16, 10.0);
    let (lat, lon) = frame.geodetic(0.5, 0.5);
    let pt = GeoPoint::new(lat, lon);

    // 1. Partial-failure resilience on 1D pixel series.
    let cancel = CancelToken::new();
    let px_res = run_pixel_series_job(&target, pt, &cancel, |_| {}).expect("pixel series");
    assert_eq!(px_res.points.len(), 3);
    assert_eq!(px_res.points[0].status, EpochRowStatus::Ok);
    assert!((px_res.points[0].value.expect("ep0") - 10.0).abs() < 1e-6);
    assert_eq!(px_res.points[1].status, EpochRowStatus::Failed);
    assert!(px_res.points[1].error.is_some());
    assert_eq!(px_res.points[2].status, EpochRowStatus::Ok);
    assert!((px_res.points[2].value.expect("ep2") - 25.0).abs() < 1e-6);

    let px_csv = export_pixel_series_csv(&px_res);
    assert!(px_csv.contains("2025-05-01T00:00:00Z,ok,10.00000000"));
    assert!(px_csv.contains("2025-06-01T00:00:00Z,failed,,"));
    assert!(px_csv.contains("2025-07-01T00:00:00Z,ok,25.00000000"));

    // 2. Partial-failure resilience on multi-epoch zonal series.
    let poly = Polygon {
        exterior: rect_ring_on_frame(&frame, 16, 16, 2.0, 2.0, 10.0, 10.0),
        holes: Vec::new(),
    };
    let col = Arc::new(GeoJsonFeatureCollection {
        features: vec![GeoJsonFeature::new(
            Some("Block A".into()),
            GeoJsonGeometry::Polygon(poly),
        )],
    });
    let zonal = run_zonal_series_job(
        &target,
        "blocks.geojson",
        &col,
        WeightMode::Unweighted,
        &cancel,
        |_| {},
    )
    .expect("timeline zonal");
    assert_eq!(zonal.rows.len(), 3);
    assert_eq!(zonal.rows[0].status, EpochRowStatus::Ok);
    assert_eq!(zonal.rows[1].status, EpochRowStatus::Failed);
    assert_eq!(zonal.rows[2].status, EpochRowStatus::Ok);

    // 3. Cancellation stops cleanly.
    cancel.cancel();
    let cancelled_err = run_zonal_series_job(
        &target,
        "blocks.geojson",
        &col,
        WeightMode::Unweighted,
        &cancel,
        |_| {},
    )
    .expect_err("cancelled scan must abort");
    assert_eq!(cancelled_err, "cancelled");

    // 4. AnalyticsController lifecycle, linked highlight, and deterministic shutdown.
    let ctrl_shutdown = CancelToken::new();
    let mut ctrl = AnalyticsController::new(Arc::new(|| {}), ctrl_shutdown.clone());
    ctrl.start_zonal_series(
        h.overlays
            .snapshot_analytics_target(tl_id)
            .expect("target for ctrl"),
        crate::vectors::VectorLayerId::from_raw_for_test(1),
        "blocks.geojson".to_owned(),
        Arc::clone(&col),
        WeightMode::Unweighted,
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while ctrl.is_running() {
        let _ = ctrl.poll();
        assert!(Instant::now() < deadline, "controller scan timed out");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(matches!(ctrl.result(), Some(AnalyticsResult::Zonal(_))));
    assert!(ctrl.try_select_zonal_polygon_at(pt));
    assert!(ctrl.draw_highlight_layer().is_some());
    ctrl.begin_shutdown();
    ctrl.join();
}

/// Spawn a minimal HTTP/1.1 Range + STAC item mock server that rejects
/// `?token=expired` with `401 Unauthorized` and serves `?token=fresh` with
/// `206 Partial Content`.
fn spawn_mock_range_and_stac_server(
    cog_bytes: Vec<u8>,
) -> (
    String,
    Arc<AtomicUsize>,
    Arc<AtomicUsize>,
    std::thread::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock HTTP");
    let addr = listener.local_addr().expect("local addr");
    let base_url = format!("http://{addr}");
    let range_gets = Arc::new(AtomicUsize::new(0));
    let range_gets_srv = Arc::clone(&range_gets);
    let stac_refreshes = Arc::new(AtomicUsize::new(0));
    let stac_refreshes_srv = Arc::clone(&stac_refreshes);
    let base_clone = base_url.clone();

    let handle = std::thread::spawn(move || {
        listener.set_nonblocking(false).expect("blocking listener");
        let deadline = Instant::now() + Duration::from_secs(15);
        for stream in listener.incoming() {
            if Instant::now() > deadline {
                break;
            }
            let Ok(mut stream) = stream else { break };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut req_buf = [0u8; 4096];
            let Ok(n) = stream.read(&mut req_buf) else {
                continue;
            };
            if n == 0 {
                continue;
            }
            let req = String::from_utf8_lossy(&req_buf[..n]);
            let first_line = req.lines().next().unwrap_or("");
            let path = first_line.split_whitespace().nth(1).unwrap_or("/");

            if path == "/shutdown" {
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
                break;
            }
            if path == "/stac/item.json" {
                stac_refreshes_srv.fetch_add(1, Ordering::Relaxed);
                let body = format!(
                    r#"{{"type":"Feature","id":"item-1","bbox":[39.0,47.0,40.0,48.0],"geometry":null,"properties":{{"datetime":"2025-07-15T00:00:00Z"}},"assets":{{"data":{{"href":"{base_clone}/cog.tif?X-Amz-Signature=fresh"}}}}}}"#
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
                continue;
            }
            if path.starts_with("/cog.tif") {
                if path.contains("expired_all") {
                    let _ = stream.write_all(
                        b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 7\r\nConnection: close\r\n\r\nexpired",
                    );
                    continue;
                }
                let total = cog_bytes.len();
                let mut start = 0usize;
                let mut end = total.saturating_sub(1);
                for line in req.lines() {
                    if let Some(rest) = line
                        .strip_prefix("Range: bytes=")
                        .or_else(|| line.strip_prefix("range: bytes="))
                    {
                        let parts: Vec<&str> = rest.trim().split('-').collect();
                        if parts.len() == 2 {
                            if let Ok(s) = parts[0].parse::<usize>() {
                                start = s;
                            }
                            if let Ok(e) = parts[1].parse::<usize>() {
                                end = e.min(total.saturating_sub(1));
                            }
                        }
                    }
                }
                // `midscan_expired` lets the head probe (`start == 0`) and
                // trailing IFD/tag block (`start >= 393_216`) succeed during
                // open, then returns `401` on mid-scan tile blocks
                // (`262_144..393_216`) to exercise
                // `prefetch_band_batch_with_retry -> refresh_and_reopen_remote_band`.
                if path.contains("midscan_expired") && (262_144..393_216).contains(&start) {
                    let _ = stream.write_all(
                        b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 7\r\nConnection: close\r\n\r\nexpired",
                    );
                    continue;
                }
                range_gets_srv.fetch_add(1, Ordering::Relaxed);
                let slice = &cog_bytes[start..=end];
                let header = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{total}\r\nETag: \"strong-etag-1\"\r\nAccept-Ranges: bytes\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    slice.len()
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(slice);
            }
        }
    });
    (base_url, range_gets, stac_refreshes, handle)
}

#[test]
fn remote_cog_batched_prefetch_within_tight_budget_and_401_stac_refresh() {
    // Tight 128 KiB PrefetchBudget -> batch cap = 64 KiB (1 block per batch!).
    let mut h = TestHarness::new("remote_batched_cog", 128 * 1024);

    // Build a 384x256 tiled F32 COG with 128x128 tiles (6 tiles = 384 KiB >
    // 256 KiB head probe + > 128 KiB PrefetchBudget!) so tiles past 256 KiB
    // require mid-scan range GETs that trigger `midscan_expired` 401 refresh!
    let cog_path = h.tmp_dir.join("multi_tile.tif");
    write_tiled_f32_geotiff(&cog_path, 384, 256, 128, 10.0, None, None, |x, _| {
        if x < 128 {
            1.0
        } else if x < 256 {
            2.0
        } else {
            3.0
        }
    })
    .expect("write multi-tile COG");
    let cog_bytes = std::fs::read(&cog_path).expect("read COG bytes");
    assert!(
        cog_bytes.len() > 300 * 1024,
        "COG must exceed 256 KiB head probe to exercise mid-scan range GETs & 401 refresh"
    );

    let (base_url, range_gets, stac_refreshes, server_handle) =
        spawn_mock_range_and_stac_server(cog_bytes);

    let (tl_id, _) = h
        .overlays
        .open_timeline(TimelineOpenRequest {
            title: "Remote COG Timeline".to_owned(),
            epochs: vec![TimelineEpochSpec {
                label: "2025-07-15".to_owned(),
                date_label: "2025-07-15".to_owned(),
                sort_key: "2025-07-15T00:00:00Z".to_owned(),
                cloud_cover: None,
                source: TimelineEpochSourceSpec::RemoteSingle {
                    remote: RemoteCogSourceSpec {
                        url: format!("{base_url}/cog.tif?X-Amz-Signature=midscan_expired"),
                        auth_mode: StacCogAuthMode::None,
                        extra_headers: Vec::new(),
                        external_bands: Vec::new(),
                        stac_item_href: Some(format!("{base_url}/stac/item.json")),
                        asset_key: Some("data".to_owned()),
                        refresh_policy: Some(StacItemRefreshPolicy {
                            item_auth: StacAuth::None,
                            asset_auth_origin: None,
                            asset_headers: Vec::new(),
                        }),
                    },
                    is_scl: false,
                },
            }],
            recipe_preset: None,
            band_math_style: None,
            single_style: None,
            active_idx: None,
            compare: None,
            max_cloud_cover: None,
            diff_colormap: None,
            diff_invert_colormap: false,
            diff_stretch_min: None,
            diff_stretch_max: None,
            visible: true,
            opacity: 1.0,
            fly_to: false,
        })
        .expect("open remote timeline");

    let target = h
        .overlays
        .snapshot_analytics_target(tl_id)
        .expect("snapshot remote timeline");
    let frame = utm37_frame(384, 256, 10.0);
    // Polygon spanning all 6 tiles ([0..384) x [0..256)).
    let poly = Polygon {
        exterior: rect_ring_on_frame(&frame, 384, 256, 0.0, 0.0, 384.0, 256.0),
        holes: Vec::new(),
    };
    let col = GeoJsonFeatureCollection {
        features: vec![
            GeoJsonFeature::new(Some("All 6 Tiles".into()), GeoJsonGeometry::Polygon(poly))
                .with_id("REMOTE-1"),
        ],
    };
    let cancel = CancelToken::new();
    let res = run_zonal_series_job(
        &target,
        "remote_aoi.geojson",
        &col,
        WeightMode::Unweighted,
        &cancel,
        |_| {},
    )
    .expect("batched remote COG zonal scan must succeed after mid-scan 401 refresh");

    assert_eq!(res.rows.len(), 1);
    assert_eq!(
        res.rows[0].status,
        EpochRowStatus::Ok,
        "unexpected failure: {:?}",
        res.rows[0].error
    );
    assert_eq!(res.rows[0].stats.valid_px, 384 * 256);
    // Mean of equal thirds {1.0, 2.0, 3.0} is exactly 2.0!
    assert!((res.rows[0].stats.mean.expect("mean") - 2.0).abs() < 1e-6);
    assert!(range_gets.load(Ordering::Relaxed) >= 3);
    assert_eq!(
        stac_refreshes.load(Ordering::Relaxed),
        1,
        "mid-scan 401 must trigger exactly one STAC refresh via refresh_and_reopen_remote_band"
    );

    // Stop mock server cleanly.
    let _ = std::net::TcpStream::connect(base_url.trim_start_matches("http://"))
        .and_then(|mut s| s.write_all(b"GET /shutdown HTTP/1.1\r\nHost: localhost\r\n\r\n"));
    let _ = server_handle.join();
}

#[test]
fn analytics_controller_clears_highlight_and_invalidates_removed_layers() {
    let mut h = TestHarness::new("controller_invalidation", 2 * 1024 * 1024);
    let tif_path = h.tmp_dir.join("simple.tif");
    write_tiled_f32_geotiff(&tif_path, 16, 16, 16, 10.0, None, None, |_, _| 42.0)
        .expect("write simple tif");
    let layer_id = h.open_local_sync(&tif_path);
    let target_zonal = h
        .overlays
        .snapshot_analytics_target(layer_id)
        .expect("snapshot simple zonal");
    let target_pixel = h
        .overlays
        .snapshot_analytics_target(layer_id)
        .expect("snapshot simple pixel");
    let frame = utm37_frame(16, 16, 10.0);
    let col = Arc::new(GeoJsonFeatureCollection {
        features: vec![GeoJsonFeature::new(
            Some("Parcel".into()),
            GeoJsonGeometry::Polygon(Polygon {
                exterior: rect_ring_on_frame(&frame, 16, 16, 2.0, 2.0, 10.0, 10.0),
                holes: Vec::new(),
            }),
        )],
    });

    let wakeup: Wakeup = Arc::new(|| {});
    let shutdown = CancelToken::new();
    let mut ctrl = AnalyticsController::new(wakeup, shutdown);
    let vec_id = crate::vectors::VectorLayerId::from_raw_for_test(1);

    ctrl.start_zonal_series(
        target_zonal,
        vec_id,
        "Drawn AOI #1".to_owned(),
        Arc::clone(&col),
        WeightMode::Unweighted,
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while ctrl.is_running() && Instant::now() < deadline {
        let _ = ctrl.poll();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(matches!(ctrl.result(), Some(AnalyticsResult::Zonal(_))));

    // Selecting polygon highlights it; hovering the same polygon is a no-op;
    // `clear_highlight` clears globe highlight while preserving cached result.
    assert!(ctrl.set_selected_polygon(Some(0)));
    assert!(ctrl.draw_highlight_layer().is_some());
    let rev_before = ctrl.highlight_rev();
    assert!(!ctrl.set_hovered_polygon(Some(0)));
    assert_eq!(ctrl.highlight_rev(), rev_before);
    assert!(ctrl.clear_highlight());
    assert!(ctrl.draw_highlight_layer().is_none());
    assert!(ctrl.result().is_some());

    // Starting a pixel click while a prior Zonal result is cached immediately
    // renders the picked point marker instead of hiding it.
    let (lat, lon) = frame.geodetic(0.5, 0.5);
    ctrl.start_pixel_series(target_pixel, GeoPoint::new(lat, lon));
    assert!(ctrl.draw_highlight_layer().is_some());
    let deadline = Instant::now() + Duration::from_secs(5);
    while ctrl.is_running() && Instant::now() < deadline {
        let _ = ctrl.poll();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(matches!(ctrl.result(), Some(AnalyticsResult::Pixel(_))));

    // Removing the referenced raster layer invalidates the result & highlight.
    assert!(ctrl.invalidate_raster_layer(layer_id));
    assert!(ctrl.result().is_none());
    assert!(ctrl.draw_highlight_layer().is_none());
}
