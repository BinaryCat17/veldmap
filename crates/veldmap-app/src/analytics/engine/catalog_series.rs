//! Bounded seasonal multi-epoch discovery and streaming for live
//! `CatalogTemporalMosaic` 1D pixel time-series and multi-polygon AOI zonal
//! analytics (`CatalogMosaicSeriesPlan`).
//!
//! Uses `EvalRuntimeCtx::catalog_provider()` (`discover_month_ticks` +
//! `hydrate_items`) with `SinglePass` per-`(tile, date)` selection, drops
//! each epoch's opened `ScalarEvalSpec` immediately after scanning, and falls
//! back gracefully to already-open `CatalogMosaicEvalTarget` scenes when
//! offline or without a Tokio `NetContext`.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use veldmap_core::clock::UtcDate;
use veldmap_core::expr::DiffSign;
use veldmap_core::geo::{GeoJsonGeometry, GeoPoint, wgs84_to_mgrs_tile};
use veldmap_core::sync::CancelToken;
use veldmap_net::{CatalogCell, CatalogTickItem, StacItem, YearMonth};
use veldmap_raster::DecodeContext;

use crate::layers::SceneProvenance;
use crate::layers::eval::{
    AnalyticsTargetKind, CatalogMosaicEvalScene, CatalogMosaicEvalTarget, CatalogMosaicSeriesPlan,
    EvalLayerTarget, EvalPixelOutcome, open_catalog_item_for_eval,
};

use super::super::csv::normalize_iso8601_utc;
use super::super::types::{
    AnalyticsMetric, AnalyticsProgress, AoiPolygonInfo, EpochRowStatus, PixelEpochPoint,
    PixelSeriesResult, WeightMode, ZonalEpochInfo, ZonalSeriesResult,
};
use super::zonal::{
    failed_zonal_rows, scan_zonal_catalog_mosaic_diff, scan_zonal_catalog_mosaic_stack,
};
use super::{eval_pixel_on_spec, outcome_to_pixel_status, reject_slope_metric};

/// Maximum item IDs requested per batched `CatalogProvider::hydrate_items` call.
const HYDRATE_BATCH_SIZE: usize = 24;

/// One planned single-pass date in a bounded seasonal catalog series.
#[derive(Clone, Debug)]
pub(crate) struct PlannedSeriesEpoch {
    pub(crate) date_label: String,
    pub(crate) items: Vec<CatalogTickItem>,
}

/// Derive explicit active QA mask bitmask from `BandMathStyleSpec` (`Some(bits)`
/// strictly when `qa_mask_enabled && qa_mask_bits != 0`, never relying on
/// `scenes_b[0]`).
fn explicit_qa_mask_bits(plan: &CatalogMosaicSeriesPlan) -> Option<u32> {
    (plan.band_math_style.qa_mask_enabled && plan.band_math_style.qa_mask_bits != 0)
        .then_some(plan.band_math_style.qa_mask_bits)
}

/// Compute the inclusive `[start_date, end_date]` seasonal lookback window for
/// `plan`.
fn series_date_window(plan: &CatalogMosaicSeriesPlan) -> (UtcDate, UtcDate) {
    let lookback = plan.lookback_days.clamp(7, 366);
    let end = plan
        .reference_date
        .map_or(plan.anchor_date, |ref_d| plan.anchor_date.max(ref_d));
    let mut start = plan.anchor_date.add_days(-lookback);
    if let Some(ref_d) = plan.reference_date {
        start = start.min(ref_d);
    }
    (start, end)
}

/// Collect unique canonical MGRS 100 km tile codes covering `polygons`, bounded
/// by `max_tiles`.
pub(crate) fn collect_aoi_mgrs_tiles(
    polygons: &[AoiPolygonInfo],
    max_tiles: usize,
) -> Result<Vec<String>, String> {
    let mut tiles: BTreeSet<String> = BTreeSet::new();
    let mut record = |pt: GeoPoint| {
        if let Some(code) = wgs84_to_mgrs_tile(pt.lat, pt.lon) {
            tiles.insert(code);
        }
    };
    for poly in polygons {
        if let Some(bounds) = poly.geometry.bounds() {
            record(GeoPoint::new(bounds.lat, bounds.lon));
        }
        match &poly.geometry {
            GeoJsonGeometry::Polygon(p) => {
                for &pt in &p.exterior.points {
                    record(pt);
                }
            }
            GeoJsonGeometry::MultiPolygon(ps) => {
                for p in ps {
                    for &pt in &p.exterior.points {
                        record(pt);
                    }
                }
            }
            _ => {}
        }
    }
    if tiles.len() > max_tiles.max(1) {
        return Err(format!(
            "AOI spans {} MGRS tiles (exceeding the {}-tile seasonal series guardrail); narrow the AOI or select fewer fields",
            tiles.len(),
            max_tiles.max(1)
        ));
    }
    Ok(tiles.into_iter().collect())
}

/// Select bounded chronological `SinglePass` acquisitions per `(tile, date)`
/// from discovered Tier-1 ticks within `[start_date, end_date]` honoring
/// `max_cloud_cover` and capping the timeline to `<= max_epochs` dates while
/// preserving earliest, latest, and optional `reference_date`.
pub(crate) fn select_seasonal_single_pass_epochs(
    ticks_by_tile: &[(String, Vec<CatalogTickItem>)],
    start_date: UtcDate,
    end_date: UtcDate,
    reference_date: Option<UtcDate>,
    max_cloud_cover: f32,
    max_epochs: usize,
) -> Vec<PlannedSeriesEpoch> {
    let max_cc = if max_cloud_cover.is_finite() {
        max_cloud_cover.clamp(0.0, 100.0)
    } else {
        100.0
    };
    let cap = max_epochs.max(1);

    // Symmetric cloud-cover rank: known finite percentages in [0, 100] always
    // beat unknown (`None` / non-finite -> 101.0), and equal ranks tie-break
    // deterministically by scene ID.
    let rank_cc = |tick: &CatalogTickItem| -> f32 {
        tick.cloud_cover
            .filter(|v| v.is_finite())
            .map_or(101.0, |v| v.clamp(0.0, 100.0))
    };

    // Map `date -> (tile -> best single-pass tick on that date)`.
    let mut by_date: BTreeMap<UtcDate, BTreeMap<String, CatalogTickItem>> = BTreeMap::new();
    for (tile, ticks) in ticks_by_tile {
        for tick in ticks {
            let Some(date) = tick.datetime.as_deref().and_then(UtcDate::parse_iso) else {
                continue;
            };
            if date < start_date || date > end_date {
                continue;
            }
            if let Some(known_cc) = tick.cloud_cover.filter(|v| v.is_finite())
                && known_cc.clamp(0.0, 100.0) > max_cc + 1e-4
            {
                continue;
            }
            let cc_rank = rank_cc(tick);
            let tile_map = by_date.entry(date).or_default();
            let replace = match tile_map.get(tile) {
                None => true,
                Some(existing) => {
                    let old_rank = rank_cc(existing);
                    cc_rank < old_rank - 1e-4
                        || ((cc_rank - old_rank).abs() <= 1e-4 && tick.id < existing.id)
                }
            };
            if replace {
                tile_map.insert(tile.clone(), tick.clone());
            }
        }
    }

    if by_date.is_empty() {
        return Vec::new();
    }

    let all_dates: Vec<UtcDate> = by_date.keys().copied().collect();
    let selected_dates = subsample_chronological_dates(&all_dates, reference_date, cap);

    selected_dates
        .into_iter()
        .filter_map(|date| {
            let tile_map = by_date.remove(&date)?;
            let items: Vec<CatalogTickItem> = tile_map.into_values().collect();
            Some(PlannedSeriesEpoch {
                date_label: date.format_iso(),
                items,
            })
        })
        .collect()
}

fn subsample_chronological_dates(
    dates: &[UtcDate],
    reference_date: Option<UtcDate>,
    cap: usize,
) -> Vec<UtcDate> {
    if dates.len() <= cap {
        return dates.to_vec();
    }
    if cap == 1 {
        return vec![dates[dates.len() - 1]];
    }
    let mut picked: BTreeSet<usize> = BTreeSet::new();
    picked.insert(0);
    picked.insert(dates.len() - 1);
    if let Some(ref_d) = reference_date
        && picked.len() < cap
    {
        let idx = match dates.binary_search(&ref_d) {
            Ok(i) => i,
            Err(ins) => ins.saturating_sub(1),
        };
        picked.insert(idx);
    }
    let slots = cap.saturating_sub(1);
    for step in 1..slots {
        if picked.len() >= cap {
            break;
        }
        let idx = ((step * (dates.len() - 1)) as f64 / slots as f64).round() as usize;
        picked.insert(idx.min(dates.len() - 1));
    }
    // Fill any remaining slots if rounding collided with `reference_date`.
    for idx in (0..dates.len()).rev() {
        if picked.len() >= cap {
            break;
        }
        picked.insert(idx);
    }
    picked.into_iter().map(|i| dates[i]).collect()
}

/// Planned chronological single-pass epochs paired with their hydrated STAC
/// items keyed by item ID.
type HydratedCatalogSeries = (Vec<PlannedSeriesEpoch>, HashMap<String, StacItem>);

/// Discover seasonal epochs and batch-hydrate uncached [`StacItem`]s via
/// `EvalRuntimeCtx::catalog_provider()`. Returns `Ok(None)` when offline or no
/// Tokio `NetContext` / `CatalogProvider` is available so callers fall back
/// cleanly to already-open `CatalogMosaicEvalTarget` scenes.
fn discover_and_hydrate_series(
    target: &EvalLayerTarget<AnalyticsTargetKind>,
    eval: &CatalogMosaicEvalTarget,
    plan: &CatalogMosaicSeriesPlan,
    mgrs_tiles: &[String],
    cancel: &CancelToken,
) -> Result<Option<HydratedCatalogSeries>, String> {
    if cancel.is_cancelled() {
        return Err("cancelled".to_owned());
    }
    let (Some(provider), Some(net)) = (target.ctx.catalog_provider(), target.ctx.net()) else {
        return Ok(None);
    };
    if net.is_offline() || mgrs_tiles.is_empty() {
        return Ok(None);
    }

    let (start_date, end_date) = series_date_window(plan);
    let months = YearMonth::months_covering(start_date, end_date);
    if months.is_empty() {
        return Ok(None);
    }

    let mut ticks_by_tile: Vec<(String, Vec<CatalogTickItem>)> =
        Vec::with_capacity(mgrs_tiles.len());
    for tile in mgrs_tiles {
        if cancel.is_cancelled() {
            return Err("cancelled".to_owned());
        }
        let Some(cell) = CatalogCell::mgrs_tile(tile) else {
            continue;
        };
        let mut tile_ticks = Vec::new();
        for &month in &months {
            if cancel.is_cancelled() {
                return Err("cancelled".to_owned());
            }
            match net
                .handle()
                .block_on(provider.discover_month_ticks(cell.clone(), month, cancel))
            {
                Ok(page) => tile_ticks.extend(page.items.iter().cloned()),
                Err(_) if cancel.is_cancelled() => return Err("cancelled".to_owned()),
                Err(err) => {
                    tracing::debug!(
                        tile = %tile,
                        month = %month.cache_key_part(),
                        error = %err,
                        "Catalog series month discovery failed; continuing remaining months"
                    );
                }
            }
        }
        ticks_by_tile.push((tile.clone(), tile_ticks));
    }

    let epochs = select_seasonal_single_pass_epochs(
        &ticks_by_tile,
        start_date,
        end_date,
        plan.reference_date,
        plan.max_cloud_cover,
        plan.max_epochs,
    );
    if epochs.is_empty() {
        return Ok(None);
    }

    // Collect item IDs not already resident in `eval.scenes_a` / `eval.scenes_b`.
    let mut need_ids: Vec<String> = Vec::new();
    for ep in &epochs {
        for tick in &ep.items {
            let already_open = eval
                .scenes_b
                .iter()
                .chain(eval.scenes_a.iter())
                .any(|s| s.provenance.scene_id == tick.id);
            if !already_open && !need_ids.contains(&tick.id) {
                need_ids.push(tick.id.clone());
            }
        }
    }

    let mut hydrated: HashMap<String, StacItem> = HashMap::new();
    for chunk in need_ids.chunks(HYDRATE_BATCH_SIZE) {
        if cancel.is_cancelled() {
            return Err("cancelled".to_owned());
        }
        let ids_vec = chunk.to_vec();
        match net
            .handle()
            .block_on(provider.hydrate_items(&ids_vec, cancel))
        {
            Ok(items) => {
                for item in items {
                    hydrated.insert(item.id.clone(), item);
                }
            }
            Err(_) if cancel.is_cancelled() => return Err("cancelled".to_owned()),
            Err(err) => {
                tracing::debug!(
                    count = ids_vec.len(),
                    error = %err,
                    "Catalog series batch hydration failed; continuing with available items"
                );
            }
        }
    }

    Ok(Some((epochs, hydrated)))
}

fn find_already_open_scene(
    eval: &CatalogMosaicEvalTarget,
    scene_id: &str,
) -> Option<CatalogMosaicEvalScene> {
    eval.scenes_b
        .iter()
        .chain(eval.scenes_a.iter())
        .find(|s| s.provenance.scene_id == scene_id)
        .cloned()
}

/// Evaluate a topmost-first stack of [`CatalogMosaicEvalScene`]s at `point`,
/// falling through QA-masked / nodata pixels just like GPU fragment `discard;`
/// and returning exact winning `scene_id` and UTC acquisition timestamp.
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
        let (outcome, qa_value, qa_label) =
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
            qa_value,
            qa_label,
            cloud_cover: scene.provenance.cloud_cover,
            error: None,
        };
        match outcome {
            EvalPixelOutcome::Value(_) => return Ok(pt),
            EvalPixelOutcome::QaMasked(_) => {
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
        qa_value: None,
        qa_label: None,
        cloud_cover: None,
        error: None,
    })
}

fn can_discover_live_series(target: &EvalLayerTarget<AnalyticsTargetKind>) -> bool {
    target.ctx.catalog_provider().is_some() && target.ctx.net().is_some_and(|n| !n.is_offline())
}

fn empty_catalog_fallback_error(scope_noun: &str, can_discover: bool) -> String {
    if can_discover {
        format!(
            "No open catalog mosaic scenes cover this {scope_noun} and no scenes matched the seasonal lookback / cloud-cover filter; adjust the date, raise max cloud %, or zoom in to <= 150 m/px."
        )
    } else {
        format!(
            "No open catalog mosaic scenes cover this {scope_noun} and live seasonal discovery is unavailable offline; zoom in to <= 150 m/px or go online."
        )
    }
}

/// Run a bounded seasonal 1D pixel time-series on a live
/// `CatalogTemporalMosaic`, falling back gracefully to already-open scenes when
/// offline or without a Tokio `NetContext`.
pub(super) fn run_catalog_mosaic_pixel_series(
    target: &EvalLayerTarget<AnalyticsTargetKind>,
    eval: &CatalogMosaicEvalTarget,
    series: &CatalogMosaicSeriesPlan,
    point: GeoPoint,
    metric: AnalyticsMetric,
    ctx: &DecodeContext<'_>,
    on_progress: &mut impl FnMut(AnalyticsProgress),
) -> Result<PixelSeriesResult, String> {
    reject_slope_metric(metric)?;
    let qa_mask_bits = explicit_qa_mask_bits(series);

    let can_discover = can_discover_live_series(target);
    let mgrs_tiles: Vec<String> = wgs84_to_mgrs_tile(point.lat, point.lon)
        .into_iter()
        .collect();
    let discovered = if can_discover {
        discover_and_hydrate_series(target, eval, series, &mgrs_tiles, ctx.cancel)?
    } else {
        None
    };

    if let Some((epochs, hydrated)) = discovered {
        let total = epochs.len();
        let mut points = Vec::with_capacity(total);
        let mut unit: Option<String> = None;
        let mut crs = String::new();

        for (epoch_idx, ep) in epochs.iter().enumerate() {
            if ctx.cancel.is_cancelled() {
                return Err("cancelled".to_owned());
            }
            on_progress(AnalyticsProgress {
                completed_epochs: epoch_idx,
                total_epochs: total,
                completed_chunks: 0,
                total_chunks: 1,
                current_label: ep.date_label.clone(),
            });

            let mut epoch_scenes = Vec::with_capacity(ep.items.len());
            let mut first_err: Option<String> = None;
            for tick in &ep.items {
                if let Some(open) = find_already_open_scene(eval, &tick.id) {
                    epoch_scenes.push(open);
                    continue;
                }
                let Some(item) = hydrated.get(&tick.id) else {
                    first_err.get_or_insert_with(|| {
                        format!("Scene '{}' metadata could not be hydrated", tick.id)
                    });
                    continue;
                };
                match open_catalog_item_for_eval(
                    &target.ctx,
                    item,
                    &series.recipe_id,
                    &series.band_math_style,
                    &series.formula_label,
                    true,
                    ctx.cancel,
                ) {
                    Ok(spec) => {
                        epoch_scenes.push(CatalogMosaicEvalScene {
                            provenance: SceneProvenance::from_tick(tick),
                            spec,
                        });
                    }
                    Err(err) if ctx.cancel.is_cancelled() || err == "cancelled" => {
                        return Err("cancelled".to_owned());
                    }
                    Err(err) => {
                        first_err.get_or_insert(err);
                    }
                }
            }

            if epoch_scenes.is_empty() {
                let first_tick = ep.items.first();
                let acq = first_tick
                    .and_then(|t| t.datetime.as_deref())
                    .unwrap_or(&ep.date_label);
                points.push(PixelEpochPoint {
                    epoch_index: epoch_idx,
                    date_label: ep.date_label.clone(),
                    timestamp_utc: normalize_iso8601_utc(acq, &ep.date_label),
                    scene_id: first_tick.map(|t| t.id.clone()),
                    status: EpochRowStatus::Failed,
                    value: None,
                    qa_value: None,
                    qa_label: None,
                    cloud_cover: first_tick.and_then(|t| t.cloud_cover),
                    error: first_err.or_else(|| Some("Scene could not be opened".to_owned())),
                });
                continue;
            }

            if crs.is_empty() {
                crs = epoch_scenes[0].spec.crs_label();
            }
            if unit.is_none() {
                unit = epoch_scenes[0].spec.output_units();
            }

            let eval_res = eval_catalog_mosaic_pixel_stack(
                target,
                &epoch_scenes,
                epoch_idx,
                &ep.date_label,
                point,
                metric,
                ctx,
            );
            // Drop per-epoch opened specs & remote prefetcher handles immediately.
            drop(epoch_scenes);

            match eval_res {
                Ok(pt) => points.push(pt),
                Err(err) if ctx.cancel.is_cancelled() || err == "cancelled" => {
                    return Err("cancelled".to_owned());
                }
                Err(err) => {
                    points.push(PixelEpochPoint {
                        epoch_index: epoch_idx,
                        date_label: ep.date_label.clone(),
                        timestamp_utc: normalize_iso8601_utc(&ep.date_label, &ep.date_label),
                        scene_id: ep.items.first().map(|t| t.id.clone()),
                        status: EpochRowStatus::Failed,
                        value: None,
                        qa_value: None,
                        qa_label: None,
                        cloud_cover: ep.items.first().and_then(|t| t.cloud_cover),
                        error: Some(err),
                    });
                }
            }
        }

        return Ok(PixelSeriesResult {
            layer_id: target.layer_id,
            layer_name: target.layer_name.clone(),
            formula_or_band: series.formula_label.clone(),
            unit,
            crs,
            qa_mask_bits,
            lat_deg: point.lat,
            lon_deg: point.lon,
            points,
        });
    }

    // Graceful offline / no-Tokio / empty-discovery fallback onto already-open scenes.
    if eval.scenes_b.is_empty() && eval.scenes_a.is_empty() {
        return Err(empty_catalog_fallback_error("location", can_discover));
    }
    let total_epochs =
        usize::from(!eval.scenes_a.is_empty()) + usize::from(!eval.scenes_b.is_empty());
    let mut points = Vec::with_capacity(total_epochs);
    let mut epoch_idx = 0usize;
    if !eval.scenes_a.is_empty() {
        let fallback_label = eval.epoch_a_label.as_deref().unwrap_or("Epoch A");
        on_progress(AnalyticsProgress {
            completed_epochs: epoch_idx,
            total_epochs,
            completed_chunks: 0,
            total_chunks: 1,
            current_label: fallback_label.to_owned(),
        });
        points.push(eval_catalog_mosaic_pixel_stack(
            target,
            &eval.scenes_a,
            epoch_idx,
            fallback_label,
            point,
            metric,
            ctx,
        )?);
        epoch_idx += 1;
    }
    if !eval.scenes_b.is_empty() {
        on_progress(AnalyticsProgress {
            completed_epochs: epoch_idx,
            total_epochs,
            completed_chunks: 0,
            total_chunks: 1,
            current_label: eval.epoch_b_label.clone(),
        });
        points.push(eval_catalog_mosaic_pixel_stack(
            target,
            &eval.scenes_b,
            epoch_idx,
            &eval.epoch_b_label,
            point,
            metric,
            ctx,
        )?);
    }
    let first_spec = eval
        .scenes_b
        .first()
        .or_else(|| eval.scenes_a.first())
        .map(|s| &s.spec);
    Ok(PixelSeriesResult {
        layer_id: target.layer_id,
        layer_name: target.layer_name.clone(),
        formula_or_band: eval.formula_label.clone(),
        unit: first_spec.and_then(|s| s.output_units()),
        crs: first_spec.map_or_else(String::new, |s| s.crs_label()),
        qa_mask_bits,
        lat_deg: point.lat,
        lon_deg: point.lon,
        points,
    })
}

fn diff_formula_label(formula_label: &str, diff_sign: DiffSign) -> String {
    if formula_label.eq_ignore_ascii_case("NBR") && diff_sign == DiffSign::PreMinusPost {
        "dNBR".to_owned()
    } else {
        format!("Δ{formula_label}")
    }
}

/// Open single-pass catalog scenes for one target date from hydrated STAC items
/// (reusing already-open `eval` scenes whenever present).
fn open_diff_epoch_scenes(
    target: &EvalLayerTarget<AnalyticsTargetKind>,
    eval: &CatalogMosaicEvalTarget,
    series: &CatalogMosaicSeriesPlan,
    ticks: &[CatalogTickItem],
    hydrated: &HashMap<String, StacItem>,
    cancel: &CancelToken,
) -> Result<Vec<CatalogMosaicEvalScene>, String> {
    let mut scenes = Vec::with_capacity(ticks.len());
    for tick in ticks {
        if cancel.is_cancelled() {
            return Err("cancelled".to_owned());
        }
        if let Some(open) = find_already_open_scene(eval, &tick.id) {
            scenes.push(open);
            continue;
        }
        let Some(item) = hydrated.get(&tick.id) else {
            continue;
        };
        match open_catalog_item_for_eval(
            &target.ctx,
            item,
            &series.recipe_id,
            &series.band_math_style,
            &series.formula_label,
            false,
            cancel,
        ) {
            Ok(spec) => {
                scenes.push(CatalogMosaicEvalScene {
                    provenance: SceneProvenance::from_tick(tick),
                    spec,
                });
            }
            Err(err) if cancel.is_cancelled() || err == "cancelled" => {
                return Err("cancelled".to_owned());
            }
            Err(err) => {
                tracing::debug!(scene_id = %tick.id, error = %err, "Failed to open catalog diff scene");
            }
        }
    }
    Ok(scenes)
}

/// Select the closest single-pass acquisition on or before `target_date` (or
/// nearest available within the discovered epochs) for pixelwise diff fallback
/// when zoomed out.
fn pick_nearest_epoch_for_date(
    epochs: &[PlannedSeriesEpoch],
    target_date: UtcDate,
) -> Option<&PlannedSeriesEpoch> {
    epochs.iter().min_by_key(|ep| {
        let d = UtcDate::parse_iso(&ep.date_label).unwrap_or(target_date);
        let diff = target_date.days_since(d);
        // Prefer dates on or before `target_date` before future dates.
        (usize::from(diff < 0), diff.unsigned_abs())
    })
}

/// Run a multi-MGRS pixelwise co-valid dual-epoch zonal diff (`valid(A) ∩
/// valid(B)`) when `eval.is_scalar_diff` is active, matching GPU and Float32
/// GeoTIFF diff semantics.
#[expect(
    clippy::too_many_arguments,
    reason = "catalog mosaic diff job bundles target, eval, series plan, AOI, polygons, weighting, decode context, and progress callback"
)]
fn run_catalog_mosaic_zonal_diff(
    target: &EvalLayerTarget<AnalyticsTargetKind>,
    eval: &CatalogMosaicEvalTarget,
    series: &CatalogMosaicSeriesPlan,
    aoi_name: &str,
    polygons: Vec<AoiPolygonInfo>,
    weighting: WeightMode,
    qa_mask_bits: Option<u32>,
    ctx: &DecodeContext<'_>,
    on_progress: &mut impl FnMut(AnalyticsProgress),
) -> Result<ZonalSeriesResult, String> {
    let can_discover = can_discover_live_series(target);
    let mut owned_a: Vec<CatalogMosaicEvalScene> = Vec::new();
    let mut owned_b: Vec<CatalogMosaicEvalScene> = Vec::new();
    let mut label_a = eval
        .epoch_a_label
        .clone()
        .or_else(|| series.reference_date.map(UtcDate::format_iso))
        .unwrap_or_else(|| "Epoch A".to_owned());
    let mut label_b = eval.epoch_b_label.clone();

    if (eval.scenes_a.is_empty() || eval.scenes_b.is_empty())
        && can_discover
        && let Some(ref_date) = series.reference_date
    {
        let mgrs_tiles = collect_aoi_mgrs_tiles(&polygons, series.max_mgrs_tiles)?;
        if let Some((epochs, hydrated)) =
            discover_and_hydrate_series(target, eval, series, &mgrs_tiles, ctx.cancel)?
        {
            if eval.scenes_a.is_empty()
                && let Some(ep_a) = pick_nearest_epoch_for_date(&epochs, ref_date)
            {
                label_a = ep_a.date_label.clone();
                owned_a = open_diff_epoch_scenes(
                    target,
                    eval,
                    series,
                    &ep_a.items,
                    &hydrated,
                    ctx.cancel,
                )?;
            }
            if eval.scenes_b.is_empty()
                && let Some(ep_b) = pick_nearest_epoch_for_date(&epochs, series.anchor_date)
            {
                label_b = ep_b.date_label.clone();
                owned_b = open_diff_epoch_scenes(
                    target,
                    eval,
                    series,
                    &ep_b.items,
                    &hydrated,
                    ctx.cancel,
                )?;
            }
        }
    }

    let scenes_a: &[CatalogMosaicEvalScene] = if !eval.scenes_a.is_empty() {
        &eval.scenes_a
    } else {
        &owned_a
    };
    let scenes_b: &[CatalogMosaicEvalScene] = if !eval.scenes_b.is_empty() {
        &eval.scenes_b
    } else {
        &owned_b
    };

    if scenes_a.is_empty() || scenes_b.is_empty() {
        let missing = match (scenes_a.is_empty(), scenes_b.is_empty()) {
            (true, true) => "both Pre (A) and Post (B) epochs",
            (true, false) => "Pre (A) epoch",
            (false, true) => "Post (B) epoch",
            (false, false) => unreachable!(),
        };
        return Err(if can_discover {
            format!(
                "Pixelwise {} diff requires open scenes for {missing}; adjust Pre (A) / Post (B) dates or zoom in to <= 150 m/px.",
                diff_formula_label(&eval.formula_label, eval.diff_sign)
            )
        } else {
            format!(
                "Pixelwise {} diff requires cached scenes for {missing} while offline; go online or zoom in over cached scenes.",
                diff_formula_label(&eval.formula_label, eval.diff_sign)
            )
        });
    }

    let (epoch_info, rows) = scan_zonal_catalog_mosaic_diff(
        target,
        scenes_a,
        scenes_b,
        eval.diff_sign,
        &polygons,
        weighting,
        &label_a,
        &label_b,
        ctx,
        on_progress,
    )?;

    let first_spec = scenes_b.first().map(|s| &s.spec);
    let unit = first_spec.and_then(|s| s.output_units());
    let crs = first_spec.map_or_else(String::new, |s| s.crs_label());
    drop(owned_a);
    drop(owned_b);

    Ok(ZonalSeriesResult {
        layer_id: target.layer_id,
        layer_name: target.layer_name.clone(),
        aoi_name: aoi_name.to_owned(),
        formula_or_band: diff_formula_label(&eval.formula_label, eval.diff_sign),
        unit,
        crs,
        qa_mask_bits,
        weighting,
        polygons,
        epochs: vec![epoch_info],
        rows,
        secondary_metrics: Vec::new(),
    })
}

/// Run a bounded seasonal multi-polygon AOI zonal series on a live
/// `CatalogTemporalMosaic`, falling back gracefully to already-open scenes when
/// offline or without a Tokio `NetContext`. When `eval.is_scalar_diff` is
/// active, evaluates pixelwise co-valid dual-epoch differences (`valid(A) ∩
/// valid(B)`) honoring `eval.diff_sign` (e.g. `dNBR = Pre − Post`).
#[expect(
    clippy::too_many_arguments,
    reason = "catalog mosaic zonal series bundles target, eval fallback, series plan, AOI metadata, weighting, metric, decode context, and progress callback"
)]
pub(super) fn run_catalog_mosaic_zonal_series(
    target: &EvalLayerTarget<AnalyticsTargetKind>,
    eval: &CatalogMosaicEvalTarget,
    series: &CatalogMosaicSeriesPlan,
    aoi_name: &str,
    polygons: Vec<AoiPolygonInfo>,
    weighting: WeightMode,
    metric: AnalyticsMetric,
    ctx: &DecodeContext<'_>,
    on_progress: &mut impl FnMut(AnalyticsProgress),
) -> Result<ZonalSeriesResult, String> {
    reject_slope_metric(metric)?;
    let qa_mask_bits = explicit_qa_mask_bits(series);

    if eval.is_scalar_diff {
        return run_catalog_mosaic_zonal_diff(
            target,
            eval,
            series,
            aoi_name,
            polygons,
            weighting,
            qa_mask_bits,
            ctx,
            on_progress,
        );
    }

    let can_discover = can_discover_live_series(target);
    let discovered = if can_discover {
        let mgrs_tiles = collect_aoi_mgrs_tiles(&polygons, series.max_mgrs_tiles)?;
        discover_and_hydrate_series(target, eval, series, &mgrs_tiles, ctx.cancel)?
    } else {
        None
    };

    if let Some((epochs, hydrated)) = discovered {
        let total = epochs.len();
        let mut epoch_infos = Vec::with_capacity(total);
        let mut all_rows = Vec::with_capacity(total.saturating_mul(polygons.len()));
        let mut unit: Option<String> = None;
        let mut crs = String::new();

        for (epoch_idx, ep) in epochs.iter().enumerate() {
            if ctx.cancel.is_cancelled() {
                return Err("cancelled".to_owned());
            }
            on_progress(AnalyticsProgress {
                completed_epochs: epoch_idx,
                total_epochs: total,
                completed_chunks: 0,
                total_chunks: 1,
                current_label: ep.date_label.clone(),
            });

            let mut epoch_scenes = Vec::with_capacity(ep.items.len());
            let mut first_err: Option<String> = None;
            for tick in &ep.items {
                if let Some(open) = find_already_open_scene(eval, &tick.id) {
                    epoch_scenes.push(open);
                    continue;
                }
                let Some(item) = hydrated.get(&tick.id) else {
                    first_err.get_or_insert_with(|| {
                        format!("Scene '{}' metadata could not be hydrated", tick.id)
                    });
                    continue;
                };
                match open_catalog_item_for_eval(
                    &target.ctx,
                    item,
                    &series.recipe_id,
                    &series.band_math_style,
                    &series.formula_label,
                    false,
                    ctx.cancel,
                ) {
                    Ok(spec) => {
                        epoch_scenes.push(CatalogMosaicEvalScene {
                            provenance: SceneProvenance::from_tick(tick),
                            spec,
                        });
                    }
                    Err(err) if ctx.cancel.is_cancelled() || err == "cancelled" => {
                        return Err("cancelled".to_owned());
                    }
                    Err(err) => {
                        first_err.get_or_insert(err);
                    }
                }
            }

            if epoch_scenes.is_empty() {
                let ts = normalize_iso8601_utc(&ep.date_label, &ep.date_label);
                epoch_infos.push(ZonalEpochInfo {
                    epoch_index: epoch_idx,
                    date_label: ep.date_label.clone(),
                    timestamp_utc: ts.clone(),
                });
                all_rows.extend(failed_zonal_rows(
                    &polygons,
                    epoch_idx,
                    &ep.date_label,
                    &ts,
                    first_err.as_deref().unwrap_or("Scene could not be opened"),
                ));
                continue;
            }

            if crs.is_empty() {
                crs = epoch_scenes[0].spec.crs_label();
            }
            if unit.is_none() {
                unit = epoch_scenes[0].spec.output_units();
            }

            let scan_res = scan_zonal_catalog_mosaic_stack(
                target,
                &epoch_scenes,
                &polygons,
                weighting,
                epoch_idx,
                &ep.date_label,
                epoch_idx,
                total,
                ctx,
                on_progress,
            );
            // Drop per-epoch opened specs & remote prefetcher handles immediately.
            drop(epoch_scenes);

            match scan_res {
                Ok((info, rows)) => {
                    epoch_infos.push(info);
                    all_rows.extend(rows);
                }
                Err(err) if ctx.cancel.is_cancelled() || err == "cancelled" => {
                    return Err("cancelled".to_owned());
                }
                Err(err) if err.contains("safety guardrail") => return Err(err),
                Err(err) => {
                    let ts = normalize_iso8601_utc(&ep.date_label, &ep.date_label);
                    epoch_infos.push(ZonalEpochInfo {
                        epoch_index: epoch_idx,
                        date_label: ep.date_label.clone(),
                        timestamp_utc: ts.clone(),
                    });
                    all_rows.extend(failed_zonal_rows(
                        &polygons,
                        epoch_idx,
                        &ep.date_label,
                        &ts,
                        &err,
                    ));
                }
            }
        }

        return Ok(ZonalSeriesResult {
            layer_id: target.layer_id,
            layer_name: target.layer_name.clone(),
            aoi_name: aoi_name.to_owned(),
            formula_or_band: series.formula_label.clone(),
            unit,
            crs,
            qa_mask_bits,
            weighting,
            polygons,
            epochs: epoch_infos,
            rows: all_rows,
            secondary_metrics: Vec::new(),
        });
    }

    // Graceful offline / no-Tokio / empty-discovery fallback onto already-open scenes.
    if eval.scenes_b.is_empty() && eval.scenes_a.is_empty() {
        return Err(empty_catalog_fallback_error("AOI", can_discover));
    }

    let total_epochs =
        usize::from(!eval.scenes_a.is_empty()) + usize::from(!eval.scenes_b.is_empty());
    let mut epoch_infos = Vec::with_capacity(total_epochs);
    let mut all_rows = Vec::with_capacity(total_epochs.saturating_mul(polygons.len()));
    let mut epoch_idx = 0usize;

    if !eval.scenes_a.is_empty() {
        let fallback_label = eval.epoch_a_label.as_deref().unwrap_or("Epoch A");
        let (info, rows) = scan_zonal_catalog_mosaic_stack(
            target,
            &eval.scenes_a,
            &polygons,
            weighting,
            epoch_idx,
            fallback_label,
            epoch_idx,
            total_epochs,
            ctx,
            on_progress,
        )?;
        epoch_infos.push(info);
        all_rows.extend(rows);
        epoch_idx += 1;
    }
    if !eval.scenes_b.is_empty() {
        let (info_b, rows_b) = scan_zonal_catalog_mosaic_stack(
            target,
            &eval.scenes_b,
            &polygons,
            weighting,
            epoch_idx,
            &eval.epoch_b_label,
            epoch_idx,
            total_epochs,
            ctx,
            on_progress,
        )?;
        epoch_infos.push(info_b);
        all_rows.extend(rows_b);
    }

    let first_spec = eval
        .scenes_b
        .first()
        .or_else(|| eval.scenes_a.first())
        .map(|s| &s.spec);
    Ok(ZonalSeriesResult {
        layer_id: target.layer_id,
        layer_name: target.layer_name.clone(),
        aoi_name: aoi_name.to_owned(),
        formula_or_band: eval.formula_label.clone(),
        unit: first_spec.and_then(|s| s.output_units()),
        crs: first_spec.map_or_else(String::new, |s| s.crs_label()),
        qa_mask_bits,
        weighting,
        polygons,
        epochs: epoch_infos,
        rows: all_rows,
        secondary_metrics: Vec::new(),
    })
}
