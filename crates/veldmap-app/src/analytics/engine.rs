//! Off-UI-thread analytical scan engine driving zoom-invariant 1D pixel
//! time-series and multi-polygon AOI zonal statistics over local rasters,
//! Band Math recipes, remote HTTP Range COGs, and multi-temporal `Timeline`
//! layers.
//!
//! ## Safety & Memory Invariants
//! - Never holds more than one `RemotePin` at a time and caps each remote
//!   prefetch batch to `<= PrefetchBudget::cap_bytes() / 2`, preventing
//!   `InvalidInput` rejections and `PrefetchBudget` deadlocks with live
//!   viewport streaming.
//! - Streams unopened `Timeline` epochs sequentially using the workspace
//!   `scope_epoch` and cloned `StacItemFlightCache`, dropping each epoch's
//!   remote prefetcher handles immediately after scanning without mutating
//!   `LayerStack` or thrashing the interactive 6-epoch GPU LRU.
//! - Retries HTTP `401`/`403` mid-scan range failures at most once per epoch
//!   via origin-fenced STAC refresh, and records partial-failure rows rather
//!   than discarding successful epochs.

use std::sync::Arc;

use veldmap_core::geo::{
    Frame, FrameExportGeoref, GeoJsonFeatureCollection, GeoJsonGeometry, GeoPoint, polygon_area_m2,
    resolve_feature_ids, wgs84_to_mgrs_tile,
};
use veldmap_core::sync::CancelToken;
use veldmap_core::tile::sample_terrain_from_3x3;
use veldmap_raster::{ChunkCachePolicy, DecodeContext, PixelRect, RegionChunkPlan};

use crate::colormap::sentinel2_scl_class_name;
use crate::layers::GeocellCoord;
use crate::layers::eval::{
    AnalyticsTargetKind, BandInputSpec, BandWindowReader, CatalogMosaicEvalScene, DemMosaicTarget,
    EvalLayerTarget, EvalPixelOutcome, MAX_REF_BATCH_DECODED_BYTES, PreparedScalarEvaluator,
    ProjectedPolygonMask, ScalarEvalSpec, SclMaskConfig, collection_geocells,
    eval_scalar_from_samples, gather_3x3_window, open_dem_mosaic_geocell_for_eval,
    open_timeline_epoch_for_eval, partition_ref_batches, prefetch_band_batch_with_retry,
    read_region_chunk_with_retry, safe_remote_batch_cap_bytes,
};

use super::csv::normalize_iso8601_utc;
use super::stats::ZonalAccumulator;
use super::types::{
    AnalyticsMetric, AnalyticsProgress, AoiPolygonInfo, EpochRowStatus, PixelEpochPoint,
    PixelSeriesResult, PolygonEpochRow, PolygonZonalStats, WeightMode, ZonalEpochInfo,
    ZonalSeriesResult,
};

/// One AOI feature projected onto the canonical reference raster grid.
struct ProjectedAoiPolygon {
    polygon_index: usize,
    bounds: PixelRect,
    mask: ProjectedPolygonMask,
}

impl ProjectedAoiPolygon {
    fn for_each_covered_pixel(&self, chunk_rect: PixelRect, visit: impl FnMut(u32, u32)) {
        self.mask.for_each_covered_pixel(chunk_rect, visit);
    }
}

/// Extract all polygon / multi-polygon features from `collection` with
/// deterministic RFC 7946 `Feature.id` / numeric `properties.id` / index
/// fallback identifiers and exact Karney WGS84 geodesic areas.
fn extract_aoi_polygons(collection: &GeoJsonFeatureCollection) -> Vec<AoiPolygonInfo> {
    let resolved_ids = resolve_feature_ids(&collection.features);
    let mut out = Vec::new();
    for (idx, feature) in collection.features.iter().enumerate() {
        let area_m2 = match &feature.geometry {
            GeoJsonGeometry::Polygon(p) => polygon_area_m2(p),
            GeoJsonGeometry::MultiPolygon(ps) => ps.iter().map(polygon_area_m2).sum(),
            _ => continue,
        };
        let id = resolved_ids
            .get(idx)
            .cloned()
            .unwrap_or_else(|| format!("feature_{idx}"));
        let name = feature
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map_or_else(|| id.clone(), str::to_owned);
        out.push(AoiPolygonInfo {
            polygon_index: out.len(),
            id,
            name,
            area_m2,
            geometry: feature.geometry.clone(),
        });
    }
    out
}

/// Upper guardrail on summed clipped AOI bounding-box pixels per epoch so
/// accidental continental AOIs at 10 m GSD fail fast with an actionable notice
/// instead of stalling for minutes.
const MAX_AOI_PIXELS_PER_EPOCH: u64 = 25_000_000;

/// Upper guardrail on distinct `1°×1°` geocells scanned for a single AOI
/// zonal query over a global `DemMosaic` layer.
const MAX_AOI_MOSAIC_GEOCELLS: usize = 16;

fn eval_pixel_slope_on_band(
    target: &EvalLayerTarget<AnalyticsTargetKind>,
    input: &mut BandInputSpec,
    lat_deg: f64,
    lon_deg: f64,
    ctx: &DecodeContext<'_>,
) -> Result<EvalPixelOutcome, String> {
    let Some((px, py)) = input.pixel_at(lat_deg, lon_deg) else {
        return Ok(EvalPixelOutcome::Nodata);
    };
    let w = input.width();
    let h = input.height();
    let x0 = px.saturating_sub(1);
    let y0 = py.saturating_sub(1);
    let x1 = px.saturating_add(1).min(w.saturating_sub(1));
    let y1 = py.saturating_add(1).min(h.saturating_sub(1));
    let rect = PixelRect::from_bounds(x0, y0, x1.saturating_add(1), y1.saturating_add(1));
    let mut refreshed_once = false;
    let win = BandWindowReader::decode_rect(
        &target.ctx,
        input,
        rect,
        ChunkCachePolicy::ReadWrite,
        &mut refreshed_once,
        ctx,
    )?;
    let window = gather_3x3_window(px, py, w, h, |nx, ny| win.sample_f64(nx, ny));
    let slope =
        sample_terrain_from_3x3(&input.frame, w, h, px, py, window, input.vertical_to_metres)
            .and_then(|t| t.slope_deg)
            .filter(|v| v.is_finite());
    Ok(match slope {
        Some(v) => EvalPixelOutcome::Value(v),
        None => EvalPixelOutcome::Nodata,
    })
}

/// Evaluate a single pixel `(lat_deg, lon_deg)` on one opened [`ScalarEvalSpec`]
/// using the chunk region reader (with remote prefetch + 1-retry `401`/`403`
/// refresh and `ChunkCachePolicy::ReadWrite`).
fn eval_pixel_on_spec(
    target: &EvalLayerTarget<AnalyticsTargetKind>,
    spec: &mut ScalarEvalSpec,
    lat_deg: f64,
    lon_deg: f64,
    metric: AnalyticsMetric,
    ctx: &DecodeContext<'_>,
) -> Result<(EvalPixelOutcome, Option<u16>), String> {
    match spec {
        ScalarEvalSpec::Single { input, .. } => {
            if metric == AnalyticsMetric::SlopeDeg {
                let outcome = eval_pixel_slope_on_band(target, input, lat_deg, lon_deg, ctx)?;
                return Ok((outcome, None));
            }
            let mut refreshed_once = false;
            let Some((px, py)) = input.pixel_at(lat_deg, lon_deg) else {
                return Ok((EvalPixelOutcome::Nodata, None));
            };
            let win = BandWindowReader::decode_rect(
                &target.ctx,
                input,
                PixelRect::new(px, py, 1, 1),
                ChunkCachePolicy::ReadWrite,
                &mut refreshed_once,
                ctx,
            )?;
            let val = win.sample_f64(px, py);
            let outcome =
                eval_scalar_from_samples(None, &[val], false, None, false, SclMaskConfig::DISABLED);
            Ok((outcome, None))
        }
        ScalarEvalSpec::BandMath {
            formula,
            bands,
            scl,
            scl_mask,
            ..
        } => {
            if metric == AnalyticsMetric::SlopeDeg {
                return Err(
                    "Slope (°) metric requires a single-band DEM/raster or global DEM mosaic layer"
                        .to_owned(),
                );
            }
            let mut vals = Vec::with_capacity(bands.len());
            for band in bands.iter_mut() {
                let mut band_refreshed = false;
                if let Some((px, py)) = band.pixel_at(lat_deg, lon_deg) {
                    let win = BandWindowReader::decode_rect(
                        &target.ctx,
                        band,
                        PixelRect::new(px, py, 1, 1),
                        ChunkCachePolicy::ReadWrite,
                        &mut band_refreshed,
                        ctx,
                    )?;
                    vals.push(win.sample_f64(px, py));
                } else {
                    vals.push(None);
                }
            }
            let scl_class = if let Some(scl_band) = scl.as_mut() {
                let mut scl_refreshed = false;
                if let Some((px, py)) = scl_band.pixel_at(lat_deg, lon_deg) {
                    let win = BandWindowReader::decode_rect(
                        &target.ctx,
                        scl_band,
                        PixelRect::new(px, py, 1, 1),
                        ChunkCachePolicy::ReadWrite,
                        &mut scl_refreshed,
                        ctx,
                    )?;
                    win.sample_scl_class(px, py, scl_band.nodata_class_lt_32)
                } else {
                    None
                }
            } else {
                None
            };
            let outcome =
                eval_scalar_from_samples(Some(*formula), &vals, false, scl_class, false, *scl_mask);
            Ok((outcome, scl_class))
        }
    }
}

/// Run a complete 1D pixel time-series (or static single-pixel) scan off the UI
/// thread, invoking `on_progress` as epochs complete.
pub(crate) fn run_pixel_series_job(
    target: &EvalLayerTarget<AnalyticsTargetKind>,
    point: GeoPoint,
    metric: AnalyticsMetric,
    cancel: &CancelToken,
    mut on_progress: impl FnMut(AnalyticsProgress),
) -> Result<PixelSeriesResult, String> {
    let ctx = target.decode_context(cancel);

    match &target.kind {
        AnalyticsTargetKind::Static(spec_template) => {
            let mut spec = spec_template.clone();
            on_progress(AnalyticsProgress {
                completed_epochs: 0,
                total_epochs: 1,
                completed_chunks: 0,
                total_chunks: 1,
                current_label: target.layer_name.clone(),
            });
            let (outcome, scl_class) =
                eval_pixel_on_spec(target, &mut spec, point.lat, point.lon, metric, &ctx)?;
            let (status, value) = outcome_to_pixel_status(outcome);
            let pt = PixelEpochPoint {
                epoch_index: 0,
                date_label: "Current".to_owned(),
                timestamp_utc: String::new(),
                scene_id: None,
                status,
                value,
                scl_class,
                scl_label: scl_class
                    .and_then(sentinel2_scl_class_name)
                    .map(str::to_owned),
                cloud_cover: None,
                error: None,
            };
            let (formula_or_band, unit) = match metric {
                AnalyticsMetric::SlopeDeg => ("Slope".to_owned(), Some("°".to_owned())),
                AnalyticsMetric::Default => (spec.formula_or_band_label(), spec.output_units()),
            };
            Ok(PixelSeriesResult {
                layer_id: target.layer_id,
                layer_name: target.layer_name.clone(),
                formula_or_band,
                unit,
                crs: spec.crs_label(),
                scl_mask_bits: spec.scl_mask_bits_if_enabled(),
                lat_deg: point.lat,
                lon_deg: point.lon,
                points: vec![pt],
            })
        }
        AnalyticsTargetKind::DemMosaic(DemMosaicTarget {
            preset,
            base_url,
            open_geocells,
            negative_ocean,
        }) => {
            let (formula_or_band, unit) = match metric {
                AnalyticsMetric::SlopeDeg => ("Slope".to_owned(), Some("°".to_owned())),
                AnalyticsMetric::Default => ("Elevation".to_owned(), Some("m".to_owned())),
            };
            let Some(coord) = GeocellCoord::from_lat_lon(point.lat, point.lon) else {
                return Err("Selected point has invalid geodetic coordinates".to_owned());
            };
            on_progress(AnalyticsProgress {
                completed_epochs: 0,
                total_epochs: 1,
                completed_chunks: 0,
                total_chunks: 1,
                current_label: coord.short_label(),
            });
            let band_opt = if negative_ocean.contains(&coord) {
                None
            } else if let Some(open) = open_geocells.get(&coord) {
                Some(open.clone())
            } else {
                open_dem_mosaic_geocell_for_eval(&target.ctx, *preset, base_url, coord, cancel)?
            };
            let outcome = if let Some(band) = band_opt {
                let mut spec = ScalarEvalSpec::Single {
                    input: band,
                    band_label: coord.short_label(),
                };
                let (o, _) =
                    eval_pixel_on_spec(target, &mut spec, point.lat, point.lon, metric, &ctx)?;
                o
            } else {
                EvalPixelOutcome::Nodata
            };
            let (status, value) = outcome_to_pixel_status(outcome);
            Ok(PixelSeriesResult {
                layer_id: target.layer_id,
                layer_name: target.layer_name.clone(),
                formula_or_band,
                unit,
                crs: "EPSG:4326".to_owned(),
                scl_mask_bits: None,
                lat_deg: point.lat,
                lon_deg: point.lon,
                points: vec![PixelEpochPoint {
                    epoch_index: 0,
                    date_label: coord.short_label(),
                    timestamp_utc: String::new(),
                    scene_id: None,
                    status,
                    value,
                    scl_class: None,
                    scl_label: None,
                    cloud_cover: None,
                    error: None,
                }],
            })
        }
        AnalyticsTargetKind::Timeline {
            epochs,
            band_math_style,
            band_math_formula_label,
            preferred_band_index,
            single_nodata_override,
        } => {
            if metric == AnalyticsMetric::SlopeDeg && band_math_style.is_some() {
                return Err(
                    "Slope (°) metric requires a single-band DEM/raster or global DEM mosaic layer"
                        .to_owned(),
                );
            }
            let total = epochs.len();
            let mut points = Vec::with_capacity(total);
            let mut formula_or_band = if metric == AnalyticsMetric::SlopeDeg {
                "Slope".to_owned()
            } else {
                band_math_formula_label
                    .clone()
                    .unwrap_or_else(|| "Band 1".to_owned())
            };
            let mut unit: Option<String> =
                (metric == AnalyticsMetric::SlopeDeg).then(|| "°".to_owned());
            let mut crs = String::new();
            let mut scl_mask_bits = band_math_style
                .as_ref()
                .and_then(|s| s.scl_mask_enabled.then_some(s.scl_mask_bits));

            for (done_idx, ep) in epochs.iter().enumerate() {
                if cancel.is_cancelled() {
                    return Err("cancelled".to_owned());
                }
                on_progress(AnalyticsProgress {
                    completed_epochs: done_idx,
                    total_epochs: total,
                    completed_chunks: 0,
                    total_chunks: 1,
                    current_label: ep.date_label.clone(),
                });
                let timestamp_utc = normalize_iso8601_utc(&ep.sort_key, &ep.date_label);

                let opened = open_timeline_epoch_for_eval(
                    &target.ctx,
                    ep,
                    band_math_style.as_ref(),
                    band_math_formula_label.as_deref(),
                    *preferred_band_index,
                    *single_nodata_override,
                    true,
                    cancel,
                );
                let mut spec = match opened {
                    Ok(s) => s,
                    Err(err) if cancel.is_cancelled() || err == "cancelled" => {
                        return Err("cancelled".to_owned());
                    }
                    Err(err) => {
                        // Partial-failure resilience: record failed epoch and keep going.
                        points.push(PixelEpochPoint {
                            epoch_index: ep.epoch_idx,
                            date_label: ep.date_label.clone(),
                            timestamp_utc,
                            scene_id: Some(ep.label.clone()),
                            status: EpochRowStatus::Failed,
                            value: None,
                            scl_class: None,
                            scl_label: None,
                            cloud_cover: ep.cloud_cover,
                            error: Some(err),
                        });
                        continue;
                    }
                };

                if crs.is_empty() {
                    if metric == AnalyticsMetric::Default {
                        formula_or_band = spec.formula_or_band_label();
                    }
                    crs = spec.crs_label();
                }
                if unit.is_none() {
                    unit = spec.output_units();
                }
                if let Some(bits) = spec.scl_mask_bits_if_enabled() {
                    scl_mask_bits = Some(bits);
                }

                let eval_res =
                    eval_pixel_on_spec(target, &mut spec, point.lat, point.lon, metric, &ctx);
                // Drop `spec` (and any per-epoch remote prefetcher handles) right away!
                drop(spec);

                match eval_res {
                    Ok((outcome, scl_class)) => {
                        let (status, value) = outcome_to_pixel_status(outcome);
                        points.push(PixelEpochPoint {
                            epoch_index: ep.epoch_idx,
                            date_label: ep.date_label.clone(),
                            timestamp_utc,
                            scene_id: Some(ep.label.clone()),
                            status,
                            value,
                            scl_class,
                            scl_label: scl_class
                                .and_then(sentinel2_scl_class_name)
                                .map(str::to_owned),
                            cloud_cover: ep.cloud_cover,
                            error: None,
                        });
                    }
                    Err(err) if cancel.is_cancelled() || err == "cancelled" => {
                        return Err("cancelled".to_owned());
                    }
                    Err(err) => {
                        points.push(PixelEpochPoint {
                            epoch_index: ep.epoch_idx,
                            date_label: ep.date_label.clone(),
                            timestamp_utc,
                            scene_id: Some(ep.label.clone()),
                            status: EpochRowStatus::Failed,
                            value: None,
                            scl_class: None,
                            scl_label: None,
                            cloud_cover: ep.cloud_cover,
                            error: Some(err),
                        });
                    }
                }
            }

            Ok(PixelSeriesResult {
                layer_id: target.layer_id,
                layer_name: target.layer_name.clone(),
                formula_or_band,
                unit,
                crs,
                scl_mask_bits,
                lat_deg: point.lat,
                lon_deg: point.lon,
                points,
            })
        }
        AnalyticsTargetKind::CatalogMosaic(mosaic) => {
            if metric == AnalyticsMetric::SlopeDeg {
                return Err(
                    "Slope (°) metric requires a single-band DEM/raster or global DEM mosaic layer"
                        .to_owned(),
                );
            }
            let total_epochs = if mosaic.scenes_a.is_empty() { 1 } else { 2 };
            let mut points = Vec::with_capacity(total_epochs);
            let mut epoch_idx = 0usize;
            if !mosaic.scenes_a.is_empty() {
                let fallback_label = mosaic.epoch_a_label.as_deref().unwrap_or("Epoch A");
                on_progress(AnalyticsProgress {
                    completed_epochs: 0,
                    total_epochs,
                    completed_chunks: 0,
                    total_chunks: 1,
                    current_label: fallback_label.to_owned(),
                });
                points.push(eval_catalog_mosaic_pixel_stack(
                    target,
                    &mosaic.scenes_a,
                    epoch_idx,
                    fallback_label,
                    point,
                    metric,
                    &ctx,
                )?);
                epoch_idx += 1;
            }
            on_progress(AnalyticsProgress {
                completed_epochs: epoch_idx,
                total_epochs,
                completed_chunks: 0,
                total_chunks: 1,
                current_label: mosaic.epoch_b_label.clone(),
            });
            points.push(eval_catalog_mosaic_pixel_stack(
                target,
                &mosaic.scenes_b,
                epoch_idx,
                &mosaic.epoch_b_label,
                point,
                metric,
                &ctx,
            )?);
            let first_spec = &mosaic.scenes_b[0].spec;
            Ok(PixelSeriesResult {
                layer_id: target.layer_id,
                layer_name: target.layer_name.clone(),
                formula_or_band: mosaic.formula_label.clone(),
                unit: first_spec.output_units(),
                crs: first_spec.crs_label(),
                scl_mask_bits: first_spec.scl_mask_bits_if_enabled(),
                lat_deg: point.lat,
                lon_deg: point.lon,
                points,
            })
        }
    }
}

/// Evaluate a topmost-first stack of [`CatalogMosaicEvalScene`]s at `point`,
/// falling through `SCL`-masked / nodata pixels just like GPU fragment
/// `discard;` and returning the exact winning `scene_id` and UTC acquisition
/// timestamp.
fn eval_catalog_mosaic_pixel_stack(
    target: &EvalLayerTarget<AnalyticsTargetKind>,
    scenes: &[CatalogMosaicEvalScene],
    epoch_index: usize,
    fallback_date_label: &str,
    point: GeoPoint,
    metric: AnalyticsMetric,
    ctx: &DecodeContext<'_>,
) -> Result<PixelEpochPoint, String> {
    let mut masked_fallback: Option<PixelEpochPoint> = None;
    let mut nodata_fallback: Option<PixelEpochPoint> = None;

    for scene in scenes {
        if ctx.cancel.is_cancelled() {
            return Err("cancelled".to_owned());
        }
        if scene
            .spec
            .reference_input()
            .pixel_at(point.lat, point.lon)
            .is_none()
        {
            continue;
        }
        let mut spec = scene.spec.clone();
        let (outcome, scl_class) =
            eval_pixel_on_spec(target, &mut spec, point.lat, point.lon, metric, ctx)?;
        let acq = scene
            .provenance
            .acquisition_utc
            .as_deref()
            .unwrap_or(&scene.provenance.date_label);
        let timestamp_utc = normalize_iso8601_utc(acq, &scene.provenance.date_label);
        let (status, value) = outcome_to_pixel_status(outcome);
        let pt = PixelEpochPoint {
            epoch_index,
            date_label: scene.provenance.date_label.clone(),
            timestamp_utc,
            scene_id: Some(scene.provenance.scene_id.clone()),
            status,
            value,
            scl_class,
            scl_label: scl_class
                .and_then(sentinel2_scl_class_name)
                .map(str::to_owned),
            cloud_cover: scene.provenance.cloud_cover,
            error: None,
        };
        match outcome {
            EvalPixelOutcome::Value(_) => return Ok(pt),
            EvalPixelOutcome::SclMasked(_) => {
                if masked_fallback.is_none() {
                    masked_fallback = Some(pt);
                }
            }
            EvalPixelOutcome::Nodata | EvalPixelOutcome::Unavailable => {
                if nodata_fallback.is_none() {
                    nodata_fallback = Some(pt);
                }
            }
        }
    }

    if let Some(pt) = masked_fallback.or(nodata_fallback) {
        return Ok(pt);
    }
    Ok(PixelEpochPoint {
        epoch_index,
        date_label: fallback_date_label.to_owned(),
        timestamp_utc: normalize_iso8601_utc(fallback_date_label, fallback_date_label),
        scene_id: None,
        status: EpochRowStatus::Nodata,
        value: None,
        scl_class: None,
        scl_label: None,
        cloud_cover: None,
        error: None,
    })
}

fn outcome_to_pixel_status(outcome: EvalPixelOutcome) -> (EpochRowStatus, Option<f64>) {
    match outcome {
        EvalPixelOutcome::Value(v) => (EpochRowStatus::Ok, Some(v)),
        EvalPixelOutcome::SclMasked(_) => (EpochRowStatus::SclMasked, None),
        EvalPixelOutcome::Nodata | EvalPixelOutcome::Unavailable => (EpochRowStatus::Nodata, None),
    }
}

struct EpochScanMeta<'a> {
    epoch_index: usize,
    date_label: &'a str,
    timestamp_utc: &'a str,
    completed_epochs: usize,
    total_epochs: usize,
}

enum EpochScanError {
    Cancelled,
    /// Fatal AOI-size guardrail rejection that applies across all epochs and
    /// must abort multi-epoch `Timeline` scans immediately without opening
    /// remaining remote dates.
    Guardrail(String),
    EpochFailed(String),
}

impl EpochScanError {
    fn from_io_err(err: String, cancel: &CancelToken) -> Self {
        if cancel.is_cancelled() || err == "cancelled" {
            Self::Cancelled
        } else {
            Self::EpochFailed(err)
        }
    }
}

/// Soft cap on decoded `f64` chunks retained in [`BandWindowReader`] during
/// multi-chunk zonal `Slope (°)` scans (`32 MiB` = 16 `512×512` `f64` tiles,
/// holding 2 full rows of an 8-column COP-DEM geocell so interior chunks decode
/// ~1× instead of re-decoding 3×3 halos per chunk).
const SLOPE_CACHE_MAX_BYTES: usize = 2 * MAX_REF_BATCH_DECODED_BYTES;

struct PreparedZonalGrid {
    projected: Vec<ProjectedAoiPolygon>,
    plans: Vec<RegionChunkPlan>,
}

/// Project all AOI polygons onto `ref_band`'s canonical grid, enforce the
/// cumulative `MAX_AOI_PIXELS_PER_EPOCH` guardrail, and plan strictly
/// polygon-intersecting chunks.
fn prepare_projected_zonal_grid(
    ref_band: &BandInputSpec,
    polygons: &[AoiPolygonInfo],
    cumulative_bbox_px: &mut u64,
    cancel: &CancelToken,
) -> Result<Option<PreparedZonalGrid>, EpochScanError> {
    let ref_frame = &ref_band.frame;
    let ref_w = ref_band.width();
    let ref_h = ref_band.height();

    let mut projected: Vec<ProjectedAoiPolygon> = Vec::new();
    let mut union_x0 = u32::MAX;
    let mut union_y0 = u32::MAX;
    let mut union_x1 = 0u32;
    let mut union_y1 = 0u32;

    for poly in polygons {
        if let Some(mask) =
            ProjectedPolygonMask::from_geometry(&poly.geometry, ref_frame, ref_w, ref_h)
        {
            let bounds = mask.bounds;
            let area_px = u64::from(bounds.width).saturating_mul(u64::from(bounds.height));
            *cumulative_bbox_px = cumulative_bbox_px.saturating_add(area_px);
            union_x0 = union_x0.min(bounds.x0);
            union_y0 = union_y0.min(bounds.y0);
            union_x1 = union_x1.max(bounds.x1());
            union_y1 = union_y1.max(bounds.y1());
            projected.push(ProjectedAoiPolygon {
                polygon_index: poly.polygon_index,
                bounds,
                mask,
            });
        }
    }

    if projected.is_empty() {
        return Ok(None);
    }

    if *cumulative_bbox_px > MAX_AOI_PIXELS_PER_EPOCH {
        return Err(EpochScanError::Guardrail(format!(
            "AOI bounding boxes cover {:.1}M pixels on this raster (exceeding the {:.0}M-pixel safety guardrail); narrow the AOI or select fewer parcels",
            (*cumulative_bbox_px as f64) / 1e6,
            (MAX_AOI_PIXELS_PER_EPOCH as f64) / 1e6,
        )));
    }

    let union_rect = PixelRect::from_bounds(union_x0, union_y0, union_x1, union_y1);
    let all_plans = ref_band
        .source
        .plan_region_chunks(ref_band.spec, union_rect)
        .map_err(|e| EpochScanError::from_io_err(e.to_string(), cancel))?;
    let plans: Vec<RegionChunkPlan> = all_plans
        .into_iter()
        .filter(|plan| {
            projected
                .iter()
                .any(|p| rects_intersect(p.bounds, plan.rect))
        })
        .collect();

    Ok(Some(PreparedZonalGrid { projected, plans }))
}

/// Compute a geocell's per-pixel angular area (`deg²/px`) once for unbiased
/// `WeightMode::CosLat` weighting across COP-DEM latitude-band spacing
/// transitions (`±50°/60°/70°/75°/80°/85°`).
fn pixel_angular_area_deg2(frame: &Frame, width: u32, height: u32) -> f64 {
    if width == 0 || height == 0 {
        return 1.0;
    }
    if let FrameExportGeoref::Affine {
        pixel_affine: a, ..
    } = frame.export_georef(width, height)
    {
        let det = (a[0] * a[4] - a[1] * a[3]).abs();
        if det.is_finite() && det > 0.0 {
            return det;
        }
    }
    // Interior finite-difference fallback avoiding pole clamping at fy = 0/1.
    let (_, lon0) = frame.geodetic(0.25, 0.5);
    let (_, lon1) = frame.geodetic(0.75, 0.5);
    let (lat0, _) = frame.geodetic(0.5, 0.25);
    let (lat1, _) = frame.geodetic(0.5, 0.75);
    let dlon = (((lon1 - lon0 + 540.0).rem_euclid(360.0)) - 180.0).abs() / (0.5 * f64::from(width));
    let dlat = (lat0 - lat1).abs() / (0.5 * f64::from(height));
    let area = dlon * dlat;
    if area.is_finite() && area > 0.0 {
        area
    } else {
        1.0
    }
}

/// Accumulate zonal statistics for one single-band raster (either a static
/// `SingleRaster` / `Timeline` epoch or one `1°×1°` `DemMosaic` geocell) into
/// `accumulators`, supporting both native scalar values and metre-normalized
/// Horn `3×3` slope (`°`), with optional half-open geocell seam ownership.
#[expect(
    clippy::too_many_arguments,
    reason = "single-band zonal scan helper shares state across static single-band and multi-geocell DemMosaic scans"
)]
fn scan_zonal_single_band_into(
    target: &EvalLayerTarget<AnalyticsTargetKind>,
    ref_band: &mut BandInputSpec,
    polygons: &[AoiPolygonInfo],
    accumulators: &mut [ZonalAccumulator],
    weighting: WeightMode,
    metric: AnalyticsMetric,
    ownership_geocell: Option<GeocellCoord>,
    cumulative_bbox_px: &mut u64,
    meta: &EpochScanMeta<'_>,
    ctx: &DecodeContext<'_>,
    on_progress: &mut impl FnMut(AnalyticsProgress),
) -> Result<(), EpochScanError> {
    let ref_frame = Arc::clone(&ref_band.frame);
    let ref_w = ref_band.width();
    let ref_h = ref_band.height();

    let Some(PreparedZonalGrid { projected, plans }) =
        prepare_projected_zonal_grid(ref_band, polygons, cumulative_bbox_px, ctx.cancel)?
    else {
        return Ok(());
    };
    let total_chunks = plans.len().max(1);
    let area_scale = if ownership_geocell.is_some() && weighting == WeightMode::CosLat {
        pixel_angular_area_deg2(&ref_frame, ref_w, ref_h)
    } else {
        1.0
    };

    let mut ref_refreshed = false;
    let mut done_chunks = 0usize;

    if metric == AnalyticsMetric::SlopeDeg {
        // Use a single row-major budget-aware BandWindowReader directly over
        // `plans` so each chunk + 1-px halo neighbor is fetched & decoded at
        // most once under `SLOPE_CACHE_MAX_BYTES` (eliminating 4x–10x re-decode
        // amplification across tile/strip boundaries).
        let z_to_metres = ref_band.vertical_to_metres;
        let mut halo_cache = BandWindowReader::new();
        for plan in &plans {
            if ctx.cancel.is_cancelled() {
                return Err(EpochScanError::Cancelled);
            }
            on_progress(AnalyticsProgress {
                completed_epochs: meta.completed_epochs,
                total_epochs: meta.total_epochs,
                completed_chunks: done_chunks,
                total_chunks,
                current_label: meta.date_label.to_owned(),
            });

            let mut ax0 = u32::MAX;
            let mut ay0 = u32::MAX;
            let mut ax1 = 0u32;
            let mut ay1 = 0u32;
            for proj in &projected {
                if let Some(inter) = intersect_rects(plan.rect, proj.bounds) {
                    ax0 = ax0.min(inter.x0);
                    ay0 = ay0.min(inter.y0);
                    ax1 = ax1.max(inter.x1());
                    ay1 = ay1.max(inter.y1());
                }
            }
            if ax0 >= ax1 || ay0 >= ay1 {
                done_chunks += 1;
                continue;
            }
            let halo_rect = PixelRect::from_bounds(
                ax0.saturating_sub(1),
                ay0.saturating_sub(1),
                ax1.saturating_add(1).min(ref_w),
                ay1.saturating_add(1).min(ref_h),
            );
            let keep_x0 = plan.rect.x0.saturating_sub(1);
            let keep_y0 = plan.rect.y0.saturating_sub(1);
            halo_cache
                .update_for_rect_with_retain_budget(
                    &target.ctx,
                    ref_band,
                    halo_rect,
                    keep_x0,
                    keep_y0,
                    SLOPE_CACHE_MAX_BYTES,
                    ChunkCachePolicy::ReadOnly,
                    &mut ref_refreshed,
                    ctx,
                )
                .map_err(|e| EpochScanError::from_io_err(e, ctx.cancel))?;

            for proj in &projected {
                if !rects_intersect(proj.bounds, plan.rect) {
                    continue;
                }
                let acc = &mut accumulators[proj.polygon_index];
                proj.for_each_covered_pixel(plan.rect, |px, py| {
                    if let Some(owner) = ownership_geocell
                        && !pixel_owned_by_geocell(&ref_frame, ref_w, ref_h, px, py, owner)
                    {
                        return;
                    }
                    let window = gather_3x3_window(px, py, ref_w, ref_h, |nx, ny| {
                        halo_cache.sample_f64(nx, ny)
                    });
                    let slope = sample_terrain_from_3x3(
                        &ref_frame,
                        ref_w,
                        ref_h,
                        px,
                        py,
                        window,
                        z_to_metres,
                    )
                    .and_then(|t| t.slope_deg)
                    .filter(|v| v.is_finite());
                    match slope {
                        Some(s) => {
                            let w = pixel_weight(
                                weighting, &ref_frame, ref_w, ref_h, px, py, area_scale,
                            );
                            acc.push_valid(s, w);
                        }
                        None => acc.push_nodata(),
                    }
                });
            }
            done_chunks += 1;
        }
        return Ok(());
    }

    let batch_cap = safe_remote_batch_cap_bytes(ref_band, target.net().as_ref());
    let batches = partition_ref_batches(&plans, batch_cap, MAX_REF_BATCH_DECODED_BYTES);

    for range in batches {
        on_progress(AnalyticsProgress {
            completed_epochs: meta.completed_epochs,
            total_epochs: meta.total_epochs,
            completed_chunks: done_chunks,
            total_chunks,
            current_label: meta.date_label.to_owned(),
        });

        let _pin = prefetch_band_batch_with_retry(
            &target.ctx,
            ref_band,
            &plans,
            range.clone(),
            &mut ref_refreshed,
            ctx.cancel,
        )
        .map_err(|e| EpochScanError::from_io_err(e, ctx.cancel))?;
        let mut ref_chunks = Vec::with_capacity(range.len());
        for plan in &plans[range] {
            let chunk = read_region_chunk_with_retry(
                &target.ctx,
                ref_band,
                plan.chunk_index,
                ChunkCachePolicy::ReadOnly,
                &mut ref_refreshed,
                ctx,
            )
            .map_err(|e| EpochScanError::from_io_err(e, ctx.cancel))?;
            ref_chunks.push(chunk);
            done_chunks += 1;
        }
        drop(_pin);

        for chunk in &ref_chunks {
            if ctx.cancel.is_cancelled() {
                return Err(EpochScanError::Cancelled);
            }
            for proj in &projected {
                if !rects_intersect(proj.bounds, chunk.rect) {
                    continue;
                }
                let acc = &mut accumulators[proj.polygon_index];
                proj.for_each_covered_pixel(chunk.rect, |px, py| {
                    if let Some(owner) = ownership_geocell
                        && !pixel_owned_by_geocell(&ref_frame, ref_w, ref_h, px, py, owner)
                    {
                        return;
                    }
                    match chunk.sample_f64(px, py) {
                        Some(v) => {
                            let w = pixel_weight(
                                weighting, &ref_frame, ref_w, ref_h, px, py, area_scale,
                            );
                            acc.push_valid(v, w);
                        }
                        None => acc.push_nodata(),
                    }
                });
            }
        }
    }

    Ok(())
}

#[inline]
fn pixel_owned_by_geocell(
    frame: &Frame,
    width: u32,
    height: u32,
    px: u32,
    py: u32,
    owner: GeocellCoord,
) -> bool {
    let fx = (f64::from(px) + 0.5) / f64::from(width.max(1));
    let fy = (f64::from(py) + 0.5) / f64::from(height.max(1));
    let (lat, lon) = frame.geodetic(fx, fy);
    owner.owns_point_half_open(lat, lon)
}

/// Evaluate all AOI polygons across one opened [`ScalarEvalSpec`] using
/// chunk-batched base-IFD reads, direct pixel-to-pixel affines when projections
/// match, and bounded-memory [`ZonalAccumulator`]s.
#[expect(
    clippy::too_many_arguments,
    reason = "zonal epoch scan bundles target, spec, polygons, weighting, metric, metadata, and progress callback"
)]
fn scan_zonal_epoch(
    target: &EvalLayerTarget<AnalyticsTargetKind>,
    spec: &mut ScalarEvalSpec,
    polygons: &[AoiPolygonInfo],
    weighting: WeightMode,
    metric: AnalyticsMetric,
    meta: EpochScanMeta<'_>,
    ctx: &DecodeContext<'_>,
    on_progress: &mut impl FnMut(AnalyticsProgress),
) -> Result<Vec<PolygonEpochRow>, EpochScanError> {
    let mut accumulators: Vec<ZonalAccumulator> = polygons
        .iter()
        .map(|p| {
            let seed =
                ((meta.epoch_index as u64).wrapping_add(1) << 32) ^ (p.polygon_index as u64 + 1);
            ZonalAccumulator::new(p.area_m2, seed)
        })
        .collect();

    if let ScalarEvalSpec::Single { input, .. } = spec {
        let mut cumulative_bbox_px = 0u64;
        scan_zonal_single_band_into(
            target,
            input,
            polygons,
            &mut accumulators,
            weighting,
            metric,
            None,
            &mut cumulative_bbox_px,
            &meta,
            ctx,
            on_progress,
        )?;
        return Ok(finalize_zonal_rows(
            polygons,
            accumulators,
            meta.epoch_index,
            meta.date_label,
            meta.timestamp_utc,
            None,
        ));
    }
    if metric == AnalyticsMetric::SlopeDeg {
        return Err(EpochScanError::Guardrail(
            "Slope (°) metric requires a single-band DEM/raster or global DEM mosaic layer"
                .to_owned(),
        ));
    }

    let (ref_frame, ref_w, ref_h) = {
        let ref_band = spec.reference_input();
        (
            Arc::clone(&ref_band.frame),
            ref_band.width(),
            ref_band.height(),
        )
    };

    let mut bbox_px_sum = 0u64;
    let Some(PreparedZonalGrid { projected, plans }) = prepare_projected_zonal_grid(
        spec.reference_input(),
        polygons,
        &mut bbox_px_sum,
        ctx.cancel,
    )?
    else {
        return Ok(finalize_zonal_rows(
            polygons,
            accumulators,
            meta.epoch_index,
            meta.date_label,
            meta.timestamp_utc,
            None,
        ));
    };
    let total_chunks = plans.len().max(1);

    let mut eval =
        PreparedScalarEvaluator::new(spec.clone(), Arc::clone(&ref_frame), ref_w, ref_h, true);
    let effective_ref_decoded_cap = ((MAX_REF_BATCH_DECODED_BYTES as f64)
        / eval.max_secondary_area_ratio())
    .max(65_536.0) as usize;
    let has_secondary_or_scl = eval.has_secondary_or_scl();

    let batch_cap = {
        let (ref_band, _) = eval
            .ref_band_and_refreshed_mut()
            .ok_or_else(|| EpochScanError::EpochFailed("missing reference band".to_owned()))?;
        safe_remote_batch_cap_bytes(ref_band, target.net().as_ref())
    };
    let batches = partition_ref_batches(&plans, batch_cap, effective_ref_decoded_cap);

    let mut band_vals: Vec<Option<f64>> = Vec::with_capacity(4);
    let mut done_chunks = 0usize;

    for range in batches {
        on_progress(AnalyticsProgress {
            completed_epochs: meta.completed_epochs,
            total_epochs: meta.total_epochs,
            completed_chunks: done_chunks,
            total_chunks,
            current_label: meta.date_label.to_owned(),
        });

        // 1. Prefetch + decode reference band chunks for this batch, then drop pin.
        let mut ref_chunks = Vec::with_capacity(range.len());
        {
            let (ref_band, ref_refreshed) = eval
                .ref_band_and_refreshed_mut()
                .ok_or_else(|| EpochScanError::EpochFailed("missing reference band".to_owned()))?;
            let _pin = prefetch_band_batch_with_retry(
                &target.ctx,
                ref_band,
                &plans,
                range.clone(),
                ref_refreshed,
                ctx.cancel,
            )
            .map_err(|e| EpochScanError::from_io_err(e, ctx.cancel))?;
            for plan in &plans[range] {
                let chunk = read_region_chunk_with_retry(
                    &target.ctx,
                    ref_band,
                    plan.chunk_index,
                    ChunkCachePolicy::ReadOnly,
                    ref_refreshed,
                    ctx,
                )
                .map_err(|e| EpochScanError::from_io_err(e, ctx.cancel))?;
                ref_chunks.push(chunk);
                done_chunks += 1;
            }
        }

        // Compute the tight per-(chunk ∩ polygon) reference sub-rects so
        // spatially disjoint polygons never cause BandMath secondary/SCL bands
        // to download or decode intervening empty space.
        if has_secondary_or_scl {
            let mut active_ref_rects = Vec::new();
            for chunk in &ref_chunks {
                for proj in &projected {
                    if let Some(inter) = intersect_rects(chunk.rect, proj.bounds) {
                        active_ref_rects.push(inter);
                    }
                }
            }
            eval.update_secondary_for_rects(
                &target.ctx,
                &active_ref_rects,
                ChunkCachePolicy::ReadOnly,
                ctx,
            )
            .map_err(|e| EpochScanError::from_io_err(e, ctx.cancel))?;
        }

        // 4. Evaluate covered pixels across intersecting polygons.
        for chunk in &ref_chunks {
            for proj in &projected {
                if !rects_intersect(proj.bounds, chunk.rect) {
                    continue;
                }
                let acc = &mut accumulators[proj.polygon_index];
                proj.for_each_covered_pixel(chunk.rect, |px, py| {
                    match eval.eval_pixel_with_band0(
                        (px, py),
                        chunk.sample_f64(px, py),
                        &mut band_vals,
                    ) {
                        EvalPixelOutcome::Value(v) => {
                            let w = pixel_weight(weighting, &ref_frame, ref_w, ref_h, px, py, 1.0);
                            acc.push_valid(v, w);
                        }
                        EvalPixelOutcome::SclMasked(_) => acc.push_scl_masked(),
                        EvalPixelOutcome::Nodata | EvalPixelOutcome::Unavailable => {
                            acc.push_nodata();
                        }
                    }
                });
            }
        }
    }

    Ok(finalize_zonal_rows(
        polygons,
        accumulators,
        meta.epoch_index,
        meta.date_label,
        meta.timestamp_utc,
        None,
    ))
}

#[inline]
fn rects_intersect(a: PixelRect, b: PixelRect) -> bool {
    a.x0 < b.x1() && b.x0 < a.x1() && a.y0 < b.y1() && b.y0 < a.y1()
}

#[inline]
fn intersect_rects(a: PixelRect, b: PixelRect) -> Option<PixelRect> {
    let x0 = a.x0.max(b.x0);
    let y0 = a.y0.max(b.y0);
    let x1 = a.x1().min(b.x1());
    let y1 = a.y1().min(b.y1());
    (x0 < x1 && y0 < y1).then(|| PixelRect::from_bounds(x0, y0, x1, y1))
}

#[inline]
fn pixel_weight(
    weighting: WeightMode,
    frame: &Frame,
    width: u32,
    height: u32,
    px: u32,
    py: u32,
    area_scale: f64,
) -> f64 {
    match weighting {
        WeightMode::Unweighted => 1.0,
        WeightMode::CosLat => {
            let fx = (f64::from(px) + 0.5) / f64::from(width.max(1));
            let fy = (f64::from(py) + 0.5) / f64::from(height.max(1));
            let (lat_deg, _) = frame.geodetic(fx, fy);
            if lat_deg.is_finite() {
                lat_deg.to_radians().cos().max(0.0) * area_scale
            } else {
                0.0
            }
        }
    }
}

fn finalize_zonal_rows(
    polygons: &[AoiPolygonInfo],
    accumulators: Vec<ZonalAccumulator>,
    epoch_index: usize,
    date_label: &str,
    timestamp_utc: &str,
    scene_ids: Option<&[Option<String>]>,
) -> Vec<PolygonEpochRow> {
    polygons
        .iter()
        .zip(accumulators)
        .enumerate()
        .map(|(idx, (poly, acc))| {
            let stats = acc.finish();
            let status = if stats.valid_px > 0 {
                EpochRowStatus::Ok
            } else if stats.scl_masked_px > 0 {
                EpochRowStatus::SclMasked
            } else {
                EpochRowStatus::Nodata
            };
            PolygonEpochRow {
                polygon_index: poly.polygon_index,
                polygon_id: poly.id.clone(),
                polygon_name: poly.name.clone(),
                epoch_index,
                date_label: date_label.to_owned(),
                timestamp_utc: timestamp_utc.to_owned(),
                scene_id: scene_ids.and_then(|s| s.get(idx).cloned()).flatten(),
                status,
                stats,
                error: None,
            }
        })
        .collect()
}

fn failed_zonal_rows(
    polygons: &[AoiPolygonInfo],
    epoch_index: usize,
    date_label: &str,
    timestamp_utc: &str,
    error: &str,
) -> Vec<PolygonEpochRow> {
    polygons
        .iter()
        .map(|poly| PolygonEpochRow {
            polygon_index: poly.polygon_index,
            polygon_id: poly.id.clone(),
            polygon_name: poly.name.clone(),
            epoch_index,
            date_label: date_label.to_owned(),
            timestamp_utc: timestamp_utc.to_owned(),
            scene_id: None,
            status: EpochRowStatus::Failed,
            stats: PolygonZonalStats {
                area_m2: poly.area_m2,
                ..PolygonZonalStats::default()
            },
            error: Some(error.to_owned()),
        })
        .collect()
}

/// Run a multi-polygon AOI zonal statistics / temporal series job off the UI
/// thread, invoking `on_progress` as epochs and chunks complete.
pub(crate) fn run_zonal_series_job(
    target: &EvalLayerTarget<AnalyticsTargetKind>,
    aoi_name: &str,
    collection: &GeoJsonFeatureCollection,
    weighting: WeightMode,
    metric: AnalyticsMetric,
    cancel: &CancelToken,
    mut on_progress: impl FnMut(AnalyticsProgress),
) -> Result<ZonalSeriesResult, String> {
    let polygons = extract_aoi_polygons(collection);
    if polygons.is_empty() {
        return Err(format!(
            "Vector layer '{aoi_name}' contains no Polygon or MultiPolygon features"
        ));
    }
    let ctx = target.decode_context(cancel);

    match &target.kind {
        AnalyticsTargetKind::Static(spec_template) => {
            let mut spec = spec_template.clone();
            let rows = scan_zonal_epoch(
                target,
                &mut spec,
                &polygons,
                weighting,
                metric,
                EpochScanMeta {
                    epoch_index: 0,
                    date_label: "Current",
                    timestamp_utc: "",
                    completed_epochs: 0,
                    total_epochs: 1,
                },
                &ctx,
                &mut on_progress,
            )
            .map_err(|err| match err {
                EpochScanError::Cancelled => "cancelled".to_owned(),
                EpochScanError::Guardrail(msg) | EpochScanError::EpochFailed(msg) => msg,
            })?;
            let (formula_or_band, unit) = match metric {
                AnalyticsMetric::SlopeDeg => ("Slope".to_owned(), Some("°".to_owned())),
                AnalyticsMetric::Default => (spec.formula_or_band_label(), spec.output_units()),
            };
            Ok(ZonalSeriesResult {
                layer_id: target.layer_id,
                layer_name: target.layer_name.clone(),
                aoi_name: aoi_name.to_owned(),
                formula_or_band,
                unit,
                crs: spec.crs_label(),
                scl_mask_bits: spec.scl_mask_bits_if_enabled(),
                weighting,
                polygons,
                epochs: vec![ZonalEpochInfo {
                    epoch_index: 0,
                    date_label: "Current".to_owned(),
                    timestamp_utc: String::new(),
                }],
                rows,
            })
        }
        AnalyticsTargetKind::DemMosaic(DemMosaicTarget {
            preset,
            base_url,
            open_geocells,
            negative_ocean,
        }) => {
            let geocells = collection_geocells(collection, MAX_AOI_MOSAIC_GEOCELLS).map_err(|_| {
                format!(
                    "AOI spans more than {MAX_AOI_MOSAIC_GEOCELLS} DEM mosaic geocells (exceeding the {MAX_AOI_MOSAIC_GEOCELLS}-geocell safety guardrail); narrow the AOI or select fewer parcels"
                )
            })?;

            let mut accumulators: Vec<ZonalAccumulator> = polygons
                .iter()
                .map(|p| {
                    let seed = (1u64 << 32) ^ (p.polygon_index as u64 + 1);
                    ZonalAccumulator::new(p.area_m2, seed)
                })
                .collect();
            let mut cumulative_bbox_px = 0u64;
            let active_geocells: Vec<GeocellCoord> = geocells
                .into_iter()
                .filter(|c| !negative_ocean.contains(c))
                .collect();
            let total_cells = active_geocells.len().max(1);

            for (cell_idx, coord) in active_geocells.into_iter().enumerate() {
                if cancel.is_cancelled() {
                    return Err("cancelled".to_owned());
                }
                let cell_label = coord.short_label();
                on_progress(AnalyticsProgress {
                    completed_epochs: cell_idx,
                    total_epochs: total_cells,
                    completed_chunks: 0,
                    total_chunks: 1,
                    current_label: cell_label.clone(),
                });
                let band_opt = if let Some(open) = open_geocells.get(&coord) {
                    Some(open.clone())
                } else {
                    open_dem_mosaic_geocell_for_eval(&target.ctx, *preset, base_url, coord, cancel)?
                };
                let Some(mut band) = band_opt else {
                    continue;
                };
                let scan_res = scan_zonal_single_band_into(
                    target,
                    &mut band,
                    &polygons,
                    &mut accumulators,
                    weighting,
                    metric,
                    Some(coord),
                    &mut cumulative_bbox_px,
                    &EpochScanMeta {
                        epoch_index: 0,
                        date_label: &cell_label,
                        timestamp_utc: "",
                        completed_epochs: cell_idx,
                        total_epochs: total_cells,
                    },
                    &ctx,
                    &mut on_progress,
                );
                // Immediately release temporary per-geocell handles before opening the next geocell.
                drop(band);
                scan_res.map_err(|err| match err {
                    EpochScanError::Cancelled => "cancelled".to_owned(),
                    EpochScanError::Guardrail(msg) | EpochScanError::EpochFailed(msg) => msg,
                })?;
            }

            let (formula_or_band, unit) = match metric {
                AnalyticsMetric::SlopeDeg => ("Slope".to_owned(), Some("°".to_owned())),
                AnalyticsMetric::Default => ("Elevation".to_owned(), Some("m".to_owned())),
            };
            let rows = finalize_zonal_rows(&polygons, accumulators, 0, "Current", "", None);
            Ok(ZonalSeriesResult {
                layer_id: target.layer_id,
                layer_name: target.layer_name.clone(),
                aoi_name: aoi_name.to_owned(),
                formula_or_band,
                unit,
                crs: "EPSG:4326".to_owned(),
                scl_mask_bits: None,
                weighting,
                polygons,
                epochs: vec![ZonalEpochInfo {
                    epoch_index: 0,
                    date_label: "Current".to_owned(),
                    timestamp_utc: String::new(),
                }],
                rows,
            })
        }
        AnalyticsTargetKind::Timeline {
            epochs,
            band_math_style,
            band_math_formula_label,
            preferred_band_index,
            single_nodata_override,
        } => {
            if metric == AnalyticsMetric::SlopeDeg && band_math_style.is_some() {
                return Err(
                    "Slope (°) metric requires a single-band DEM/raster or global DEM mosaic layer"
                        .to_owned(),
                );
            }
            let total = epochs.len();
            let mut epoch_infos = Vec::with_capacity(total);
            let mut all_rows = Vec::with_capacity(total.saturating_mul(polygons.len()));
            let mut formula_or_band = if metric == AnalyticsMetric::SlopeDeg {
                "Slope".to_owned()
            } else {
                band_math_formula_label
                    .clone()
                    .unwrap_or_else(|| "Band 1".to_owned())
            };
            let mut unit: Option<String> =
                (metric == AnalyticsMetric::SlopeDeg).then(|| "°".to_owned());
            let mut crs = String::new();
            let mut scl_mask_bits = band_math_style
                .as_ref()
                .and_then(|s| s.scl_mask_enabled.then_some(s.scl_mask_bits));

            for (done_idx, ep) in epochs.iter().enumerate() {
                if cancel.is_cancelled() {
                    return Err("cancelled".to_owned());
                }
                let timestamp_utc = normalize_iso8601_utc(&ep.sort_key, &ep.date_label);
                epoch_infos.push(ZonalEpochInfo {
                    epoch_index: ep.epoch_idx,
                    date_label: ep.date_label.clone(),
                    timestamp_utc: timestamp_utc.clone(),
                });
                on_progress(AnalyticsProgress {
                    completed_epochs: done_idx,
                    total_epochs: total,
                    completed_chunks: 0,
                    total_chunks: 1,
                    current_label: ep.date_label.clone(),
                });

                let opened = open_timeline_epoch_for_eval(
                    &target.ctx,
                    ep,
                    band_math_style.as_ref(),
                    band_math_formula_label.as_deref(),
                    *preferred_band_index,
                    *single_nodata_override,
                    false,
                    cancel,
                );
                let mut spec = match opened {
                    Ok(s) => s,
                    Err(err) if cancel.is_cancelled() || err == "cancelled" => {
                        return Err("cancelled".to_owned());
                    }
                    Err(err) => {
                        all_rows.extend(failed_zonal_rows(
                            &polygons,
                            ep.epoch_idx,
                            &ep.date_label,
                            &timestamp_utc,
                            &err,
                        ));
                        continue;
                    }
                };

                if crs.is_empty() {
                    if metric == AnalyticsMetric::Default {
                        formula_or_band = spec.formula_or_band_label();
                    }
                    crs = spec.crs_label();
                }
                if unit.is_none() {
                    unit = spec.output_units();
                }
                if let Some(bits) = spec.scl_mask_bits_if_enabled() {
                    scl_mask_bits = Some(bits);
                }

                let scan_res = scan_zonal_epoch(
                    target,
                    &mut spec,
                    &polygons,
                    weighting,
                    metric,
                    EpochScanMeta {
                        epoch_index: ep.epoch_idx,
                        date_label: &ep.date_label,
                        timestamp_utc: &timestamp_utc,
                        completed_epochs: done_idx,
                        total_epochs: total,
                    },
                    &ctx,
                    &mut on_progress,
                );
                // Immediately release per-epoch remote prefetcher handles & file handles.
                drop(spec);

                match scan_res {
                    Ok(rows) => all_rows.extend(rows),
                    Err(EpochScanError::Cancelled) => return Err("cancelled".to_owned()),
                    Err(EpochScanError::Guardrail(msg)) => return Err(msg),
                    Err(EpochScanError::EpochFailed(err)) => {
                        all_rows.extend(failed_zonal_rows(
                            &polygons,
                            ep.epoch_idx,
                            &ep.date_label,
                            &timestamp_utc,
                            &err,
                        ));
                    }
                }
            }

            Ok(ZonalSeriesResult {
                layer_id: target.layer_id,
                layer_name: target.layer_name.clone(),
                aoi_name: aoi_name.to_owned(),
                formula_or_band,
                unit,
                crs,
                scl_mask_bits,
                weighting,
                polygons,
                epochs: epoch_infos,
                rows: all_rows,
            })
        }
        AnalyticsTargetKind::CatalogMosaic(mosaic) => {
            if metric == AnalyticsMetric::SlopeDeg {
                return Err(
                    "Slope (°) metric requires a single-band DEM/raster or global DEM mosaic layer"
                        .to_owned(),
                );
            }
            let total_epochs = if mosaic.scenes_a.is_empty() { 1 } else { 2 };
            let mut epoch_infos = Vec::with_capacity(total_epochs);
            let mut all_rows = Vec::with_capacity(total_epochs.saturating_mul(polygons.len()));
            let mut epoch_idx = 0usize;

            if !mosaic.scenes_a.is_empty() {
                let fallback_label = mosaic.epoch_a_label.as_deref().unwrap_or("Epoch A");
                let (info, rows) = scan_zonal_catalog_mosaic_stack(
                    target,
                    &mosaic.scenes_a,
                    &polygons,
                    weighting,
                    epoch_idx,
                    fallback_label,
                    epoch_idx,
                    total_epochs,
                    &ctx,
                    &mut on_progress,
                )?;
                epoch_infos.push(info);
                all_rows.extend(rows);
                epoch_idx += 1;
            }
            let (info_b, rows_b) = scan_zonal_catalog_mosaic_stack(
                target,
                &mosaic.scenes_b,
                &polygons,
                weighting,
                epoch_idx,
                &mosaic.epoch_b_label,
                epoch_idx,
                total_epochs,
                &ctx,
                &mut on_progress,
            )?;
            epoch_infos.push(info_b);
            all_rows.extend(rows_b);

            let first_spec = &mosaic.scenes_b[0].spec;
            Ok(ZonalSeriesResult {
                layer_id: target.layer_id,
                layer_name: target.layer_name.clone(),
                aoi_name: aoi_name.to_owned(),
                formula_or_band: mosaic.formula_label.clone(),
                unit: first_spec.output_units(),
                crs: first_spec.crs_label(),
                scl_mask_bits: first_spec.scl_mask_bits_if_enabled(),
                weighting,
                polygons,
                epochs: epoch_infos,
                rows: all_rows,
            })
        }
    }
}

struct CatalogGridGroup<'a> {
    mgrs_tile: Option<&'a str>,
    ref_frame: Arc<Frame>,
    ref_w: u32,
    ref_h: u32,
    scenes: Vec<&'a CatalogMosaicEvalScene>,
}

/// Evaluate one topmost-first catalog mosaic scene stack across `polygons` with
/// exact cloud-hole fallback (`CloudFreeComposite`) and zero double-counting
/// across overlapping MGRS tile seams.
#[expect(
    clippy::too_many_arguments,
    reason = "catalog mosaic zonal scanner bundles target, scene stack, polygons, weighting, epoch indices, and progress callback"
)]
fn scan_zonal_catalog_mosaic_stack(
    target: &EvalLayerTarget<AnalyticsTargetKind>,
    scenes: &[CatalogMosaicEvalScene],
    polygons: &[AoiPolygonInfo],
    weighting: WeightMode,
    epoch_index: usize,
    fallback_date_label: &str,
    completed_epochs: usize,
    total_epochs: usize,
    ctx: &DecodeContext<'_>,
    on_progress: &mut impl FnMut(AnalyticsProgress),
) -> Result<(ZonalEpochInfo, Vec<PolygonEpochRow>), String> {
    let mut groups: Vec<CatalogGridGroup<'_>> = Vec::new();
    for scene in scenes {
        let r = scene.spec.reference_input();
        let mgrs = scene.provenance.mgrs_tile.as_deref();
        if let Some(g) = groups.iter_mut().find(|g| {
            g.ref_w == r.width()
                && g.ref_h == r.height()
                && g.ref_frame.as_ref() == r.frame.as_ref()
                && g.mgrs_tile == mgrs
        }) {
            g.scenes.push(scene);
        } else {
            groups.push(CatalogGridGroup {
                mgrs_tile: mgrs,
                ref_frame: Arc::clone(&r.frame),
                ref_w: r.width(),
                ref_h: r.height(),
                scenes: vec![scene],
            });
        }
    }

    let present_mgrs: std::collections::HashSet<&str> =
        groups.iter().filter_map(|g| g.mgrs_tile).collect();
    let multi_group = groups.len() > 1;

    let mut accumulators: Vec<ZonalAccumulator> = polygons
        .iter()
        .map(|p| {
            let seed = ((epoch_index as u64).wrapping_add(1) << 32) ^ (p.polygon_index as u64 + 1);
            ZonalAccumulator::new(p.area_m2, seed)
        })
        .collect();
    let mut poly_scene_ids: Vec<Vec<String>> = vec![Vec::new(); polygons.len()];
    let mut contributing_dates: Vec<(String, String)> = Vec::new();
    let mut cumulative_bbox_px = 0u64;

    for (group_idx, group) in groups.iter().enumerate() {
        if ctx.cancel.is_cancelled() {
            return Err("cancelled".to_owned());
        }
        let first_ref = group.scenes[0].spec.reference_input();
        let Some(PreparedZonalGrid { projected, plans }) =
            prepare_projected_zonal_grid(first_ref, polygons, &mut cumulative_bbox_px, ctx.cancel)
                .map_err(|err| match err {
                    EpochScanError::Cancelled => "cancelled".to_owned(),
                    EpochScanError::Guardrail(msg) | EpochScanError::EpochFailed(msg) => msg,
                })?
        else {
            continue;
        };

        let mut evaluators: Vec<PreparedScalarEvaluator> = group
            .scenes
            .iter()
            .map(|s| {
                PreparedScalarEvaluator::new(
                    s.spec.clone(),
                    Arc::clone(&group.ref_frame),
                    group.ref_w,
                    group.ref_h,
                    true,
                )
            })
            .collect();
        let batch_cap = safe_remote_batch_cap_bytes(first_ref, target.net().as_ref());
        let max_sec_ratio = evaluators
            .iter()
            .map(PreparedScalarEvaluator::max_secondary_area_ratio)
            .fold(1.0_f64, f64::max);
        let effective_cap = ((MAX_REF_BATCH_DECODED_BYTES as f64)
            / (max_sec_ratio * (evaluators.len().max(1) as f64)))
            .max(65_536.0) as usize;
        let batches = partition_ref_batches(&plans, batch_cap, effective_cap);
        let total_chunks = plans.len().max(1);
        let mut done_chunks = 0usize;
        let mut scratch: Vec<Option<f64>> = Vec::with_capacity(4);

        for range in batches {
            if ctx.cancel.is_cancelled() {
                return Err("cancelled".to_owned());
            }
            on_progress(AnalyticsProgress {
                completed_epochs,
                total_epochs,
                completed_chunks: done_chunks,
                total_chunks,
                current_label: fallback_date_label.to_owned(),
            });
            let mut active_rects = Vec::new();
            for plan in &plans[range.clone()] {
                for proj in &projected {
                    if let Some(inter) = intersect_rects(plan.rect, proj.bounds) {
                        active_rects.push(inter);
                    }
                }
            }
            if active_rects.is_empty() {
                done_chunks += range.len();
                continue;
            }
            for eval in &mut evaluators {
                eval.update_for_rects(&target.ctx, &active_rects, ChunkCachePolicy::ReadOnly, ctx)?;
            }

            for plan in &plans[range.clone()] {
                for proj in &projected {
                    if !rects_intersect(proj.bounds, plan.rect) {
                        continue;
                    }
                    let acc = &mut accumulators[proj.polygon_index];
                    let seen_ids = &mut poly_scene_ids[proj.polygon_index];
                    proj.for_each_covered_pixel(plan.rect, |px, py| {
                        if multi_group {
                            let fx = (f64::from(px) + 0.5) / f64::from(group.ref_w.max(1));
                            let fy = (f64::from(py) + 0.5) / f64::from(group.ref_h.max(1));
                            let (lat, lon) = group.ref_frame.geodetic(fx, fy);
                            let owned = if let Some(my_mgrs) = group.mgrs_tile
                                && let Some(pt_mgrs) = wgs84_to_mgrs_tile(lat, lon)
                                && present_mgrs.contains(pt_mgrs.as_str())
                            {
                                pt_mgrs == my_mgrs
                                    && !groups[..group_idx].iter().any(|earlier| {
                                        earlier.mgrs_tile == group.mgrs_tile
                                            && earlier.ref_frame.fraction_at(lat, lon).is_some()
                                    })
                            } else {
                                !groups[..group_idx].iter().any(|earlier| {
                                    earlier.ref_frame.fraction_at(lat, lon).is_some()
                                })
                            };
                            if !owned {
                                return;
                            }
                        }
                        let mut any_masked = false;
                        for (scene_idx, eval) in evaluators.iter().enumerate() {
                            match eval.eval_pixel((px, py), &mut scratch) {
                                EvalPixelOutcome::Value(v) => {
                                    let w = pixel_weight(
                                        weighting,
                                        &group.ref_frame,
                                        group.ref_w,
                                        group.ref_h,
                                        px,
                                        py,
                                        1.0,
                                    );
                                    acc.push_valid(v, w);
                                    let prov = &group.scenes[scene_idx].provenance;
                                    if !seen_ids.contains(&prov.scene_id) {
                                        seen_ids.push(prov.scene_id.clone());
                                    }
                                    let acq =
                                        prov.acquisition_utc.as_deref().unwrap_or(&prov.date_label);
                                    let pair = (
                                        prov.date_label.clone(),
                                        normalize_iso8601_utc(acq, &prov.date_label),
                                    );
                                    if !contributing_dates.contains(&pair) {
                                        contributing_dates.push(pair);
                                    }
                                    return;
                                }
                                EvalPixelOutcome::SclMasked(_) => {
                                    any_masked = true;
                                }
                                EvalPixelOutcome::Nodata | EvalPixelOutcome::Unavailable => {}
                            }
                        }
                        if any_masked {
                            acc.push_scl_masked();
                        } else {
                            acc.push_nodata();
                        }
                    });
                }
                done_chunks += 1;
            }
        }
    }

    let (date_label, timestamp_utc) = if contributing_dates.len() == 1 {
        contributing_dates.remove(0)
    } else {
        (
            fallback_date_label.to_owned(),
            normalize_iso8601_utc(fallback_date_label, fallback_date_label),
        )
    };
    let joined_scene_ids: Vec<Option<String>> = poly_scene_ids
        .into_iter()
        .map(|ids| (!ids.is_empty()).then(|| ids.join("; ")))
        .collect();
    let rows = finalize_zonal_rows(
        polygons,
        accumulators,
        epoch_index,
        &date_label,
        &timestamp_utc,
        Some(&joined_scene_ids),
    );
    Ok((
        ZonalEpochInfo {
            epoch_index,
            date_label,
            timestamp_utc,
        },
        rows,
    ))
}
