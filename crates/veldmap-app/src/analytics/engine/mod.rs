//! Off-UI-thread analytical scan engine driving zoom-invariant 1D pixel
//! time-series and multi-polygon AOI zonal statistics over local rasters,
//! Band Math recipes, remote HTTP Range COGs, multi-temporal `Timeline`
//! layers, `DemMosaic` layers, and bounded seasonal `CatalogTemporalMosaic`
//! series.
//!
//! ## Safety & Memory Invariants
//! - Never holds more than one `RemotePin` at a time and caps each remote
//!   prefetch batch to `<= PrefetchBudget::cap_bytes() / 2`, preventing
//!   `InvalidInput` rejections and `PrefetchBudget` deadlocks with live
//!   viewport streaming.
//! - Streams unopened `Timeline` and `CatalogMosaicSeriesPlan` epochs
//!   sequentially using the workspace `scope_epoch` and cloned
//!   `StacItemFlightCache`, dropping each epoch's remote prefetcher handles
//!   immediately after scanning without mutating `LayerStack` or thrashing the
//!   interactive GPU LRU.
//! - Retries HTTP `401`/`403` mid-scan range failures at most once per epoch
//!   via origin-fenced STAC refresh, and records partial-failure rows rather
//!   than discarding successful epochs.

mod catalog_series;
mod zonal;

use veldmap_core::geo::{FeatureTable, GeoJsonGeometry, GeoPoint, polygon_area_m2};
use veldmap_core::sync::CancelToken;
use veldmap_core::tile::sample_terrain_from_3x3;
use veldmap_raster::{ChunkCachePolicy, DecodeContext, PixelRect};

use crate::layers::GeocellCoord;
use crate::layers::eval::{
    AnalyticsTargetKind, BandInputSpec, BandWindowReader, DemMosaicTarget, EvalBandInput,
    EvalLayerTarget, EvalPixelOutcome, QaMaskConfig, ScalarEvalSpec, eval_scalar_from_samples,
    gather_3x3_window, open_dem_mosaic_geocell_for_eval, open_timeline_epoch_for_eval,
    table_geocells,
};

use super::csv::normalize_iso8601_utc;
use super::stats::ZonalAccumulator;
use super::types::{
    AnalyticsMetric, AnalyticsProgress, AoiPolygonInfo, EpochRowStatus, PixelEpochPoint,
    PixelSeriesResult, SecondaryMetricPolygonRow, SecondaryZonalMetric, WeightMode, ZonalEpochInfo,
    ZonalSeriesResult,
};

use catalog_series::{run_catalog_mosaic_pixel_series, run_catalog_mosaic_zonal_series};
use zonal::{
    EpochScanError, EpochScanMeta, failed_zonal_rows, finalize_zonal_rows, pixel_angular_area_deg2,
    pixel_owned_by_geocell, scan_zonal_epoch, scan_zonal_scene_stack, scan_zonal_slope_into,
};

/// Upper guardrail on summed clipped AOI bounding-box pixels per epoch so
/// accidental continental AOIs at 10 m GSD fail fast with an actionable notice
/// instead of stalling for minutes.
pub(super) const MAX_AOI_PIXELS_PER_EPOCH: u64 = 25_000_000;

/// Upper guardrail on distinct `1°×1°` geocells scanned for a single AOI
/// zonal query over a global `DemMosaic` layer.
const MAX_AOI_MOSAIC_GEOCELLS: usize = 16;

pub(super) const SLOPE_REQUIRES_SINGLE_BAND_ERR: &str =
    "Slope (°) metric requires a single-band DEM/raster or global DEM mosaic layer";

pub(super) fn reject_slope_metric(metric: AnalyticsMetric) -> Result<(), String> {
    if metric == AnalyticsMetric::SlopeDeg {
        Err(SLOPE_REQUIRES_SINGLE_BAND_ERR.to_owned())
    } else {
        Ok(())
    }
}

/// Extract all polygon / multi-polygon features from `table` with deterministic
/// resolved feature identifiers, original `feature_row_index` alignment, exact
/// Karney WGS84 geodesic areas, and optional source-CRS planar areas.
pub(super) fn extract_aoi_polygons(table: &FeatureTable) -> Vec<AoiPolygonInfo> {
    let mut out = Vec::new();
    for (idx, geom) in table.geometries().iter().enumerate() {
        let Some(geometry) = geom.as_ref() else {
            continue;
        };
        let area_m2 = match geometry {
            GeoJsonGeometry::Polygon(p) => polygon_area_m2(p),
            GeoJsonGeometry::MultiPolygon(ps) => ps.iter().map(polygon_area_m2).sum(),
            _ => continue,
        };
        let planar_area_m2 = table.feature_planar_area_m2(idx).map(|m| m.area_m2);
        let id = table
            .feature_id(idx)
            .map_or_else(|| format!("feature_{idx}"), str::to_owned);
        let name = table
            .feature_name(idx)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map_or_else(|| id.clone(), str::to_owned);
        out.push(AoiPolygonInfo {
            polygon_index: out.len(),
            feature_row_index: idx,
            id,
            name,
            area_m2,
            planar_area_m2,
            geometry: geometry.clone(),
        });
    }
    out
}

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
    let mut win = BandWindowReader::decode_rect(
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
pub(super) fn eval_pixel_on_spec(
    target: &EvalLayerTarget<AnalyticsTargetKind>,
    spec: &mut ScalarEvalSpec,
    lat_deg: f64,
    lon_deg: f64,
    metric: AnalyticsMetric,
    ctx: &DecodeContext<'_>,
) -> Result<(EvalPixelOutcome, Option<u32>, Option<String>), String> {
    match spec {
        ScalarEvalSpec::Single { input, .. } => {
            if metric == AnalyticsMetric::SlopeDeg {
                let outcome = eval_pixel_slope_on_band(target, input, lat_deg, lon_deg, ctx)?;
                return Ok((outcome, None, None));
            }
            let mut refreshed_once = false;
            let Some((px, py)) = input.pixel_at(lat_deg, lon_deg) else {
                return Ok((EvalPixelOutcome::Nodata, None, None));
            };
            let mut win = BandWindowReader::decode_rect(
                &target.ctx,
                input,
                PixelRect::new(px, py, 1, 1),
                ChunkCachePolicy::ReadWrite,
                &mut refreshed_once,
                ctx,
            )?;
            let val = win.sample_f64(px, py);
            let outcome = eval_scalar_from_samples(
                None,
                &[val],
                false,
                None,
                false,
                &QaMaskConfig::disabled(),
            );
            Ok((outcome, None, None))
        }
        ScalarEvalSpec::BandMath {
            expr,
            bands,
            qa,
            qa_mask,
            ..
        } => {
            reject_slope_metric(metric)?;
            let mut vals = Vec::with_capacity(bands.len());
            for band_input in bands.iter_mut() {
                match band_input {
                    EvalBandInput::Single(band) => {
                        let mut band_refreshed = false;
                        if let Some((px, py)) = band.pixel_at(lat_deg, lon_deg) {
                            let mut win = BandWindowReader::decode_rect(
                                &target.ctx,
                                band,
                                PixelRect::new(px, py, 1, 1),
                                ChunkCachePolicy::ReadWrite,
                                &mut band_refreshed,
                                ctx,
                            )?;
                            vals.push(win.sample_f64(px, py).map(|v| v * band.value_scale));
                        } else {
                            vals.push(None);
                        }
                    }
                    EvalBandInput::DemMosaic {
                        target: dm_target,
                        value_scale,
                    } => {
                        let val = if let Some(coord) = GeocellCoord::from_lat_lon(lat_deg, lon_deg)
                            && !dm_target.negative_ocean.contains(&coord)
                        {
                            let mut geocell_opt = dm_target.open_geocells.get(&coord).cloned();
                            if geocell_opt.is_none() {
                                geocell_opt = open_dem_mosaic_geocell_for_eval(
                                    &target.ctx,
                                    dm_target.preset,
                                    &dm_target.base_url,
                                    coord,
                                    ctx.cancel,
                                )?;
                            }
                            if let Some(mut geocell) = geocell_opt
                                && let Some((px, py)) = geocell.pixel_at(lat_deg, lon_deg)
                            {
                                let mut refreshed = false;
                                let mut win = BandWindowReader::decode_rect(
                                    &target.ctx,
                                    &mut geocell,
                                    PixelRect::new(px, py, 1, 1),
                                    ChunkCachePolicy::ReadWrite,
                                    &mut refreshed,
                                    ctx,
                                )?;
                                win.sample_f64(px, py)
                                    .map(|v| v * geocell.vertical_to_metres * *value_scale)
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        vals.push(val);
                    }
                }
            }
            let qa_value = if let Some(qa_band) = qa.as_deref_mut() {
                let mut qa_refreshed = false;
                if let Some((px, py)) = qa_band.pixel_at(lat_deg, lon_deg) {
                    let mut win = BandWindowReader::decode_rect(
                        &target.ctx,
                        qa_band,
                        PixelRect::new(px, py, 1, 1),
                        ChunkCachePolicy::ReadWrite,
                        &mut qa_refreshed,
                        ctx,
                    )?;
                    win.sample_qa_value(px, py, qa_band.qa_maskable_nodata)
                } else {
                    None
                }
            } else {
                None
            };
            let qa_label = qa_value.and_then(|v| qa_mask.schema.describe_value(v));
            let outcome = eval_scalar_from_samples(
                Some(expr.as_ref()),
                &vals,
                false,
                qa_value,
                false,
                qa_mask,
            );
            Ok((outcome, qa_value, qa_label))
        }
    }
}

pub(super) fn outcome_to_pixel_status(outcome: EvalPixelOutcome) -> (EpochRowStatus, Option<f64>) {
    match outcome {
        EvalPixelOutcome::Value(v) => (EpochRowStatus::Ok, Some(v)),
        EvalPixelOutcome::QaMasked(_) => (EpochRowStatus::QaMasked, None),
        EvalPixelOutcome::Nodata | EvalPixelOutcome::Unavailable => (EpochRowStatus::Nodata, None),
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
            let (outcome, qa_value, qa_label) =
                eval_pixel_on_spec(target, &mut spec, point.lat, point.lon, metric, &ctx)?;
            let (status, value) = outcome_to_pixel_status(outcome);
            let pt = PixelEpochPoint {
                epoch_index: 0,
                date_label: "Current".to_owned(),
                timestamp_utc: String::new(),
                scene_id: None,
                status,
                value,
                qa_value,
                qa_label,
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
                qa_mask_bits: spec.qa_mask_bits_if_enabled().filter(|&b| b != 0),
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
                let (o, _, _) =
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
                qa_mask_bits: None,
                lat_deg: point.lat,
                lon_deg: point.lon,
                points: vec![PixelEpochPoint {
                    epoch_index: 0,
                    date_label: coord.short_label(),
                    timestamp_utc: String::new(),
                    scene_id: None,
                    status,
                    value,
                    qa_value: None,
                    qa_label: None,
                    cloud_cover: None,
                    error: None,
                }],
            })
        }
        AnalyticsTargetKind::Timeline {
            epochs,
            band_math_style,
            band_math_formula_label,
            preferred_band,
            single_nodata_override,
        } => {
            if band_math_style.is_some() {
                reject_slope_metric(metric)?;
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
            let mut qa_mask_bits = band_math_style
                .as_ref()
                .and_then(|s| (s.qa_mask_enabled && s.qa_mask_bits != 0).then_some(s.qa_mask_bits));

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
                    *preferred_band,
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
                        points.push(PixelEpochPoint {
                            epoch_index: ep.epoch_idx,
                            date_label: ep.date_label.clone(),
                            timestamp_utc,
                            scene_id: Some(ep.label.clone()),
                            status: EpochRowStatus::Failed,
                            value: None,
                            qa_value: None,
                            qa_label: None,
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
                if let Some(bits) = spec.qa_mask_bits_if_enabled().filter(|&b| b != 0) {
                    qa_mask_bits = Some(bits);
                }

                let eval_res =
                    eval_pixel_on_spec(target, &mut spec, point.lat, point.lon, metric, &ctx);
                drop(spec);

                match eval_res {
                    Ok((outcome, qa_value, qa_label)) => {
                        let (status, value) = outcome_to_pixel_status(outcome);
                        points.push(PixelEpochPoint {
                            epoch_index: ep.epoch_idx,
                            date_label: ep.date_label.clone(),
                            timestamp_utc,
                            scene_id: Some(ep.label.clone()),
                            status,
                            value,
                            qa_value,
                            qa_label,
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
                            qa_value: None,
                            qa_label: None,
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
                qa_mask_bits,
                lat_deg: point.lat,
                lon_deg: point.lon,
                points,
            })
        }
        AnalyticsTargetKind::CatalogMosaic { eval, series } => run_catalog_mosaic_pixel_series(
            target,
            eval,
            series,
            point,
            metric,
            &ctx,
            &mut on_progress,
        ),
    }
}

/// Run a multi-polygon AOI zonal statistics / temporal series job off the UI
/// thread, invoking `on_progress` as epochs and chunks complete.
pub(crate) fn run_zonal_series_job(
    target: &EvalLayerTarget<AnalyticsTargetKind>,
    aoi_name: &str,
    table: &FeatureTable,
    weighting: WeightMode,
    metric: AnalyticsMetric,
    cancel: &CancelToken,
    mut on_progress: impl FnMut(AnalyticsProgress),
) -> Result<ZonalSeriesResult, String> {
    let polygons = extract_aoi_polygons(table);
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
            .map_err(EpochScanError::into_string)?;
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
                qa_mask_bits: spec.qa_mask_bits_if_enabled().filter(|&b| b != 0),
                weighting,
                polygons,
                epochs: vec![ZonalEpochInfo {
                    epoch_index: 0,
                    date_label: "Current".to_owned(),
                    timestamp_utc: String::new(),
                }],
                rows,
                secondary_metrics: Vec::new(),
            })
        }
        AnalyticsTargetKind::DemMosaic(DemMosaicTarget {
            preset,
            base_url,
            open_geocells,
            negative_ocean,
        }) => {
            let geocells = table_geocells(table, MAX_AOI_MOSAIC_GEOCELLS).map_err(|_| {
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
                let cell_meta = EpochScanMeta {
                    epoch_index: 0,
                    date_label: &cell_label,
                    timestamp_utc: "",
                    completed_epochs: cell_idx,
                    total_epochs: total_cells,
                };
                let scan_res = if metric == AnalyticsMetric::SlopeDeg {
                    scan_zonal_slope_into(
                        target,
                        &mut band,
                        &polygons,
                        &mut accumulators,
                        weighting,
                        Some(coord),
                        &mut cumulative_bbox_px,
                        &cell_meta,
                        &ctx,
                        &mut on_progress,
                    )
                } else {
                    let area_scale = if weighting == WeightMode::CosLat {
                        pixel_angular_area_deg2(&band.frame, band.width(), band.height())
                    } else {
                        1.0
                    };
                    let spec = ScalarEvalSpec::Single {
                        input: band,
                        band_label: cell_label.clone(),
                    };
                    let res = scan_zonal_scene_stack(
                        target,
                        &[&spec],
                        &polygons,
                        &mut accumulators,
                        weighting,
                        area_scale,
                        &mut cumulative_bbox_px,
                        &cell_meta,
                        &ctx,
                        |frame, w, h, px, py| pixel_owned_by_geocell(frame, w, h, px, py, coord),
                        |_, _| {},
                        &mut on_progress,
                    );
                    drop(spec);
                    res
                };
                scan_res.map_err(EpochScanError::into_string)?;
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
                qa_mask_bits: None,
                weighting,
                polygons,
                epochs: vec![ZonalEpochInfo {
                    epoch_index: 0,
                    date_label: "Current".to_owned(),
                    timestamp_utc: String::new(),
                }],
                rows,
                secondary_metrics: Vec::new(),
            })
        }
        AnalyticsTargetKind::Timeline {
            epochs,
            band_math_style,
            band_math_formula_label,
            preferred_band,
            single_nodata_override,
        } => {
            if band_math_style.is_some() {
                reject_slope_metric(metric)?;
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
            let mut qa_mask_bits = band_math_style
                .as_ref()
                .and_then(|s| (s.qa_mask_enabled && s.qa_mask_bits != 0).then_some(s.qa_mask_bits));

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
                    *preferred_band,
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
                if let Some(bits) = spec.qa_mask_bits_if_enabled().filter(|&b| b != 0) {
                    qa_mask_bits = Some(bits);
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
                qa_mask_bits,
                weighting,
                polygons,
                epochs: epoch_infos,
                rows: all_rows,
                secondary_metrics: Vec::new(),
            })
        }
        AnalyticsTargetKind::CatalogMosaic { eval, series } => run_catalog_mosaic_zonal_series(
            target,
            eval,
            series,
            aoi_name,
            polygons,
            weighting,
            metric,
            &ctx,
            &mut on_progress,
        ),
    }
}

/// One native-grid raster pass specification for single- or multi-layer AOI
/// zonal analytics (`AnalyticsCmd::ZonalSeries`).
pub(crate) struct ZonalPassSpec {
    pub(crate) target: EvalLayerTarget<AnalyticsTargetKind>,
    pub(crate) metric: AnalyticsMetric,
    pub(crate) weighting: WeightMode,
}

/// Placeholder for an expected secondary metric whose backing layer is absent
/// (e.g. Forestry stand analytics when no `DemMosaic` / DEM layer is loaded).
#[derive(Clone, Debug)]
pub(crate) struct MissingSecondaryMetric {
    pub(crate) layer_name: String,
    pub(crate) metric_label: String,
    pub(crate) unit: Option<String>,
    pub(crate) weighting: WeightMode,
    pub(crate) reason: String,
}

fn remap_pass_progress(
    pass_idx: usize,
    total_passes: usize,
    pass_title: &str,
    inner: AnalyticsProgress,
) -> AnalyticsProgress {
    let frac = inner.fraction();
    let scaled = (frac * 1000.0).round().clamp(0.0, 1000.0) as usize;
    AnalyticsProgress {
        completed_epochs: pass_idx,
        total_epochs: total_passes.max(1),
        completed_chunks: scaled,
        total_chunks: 1000,
        current_label: format!(
            "Pass {}/{} ({pass_title}) · {}",
            pass_idx + 1,
            total_passes.max(1),
            inner.current_label
        ),
    }
}

fn secondary_metric_from_zonal_result(
    pass: &ZonalPassSpec,
    res: ZonalSeriesResult,
) -> SecondaryZonalMetric {
    let latest_epoch_id = res.epochs.last().map(|e| e.epoch_index);
    let mut rows = Vec::with_capacity(res.polygons.len());
    for poly in &res.polygons {
        let matched = latest_epoch_id.and_then(|eid| {
            res.rows
                .iter()
                .find(|r| r.polygon_index == poly.polygon_index && r.epoch_index == eid)
        });
        let (status, stats, error) = match matched {
            Some(r) => (r.status, r.stats.clone(), r.error.clone()),
            None => (
                EpochRowStatus::Nodata,
                super::types::PolygonZonalStats {
                    area_m2: poly.area_m2,
                    ..super::types::PolygonZonalStats::default()
                },
                None,
            ),
        };
        rows.push(SecondaryMetricPolygonRow {
            polygon_index: poly.polygon_index,
            feature_row_index: poly.feature_row_index,
            status,
            stats,
            error,
        });
    }
    SecondaryZonalMetric {
        layer_id: Some(pass.target.layer_id),
        layer_name: res.layer_name,
        metric_label: res.formula_or_band,
        unit: res.unit,
        crs: res.crs,
        weighting: res.weighting,
        error: None,
        rows,
    }
}

/// Run a sequential multi-layer native-grid AOI zonal join (e.g., Forestry
/// Pass 1 `DemMosaic` `CosLat` `SlopeDeg` — dropping its `32 MiB` halo cache
/// completely before Pass 2 optical `dNBR` `Unweighted` runs) joined by
/// `feature_row_index`, with normalized multi-pass progress, immediate
/// `Cancelled` propagation, and independent per-metric partial-failure /
/// missing-layer degradation.
pub(crate) fn run_zonal_join_job(
    primary: &ZonalPassSpec,
    secondary_passes: &[ZonalPassSpec],
    missing_secondary: &[MissingSecondaryMetric],
    aoi_name: &str,
    table: &FeatureTable,
    cancel: &CancelToken,
    mut on_progress: impl FnMut(AnalyticsProgress),
) -> Result<ZonalSeriesResult, String> {
    if secondary_passes.is_empty() && missing_secondary.is_empty() {
        return run_zonal_series_job(
            &primary.target,
            aoi_name,
            table,
            primary.weighting,
            primary.metric,
            cancel,
            on_progress,
        );
    }

    let total_passes = secondary_passes.len() + 1;
    let mut secondary_metrics: Vec<SecondaryZonalMetric> =
        Vec::with_capacity(secondary_passes.len() + missing_secondary.len());
    let mut any_secondary_ok = false;

    // Run secondary passes FIRST (e.g., Pass 1 `DemMosaic` `SlopeDeg` with
    // `WeightMode::CosLat`) so any `32 MiB` slope halo cache is dropped before
    // the primary optical pass allocates its buffers.
    for (pass_idx, sec) in secondary_passes.iter().enumerate() {
        if cancel.is_cancelled() {
            return Err("cancelled".to_owned());
        }
        let pass_title = if sec.metric == AnalyticsMetric::SlopeDeg {
            "Slope (°)"
        } else {
            sec.target.layer_name.as_str()
        };
        let sec_res = run_zonal_series_job(
            &sec.target,
            aoi_name,
            table,
            sec.weighting,
            sec.metric,
            cancel,
            |inner| {
                on_progress(remap_pass_progress(
                    pass_idx,
                    total_passes,
                    pass_title,
                    inner,
                ));
            },
        );
        match sec_res {
            Ok(zonal_sec) => {
                any_secondary_ok = true;
                secondary_metrics.push(secondary_metric_from_zonal_result(sec, zonal_sec));
            }
            Err(err) if cancel.is_cancelled() || err == "cancelled" => {
                return Err("cancelled".to_owned());
            }
            Err(err) => {
                let (metric_label, unit) = match sec.metric {
                    AnalyticsMetric::SlopeDeg => ("Slope".to_owned(), Some("°".to_owned())),
                    AnalyticsMetric::Default => (sec.target.layer_name.clone(), None),
                };
                secondary_metrics.push(SecondaryZonalMetric {
                    layer_id: Some(sec.target.layer_id),
                    layer_name: sec.target.layer_name.clone(),
                    metric_label,
                    unit,
                    crs: String::new(),
                    weighting: sec.weighting,
                    error: Some(err),
                    rows: Vec::new(),
                });
            }
        }
    }

    for missing in missing_secondary {
        secondary_metrics.push(SecondaryZonalMetric {
            layer_id: None,
            layer_name: missing.layer_name.clone(),
            metric_label: missing.metric_label.clone(),
            unit: missing.unit.clone(),
            crs: String::new(),
            weighting: missing.weighting,
            error: Some(missing.reason.clone()),
            rows: Vec::new(),
        });
    }

    if cancel.is_cancelled() {
        return Err("cancelled".to_owned());
    }

    let primary_pass_idx = secondary_passes.len();
    let primary_title = primary.target.layer_name.as_str();
    let primary_res = run_zonal_series_job(
        &primary.target,
        aoi_name,
        table,
        primary.weighting,
        primary.metric,
        cancel,
        |inner| {
            if total_passes > 1 {
                on_progress(remap_pass_progress(
                    primary_pass_idx,
                    total_passes,
                    primary_title,
                    inner,
                ));
            } else {
                on_progress(inner);
            }
        },
    );

    match primary_res {
        Ok(mut zonal) => {
            zonal.secondary_metrics = secondary_metrics;
            Ok(zonal)
        }
        Err(err) if cancel.is_cancelled() || err == "cancelled" => Err("cancelled".to_owned()),
        Err(err) if any_secondary_ok => {
            // Preserve independent completed secondary metrics (e.g., DEM Slope)
            // when the primary optical pass fails independently.
            let polygons = extract_aoi_polygons(table);
            let rows = failed_zonal_rows(&polygons, 0, "Failed", "", &err);
            Ok(ZonalSeriesResult {
                layer_id: primary.target.layer_id,
                layer_name: primary.target.layer_name.clone(),
                aoi_name: aoi_name.to_owned(),
                formula_or_band: primary.target.layer_name.clone(),
                unit: None,
                crs: String::new(),
                qa_mask_bits: None,
                weighting: primary.weighting,
                polygons,
                epochs: vec![ZonalEpochInfo {
                    epoch_index: 0,
                    date_label: "Failed".to_owned(),
                    timestamp_utc: String::new(),
                }],
                rows,
                secondary_metrics,
            })
        }
        Err(err) => Err(err),
    }
}

#[cfg(test)]
pub(crate) mod catalog_series_test_helpers {
    pub(crate) use super::catalog_series::{
        collect_aoi_mgrs_tiles, select_seasonal_single_pass_epochs,
    };
}
