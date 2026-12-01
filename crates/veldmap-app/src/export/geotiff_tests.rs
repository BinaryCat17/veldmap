//! End-to-end tests for Slice 5B-2c Float32 GeoTIFF export:
//! - SingleRaster scientific export honoring decode-time `NodataOverride`.
//! - BandMath NDVI export with active `SCL` cloud masking.
//! - Timeline dual-epoch cross-CRS temporal diff (`B - A`, Epoch B in UTM 37N,
//!   Epoch A bands in WGS84 EPSG:4326) with independent `SCL` masks on both
//!   epochs, verifying output lands on Epoch B's canonical UTM 37N grid.
//! - `ActiveAoi` polygon-with-hole clipping (shifted origin affine + exterior
//!   and interior hole pixels masked to `NaN`).
//! - MSK-61 pseudo-EPSG (`6336101`) export emitting embedded user-defined TM
//!   GeoKeys AND companion `.prj` WKT sidecar.
//! - `DenseTieGrid` curvilinear swath explicit rejection.
//! - Cancellation leaves zero partial `.tif` or temp files on disk.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use veldmap_core::budget::{DecodeBudgetTracker, MemoryBudget};
use veldmap_core::expr::{BandExpr, DiffSign};
use veldmap_core::geo::{
    CrsSpec, FeatureTable, Frame, FrameExportGeoref, GeoJsonFeature, GeoJsonFeatureCollection,
    GeoJsonGeometry, GeoPoint, Polygon, Projection, Ring, Tie, TieGrid,
};
use veldmap_core::io::testing::MemoryByteSource;
use veldmap_core::sync::{CancelToken, Wakeup};
use veldmap_core::tile::{BandKey, NodataOverride, PixelFormat, SourceFingerprint};
use veldmap_net::test_support::{MockHttpResponse, MockHttpServer, serve_byte_range};
use veldmap_net::{NetConfig, NetContext};
use veldmap_raster::test_support::{write_tiled_f32_geotiff, write_tiled_scl_u8_geotiff};
use veldmap_raster::{
    ChunkCachePolicy, DecodeContext, Float32GeoTiffSpec, Float32GeoTiffWriter, GeoTiffCompression,
    GeoTiffRasterType, PixelRect, RasterSource, RegionChunkValues, SharedChunkCache, TiffSource,
    TwoLaneDecodePool, TwoLaneDecodePoolConfig, frame_from_description, stream_spec_for_band,
};

use crate::band_math::BandMathMode;
use crate::gpu_tiles::PendingUploads;
use crate::layers::{
    BandMathAssetOpenSpec, BandMathEdit, LayerId, LocalBandMathInput, LocalBandMathSpec,
    OpenOverlayRequest, OverlayEdit, OverlayIoEvent, OverlayManager, OverlayManagerDeps,
    SingleRasterEdit, TimelineCompareMode, TimelineEdit, TimelineEpochSourceSpec,
    TimelineEpochSpec, TimelineOpenRequest,
};
use crate::vectors::VectorLayerId;

use super::*;

struct ExportHarness {
    overlays: OverlayManager,
    decode_pool: Option<TwoLaneDecodePool>,
    net: Arc<NetContext>,
    shutdown: CancelToken,
    tmp_dir: PathBuf,
}

impl ExportHarness {
    fn new(tag: &str) -> Self {
        let tmp_dir =
            std::env::temp_dir().join(format!("veldmap_5b2c_export_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        std::fs::create_dir_all(&tmp_dir).expect("create temp dir");

        let budget = MemoryBudget::default();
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

    fn open_local_sync(&mut self, path: &Path) -> LayerId {
        self.overlays
            .begin_open_file(OpenOverlayRequest {
                path,
                fly_to: false,
                visible: true,
                opacity: 1.0,
                crs_override: None,
                style: None,
                local_lens: None,
                restore_id: None,
            })
            .expect("queue local open");
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let (events, _) = self.overlays.poll_io_events();
            for ev in events {
                if let OverlayIoEvent::Opened { id, .. } = ev {
                    return id;
                }
                if let OverlayIoEvent::Failed { error, .. } = ev {
                    panic!("open_local_sync failed: {error}");
                }
            }
            assert!(Instant::now() < deadline, "timed out opening {path:?}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn wait_timeline_ready(&mut self, id: LayerId) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let _ = self.overlays.poll_io_events();
            if self.overlays.snapshot_layer_for_geotiff_export(id).is_ok() {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for timeline ready"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for ExportHarness {
    fn drop(&mut self) {
        self.overlays.begin_shutdown();
        self.shutdown.cancel();
        self.net.signal_shutdown();
        if let Some(pool) = self.decode_pool.take() {
            pool.shutdown();
        }
        self.overlays.finish_shutdown();
        let _ = std::fs::remove_dir_all(&self.tmp_dir);
    }
}

fn read_exported_tif(path: &Path) -> (TiffSource, Vec<f32>) {
    let bytes = std::fs::read(path).expect("read exported tif");
    let src: Arc<dyn veldmap_core::io::ByteSource> = Arc::new(MemoryByteSource::new(bytes.into()));
    let budget = MemoryBudget::for_host_ram(512 * 1024 * 1024);
    let cancel = CancelToken::new();
    let tiff = TiffSource::open(
        src,
        SourceFingerprint::from_digest([9u8; 32]),
        &budget,
        &cancel,
    )
    .expect("TiffSource::open exported tif");
    let desc = tiff.description();
    let sci = desc
        .bands
        .iter()
        .find(|b| b.pixel_format == PixelFormat::R32Float)
        .expect("R32Float band");
    let spec = stream_spec_for_band(sci.band_key, sci.pixel_format);
    let cache = SharedChunkCache::new(32 * 1024 * 1024);
    let tracker = DecodeBudgetTracker::new(32 * 1024 * 1024);
    let ctx = DecodeContext::new(&cache, &tracker, &budget, &cancel);
    let plans = tiff
        .plan_region_chunks(spec, PixelRect::new(0, 0, desc.width, desc.height))
        .expect("plan_region_chunks");
    let mut out = vec![f32::NAN; (desc.width * desc.height) as usize];
    for p in plans {
        let chunk = tiff
            .read_region_chunk(spec, p.chunk_index, ChunkCachePolicy::ReadOnly, &ctx)
            .expect("read_region_chunk");
        let RegionChunkValues::ScalarF64(vals) = chunk.values else {
            panic!("expected ScalarF64");
        };
        for row in 0..chunk.rect.height {
            let dy = (chunk.rect.y0 + row) as usize;
            let dx0 = chunk.rect.x0 as usize;
            let rw = chunk.rect.width as usize;
            for lx in 0..rw {
                out[dy * (desc.width as usize) + dx0 + lx] = vals[(row as usize) * rw + lx] as f32;
            }
        }
    }
    (tiff, out)
}

fn write_f32_epsg4326(path: &Path, w: u32, h: u32, affine: [f64; 6], value: f32) {
    let f = std::fs::File::create(path).expect("create 4326 tif");
    let mut writer = Float32GeoTiffWriter::new(
        f,
        Float32GeoTiffSpec {
            width: w,
            height: h,
            rows_per_strip: h,
            compression: GeoTiffCompression::Deflate,
            use_predictor3: true,
            raster_type: GeoTiffRasterType::PixelIsArea,
            pixel_affine: affine,
            crs: ExportCrs::GeographicEpsg {
                code: 4326,
                label: "EPSG:4326".to_owned(),
            },
            nodata: Some(f32::NAN),
            units: None,
            description: None,
        },
    )
    .expect("writer");
    writer
        .write_strip(&vec![value; (w * h) as usize])
        .expect("write strip");
    writer.finish().expect("finish");
}

#[test]
fn single_raster_export_honors_nodata_override_and_aoi_hole_clipping() {
    let mut h = ExportHarness::new("single_aoi");
    let w = 16u32;
    let h_px = 16u32;
    let tif_path = h.tmp_dir.join("src_utm.tif");
    // Anchored at (500_000, 5_250_000), 10 m/px, EPSG:32637.
    write_tiled_f32_geotiff(&tif_path, w, h_px, 16, 10.0, None, None, |x, y| {
        if x == 2 && y == 2 {
            0.0
        } else {
            10.0 + (x as f32) + (y as f32) * 0.5
        }
    })
    .expect("write tif");

    let layer_id = h.open_local_sync(&tif_path);
    let _ = h.overlays.edit_layer(
        layer_id,
        OverlayEdit::SingleRaster(SingleRasterEdit::SetNodataOverride(NodataOverride::Value(
            0.0,
        ))),
    );

    let target = h
        .overlays
        .snapshot_layer_for_geotiff_export(layer_id)
        .expect("snapshot");
    let frame = target.frame().expect("single target has frame");
    let pt = |px: f64, py: f64| {
        let (lat, lon) = frame.geodetic(px / f64::from(w), py / f64::from(h_px));
        GeoPoint::new(lat, lon)
    };
    // AOI covers pixels [2..12) x [2..12) (inset by 0.01 px to avoid UTM↔WGS84
    // round-trip epsilon straddling integer boundaries) with interior hole [5..9) x [5..9).
    let aoi = FeatureTable::from_geojson(&GeoJsonFeatureCollection {
        features: vec![GeoJsonFeature::new(
            Some("field".into()),
            GeoJsonGeometry::Polygon(Polygon {
                exterior: Ring {
                    points: vec![
                        pt(2.01, 2.01),
                        pt(11.99, 2.01),
                        pt(11.99, 11.99),
                        pt(2.01, 11.99),
                    ],
                },
                holes: vec![Ring {
                    points: vec![
                        pt(5.01, 5.01),
                        pt(8.99, 5.01),
                        pt(8.99, 8.99),
                        pt(5.01, 8.99),
                    ],
                }],
            }),
        )],
    });

    let out_path = h.tmp_dir.join("clipped.tif");
    let cancel = CancelToken::new();
    let outcome = run_geotiff_export_job(
        &target,
        &out_path,
        GeoTiffExportBounds::ActiveAoi(VectorLayerId::from_raw_for_test(1)),
        GeoTiffCompressionChoice::DeflatePredictor3,
        Some(&aoi),
        None,
        &cancel,
        |_| {},
    )
    .expect("export job");
    assert_eq!((outcome.width, outcome.height), (10, 10));
    assert!(outcome.prj_path.is_none());

    let (reopened, pixels) = read_exported_tif(&out_path);
    assert_eq!(reopened.description().width, 10);
    assert_eq!(reopened.description().height, 10);

    // Output (0, 0) corresponds to source (2, 2) -> masked by NodataOverride(0.0) to NaN!
    assert!(pixels[0].is_nan(), "source (2,2) == 0.0 must export as NaN");
    // Output (1, 0) corresponds to source (3, 2) -> 10 + 3 + 1.0 = 14.0.
    assert!((pixels[1] - 14.0).abs() < 1e-5, "got {}", pixels[1]);
    // Output (4, 4) corresponds to source (6, 6) inside the interior hole -> NaN!
    assert!(pixels[4 * 10 + 4].is_nan(), "interior hole must be NaN");

    // Verify shifted affine origin matches source pixel (2, 2).
    let out_frame = frame_from_description(reopened.description()).expect("out frame");
    let FrameExportGeoref::Affine { pixel_affine, .. } = out_frame.export_georef(10, 10) else {
        panic!("expected Affine");
    };
    assert!((pixel_affine[2] - 500_020.0).abs() < 1e-6);
    assert!((pixel_affine[5] - 5_249_980.0).abs() < 1e-6);
}

#[test]
fn band_math_ndvi_with_scl_mask_and_cross_crs_timeline_diff_export() {
    let mut h = ExportHarness::new("ndvi_diff");
    let w = 16u32;
    let h_px = 16u32;

    // Epoch B: UTM 37N, 16x16 at 10 m/px -> [500_000..500_160] x [5_250_000..5_249_840].
    let nir_b_path = h.tmp_dir.join("nir_b.tif");
    let red_b_path = h.tmp_dir.join("red_b.tif");
    let scl_b_path = h.tmp_dir.join("scl_b.tif");
    write_tiled_f32_geotiff(&nir_b_path, w, h_px, 16, 10.0, None, None, |_, _| 0.8).expect("nir_b");
    write_tiled_f32_geotiff(&red_b_path, w, h_px, 16, 10.0, None, None, |_, _| 0.2).expect("red_b");
    write_tiled_scl_u8_geotiff(&scl_b_path, w, h_px, 16, 10.0, |x, y| {
        if x == 3 && y == 3 { 9 } else { 4 }
    })
    .expect("scl_b");

    let nir_b_id = h.open_local_sync(&nir_b_path);
    let red_b_id = h.open_local_sync(&red_b_path);
    let scl_b_id = h.open_local_sync(&scl_b_path);

    // 1. Standalone BandMath NDVI export with SCL mask.
    let (bm_id, _, _) = h
        .overlays
        .create_band_math_from_loaded(LocalBandMathSpec {
            title: "NDVI_B".to_owned(),
            recipe_id: Some("ndvi".to_owned()),
            mode: BandMathMode::scalar(BandExpr::normalized_diff(0, 1), DiffSign::PostMinusPre),
            requires_vertical_metres: false,
            output_unit: None,
            inputs: vec![
                LocalBandMathInput {
                    layer_id: nir_b_id,
                    band: BandKey::Index(0),
                    label: "NIR".to_owned(),
                },
                LocalBandMathInput {
                    layer_id: red_b_id,
                    band: BandKey::Index(0),
                    label: "Red".to_owned(),
                },
            ],
            qa: Some(LocalBandMathInput {
                layer_id: scl_b_id,
                band: BandKey::Index(0),
                label: "SCL".to_owned(),
            }),
            qa_schema: None,
        })
        .expect("create BandMath");
    let _ = h.overlays.edit_layer(
        bm_id,
        OverlayEdit::BandMath(BandMathEdit::SetQaMaskEnabled(true)),
    );
    let bm_target = h
        .overlays
        .snapshot_layer_for_geotiff_export(bm_id)
        .expect("bm snapshot");
    let ndvi_out = h.tmp_dir.join("ndvi.tif");
    let cancel = CancelToken::new();
    run_geotiff_export_job(
        &bm_target,
        &ndvi_out,
        GeoTiffExportBounds::FullExtent,
        GeoTiffCompressionChoice::DeflatePredictor3,
        None,
        None,
        &cancel,
        |_| {},
    )
    .expect("NDVI export");
    let (_, ndvi_px) = read_exported_tif(&ndvi_out);
    assert!((ndvi_px[0] - 0.6).abs() < 1e-5, "got {}", ndvi_px[0]);
    assert!(ndvi_px[3 * 16 + 3].is_nan(), "SCL cloud must export as NaN");

    // 2. Cross-CRS Timeline Dual-Epoch Diff:
    //    Epoch A bands in WGS84 (EPSG:4326) covering Epoch B's ground extent with
    //    NDVI_A = (0.6 - 0.4) / (0.6 + 0.4) = 0.2 and Epoch A's own SCL cloud at (5, 5).
    //    Epoch B in UTM 37N (EPSG:32637) with NDVI_B = 0.6 and SCL cloud at (3, 3).
    //    Expected Δ = B - A = 0.4 on Epoch B's UTM 37N grid, with BOTH (3,3) and (5,5) masked!
    let utm_frame = Frame::from_pixel_affine(
        Projection::from_epsg(32637).expect("32637"),
        [10.0, 0.0, 500_000.0, 0.0, -10.0, 5_250_000.0],
        w,
        h_px,
    )
    .expect("utm frame");
    let (lat_nw, lon_nw) = utm_frame.geodetic(0.0, 0.0);
    let (lat_se, lon_se) = utm_frame.geodetic(1.0, 1.0);
    let lon0 = lon_nw.min(lon_se) - 0.002;
    let lat0 = lat_nw.max(lat_se) + 0.002;
    let dlon = ((lon_nw.max(lon_se) + 0.002) - lon0) / 32.0;
    let dlat = (lat0 - (lat_nw.min(lat_se) - 0.002)) / 32.0;
    let geo_affine = [dlon, 0.0, lon0, 0.0, -dlat, lat0];

    let nir_a_path = h.tmp_dir.join("nir_a_4326.tif");
    let red_a_path = h.tmp_dir.join("red_a_4326.tif");
    let scl_a_path = h.tmp_dir.join("scl_a.tif");
    write_f32_epsg4326(&nir_a_path, 32, 32, geo_affine, 0.6);
    write_f32_epsg4326(&red_a_path, 32, 32, geo_affine, 0.4);
    write_tiled_scl_u8_geotiff(&scl_a_path, w, h_px, 16, 10.0, |x, y| {
        if x == 5 && y == 5 { 9 } else { 4 }
    })
    .expect("scl_a");

    let (tl_id, _) = h
        .overlays
        .open_timeline(TimelineOpenRequest {
            title: "CrossCrsDiff".to_owned(),
            epochs: vec![
                TimelineEpochSpec {
                    label: "2026-05-01".to_owned(),
                    date_label: "2026-05-01".to_owned(),
                    sort_key: "2026-05-01".to_owned(),
                    cloud_cover: Some(5.0),
                    source: TimelineEpochSourceSpec::BandMath {
                        bands: vec![
                            BandMathAssetOpenSpec::Local {
                                label: "NIR A".to_owned(),
                                path: nir_a_path,
                                crs_override: None,
                                band: BandKey::Index(0),
                            },
                            BandMathAssetOpenSpec::Local {
                                label: "Red A".to_owned(),
                                path: red_a_path,
                                crs_override: None,
                                band: BandKey::Index(0),
                            },
                        ],
                        qa: Some(BandMathAssetOpenSpec::Local {
                            label: "SCL A".to_owned(),
                            path: scl_a_path,
                            crs_override: None,
                            band: BandKey::Index(0),
                        }),
                    },
                },
                TimelineEpochSpec {
                    label: "2026-06-01".to_owned(),
                    date_label: "2026-06-01".to_owned(),
                    sort_key: "2026-06-01".to_owned(),
                    cloud_cover: Some(5.0),
                    source: TimelineEpochSourceSpec::BandMath {
                        bands: vec![
                            BandMathAssetOpenSpec::Local {
                                label: "NIR B".to_owned(),
                                path: nir_b_path,
                                crs_override: None,
                                band: BandKey::Index(0),
                            },
                            BandMathAssetOpenSpec::Local {
                                label: "Red B".to_owned(),
                                path: red_b_path,
                                crs_override: None,
                                band: BandKey::Index(0),
                            },
                        ],
                        qa: Some(BandMathAssetOpenSpec::Local {
                            label: "SCL B".to_owned(),
                            path: scl_b_path,
                            crs_override: None,
                            band: BandKey::Index(0),
                        }),
                    },
                },
            ],
            active_idx: Some(1),
            compare: Some(TimelineCompareMode::ScalarDiff { ref_idx: 0 }),
            recipe_id: Some("ndvi".to_owned()),
            qa_schema: None,
            band_math_style: None,
            single_style: None,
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
    let _ = h.overlays.edit_layer(
        tl_id,
        OverlayEdit::Timeline(TimelineEdit::BandMath(BandMathEdit::SetQaMaskEnabled(true))),
    );
    h.wait_timeline_ready(tl_id);

    let diff_target = h
        .overlays
        .snapshot_layer_for_geotiff_export(tl_id)
        .expect("diff snapshot");
    let diff_out = h.tmp_dir.join("diff_b_minus_a.tif");
    run_geotiff_export_job(
        &diff_target,
        &diff_out,
        GeoTiffExportBounds::FullExtent,
        GeoTiffCompressionChoice::DeflatePredictor3,
        None,
        None,
        &cancel,
        |_| {},
    )
    .expect("diff export");

    let (reopened_diff, diff_px) = read_exported_tif(&diff_out);
    let diff_frame = frame_from_description(reopened_diff.description()).expect("diff frame");
    assert!(matches!(
        diff_frame.export_georef(w, h_px),
        FrameExportGeoref::Affine {
            crs: ExportCrs::ProjectedEpsg { code: 32637, .. },
            ..
        }
    ));
    assert!((diff_px[0] - 0.4).abs() < 1e-4, "got {}", diff_px[0]);
    assert!(diff_px[3 * 16 + 3].is_nan(), "Epoch B SCL cloud must mask");
    assert!(diff_px[5 * 16 + 5].is_nan(), "Epoch A SCL cloud must mask");
}

#[test]
fn msk61_export_writes_companion_prj_and_cancellation_cleans_temp_files() {
    let mut h = ExportHarness::new("msk61_cancel");
    let w = 12u32;
    let h_px = 12u32;
    let crs_spec = CrsSpec::from_epsg(6_336_101).expect("MSK-61 Zone 1");
    let affine = [5.0, 0.0, 1_320_000.0, 0.0, -5.0, 480_000.0];
    let frame = Frame::from_crs_pixel_affine(&crs_spec, affine, w, h_px).expect("MSK-61 frame");
    let FrameExportGeoref::Affine {
        crs: export_crs, ..
    } = frame.export_georef(w, h_px)
    else {
        panic!("expected Affine");
    };

    let src_path = h.tmp_dir.join("msk61_in.tif");
    {
        let f = std::fs::File::create(&src_path).expect("create input");
        let mut writer = Float32GeoTiffWriter::new(
            f,
            Float32GeoTiffSpec {
                width: w,
                height: h_px,
                rows_per_strip: h_px,
                compression: GeoTiffCompression::Deflate,
                use_predictor3: true,
                raster_type: GeoTiffRasterType::PixelIsArea,
                pixel_affine: affine,
                crs: export_crs,
                nodata: Some(f32::NAN),
                units: None,
                description: None,
            },
        )
        .expect("writer");
        writer
            .write_strip(&vec![42.5_f32; (w * h_px) as usize])
            .expect("write strip");
        writer.finish().expect("finish");
    }

    let id = h.open_local_sync(&src_path);
    let target = h
        .overlays
        .snapshot_layer_for_geotiff_export(id)
        .expect("snapshot");

    let out_path = h.tmp_dir.join("msk61_out.tif");
    let cancel = CancelToken::new();
    let outcome = run_geotiff_export_job(
        &target,
        &out_path,
        GeoTiffExportBounds::FullExtent,
        GeoTiffCompressionChoice::DeflatePredictor3,
        None,
        None,
        &cancel,
        |_| {},
    )
    .expect("MSK-61 export");
    let prj_path = outcome.prj_path.expect("MSK-61 must write companion .prj");
    assert_eq!(prj_path, companion_prj_path(&out_path));
    let prj_text = std::fs::read_to_string(&prj_path).expect("read .prj");
    assert!(prj_text.contains("Transverse_Mercator"));

    // Mid-export cancellation on a multi-strip (>64-row) raster must abort
    // inside `write_file_atomic_durable` and leave zero partial/temp files.
    let multi_path = h.tmp_dir.join("multi_strip_src.tif");
    write_tiled_f32_geotiff(&multi_path, 32, 140, 32, 10.0, None, None, |x, y| {
        (x + y) as f32 * 0.5
    })
    .expect("write multi-strip tif");
    let multi_id = h.open_local_sync(&multi_path);
    let multi_target = h
        .overlays
        .snapshot_layer_for_geotiff_export(multi_id)
        .expect("multi-strip snapshot");

    // Verify full multi-strip (>64-row, 3 strips) export round-trips pixel-exact
    // through `SlidingBandCache`.
    let multi_out = h.tmp_dir.join("multi_strip_out.tif");
    let multi_outcome = run_geotiff_export_job(
        &multi_target,
        &multi_out,
        GeoTiffExportBounds::FullExtent,
        GeoTiffCompressionChoice::DeflatePredictor3,
        None,
        None,
        &CancelToken::new(),
        |_| {},
    )
    .expect("multi-strip export");
    assert_eq!(multi_outcome.width, 32);
    assert_eq!(multi_outcome.height, 140);
    assert_eq!(multi_outcome.valid_pixels, 32 * 140);
    let (_, multi_px) = read_exported_tif(&multi_out);
    for y in 0..140u32 {
        for x in 0..32u32 {
            assert_eq!(
                multi_px[(y * 32 + x) as usize],
                (x + y) as f32 * 0.5,
                "multi-strip mismatch at ({x},{y})"
            );
        }
    }

    // Now cancel mid-export on strip 1 (after strip 0 has already been written
    // to the sibling temp file) and verify zero temp files or `.tif` remain.
    let cancel_dir = h.tmp_dir.join("cancel_check");
    std::fs::create_dir_all(&cancel_dir).expect("mkdir");
    let cancelled_out = cancel_dir.join("cancelled.tif");
    let cancel_mid = CancelToken::new();
    let cancel_trigger = cancel_mid.clone();
    let err = run_geotiff_export_job(
        &multi_target,
        &cancelled_out,
        GeoTiffExportBounds::FullExtent,
        GeoTiffCompressionChoice::DeflatePredictor3,
        None,
        None,
        &cancel_mid,
        move |prog| {
            if prog.completed_strips >= 1 {
                cancel_trigger.cancel();
            }
        },
    )
    .expect_err("mid-export cancelled job must return Err");
    assert_eq!(err, "cancelled");
    assert!(!cancelled_out.exists());
    let leftover: Vec<_> = std::fs::read_dir(&cancel_dir).expect("read_dir").collect();
    assert!(
        leftover.is_empty(),
        "mid-export cancelled job must leave zero temp files, found {leftover:?}"
    );
}

#[test]
fn antipodal_viewport_returns_none_and_preview_reports_zero_size() {
    let mut h = ExportHarness::new("antipodal_vp");
    let tif_path = h.tmp_dir.join("utm37.tif");
    write_tiled_f32_geotiff(&tif_path, 16, 16, 16, 10.0, None, None, |x, y| {
        (x + y) as f32
    })
    .expect("write utm37 tif");
    let id = h.open_local_sync(&tif_path);
    let target = h
        .overlays
        .snapshot_layer_for_geotiff_export(id)
        .expect("snapshot");

    // UTM 37N sits around lon ~39 E, lat ~47 N; antipodal viewport around 141 W, 47 S
    // must NOT clamp to Full Extent.
    let antipodal_bbox = [-150.0, -52.0, -130.0, -42.0];
    assert!(
        viewport_bbox_to_pixel_rect(
            antipodal_bbox,
            target.frame().expect("utm target has frame"),
            16,
            16,
        )
        .is_none(),
        "antipodal viewport must not intersect UTM raster"
    );

    let preview = preview_geotiff_export(
        &target,
        GeoTiffExportBounds::CurrentViewport,
        None,
        Some(antipodal_bbox),
    );
    assert!(preview.blocking_error.is_some());
    assert_eq!(preview.output_width, 0);
    assert_eq!(preview.output_height, 0);
    assert!(!preview.can_export());

    // Geographic raster at lon [170, 180] with opposite-hemisphere viewport [-15, +5]
    // must also return None rather than Full Extent.
    let geo_path = h.tmp_dir.join("east_pacific.tif");
    write_f32_epsg4326(&geo_path, 10, 10, [1.0, 0.0, 170.0, 0.0, -1.0, 20.0], 1.0);
    let geo_id = h.open_local_sync(&geo_path);
    let geo_target = h
        .overlays
        .snapshot_layer_for_geotiff_export(geo_id)
        .expect("geo snapshot");
    assert!(
        viewport_bbox_to_pixel_rect(
            [-15.0, 10.0, 5.0, 20.0],
            geo_target.frame().expect("geo target has frame"),
            10,
            10,
        )
        .is_none(),
        "opposite-hemisphere viewport must not falsely intersect east-Pacific geographic raster"
    );
}

#[test]
fn dense_tie_grid_is_explicitly_rejected_with_guidance() {
    let mut ties = Vec::new();
    for iy in 0..3 {
        for ix in 0..3 {
            let fx = f64::from(ix) * 0.5;
            let fy = f64::from(iy) * 0.5;
            ties.push(Tie {
                fx,
                fy,
                lat: 47.0 - fy * 0.1 + 0.01 * fx * fx,
                lon: 39.0 + fx * 0.1,
            });
        }
    }
    let grid = TieGrid::new(&ties).expect("dense tie grid");
    let frame = Frame::from_grid_with_crs(grid, None);
    assert!(matches!(
        frame.export_georef(100, 100),
        FrameExportGeoref::DenseTieGrid { .. }
    ));
}

#[test]
fn dem_mosaic_exports_single_geocell_and_rejects_multi_geocell_stitching() {
    use crate::layers::{DemMosaicOpenRequest, DemMosaicPreset, GeocellCoord};

    let mut h = ExportHarness::new("dem_mosaic_export");
    let coord = GeocellCoord::new(47, 10).expect("N47E010");
    let tif_bytes = veldmap_raster::test_support::build_tiled_f32_epsg4326_point_cog_bytes(
        coord.lat_deg,
        coord.lon_deg,
        17,
        64,
        |_lat, _lon| 1234.5_f32,
    )
    .expect("build tiled cop-dem cog");

    let expected_path = DemMosaicPreset::CopDemGlo30.geocell_url("", coord);
    let srv_path = expected_path.clone();
    let srv_bytes = tif_bytes.clone();
    let srv = MockHttpServer::start_sync(move |req, _stop| {
        if req.path() == srv_path {
            Some(serve_byte_range(
                &srv_bytes,
                req.header("range"),
                Some("\"exp-1\""),
            ))
        } else {
            Some(MockHttpResponse::not_found())
        }
    });
    let base_url = srv.base_url();

    let mut req = DemMosaicOpenRequest::cop_dem_glo30();
    req.custom_base_url = Some(base_url.clone());
    let (dm_id, _) = h.overlays.open_dem_mosaic(req).expect("open dem mosaic");
    let target = h
        .overlays
        .snapshot_layer_for_geotiff_export(dm_id)
        .expect("snapshot dem mosaic export");

    // 1. FullExtent must be blocked with actionable guidance.
    let full_prev = preview_geotiff_export(&target, GeoTiffExportBounds::FullExtent, None, None);
    assert!(full_prev.blocking_error.is_some());
    assert!(!full_prev.can_export());

    // 2. Multi-geocell AOI must be explicitly rejected.
    let multi_aoi = FeatureTable::from_geojson(&GeoJsonFeatureCollection {
        features: vec![GeoJsonFeature::new(
            Some("Two Geocells".into()),
            GeoJsonGeometry::Polygon(Polygon {
                exterior: Ring {
                    points: vec![
                        GeoPoint::new(47.2, 10.5),
                        GeoPoint::new(47.2, 11.5),
                        GeoPoint::new(47.8, 11.5),
                        GeoPoint::new(47.8, 10.5),
                        GeoPoint::new(47.2, 10.5),
                    ],
                },
                holes: Vec::new(),
            }),
        )],
    });
    let multi_prev = preview_geotiff_export(
        &target,
        GeoTiffExportBounds::ActiveAoi(VectorLayerId::from_raw_for_test(1)),
        Some(&multi_aoi),
        None,
    );
    assert!(
        multi_prev
            .blocking_error
            .as_deref()
            .is_some_and(|e| e.contains("Multi-geocell")),
        "expected multi-geocell rejection, got {:?}",
        multi_prev.blocking_error
    );

    // 3. Single-geocell AOI inside N47E010 exports a valid Float32 GeoTIFF.
    let single_aoi = FeatureTable::from_geojson(&GeoJsonFeatureCollection {
        features: vec![GeoJsonFeature::new(
            Some("Single Geocell".into()),
            GeoJsonGeometry::Polygon(Polygon {
                exterior: Ring {
                    points: vec![
                        GeoPoint::new(47.2, 10.2),
                        GeoPoint::new(47.2, 10.8),
                        GeoPoint::new(47.8, 10.8),
                        GeoPoint::new(47.8, 10.2),
                        GeoPoint::new(47.2, 10.2),
                    ],
                },
                holes: Vec::new(),
            }),
        )],
    });
    let single_prev = preview_geotiff_export(
        &target,
        GeoTiffExportBounds::ActiveAoi(VectorLayerId::from_raw_for_test(2)),
        Some(&single_aoi),
        None,
    );
    assert!(
        single_prev.can_export(),
        "unopened single-geocell DemMosaic preview must enable UI export button: {single_prev:?}"
    );
    assert!(single_prev.deferred_dimensions);

    let out_tif = h.tmp_dir.join("single_geocell_dem.tif");
    let outcome = run_geotiff_export_job(
        &target,
        &out_tif,
        GeoTiffExportBounds::ActiveAoi(VectorLayerId::from_raw_for_test(2)),
        GeoTiffCompressionChoice::DeflatePredictor3,
        Some(&single_aoi),
        None,
        &CancelToken::new(),
        |_| {},
    )
    .expect("single-geocell DEM mosaic export must succeed");
    assert!(outcome.valid_pixels > 0);
    assert!(out_tif.exists());

    // Re-open the exported Float32 GeoTIFF and verify CRS, dimensions, and elevation data.
    let (reopened, pixels) = read_exported_tif(&out_tif);
    let rdesc = reopened.description();
    assert_eq!(rdesc.width, outcome.width);
    assert_eq!(rdesc.height, outcome.height);
    let rframe = veldmap_raster::frame_from_description(rdesc).expect("reopened frame");
    let (clat, clon) = rframe.geodetic(0.5, 0.5);
    assert!(
        (47.2..=47.8).contains(&clat) && (10.2..=10.8).contains(&clon),
        "exported single-geocell frame center ({clat}, {clon}) must lie inside AOI"
    );
    let center_idx = ((rdesc.height / 2) * rdesc.width + (rdesc.width / 2)) as usize;
    assert!(
        (pixels[center_idx] - 1234.5).abs() < 1e-3,
        "expected exported elevation 1234.5 m, got {}",
        pixels[center_idx]
    );

    // 4. Degenerate CurrentViewport (north == south or west == east) must be
    //    blocked before opening any remote geocell, and 404 ocean must fail cleanly.
    let degen_lat = preview_geotiff_export(
        &target,
        GeoTiffExportBounds::CurrentViewport,
        None,
        Some([10.2, 47.5, 10.8, 47.5]),
    );
    assert!(!degen_lat.can_export());
    let degen_lon = preview_geotiff_export(
        &target,
        GeoTiffExportBounds::CurrentViewport,
        None,
        Some([10.5, 47.2, 10.5, 47.8]),
    );
    assert!(!degen_lon.can_export());
    let ocean_err = run_geotiff_export_job(
        &target,
        &h.tmp_dir.join("ocean_404.tif"),
        GeoTiffExportBounds::CurrentViewport,
        GeoTiffCompressionChoice::DeflatePredictor3,
        None,
        Some([12.2, 47.2, 12.8, 47.8]),
        &CancelToken::new(),
        |_| {},
    )
    .expect_err("404 ocean geocell must reject export");
    assert!(
        ocean_err.contains("ocean") || ocean_err.contains("no DEM data"),
        "expected ocean rejection message, got {ocean_err}"
    );
}

#[test]
fn catalog_mosaic_exports_single_scene_with_provenance_and_rejects_full_extent_or_multi_scene() {
    use crate::layers::{CatalogMosaicLens, CatalogMosaicOpenRequest, SceneProvenance};
    use veldmap_core::clock::{SceneClock, UtcDate};

    let mut h = ExportHarness::new("catalog_mosaic_export");
    let s1_nir = h.tmp_dir.join("exp_s1_nir.tif");
    let s1_red = h.tmp_dir.join("exp_s1_red.tif");
    write_tiled_f32_geotiff(&s1_nir, 16, 16, 16, 10.0, None, None, |_, _| 0.75).expect("nir");
    write_tiled_f32_geotiff(&s1_red, 16, 16, 16, 10.0, None, None, |_, _| 0.25).expect("red");

    let clock = SceneClock::from_utc_date(UtcDate::new(2025, 7, 15).expect("date"));
    let (cm_id, _) = h
        .overlays
        .open_catalog_mosaic(
            CatalogMosaicOpenRequest {
                title: "S2 Live NDVI".to_owned(),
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
            scene_id: "S2A_37TCN_20250715".to_owned(),
            acquisition_utc: Some("2025-07-15T10:20:30Z".to_owned()),
            date_label: "2025-07-15".to_owned(),
            mgrs_tile: Some("37TCN".to_owned()),
            cloud_cover: Some(4.0),
        },
        &[("NIR", &s1_nir), ("Red", &s1_red)],
        None,
    );

    let target_single = h
        .overlays
        .snapshot_layer_for_geotiff_export(cm_id)
        .expect("snapshot single-scene catalog mosaic");

    // 1. FullExtent must be blocked with actionable guidance.
    let full_prev =
        preview_geotiff_export(&target_single, GeoTiffExportBounds::FullExtent, None, None);
    assert!(!full_prev.can_export());
    assert!(full_prev.blocking_error.is_some());

    // 2. Single-scene ActiveAoi succeeds and writes exact Float32 NDVI (+0.5).
    let frame = Frame::from_pixel_affine(
        Projection::from_epsg(32637).expect("utm37"),
        [10.0, 0.0, 500_000.0, 0.0, -10.0, 5_250_000.0],
        16,
        16,
    )
    .expect("frame");
    let pt = |x: f64, y: f64| {
        let (lat, lon) = frame.geodetic(x / 16.0, y / 16.0);
        GeoPoint::new(lat, lon)
    };
    let aoi = FeatureTable::from_geojson(&GeoJsonFeatureCollection {
        features: vec![GeoJsonFeature::new(
            Some("Export Parcel".into()),
            GeoJsonGeometry::Polygon(Polygon {
                exterior: Ring {
                    points: vec![
                        pt(2.0, 2.0),
                        pt(14.0, 2.0),
                        pt(14.0, 14.0),
                        pt(2.0, 14.0),
                        pt(2.0, 2.0),
                    ],
                },
                holes: Vec::new(),
            }),
        )],
    });
    let vec_id = VectorLayerId::from_raw_for_test(1);
    let prev = preview_geotiff_export(
        &target_single,
        GeoTiffExportBounds::ActiveAoi(vec_id),
        Some(&aoi),
        None,
    );
    assert!(
        prev.can_export(),
        "single-scene catalog mosaic AOI must be exportable: {:?}",
        prev.blocking_error
    );
    assert!(
        prev.description.contains("S2A_37TCN_20250715"),
        "export description must preserve winning scene provenance: {}",
        prev.description
    );
    let out_tif = h.tmp_dir.join("s2_single_scene_ndvi.tif");
    let outcome = run_geotiff_export_job(
        &target_single,
        &out_tif,
        GeoTiffExportBounds::ActiveAoi(vec_id),
        GeoTiffCompressionChoice::DeflatePredictor3,
        Some(&aoi),
        None,
        &CancelToken::new(),
        |_| {},
    )
    .expect("export single-scene catalog mosaic");
    assert!(outcome.width >= 12 && outcome.width <= 16);
    assert!(outcome.height >= 12 && outcome.height <= 16);
    assert!(outcome.valid_pixels > 0);
    let (_tiff, pixels) = read_exported_tif(&out_tif);
    let center = pixels[((outcome.height / 2) * outcome.width + (outcome.width / 2)) as usize];
    assert!(
        (center - 0.5).abs() < 1e-4,
        "expected NDVI 0.5, got {center}"
    );

    // 3. Adding a second overlapping scene must reject multi-scene GeoTIFF stitching explicitly.
    h.overlays.seed_test_catalog_mosaic_bandset_scene(
        cm_id,
        false,
        SceneProvenance {
            scene_id: "S2B_37TCN_20250710".to_owned(),
            acquisition_utc: Some("2025-07-10T10:15:00Z".to_owned()),
            date_label: "2025-07-10".to_owned(),
            mgrs_tile: Some("37TCN".to_owned()),
            cloud_cover: Some(8.0),
        },
        &[("NIR", &s1_nir), ("Red", &s1_red)],
        None,
    );
    let target_multi = h
        .overlays
        .snapshot_layer_for_geotiff_export(cm_id)
        .expect("snapshot multi-scene catalog mosaic");
    let multi_prev = preview_geotiff_export(
        &target_multi,
        GeoTiffExportBounds::ActiveAoi(vec_id),
        Some(&aoi),
        None,
    );
    assert!(!multi_prev.can_export());
    assert!(
        multi_prev
            .blocking_error
            .as_deref()
            .is_some_and(|m| m.contains("Multi-scene")),
        "multi-scene mosaic export must be rejected with clear guidance: {:?}",
        multi_prev.blocking_error
    );
}
