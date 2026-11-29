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
    resolve_feature_ids,
};
use veldmap_core::sync::CancelToken;
use veldmap_core::tile::sample_terrain_from_3x3;
use veldmap_raster::{ChunkCachePolicy, DecodeContext, PixelRect, RegionChunkPlan};

use crate::colormap::sentinel2_scl_class_name;
use crate::layers::GeocellCoord;
use crate::layers::eval::{
    AnalyticsLayerTarget, AnalyticsTargetKind, BandInputSpec, DecodedBandWindow, EvalPixelOutcome,
    MAX_REF_BATCH_DECODED_BYTES, ProjectedPolygonMask, ScalarEvalSpec, SclMaskConfig,
    SlidingBandCache, collection_geocells, decode_band_rect_batched, decode_band_rects_batched,
    eval_scalar_from_samples, map_ref_pixel_to_band, map_ref_rect_to_band_rect,
    open_dem_mosaic_geocell_for_eval, open_timeline_epoch_for_eval, partition_ref_batches,
    prefetch_band_batch_with_retry, read_region_chunk_with_retry, safe_remote_batch_cap_bytes,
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
    target: &AnalyticsLayerTarget,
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
    let win = decode_band_rect_batched(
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

#[inline]
fn gather_3x3_window(
    px: u32,
    py: u32,
    width: u32,
    height: u32,
    mut sample: impl FnMut(u32, u32) -> Option<f64>,
) -> [[Option<f64>; 3]; 3] {
    let mut window = [[None; 3]; 3];
    for dy in -1_i32..=1 {
        let ny = py as i64 + i64::from(dy);
        if ny < 0 || ny >= i64::from(height) {
            continue;
        }
        for dx in -1_i32..=1 {
            let nx = px as i64 + i64::from(dx);
            if nx < 0 || nx >= i64::from(width) {
                continue;
            }
            window[(dy + 1) as usize][(dx + 1) as usize] = sample(nx as u32, ny as u32);
        }
    }
    window
}

/// Evaluate a single pixel `(lat_deg, lon_deg)` on one opened [`ScalarEvalSpec`]
/// using the chunk region reader (with remote prefetch + 1-retry `401`/`403`
/// refresh and `ChunkCachePolicy::ReadWrite`).
fn eval_pixel_on_spec(
    target: &AnalyticsLayerTarget,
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
            let win = decode_band_rect_batched(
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
                    let win = decode_band_rect_batched(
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
                    let win = decode_band_rect_batched(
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
    target: &AnalyticsLayerTarget,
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
        AnalyticsTargetKind::DemMosaic {
            preset,
            base_url,
            open_geocells,
            negative_ocean,
            ..
        } => {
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
                    target,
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
    }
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

/// Soft cap on decoded `f64` chunks retained in [`SlidingBandCache`] during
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
    target: &AnalyticsLayerTarget,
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
        // Use a single row-major budget-aware SlidingBandCache directly over
        // `plans` so each chunk + 1-px halo neighbor is fetched & decoded at
        // most once under `SLOPE_CACHE_MAX_BYTES` (eliminating 4x–10x re-decode
        // amplification across tile/strip boundaries).
        let z_to_metres = ref_band.vertical_to_metres;
        let mut halo_cache = SlidingBandCache::new();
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
    target: &AnalyticsLayerTarget,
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

    let (formula, ref_band, rest_bands, mut scl_opt, scl_mask) = match spec {
        ScalarEvalSpec::Single { input, .. } => {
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
            ));
        }
        ScalarEvalSpec::BandMath {
            formula,
            bands,
            scl,
            scl_mask,
            ..
        } => {
            if metric == AnalyticsMetric::SlopeDeg {
                return Err(EpochScanError::Guardrail(
                    "Slope (°) metric requires a single-band DEM/raster or global DEM mosaic layer"
                        .to_owned(),
                ));
            }
            let (first, rest) = bands.split_first_mut().ok_or_else(|| {
                EpochScanError::EpochFailed("Band Math spec missing reference band".to_owned())
            })?;
            (*formula, first, rest, scl.as_mut(), *scl_mask)
        }
    };

    let ref_frame = Arc::clone(&ref_band.frame);
    let ref_w = ref_band.width();
    let ref_h = ref_band.height();

    let mut bbox_px_sum = 0u64;
    let Some(PreparedZonalGrid { projected, plans }) =
        prepare_projected_zonal_grid(ref_band, polygons, &mut bbox_px_sum, ctx.cancel)?
    else {
        return Ok(finalize_zonal_rows(
            polygons,
            accumulators,
            meta.epoch_index,
            meta.date_label,
            meta.timestamp_utc,
        ));
    };
    let total_chunks = plans.len().max(1);

    // Compose direct pixel-to-pixel affines once when secondary bands / SCL
    // share `bands[0]`'s projected CRS (zero per-pixel trig).
    let sec_affines: Vec<Option<[f64; 6]>> = rest_bands
        .iter()
        .map(|b| ref_frame.pixel_affine_to(ref_w, ref_h, &b.frame, b.width(), b.height()))
        .collect();
    let scl_affine: Option<[f64; 6]> = scl_opt
        .as_deref()
        .filter(|_| scl_mask.enabled)
        .and_then(|s| ref_frame.pixel_affine_to(ref_w, ref_h, &s.frame, s.width(), s.height()));

    // When a secondary band is finer than `bands[0]` (e.g., 60 m ref + 10 m
    // secondary = 36x pixel area), scale down the reference decoded batch cap so
    // secondary decoded windows stay bounded in RAM.
    let mut max_sec_ratio = 1.0_f64;
    for (i, band) in rest_bands.iter().enumerate() {
        let ratio = sec_affines[i]
            .map(|m| (m[0] * m[4] - m[1] * m[3]).abs())
            .filter(|r| r.is_finite() && *r > 0.0)
            .unwrap_or_else(|| {
                let ref_px = f64::from(ref_w.max(1)) * f64::from(ref_h.max(1));
                let dst_px = f64::from(band.width().max(1)) * f64::from(band.height().max(1));
                dst_px / ref_px
            });
        max_sec_ratio = max_sec_ratio.max(ratio);
    }
    let effective_ref_decoded_cap =
        ((MAX_REF_BATCH_DECODED_BYTES as f64) / max_sec_ratio).max(65_536.0) as usize;

    let batch_cap = safe_remote_batch_cap_bytes(ref_band, target.net().as_ref());
    let batches = partition_ref_batches(&plans, batch_cap, effective_ref_decoded_cap);

    let mut ref_refreshed = false;
    let mut sec_refreshed = vec![false; rest_bands.len()];
    let mut scl_refreshed = false;
    let mut band_vals: Vec<Option<f64>> = vec![None; 1 + rest_bands.len()];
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

        // Compute the tight per-(chunk ∩ polygon) reference sub-rects so
        // spatially disjoint polygons never cause BandMath secondary/SCL bands
        // to download or decode intervening empty space.
        let active_ref_rects: Vec<PixelRect> = if rest_bands.is_empty() && !scl_mask.enabled {
            Vec::new()
        } else {
            let mut rects = Vec::new();
            for chunk in &ref_chunks {
                for proj in &projected {
                    if let Some(inter) = intersect_rects(chunk.rect, proj.bounds) {
                        rects.push(inter);
                    }
                }
            }
            rects
        };

        // 2. Decode strictly intersecting secondary band windows sequentially
        //    (dropping each RemotePin before starting the next band).
        let mut sec_windows: Vec<Option<DecodedBandWindow>> = Vec::with_capacity(rest_bands.len());
        for (i, band) in rest_bands.iter_mut().enumerate() {
            let mapped_rects: Vec<PixelRect> = active_ref_rects
                .iter()
                .filter_map(|&r| {
                    map_ref_rect_to_band_rect(r, &ref_frame, ref_w, ref_h, band, sec_affines[i])
                })
                .collect();
            if mapped_rects.is_empty() {
                sec_windows.push(None);
            } else {
                let win = decode_band_rects_batched(
                    &target.ctx,
                    band,
                    &mapped_rects,
                    ChunkCachePolicy::ReadOnly,
                    &mut sec_refreshed[i],
                    ctx,
                )
                .map_err(|e| EpochScanError::from_io_err(e, ctx.cancel))?;
                sec_windows.push(Some(win));
            }
        }

        // 3. Decode strictly intersecting `SCL` window only when masking is active.
        let scl_window = if scl_mask.enabled
            && let Some(scl_band) = scl_opt.as_deref_mut()
        {
            let mapped_rects: Vec<PixelRect> = active_ref_rects
                .iter()
                .filter_map(|&r| {
                    map_ref_rect_to_band_rect(r, &ref_frame, ref_w, ref_h, scl_band, scl_affine)
                })
                .collect();
            if mapped_rects.is_empty() {
                None
            } else {
                Some(
                    decode_band_rects_batched(
                        &target.ctx,
                        scl_band,
                        &mapped_rects,
                        ChunkCachePolicy::ReadOnly,
                        &mut scl_refreshed,
                        ctx,
                    )
                    .map_err(|e| EpochScanError::from_io_err(e, ctx.cancel))?,
                )
            }
        } else {
            None
        };

        // 4. Evaluate covered pixels across intersecting polygons.
        for chunk in &ref_chunks {
            for proj in &projected {
                if !rects_intersect(proj.bounds, chunk.rect) {
                    continue;
                }
                let acc = &mut accumulators[proj.polygon_index];
                proj.for_each_covered_pixel(chunk.rect, |px, py| {
                    let scl_class = match (&scl_window, scl_opt.as_deref()) {
                        (Some(win), Some(scl_band)) => map_ref_pixel_to_band(
                            px, py, &ref_frame, ref_w, ref_h, scl_band, scl_affine,
                        )
                        .and_then(|(sx, sy)| {
                            win.sample_scl_class(sx, sy, scl_band.nodata_class_lt_32)
                        }),
                        _ => None,
                    };
                    band_vals[0] = chunk.sample_f64(px, py);
                    for (i, band) in rest_bands.iter().enumerate() {
                        band_vals[1 + i] = sec_windows[i].as_ref().and_then(|win| {
                            map_ref_pixel_to_band(
                                px,
                                py,
                                &ref_frame,
                                ref_w,
                                ref_h,
                                band,
                                sec_affines[i],
                            )
                            .and_then(|(bx, by)| win.sample_f64(bx, by))
                        });
                    }
                    match eval_scalar_from_samples(
                        Some(formula),
                        &band_vals,
                        false,
                        scl_class,
                        false,
                        scl_mask,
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
) -> Vec<PolygonEpochRow> {
    polygons
        .iter()
        .zip(accumulators)
        .map(|(poly, acc)| {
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
    target: &AnalyticsLayerTarget,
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
        AnalyticsTargetKind::DemMosaic {
            preset,
            base_url,
            open_geocells,
            negative_ocean,
            ..
        } => {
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
            let rows = finalize_zonal_rows(&polygons, accumulators, 0, "Current", "");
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
                    target,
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
    }
}
