//! End-to-end unit & integration tests for zonal analytics and 1D time-series:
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

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use veldmap_core::geo::{
    FeatureTable, Frame, GeoJsonFeature, GeoJsonFeatureCollection, GeoJsonGeometry, GeoPoint,
    Polygon, Projection, Ring,
};
use veldmap_core::sync::{CancelToken, Wakeup};
use veldmap_net::StacAuth;
use veldmap_net::test_support::{
    MockHttpResponse, MockHttpServer, ParsedByteRange, parse_byte_range, serve_byte_range,
};
use veldmap_raster::test_support::{write_tiled_f32_geotiff, write_tiled_scl_u8_geotiff};

use crate::band_math::BandMathMode;
use crate::layers::test_support::OverlayTestHarness;
use crate::layers::{
    DemMosaicOpenRequest, DemMosaicPreset, GeocellCoord, LocalBandMathInput, LocalBandMathSpec,
    RemoteCogSourceSpec, StacCogAuthMode, StacItemRefreshPolicy, TimelineEpochSourceSpec,
    TimelineEpochSpec, TimelineOpenRequest,
};
use veldmap_core::expr::{BandExpr, DiffSign};
use veldmap_core::tile::BandKey;

use super::{
    AnalyticsController, AnalyticsMetric, AnalyticsResult, EpochRowStatus, WeightMode,
    export_pixel_series_csv, export_zonal_series_csv, run_pixel_series_job, run_zonal_series_job,
};

fn aoi_table(features: Vec<GeoJsonFeature>) -> FeatureTable {
    FeatureTable::from_geojson(&GeoJsonFeatureCollection { features })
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
    let mut h = OverlayTestHarness::with_remote_prefetch("mixed_gsd_zonal", 2 * 1024 * 1024);

    // 10 m NIR (32x32) = 0.8 everywhere except pixel (1,1) = nodata (-9999).
    let nir_path = h.path("nir_10m.tif");
    write_tiled_f32_geotiff(&nir_path, 32, 32, 16, 10.0, Some(-9999.0), None, |x, y| {
        if x == 1 && y == 1 { -9999.0 } else { 0.8 }
    })
    .expect("write NIR");

    // 20 m Red (16x16, covering exact same 320x320 m extent) = 0.2 everywhere.
    // NDVI = (0.8 - 0.2) / (0.8 + 0.2) = 0.6.
    let red_path = h.path("red_20m.tif");
    write_tiled_f32_geotiff(&red_path, 16, 16, 16, 20.0, None, None, |_, _| 0.2)
        .expect("write Red");

    // 20 m SCL (16x16, GDAL_NODATA = 0):
    // - column sx == 0 (10 m px in 0..2) -> class 0 (ESA No Data, masked by bit 0)
    // - column sx == 1 (10 m px in 2..4) -> class 9 (Cloud High Prob, masked by bit 9)
    // - all other columns -> class 4 (Vegetation, unmasked)
    let scl_path = h.path("scl_20m.tif");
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
            recipe_id: Some("ndvi".to_owned()),
            mode: BandMathMode::scalar(BandExpr::normalized_diff(0, 1), DiffSign::PostMinusPre),
            requires_vertical_metres: false,
            output_unit: None,
            inputs: vec![
                LocalBandMathInput {
                    layer_id: nir_id,
                    band: BandKey::Index(0),
                    label: "NIR".to_owned(),
                },
                LocalBandMathInput {
                    layer_id: red_id,
                    band: BandKey::Index(0),
                    label: "Red".to_owned(),
                },
            ],
            qa: Some(LocalBandMathInput {
                layer_id: scl_id,
                band: BandKey::Index(0),
                label: "SCL".to_owned(),
            }),
            qa_schema: None,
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
    let collection = aoi_table(vec![
        GeoJsonFeature::new(Some("North Plot".into()), GeoJsonGeometry::Polygon(p1))
            .with_id("PARCEL-1"),
        GeoJsonFeature::new(Some("Clouded Strip".into()), GeoJsonGeometry::Polygon(p2))
            .with_id("PARCEL-2"),
    ]);

    let target_dilated = h
        .overlays
        .snapshot_analytics_target(bm_id)
        .expect("snapshot dilated target");
    let cancel = CancelToken::new();
    let res_dilated = run_zonal_series_job(
        &target_dilated,
        "test_parcels.geojson",
        &collection,
        WeightMode::Unweighted,
        AnalyticsMetric::Default,
        &cancel,
        |_| {},
    )
    .expect("dilated zonal stats succeeded");
    // Default native 20 m (1 QA px) dilation expands SCL=9 (x=2..4) into 10 m cols x=4..6
    // (6 non-hole rows * 2 cols = 12 additional masked px), while SCL=0 on Parcel 2 stays exact.
    assert_eq!(res_dilated.rows[0].stats.valid_px, 32);
    assert_eq!(res_dilated.rows[0].stats.qa_masked_px, 52);
    assert_eq!(res_dilated.rows[1].stats.qa_masked_px, 8);

    // Setting cloud-edge dilation to 0 px restores exact 1:1 SCL pixel accounting (44 valid / 40 masked).
    let _ = h.overlays.edit_layer(
        bm_id,
        crate::layers::OverlayEdit::BandMath(crate::layers::BandMathEdit::SetQaDilationPx(0)),
    );
    let target = h
        .overlays
        .snapshot_analytics_target(bm_id)
        .expect("snapshot target");
    let res = run_zonal_series_job(
        &target,
        "test_parcels.geojson",
        &collection,
        WeightMode::Unweighted,
        AnalyticsMetric::Default,
        &cancel,
        |_| {},
    )
    .expect("zonal stats succeeded");

    assert_eq!(res.rows.len(), 2);
    let r1 = &res.rows[0];
    assert_eq!(r1.polygon_id, "PARCEL-1");
    assert_eq!(r1.status, EpochRowStatus::Ok);
    assert_eq!(r1.stats.valid_px, 44);
    assert_eq!(r1.stats.qa_masked_px, 40);
    assert_eq!(r1.stats.nodata_px, 0);
    assert!((r1.stats.mean.expect("mean") - 0.6).abs() < 1e-6);
    assert!((r1.stats.median.expect("median") - 0.6).abs() < 1e-6);
    assert!(r1.stats.area_m2 > 7_500.0 && r1.stats.area_m2 < 9_200.0);

    let r2 = &res.rows[1];
    assert_eq!(r2.polygon_id, "PARCEL-2");
    assert_eq!(r2.status, EpochRowStatus::QaMasked);
    assert_eq!(r2.stats.valid_px, 0);
    assert_eq!(r2.stats.qa_masked_px, 8);
    assert_eq!(r2.stats.mean, None);

    // Latitude-varying raster verifies CosLat actually differs from Unweighted.
    let grad_path = h.path("lat_gradient.tif");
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
    let grad_col = aoi_table(vec![GeoJsonFeature::new(
        Some("Full".into()),
        GeoJsonGeometry::Polygon(Polygon {
            exterior: rect_ring_on_frame(&grad_frame, 16, 16, 0.0, 0.0, 16.0, 16.0),
            holes: Vec::new(),
        }),
    )]);
    let unw = run_zonal_series_job(
        &grad_target,
        "grad",
        &grad_col,
        WeightMode::Unweighted,
        AnalyticsMetric::Default,
        &cancel,
        |_| {},
    )
    .expect("unweighted grad");
    let cos = run_zonal_series_job(
        &grad_target,
        "grad",
        &grad_col,
        WeightMode::CosLat,
        AnalyticsMetric::Default,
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
    assert!(csv.contains("PARCEL-2,Clouded Strip,0,,qa_masked,0,8,0,"));
    assert!(csv.contains("unweighted,false,0.60000000"));
    assert!(csv.contains("EPSG:32637"));
}

#[test]
fn timeline_streams_unopened_epochs_handles_partial_failure_and_cancellation() {
    let mut h = OverlayTestHarness::with_remote_prefetch("timeline_partial", 2 * 1024 * 1024);

    let ep0_path = h.path("2025-05-01.tif");
    let ep1_missing = h.path("2025-06-01_missing.tif");
    let ep2_path = h.path("2025-07-01.tif");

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
            recipe_id: None,
            qa_schema: None,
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
    let px_res = run_pixel_series_job(&target, pt, AnalyticsMetric::Default, &cancel, |_| {})
        .expect("pixel series");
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
    let col = Arc::new(aoi_table(vec![GeoJsonFeature::new(
        Some("Block A".into()),
        GeoJsonGeometry::Polygon(poly),
    )]));
    let zonal = run_zonal_series_job(
        &target,
        "blocks.geojson",
        &col,
        WeightMode::Unweighted,
        AnalyticsMetric::Default,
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
        AnalyticsMetric::Default,
        &cancel,
        |_| {},
    )
    .expect_err("cancelled scan must abort");
    assert_eq!(cancelled_err, "cancelled");

    // 4. AnalyticsController lifecycle, linked highlight, and deterministic shutdown.
    let ctrl_shutdown = CancelToken::new();
    let mut ctrl = AnalyticsController::new(Arc::new(|| {}), ctrl_shutdown.clone());
    ctrl.start_zonal_join(
        super::ZonalPassSpec {
            target: h
                .overlays
                .snapshot_analytics_target(tl_id)
                .expect("target for ctrl"),
            metric: AnalyticsMetric::Default,
            weighting: WeightMode::Unweighted,
        },
        Vec::new(),
        Vec::new(),
        crate::vectors::VectorLayerId::from_raw_for_test(1),
        "blocks.geojson".to_owned(),
        Arc::clone(&col),
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while ctrl.is_running() {
        let _ = ctrl.poll();
        assert!(Instant::now() < deadline, "controller scan timed out");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(matches!(ctrl.result(), Some(AnalyticsResult::Zonal(_))));
    let expected_ref = crate::vectors::FeatureRef {
        layer_id: crate::vectors::VectorLayerId::from_raw_for_test(1),
        row_index: 0,
    };
    assert_eq!(ctrl.feature_for_polygon(0), Some(expected_ref));
    assert_eq!(ctrl.polygon_for_feature(expected_ref), Some(0));
    assert!(ctrl.set_hovered_polygon(Some(0)));
    assert!(ctrl.draw_highlight_layer().is_some());
    let _ = pt;
    ctrl.begin_shutdown();
    ctrl.join();
}

/// Spawn a minimal HTTP/1.1 Range + STAC item mock server that rejects
/// `?token=expired` with `401 Unauthorized` and serves `?token=fresh` with
/// `206 Partial Content`.
fn spawn_mock_range_and_stac_server(
    cog_bytes: Vec<u8>,
) -> (MockHttpServer, Arc<AtomicUsize>, Arc<AtomicUsize>) {
    let range_gets = Arc::new(AtomicUsize::new(0));
    let range_gets_srv = Arc::clone(&range_gets);
    let stac_refreshes = Arc::new(AtomicUsize::new(0));
    let stac_refreshes_srv = Arc::clone(&stac_refreshes);

    let server = MockHttpServer::start_sync(move |req, _stop| {
        if req.path() == "/stac/item.json" {
            stac_refreshes_srv.fetch_add(1, Ordering::Relaxed);
            let base = req.base_url();
            let body = format!(
                r#"{{"type":"Feature","id":"item-1","bbox":[39.0,47.0,40.0,48.0],"geometry":null,"properties":{{"datetime":"2025-07-15T00:00:00Z"}},"assets":{{"data":{{"href":"{base}/cog.tif?X-Amz-Signature=fresh"}}}}}}"#
            );
            return Some(MockHttpResponse::json(body));
        }
        if req.path() == "/cog.tif" {
            let query = req.query().unwrap_or("");
            if query.contains("expired_all") {
                return Some(MockHttpResponse::unauthorized(b"expired".to_vec()));
            }
            let range_start = req
                .header("range")
                .and_then(|hdr| match parse_byte_range(hdr, cog_bytes.len()) {
                    ParsedByteRange::Satisfied { start, .. } => Some(start),
                    _ => None,
                })
                .unwrap_or(0);
            // `midscan_expired` lets the head probe (`start == 0`) and
            // trailing IFD/tag block (`start >= 393_216`) succeed during
            // open, then returns `401` on mid-scan tile blocks
            // (`262_144..393_216`) to exercise
            // `ManagedBandSource::prefetch_plan_with_retry -> refresh_blocking`.
            if query.contains("midscan_expired") && (262_144..393_216).contains(&range_start) {
                return Some(MockHttpResponse::unauthorized(b"expired".to_vec()));
            }
            range_gets_srv.fetch_add(1, Ordering::Relaxed);
            return Some(serve_byte_range(
                &cog_bytes,
                req.header("range"),
                Some("\"strong-etag-1\""),
            ));
        }
        Some(MockHttpResponse::not_found())
    });
    (server, range_gets, stac_refreshes)
}

#[test]
fn remote_cog_batched_prefetch_within_tight_budget_and_401_stac_refresh() {
    // Tight 128 KiB PrefetchBudget -> batch cap = 64 KiB (1 block per batch!).
    let mut h = OverlayTestHarness::with_remote_prefetch("remote_batched_cog", 128 * 1024);

    // Build a 384x256 tiled F32 COG with 128x128 tiles (6 tiles = 384 KiB >
    // 256 KiB head probe + > 128 KiB PrefetchBudget!) so tiles past 256 KiB
    // require mid-scan range GETs that trigger `midscan_expired` 401 refresh!
    let cog_path = h.path("multi_tile.tif");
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

    let (server, range_gets, stac_refreshes) = spawn_mock_range_and_stac_server(cog_bytes);
    let base_url = server.base_url();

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
                },
            }],
            recipe_id: None,
            qa_schema: None,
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
    let col = aoi_table(vec![
        GeoJsonFeature::new(Some("All 6 Tiles".into()), GeoJsonGeometry::Polygon(poly))
            .with_id("REMOTE-1"),
    ]);
    let cancel = CancelToken::new();
    let res = run_zonal_series_job(
        &target,
        "remote_aoi.geojson",
        &col,
        WeightMode::Unweighted,
        AnalyticsMetric::Default,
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
}

#[test]
fn analytics_controller_clears_highlight_and_invalidates_removed_layers() {
    let mut h =
        OverlayTestHarness::with_remote_prefetch("controller_invalidation", 2 * 1024 * 1024);
    let tif_path = h.path("simple.tif");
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
    let col = Arc::new(aoi_table(vec![GeoJsonFeature::new(
        Some("Parcel".into()),
        GeoJsonGeometry::Polygon(Polygon {
            exterior: rect_ring_on_frame(&frame, 16, 16, 2.0, 2.0, 10.0, 10.0),
            holes: Vec::new(),
        }),
    )]));

    let wakeup: Wakeup = Arc::new(|| {});
    let shutdown = CancelToken::new();
    let mut ctrl = AnalyticsController::new(wakeup, shutdown);
    let vec_id = crate::vectors::VectorLayerId::from_raw_for_test(1);

    ctrl.start_zonal_join(
        super::ZonalPassSpec {
            target: target_zonal,
            metric: AnalyticsMetric::Default,
            weighting: WeightMode::Unweighted,
        },
        Vec::new(),
        Vec::new(),
        vec_id,
        "Drawn AOI #1".to_owned(),
        Arc::clone(&col),
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while ctrl.is_running() && Instant::now() < deadline {
        let _ = ctrl.poll();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(matches!(ctrl.result(), Some(AnalyticsResult::Zonal(_))));

    // Hovering polygon highlights it; hovering the same polygon again is a no-op;
    // `clear_highlight` clears globe highlight while preserving cached result.
    assert!(ctrl.set_hovered_polygon(Some(0)));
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
    ctrl.start_pixel_series(
        target_pixel,
        GeoPoint::new(lat, lon),
        AnalyticsMetric::Default,
    );
    assert!(ctrl.draw_highlight_layer().is_some());
    let deadline = Instant::now() + Duration::from_secs(5);
    while ctrl.is_running() && Instant::now() < deadline {
        let _ = ctrl.poll();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(matches!(ctrl.result(), Some(AnalyticsResult::Pixel(_))));

    // Removing the referenced raster layer invalidates the result & highlight
    // and increments `result_gen` so `VeldmapApp` clears stale choropleths.
    let gen_before_invalidation = ctrl.result_gen();
    assert!(ctrl.invalidate_raster_layer(layer_id));
    assert!(ctrl.result().is_none());
    assert!(ctrl.draw_highlight_layer().is_none());
    assert!(
        ctrl.result_gen() > gen_before_invalidation,
        "result_gen must advance on invalidation so choropleth overrides are cleared"
    );
}

fn build_cop_dem_geocell_tiff_bytes(
    coord: GeocellCoord,
    elev_fn: impl Fn(f64, f64) -> f32,
) -> Vec<u8> {
    veldmap_raster::test_support::build_tiled_f32_epsg4326_point_cog_bytes(
        coord.lat_deg,
        coord.lon_deg,
        17,
        64,
        elev_fn,
    )
    .expect("build tiled cop-dem cog")
}

fn spawn_mock_cop_dem_server(cells: Vec<(String, Vec<u8>)>) -> MockHttpServer {
    let map: std::collections::HashMap<String, Vec<u8>> = cells.into_iter().collect();
    MockHttpServer::start_sync(move |req, _stop| {
        if let Some(bytes) = map.get(req.path()) {
            Some(serve_byte_range(
                bytes,
                req.header("range"),
                Some("\"copdem-1\""),
            ))
        } else {
            Some(MockHttpResponse::not_found())
        }
    })
}

#[test]
fn zonal_slope_normalizes_non_metre_vertical_units_and_dem_mosaic_scans_multi_geocell_without_double_count()
 {
    let mut h = OverlayTestHarness::with_remote_prefetch("slope_and_dem_mosaic", 2 * 1024 * 1024);

    // Part A: Synthetic planar UTM 37N DEM (10 m spacing) with vertical units
    // declared in feet ("ft"): dz/dx = (10.0 / 0.3048) ft per 10 m pixel
    // => true physical slope is exact 45.0° (unnormalized would be ~73.0°).
    let ft_dem_path = h.path("planar_feet_dem.tif");
    write_tiled_f32_geotiff(
        &ft_dem_path,
        16,
        16,
        16,
        10.0,
        None,
        Some((1.0, 0.0, "ft")),
        |x, _y| ((x as f64) * (10.0 / 0.3048)) as f32,
    )
    .expect("write feet DEM");
    let ft_id = h.open_local_sync(&ft_dem_path);
    let ft_target = h
        .overlays
        .snapshot_analytics_target(ft_id)
        .expect("snapshot feet DEM");
    let frame = utm37_frame(16, 16, 10.0);
    let inner_poly = Polygon {
        exterior: rect_ring_on_frame(&frame, 16, 16, 2.0, 2.0, 14.0, 14.0),
        holes: Vec::new(),
    };
    let ft_col = aoi_table(vec![GeoJsonFeature::new(
        Some("Slope Plot".into()),
        GeoJsonGeometry::Polygon(inner_poly),
    )]);
    let cancel = CancelToken::new();
    let slope_res = run_zonal_series_job(
        &ft_target,
        "slope_aoi",
        &ft_col,
        WeightMode::Unweighted,
        AnalyticsMetric::SlopeDeg,
        &cancel,
        |_| {},
    )
    .expect("zonal slope on feet DEM");
    assert_eq!(slope_res.unit.as_deref(), Some("°"));
    assert_eq!(slope_res.formula_or_band, "Slope");
    let mean_slope = slope_res.rows[0].stats.mean.expect("mean slope");
    assert!(
        (mean_slope - 45.0).abs() < 0.2,
        "expected ~45° slope after ft->m normalization, got {mean_slope}°"
    );

    // 1D pixel slope on the same feet DEM also normalizes to ~45°.
    let (lat_c, lon_c) = frame.geodetic(0.5, 0.5);
    let px_slope = run_pixel_series_job(
        &ft_target,
        GeoPoint::new(lat_c, lon_c),
        AnalyticsMetric::SlopeDeg,
        &cancel,
        |_| {},
    )
    .expect("pixel slope");
    assert!(
        (px_slope.points[0].value.expect("px slope") - 45.0).abs() < 0.2,
        "expected ~45° pixel slope, got {:?}",
        px_slope.points[0].value
    );

    // Part B: Multi-geocell DemMosaic spanning 2 adjacent PixelIsPoint geocells
    // (N47E010 & N47E011) + a 404 ocean sibling (N47E012).
    let c0 = GeocellCoord::new(47, 10).expect("N47E010");
    let c1 = GeocellCoord::new(47, 11).expect("N47E011");
    let p0 = DemMosaicPreset::CopDemGlo30.geocell_url("", c0).to_owned();
    let p1 = DemMosaicPreset::CopDemGlo30.geocell_url("", c1).to_owned();
    // Linear eastward ramp `1000 + (lon - 10) * 100` m across N47E010 and N47E011
    // so both mean elevation (1121.875 m) and analytical WGS84 geographic slope
    // (~0.0758° at 47.5°N) verify seam dedup and metric tangents together.
    let b0 =
        build_cop_dem_geocell_tiff_bytes(c0, |_lat, lon| (1000.0 + (lon - 10.0) * 100.0) as f32);
    let b1 =
        build_cop_dem_geocell_tiff_bytes(c1, |_lat, lon| (1000.0 + (lon - 10.0) * 100.0) as f32);
    let server = spawn_mock_cop_dem_server(vec![(p0, b0), (p1, b1)]);
    let base_url = server.base_url();

    let mut req = DemMosaicOpenRequest::cop_dem_glo30();
    req.custom_base_url = Some(base_url.clone());
    let (dm_id, _) = h.overlays.open_dem_mosaic(req).expect("open dem mosaic");
    let dm_target = h
        .overlays
        .snapshot_analytics_target(dm_id)
        .expect("snapshot dem mosaic");

    // Polygon spanning lon [10.46875 .. 12.2] (x=8..=16 in E010, all x=0..=16 in E011, plus ocean E012)
    // and lat [47.21875 .. 47.78125] (y=4..=12 -> 9 rows).
    // Half-open ownership:
    //   E010 owns x=8..=15 (8 cols; x=16 at lon=11.0 belongs to E011)
    //   E011 owns x=0..=15 (16 cols; x=16 at lon=12.0 belongs to ocean E012)
    //   E012 returns 404 (0 cols)
    // Total unique columns = 8 + 16 = 24; rows = 9 -> exact 216 valid pixels!
    // (Without half-open seam dedup, E010's x=16 and E011's x=16 would give 26*9 = 234!)
    let mosaic_poly = Polygon {
        exterior: Ring {
            points: vec![
                GeoPoint::new(47.21875, 10.46875),
                GeoPoint::new(47.21875, 12.2),
                GeoPoint::new(47.78125, 12.2),
                GeoPoint::new(47.78125, 10.46875),
                GeoPoint::new(47.21875, 10.46875),
            ],
        },
        holes: Vec::new(),
    };
    let mosaic_col = aoi_table(vec![GeoJsonFeature::new(
        Some("Alpine Seam".into()),
        GeoJsonGeometry::Polygon(mosaic_poly),
    )]);

    let elev_res = run_zonal_series_job(
        &dm_target,
        "mosaic_aoi",
        &mosaic_col,
        WeightMode::Unweighted,
        AnalyticsMetric::Default,
        &cancel,
        |_| {},
    )
    .expect("multi-geocell mosaic elevation zonal stats");
    assert_eq!(elev_res.rows[0].status, EpochRowStatus::Ok);
    assert_eq!(elev_res.unit.as_deref(), Some("m"));
    assert_eq!(
        elev_res.rows[0].stats.valid_px, 216,
        "shared PixelIsPoint 11.0°E/12.0°E boundary columns must never be double-counted"
    );
    // 24 evenly spaced longitudes from 10.5000 to 11.9375 -> mean lon = 11.21875 -> 1121.875 m.
    let mean_elev = elev_res.rows[0].stats.mean.expect("mean elev");
    assert!(
        (mean_elev - 1121.875).abs() < 1e-3,
        "expected mean elevation 1121.875 m across seam, got {mean_elev}"
    );

    let mosaic_slope = run_zonal_series_job(
        &dm_target,
        "mosaic_aoi",
        &mosaic_col,
        WeightMode::Unweighted,
        AnalyticsMetric::SlopeDeg,
        &cancel,
        |_| {},
    )
    .expect("multi-geocell mosaic slope zonal stats");
    assert_eq!(mosaic_slope.rows[0].status, EpochRowStatus::Ok);
    assert_eq!(mosaic_slope.unit.as_deref(), Some("°"));
    assert_eq!(mosaic_slope.rows[0].stats.valid_px, 216);
    // At 47.5°N, 1° lon ~= 75,300 m, so 100 m / 1° => atan(100 / 75300) ~= 0.0761°.
    let mosaic_slope_mean = mosaic_slope.rows[0].stats.mean.expect("slope mean");
    assert!(
        (mosaic_slope_mean - 0.0761).abs() < 0.005,
        "expected analytical WGS84 geographic slope ~0.0761°, got {mosaic_slope_mean}°"
    );

    // > 16 geocells must be rejected cleanly with non-misleading wording.
    let huge_poly = Polygon {
        exterior: Ring {
            points: vec![
                GeoPoint::new(40.1, 0.1),
                GeoPoint::new(40.1, 10.9),
                GeoPoint::new(45.9, 10.9),
                GeoPoint::new(45.9, 0.1),
                GeoPoint::new(40.1, 0.1),
            ],
        },
        holes: Vec::new(),
    };
    let huge_col = aoi_table(vec![GeoJsonFeature::new(
        Some("Too Big".into()),
        GeoJsonGeometry::Polygon(huge_poly),
    )]);
    let huge_err = run_zonal_series_job(
        &dm_target,
        "huge_aoi",
        &huge_col,
        WeightMode::Unweighted,
        AnalyticsMetric::Default,
        &cancel,
        |_| {},
    )
    .expect_err("> 16 geocells must be rejected");
    assert!(
        huge_err.contains("more than 16 DEM mosaic geocells"),
        "expected clear guardrail wording, got {huge_err}"
    );
}

#[test]
fn multi_tile_zonal_slope_cross_chunk_halo_and_coslat_latitude_band_area_weighting() {
    let mut h = OverlayTestHarness::with_remote_prefetch("slope_halo_and_latband", 4 * 1024 * 1024);
    let cancel = CancelToken::new();

    // Part A: 32×32 DEM with 16×16 tiles (4 tiles -> every tile's 1-px halo
    // crosses tile boundaries), planar 10 m/px rise in both X and Y (slope =
    // atan(sqrt(2)) ~= 54.7356°).
    let multi_tile_path = h.path("multi_tile_dem.tif");
    write_tiled_f32_geotiff(
        &multi_tile_path,
        32,
        32,
        16,
        10.0,
        None,
        Some((1.0, 0.0, "m")),
        |x, y| ((x as f64) * 10.0 + (y as f64) * 10.0) as f32,
    )
    .expect("write 32x32 tiled DEM");
    let dem_id = h.open_local_sync(&multi_tile_path);
    let dem_target = h
        .overlays
        .snapshot_analytics_target(dem_id)
        .expect("snapshot multi-tile DEM");
    let frame = utm37_frame(32, 32, 10.0);
    let poly = Polygon {
        exterior: rect_ring_on_frame(&frame, 32, 32, 2.0, 2.0, 30.0, 30.0),
        holes: Vec::new(),
    };
    let col = aoi_table(vec![GeoJsonFeature::new(
        Some("4-Tile Slope".into()),
        GeoJsonGeometry::Polygon(poly),
    )]);
    let res = run_zonal_series_job(
        &dem_target,
        "multi_tile_aoi",
        &col,
        WeightMode::Unweighted,
        AnalyticsMetric::SlopeDeg,
        &cancel,
        |_| {},
    )
    .expect("multi-tile cross-chunk zonal slope");
    assert_eq!(res.rows[0].stats.valid_px, 28 * 28);
    let expected_deg = 2.0_f64.sqrt().atan().to_degrees();
    let mean_deg = res.rows[0].stats.mean.expect("mean slope");
    assert!(
        (mean_deg - expected_deg).abs() < 0.2,
        "cross-chunk 4-tile slope expected ~{expected_deg:.2}°, got {mean_deg:.2}°"
    );

    // Part B: Cross-50°N latitude-band transition (COP-DEM GLO-30 steps lon
    // resolution at ±50°): south geocell N49E010 has 33×17 pixels (2x finer lon)
    // at 100 m; north geocell N50E010 has 17×17 pixels at 200 m.
    // Over a symmetric lat strip [49.75..50.25], ground areas are nearly equal
    // (~cos(49.875°) vs cos(50.125°)), so WeightMode::CosLat MUST weight by
    // angular pixel area and yield mean ~150 m (NOT ~133 m biased 2:1 south!).
    let c_south = GeocellCoord::new(49, 10).expect("N49E010");
    let c_north = GeocellCoord::new(50, 10).expect("N50E010");
    let p_south = DemMosaicPreset::CopDemGlo30
        .geocell_url("", c_south)
        .to_owned();
    let p_north = DemMosaicPreset::CopDemGlo30
        .geocell_url("", c_north)
        .to_owned();
    let b_south = veldmap_raster::test_support::build_tiled_f32_epsg4326_point_cog_bytes_rect(
        49,
        10,
        33,
        17,
        64,
        |_, _| 100.0,
    )
    .expect("south 33x17 cog");
    let b_north = veldmap_raster::test_support::build_tiled_f32_epsg4326_point_cog_bytes_rect(
        50,
        10,
        17,
        17,
        64,
        |_, _| 200.0,
    )
    .expect("north 17x17 cog");
    let srv = spawn_mock_cop_dem_server(vec![(p_south, b_south), (p_north, b_north)]);
    let base_url = srv.base_url();
    let mut req = DemMosaicOpenRequest::cop_dem_glo30();
    req.custom_base_url = Some(base_url.clone());
    let (dm_id, _) = h.overlays.open_dem_mosaic(req).expect("open mosaic");
    let dm_target = h
        .overlays
        .snapshot_analytics_target(dm_id)
        .expect("snapshot mosaic");
    let band_poly = Polygon {
        exterior: Ring {
            points: vec![
                GeoPoint::new(49.74, 10.1),
                GeoPoint::new(49.74, 10.9),
                GeoPoint::new(50.24, 10.9),
                GeoPoint::new(50.24, 10.1),
                GeoPoint::new(49.74, 10.1),
            ],
        },
        holes: Vec::new(),
    };
    let band_col = aoi_table(vec![GeoJsonFeature::new(
        Some("50N Transition".into()),
        GeoJsonGeometry::Polygon(band_poly),
    )]);
    let coslat_res = run_zonal_series_job(
        &dm_target,
        "band_aoi",
        &band_col,
        WeightMode::CosLat,
        AnalyticsMetric::Default,
        &cancel,
        |_| {},
    )
    .expect("CosLat cross-50N mosaic stats");
    let coslat_mean = coslat_res.rows[0].stats.mean.expect("coslat mean");
    assert!(
        (coslat_mean - 150.0).abs() < 3.0,
        "CosLat must scale by per-geocell angular pixel area across 50°N transition (~150 m), got {coslat_mean} m"
    );
}

#[test]
fn catalog_mosaic_eval_target_pixel_and_zonal_preserve_cloud_hole_fallback_and_scene_provenance_csv()
 {
    use crate::layers::{CatalogMosaicLens, CatalogMosaicOpenRequest, SceneProvenance};
    use veldmap_core::clock::{SceneClock, UtcDate};

    let mut h =
        OverlayTestHarness::with_remote_prefetch("catalog_mosaic_analytics", 2 * 1024 * 1024);

    // Scene 1 (underneath): clear, NDVI = +0.5 everywhere.
    let s1_nir = h.path("cm_s1_nir.tif");
    let s1_red = h.path("cm_s1_red.tif");
    write_tiled_f32_geotiff(&s1_nir, 16, 16, 16, 10.0, None, None, |_, _| 0.75).expect("s1_nir");
    write_tiled_f32_geotiff(&s1_red, 16, 16, 16, 10.0, None, None, |_, _| 0.25).expect("s1_red");

    // Scene 2 (on top): left half (x < 8) SCL=9 cloud, right half (x >= 8) SCL=4 clear, NDVI = -0.5.
    let s2_nir = h.path("cm_s2_nir.tif");
    let s2_red = h.path("cm_s2_red.tif");
    let s2_scl = h.path("cm_s2_scl.tif");
    write_tiled_f32_geotiff(&s2_nir, 16, 16, 16, 10.0, None, None, |_, _| 0.25).expect("s2_nir");
    write_tiled_f32_geotiff(&s2_red, 16, 16, 16, 10.0, None, None, |_, _| 0.75).expect("s2_red");
    write_tiled_scl_u8_geotiff(&s2_scl, 16, 16, 16, 10.0, |x, _| if x < 8 { 9 } else { 4 })
        .expect("s2_scl");

    let clock = SceneClock::from_utc_date(UtcDate::new(2025, 7, 15).expect("date"));
    let (cm_id, _) = h
        .overlays
        .open_catalog_mosaic(
            CatalogMosaicOpenRequest {
                title: "S2 Composite NDVI".to_owned(),
                lens: CatalogMosaicLens::analytical("ndvi"),
                qa_mask_enabled: true,
                ..CatalogMosaicOpenRequest::default()
            },
            clock,
        )
        .expect("open catalog mosaic");

    h.overlays.seed_test_catalog_mosaic_bandset_scene(
        cm_id,
        false,
        SceneProvenance {
            scene_id: "S2A_37TCN_20250710".to_owned(),
            acquisition_utc: Some("2025-07-10T10:15:00Z".to_owned()),
            date_label: "2025-07-10".to_owned(),
            mgrs_tile: Some("37TCN".to_owned()),
            cloud_cover: Some(3.0),
        },
        &[("NIR", &s1_nir), ("Red", &s1_red)],
        None,
    );
    h.overlays.seed_test_catalog_mosaic_bandset_scene(
        cm_id,
        false,
        SceneProvenance {
            scene_id: "S2B_37TCN_20250715".to_owned(),
            acquisition_utc: Some("2025-07-15T10:20:30Z".to_owned()),
            date_label: "2025-07-15".to_owned(),
            mgrs_tile: Some("37TCN".to_owned()),
            cloud_cover: Some(50.0),
        },
        &[("NIR", &s2_nir), ("Red", &s2_red)],
        Some(&s2_scl),
    );

    // Test exact 0-px boundary split (x in 4..8 vs 8..12) after verifying default 1-px dilation.
    let _ = h.overlays.edit_layer(
        cm_id,
        crate::layers::OverlayEdit::CatalogMosaic(crate::layers::CatalogMosaicEdit::BandMath(
            crate::layers::BandMathEdit::SetQaDilationPx(0),
        )),
    );
    let target = h
        .overlays
        .snapshot_analytics_target(cm_id)
        .expect("snapshot catalog mosaic analytics");
    let frame = utm37_frame(16, 16, 10.0);
    let cancel = CancelToken::new();

    // 1. 1D pixel series on left half (cloud-masked on Scene 2 -> falls through to Scene 1).
    let (lat_l, lon_l) = frame.geodetic(0.25, 0.5);
    let px_res = run_pixel_series_job(
        &target,
        GeoPoint::new(lat_l, lon_l),
        AnalyticsMetric::Default,
        &cancel,
        |_| {},
    )
    .expect("catalog mosaic pixel series");
    assert_eq!(px_res.points.len(), 1);
    let pt = &px_res.points[0];
    assert_eq!(pt.status, EpochRowStatus::Ok);
    assert!((pt.value.expect("ndvi") - 0.5).abs() < 1e-4);
    assert_eq!(pt.scene_id.as_deref(), Some("S2A_37TCN_20250710"));
    assert_eq!(pt.timestamp_utc, "2025-07-10T10:15:00Z");
    let px_csv = export_pixel_series_csv(&px_res);
    assert!(
        px_csv.contains("S2A_37TCN_20250710") && px_csv.contains("2025-07-10T10:15:00Z"),
        "pixel CSV must include winning scene_id and UTC timestamp: {px_csv}"
    );

    // 2. Zonal AOI spanning equal columns on left half (x in 4..8 -> +0.5) and right half
    //    (x in 8..12 -> -0.5): cloud holes filled by Scene 1 => 0 masked px, mean == 0.0!
    let col = aoi_table(vec![GeoJsonFeature::new(
        Some("Composite Parcel".into()),
        GeoJsonGeometry::Polygon(Polygon {
            exterior: rect_ring_on_frame(&frame, 16, 16, 4.0, 4.0, 12.0, 12.0),
            holes: Vec::new(),
        }),
    )]);
    let zonal = run_zonal_series_job(
        &target,
        "composite_aoi",
        &col,
        WeightMode::Unweighted,
        AnalyticsMetric::Default,
        &cancel,
        |_| {},
    )
    .expect("catalog mosaic zonal");
    assert_eq!(zonal.rows.len(), 1);
    let row = &zonal.rows[0];
    assert_eq!(row.status, EpochRowStatus::Ok);
    assert_eq!(row.stats.valid_px, 64);
    assert_eq!(row.stats.qa_masked_px, 0);
    assert!(
        row.stats.mean.expect("mean").abs() < 1e-4,
        "equal +0.5 and -0.5 halves must average to 0.0, got {:?}",
        row.stats.mean
    );
    let scene_ids = row.scene_id.as_deref().expect("contributing scene ids");
    assert!(
        scene_ids.contains("S2A_37TCN_20250710") && scene_ids.contains("S2B_37TCN_20250715"),
        "zonal row must record both contributing scenes, got {scene_ids}"
    );
    let zonal_csv = export_zonal_series_csv(&zonal);
    assert!(zonal_csv.contains("S2A_37TCN_20250710"));
}

#[test]
fn finest_gsd_canonical_grid_and_chm_vertical_unit_normalization_in_eval_and_zonal() {
    use crate::layers::LayerSummaryKind;

    let mut h = OverlayTestHarness::with_remote_prefetch("chm_finest_gsd_units", 2 * 1024 * 1024);

    // 1. Coarser 20 m b0 (16x16, 320x320 m) paired with finer 10 m b1 (32x32, 320x320 m):
    //    Canonical output grid MUST select the finest-GSD band (10 m, 32x32), NOT band 0!
    //    Also test vertical-unit normalization: b0 = DSM in International Feet (100.0 ft = 30.48 m),
    //    b1 = DEM in metres (20.0 m) -> CHM = b0 - b1 = 10.48 m!
    let dsm_ft_path = h.path("dsm_20m_ft.tif");
    write_tiled_f32_geotiff(
        &dsm_ft_path,
        16,
        16,
        16,
        20.0,
        None,
        Some((1.0, 0.0, "ft")),
        |_, _| 100.0,
    )
    .expect("write DSM ft");
    let dem_m_path = h.path("dem_10m_m.tif");
    write_tiled_f32_geotiff(
        &dem_m_path,
        32,
        32,
        16,
        10.0,
        None,
        Some((1.0, 0.0, "m")),
        |_, _| 20.0,
    )
    .expect("write DEM m");

    let dsm_id = h.open_local_sync(&dsm_ft_path);
    let dem_id = h.open_local_sync(&dem_m_path);

    let (chm_id, _, _) = h
        .overlays
        .create_band_math_from_loaded(LocalBandMathSpec {
            title: "Canopy Height (ft - m)".to_owned(),
            recipe_id: Some("chm".to_owned()),
            mode: BandMathMode::scalar(BandExpr::difference(0, 1), DiffSign::PostMinusPre),
            requires_vertical_metres: true,
            output_unit: Some("m".to_owned()),
            inputs: vec![
                LocalBandMathInput {
                    layer_id: dsm_id,
                    band: BandKey::Index(0),
                    label: "DSM".to_owned(),
                },
                LocalBandMathInput {
                    layer_id: dem_id,
                    band: BandKey::Index(0),
                    label: "DEM".to_owned(),
                },
            ],
            qa: None,
            qa_schema: None,
        })
        .expect("create CHM BandMath");

    let summary = h
        .overlays
        .layer_summaries()
        .into_iter()
        .find(|s| s.id == chm_id)
        .expect("CHM summary");
    let LayerSummaryKind::BandMath(bm_sum) = summary.kind else {
        panic!("expected BandMath summary");
    };
    // Canonical grid must be the 10 m 32x32 finest-GSD band (b1), NOT the 20 m 16x16 band (b0)!
    assert_eq!((bm_sum.width, bm_sum.height), (32, 32));
    assert!(
        bm_sum
            .unit_warning
            .as_deref()
            .is_some_and(|w| w.contains("Mixed vertical units") && w.contains("metres")),
        "expected mixed vertical units normalization notice, got {:?}",
        bm_sum.unit_warning
    );

    let target = h
        .overlays
        .snapshot_analytics_target(chm_id)
        .expect("snapshot CHM target");

    let frame_10m = utm37_frame(32, 32, 10.0);
    let col = aoi_table(vec![GeoJsonFeature::new(
        Some("Stand 1".into()),
        GeoJsonGeometry::Polygon(Polygon {
            exterior: rect_ring_on_frame(&frame_10m, 32, 32, 0.0, 0.0, 10.0, 10.0),
            holes: Vec::new(),
        }),
    )]);
    let cancel = CancelToken::new();
    let zonal = run_zonal_series_job(
        &target,
        "stand_aoi",
        &col,
        WeightMode::Unweighted,
        AnalyticsMetric::Default,
        &cancel,
        |_| {},
    )
    .expect("CHM zonal");
    assert_eq!(zonal.unit.as_deref(), Some("m"));
    assert_eq!(zonal.rows.len(), 1);
    let row = &zonal.rows[0];
    assert_eq!(row.status, EpochRowStatus::Ok);
    // 10x10 region at 10 m canonical grid = 100 pixels (would be 25 if 20 m grid were wrongly chosen!).
    assert_eq!(row.stats.valid_px, 100);
    let mean = row.stats.mean.expect("CHM mean");
    assert!(
        (mean - 10.48).abs() < 1e-4,
        "expected CHM = 100 ft (30.48 m) - 20.0 m = 10.48 m, got {mean}"
    );
}

#[test]
fn agronomy_kpi_qa_percent_delta_alert_and_mixed_geometry_feature_row_index_choropleth() {
    use veldmap_core::geo::{CrsSpec, FeatureTableBuilder};

    use super::{
        ChoroplethMetric, DEFAULT_ZONAL_ALERT_DELTA, FieldAlertStatus, QaMaskPercent,
        ZonalAlertConfig, ZonalSortColumn, build_zonal_choropleth_colors, build_zonal_summary_rows,
        sort_zonal_summary_rows,
    };

    // 1. QaMaskPercent edge cases: disabled (None or Some(0)), enabled 0/0, enabled valid ratio.
    assert_eq!(
        QaMaskPercent::compute(false, 100, 50),
        QaMaskPercent::Disabled
    );
    assert_eq!(QaMaskPercent::Disabled.format_cell(), "n/a");
    assert_eq!(QaMaskPercent::Disabled.format_valid_cell(), "n/a");
    assert_eq!(QaMaskPercent::compute(true, 0, 0), QaMaskPercent::NoPixels);
    assert_eq!(QaMaskPercent::NoPixels.format_cell(), "—");
    assert_eq!(QaMaskPercent::NoPixels.format_valid_cell(), "—");
    let pct = QaMaskPercent::compute(true, 75, 25);
    assert_eq!(pct.format_cell(), "25%");
    assert_eq!(pct.format_valid_cell(), "75%");
    let all_masked = QaMaskPercent::compute(true, 0, 50);
    assert_eq!(all_masked.format_valid_cell(), "0%");

    // 2. Mixed-geometry + null-row FeatureTable preserves original feature_row_index!
    // Row 0 = Null, Row 1 = Point, Row 2 = Polygon A, Row 3 = LineString, Row 4 = Polygon B.
    let frame = utm37_frame(16, 16, 10.0);
    let mut b = FeatureTableBuilder::new(CrsSpec::wgs84(), Vec::new()).expect("builder");
    b.push_row(Some("null_row".into()), None, None, Vec::new())
        .expect("row 0");
    let (lat_c, lon_c) = frame.geodetic(0.5, 0.5);
    b.push_row(
        Some("pt_row".into()),
        None,
        Some(GeoJsonGeometry::Point(GeoPoint::new(lat_c, lon_c))),
        Vec::new(),
    )
    .expect("row 1");
    b.push_row(
        Some("field_a".into()),
        Some("Field A".into()),
        Some(GeoJsonGeometry::Polygon(Polygon {
            exterior: rect_ring_on_frame(&frame, 16, 16, 0.0, 0.0, 6.0, 6.0),
            holes: Vec::new(),
        })),
        Vec::new(),
    )
    .expect("row 2");
    b.push_row(
        Some("line_row".into()),
        None,
        Some(GeoJsonGeometry::LineString(vec![
            GeoPoint::new(lat_c, lon_c),
            GeoPoint::new(lat_c + 0.001, lon_c),
        ])),
        Vec::new(),
    )
    .expect("row 3");
    b.push_row(
        Some("field_b".into()),
        Some("Field B".into()),
        Some(GeoJsonGeometry::Polygon(Polygon {
            exterior: rect_ring_on_frame(&frame, 16, 16, 8.0, 0.0, 14.0, 6.0),
            holes: Vec::new(),
        })),
        Vec::new(),
    )
    .expect("row 4");
    let table = b.finish();
    assert_eq!(table.len(), 5);

    let mut h = OverlayTestHarness::with_remote_prefetch("agronomy_mixed_rows", 1024 * 1024);
    let tif = h.path("ndvi_single.tif");
    write_tiled_f32_geotiff(&tif, 16, 16, 16, 10.0, None, None, |x, _| {
        if x < 8 { 0.20 } else { 0.85 }
    })
    .expect("write ndvi single");
    let lid = h.open_local_sync(&tif);
    let target = h
        .overlays
        .snapshot_analytics_target(lid)
        .expect("snapshot target");
    let cancel = CancelToken::new();
    let mut zonal = run_zonal_series_job(
        &target,
        "mixed.gpkg",
        &table,
        WeightMode::Unweighted,
        AnalyticsMetric::Default,
        &cancel,
        |_| {},
    )
    .expect("zonal on mixed table");

    assert_eq!(zonal.polygons.len(), 2);
    assert_eq!(zonal.polygons[0].polygon_index, 0);
    assert_eq!(zonal.polygons[0].feature_row_index, 2);
    assert_eq!(zonal.polygons[1].polygon_index, 1);
    assert_eq!(zonal.polygons[1].feature_row_index, 4);

    // QA masking disabled (`qa_mask_bits == None` or `Some(0)`) -> QaMaskPercent::Disabled ("n/a").
    assert!(zonal.qa_mask_bits.is_none());
    let rows_disabled = build_zonal_summary_rows(&zonal, None, ZonalAlertConfig::default());
    assert_eq!(rows_disabled[0].qa_masked, QaMaskPercent::Disabled);
    zonal.qa_mask_bits = Some(0);
    let rows_zero_bits = build_zonal_summary_rows(&zonal, None, ZonalAlertConfig::default());
    assert_eq!(rows_zero_bits[0].qa_masked, QaMaskPercent::Disabled);

    // Add a second epoch where Field A drops -0.15 (alert!) and Field B improves +0.05 (OK),
    // with QA enabled (non-zero bitmask) and Field B having 0/0 pixels in an edge test.
    zonal.qa_mask_bits = Some(0b1110);
    zonal.epochs.push(super::ZonalEpochInfo {
        epoch_index: 1,
        date_label: "2024-07-15".to_owned(),
        timestamp_utc: "2024-07-15T00:00:00Z".to_owned(),
    });
    zonal.rows.push(super::PolygonEpochRow {
        polygon_index: 0,
        polygon_id: "field_a".to_owned(),
        polygon_name: "Field A".to_owned(),
        epoch_index: 1,
        date_label: "2024-07-15".to_owned(),
        timestamp_utc: "2024-07-15T00:00:00Z".to_owned(),
        scene_id: None,
        status: EpochRowStatus::Ok,
        stats: super::PolygonZonalStats {
            valid_px: 80,
            qa_masked_px: 20,
            area_m2: zonal.polygons[0].area_m2,
            mean: Some(0.05),
            ..super::PolygonZonalStats::default()
        },
        error: None,
    });
    zonal.rows.push(super::PolygonEpochRow {
        polygon_index: 1,
        polygon_id: "field_b".to_owned(),
        polygon_name: "Field B".to_owned(),
        epoch_index: 1,
        date_label: "2024-07-15".to_owned(),
        timestamp_utc: "2024-07-15T00:00:00Z".to_owned(),
        scene_id: None,
        status: EpochRowStatus::Nodata,
        stats: super::PolygonZonalStats {
            valid_px: 0,
            qa_masked_px: 0,
            area_m2: zonal.polygons[1].area_m2,
            mean: None,
            ..super::PolygonZonalStats::default()
        },
        error: None,
    });

    let mut lb = build_zonal_summary_rows(
        &zonal,
        Some(0),
        ZonalAlertConfig {
            delta_threshold: DEFAULT_ZONAL_ALERT_DELTA,
            min_mean: None,
        },
    );
    assert_eq!(lb[0].qa_masked.format_cell(), "20%");
    assert_eq!(lb[0].qa_masked.format_valid_cell(), "80%");
    assert!(matches!(lb[0].alert, FieldAlertStatus::Alert(_)));
    assert_eq!(lb[1].qa_masked, QaMaskPercent::NoPixels);
    assert_eq!(
        lb[1].alert,
        FieldAlertStatus::NoData,
        "polygon epoch with status=Nodata / mean=None must report NoData, never green OK"
    );

    // Also verify all-QA-masked polygon (valid_px=0, qa_masked_px=100, status=QaMasked)
    // shows Valid%=0% and FieldAlertStatus::NoData (never OK!).
    let mut zonal_masked = zonal.clone();
    if let Some(last) = zonal_masked.rows.last_mut() {
        last.status = EpochRowStatus::QaMasked;
        last.stats.valid_px = 0;
        last.stats.qa_masked_px = 100;
        last.stats.mean = None;
    }
    let lb_masked = build_zonal_summary_rows(&zonal_masked, Some(0), ZonalAlertConfig::default());
    assert_eq!(lb_masked[1].qa_masked.format_valid_cell(), "0%");
    assert_eq!(lb_masked[1].alert, FieldAlertStatus::NoData);

    sort_zonal_summary_rows(&mut lb, ZonalSortColumn::Alert, false);
    assert_eq!(lb[0].feature_row_index, 2);

    // Choropleth table must align strictly to original feature_row_index (2 and 4),
    // leaving non-polygon / null rows (0, 1, 3) transparent [0,0,0,0].
    let colors = build_zonal_choropleth_colors(
        &lb,
        table.len(),
        ChoroplethMetric::Mean,
        crate::colormap::ColormapId::RdYlGn,
        0.6,
    )
    .expect("choropleth colors");
    assert_eq!(colors.len(), 5);
    assert_eq!(colors[0], [0, 0, 0, 0]);
    assert_eq!(colors[1], [0, 0, 0, 0]);
    assert_eq!(colors[3], [0, 0, 0, 0]);
    assert!(colors[2][3] > 0, "row 2 polygon must receive fill color");
    assert!(
        colors[4][3] > 0,
        "row 4 nodata polygon must receive nodata fill"
    );
}

#[test]
fn catalog_mosaic_bounded_seasonal_series_and_offline_fallback() {
    use veldmap_core::clock::{SceneClock, UtcDate};
    use veldmap_net::{
        CatalogBoxFuture, CatalogCell, CatalogProvider, CatalogTickItem, CatalogTickPage,
        StacAsset, StacError, StacItem, YearMonth,
    };

    use super::catalog_series_test_helpers::{
        collect_aoi_mgrs_tiles, select_seasonal_single_pass_epochs,
    };
    use crate::layers::{CatalogMosaicLens, CatalogMosaicOpenRequest};

    // 1. Pure planner tests: SinglePass per-(tile, date) selection + cloud filter + epoch cap.
    let tile = "37TEN".to_owned();
    let ticks = vec![
        CatalogTickItem {
            id: "s2_may_cloudy".into(),
            collection: Some("sentinel-2-l2a".into()),
            datetime: Some("2024-05-10T10:00:00Z".into()),
            cloud_cover: Some(45.0),
            nodata_percentage: None,
            snow_ice_percentage: None,
            thin_cirrus_percentage: None,
            cloud_shadow_percentage: None,
            platform: None,
            mgrs_tile: Some(tile.clone()),
            processing_level: None,
            bbox: None,
        },
        CatalogTickItem {
            id: "s2_may_clear".into(),
            collection: Some("sentinel-2-l2a".into()),
            datetime: Some("2024-05-10T10:05:00Z".into()),
            cloud_cover: Some(8.0),
            nodata_percentage: None,
            snow_ice_percentage: None,
            thin_cirrus_percentage: None,
            cloud_shadow_percentage: None,
            platform: None,
            mgrs_tile: Some(tile.clone()),
            processing_level: None,
            bbox: None,
        },
        CatalogTickItem {
            id: "s2_jun_too_cloudy".into(),
            collection: Some("sentinel-2-l2a".into()),
            datetime: Some("2024-06-15T10:00:00Z".into()),
            cloud_cover: Some(92.0),
            nodata_percentage: None,
            snow_ice_percentage: None,
            thin_cirrus_percentage: None,
            cloud_shadow_percentage: None,
            platform: None,
            mgrs_tile: Some(tile.clone()),
            processing_level: None,
            bbox: None,
        },
        CatalogTickItem {
            id: "s2_jun_clear".into(),
            collection: Some("sentinel-2-l2a".into()),
            datetime: Some("2024-06-20T10:00:00Z".into()),
            cloud_cover: Some(5.0),
            nodata_percentage: None,
            snow_ice_percentage: None,
            thin_cirrus_percentage: None,
            cloud_shadow_percentage: None,
            platform: None,
            mgrs_tile: Some(tile.clone()),
            processing_level: None,
            bbox: None,
        },
        CatalogTickItem {
            id: "s2_jul_clear".into(),
            collection: Some("sentinel-2-l2a".into()),
            datetime: Some("2024-07-15T10:00:00Z".into()),
            cloud_cover: Some(2.0),
            nodata_percentage: None,
            snow_ice_percentage: None,
            thin_cirrus_percentage: None,
            cloud_shadow_percentage: None,
            platform: None,
            mgrs_tile: Some(tile.clone()),
            processing_level: None,
            bbox: None,
        },
    ];
    let planned = select_seasonal_single_pass_epochs(
        &[(tile.clone(), ticks)],
        UtcDate::new(2024, 5, 1).expect("start"),
        UtcDate::new(2024, 7, 31).expect("end"),
        Some(UtcDate::new(2024, 6, 20).expect("ref")),
        50.0,
        2,
    );
    assert_eq!(planned.len(), 2, "must cap epochs to max_epochs = 2");
    assert_eq!(planned[0].date_label, "2024-05-10");
    assert_eq!(planned[0].items.len(), 1);
    assert_eq!(planned[0].items[0].id, "s2_may_clear");
    assert_eq!(planned[1].date_label, "2024-07-15");

    // 1a-bis. Non-exact `reference_date` (between passes) pins the nearest prior
    // acquisition rather than dropping it during subsampling.
    let dense_ticks: Vec<CatalogTickItem> = [
        "2024-05-01T10:00:00Z",
        "2024-05-10T10:00:00Z",
        "2024-05-20T10:00:00Z",
        "2024-06-05T10:00:00Z",
        "2024-07-01T10:00:00Z",
        "2024-07-15T10:00:00Z",
    ]
    .into_iter()
    .enumerate()
    .map(|(i, dt)| CatalogTickItem {
        id: format!("s2_dense_{i}"),
        collection: Some("sentinel-2-l2a".into()),
        datetime: Some(dt.into()),
        cloud_cover: Some(5.0),
        nodata_percentage: None,
        snow_ice_percentage: None,
        thin_cirrus_percentage: None,
        cloud_shadow_percentage: None,
        platform: None,
        mgrs_tile: Some(tile.clone()),
        processing_level: None,
        bbox: None,
    })
    .collect();
    let pinned_non_exact = select_seasonal_single_pass_epochs(
        &[(tile.clone(), dense_ticks)],
        UtcDate::new(2024, 5, 1).expect("start"),
        UtcDate::new(2024, 7, 31).expect("end"),
        Some(UtcDate::new(2024, 5, 22).expect("non-exact ref")),
        50.0,
        3,
    );
    assert_eq!(pinned_non_exact.len(), 3);
    assert!(
        pinned_non_exact
            .iter()
            .any(|ep| ep.date_label == "2024-05-20"),
        "nearest prior acquisition (2024-05-20) to non-exact reference_date (2024-05-22) must be preserved, got {:?}",
        pinned_non_exact
            .iter()
            .map(|e| &e.date_label)
            .collect::<Vec<_>>()
    );

    // 1b. Commutative / order-independent selection with `cloud_cover: None`:
    //     known finite cloud cover beats `None`, and two `None` ticks tie-break
    //     deterministically by ascending scene ID regardless of input order.
    let tick_none_a = CatalogTickItem {
        id: "s2_a_unknown".into(),
        collection: Some("sentinel-2-l2a".into()),
        datetime: Some("2024-06-01T10:00:00Z".into()),
        cloud_cover: None,
        nodata_percentage: None,
        snow_ice_percentage: None,
        thin_cirrus_percentage: None,
        cloud_shadow_percentage: None,
        platform: None,
        mgrs_tile: Some(tile.clone()),
        processing_level: None,
        bbox: None,
    };
    let tick_none_b = CatalogTickItem {
        id: "s2_b_unknown".into(),
        ..tick_none_a.clone()
    };
    let tick_known = CatalogTickItem {
        id: "s2_z_known_5pct".into(),
        cloud_cover: Some(5.0),
        ..tick_none_a.clone()
    };
    let d_jun1 = UtcDate::new(2024, 6, 1).expect("jun1");
    let fwd_known = select_seasonal_single_pass_epochs(
        &[(tile.clone(), vec![tick_known.clone(), tick_none_a.clone()])],
        d_jun1,
        d_jun1,
        None,
        50.0,
        4,
    );
    let rev_known = select_seasonal_single_pass_epochs(
        &[(tile.clone(), vec![tick_none_a.clone(), tick_known])],
        d_jun1,
        d_jun1,
        None,
        50.0,
        4,
    );
    assert_eq!(fwd_known[0].items[0].id, "s2_z_known_5pct");
    assert_eq!(rev_known[0].items[0].id, "s2_z_known_5pct");
    let fwd_none = select_seasonal_single_pass_epochs(
        &[(tile.clone(), vec![tick_none_a.clone(), tick_none_b.clone()])],
        d_jun1,
        d_jun1,
        None,
        50.0,
        4,
    );
    let rev_none = select_seasonal_single_pass_epochs(
        &[(tile.clone(), vec![tick_none_b, tick_none_a])],
        d_jun1,
        d_jun1,
        None,
        50.0,
        4,
    );
    assert_eq!(fwd_none[0].items[0].id, "s2_a_unknown");
    assert_eq!(rev_none[0].items[0].id, "s2_a_unknown");

    // 2. End-to-end live mock CatalogProvider + MockHttpServer with 3 seasonal dates
    //    even when interactive `scenes_b` is initially empty!
    let mut h = OverlayTestHarness::with_remote_prefetch("catalog_series_live", 2 * 1024 * 1024);
    let frame = utm37_frame(128, 128, 10.0);
    let (lat_c, lon_c) = frame.geodetic(0.5, 0.5);
    let expected_mgrs = veldmap_core::geo::wgs84_to_mgrs_tile(lat_c, lon_c).expect("mgrs tile");

    let mk_tif_bytes = |name: &str, val: f32| -> Vec<u8> {
        let p = h.path(name);
        write_tiled_f32_geotiff(&p, 128, 128, 128, 10.0, None, None, |_, _| val)
            .expect("write mock tif");
        std::fs::read(&p).expect("read tif")
    };
    // 3 epochs with increasing NDVI:
    // e1: NIR=0.4, RED=0.2 -> NDVI = 0.3333
    // e2: NIR=0.6, RED=0.2 -> NDVI = 0.5000
    // e3: NIR=0.8, RED=0.2 -> NDVI = 0.6000
    let red_bytes = Arc::new(mk_tif_bytes("red.tif", 0.2));
    let nir1_bytes = Arc::new(mk_tif_bytes("nir1.tif", 0.4));
    let nir2_bytes = Arc::new(mk_tif_bytes("nir2.tif", 0.6));
    let nir3_bytes = Arc::new(mk_tif_bytes("nir3.tif", 0.8));

    let r_srv = Arc::clone(&red_bytes);
    let n1_srv = Arc::clone(&nir1_bytes);
    let n2_srv = Arc::clone(&nir2_bytes);
    let n3_srv = Arc::clone(&nir3_bytes);
    let server = MockHttpServer::start_sync(move |req, _stop| {
        let bytes = match req.path() {
            "/red.tif" => &r_srv,
            "/nir1.tif" => &n1_srv,
            "/nir2.tif" => &n2_srv,
            "/nir3.tif" => &n3_srv,
            _ => return Some(MockHttpResponse::not_found()),
        };
        Some(serve_byte_range(
            bytes,
            req.header("range"),
            Some("\"mock-s2\""),
        ))
    });
    let base_url = server.base_url().to_owned();

    struct MockSeriesCatalog {
        mgrs: String,
        base_url: String,
    }

    impl CatalogProvider for MockSeriesCatalog {
        fn provider_id(&self) -> &str {
            "mock-series"
        }
        fn collection(&self) -> &str {
            "sentinel-2-l2a"
        }
        fn discover_month_ticks<'a>(
            &'a self,
            cell: CatalogCell,
            month: YearMonth,
            _allow_network: bool,
            _cancel: &'a CancelToken,
        ) -> CatalogBoxFuture<'a, Result<Arc<CatalogTickPage>, StacError>> {
            let mgrs = self.mgrs.clone();
            Box::pin(async move {
                let mut items = Vec::new();
                if cell == CatalogCell::MgrsTile(mgrs.clone()) {
                    match (month.year(), month.month()) {
                        (2024, 5) => items.push(CatalogTickItem {
                            id: "s2_e1".into(),
                            collection: Some("sentinel-2-l2a".into()),
                            datetime: Some("2024-05-15T10:00:00Z".into()),
                            cloud_cover: Some(4.0),
                            nodata_percentage: None,
                            snow_ice_percentage: None,
                            thin_cirrus_percentage: None,
                            cloud_shadow_percentage: None,
                            platform: Some("sentinel-2a".into()),
                            mgrs_tile: Some(mgrs),
                            processing_level: None,
                            bbox: None,
                        }),
                        (2024, 6) => items.push(CatalogTickItem {
                            id: "s2_e2".into(),
                            collection: Some("sentinel-2-l2a".into()),
                            datetime: Some("2024-06-15T10:00:00Z".into()),
                            cloud_cover: Some(6.0),
                            nodata_percentage: None,
                            snow_ice_percentage: None,
                            thin_cirrus_percentage: None,
                            cloud_shadow_percentage: None,
                            platform: Some("sentinel-2a".into()),
                            mgrs_tile: Some(mgrs),
                            processing_level: None,
                            bbox: None,
                        }),
                        (2024, 7) => items.push(CatalogTickItem {
                            id: "s2_e3".into(),
                            collection: Some("sentinel-2-l2a".into()),
                            datetime: Some("2024-07-15T10:00:00Z".into()),
                            cloud_cover: Some(2.0),
                            nodata_percentage: None,
                            snow_ice_percentage: None,
                            thin_cirrus_percentage: None,
                            cloud_shadow_percentage: None,
                            platform: Some("sentinel-2a".into()),
                            mgrs_tile: Some(mgrs),
                            processing_level: None,
                            bbox: None,
                        }),
                        _ => {}
                    }
                }
                Ok(Arc::new(CatalogTickPage {
                    items,
                    fetched_at_unix_secs: 0,
                    is_stale: false,
                }))
            })
        }
        fn hydrate_items<'a>(
            &'a self,
            item_ids: &'a [String],
            _cancel: &'a CancelToken,
        ) -> CatalogBoxFuture<'a, Result<Vec<StacItem>, StacError>> {
            let ids = item_ids.to_vec();
            let base = self.base_url.clone();
            let mgrs = self.mgrs.clone();
            Box::pin(async move {
                let mut out = Vec::new();
                for id in ids {
                    let (dt, nir_path) = match id.as_str() {
                        "s2_e1" => ("2024-05-15T10:00:00Z", "/nir1.tif"),
                        "s2_e2" => ("2024-06-15T10:00:00Z", "/nir2.tif"),
                        "s2_e3" => ("2024-07-15T10:00:00Z", "/nir3.tif"),
                        _ => continue,
                    };
                    out.push(StacItem {
                        id,
                        collection: Some("sentinel-2-l2a".into()),
                        self_href: None,
                        datetime: Some(dt.into()),
                        cloud_cover: Some(4.0),
                        nodata_percentage: None,
                        snow_ice_percentage: None,
                        thin_cirrus_percentage: None,
                        cloud_shadow_percentage: None,
                        platform: Some("sentinel-2a".into()),
                        mgrs_tile: Some(mgrs.clone()),
                        processing_level: None,
                        bbox: None,
                        geometry: None,
                        assets: vec![
                            StacAsset {
                                key: "nir".into(),
                                href: format!("{base}{nir_path}"),
                                title: None,
                                media_type: Some("image/tiff".into()),
                                roles: vec!["data".into()],
                                gsd: Some(10.0),
                                eo_bands: Vec::new(),
                                raster_bands: Vec::new(),
                            },
                            StacAsset {
                                key: "red".into(),
                                href: format!("{base}/red.tif"),
                                title: None,
                                media_type: Some("image/tiff".into()),
                                roles: vec!["data".into()],
                                gsd: Some(10.0),
                                eo_bands: Vec::new(),
                                raster_bands: Vec::new(),
                            },
                        ],
                    });
                }
                Ok(out)
            })
        }
    }

    h.overlays.set_catalog_provider(Arc::new(MockSeriesCatalog {
        mgrs: expected_mgrs.clone(),
        base_url,
    }));
    let clock = SceneClock::from_utc_date(UtcDate::new(2024, 7, 20).expect("anchor"));
    let (cm_id, _) = h
        .overlays
        .open_catalog_mosaic(
            CatalogMosaicOpenRequest {
                title: "S2 NDVI Live".into(),
                lens: CatalogMosaicLens::analytical("ndvi"),
                qa_mask_enabled: false,
                ..CatalogMosaicOpenRequest::default()
            },
            clock,
        )
        .expect("open catalog mosaic");

    // Note: scenes_b is completely empty (never zoomed/streamed interactively)!
    let target = h
        .overlays
        .snapshot_analytics_target(cm_id)
        .expect("snapshot analytics catalog target succeeds with empty scenes_b");

    let cancel = CancelToken::new();
    let px_res = run_pixel_series_job(
        &target,
        GeoPoint::new(lat_c, lon_c),
        AnalyticsMetric::Default,
        &cancel,
        |_| {},
    )
    .expect("live seasonal pixel series");
    assert_eq!(px_res.points.len(), 3, "must plot > 2 seasonal dates");
    assert!(px_res.qa_mask_bits.is_none());
    let expected_ndvis = [1.0 / 3.0, 0.5, 0.6];
    for (pt, exp) in px_res.points.iter().zip(expected_ndvis) {
        assert_eq!(
            pt.status,
            EpochRowStatus::Ok,
            "point {} error: {:?}",
            pt.date_label,
            pt.error
        );
        let v = pt.value.expect("finite NDVI");
        assert!((v - exp).abs() < 1e-4, "expected {exp}, got {v}");
    }

    let poly_table = aoi_table(vec![GeoJsonFeature::new(
        Some("F-1".into()),
        GeoJsonGeometry::Polygon(Polygon {
            exterior: rect_ring_on_frame(&frame, 128, 128, 16.0, 16.0, 96.0, 96.0),
            holes: Vec::new(),
        }),
    )]);
    let aoi_polys = vec![super::types_for_test::make_aoi_poly(0, 0, "F-1", 10_000.0)];
    assert!(collect_aoi_mgrs_tiles(&aoi_polys, 4).is_ok());

    let zonal_res = run_zonal_series_job(
        &target,
        "fields.gpkg",
        &poly_table,
        WeightMode::Unweighted,
        AnalyticsMetric::Default,
        &cancel,
        |_| {},
    )
    .expect("live seasonal zonal series");
    assert_eq!(zonal_res.epochs.len(), 3);
    assert_eq!(zonal_res.rows.len(), 3);
    for (row, exp) in zonal_res.rows.iter().zip(expected_ndvis) {
        assert_eq!(row.status, EpochRowStatus::Ok);
        let mean = row.stats.mean.expect("zonal mean");
        assert!((mean - exp).abs() < 1e-4, "expected {exp}, got {mean}");
    }

    // 2b. Online empty-discovery error must report no matching scenes rather
    //     than falsely claiming Offline Mode.
    let (empty_cm_id, _) = h
        .overlays
        .open_catalog_mosaic(
            CatalogMosaicOpenRequest {
                title: "S2 NDVI Empty Window".into(),
                lens: CatalogMosaicLens::analytical("ndvi"),
                qa_mask_enabled: false,
                ..CatalogMosaicOpenRequest::default()
            },
            SceneClock::from_utc_date(UtcDate::new(2020, 1, 15).expect("empty date")),
        )
        .expect("open empty-window mosaic");
    let empty_target = h
        .overlays
        .snapshot_analytics_target(empty_cm_id)
        .expect("snapshot empty-window mosaic");
    let empty_err = run_zonal_series_job(
        &empty_target,
        "fields.gpkg",
        &poly_table,
        WeightMode::Unweighted,
        AnalyticsMetric::Default,
        &cancel,
        |_| {},
    )
    .expect_err("online empty window must return actionable filter error");
    assert!(
        !empty_err.contains("offline") && empty_err.contains("seasonal lookback"),
        "online empty window must not blame offline mode, got: {empty_err}"
    );

    // 3. Offline / no-Tokio fallback test: with net = None and empty scenes_b,
    //    returns an actionable offline error rather than panicking.
    let mut off_h = OverlayTestHarness::offline("catalog_series_offline");
    let (off_cm_id, _) = off_h
        .overlays
        .open_catalog_mosaic(
            CatalogMosaicOpenRequest {
                title: "Offline S2".into(),
                lens: CatalogMosaicLens::analytical("ndvi"),
                qa_mask_enabled: false,
                ..CatalogMosaicOpenRequest::default()
            },
            clock,
        )
        .expect("open offline mosaic");
    let off_target = off_h
        .overlays
        .snapshot_analytics_target(off_cm_id)
        .expect("offline snapshot");
    let off_err = run_zonal_series_job(
        &off_target,
        "fields.gpkg",
        &poly_table,
        WeightMode::Unweighted,
        AnalyticsMetric::Default,
        &cancel,
        |_| {},
    )
    .expect_err("offline empty mosaic must return actionable error");
    assert!(
        off_err.contains("offline"),
        "expected actionable offline fallback message, got: {off_err}"
    );
}

#[test]
fn catalog_mosaic_pixelwise_covalid_dnbr_zonal_diff_honors_valid_intersection_and_provenance() {
    use crate::layers::{
        CatalogMosaicCompareMode, CatalogMosaicEdit, CatalogMosaicLens, CatalogMosaicOpenRequest,
        OverlayEdit, SceneProvenance,
    };
    use veldmap_core::clock::{SceneClock, SceneEpochComparison, UtcDate};

    let mut h = OverlayTestHarness::with_remote_prefetch("catalog_covalid_dnbr", 2 * 1024 * 1024);

    // Pre-fire Epoch A (2024-07-01):
    //   x in 0..4:   SCL=9 (cloud in Pre)
    //   x in 4..12:  NIR=0.80, SWIR=0.20 => NBR_pre = +0.60, clear (SCL=4)
    //   x in 12..16: NaN nodata in Pre
    let pre_nir = h.path("dnbr_pre_nir.tif");
    let pre_swir = h.path("dnbr_pre_swir.tif");
    let pre_scl = h.path("dnbr_pre_scl.tif");
    write_tiled_f32_geotiff(&pre_nir, 16, 16, 16, 10.0, None, None, |x, _| {
        if x >= 12 { f32::NAN } else { 0.80 }
    })
    .expect("pre_nir");
    write_tiled_f32_geotiff(&pre_swir, 16, 16, 16, 10.0, None, None, |x, _| {
        if x >= 12 { f32::NAN } else { 0.20 }
    })
    .expect("pre_swir");
    write_tiled_scl_u8_geotiff(&pre_scl, 16, 16, 16, 10.0, |x, _| if x < 4 { 9 } else { 4 })
        .expect("pre_scl");

    // Post-fire Epoch B (2024-08-20):
    //   x in 0..8:   NIR=0.40, SWIR=0.60 => NBR_post = -0.20, clear (SCL=4)
    //   x in 8..12:  SCL=9 (cloud in Post)
    //   x in 12..16: NIR=0.40, SWIR=0.60 => NBR_post = -0.20, clear (SCL=4)
    // Co-valid valid(A) ∩ valid(B) is strictly x in 4..8 where dNBR = Pre - Post = 0.60 - (-0.20) = +0.80!
    let post_nir = h.path("dnbr_post_nir.tif");
    let post_swir = h.path("dnbr_post_swir.tif");
    let post_scl = h.path("dnbr_post_scl.tif");
    write_tiled_f32_geotiff(&post_nir, 16, 16, 16, 10.0, None, None, |_, _| 0.40)
        .expect("post_nir");
    write_tiled_f32_geotiff(&post_swir, 16, 16, 16, 10.0, None, None, |_, _| 0.60)
        .expect("post_swir");
    write_tiled_scl_u8_geotiff(&post_scl, 16, 16, 16, 10.0, |x, _| {
        if (8..12).contains(&x) { 9 } else { 4 }
    })
    .expect("post_scl");

    let date_a = UtcDate::new(2024, 7, 1).expect("date_a");
    let date_b = UtcDate::new(2024, 8, 20).expect("date_b");
    let mut clock = SceneClock::from_utc_date(date_b);
    clock.pin_comparison(SceneEpochComparison::from_dates(date_a, date_b));

    let (cm_id, _) = h
        .overlays
        .open_catalog_mosaic(
            CatalogMosaicOpenRequest {
                title: "S2 Burn Severity (NBR)".to_owned(),
                lens: CatalogMosaicLens::analytical("nbr"),
                qa_mask_enabled: true,
                ..CatalogMosaicOpenRequest::default()
            },
            clock,
        )
        .expect("open NBR mosaic");
    let _ = h.overlays.edit_layer(
        cm_id,
        OverlayEdit::CatalogMosaic(CatalogMosaicEdit::SetCompareMode(
            CatalogMosaicCompareMode::ScalarDiff,
        )),
    );

    h.overlays.seed_test_catalog_mosaic_bandset_scene(
        cm_id,
        true,
        SceneProvenance {
            scene_id: "S2A_PRE_20240701".to_owned(),
            acquisition_utc: Some("2024-07-01T10:10:00Z".to_owned()),
            date_label: "2024-07-01".to_owned(),
            mgrs_tile: Some("37TCN".to_owned()),
            cloud_cover: Some(25.0),
        },
        &[("NIR", &pre_nir), ("SWIR2", &pre_swir)],
        Some(&pre_scl),
    );
    h.overlays.seed_test_catalog_mosaic_bandset_scene(
        cm_id,
        false,
        SceneProvenance {
            scene_id: "S2B_POST_20240820".to_owned(),
            acquisition_utc: Some("2024-08-20T10:25:00Z".to_owned()),
            date_label: "2024-08-20".to_owned(),
            mgrs_tile: Some("37TCN".to_owned()),
            cloud_cover: Some(25.0),
        },
        &[("NIR", &post_nir), ("SWIR2", &post_swir)],
        Some(&post_scl),
    );

    let _ = h.overlays.edit_layer(
        cm_id,
        OverlayEdit::CatalogMosaic(CatalogMosaicEdit::BandMath(
            crate::layers::BandMathEdit::SetQaDilationPx(0),
        )),
    );
    let target = h
        .overlays
        .snapshot_analytics_target(cm_id)
        .expect("snapshot NBR diff target");
    let frame = utm37_frame(16, 16, 10.0);
    let col = aoi_table(vec![GeoJsonFeature::new(
        Some("Burn Stand".into()),
        GeoJsonGeometry::Polygon(Polygon {
            exterior: rect_ring_on_frame(&frame, 16, 16, 0.0, 4.0, 16.0, 8.0),
            holes: Vec::new(),
        }),
    )]);
    let cancel = CancelToken::new();
    let res = run_zonal_series_job(
        &target,
        "burn_aoi",
        &col,
        WeightMode::Unweighted,
        AnalyticsMetric::Default,
        &cancel,
        |_| {},
    )
    .expect("pixelwise co-valid dNBR diff");

    assert_eq!(res.formula_or_band, "dNBR");
    assert_eq!(res.epochs.len(), 1);
    assert_eq!(res.epochs[0].date_label, "2024-07-01 → 2024-08-20");
    assert_eq!(res.epochs[0].timestamp_utc, "2024-08-20T10:25:00Z");
    assert_eq!(res.rows.len(), 1);
    let row = &res.rows[0];
    assert_eq!(row.status, EpochRowStatus::Ok);
    assert_eq!(
        row.stats.valid_px, 16,
        "only co-valid pixels in valid(A) ∩ valid(B) (x in 4..8, y in 4..8) may contribute"
    );
    assert_eq!(
        row.stats.qa_masked_px, 32,
        "pixels QA-masked in Pre (0..4) or Post (8..12) must both count as qa_masked_px"
    );
    assert_eq!(
        row.stats.nodata_px, 16,
        "pixels with NaN in Pre (12..16) must count as nodata_px"
    );
    let mean = row.stats.mean.expect("mean dNBR");
    assert!(
        (mean - 0.80).abs() < 1e-4,
        "expected dNBR = Pre (+0.60) - Post (-0.20) = +0.80, got {mean}"
    );
    let sid = row.scene_id.as_deref().expect("provenance scene_id");
    assert!(
        sid.contains("S2A_PRE_20240701") && sid.contains("S2B_POST_20240820"),
        "expected both Pre and Post scene IDs in provenance, got {sid}"
    );

    // Part B: Multi-MGRS overlapping seam dedup in pixelwise co-valid diff.
    // Seed a second Epoch B scene with a distinct MGRS tile code (`37TDN`)
    // covering the same grid (simulating an overlapping MGRS tile boundary):
    // `groups_b.len() == 2` must still count each owned pixel strictly once
    // (16 valid_px, NOT 32 double-counted!).
    h.overlays.seed_test_catalog_mosaic_bandset_scene(
        cm_id,
        false,
        SceneProvenance {
            scene_id: "S2B_POST_OVERLAP_37TDN".to_owned(),
            acquisition_utc: Some("2024-08-20T10:25:00Z".to_owned()),
            date_label: "2024-08-20".to_owned(),
            mgrs_tile: Some("37TDN".to_owned()),
            cloud_cover: Some(25.0),
        },
        &[("NIR", &post_nir), ("SWIR2", &post_swir)],
        Some(&post_scl),
    );
    let target_multi = h
        .overlays
        .snapshot_analytics_target(cm_id)
        .expect("snapshot multi-MGRS diff target");
    let res_multi = run_zonal_series_job(
        &target_multi,
        "burn_aoi_seam",
        &col,
        WeightMode::Unweighted,
        AnalyticsMetric::Default,
        &cancel,
        |_| {},
    )
    .expect("multi-MGRS pixelwise co-valid dNBR diff");
    assert_eq!(
        res_multi.rows[0].stats.valid_px, 16,
        "overlapping MGRS grid groups must never double-count co-valid diff pixels"
    );
    assert!((res_multi.rows[0].stats.mean.expect("mean") - 0.80).abs() < 1e-4);
}

#[test]
fn forestry_two_layer_native_grid_zonal_join_partial_failure_cancel_and_dual_layer_invalidation() {
    use std::time::{Duration, Instant};

    use veldmap_core::clock::{SceneClock, SceneEpochComparison, UtcDate};
    use veldmap_core::geo::{CrsSpec, FeatureTableBuilder};

    use crate::layers::{
        CatalogMosaicCompareMode, CatalogMosaicEdit, CatalogMosaicLens, CatalogMosaicOpenRequest,
        OverlayEdit, SceneProvenance,
    };

    use super::{
        AnalyticsController, BurnSeverityClass, ChoroplethMetric, MissingSecondaryMetric,
        ZonalAlertConfig, ZonalPassSpec, ZonalSortColumn, build_zonal_choropleth_colors,
        build_zonal_summary_rows, run_zonal_join_job, sort_zonal_summary_rows,
    };

    let mut h = OverlayTestHarness::with_remote_prefetch("forestry_2layer_join", 2 * 1024 * 1024);
    // Use 2000 m/px UTM 37N optical rasters (32 km × 32 km) so both stands span
    // multiple pixel centers of the 17×17 (~6.9 km) synthetic EPSG:4326 DEM geocell.
    let pixel_m = 2_000.0;
    let frame = utm37_frame(16, 16, pixel_m);
    let (center_lat, center_lon) = frame.geodetic(0.5, 0.5);
    let dem_coord = GeocellCoord::from_lat_lon(center_lat, center_lon).expect("geocell");

    // 1. Build mixed-geometry / null-row FeatureTable:
    //    row 0 = Null, row 1 = Stand S-01 (x in 1..7, burned), row 2 = Point, row 3 = Stand S-02 (x in 9..15, unburned).
    let mut b = FeatureTableBuilder::new(CrsSpec::wgs84(), Vec::new()).expect("builder");
    b.push_row(Some("null_row".into()), None, None, Vec::new())
        .expect("row 0");
    b.push_row(
        Some("S-01".into()),
        Some("S-01 Pine".into()),
        Some(GeoJsonGeometry::Polygon(Polygon {
            exterior: rect_ring_on_frame(&frame, 16, 16, 1.0, 2.0, 7.0, 14.0),
            holes: Vec::new(),
        })),
        Vec::new(),
    )
    .expect("row 1");
    b.push_row(
        Some("pt_row".into()),
        None,
        Some(GeoJsonGeometry::Point(GeoPoint::new(
            center_lat, center_lon,
        ))),
        Vec::new(),
    )
    .expect("row 2");
    b.push_row(
        Some("S-02".into()),
        Some("S-02 Fir".into()),
        Some(GeoJsonGeometry::Polygon(Polygon {
            exterior: rect_ring_on_frame(&frame, 16, 16, 9.0, 2.0, 15.0, 14.0),
            holes: Vec::new(),
        })),
        Vec::new(),
    )
    .expect("row 3");
    let table = Arc::new(b.finish());

    // 2. Optical CatalogTemporalMosaic dNBR (UTM 37N, Unweighted):
    //    Left half (S-01): Pre NBR=+0.60, Post NBR=-0.20 => dNBR=+0.80 (High severity).
    //    Right half (S-02): Pre NBR=+0.50, Post NBR=+0.48 => dNBR=+0.02 (Unburned).
    let pre_nir = h.path("for_pre_nir.tif");
    let pre_swir = h.path("for_pre_swir.tif");
    let post_nir = h.path("for_post_nir.tif");
    let post_swir = h.path("for_post_swir.tif");
    write_tiled_f32_geotiff(&pre_nir, 16, 16, 16, pixel_m, None, None, |x, _| {
        if x < 8 { 0.80 } else { 0.75 }
    })
    .expect("pre_nir");
    write_tiled_f32_geotiff(&pre_swir, 16, 16, 16, pixel_m, None, None, |x, _| {
        if x < 8 { 0.20 } else { 0.25 }
    })
    .expect("pre_swir");
    write_tiled_f32_geotiff(&post_nir, 16, 16, 16, pixel_m, None, None, |x, _| {
        if x < 8 { 0.40 } else { 0.74 }
    })
    .expect("post_nir");
    write_tiled_f32_geotiff(&post_swir, 16, 16, 16, pixel_m, None, None, |x, _| {
        if x < 8 { 0.60 } else { 0.26 }
    })
    .expect("post_swir");

    let date_a = UtcDate::new(2024, 7, 5).expect("date_a");
    let date_b = UtcDate::new(2024, 8, 20).expect("date_b");
    let mut clock = SceneClock::from_utc_date(date_b);
    clock.pin_comparison(SceneEpochComparison::from_dates(date_a, date_b));
    let (opt_id, _) = h
        .overlays
        .open_catalog_mosaic(
            CatalogMosaicOpenRequest {
                title: "S2 Forestry NBR".to_owned(),
                lens: CatalogMosaicLens::analytical("nbr"),
                qa_mask_enabled: false,
                ..CatalogMosaicOpenRequest::default()
            },
            clock,
        )
        .expect("open optical mosaic");
    let _ = h.overlays.edit_layer(
        opt_id,
        OverlayEdit::CatalogMosaic(CatalogMosaicEdit::SetCompareMode(
            CatalogMosaicCompareMode::ScalarDiff,
        )),
    );
    h.overlays.seed_test_catalog_mosaic_bandset_scene(
        opt_id,
        true,
        SceneProvenance {
            scene_id: "S2_FOR_PRE".to_owned(),
            acquisition_utc: Some("2024-07-05T10:00:00Z".to_owned()),
            date_label: "2024-07-05".to_owned(),
            mgrs_tile: Some("37TCN".to_owned()),
            cloud_cover: Some(4.0),
        },
        &[("NIR", &pre_nir), ("SWIR2", &pre_swir)],
        None,
    );
    h.overlays.seed_test_catalog_mosaic_bandset_scene(
        opt_id,
        false,
        SceneProvenance {
            scene_id: "S2_FOR_POST".to_owned(),
            acquisition_utc: Some("2024-08-20T10:00:00Z".to_owned()),
            date_label: "2024-08-20".to_owned(),
            mgrs_tile: Some("37TCN".to_owned()),
            cloud_cover: Some(3.0),
        },
        &[("NIR", &post_nir), ("SWIR2", &post_swir)],
        None,
    );

    // 3. Mock COP-DEM GLO-30 DemMosaic (EPSG:4326, CosLat) with eastward slope ramp.
    let dem_path = DemMosaicPreset::CopDemGlo30
        .geocell_url("", dem_coord)
        .to_owned();
    let dem_bytes = build_cop_dem_geocell_tiff_bytes(dem_coord, |_lat, lon| {
        (500.0 + (lon - f64::from(dem_coord.lon_deg)) * 20_000.0) as f32
    });
    let dem_srv = spawn_mock_cop_dem_server(vec![(dem_path, dem_bytes)]);
    let mut dem_req = DemMosaicOpenRequest::cop_dem_glo30();
    dem_req.custom_base_url = Some(dem_srv.base_url());
    let (dem_id, _) = h.overlays.open_dem_mosaic(dem_req).expect("open dem");

    let opt_target = h
        .overlays
        .snapshot_analytics_target(opt_id)
        .expect("snapshot optical");
    let dem_target = h
        .overlays
        .snapshot_analytics_target(dem_id)
        .expect("snapshot dem");

    // 4. Run 2-layer native-grid join: Pass 1 DemMosaic CosLat SlopeDeg + Pass 2 Optical dNBR.
    let cancel = CancelToken::new();
    let mut progress_log = Vec::new();
    let joined = run_zonal_join_job(
        &ZonalPassSpec {
            target: opt_target.clone(),
            metric: AnalyticsMetric::Default,
            weighting: WeightMode::Unweighted,
        },
        &[ZonalPassSpec {
            target: dem_target.clone(),
            metric: AnalyticsMetric::SlopeDeg,
            weighting: WeightMode::CosLat,
        }],
        &[],
        "stands.gpkg",
        &table,
        &cancel,
        |p| progress_log.push(p),
    )
    .expect("2-layer forestry join");

    assert!(
        progress_log
            .iter()
            .any(|p| p.status_headline().starts_with("Pass 1/2")),
        "expected Pass 1/2 progress update, got {progress_log:?}"
    );
    assert!(
        progress_log
            .iter()
            .any(|p| p.status_headline().starts_with("Pass 2/2")),
        "expected Pass 2/2 progress update, got {progress_log:?}"
    );
    for p in &progress_log {
        let headline = p.status_headline();
        let detail = p.status_detail();
        assert!(
            !headline.contains("Sampling pass") || !headline.contains("Pass "),
            "multi-pass progress headline must not duplicate pass prefix: {headline}"
        );
        assert!(
            !detail.contains("/1000"),
            "multi-pass progress detail must not emit synthetic permille chunks: {detail}"
        );
    }
    assert_eq!(joined.formula_or_band, "dNBR");
    assert_eq!(joined.weighting, WeightMode::Unweighted);
    assert_eq!(joined.secondary_metrics.len(), 1);
    let slope_sec = &joined.secondary_metrics[0];
    assert_eq!(slope_sec.layer_id, Some(dem_id));
    assert_eq!(slope_sec.weighting, WeightMode::CosLat);
    assert_eq!(slope_sec.unit.as_deref(), Some("°"));
    assert!(slope_sec.error.is_none());
    assert_eq!(slope_sec.rows.len(), 2);
    assert_eq!(slope_sec.rows[0].feature_row_index, 1);
    assert_eq!(slope_sec.rows[1].feature_row_index, 3);

    // Verify Forestry stand table join by feature_row_index + USGS severity + choropleth alignment.
    let mut stands = build_zonal_summary_rows(&joined, None, ZonalAlertConfig::default());
    assert_eq!(stands.len(), 2);
    assert_eq!(stands[0].feature_row_index, 1);
    assert!((stands[0].mean.expect("S-01 dNBR") - 0.80).abs() < 1e-3);
    assert_eq!(stands[0].severity, Some(BurnSeverityClass::High));
    assert!(stands[0].slope_mean_deg.is_some_and(|s| s > 5.0));

    assert_eq!(stands[1].feature_row_index, 3);
    assert!((stands[1].mean.expect("S-02 dNBR") - 0.02).abs() < 1e-3);
    assert_eq!(stands[1].severity, Some(BurnSeverityClass::Unburned));
    assert!(stands[1].slope_mean_deg.is_some_and(|s| s > 5.0));

    sort_zonal_summary_rows(&mut stands, ZonalSortColumn::Mean, false);
    assert_eq!(stands[0].feature_row_index, 1);

    let dnbr_colors = build_zonal_choropleth_colors(
        &stands,
        table.len(),
        ChoroplethMetric::Mean,
        crate::colormap::ColormapId::RdBu,
        0.55,
    )
    .expect("dNBR choropleth");
    assert_eq!(dnbr_colors[0], [0, 0, 0, 0]);
    assert_eq!(dnbr_colors[2], [0, 0, 0, 0]);
    assert!(dnbr_colors[1][3] > 0 && dnbr_colors[3][3] > 0);

    let slope_colors = build_zonal_choropleth_colors(
        &stands,
        table.len(),
        ChoroplethMetric::SlopeDeg,
        crate::colormap::ColormapId::Inferno,
        0.55,
    )
    .expect("Slope choropleth");
    assert_eq!(slope_colors[0], [0, 0, 0, 0]);
    assert_eq!(slope_colors[2], [0, 0, 0, 0]);
    assert!(slope_colors[1][3] > 0 && slope_colors[3][3] > 0);

    let csv = export_zonal_series_csv(&joined);
    assert!(
        csv.contains("slope_deg_mean") && csv.contains("cos_lat") && csv.contains("S2_FOR_PRE"),
        "CSV must export joined slope columns and provenance: {csv}"
    );

    // 5. Missing-DEM degradation: optical dNBR succeeds with explicit missing notice.
    let no_dem = run_zonal_join_job(
        &ZonalPassSpec {
            target: opt_target.clone(),
            metric: AnalyticsMetric::Default,
            weighting: WeightMode::Unweighted,
        },
        &[],
        &[MissingSecondaryMetric {
            layer_name: "COP-DEM GLO-30".to_owned(),
            metric_label: "Slope".to_owned(),
            unit: Some("°".to_owned()),
            weighting: WeightMode::CosLat,
            reason: "No DEM layer loaded".to_owned(),
        }],
        "stands.gpkg",
        &table,
        &cancel,
        |_| {},
    )
    .expect("missing DEM must degrade cleanly");
    assert_eq!(no_dem.rows[0].status, EpochRowStatus::Ok);
    assert_eq!(no_dem.secondary_metrics.len(), 1);
    assert_eq!(no_dem.secondary_metrics[0].layer_id, None);
    assert!(no_dem.secondary_metrics[0].error.is_some());

    // 6. Independent partial failure: Pass 1 fails (SlopeDeg rejected on multi-band optical)
    //    while Pass 2 optical dNBR succeeds cleanly.
    let partial_dem_fail = run_zonal_join_job(
        &ZonalPassSpec {
            target: opt_target.clone(),
            metric: AnalyticsMetric::Default,
            weighting: WeightMode::Unweighted,
        },
        &[ZonalPassSpec {
            target: opt_target.clone(),
            metric: AnalyticsMetric::SlopeDeg,
            weighting: WeightMode::CosLat,
        }],
        &[],
        "stands.gpkg",
        &table,
        &cancel,
        |_| {},
    )
    .expect("failing secondary pass must not block primary optical pass");
    assert_eq!(partial_dem_fail.rows[0].status, EpochRowStatus::Ok);
    assert!(partial_dem_fail.secondary_metrics[0].error.is_some());

    // 7. Immediate Cancelled propagation: pre-cancelled token aborts before Pass 1 & Pass 2.
    let cancelled = CancelToken::new();
    cancelled.cancel();
    let cancel_err = run_zonal_join_job(
        &ZonalPassSpec {
            target: opt_target.clone(),
            metric: AnalyticsMetric::Default,
            weighting: WeightMode::Unweighted,
        },
        &[ZonalPassSpec {
            target: dem_target.clone(),
            metric: AnalyticsMetric::SlopeDeg,
            weighting: WeightMode::CosLat,
        }],
        &[],
        "stands.gpkg",
        &table,
        &cancelled,
        |_| {},
    )
    .expect_err("cancelled token must abort join immediately");
    assert_eq!(cancel_err, "cancelled");

    // 8. Dual-LayerId invalidation on AnalyticsController: removing EITHER dem_id
    //    OR opt_id invalidates the cached joined result.
    let ctrl_shutdown = CancelToken::new();
    let mut ctrl = AnalyticsController::new(Arc::new(|| {}), ctrl_shutdown.clone());
    let vec_id = crate::vectors::VectorLayerId::from_raw_for_test(7);
    ctrl.start_zonal_join(
        ZonalPassSpec {
            target: opt_target.clone(),
            metric: AnalyticsMetric::Default,
            weighting: WeightMode::Unweighted,
        },
        vec![ZonalPassSpec {
            target: dem_target.clone(),
            metric: AnalyticsMetric::SlopeDeg,
            weighting: WeightMode::CosLat,
        }],
        Vec::new(),
        vec_id,
        "stands.gpkg".to_owned(),
        Arc::clone(&table),
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while ctrl.is_running() && Instant::now() < deadline {
        let _ = ctrl.poll();
        std::thread::sleep(Duration::from_millis(5));
    }
    let _ = ctrl.poll();
    assert!(ctrl.result().is_some(), "expected completed join result");
    assert!(
        ctrl.invalidate_raster_layer(dem_id),
        "removing secondary DEM layer must invalidate joined result"
    );
    assert!(ctrl.result().is_none());

    ctrl.start_zonal_join(
        ZonalPassSpec {
            target: opt_target,
            metric: AnalyticsMetric::Default,
            weighting: WeightMode::Unweighted,
        },
        vec![ZonalPassSpec {
            target: dem_target,
            metric: AnalyticsMetric::SlopeDeg,
            weighting: WeightMode::CosLat,
        }],
        Vec::new(),
        vec_id,
        "stands.gpkg".to_owned(),
        table,
    );
    let deadline2 = Instant::now() + Duration::from_secs(10);
    while ctrl.is_running() && Instant::now() < deadline2 {
        let _ = ctrl.poll();
        std::thread::sleep(Duration::from_millis(5));
    }
    let _ = ctrl.poll();
    assert!(ctrl.result().is_some());
    assert!(
        ctrl.invalidate_raster_layer(opt_id),
        "removing primary optical layer must invalidate joined result"
    );
    assert!(ctrl.result().is_none());

    ctrl.begin_shutdown();
    ctrl_shutdown.cancel();
    ctrl.join();
}

#[test]
fn analytics_progress_is_monotonic_across_discover_hydrate_sample_and_honest_copy() {
    use super::{AnalyticsPhase, AnalyticsProgress};

    let mut high_water = 0.0_f32;
    let mut sequence = Vec::new();
    let mut push = |mut p: AnalyticsProgress| {
        p.clamp_monotonic(&mut high_water);
        sequence.push(p);
    };

    // Discovering (0..=6 queries): stays in 0..=10% and never displays "Epoch 1/1".
    for i in 0..6 {
        push(AnalyticsProgress::discovering(
            i,
            6,
            format!("Tile 37UEQ · 2026-{:02}", i + 5),
        ));
    }
    // Hydrating (0..2 batches for 10 passes): stays in 10%..=15%.
    for b in 0..2 {
        push(AnalyticsProgress::hydrating(
            b,
            2,
            10,
            "Loading metadata for 10 scenes…".to_owned(),
        ));
    }
    // Sampling (10 passes × 4 chunks each): advances smoothly 15%..=100%.
    for ep in 0..10 {
        for ch in 0..4 {
            push(AnalyticsProgress::sampling(
                ep,
                10,
                ch,
                4,
                format!("2026-08-{:02}", ep + 1),
                true,
            ));
        }
    }

    // Strict monotonicity across every adjacent progress emission (zero backwards jump!).
    for pair in sequence.windows(2) {
        assert!(
            pair[1].fraction() >= pair[0].fraction() - 1e-6,
            "progress regressed from {:.4} ({:?}) to {:.4} ({:?})",
            pair[0].fraction(),
            pair[0].phase,
            pair[1].fraction(),
            pair[1].phase
        );
    }

    // Honest phase copy & band ranges.
    let disc_mid = &sequence[3];
    assert_eq!(disc_mid.phase, AnalyticsPhase::Discovering);
    assert!(disc_mid.fraction() <= 0.10 + 1e-6);
    assert_eq!(disc_mid.status_headline(), "Finding passes (4/6)…");
    assert!(!disc_mid.status_headline().contains("Epoch 1/1"));

    let hyd = &sequence[6];
    assert_eq!(hyd.phase, AnalyticsPhase::Hydrating);
    assert!(hyd.fraction() >= 0.10 - 1e-6 && hyd.fraction() <= 0.15 + 1e-6);
    assert_eq!(hyd.status_headline(), "Preparing 10 passes…");

    let samp_start = &sequence[8];
    assert_eq!(samp_start.phase, AnalyticsPhase::Sampling);
    assert!(samp_start.fraction() >= 0.15 - 1e-6);
    assert!(
        samp_start
            .status_headline()
            .starts_with("Sampling pass 1/10")
    );
}

#[test]
fn catalog_mosaic_current_date_zonal_skips_stac_discovery_and_time_series_honors_range_presets() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use veldmap_core::clock::{SceneClock, UtcDate};
    use veldmap_core::geo::wgs84_to_mgrs_tile;
    use veldmap_net::{
        CatalogBoxFuture, CatalogCell, CatalogProvider, CatalogTickItem, CatalogTickPage,
        StacAsset, StacError, StacItem, YearMonth,
    };

    use super::SeriesRangePreset;
    use crate::layers::eval::{AnalyticsTargetKind, CatalogMosaicEvalScene};
    use crate::layers::{CatalogMosaicLens, CatalogMosaicOpenRequest};

    let mut h = OverlayTestHarness::with_remote_prefetch(
        "analytics_current_date_vs_series",
        2 * 1024 * 1024,
    );
    let frame = utm37_frame(128, 128, 10.0);
    let (lat_c, lon_c) = frame.geodetic(0.5, 0.5);
    let expected_mgrs = wgs84_to_mgrs_tile(lat_c, lon_c).expect("MGRS tile");

    let write_const_tif = |name: &str, val: f32| -> Vec<u8> {
        let p = h.path(name);
        write_tiled_f32_geotiff(&p, 128, 128, 128, 10.0, None, None, |_, _| val)
            .expect("write tif");
        std::fs::read(&p).expect("read tif")
    };
    let red_bytes = Arc::new(write_const_tif("red.tif", 0.2));
    let nir_recent = Arc::new(write_const_tif("nir_recent.tif", 0.6)); // NDVI = 0.5
    let nir_mid = Arc::new(write_const_tif("nir_mid.tif", 0.4)); // NDVI = 1/3
    let nir_old = Arc::new(write_const_tif("nir_old.tif", 0.8)); // NDVI = 0.6

    let r_srv = Arc::clone(&red_bytes);
    let nr_srv = Arc::clone(&nir_recent);
    let nm_srv = Arc::clone(&nir_mid);
    let no_srv = Arc::clone(&nir_old);
    let server = MockHttpServer::start_sync(move |req, _stop| {
        let bytes: &[u8] = match req.path() {
            "/red.tif" => &r_srv,
            "/nir_recent.tif" => &nr_srv,
            "/nir_mid.tif" => &nm_srv,
            "/nir_old.tif" => &no_srv,
            _ => return Some(MockHttpResponse::not_found()),
        };
        Some(serve_byte_range(
            bytes,
            req.header("range"),
            Some("\"mock-s2-range\""),
        ))
    });
    let base_url = server.base_url().to_owned();

    let discover_calls = Arc::new(AtomicUsize::new(0));
    struct CountingCatalog {
        mgrs: String,
        base_url: String,
        discover_calls: Arc<AtomicUsize>,
    }

    impl CatalogProvider for CountingCatalog {
        fn provider_id(&self) -> &str {
            "counting-series"
        }
        fn collection(&self) -> &str {
            "sentinel-2-l2a"
        }
        fn discover_month_ticks<'a>(
            &'a self,
            cell: CatalogCell,
            month: YearMonth,
            _allow_network: bool,
            _cancel: &'a CancelToken,
        ) -> CatalogBoxFuture<'a, Result<Arc<CatalogTickPage>, StacError>> {
            self.discover_calls.fetch_add(1, Ordering::AcqRel);
            let mgrs = self.mgrs.clone();
            Box::pin(async move {
                let mut items = Vec::new();
                if cell == CatalogCell::MgrsTile(mgrs.clone()) {
                    let entries = [
                        (2024i32, 2u8, "S2_OLD_20240215", "2024-02-15T10:00:00Z"), // ~156d before anchor
                        (2024i32, 5u8, "S2_MID_20240515", "2024-05-15T10:00:00Z"), // ~66d before anchor
                        (2024i32, 7u8, "S2_REC_20240715", "2024-07-15T10:00:00Z"), // ~5d before anchor
                    ];
                    for (y, m, id, dt) in entries {
                        if month.year() == y && month.month() == m {
                            items.push(CatalogTickItem {
                                id: id.into(),
                                collection: Some("sentinel-2-l2a".into()),
                                datetime: Some(dt.into()),
                                cloud_cover: Some(2.0),
                                nodata_percentage: None,
                                snow_ice_percentage: None,
                                thin_cirrus_percentage: None,
                                cloud_shadow_percentage: None,
                                platform: Some("sentinel-2a".into()),
                                mgrs_tile: Some(mgrs.clone()),
                                processing_level: None,
                                bbox: None,
                            });
                        }
                    }
                }
                Ok(Arc::new(CatalogTickPage {
                    items,
                    fetched_at_unix_secs: 0,
                    is_stale: false,
                }))
            })
        }
        fn hydrate_items<'a>(
            &'a self,
            item_ids: &'a [String],
            _cancel: &'a CancelToken,
        ) -> CatalogBoxFuture<'a, Result<Vec<StacItem>, StacError>> {
            let mgrs = self.mgrs.clone();
            let base = self.base_url.clone();
            let ids = item_ids.to_vec();
            Box::pin(async move {
                let mut out = Vec::new();
                for id in ids {
                    let (dt, nir_path) = match id.as_str() {
                        "S2_OLD_20240215" => ("2024-02-15T10:00:00Z", "/nir_old.tif"),
                        "S2_MID_20240515" => ("2024-05-15T10:00:00Z", "/nir_mid.tif"),
                        "S2_REC_20240715" => ("2024-07-15T10:00:00Z", "/nir_recent.tif"),
                        _ => continue,
                    };
                    out.push(StacItem {
                        id,
                        collection: Some("sentinel-2-l2a".into()),
                        self_href: None,
                        datetime: Some(dt.into()),
                        cloud_cover: Some(2.0),
                        nodata_percentage: None,
                        snow_ice_percentage: None,
                        thin_cirrus_percentage: None,
                        cloud_shadow_percentage: None,
                        platform: Some("sentinel-2a".into()),
                        mgrs_tile: Some(mgrs.clone()),
                        processing_level: None,
                        bbox: None,
                        geometry: None,
                        assets: vec![
                            StacAsset {
                                key: "nir".into(),
                                href: format!("{base}{nir_path}"),
                                title: None,
                                media_type: Some("image/tiff".into()),
                                roles: vec!["data".into()],
                                gsd: Some(10.0),
                                eo_bands: Vec::new(),
                                raster_bands: Vec::new(),
                            },
                            StacAsset {
                                key: "red".into(),
                                href: format!("{base}/red.tif"),
                                title: None,
                                media_type: Some("image/tiff".into()),
                                roles: vec!["data".into()],
                                gsd: Some(10.0),
                                eo_bands: Vec::new(),
                                raster_bands: Vec::new(),
                            },
                        ],
                    });
                }
                Ok(out)
            })
        }
    }

    h.overlays.set_catalog_provider(Arc::new(CountingCatalog {
        mgrs: expected_mgrs.clone(),
        base_url,
        discover_calls: Arc::clone(&discover_calls),
    }));
    let clock = SceneClock::from_utc_date(UtcDate::new(2024, 7, 20).expect("anchor"));
    let (cm_id, _) = h
        .overlays
        .open_catalog_mosaic(
            CatalogMosaicOpenRequest {
                title: "S2 NDVI".into(),
                lens: CatalogMosaicLens::analytical("ndvi"),
                qa_mask_enabled: false,
                ..CatalogMosaicOpenRequest::default()
            },
            clock,
        )
        .expect("open catalog mosaic");

    let poly_table = aoi_table(vec![GeoJsonFeature::new(
        Some("F-1".into()),
        GeoJsonGeometry::Polygon(Polygon {
            exterior: rect_ring_on_frame(&frame, 128, 128, 16.0, 16.0, 96.0, 96.0),
            holes: Vec::new(),
        }),
    )]);
    let cancel = CancelToken::new();

    // Inject one already-open local scene into `scenes_b` (simulating active viewport streaming).
    let nir_id = h.open_local_sync(&h.path("nir_recent.tif"));
    let red_id = h.open_local_sync(&h.path("red.tif"));
    let (bm_id, _, _) = h
        .overlays
        .create_band_math_from_loaded(LocalBandMathSpec {
            title: "Open Scene".to_owned(),
            recipe_id: Some("ndvi".to_owned()),
            mode: BandMathMode::scalar(BandExpr::normalized_diff(0, 1), DiffSign::PostMinusPre),
            requires_vertical_metres: false,
            output_unit: None,
            inputs: vec![
                LocalBandMathInput {
                    layer_id: nir_id,
                    band: BandKey::Index(0),
                    label: "NIR".to_owned(),
                },
                LocalBandMathInput {
                    layer_id: red_id,
                    band: BandKey::Index(0),
                    label: "Red".to_owned(),
                },
            ],
            qa: None,
            qa_schema: None,
        })
        .expect("create BandMath");
    let open_spec = match h
        .overlays
        .snapshot_analytics_target(bm_id)
        .expect("snapshot bm")
        .kind
    {
        AnalyticsTargetKind::Static(s) => s,
        _ => panic!("expected static spec"),
    };

    let base_target = h
        .overlays
        .snapshot_analytics_target(cm_id)
        .expect("snapshot catalog");

    // 1. `Current Date` mode (`ZonalTemporalScope::CurrentDate`) with already-open `scenes_b`:
    //    MUST evaluate 1 epoch and issue ZERO STAC discovery calls!
    let mut cur_target = base_target.clone();
    if let AnalyticsTargetKind::CatalogMosaic { ref mut eval, .. } = cur_target.kind {
        eval.scenes_b.push(CatalogMosaicEvalScene {
            provenance: crate::layers::SceneProvenance {
                scene_id: "S2_REC_20240715".to_owned(),
                date_label: "2024-07-15".to_owned(),
                acquisition_utc: Some("2024-07-15T10:00:00Z".to_owned()),
                mgrs_tile: Some(expected_mgrs.clone()),
                cloud_cover: Some(2.0),
            },
            spec: open_spec,
        });
    }
    cur_target.configure_temporal_series(
        true,
        SeriesRangePreset::Days90.lookback_days(),
        SeriesRangePreset::Days90.max_epochs(),
    );
    let cur_res = run_zonal_series_job(
        &cur_target,
        "fields.gpkg",
        &poly_table,
        WeightMode::Unweighted,
        AnalyticsMetric::Default,
        &cancel,
        |_| {},
    )
    .expect("current-date zonal");
    assert_eq!(cur_res.epochs.len(), 1);
    assert_eq!(
        discover_calls.load(Ordering::Acquire),
        0,
        "Current Date mode with open scenes must issue 0 STAC discovery calls"
    );
    assert!((cur_res.rows[0].stats.mean.expect("mean") - 0.5).abs() < 1e-4);

    // 2. `Time Series` presets (`30d` -> 1 pass, `90d` -> 2 passes, `6M` -> 3 passes) + monotonic progress!
    for (preset, expected_epochs) in [
        (SeriesRangePreset::Days30, 1usize),
        (SeriesRangePreset::Days90, 2usize),
        (SeriesRangePreset::Months6, 3usize),
    ] {
        let mut ts_target = base_target.clone();
        ts_target.configure_temporal_series(false, preset.lookback_days(), preset.max_epochs());
        let mut progress_log = Vec::new();
        let res = run_zonal_series_job(
            &ts_target,
            "fields.gpkg",
            &poly_table,
            WeightMode::Unweighted,
            AnalyticsMetric::Default,
            &cancel,
            |p| progress_log.push(p),
        )
        .expect("time-series zonal");
        assert_eq!(
            res.epochs.len(),
            expected_epochs,
            "preset {:?} ({}d) expected {} epochs, got {}",
            preset,
            preset.lookback_days(),
            expected_epochs,
            res.epochs.len()
        );
        assert!(
            progress_log.len() >= 2,
            "expected multi-step progress updates for {:?}",
            preset
        );
        for w in progress_log.windows(2) {
            assert!(
                w[1].fraction() >= w[0].fraction() - 1e-6,
                "progress jumped backward in {:?}: {:.4} -> {:.4}",
                preset,
                w[0].fraction(),
                w[1].fraction()
            );
        }
        for p in &progress_log {
            assert!(
                !p.status_headline().contains("Epoch 1/1"),
                "progress headline must never emit 'Epoch 1/1': {}",
                p.status_headline()
            );
        }
    }
    drop(server);
}

#[test]
fn catalog_mosaic_current_date_supplements_off_viewport_aoi_and_composites_multi_mgrs_per_tile() {
    use std::collections::HashMap;
    use std::sync::Mutex;
    use veldmap_core::clock::{SceneClock, UtcDate};
    use veldmap_core::geo::wgs84_to_mgrs_tile;
    use veldmap_net::{
        CatalogBoxFuture, CatalogCell, CatalogProvider, CatalogTickItem, CatalogTickPage,
        StacAsset, StacError, StacItem, YearMonth,
    };

    use super::{AnalyticsPhase, SeriesRangePreset};
    use crate::layers::eval::{AnalyticsTargetKind, CatalogMosaicEvalScene};
    use crate::layers::{CatalogMosaicLens, CatalogMosaicOpenRequest};

    let mut h = OverlayTestHarness::with_remote_prefetch(
        "analytics_current_date_multi_mgrs",
        2 * 1024 * 1024,
    );

    let proj = Projection::from_epsg(32637).expect("UTM 37N");
    let frame_a = Frame::from_pixel_affine(
        proj.clone(),
        [10.0, 0.0, 500_000.0, 0.0, -10.0, 5_250_000.0],
        64,
        64,
    )
    .expect("frame_a");
    let frame_b = Frame::from_pixel_affine(
        proj,
        [10.0, 0.0, 620_000.0, 0.0, -10.0, 5_250_000.0],
        64,
        64,
    )
    .expect("frame_b");
    let (lat_a, lon_a) = frame_a.geodetic(0.5, 0.5);
    let (lat_b, lon_b) = frame_b.geodetic(0.5, 0.5);
    let mgrs_a = wgs84_to_mgrs_tile(lat_a, lon_a).expect("mgrs_a");
    let mgrs_b = wgs84_to_mgrs_tile(lat_b, lon_b).expect("mgrs_b");
    assert_ne!(mgrs_a, mgrs_b, "fixtures must span 2 distinct MGRS tiles");

    let build_const_tif = |name: &str, origin_x: f64, val: f32| -> Vec<u8> {
        let p = h.path(name);
        write_tiled_f32_geotiff(&p, 64, 64, 64, 10.0, None, None, |_, _| val)
            .expect("write tiled cog");
        let mut bytes = std::fs::read(&p).expect("read tiled cog");
        if (origin_x - 500_000.0).abs() > 1e-6 {
            let mut needle = [0u8; 16];
            needle[..8].copy_from_slice(&500_000.0_f64.to_le_bytes());
            needle[8..].copy_from_slice(&5_250_000.0_f64.to_le_bytes());
            let pos = bytes
                .windows(16)
                .position(|w| w == needle)
                .expect("ModelTiepointTag origin bytes");
            bytes[pos..pos + 8].copy_from_slice(&origin_x.to_le_bytes());
        }
        bytes
    };

    // Tile A: Red=0.2, NIR=0.6 -> NDVI = 0.5. Tile B: Red=0.2, NIR=0.8 -> NDVI = 0.6.
    let red_a = Arc::new(build_const_tif("multi_red_a.tif", 500_000.0, 0.2));
    let nir_a = Arc::new(build_const_tif("multi_nir_a.tif", 500_000.0, 0.6));
    let red_b = Arc::new(build_const_tif("multi_red_b.tif", 620_000.0, 0.2));
    let nir_b = Arc::new(build_const_tif("multi_nir_b.tif", 620_000.0, 0.8));

    let ra_srv = Arc::clone(&red_a);
    let na_srv = Arc::clone(&nir_a);
    let rb_srv = Arc::clone(&red_b);
    let nb_srv = Arc::clone(&nir_b);
    let server = MockHttpServer::start_sync(move |req, _stop| {
        let bytes: &[u8] = match req.path() {
            "/red_a.tif" => &ra_srv,
            "/nir_a.tif" => &na_srv,
            "/red_b.tif" => &rb_srv,
            "/nir_b.tif" => &nb_srv,
            _ => return Some(MockHttpResponse::not_found()),
        };
        Some(serve_byte_range(
            bytes,
            req.header("range"),
            Some("\"mock-multi-mgrs\""),
        ))
    });
    let base_url = server.base_url().to_owned();

    let discover_log: Arc<Mutex<Vec<(String, i32, u8)>>> = Arc::new(Mutex::new(Vec::new()));
    struct MultiMgrsCatalog {
        mgrs_a: String,
        mgrs_b: String,
        base_url: String,
        discover_log: Arc<Mutex<Vec<(String, i32, u8)>>>,
    }

    impl CatalogProvider for MultiMgrsCatalog {
        fn provider_id(&self) -> &str {
            "multi-mgrs-current-date"
        }
        fn collection(&self) -> &str {
            "sentinel-2-l2a"
        }
        fn discover_month_ticks<'a>(
            &'a self,
            cell: CatalogCell,
            month: YearMonth,
            _allow_network: bool,
            _cancel: &'a CancelToken,
        ) -> CatalogBoxFuture<'a, Result<Arc<CatalogTickPage>, StacError>> {
            let tile_str = match &cell {
                CatalogCell::MgrsTile(t) => t.clone(),
                CatalogCell::GeoCell1Deg {
                    lat_floor,
                    lon_floor,
                } => format!("{lat_floor}_{lon_floor}"),
            };
            self.discover_log.lock().expect("log").push((
                tile_str.clone(),
                month.year(),
                month.month(),
            ));
            let mgrs_a = self.mgrs_a.clone();
            let mgrs_b = self.mgrs_b.clone();
            Box::pin(async move {
                let mut items = Vec::new();
                // Tile A: clear pass on 2024-07-18 (within trailing 45d).
                if tile_str == mgrs_a && month.year() == 2024 && month.month() == 7 {
                    items.push(CatalogTickItem {
                        id: "S2_TILE_A_20240718".into(),
                        collection: Some("sentinel-2-l2a".into()),
                        datetime: Some("2024-07-18T10:00:00Z".into()),
                        cloud_cover: Some(3.0),
                        nodata_percentage: None,
                        snow_ice_percentage: None,
                        thin_cirrus_percentage: None,
                        cloud_shadow_percentage: None,
                        platform: Some("sentinel-2a".into()),
                        mgrs_tile: Some(mgrs_a),
                        processing_level: None,
                        bbox: None,
                    });
                }
                // Tile B: cloudy in July (85% > max_cloud_cover 20%), clear pass on 2024-05-06
                // (adjacent orbit & requires 45d -> 120d lookback expansion!).
                if tile_str == mgrs_b && month.year() == 2024 && month.month() == 7 {
                    items.push(CatalogTickItem {
                        id: "S2_TILE_B_CLOUDY_20240716".into(),
                        collection: Some("sentinel-2-l2a".into()),
                        datetime: Some("2024-07-16T10:00:00Z".into()),
                        cloud_cover: Some(85.0),
                        nodata_percentage: None,
                        snow_ice_percentage: None,
                        thin_cirrus_percentage: None,
                        cloud_shadow_percentage: None,
                        platform: Some("sentinel-2b".into()),
                        mgrs_tile: Some(mgrs_b.clone()),
                        processing_level: None,
                        bbox: None,
                    });
                }
                if tile_str == mgrs_b && month.year() == 2024 && month.month() == 5 {
                    items.push(CatalogTickItem {
                        id: "S2_TILE_B_CLEAR_20240506".into(),
                        collection: Some("sentinel-2-l2a".into()),
                        datetime: Some("2024-05-06T10:00:00Z".into()),
                        cloud_cover: Some(4.0),
                        nodata_percentage: None,
                        snow_ice_percentage: None,
                        thin_cirrus_percentage: None,
                        cloud_shadow_percentage: None,
                        platform: Some("sentinel-2b".into()),
                        mgrs_tile: Some(mgrs_b),
                        processing_level: None,
                        bbox: None,
                    });
                }
                Ok(Arc::new(CatalogTickPage {
                    items,
                    fetched_at_unix_secs: 0,
                    is_stale: false,
                }))
            })
        }
        fn hydrate_items<'a>(
            &'a self,
            item_ids: &'a [String],
            _cancel: &'a CancelToken,
        ) -> CatalogBoxFuture<'a, Result<Vec<StacItem>, StacError>> {
            let mgrs_a = self.mgrs_a.clone();
            let mgrs_b = self.mgrs_b.clone();
            let base = self.base_url.clone();
            let ids = item_ids.to_vec();
            Box::pin(async move {
                let mut out = Vec::new();
                for id in ids {
                    let (dt, mgrs, nir_p, red_p) = match id.as_str() {
                        "S2_TILE_A_20240718" => (
                            "2024-07-18T10:00:00Z",
                            mgrs_a.clone(),
                            "/nir_a.tif",
                            "/red_a.tif",
                        ),
                        "S2_TILE_B_CLEAR_20240506" => (
                            "2024-05-06T10:00:00Z",
                            mgrs_b.clone(),
                            "/nir_b.tif",
                            "/red_b.tif",
                        ),
                        _ => continue,
                    };
                    out.push(StacItem {
                        id,
                        collection: Some("sentinel-2-l2a".into()),
                        self_href: None,
                        datetime: Some(dt.into()),
                        cloud_cover: Some(3.0),
                        nodata_percentage: None,
                        snow_ice_percentage: None,
                        thin_cirrus_percentage: None,
                        cloud_shadow_percentage: None,
                        platform: Some("sentinel-2a".into()),
                        mgrs_tile: Some(mgrs),
                        processing_level: None,
                        bbox: None,
                        geometry: None,
                        assets: vec![
                            StacAsset {
                                key: "nir".into(),
                                href: format!("{base}{nir_p}"),
                                title: None,
                                media_type: Some("image/tiff".into()),
                                roles: vec!["data".into()],
                                gsd: Some(10.0),
                                eo_bands: Vec::new(),
                                raster_bands: Vec::new(),
                            },
                            StacAsset {
                                key: "red".into(),
                                href: format!("{base}{red_p}"),
                                title: None,
                                media_type: Some("image/tiff".into()),
                                roles: vec!["data".into()],
                                gsd: Some(10.0),
                                eo_bands: Vec::new(),
                                raster_bands: Vec::new(),
                            },
                        ],
                    });
                }
                Ok(out)
            })
        }
    }

    h.overlays.set_catalog_provider(Arc::new(MultiMgrsCatalog {
        mgrs_a: mgrs_a.clone(),
        mgrs_b: mgrs_b.clone(),
        base_url,
        discover_log: Arc::clone(&discover_log),
    }));

    let clock = SceneClock::from_utc_date(UtcDate::new(2024, 7, 20).expect("anchor"));
    let (cm_id, _) = h
        .overlays
        .open_catalog_mosaic(
            CatalogMosaicOpenRequest {
                title: "S2 Multi-MGRS".into(),
                lens: CatalogMosaicLens::analytical("ndvi"),
                qa_mask_enabled: false,
                ..CatalogMosaicOpenRequest::default()
            },
            clock,
        )
        .expect("open catalog mosaic");

    // Two-polygon AOI: Polygon 0 in Tile A (`mgrs_a`), Polygon 1 in Tile B (`mgrs_b`).
    let poly_table = aoi_table(vec![
        GeoJsonFeature::new(
            Some("Field-A".into()),
            GeoJsonGeometry::Polygon(Polygon {
                exterior: rect_ring_on_frame(&frame_a, 64, 64, 8.0, 8.0, 48.0, 48.0),
                holes: Vec::new(),
            }),
        ),
        GeoJsonFeature::new(
            Some("Field-B".into()),
            GeoJsonGeometry::Polygon(Polygon {
                exterior: rect_ring_on_frame(&frame_b, 64, 64, 8.0, 8.0, 48.0, 48.0),
                holes: Vec::new(),
            }),
        ),
    ]);

    // Build an already-open local scene for Tile A to simulate zoomed-in viewport on Tile A.
    let nir_a_path = h.path("open_nir_a.tif");
    let red_a_path = h.path("open_red_a.tif");
    std::fs::write(&nir_a_path, red_a.as_ref()).expect("write tmp");
    std::fs::write(&nir_a_path, nir_a.as_ref()).expect("write nir_a");
    std::fs::write(&red_a_path, red_a.as_ref()).expect("write red_a");
    let nir_a_id = h.open_local_sync(&nir_a_path);
    let red_a_id = h.open_local_sync(&red_a_path);
    let (bm_a_id, _, _) = h
        .overlays
        .create_band_math_from_loaded(LocalBandMathSpec {
            title: "Open Tile A".to_owned(),
            recipe_id: Some("ndvi".to_owned()),
            mode: BandMathMode::scalar(BandExpr::normalized_diff(0, 1), DiffSign::PostMinusPre),
            requires_vertical_metres: false,
            output_unit: None,
            inputs: vec![
                LocalBandMathInput {
                    layer_id: nir_a_id,
                    band: BandKey::Index(0),
                    label: "NIR".to_owned(),
                },
                LocalBandMathInput {
                    layer_id: red_a_id,
                    band: BandKey::Index(0),
                    label: "Red".to_owned(),
                },
            ],
            qa: None,
            qa_schema: None,
        })
        .expect("create bm_a");
    let open_spec_a = match h
        .overlays
        .snapshot_analytics_target(bm_a_id)
        .expect("snapshot bm_a")
        .kind
    {
        AnalyticsTargetKind::Static(s) => s,
        _ => panic!("expected static spec"),
    };

    let base_target = h
        .overlays
        .snapshot_analytics_target(cm_id)
        .expect("snapshot catalog");
    let cancel = CancelToken::new();

    // (a) Zoomed-in off-viewport AOI supplementation:
    //     `eval.scenes_b` has ONLY Tile A open; Field-B lies in off-viewport Tile B.
    let mut partial_target = base_target.clone();
    if let AnalyticsTargetKind::CatalogMosaic { ref mut eval, .. } = partial_target.kind {
        eval.scenes_b.push(CatalogMosaicEvalScene {
            provenance: crate::layers::SceneProvenance {
                scene_id: "S2_TILE_A_20240718".to_owned(),
                date_label: "2024-07-18".to_owned(),
                acquisition_utc: Some("2024-07-18T10:00:00Z".to_owned()),
                mgrs_tile: Some(mgrs_a.clone()),
                cloud_cover: Some(3.0),
            },
            spec: open_spec_a,
        });
    }
    partial_target.configure_temporal_series(
        true,
        SeriesRangePreset::Days90.lookback_days(),
        SeriesRangePreset::Days90.max_epochs(),
    );
    let partial_res = run_zonal_series_job(
        &partial_target,
        "fields.gpkg",
        &poly_table,
        WeightMode::Unweighted,
        AnalyticsMetric::Default,
        &cancel,
        |_| {},
    )
    .expect("off-viewport supplemented current-date zonal");
    assert_eq!(partial_res.epochs.len(), 1);
    assert_eq!(partial_res.rows.len(), 2);
    assert_eq!(partial_res.rows[0].status, EpochRowStatus::Ok);
    assert_eq!(partial_res.rows[1].status, EpochRowStatus::Ok);
    assert!((partial_res.rows[0].stats.mean.expect("Field-A") - 0.5).abs() < 1e-4);
    assert!((partial_res.rows[1].stats.mean.expect("Field-B") - 0.6).abs() < 1e-4);
    {
        let log = discover_log.lock().expect("log");
        assert!(
            log.iter().all(|(t, _, _)| t == &mgrs_b),
            "already-covered viewport tile {mgrs_a} must NOT be re-queried: {log:?}"
        );
        // Every `(tile, year, month)` must be queried at most once (zero duplicate fetches on 45d->120d!).
        let mut counts: HashMap<(String, i32, u8), usize> = HashMap::new();
        for entry in log.iter() {
            *counts.entry(entry.clone()).or_default() += 1;
        }
        assert!(
            counts.values().all(|&c| c == 1),
            "45d -> 120d expansion must reuse already-fetched months without duplicates: {counts:?}"
        );
    }

    // (b) Zoomed-out multi-MGRS `Current Date` compositing (`scenes_b.is_empty()`):
    //     Verify `initial_progress_for_target` emits `Discovering`, and verify per-tile
    //     latest-clear-pass selection composites Tile A (`2024-07-18`) + Tile B (`2024-05-06`)
    //     into ONE `Current Date` stack with zero duplicate month queries!
    discover_log.lock().expect("log").clear();
    let mut zoomed_out_target = base_target;
    zoomed_out_target.configure_temporal_series(
        true,
        SeriesRangePreset::Days90.lookback_days(),
        SeriesRangePreset::Days90.max_epochs(),
    );
    let init_prog = AnalyticsController::initial_progress_for_target(&zoomed_out_target, false);
    assert_eq!(
        init_prog.phase,
        AnalyticsPhase::Discovering,
        "zoomed-out Current Date job must start in Discovering phase"
    );

    let zoomed_res = run_zonal_series_job(
        &zoomed_out_target,
        "fields.gpkg",
        &poly_table,
        WeightMode::Unweighted,
        AnalyticsMetric::Default,
        &cancel,
        |_| {},
    )
    .expect("zoomed-out multi-MGRS current-date zonal");
    assert_eq!(zoomed_res.epochs.len(), 1);
    assert_eq!(zoomed_res.rows.len(), 2);
    assert_eq!(zoomed_res.rows[0].status, EpochRowStatus::Ok);
    assert_eq!(zoomed_res.rows[1].status, EpochRowStatus::Ok);
    assert!((zoomed_res.rows[0].stats.mean.expect("Field-A") - 0.5).abs() < 1e-4);
    assert!((zoomed_res.rows[1].stats.mean.expect("Field-B") - 0.6).abs() < 1e-4);
    assert!(
        zoomed_res.rows[0]
            .scene_id
            .as_deref()
            .is_some_and(|s| s.contains("S2_TILE_A_20240718")),
        "Field-A must use Tile A's 2024-07-18 pass: {:?}",
        zoomed_res.rows[0].scene_id
    );
    assert!(
        zoomed_res.rows[1]
            .scene_id
            .as_deref()
            .is_some_and(|s| s.contains("S2_TILE_B_CLEAR_20240506")),
        "Field-B must use Tile B's 2024-05-06 pass: {:?}",
        zoomed_res.rows[1].scene_id
    );
    {
        let log = discover_log.lock().expect("log");
        // Tile A succeeded in the 45d window (Jun-Jul), so Stage 2 (120d) must NOT query Tile A for Mar-May!
        assert!(
            !log.iter().any(|(t, _, m)| t == &mgrs_a && *m <= 5),
            "Tile A already had a 45d pass and must not be queried for older 120d months: {log:?}"
        );
        let mut counts: HashMap<(String, i32, u8), usize> = HashMap::new();
        for entry in log.iter() {
            *counts.entry(entry.clone()).or_default() += 1;
        }
        assert!(
            counts.values().all(|&c| c == 1),
            "every (tile, month) must be fetched at most once: {counts:?}"
        );
    }

    drop(server);
}
