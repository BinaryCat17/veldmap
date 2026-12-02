//! Multi-polygon AOI zonal rasterization, budget-bounded chunk-window scanning,
//! Horn `3×3` zonal `Slope (°)`, and multi-MGRS catalog scene-stack scanning.

use std::collections::HashSet;
use std::sync::Arc;

use veldmap_core::expr::DiffSign;
use veldmap_core::geo::{Frame, FrameExportGeoref, wgs84_to_mgrs_tile};
use veldmap_core::sync::CancelToken;
use veldmap_core::tile::sample_terrain_from_3x3;
use veldmap_raster::{ChunkCachePolicy, DecodeContext, PixelRect, RegionChunkPlan};

use crate::layers::GeocellCoord;
use crate::layers::eval::{
    AnalyticsTargetKind, BandInputSpec, BandWindowReader, CatalogMosaicEvalScene, EvalLayerTarget,
    EvalPixelOutcome, MAX_REF_BATCH_DECODED_BYTES, MaskSweepAbort, MaskedPixelCount,
    PreparedScalarEvaluator, ProjectedPolygonMask, ScalarEvalSpec, eval_temporal_delta,
    gather_3x3_window, map_ref_rect_to_band_rect, partition_ref_batches,
    safe_remote_batch_cap_bytes,
};

use super::super::csv::normalize_iso8601_utc;
use super::super::stats::ZonalAccumulator;
use super::super::types::{
    AnalyticsMetric, AnalyticsProgress, AoiPolygonInfo, EpochRowStatus, PolygonEpochRow,
    PolygonZonalStats, WeightMode, ZonalEpochInfo,
};
use super::{MAX_AOI_PIXELS_PER_EPOCH, SLOPE_REQUIRES_SINGLE_BAND_ERR};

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

pub(super) struct EpochScanMeta<'a> {
    pub(super) epoch_index: usize,
    pub(super) date_label: &'a str,
    pub(super) timestamp_utc: &'a str,
    pub(super) completed_epochs: usize,
    pub(super) total_epochs: usize,
}

pub(super) enum EpochScanError {
    Cancelled,
    /// Fatal AOI-size guardrail rejection that applies across all epochs and
    /// must abort multi-epoch scans immediately without opening remaining
    /// remote dates.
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

    pub(super) fn into_string(self) -> String {
        match self {
            Self::Cancelled => "cancelled".to_owned(),
            Self::Guardrail(msg) | Self::EpochFailed(msg) => msg,
        }
    }
}

/// Soft cap on decoded `f64` chunks retained in [`BandWindowReader`] during
/// multi-chunk zonal `Slope (°)` scans (`32 MiB` = 16 `512×512` `f64` tiles).
const SLOPE_CACHE_MAX_BYTES: usize = 2 * MAX_REF_BATCH_DECODED_BYTES;

/// Ceiling on total decoded chunk pixels per epoch (`4 × MAX_AOI_PIXELS_PER_EPOCH`
/// = `100M` px) so thin diagonal corridors or disjoint sparse parcels cannot
/// trigger unbounded tile I/O even when exact covered pixels are `<= 25M`.
pub(super) const MAX_AOI_DECODED_CHUNK_PIXELS_PER_EPOCH: u64 =
    MAX_AOI_PIXELS_PER_EPOCH.saturating_mul(4);

/// Maximum scanline `edge × row` operations permitted while counting exact
/// covered pixels for AOIs whose bounding-box sum exceeds
/// [`MAX_AOI_PIXELS_PER_EPOCH`].
const MAX_SCANLINE_EDGE_ROW_OPS: u64 = 200_000_000;

/// Cumulative per-epoch pixel guardrail accounting across single- and
/// multi-grid (`DemMosaic` / multi-MGRS `CatalogMosaic`) zonal scans.
#[derive(Clone, Copy, Debug)]
pub(super) struct ZonalPixelBudget {
    /// Cumulative covered (or per-grid-bounded fast-path bbox) AOI pixels.
    pub(super) covered_px: u64,
    /// Cumulative planned chunk pixels that will actually be decoded.
    pub(super) decoded_chunk_px: u64,
    /// Total grids sharing this budget (`>= 1`). When `> 1`, the `O(1)` bbox
    /// fast path only fires if `local_bbox_px <= MAX_AOI_PIXELS_PER_EPOCH / total_grids`
    /// so an inflated bbox upper bound on an earlier grid can never poison a
    /// subsequent grid's exact scanline budget.
    total_grids: usize,
}

impl ZonalPixelBudget {
    pub(super) fn new(total_grids: usize) -> Self {
        Self {
            covered_px: 0,
            decoded_chunk_px: 0,
            total_grids: total_grids.max(1),
        }
    }

    fn fast_path_local_bbox_cap(&self) -> u64 {
        MAX_AOI_PIXELS_PER_EPOCH / (self.total_grids as u64)
    }
}

struct PreparedZonalGrid {
    projected: Vec<ProjectedAoiPolygon>,
    plans: Vec<RegionChunkPlan>,
}

/// Project all AOI polygons onto `ref_band`'s canonical grid, enforce the
/// exact scanline-covered `MAX_AOI_PIXELS_PER_EPOCH` (`25M` px) guardrail with
/// a per-grid-safe `O(1)` bounding-box fast path, prune empty chunks in a
/// single scanline sweep, and enforce the `4×` (`100M` px) decoded-chunk pixel
/// ceiling.
fn prepare_projected_zonal_grid(
    ref_band: &BandInputSpec,
    polygons: &[AoiPolygonInfo],
    budget: &mut ZonalPixelBudget,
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
    let mut local_bbox_px = 0u64;

    for poly in polygons {
        if let Some(mask) =
            ProjectedPolygonMask::from_geometry(&poly.geometry, ref_frame, ref_w, ref_h)
        {
            let bounds = mask.bounds;
            let area_px = u64::from(bounds.width).saturating_mul(u64::from(bounds.height));
            local_bbox_px = local_bbox_px.saturating_add(area_px);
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

    // O(1) fast path: only accept the bbox upper bound without exact scanline
    // counting when it fits within BOTH the remaining global 25M budget AND
    // this grid's fair share (`25M / total_grids`), preventing an earlier
    // sparse grid's bbox from falsely rejecting a later grid.
    let (local_covered_px, exact_counted) = if local_bbox_px <= budget.fast_path_local_bbox_cap()
        && budget.covered_px.saturating_add(local_bbox_px) <= MAX_AOI_PIXELS_PER_EPOCH
    {
        budget.covered_px = budget.covered_px.saturating_add(local_bbox_px);
        (local_bbox_px, false)
    } else {
        let mut exact_sum = 0u64;
        let mut edge_row_ops = 0u64;
        for proj in &projected {
            let remaining = MAX_AOI_PIXELS_PER_EPOCH
                .saturating_sub(budget.covered_px.saturating_add(exact_sum));
            match proj.mask.count_covered_pixels_bounded(
                remaining,
                MAX_SCANLINE_EDGE_ROW_OPS,
                &mut edge_row_ops,
                cancel,
            ) {
                MaskedPixelCount::WithinLimit(n) => {
                    exact_sum = exact_sum.saturating_add(n);
                }
                MaskedPixelCount::ExceededLimit(n) => {
                    let total_so_far = budget
                        .covered_px
                        .saturating_add(exact_sum)
                        .saturating_add(n);
                    return Err(EpochScanError::Guardrail(format!(
                        "AOI polygons cover over {:.1}M pixels on this raster (exceeding the {:.0}M-pixel safety guardrail); narrow the AOI or select fewer parcels",
                        (total_so_far as f64) / 1e6,
                        (MAX_AOI_PIXELS_PER_EPOCH as f64) / 1e6,
                    )));
                }
                MaskedPixelCount::ExceededComplexity => {
                    return Err(EpochScanError::Guardrail(format!(
                        "AOI polygon scanline complexity exceeded the safety guardrail while counting {:.1}M bounding-box pixels; simplify or narrow the AOI",
                        (local_bbox_px as f64) / 1e6,
                    )));
                }
                MaskedPixelCount::Cancelled => return Err(EpochScanError::Cancelled),
            }
        }
        budget.covered_px = budget.covered_px.saturating_add(exact_sum);
        (exact_sum, true)
    };

    let union_rect = PixelRect::from_bounds(union_x0, union_y0, union_x1, union_y1);
    let all_plans = ref_band
        .plan_region_chunks(union_rect)
        .map_err(|e| EpochScanError::from_io_err(e.to_string(), cancel))?;
    let mut plans: Vec<RegionChunkPlan> = all_plans
        .into_iter()
        .filter(|plan| projected.iter().any(|p| p.bounds.intersects(plan.rect)))
        .collect();

    let sum_plan_px = |ps: &[RegionChunkPlan]| -> u64 {
        ps.iter()
            .map(|p| u64::from(p.rect.width).saturating_mul(u64::from(p.rect.height)))
            .fold(0u64, u64::saturating_add)
    };
    let mut decoded_px = sum_plan_px(&plans);

    // Single-pass O(rows × edges) chunk pruning whenever there are many chunks
    // (`> 16`), the polygon is known sparse (`bbox > 2 * covered`), or unpruned
    // chunks would breach the 4× decoded-chunk ceiling.
    let exceeds_unpruned_cap =
        budget.decoded_chunk_px.saturating_add(decoded_px) > MAX_AOI_DECODED_CHUNK_PIXELS_PER_EPOCH;
    let should_prune = plans.len() > 16
        || (exact_counted && local_bbox_px > local_covered_px.saturating_mul(2))
        || exceeds_unpruned_cap;
    if should_prune && !plans.is_empty() {
        let plan_rects: Vec<PixelRect> = plans.iter().map(|p| p.rect).collect();
        let mut hits = vec![false; plans.len()];
        let mut sweep_ops = 0u64;
        let mut aborted_complexity = false;
        for proj in &projected {
            match proj.mask.mark_intersecting_rects(
                &plan_rects,
                &mut hits,
                MAX_SCANLINE_EDGE_ROW_OPS,
                &mut sweep_ops,
                cancel,
            ) {
                Ok(()) => {}
                Err(MaskSweepAbort::Cancelled) => return Err(EpochScanError::Cancelled),
                Err(MaskSweepAbort::ExceededComplexity) => {
                    aborted_complexity = true;
                    break;
                }
            }
        }
        if !aborted_complexity {
            plans = plans
                .into_iter()
                .zip(hits)
                .filter_map(|(plan, hit)| hit.then_some(plan))
                .collect();
            decoded_px = sum_plan_px(&plans);
        } else if exceeds_unpruned_cap {
            return Err(EpochScanError::Guardrail(format!(
                "AOI polygon scanline complexity exceeded the safety guardrail while pruning {} tiles; simplify or narrow the AOI",
                plans.len(),
            )));
        }
    }

    let next_decoded = budget.decoded_chunk_px.saturating_add(decoded_px);
    if next_decoded > MAX_AOI_DECODED_CHUNK_PIXELS_PER_EPOCH {
        return Err(EpochScanError::Guardrail(format!(
            "AOI requires decoding {:.1}M chunk pixels across {} tiles (exceeding the {:.0}M-pixel decoded-chunk safety guardrail); narrow the AOI or split sparse corridors",
            (next_decoded as f64) / 1e6,
            plans.len(),
            (MAX_AOI_DECODED_CHUNK_PIXELS_PER_EPOCH as f64) / 1e6,
        )));
    }
    budget.decoded_chunk_px = next_decoded;

    Ok(Some(PreparedZonalGrid { projected, plans }))
}

/// Compute a geocell's per-pixel angular area (`deg²/px`) once for unbiased
/// `WeightMode::CosLat` weighting across COP-DEM latitude-band spacing
/// transitions (`±50°/60°/70°/75°/80°/85°`).
pub(super) fn pixel_angular_area_deg2(frame: &Frame, width: u32, height: u32) -> f64 {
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

/// Accumulate metre-normalized Horn `3×3` zonal `Slope (°)` statistics for one
/// single-band raster (or one `1°×1°` `DemMosaic` geocell) into `accumulators`
/// using a row-major budget-bounded halo cache (`SLOPE_CACHE_MAX_BYTES`).
#[expect(
    clippy::too_many_arguments,
    reason = "zonal slope scanner shares state across single-band DEM and multi-geocell DemMosaic scans"
)]
pub(super) fn scan_zonal_slope_into(
    target: &EvalLayerTarget<AnalyticsTargetKind>,
    ref_band: &mut BandInputSpec,
    polygons: &[AoiPolygonInfo],
    accumulators: &mut [ZonalAccumulator],
    weighting: WeightMode,
    ownership_geocell: Option<GeocellCoord>,
    budget: &mut ZonalPixelBudget,
    meta: &EpochScanMeta<'_>,
    ctx: &DecodeContext<'_>,
    on_progress: &mut impl FnMut(AnalyticsProgress),
) -> Result<(), EpochScanError> {
    let ref_frame = Arc::clone(&ref_band.frame);
    let ref_w = ref_band.width();
    let ref_h = ref_band.height();

    let Some(PreparedZonalGrid { projected, plans }) =
        prepare_projected_zonal_grid(ref_band, polygons, budget, ctx.cancel)?
    else {
        return Ok(());
    };
    let total_chunks = plans.len().max(1);
    let area_scale = if ownership_geocell.is_some() && weighting == WeightMode::CosLat {
        pixel_angular_area_deg2(&ref_frame, ref_w, ref_h)
    } else {
        1.0
    };

    let z_to_metres = ref_band.vertical_to_metres;
    let mut halo_cache = BandWindowReader::new();
    for (done_chunks, plan) in plans.iter().enumerate() {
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
            if let Some(inter) = plan.rect.intersect(proj.bounds) {
                ax0 = ax0.min(inter.x0);
                ay0 = ay0.min(inter.y0);
                ax1 = ax1.max(inter.x1());
                ay1 = ay1.max(inter.y1());
            }
        }
        if ax0 >= ax1 || ay0 >= ay1 {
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
                ctx,
            )
            .map_err(|e| EpochScanError::from_io_err(e, ctx.cancel))?;

        for proj in &projected {
            if !proj.bounds.intersects(plan.rect) {
                continue;
            }
            let acc = &mut accumulators[proj.polygon_index];
            proj.for_each_covered_pixel(plan.rect, |px, py| {
                if let Some(owner) = ownership_geocell
                    && !pixel_owned_by_geocell(&ref_frame, ref_w, ref_h, px, py, owner)
                {
                    return;
                }
                let window =
                    gather_3x3_window(px, py, ref_w, ref_h, |nx, ny| halo_cache.sample_f64(nx, ny));
                let slope =
                    sample_terrain_from_3x3(&ref_frame, ref_w, ref_h, px, py, window, z_to_metres)
                        .and_then(|t| t.slope_deg)
                        .filter(|v| v.is_finite());
                match slope {
                    Some(s) => {
                        let w =
                            pixel_weight(weighting, &ref_frame, ref_w, ref_h, px, py, area_scale);
                        acc.push_valid(s, w);
                    }
                    None => acc.push_nodata(),
                }
            });
        }
    }
    Ok(())
}

/// Unified zonal scanner accumulating one topmost-first stack of co-registered
/// [`ScalarEvalSpec`]s into `accumulators`.
#[expect(
    clippy::too_many_arguments,
    reason = "unified zonal scene-stack scanner shares state across Static, Timeline, DemMosaic, and CatalogMosaic scans"
)]
pub(super) fn scan_zonal_scene_stack(
    target: &EvalLayerTarget<AnalyticsTargetKind>,
    specs: &[&ScalarEvalSpec],
    polygons: &[AoiPolygonInfo],
    accumulators: &mut [ZonalAccumulator],
    weighting: WeightMode,
    area_scale: f64,
    budget: &mut ZonalPixelBudget,
    meta: &EpochScanMeta<'_>,
    ctx: &DecodeContext<'_>,
    mut is_pixel_owned: impl FnMut(&Frame, u32, u32, u32, u32) -> bool,
    mut on_valid_scene: impl FnMut(usize, usize),
    on_progress: &mut impl FnMut(AnalyticsProgress),
) -> Result<(), EpochScanError> {
    let Some(&first_spec) = specs.first() else {
        return Ok(());
    };
    let first_ref = first_spec.reference_input();
    let ref_frame = Arc::clone(&first_ref.frame);
    let ref_w = first_ref.width();
    let ref_h = first_ref.height();

    let Some(PreparedZonalGrid { projected, plans }) =
        prepare_projected_zonal_grid(first_ref, polygons, budget, ctx.cancel)?
    else {
        return Ok(());
    };

    let mut evaluators: Vec<PreparedScalarEvaluator> = specs
        .iter()
        .map(|s| {
            PreparedScalarEvaluator::new((*s).clone(), Arc::clone(&ref_frame), ref_w, ref_h, true)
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
            return Err(EpochScanError::Cancelled);
        }
        on_progress(AnalyticsProgress {
            completed_epochs: meta.completed_epochs,
            total_epochs: meta.total_epochs,
            completed_chunks: done_chunks,
            total_chunks,
            current_label: meta.date_label.to_owned(),
        });
        let mut active_rects = Vec::new();
        for plan in &plans[range.clone()] {
            for proj in &projected {
                if let Some(inter) = plan.rect.intersect(proj.bounds) {
                    active_rects.push(inter);
                }
            }
        }
        if active_rects.is_empty() {
            done_chunks += range.len();
            continue;
        }
        for eval in &mut evaluators {
            eval.update_for_rects(&target.ctx, &active_rects, ChunkCachePolicy::ReadOnly, ctx)
                .map_err(|e| EpochScanError::from_io_err(e, ctx.cancel))?;
        }

        for plan in &plans[range] {
            if ctx.cancel.is_cancelled() {
                return Err(EpochScanError::Cancelled);
            }
            for proj in &projected {
                if !proj.bounds.intersects(plan.rect) {
                    continue;
                }
                let poly_idx = proj.polygon_index;
                let acc = &mut accumulators[poly_idx];
                proj.for_each_covered_pixel(plan.rect, |px, py| {
                    if !is_pixel_owned(&ref_frame, ref_w, ref_h, px, py) {
                        return;
                    }
                    let mut any_masked = false;
                    for (scene_idx, eval) in evaluators.iter_mut().enumerate() {
                        match eval.eval_pixel((px, py), &mut scratch) {
                            EvalPixelOutcome::Value(v) => {
                                let w = pixel_weight(
                                    weighting, &ref_frame, ref_w, ref_h, px, py, area_scale,
                                );
                                acc.push_valid(v, w);
                                on_valid_scene(poly_idx, scene_idx);
                                return;
                            }
                            EvalPixelOutcome::QaMasked(_) => {
                                any_masked = true;
                            }
                            EvalPixelOutcome::Nodata | EvalPixelOutcome::Unavailable => {}
                        }
                    }
                    if any_masked {
                        acc.push_qa_masked();
                    } else {
                        acc.push_nodata();
                    }
                });
            }
            done_chunks += 1;
        }
    }

    Ok(())
}

#[inline]
pub(super) fn pixel_owned_by_geocell(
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

/// Construct per-polygon [`ZonalAccumulator`]s with deterministic reservoir
/// sampling seeds derived from `(epoch_index, polygon_index)`.
pub(super) fn init_zonal_accumulators(
    polygons: &[AoiPolygonInfo],
    epoch_index: usize,
) -> Vec<ZonalAccumulator> {
    polygons
        .iter()
        .map(|p| {
            let seed = ((epoch_index as u64).wrapping_add(1) << 32) ^ (p.polygon_index as u64 + 1);
            ZonalAccumulator::new(p.area_m2, seed)
        })
        .collect()
}

/// Record a winning scene's ID and normalized acquisition date into per-polygon
/// and epoch-level provenance lists in insertion order without duplicates.
#[inline]
fn record_scene_provenance(
    prov: &crate::layers::SceneProvenance,
    seen_ids: &mut Vec<String>,
    contributing_dates: &mut Vec<(String, String)>,
) {
    if !seen_ids.contains(&prov.scene_id) {
        seen_ids.push(prov.scene_id.clone());
    }
    let acq = prov.acquisition_utc.as_deref().unwrap_or(&prov.date_label);
    let pair = (
        prov.date_label.clone(),
        normalize_iso8601_utc(acq, &prov.date_label),
    );
    if !contributing_dates.contains(&pair) {
        contributing_dates.push(pair);
    }
}

/// Evaluate all AOI polygons across one opened [`ScalarEvalSpec`].
#[expect(
    clippy::too_many_arguments,
    reason = "zonal epoch scan bundles target, spec, polygons, weighting, metric, metadata, and progress callback"
)]
pub(super) fn scan_zonal_epoch(
    target: &EvalLayerTarget<AnalyticsTargetKind>,
    spec: &mut ScalarEvalSpec,
    polygons: &[AoiPolygonInfo],
    weighting: WeightMode,
    metric: AnalyticsMetric,
    meta: EpochScanMeta<'_>,
    ctx: &DecodeContext<'_>,
    on_progress: &mut impl FnMut(AnalyticsProgress),
) -> Result<Vec<PolygonEpochRow>, EpochScanError> {
    let mut accumulators = init_zonal_accumulators(polygons, meta.epoch_index);
    let mut pixel_budget = ZonalPixelBudget::new(1);

    if metric == AnalyticsMetric::SlopeDeg {
        let ScalarEvalSpec::Single { input, .. } = spec else {
            return Err(EpochScanError::Guardrail(
                SLOPE_REQUIRES_SINGLE_BAND_ERR.to_owned(),
            ));
        };
        scan_zonal_slope_into(
            target,
            input,
            polygons,
            &mut accumulators,
            weighting,
            None,
            &mut pixel_budget,
            &meta,
            ctx,
            on_progress,
        )?;
    } else {
        let spec_ref: &ScalarEvalSpec = spec;
        scan_zonal_scene_stack(
            target,
            &[spec_ref],
            polygons,
            &mut accumulators,
            weighting,
            1.0,
            &mut pixel_budget,
            &meta,
            ctx,
            |_, _, _, _, _| true,
            |_, _| {},
            on_progress,
        )?;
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

pub(super) fn finalize_zonal_rows(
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
            } else if stats.qa_masked_px > 0 {
                EpochRowStatus::QaMasked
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

pub(super) fn failed_zonal_rows(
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

struct CatalogGridGroup<'a> {
    mgrs_tile: Option<&'a str>,
    ref_frame: Arc<Frame>,
    ref_w: u32,
    ref_h: u32,
    scenes: Vec<&'a CatalogMosaicEvalScene>,
}

fn build_catalog_grid_groups<'a>(
    scenes: &'a [CatalogMosaicEvalScene],
) -> Vec<CatalogGridGroup<'a>> {
    let mut groups: Vec<CatalogGridGroup<'a>> = Vec::new();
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
    groups
}

#[inline]
fn pixel_owned_by_catalog_group(
    groups: &[CatalogGridGroup<'_>],
    group_idx: usize,
    present_mgrs: &HashSet<&str>,
    pixel: (u32, u32),
) -> bool {
    if groups.len() <= 1 {
        return true;
    }
    let group = &groups[group_idx];
    let fx = (f64::from(pixel.0) + 0.5) / f64::from(group.ref_w.max(1));
    let fy = (f64::from(pixel.1) + 0.5) / f64::from(group.ref_h.max(1));
    let (lat, lon) = group.ref_frame.geodetic(fx, fy);
    if let Some(my_mgrs) = group.mgrs_tile
        && let Some(pt_mgrs) = wgs84_to_mgrs_tile(lat, lon)
        && present_mgrs.contains(pt_mgrs.as_str())
    {
        pt_mgrs == my_mgrs
            && !groups[..group_idx].iter().any(|earlier| {
                earlier.mgrs_tile == group.mgrs_tile
                    && earlier.ref_frame.fraction_at(lat, lon).is_some()
            })
    } else {
        !groups[..group_idx]
            .iter()
            .any(|earlier| earlier.ref_frame.fraction_at(lat, lon).is_some())
    }
}

/// Evaluate one topmost-first catalog mosaic scene stack across `polygons` with
/// exact cloud-hole fallback (`CloudFreeComposite`) and zero double-counting
/// across overlapping MGRS tile seams.
#[expect(
    clippy::too_many_arguments,
    reason = "catalog mosaic zonal scanner bundles target, scene stack, polygons, weighting, epoch indices, and progress callback"
)]
pub(super) fn scan_zonal_catalog_mosaic_stack(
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
) -> Result<(ZonalEpochInfo, Vec<PolygonEpochRow>), EpochScanError> {
    let groups = build_catalog_grid_groups(scenes);
    let present_mgrs: HashSet<&str> = groups.iter().filter_map(|g| g.mgrs_tile).collect();

    let mut accumulators = init_zonal_accumulators(polygons, epoch_index);
    let mut poly_scene_ids: Vec<Vec<String>> = vec![Vec::new(); polygons.len()];
    let mut contributing_dates: Vec<(String, String)> = Vec::new();
    let mut pixel_budget = ZonalPixelBudget::new(groups.len());

    for (group_idx, group) in groups.iter().enumerate() {
        if ctx.cancel.is_cancelled() {
            return Err(EpochScanError::Cancelled);
        }
        let group_specs: Vec<&ScalarEvalSpec> = group.scenes.iter().map(|s| &s.spec).collect();
        let group_meta = EpochScanMeta {
            epoch_index,
            date_label: fallback_date_label,
            timestamp_utc: "",
            completed_epochs,
            total_epochs,
        };
        scan_zonal_scene_stack(
            target,
            &group_specs,
            polygons,
            &mut accumulators,
            weighting,
            1.0,
            &mut pixel_budget,
            &group_meta,
            ctx,
            |_frame, _w, _h, px, py| {
                pixel_owned_by_catalog_group(&groups, group_idx, &present_mgrs, (px, py))
            },
            |poly_idx, scene_idx| {
                record_scene_provenance(
                    &group.scenes[scene_idx].provenance,
                    &mut poly_scene_ids[poly_idx],
                    &mut contributing_dates,
                );
            },
            on_progress,
        )?;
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

/// Evaluate a topmost-first stack of [`PreparedScalarEvaluator`]s at canonical
/// pixel `(px, py)`, returning `(outcome, winning_scene_index)`.
#[inline]
fn eval_stack_at_pixel(
    evaluators: &mut [PreparedScalarEvaluator],
    pixel: (u32, u32),
    scratch: &mut Vec<Option<f64>>,
) -> (EvalPixelOutcome, Option<usize>) {
    let mut masked_code: Option<Option<u32>> = None;
    for (idx, eval) in evaluators.iter_mut().enumerate() {
        match eval.eval_pixel(pixel, scratch) {
            EvalPixelOutcome::Value(v) => return (EvalPixelOutcome::Value(v), Some(idx)),
            EvalPixelOutcome::QaMasked(c) => {
                if masked_code.is_none() {
                    masked_code = Some(c);
                }
            }
            EvalPixelOutcome::Nodata | EvalPixelOutcome::Unavailable => {}
        }
    }
    if let Some(code) = masked_code {
        (EvalPixelOutcome::QaMasked(code), None)
    } else {
        (EvalPixelOutcome::Nodata, None)
    }
}

/// Evaluate a multi-MGRS / stacked-scene **pixelwise co-valid** dual-epoch
/// zonal difference (`valid(A) ∩ valid(B)`) honoring [`DiffSign`] (e.g.
/// `dNBR = Pre A − Post B` matching GPU and Float32 GeoTIFF diff semantics).
///
/// Iterates Epoch B's [`CatalogGridGroup`]s with exact MGRS seam ownership,
/// resamples covering `scenes_a` onto each group's canonical grid, and combines
/// every pixel via [`eval_temporal_delta`].
#[expect(
    clippy::too_many_arguments,
    reason = "co-valid catalog mosaic diff scanner bundles target, Epoch A/B stacks, diff sign, polygons, weighting, labels, and progress callback"
)]
pub(super) fn scan_zonal_catalog_mosaic_diff(
    target: &EvalLayerTarget<AnalyticsTargetKind>,
    scenes_a: &[CatalogMosaicEvalScene],
    scenes_b: &[CatalogMosaicEvalScene],
    diff_sign: DiffSign,
    polygons: &[AoiPolygonInfo],
    weighting: WeightMode,
    epoch_a_label: &str,
    epoch_b_label: &str,
    ctx: &DecodeContext<'_>,
    on_progress: &mut impl FnMut(AnalyticsProgress),
) -> Result<(ZonalEpochInfo, Vec<PolygonEpochRow>), String> {
    let groups_b = build_catalog_grid_groups(scenes_b);
    let present_mgrs_b: HashSet<&str> = groups_b.iter().filter_map(|g| g.mgrs_tile).collect();

    let mut accumulators = init_zonal_accumulators(polygons, 0);
    let mut poly_scenes_a: Vec<Vec<String>> = vec![Vec::new(); polygons.len()];
    let mut poly_scenes_b: Vec<Vec<String>> = vec![Vec::new(); polygons.len()];
    let mut contributing_dates_a: Vec<(String, String)> = Vec::new();
    let mut contributing_dates_b: Vec<(String, String)> = Vec::new();
    let mut pixel_budget = ZonalPixelBudget::new(groups_b.len());
    let total_groups = groups_b.len().max(1);
    let progress_label = format!("{epoch_a_label} → {epoch_b_label}");

    for (group_idx, group_b) in groups_b.iter().enumerate() {
        if ctx.cancel.is_cancelled() {
            return Err("cancelled".to_owned());
        }
        let Some(&first_scene_b) = group_b.scenes.first() else {
            continue;
        };
        let first_ref_b = first_scene_b.spec.reference_input();
        let ref_frame = Arc::clone(&first_ref_b.frame);
        let ref_w = first_ref_b.width();
        let ref_h = first_ref_b.height();

        let Some(PreparedZonalGrid { projected, plans }) = prepare_projected_zonal_grid(
            first_ref_b,
            polygons,
            &mut pixel_budget,
            ctx.cancel,
        )
        .map_err(EpochScanError::into_string)?
        else {
            continue;
        };

        // Compute the union pixel rectangle of AOI polygons on Epoch B's grid
        // so only covering Epoch A scenes are prepared and fetched.
        let mut union_x0 = u32::MAX;
        let mut union_y0 = u32::MAX;
        let mut union_x1 = 0u32;
        let mut union_y1 = 0u32;
        for proj in &projected {
            union_x0 = union_x0.min(proj.bounds.x0);
            union_y0 = union_y0.min(proj.bounds.y0);
            union_x1 = union_x1.max(proj.bounds.x1());
            union_y1 = union_y1.max(proj.bounds.y1());
        }
        let union_rect = PixelRect::from_bounds(union_x0, union_y0, union_x1, union_y1);

        let mut evaluators_b: Vec<PreparedScalarEvaluator> = group_b
            .scenes
            .iter()
            .map(|s| {
                PreparedScalarEvaluator::new(
                    s.spec.clone(),
                    Arc::clone(&ref_frame),
                    ref_w,
                    ref_h,
                    true,
                )
            })
            .collect();

        // Preserve Epoch A's topmost-first ordering while filtering to scenes
        // whose footprint overlaps Epoch B's AOI union rectangle.
        let mut covering_a: Vec<&CatalogMosaicEvalScene> = Vec::new();
        let mut evaluators_a: Vec<PreparedScalarEvaluator> = Vec::new();
        for scene_a in scenes_a {
            let ref_a = scene_a.spec.reference_input();
            let affine = ref_frame.pixel_affine_to(
                ref_w,
                ref_h,
                &ref_a.frame,
                ref_a.width(),
                ref_a.height(),
            );
            if map_ref_rect_to_band_rect(union_rect, &ref_frame, ref_w, ref_h, ref_a, affine)
                .is_some()
            {
                covering_a.push(scene_a);
                evaluators_a.push(PreparedScalarEvaluator::new(
                    scene_a.spec.clone(),
                    Arc::clone(&ref_frame),
                    ref_w,
                    ref_h,
                    false,
                ));
            }
        }

        let batch_cap = safe_remote_batch_cap_bytes(first_ref_b, target.net().as_ref());
        let max_sec_ratio = evaluators_b
            .iter()
            .chain(evaluators_a.iter())
            .map(PreparedScalarEvaluator::max_secondary_area_ratio)
            .fold(1.0_f64, f64::max);
        let total_evals = (evaluators_b.len() + evaluators_a.len()).max(1);
        let effective_cap = ((MAX_REF_BATCH_DECODED_BYTES as f64)
            / (max_sec_ratio * (total_evals as f64)))
            .max(65_536.0) as usize;
        let batches = partition_ref_batches(&plans, batch_cap, effective_cap);
        let total_chunks = plans.len().max(1);
        let mut done_chunks = 0usize;
        let mut scratch_b: Vec<Option<f64>> = Vec::with_capacity(4);
        let mut scratch_a: Vec<Option<f64>> = Vec::with_capacity(4);

        for range in batches {
            if ctx.cancel.is_cancelled() {
                return Err("cancelled".to_owned());
            }
            on_progress(AnalyticsProgress {
                completed_epochs: group_idx,
                total_epochs: total_groups,
                completed_chunks: done_chunks,
                total_chunks,
                current_label: progress_label.clone(),
            });

            let mut active_rects = Vec::new();
            for plan in &plans[range.clone()] {
                for proj in &projected {
                    if let Some(inter) = plan.rect.intersect(proj.bounds) {
                        active_rects.push(inter);
                    }
                }
            }
            if active_rects.is_empty() {
                done_chunks += range.len();
                continue;
            }

            for eval in &mut evaluators_b {
                eval.update_for_rects(&target.ctx, &active_rects, ChunkCachePolicy::ReadOnly, ctx)
                    .map_err(|e| EpochScanError::from_io_err(e, ctx.cancel).into_string())?;
            }
            for eval in &mut evaluators_a {
                eval.update_for_rects(&target.ctx, &active_rects, ChunkCachePolicy::ReadOnly, ctx)
                    .map_err(|e| EpochScanError::from_io_err(e, ctx.cancel).into_string())?;
            }

            for plan in &plans[range] {
                if ctx.cancel.is_cancelled() {
                    return Err("cancelled".to_owned());
                }
                for proj in &projected {
                    if !proj.bounds.intersects(plan.rect) {
                        continue;
                    }
                    let poly_idx = proj.polygon_index;
                    let acc = &mut accumulators[poly_idx];
                    proj.for_each_covered_pixel(plan.rect, |px, py| {
                        if !pixel_owned_by_catalog_group(
                            &groups_b,
                            group_idx,
                            &present_mgrs_b,
                            (px, py),
                        ) {
                            return;
                        }
                        let (sample_b, win_b) =
                            eval_stack_at_pixel(&mut evaluators_b, (px, py), &mut scratch_b);
                        let (sample_a, win_a) =
                            eval_stack_at_pixel(&mut evaluators_a, (px, py), &mut scratch_a);
                        match eval_temporal_delta(sample_a, sample_b, diff_sign) {
                            EvalPixelOutcome::Value(d) => {
                                let w =
                                    pixel_weight(weighting, &ref_frame, ref_w, ref_h, px, py, 1.0);
                                acc.push_valid(d, w);
                                if let Some(idx_a) = win_a {
                                    record_scene_provenance(
                                        &covering_a[idx_a].provenance,
                                        &mut poly_scenes_a[poly_idx],
                                        &mut contributing_dates_a,
                                    );
                                }
                                if let Some(idx_b) = win_b {
                                    record_scene_provenance(
                                        &group_b.scenes[idx_b].provenance,
                                        &mut poly_scenes_b[poly_idx],
                                        &mut contributing_dates_b,
                                    );
                                }
                            }
                            EvalPixelOutcome::QaMasked(_) => {
                                acc.push_qa_masked();
                            }
                            EvalPixelOutcome::Nodata | EvalPixelOutcome::Unavailable => {
                                acc.push_nodata();
                            }
                        }
                    });
                }
                done_chunks += 1;
            }
        }
    }

    let resolved_a = if contributing_dates_a.len() == 1 {
        contributing_dates_a[0].0.clone()
    } else {
        epoch_a_label.to_owned()
    };
    let (resolved_b, timestamp_utc) = if contributing_dates_b.len() == 1 {
        contributing_dates_b.remove(0)
    } else {
        (
            epoch_b_label.to_owned(),
            normalize_iso8601_utc(epoch_b_label, epoch_b_label),
        )
    };
    let date_label = format!("{resolved_a} → {resolved_b}");
    let joined_scene_ids: Vec<Option<String>> = poly_scenes_a
        .into_iter()
        .zip(poly_scenes_b)
        .map(|(ids_a, ids_b)| {
            if ids_a.is_empty() && ids_b.is_empty() {
                None
            } else {
                Some(format!("A: {} | B: {}", ids_a.join("; "), ids_b.join("; ")))
            }
        })
        .collect();
    let rows = finalize_zonal_rows(
        polygons,
        accumulators,
        0,
        &date_label,
        &timestamp_utc,
        Some(&joined_scene_ids),
    );
    Ok((
        ZonalEpochInfo {
            epoch_index: 0,
            date_label,
            timestamp_utc,
        },
        rows,
    ))
}
