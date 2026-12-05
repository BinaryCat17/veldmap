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
    EpochScanError, failed_zonal_rows, scan_zonal_catalog_mosaic_diff,
    scan_zonal_catalog_mosaic_stack,
};
use super::{eval_pixel_on_spec, outcome_to_pixel_status, reject_slope_metric};

/// Maximum item IDs requested per batched `CatalogProvider::hydrate_items` call.
const HYDRATE_BATCH_SIZE: usize = 64;

/// One planned single-pass date in a bounded seasonal catalog series.
#[derive(Clone, Debug)]
pub(crate) struct PlannedSeriesEpoch {
    pub(crate) date_label: String,
    pub(crate) items: Vec<CatalogTickItem>,
}

/// Derive explicit active QA mask bitmask from `BandMathStyleSpec` (`Some(bits)`
/// strictly when the sensor profile supports QA and `qa_mask_enabled && qa_mask_bits != 0`,
/// never relying on `scenes_b[0]`).
fn explicit_qa_mask_bits(plan: &CatalogMosaicSeriesPlan) -> Option<u32> {
    let has_qa = plan
        .sensor_profile_id
        .as_deref()
        .and_then(veldmap_core::domain::find_sensor_profile)
        .or_else(|| veldmap_core::domain::find_sensor_profile("sentinel-2-l2a"))
        .is_some_and(|p| p.qa_schema.is_some());
    has_qa
        .then(|| plan.band_math_style.active_qa_mask_bits())
        .flatten()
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

/// Symmetric cloud-cover rank: known finite percentages in `[0, 100]` always
/// beat unknown (`None` / non-finite -> `101.0`).
fn rank_tick_cloud_cover(tick: &CatalogTickItem) -> f32 {
    tick.cloud_cover
        .filter(|v| v.is_finite())
        .map_or(101.0, |v| v.clamp(0.0, 100.0))
}

/// Select the latest clear single-pass acquisition **per MGRS tile** within
/// `[start_date, end_date]` honoring `max_cloud_cover`, tie-breaking equal
/// dates by lowest finite cloud cover and deterministic scene ID.
///
/// Matches live `CatalogMosaic` compositing semantics across adjacent orbits
/// where neighboring MGRS tiles are acquired on different calendar dates.
pub(crate) fn select_latest_pass_per_tile(
    ticks_by_tile: &[(String, Vec<CatalogTickItem>)],
    start_date: UtcDate,
    end_date: UtcDate,
    max_cloud_cover: f32,
) -> BTreeMap<String, (UtcDate, CatalogTickItem)> {
    let max_cc = if max_cloud_cover.is_finite() {
        max_cloud_cover.clamp(0.0, 100.0)
    } else {
        100.0
    };
    let mut best: BTreeMap<String, (UtcDate, CatalogTickItem)> = BTreeMap::new();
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
            let cc_rank = rank_tick_cloud_cover(tick);
            let replace = match best.get(tile) {
                None => true,
                Some((existing_date, existing_tick)) => {
                    if date != *existing_date {
                        date > *existing_date
                    } else {
                        let old_rank = rank_tick_cloud_cover(existing_tick);
                        cc_rank < old_rank - 1e-4
                            || ((cc_rank - old_rank).abs() <= 1e-4 && tick.id < existing_tick.id)
                    }
                }
            };
            if replace {
                best.insert(tile.clone(), (date, tick.clone()));
            }
        }
    }
    best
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
            let cc_rank = rank_tick_cloud_cover(tick);
            let tile_map = by_date.entry(date).or_default();
            let replace = match tile_map.get(tile) {
                None => true,
                Some(existing) => {
                    let old_rank = rank_tick_cloud_cover(existing);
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

/// Discover Tier-1 ticks across `(mgrs_tiles × months)` while emitting
/// cooperative progress updates so 12–13 month lookbacks stay visibly responsive.
fn discover_ticks_for_months(
    provider: &dyn veldmap_net::CatalogProvider,
    net: &veldmap_net::NetContext,
    mgrs_tiles: &[String],
    months: &[YearMonth],
    cancel: &CancelToken,
    on_progress: &mut impl FnMut(AnalyticsProgress),
) -> Result<Vec<(String, Vec<CatalogTickItem>)>, String> {
    let total_calls = mgrs_tiles.len().saturating_mul(months.len()).max(1);
    let mut done_calls = 0usize;
    let mut ticks_by_tile: Vec<(String, Vec<CatalogTickItem>)> =
        Vec::with_capacity(mgrs_tiles.len());
    for tile in mgrs_tiles {
        if cancel.is_cancelled() {
            return Err("cancelled".to_owned());
        }
        let Some(cell) = CatalogCell::mgrs_tile(tile) else {
            done_calls = done_calls.saturating_add(months.len());
            continue;
        };
        let mut tile_ticks = Vec::new();
        for &month in months {
            if cancel.is_cancelled() {
                return Err("cancelled".to_owned());
            }
            on_progress(AnalyticsProgress::discovering(
                done_calls,
                total_calls,
                format!("Tile {tile} · {}", month.cache_key_part()),
            ));
            match net.handle().block_on(provider.discover_month_ticks(
                cell.clone(),
                month,
                true,
                cancel,
            )) {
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
            done_calls = done_calls.saturating_add(1);
        }
        ticks_by_tile.push((tile.clone(), tile_ticks));
    }
    Ok(ticks_by_tile)
}

/// Batch-hydrate all item IDs referenced by `epochs` that are not already open
/// in `eval.scenes_a` / `eval.scenes_b`.
fn hydrate_items_for_epochs(
    provider: &dyn veldmap_net::CatalogProvider,
    net: &veldmap_net::NetContext,
    eval: &CatalogMosaicEvalTarget,
    epochs: &[PlannedSeriesEpoch],
    cancel: &CancelToken,
    on_progress: &mut impl FnMut(AnalyticsProgress),
) -> Result<HashMap<String, StacItem>, String> {
    let mut need_ids: Vec<String> = Vec::new();
    for ep in epochs {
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
    let total_batches = need_ids.len().div_ceil(HYDRATE_BATCH_SIZE).max(1);
    for (batch_idx, chunk) in need_ids.chunks(HYDRATE_BATCH_SIZE).enumerate() {
        if cancel.is_cancelled() {
            return Err("cancelled".to_owned());
        }
        on_progress(AnalyticsProgress::hydrating(
            batch_idx,
            total_batches,
            epochs.len(),
            format!("Loading metadata for {} scenes…", need_ids.len()),
        ));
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
    Ok(hydrated)
}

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
    on_progress: &mut impl FnMut(AnalyticsProgress),
) -> Result<Option<HydratedCatalogSeries>, String> {
    if cancel.is_cancelled() {
        return Err("cancelled".to_owned());
    }
    let (Some(provider), Some(net)) = (
        target
            .ctx
            .catalog_provider(plan.sensor_profile_id.as_deref()),
        target.ctx.net(),
    ) else {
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

    let ticks_by_tile =
        discover_ticks_for_months(&*provider, &net, mgrs_tiles, &months, cancel, on_progress)?;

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

    let hydrated = hydrate_items_for_epochs(&*provider, &net, eval, &epochs, cancel, on_progress)?;
    Ok(Some((epochs, hydrated)))
}

/// Hydrated endpoint epochs for pixelwise dual-epoch catalog diff (`A` and `B`).
struct HydratedDiffEndpoints {
    epoch_a: Option<PlannedSeriesEpoch>,
    epoch_b: Option<PlannedSeriesEpoch>,
    hydrated: HashMap<String, StacItem>,
}

/// Per-`(mgrs_tile, month)` Tier-1 tick cache avoiding duplicate STAC month
/// queries when expanding lookback windows (e.g. 45d -> 120d) or comparing
/// dual-epoch endpoints.
type TileMonthTickCache = BTreeMap<(String, YearMonth), Vec<CatalogTickItem>>;

/// Fetch any `(tile, month)` pairs not already cached in `fetched`, then
/// assemble per-tile tick slices covering `months`.
fn discover_ticks_cached_for_months(
    provider: &dyn veldmap_net::CatalogProvider,
    net: &veldmap_net::NetContext,
    mgrs_tiles: &[String],
    months: &[YearMonth],
    fetched: &mut TileMonthTickCache,
    cancel: &CancelToken,
    on_progress: &mut impl FnMut(AnalyticsProgress),
) -> Result<Vec<(String, Vec<CatalogTickItem>)>, String> {
    let mut missing_pairs: Vec<(String, YearMonth)> = Vec::new();
    for &m in months {
        for tile in mgrs_tiles {
            if !fetched.contains_key(&(tile.clone(), m)) {
                missing_pairs.push((tile.clone(), m));
            }
        }
    }
    if !missing_pairs.is_empty() {
        let total_calls = missing_pairs.len();
        for (done_calls, (tile, m)) in missing_pairs.into_iter().enumerate() {
            if cancel.is_cancelled() {
                return Err("cancelled".to_owned());
            }
            let Some(cell) = CatalogCell::mgrs_tile(&tile) else {
                fetched.insert((tile, m), Vec::new());
                continue;
            };
            on_progress(AnalyticsProgress::discovering(
                done_calls,
                total_calls,
                format!("Tile {tile} · {}", m.cache_key_part()),
            ));
            let mut tile_ticks = Vec::new();
            match net
                .handle()
                .block_on(provider.discover_month_ticks(cell, m, true, cancel))
            {
                Ok(page) => tile_ticks.extend(page.items.iter().cloned()),
                Err(_) if cancel.is_cancelled() => return Err("cancelled".to_owned()),
                Err(err) => {
                    tracing::debug!(
                        tile = %tile,
                        month = %m.cache_key_part(),
                        error = %err,
                        "Catalog month discovery failed; continuing"
                    );
                }
            }
            fetched.insert((tile, m), tile_ticks);
        }
    }
    let mut by_tile: Vec<(String, Vec<CatalogTickItem>)> =
        mgrs_tiles.iter().map(|t| (t.clone(), Vec::new())).collect();
    for (tile, dst) in &mut by_tile {
        for &m in months {
            if let Some(ticks) = fetched.get(&(tile.clone(), m)) {
                dst.extend(ticks.iter().cloned());
            }
        }
    }
    Ok(by_tile)
}

/// Resolve the nearest single-pass epoch strictly within `target_date`'s own
/// isolated window (first `[-45, +15]` days, expanding once to `[-120, +30]`
/// days if cloudy), clamped so it never crosses `other_date` when
/// `target_date != other_date`.
#[expect(
    clippy::too_many_arguments,
    reason = "isolated endpoint picker shares provider, net, tiles, dates, cloud threshold, month cache, cancel token, and progress callback"
)]
fn pick_isolated_diff_endpoint(
    provider: &dyn veldmap_net::CatalogProvider,
    net: &veldmap_net::NetContext,
    mgrs_tiles: &[String],
    target_date: UtcDate,
    other_date: UtcDate,
    max_cloud_cover: f32,
    fetched_months: &mut TileMonthTickCache,
    cancel: &CancelToken,
    on_progress: &mut impl FnMut(AnalyticsProgress),
) -> Result<Option<PlannedSeriesEpoch>, String> {
    let clamp_window = |back_days: i64, fwd_days: i64| -> (UtcDate, UtcDate) {
        let mut s = target_date.add_days(-back_days);
        let mut e = target_date.add_days(fwd_days);
        if target_date < other_date {
            e = e.min(other_date.add_days(-1));
        } else if target_date > other_date {
            s = s.max(other_date.add_days(1));
        }
        (s, e)
    };

    for &(back_days, fwd_days) in &[(45, 15), (120, 30)] {
        let (start_date, end_date) = clamp_window(back_days, fwd_days);
        if start_date > end_date {
            continue;
        }
        let months = YearMonth::months_covering(start_date, end_date);
        if months.is_empty() {
            continue;
        }
        let ticks_by_tile = discover_ticks_cached_for_months(
            provider,
            net,
            mgrs_tiles,
            &months,
            fetched_months,
            cancel,
            on_progress,
        )?;
        let candidates = select_seasonal_single_pass_epochs(
            &ticks_by_tile,
            start_date,
            end_date,
            Some(target_date),
            max_cloud_cover,
            usize::MAX,
        );
        if let Some(ep) = pick_nearest_epoch_for_date(&candidates, target_date) {
            return Ok(Some(ep.clone()));
        }
    }
    Ok(None)
}

/// Narrowed discovery + hydration for dual-epoch pixelwise diff (`dNBR` /
/// `dNDVI`): resolves each missing endpoint (`ref_date` / `anchor_date`)
/// strictly within its own isolated window (preventing cross-endpoint `X - X`
/// stealing) and hydrates only the chosen endpoint dates instead of scanning
/// and hydrating the full 365-day seasonal window.
#[expect(
    clippy::too_many_arguments,
    reason = "endpoint diff discovery shares target, eval fallback, plan, tiles, endpoint dates, cancel token, and progress callback"
)]
fn discover_and_hydrate_diff_endpoints(
    target: &EvalLayerTarget<AnalyticsTargetKind>,
    eval: &CatalogMosaicEvalTarget,
    plan: &CatalogMosaicSeriesPlan,
    mgrs_tiles: &[String],
    ref_date: UtcDate,
    anchor_date: UtcDate,
    cancel: &CancelToken,
    on_progress: &mut impl FnMut(AnalyticsProgress),
) -> Result<Option<HydratedDiffEndpoints>, String> {
    if cancel.is_cancelled() {
        return Err("cancelled".to_owned());
    }
    let (Some(provider), Some(net)) = (
        target
            .ctx
            .catalog_provider(plan.sensor_profile_id.as_deref()),
        target.ctx.net(),
    ) else {
        return Ok(None);
    };
    if net.is_offline() || mgrs_tiles.is_empty() {
        return Ok(None);
    }

    let need_a = eval.scenes_a.is_empty();
    let need_b = eval.scenes_b.is_empty();
    if !need_a && !need_b {
        return Ok(None);
    }

    let mut fetched_months: TileMonthTickCache = BTreeMap::new();
    let mut ep_a = if need_a {
        pick_isolated_diff_endpoint(
            &*provider,
            &net,
            mgrs_tiles,
            ref_date,
            anchor_date,
            plan.max_cloud_cover,
            &mut fetched_months,
            cancel,
            on_progress,
        )?
    } else {
        None
    };
    let mut ep_b = if need_b {
        pick_isolated_diff_endpoint(
            &*provider,
            &net,
            mgrs_tiles,
            anchor_date,
            ref_date,
            plan.max_cloud_cover,
            &mut fetched_months,
            cancel,
            on_progress,
        )?
    } else {
        None
    };

    // Guard against degenerate identical-date diffs when ref_date != anchor_date.
    if ref_date != anchor_date
        && let (Some(a), Some(b)) = (&ep_a, &ep_b)
        && a.date_label == b.date_label
    {
        let dist_a = UtcDate::parse_iso(&a.date_label).map_or(i64::MAX, |d| {
            (d.days_since_epoch() - ref_date.days_since_epoch()).abs()
        });
        let dist_b = UtcDate::parse_iso(&b.date_label).map_or(i64::MAX, |d| {
            (d.days_since_epoch() - anchor_date.days_since_epoch()).abs()
        });
        if dist_a > dist_b {
            ep_a = None;
        } else {
            ep_b = None;
        }
    }

    let mut chosen = Vec::with_capacity(2);
    if let Some(a) = &ep_a {
        chosen.push(a.clone());
    }
    if let Some(b) = &ep_b {
        chosen.push(b.clone());
    }
    if chosen.is_empty() {
        return Ok(None);
    }

    let hydrated = hydrate_items_for_epochs(&*provider, &net, eval, &chosen, cancel, on_progress)?;
    Ok(Some(HydratedDiffEndpoints {
        epoch_a: ep_a,
        epoch_b: ep_b,
        hydrated,
    }))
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

fn can_discover_live_series(
    target: &EvalLayerTarget<AnalyticsTargetKind>,
    plan: &CatalogMosaicSeriesPlan,
) -> bool {
    target
        .ctx
        .catalog_provider(plan.sensor_profile_id.as_deref())
        .is_some()
        && target.ctx.net().is_some_and(|n| !n.is_offline())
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

    let can_discover = can_discover_live_series(target, series);
    let mgrs_tiles: Vec<String> = wgs84_to_mgrs_tile(point.lat, point.lon)
        .into_iter()
        .collect();
    let discovered = if can_discover {
        discover_and_hydrate_series(target, eval, series, &mgrs_tiles, ctx.cancel, on_progress)?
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
            on_progress(AnalyticsProgress::sampling(
                epoch_idx,
                total,
                0,
                1,
                ep.date_label.clone(),
                true,
            ));

            let (epoch_scenes, first_err) =
                open_epoch_scenes(target, eval, series, &ep.items, &hydrated, true, ctx.cancel)?;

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
        on_progress(AnalyticsProgress::sampling(
            epoch_idx,
            total_epochs,
            0,
            1,
            fallback_label.to_owned(),
            false,
        ));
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
        on_progress(AnalyticsProgress::sampling(
            epoch_idx,
            total_epochs,
            0,
            1,
            eval.epoch_b_label.clone(),
            false,
        ));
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
/// (reusing already-open `eval` scenes whenever present), returning the opened
/// scenes alongside the first non-cancellation open error if any.
fn open_epoch_scenes(
    target: &EvalLayerTarget<AnalyticsTargetKind>,
    eval: &CatalogMosaicEvalTarget,
    series: &CatalogMosaicSeriesPlan,
    ticks: &[CatalogTickItem],
    hydrated: &HashMap<String, StacItem>,
    open_optional_qa: bool,
    cancel: &CancelToken,
) -> Result<(Vec<CatalogMosaicEvalScene>, Option<String>), String> {
    let mut scenes = Vec::with_capacity(ticks.len());
    let mut first_err: Option<String> = None;
    for tick in ticks {
        if cancel.is_cancelled() {
            return Err("cancelled".to_owned());
        }
        if let Some(open) = find_already_open_scene(eval, &tick.id) {
            scenes.push(open);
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
            series.sensor_profile_id.as_deref(),
            item,
            &series.recipe_id,
            &series.band_math_style,
            &series.formula_label,
            open_optional_qa,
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
                tracing::debug!(scene_id = %tick.id, error = %err, "Failed to open catalog series scene");
                first_err.get_or_insert(err);
            }
        }
    }
    Ok((scenes, first_err))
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
    let can_discover = can_discover_live_series(target, series);
    let mut owned_a: Vec<CatalogMosaicEvalScene> = Vec::new();
    let mut owned_b: Vec<CatalogMosaicEvalScene> = Vec::new();
    let mut label_a = eval
        .epoch_a_label
        .clone()
        .or_else(|| series.reference_date.map(UtcDate::format_iso))
        .unwrap_or_else(|| "Epoch A".to_owned());
    let mut label_b = eval.epoch_b_label.clone();

    let did_discover = (eval.scenes_a.is_empty() || eval.scenes_b.is_empty())
        && can_discover
        && series.reference_date.is_some();
    if did_discover && let Some(ref_date) = series.reference_date {
        let mgrs_tiles = collect_aoi_mgrs_tiles(&polygons, series.max_mgrs_tiles)?;
        if let Some(HydratedDiffEndpoints {
            epoch_a,
            epoch_b,
            hydrated,
        }) = discover_and_hydrate_diff_endpoints(
            target,
            eval,
            series,
            &mgrs_tiles,
            ref_date,
            series.anchor_date,
            ctx.cancel,
            on_progress,
        )? {
            if eval.scenes_a.is_empty()
                && let Some(ep_a) = epoch_a
            {
                label_a = ep_a.date_label.clone();
                (owned_a, _) = open_epoch_scenes(
                    target,
                    eval,
                    series,
                    &ep_a.items,
                    &hydrated,
                    false,
                    ctx.cancel,
                )?;
            }
            if eval.scenes_b.is_empty()
                && let Some(ep_b) = epoch_b
            {
                label_b = ep_b.date_label.clone();
                (owned_b, _) = open_epoch_scenes(
                    target,
                    eval,
                    series,
                    &ep_b.items,
                    &hydrated,
                    false,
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
        did_discover,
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

fn scene_mgrs_tile(scene: &CatalogMosaicEvalScene) -> Option<String> {
    if let Some(ref tile) = scene.provenance.mgrs_tile
        && !tile.is_empty()
    {
        return Some(tile.clone());
    }
    let (lat, lon) = scene.spec.reference_input().frame.geodetic(0.5, 0.5);
    wgs84_to_mgrs_tile(lat, lon)
}

/// Return the subset of `aoi_mgrs_tiles` NOT already covered by `open_scenes`.
fn uncovered_aoi_mgrs_tiles(
    aoi_mgrs_tiles: &[String],
    open_scenes: &[CatalogMosaicEvalScene],
) -> Vec<String> {
    let covered: Vec<String> = open_scenes.iter().filter_map(scene_mgrs_tile).collect();
    aoi_mgrs_tiles
        .iter()
        .filter(|tile| !covered.iter().any(|c| c.eq_ignore_ascii_case(tile)))
        .cloned()
        .collect()
}

/// Latest clear single-pass ticks per MGRS tile paired with their hydrated STAC
/// items keyed by item ID.
type HydratedCurrentDateTiles = (Vec<CatalogTickItem>, HashMap<String, StacItem>);

/// Discover the latest clear single-pass acquisition **per MGRS tile** for
/// `missing_tiles` within a trailing 45-day window ending at `plan.anchor_date`,
/// expanding only still-missing tiles once to 120 days while reusing
/// already-fetched `(tile, month)` STAC pages, then batch-hydrating the
/// selected items ordered newest-first.
fn discover_and_hydrate_current_date_tiles(
    target: &EvalLayerTarget<AnalyticsTargetKind>,
    eval: &CatalogMosaicEvalTarget,
    plan: &CatalogMosaicSeriesPlan,
    missing_tiles: &[String],
    cancel: &CancelToken,
    on_progress: &mut impl FnMut(AnalyticsProgress),
) -> Result<Option<HydratedCurrentDateTiles>, String> {
    if cancel.is_cancelled() {
        return Err("cancelled".to_owned());
    }
    let (Some(provider), Some(net)) = (
        target
            .ctx
            .catalog_provider(plan.sensor_profile_id.as_deref()),
        target.ctx.net(),
    ) else {
        return Ok(None);
    };
    if net.is_offline() || missing_tiles.is_empty() {
        return Ok(None);
    }

    let end_date = plan.anchor_date;
    let mut fetched: TileMonthTickCache = BTreeMap::new();
    let mut selected: BTreeMap<String, (UtcDate, CatalogTickItem)> = BTreeMap::new();

    for &lookback_days in &[45i64, 120i64] {
        let remaining: Vec<String> = missing_tiles
            .iter()
            .filter(|t| !selected.contains_key(*t))
            .cloned()
            .collect();
        if remaining.is_empty() {
            break;
        }
        let start_date = end_date.add_days(-lookback_days);
        let months = YearMonth::months_covering(start_date, end_date);
        if months.is_empty() {
            continue;
        }
        let ticks_by_tile = discover_ticks_cached_for_months(
            &*provider,
            &net,
            &remaining,
            &months,
            &mut fetched,
            cancel,
            on_progress,
        )?;
        let picked =
            select_latest_pass_per_tile(&ticks_by_tile, start_date, end_date, plan.max_cloud_cover);
        selected.extend(picked);
    }

    if selected.is_empty() {
        return Ok(None);
    }

    let mut ordered: Vec<(UtcDate, CatalogTickItem)> = selected.into_values().collect();
    ordered.sort_by(|(da, ta), (db, tb)| {
        db.cmp(da)
            .then_with(|| rank_tick_cloud_cover(ta).total_cmp(&rank_tick_cloud_cover(tb)))
            .then_with(|| ta.id.cmp(&tb.id))
    });
    let items: Vec<CatalogTickItem> = ordered.into_iter().map(|(_, t)| t).collect();
    let hydrate_epoch = PlannedSeriesEpoch {
        date_label: end_date.format_iso(),
        items: items.clone(),
    };
    let hydrated = hydrate_items_for_epochs(
        &*provider,
        &net,
        eval,
        &[hydrate_epoch],
        cancel,
        on_progress,
    )?;
    Ok(Some((items, hydrated)))
}

#[expect(
    clippy::too_many_arguments,
    reason = "single-epoch current-date stack scan bundles target, scenes, date/formula labels, AOI metadata, weighting, QA bits, phase flag, decode ctx, and progress callback"
)]
fn scan_current_date_stack(
    target: &EvalLayerTarget<AnalyticsTargetKind>,
    scenes: &[CatalogMosaicEvalScene],
    fallback_date_label: &str,
    formula_label: &str,
    aoi_name: &str,
    polygons: Vec<AoiPolygonInfo>,
    weighting: WeightMode,
    qa_mask_bits: Option<u32>,
    multi_phase: bool,
    ctx: &DecodeContext<'_>,
    on_progress: &mut impl FnMut(AnalyticsProgress),
) -> Result<ZonalSeriesResult, String> {
    let (info, rows) = scan_zonal_catalog_mosaic_stack(
        target,
        scenes,
        &polygons,
        weighting,
        0,
        fallback_date_label,
        0,
        1,
        multi_phase,
        ctx,
        on_progress,
    )
    .map_err(EpochScanError::into_string)?;
    let first_spec = scenes.first().map(|s| &s.spec);
    Ok(ZonalSeriesResult {
        layer_id: target.layer_id,
        layer_name: target.layer_name.clone(),
        aoi_name: aoi_name.to_owned(),
        formula_or_band: formula_label.to_owned(),
        unit: first_spec.and_then(|s| s.output_units()),
        crs: first_spec.map_or_else(String::new, |s| s.crs_label()),
        qa_mask_bits,
        weighting,
        polygons,
        epochs: vec![info],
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

    let can_discover = can_discover_live_series(target, series);

    // Instant `Current Date` mode:
    // - Offline or when `eval.scenes_b` covers all AOI MGRS tiles: reuse
    //   already-open `eval.scenes_b` directly with zero STAC discovery.
    // - Zoomed-in off-viewport AOI or zoomed-out multi-MGRS AOI (`scenes_b`
    //   missing one or more AOI MGRS tiles): discover the latest clear pass
    //   **per MGRS tile** within trailing 45d (expanding still-missing tiles
    //   to 120d reusing already-fetched months) and composite into one stack.
    if series.current_date_only {
        if !can_discover {
            if eval.scenes_b.is_empty() {
                return Err(empty_catalog_fallback_error("AOI", false));
            }
            return scan_current_date_stack(
                target,
                &eval.scenes_b,
                &eval.epoch_b_label,
                &eval.formula_label,
                aoi_name,
                polygons,
                weighting,
                qa_mask_bits,
                false,
                ctx,
                on_progress,
            );
        }

        let aoi_mgrs_tiles = collect_aoi_mgrs_tiles(&polygons, series.max_mgrs_tiles)?;
        let missing_tiles = uncovered_aoi_mgrs_tiles(&aoi_mgrs_tiles, &eval.scenes_b);
        if !eval.scenes_b.is_empty() && missing_tiles.is_empty() {
            return scan_current_date_stack(
                target,
                &eval.scenes_b,
                &eval.epoch_b_label,
                &eval.formula_label,
                aoi_name,
                polygons,
                weighting,
                qa_mask_bits,
                false,
                ctx,
                on_progress,
            );
        }

        let mut combined_scenes: Vec<CatalogMosaicEvalScene> = eval
            .scenes_b
            .iter()
            .filter(|s| {
                scene_mgrs_tile(s)
                    .is_none_or(|t| aoi_mgrs_tiles.iter().any(|a| a.eq_ignore_ascii_case(&t)))
            })
            .cloned()
            .collect();
        let mut discovered_items: Vec<CatalogTickItem> = Vec::new();
        let mut first_open_err: Option<String> = None;

        if let Some((items, hydrated)) = discover_and_hydrate_current_date_tiles(
            target,
            eval,
            series,
            &missing_tiles,
            ctx.cancel,
            on_progress,
        )? {
            discovered_items = items;
            let progress_date = discovered_items
                .first()
                .and_then(|t| t.datetime.as_deref())
                .and_then(UtcDate::parse_iso)
                .map(UtcDate::format_iso)
                .unwrap_or_else(|| eval.epoch_b_label.clone());
            on_progress(AnalyticsProgress::sampling(0, 1, 0, 1, progress_date, true));
            let (opened_extra, open_err) = open_epoch_scenes(
                target,
                eval,
                series,
                &discovered_items,
                &hydrated,
                false,
                ctx.cancel,
            )?;
            first_open_err = open_err;
            combined_scenes.extend(opened_extra);
        }

        if combined_scenes.is_empty() {
            if let Some(first_tick) = discovered_items.first() {
                let date_label = first_tick
                    .datetime
                    .as_deref()
                    .and_then(UtcDate::parse_iso)
                    .map(UtcDate::format_iso)
                    .unwrap_or_else(|| eval.epoch_b_label.clone());
                let ts = normalize_iso8601_utc(&date_label, &date_label);
                let rows = failed_zonal_rows(
                    &polygons,
                    0,
                    &date_label,
                    &ts,
                    first_open_err
                        .as_deref()
                        .unwrap_or("Scene could not be opened"),
                );
                return Ok(ZonalSeriesResult {
                    layer_id: target.layer_id,
                    layer_name: target.layer_name.clone(),
                    aoi_name: aoi_name.to_owned(),
                    formula_or_band: series.formula_label.clone(),
                    unit: None,
                    crs: String::new(),
                    qa_mask_bits,
                    weighting,
                    polygons,
                    epochs: vec![ZonalEpochInfo {
                        epoch_index: 0,
                        date_label,
                        timestamp_utc: ts,
                    }],
                    rows,
                    secondary_metrics: Vec::new(),
                });
            }
            if !eval.scenes_b.is_empty() {
                return scan_current_date_stack(
                    target,
                    &eval.scenes_b,
                    &eval.epoch_b_label,
                    &eval.formula_label,
                    aoi_name,
                    polygons,
                    weighting,
                    qa_mask_bits,
                    true,
                    ctx,
                    on_progress,
                );
            }
            return Err(empty_catalog_fallback_error("AOI", can_discover));
        }

        let fallback_date = combined_scenes
            .iter()
            .filter_map(|s| UtcDate::parse_iso(&s.provenance.date_label))
            .max()
            .map(UtcDate::format_iso)
            .unwrap_or_else(|| eval.epoch_b_label.clone());
        let res = scan_current_date_stack(
            target,
            &combined_scenes,
            &fallback_date,
            &series.formula_label,
            aoi_name,
            polygons,
            weighting,
            qa_mask_bits,
            true,
            ctx,
            on_progress,
        );
        drop(combined_scenes);
        return res;
    }

    let discovered = if can_discover {
        let mgrs_tiles = collect_aoi_mgrs_tiles(&polygons, series.max_mgrs_tiles)?;
        discover_and_hydrate_series(target, eval, series, &mgrs_tiles, ctx.cancel, on_progress)?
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
            on_progress(AnalyticsProgress::sampling(
                epoch_idx,
                total,
                0,
                1,
                ep.date_label.clone(),
                true,
            ));

            let (epoch_scenes, first_err) = open_epoch_scenes(
                target, eval, series, &ep.items, &hydrated, false, ctx.cancel,
            )?;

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
                true,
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
                Err(EpochScanError::Cancelled) => {
                    return Err("cancelled".to_owned());
                }
                Err(EpochScanError::Guardrail(msg)) => return Err(msg),
                Err(EpochScanError::EpochFailed(err)) => {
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
            false,
            ctx,
            on_progress,
        )
        .map_err(EpochScanError::into_string)?;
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
            false,
            ctx,
            on_progress,
        )
        .map_err(EpochScanError::into_string)?;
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
