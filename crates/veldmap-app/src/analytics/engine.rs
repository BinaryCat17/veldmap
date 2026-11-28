//! Off-UI-thread analytical scan engine driving zoom-invariant 1D pixel
//! time-series and multi-polygon AOI zonal statistics over local rasters,
//! Band Math recipes, remote HTTP Range COGs, and multi-temporal `Timeline`
//! layers.
//!
//! ## Safety & Memory Invariants
//! - Never holds more than one `PrefetchPin` at a time and caps each remote
//!   prefetch batch to `<= PrefetchBudget::cap_bytes() / 2`, preventing
//!   `InvalidInput` rejections and `PrefetchBudget` deadlocks with live
//!   viewport streaming.
//! - Streams unopened `Timeline` epochs sequentially using the workspace
//!   `scope_epoch` and cloned `StacItemFlightCache`, dropping each epoch's
//!   `HttpRangeSource` heads immediately after scanning without mutating
//!   `LayerStack` or thrashing the interactive 6-epoch GPU LRU.
//! - Retries HTTP `401`/`403` mid-scan range failures at most once per epoch
//!   via origin-fenced STAC refresh, and records partial-failure rows rather
//!   than discarding successful epochs.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;

use veldmap_core::geo::{Frame, GeoJsonFeatureCollection, GeoPoint};
use veldmap_core::sync::CancelToken;
use veldmap_net::{NetContext, PrefetchPin, RANGE_BLOCK_SIZE};
use veldmap_raster::{
    ChunkCachePolicy, DecodeContext, PixelRect, RegionChunk, RegionChunkPlan,
    batch_region_chunk_plans, collect_batch_byte_ranges,
};

use crate::colormap::sentinel2_scl_class_name;
use crate::layers::eval::{
    AnalyticsLayerTarget, AnalyticsTargetKind, BandInputSpec, EvalPixelOutcome, ScalarEvalSpec,
    SclMaskConfig, eval_scalar_from_samples, open_timeline_epoch_for_eval,
    refresh_and_reopen_remote_band,
};

use super::csv::normalize_iso8601_utc;
use super::polygon_raster::{
    ProjectedAoiPolygon, extract_aoi_polygons, project_aoi_polygon_to_grid,
};
use super::stats::ZonalAccumulator;
use super::types::{
    AnalyticsProgress, AoiPolygonInfo, EpochRowStatus, PixelEpochPoint, PixelSeriesResult,
    PolygonEpochRow, PolygonZonalStats, WeightMode, ZonalEpochInfo, ZonalSeriesResult,
};

/// Upper guardrail on summed clipped AOI bounding-box pixels per epoch so
/// accidental continental AOIs at 10 m GSD fail fast with an actionable notice
/// instead of stalling for minutes.
const MAX_AOI_PIXELS_PER_EPOCH: u64 = 25_000_000;

/// Soft cap on decoded `bands[0]` `f64` bytes held in RAM for a single batch
/// (`16 MiB` = 2M `f64` samples).
const MAX_REF_BATCH_DECODED_BYTES: usize = 16 * 1024 * 1024;

/// Default fallback prefetch batch cap when a source has no remote range handle.
const DEFAULT_LOCAL_BATCH_BYTES: usize = 8 * 1024 * 1024;

/// Compute the safe per-batch remote prefetch cap (`<= PrefetchBudget / 2`,
/// floored at one 64 KiB block).
fn safe_remote_batch_cap_bytes(band: &BandInputSpec, net: Option<&Arc<NetContext>>) -> usize {
    let cap = band
        .range
        .as_ref()
        .map(|r| r.prefetch_budget_cap_bytes())
        .or_else(|| net.map(|n| n.prefetch_budget_cap_bytes()))
        .unwrap_or(DEFAULT_LOCAL_BATCH_BYTES);
    (cap / 2).max(RANGE_BLOCK_SIZE)
}

/// Prefetch `plans[batch_range]` for a remote band on `NetContext`, performing
/// at most one STAC `401`/`403` refresh + reopen if `refreshed_once` is false.
fn prefetch_band_batch_with_retry(
    target: &AnalyticsLayerTarget,
    band: &mut BandInputSpec,
    plans: &[RegionChunkPlan],
    batch_range: Range<usize>,
    refreshed_once: &mut bool,
    cancel: &CancelToken,
) -> Result<Option<PrefetchPin>, String> {
    if cancel.is_cancelled() {
        return Err("cancelled".to_owned());
    }
    let Some(range_src) = band.range.as_ref() else {
        return Ok(None);
    };
    let Some(net) = target.net() else {
        return Err("network subsystem is unavailable".to_owned());
    };
    let byte_ranges = collect_batch_byte_ranges(plans, batch_range);
    if byte_ranges.is_empty() {
        return Ok(None);
    }
    // If a single oversized chunk's aligned footprint exceeds the total
    // PrefetchBudget cap, skip pinning so `read_region_chunk` streams blocks
    // safely through `RangeBlockPool` instead of failing with `InvalidInput`.
    if veldmap_raster::aligned_block_footprint_bytes(&byte_ranges, RANGE_BLOCK_SIZE)
        > range_src.prefetch_budget_cap_bytes()
    {
        return Ok(None);
    }
    let pairs: Vec<(u64, u64)> = byte_ranges.iter().map(|r| (r.offset, r.len)).collect();
    match net
        .handle()
        .block_on(range_src.prefetch_ranges_async(&pairs, cancel))
    {
        Ok(pin) => Ok(Some(pin)),
        Err(err) if err.is_cancelled() => Err("cancelled".to_owned()),
        Err(err) if matches!(err.http_status(), Some(401 | 403)) && !*refreshed_once => {
            *refreshed_once = true;
            let refreshed = refresh_and_reopen_remote_band(target, band, cancel)?;
            *band = refreshed;
            let Some(new_range) = band.range.as_ref() else {
                return Ok(None);
            };
            net.handle()
                .block_on(new_range.prefetch_ranges_async(&pairs, cancel))
                .map(Some)
                .map_err(|e| {
                    if e.is_cancelled() {
                        "cancelled".to_owned()
                    } else {
                        e.to_string()
                    }
                })
        }
        Err(err) => Err(err.to_string()),
    }
}

/// Map a pixel coordinate `(px + 0.5, py + 0.5)` from reference grid `src` to
/// secondary band `dst` using a precomputed pixel-to-pixel affine when both
/// share `Projection`, falling back to `Frame::geodetic` → `Frame::fraction_at`.
#[inline]
fn map_ref_pixel_to_band(
    px: u32,
    py: u32,
    ref_frame: &Frame,
    ref_w: u32,
    ref_h: u32,
    dst_band: &BandInputSpec,
    affine: Option<[f64; 6]>,
) -> Option<(u32, u32)> {
    let dw = dst_band.width();
    let dh = dst_band.height();
    if dw == 0 || dh == 0 {
        return None;
    }
    if let Some(m) = affine {
        let sx = f64::from(px) + 0.5;
        let sy = f64::from(py) + 0.5;
        let tx = m[0] * sx + m[1] * sy + m[2];
        let ty = m[3] * sx + m[4] * sy + m[5];
        if !(tx.is_finite() && ty.is_finite()) {
            return None;
        }
        let ix = tx.floor() as i64;
        let iy = ty.floor() as i64;
        if ix < 0 || iy < 0 || ix >= i64::from(dw) || iy >= i64::from(dh) {
            return None;
        }
        return Some((ix as u32, iy as u32));
    }
    let fx = (f64::from(px) + 0.5) / f64::from(ref_w);
    let fy = (f64::from(py) + 0.5) / f64::from(ref_h);
    let (lat, lon) = ref_frame.geodetic(fx, fy);
    dst_band.pixel_at(lat, lon)
}

/// Map a reference-grid [`PixelRect`] to a conservative covering [`PixelRect`]
/// on `dst_band` (sampling 3×3 points across the rect so rotated/curved
/// projections never clip edge pixels).
fn map_ref_rect_to_band_rect(
    rect: PixelRect,
    ref_frame: &Frame,
    ref_w: u32,
    ref_h: u32,
    dst_band: &BandInputSpec,
    affine: Option<[f64; 6]>,
) -> Option<PixelRect> {
    if rect.is_empty() || ref_w == 0 || ref_h == 0 {
        return None;
    }
    let dw = dst_band.width();
    let dh = dst_band.height();
    if dw == 0 || dh == 0 {
        return None;
    }
    let xs = [
        f64::from(rect.x0),
        0.5 * (f64::from(rect.x0) + f64::from(rect.x1())),
        f64::from(rect.x1()),
    ];
    let ys = [
        f64::from(rect.y0),
        0.5 * (f64::from(rect.y0) + f64::from(rect.y1())),
        f64::from(rect.y1()),
    ];

    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;

    for &sy in &ys {
        for &sx in &xs {
            let mapped = if let Some(m) = affine {
                let tx = m[0] * sx + m[1] * sy + m[2];
                let ty = m[3] * sx + m[4] * sy + m[5];
                (tx.is_finite() && ty.is_finite()).then_some((tx, ty))
            } else {
                let (lat, lon) = ref_frame.geodetic(sx / f64::from(ref_w), sy / f64::from(ref_h));
                dst_band
                    .frame
                    .fraction_at_unclamped(lat, lon)
                    .map(|(fx, fy)| (fx * f64::from(dw), fy * f64::from(dh)))
            };
            if let Some((tx, ty)) = mapped
                && tx.is_finite()
                && ty.is_finite()
            {
                min_x = min_x.min(tx);
                min_y = min_y.min(ty);
                max_x = max_x.max(tx);
                max_y = max_y.max(ty);
            }
        }
    }
    if !min_x.is_finite() {
        return None;
    }
    // Pad by 1 pixel on each side for rounding/curvature margin, then clamp.
    let x0 = ((min_x.floor() as i64) - 1).clamp(0, i64::from(dw)) as u32;
    let y0 = ((min_y.floor() as i64) - 1).clamp(0, i64::from(dh)) as u32;
    let x1 = ((max_x.ceil() as i64) + 1).clamp(0, i64::from(dw)) as u32;
    let y1 = ((max_y.ceil() as i64) + 1).clamp(0, i64::from(dh)) as u32;
    let out = PixelRect::from_bounds(x0, y0, x1, y1);
    (!out.is_empty()).then_some(out)
}

/// Partition `plans` respecting both remote `PrefetchBudget` (`<= cap / 2`)
/// AND decoded `f64` batch working memory (`<= MAX_REF_BATCH_DECODED_BYTES`).
fn partition_ref_batches(
    plans: &[RegionChunkPlan],
    max_prefetch_bytes: usize,
) -> Vec<Range<usize>> {
    let prefetch_batches = batch_region_chunk_plans(plans, max_prefetch_bytes, RANGE_BLOCK_SIZE);
    let mut out = Vec::with_capacity(prefetch_batches.len());
    for range in prefetch_batches {
        let mut sub_start = range.start;
        while sub_start < range.end {
            let mut decoded_bytes = 0usize;
            let mut sub_end = sub_start;
            while sub_end < range.end {
                let r = plans[sub_end].rect;
                let chunk_bytes = (r.width as usize)
                    .saturating_mul(r.height as usize)
                    .saturating_mul(8);
                if sub_end > sub_start
                    && decoded_bytes.saturating_add(chunk_bytes) > MAX_REF_BATCH_DECODED_BYTES
                {
                    break;
                }
                decoded_bytes = decoded_bytes.saturating_add(chunk_bytes);
                sub_end += 1;
            }
            out.push(sub_start..sub_end);
            sub_start = sub_end;
        }
    }
    out
}

/// Prefetch and decode all chunks in `band` covering `rect` (in `<= cap / 2`
/// sub-batches, never holding two `PrefetchPin`s at once) into a chunk lookup
/// keyed by `chunk_index` alongside a lookup grid helper.
struct DecodedBandWindow {
    chunks: Vec<RegionChunk>,
    by_origin: HashMap<(u32, u32), usize>,
}

impl DecodedBandWindow {
    fn from_chunks(chunks: Vec<RegionChunk>) -> Self {
        let mut by_origin = HashMap::with_capacity(chunks.len());
        for (i, c) in chunks.iter().enumerate() {
            by_origin.insert((c.rect.x0, c.rect.y0), i);
        }
        Self { chunks, by_origin }
    }

    fn find_chunk(&self, px: u32, py: u32) -> Option<&RegionChunk> {
        if let Some(first) = self.chunks.first() {
            // Fast path: uniform chunk dimensions match almost all GeoTIFFs.
            let cw = first.rect.width.max(1);
            let ch = first.rect.height.max(1);
            let ox = (px / cw) * cw;
            let oy = (py / ch) * ch;
            if let Some(&idx) = self.by_origin.get(&(ox, oy)) {
                let c = &self.chunks[idx];
                if px >= c.rect.x0 && px < c.rect.x1() && py >= c.rect.y0 && py < c.rect.y1() {
                    return Some(c);
                }
            }
        }
        self.chunks
            .iter()
            .find(|c| px >= c.rect.x0 && px < c.rect.x1() && py >= c.rect.y0 && py < c.rect.y1())
    }

    fn sample_f64(&self, px: u32, py: u32) -> Option<f64> {
        self.find_chunk(px, py)?.sample_f64(px, py)
    }

    fn sample_scl_class(&self, px: u32, py: u32, nodata_class_lt_32: Option<u16>) -> Option<u16> {
        let chunk = self.find_chunk(px, py)?;
        chunk.sample_u16_raw(px, py).or(nodata_class_lt_32)
    }
}

fn decode_band_rect_batched(
    target: &AnalyticsLayerTarget,
    band: &mut BandInputSpec,
    rect: PixelRect,
    cache_policy: ChunkCachePolicy,
    refreshed_once: &mut bool,
    ctx: &DecodeContext<'_>,
) -> Result<DecodedBandWindow, String> {
    let plans = band
        .source
        .plan_region_chunks(band.band, band.format, rect)
        .map_err(|e| e.to_string())?;
    if plans.is_empty() {
        return Ok(DecodedBandWindow::from_chunks(Vec::new()));
    }
    let batch_cap = safe_remote_batch_cap_bytes(band, target.net());
    let batches = batch_region_chunk_plans(&plans, batch_cap, RANGE_BLOCK_SIZE);
    let mut chunks = Vec::with_capacity(plans.len());
    for range in batches {
        let _pin = prefetch_band_batch_with_retry(
            target,
            band,
            &plans,
            range.clone(),
            refreshed_once,
            ctx.cancel,
        )?;
        for plan in &plans[range] {
            if ctx.cancel.is_cancelled() {
                return Err("cancelled".to_owned());
            }
            let chunk = band
                .source
                .read_region_chunk(band.band, band.format, plan.chunk_index, cache_policy, ctx)
                .map_err(|e| {
                    if e.is_cancelled() {
                        "cancelled".to_owned()
                    } else {
                        e.to_string()
                    }
                })?;
            chunks.push(chunk);
        }
        // `_pin` drops here before the next batch prefetches.
    }
    Ok(DecodedBandWindow::from_chunks(chunks))
}

/// Evaluate a single pixel `(lat_deg, lon_deg)` on one opened [`ScalarEvalSpec`]
/// using the chunk region reader (with remote prefetch + 1-retry `401`/`403`
/// refresh and `ChunkCachePolicy::ReadWrite`).
fn eval_pixel_on_spec(
    target: &AnalyticsLayerTarget,
    spec: &mut ScalarEvalSpec,
    lat_deg: f64,
    lon_deg: f64,
    ctx: &DecodeContext<'_>,
) -> Result<(EvalPixelOutcome, Option<u16>), String> {
    match spec {
        ScalarEvalSpec::Single { input, .. } => {
            let mut refreshed_once = false;
            let Some((px, py)) = input.pixel_at(lat_deg, lon_deg) else {
                return Ok((EvalPixelOutcome::Nodata, None));
            };
            let win = decode_band_rect_batched(
                target,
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
            let mut vals = Vec::with_capacity(bands.len());
            for band in bands.iter_mut() {
                let mut band_refreshed = false;
                if let Some((px, py)) = band.pixel_at(lat_deg, lon_deg) {
                    let win = decode_band_rect_batched(
                        target,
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
                        target,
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
                eval_pixel_on_spec(target, &mut spec, point.lat, point.lon, &ctx)?;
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
            Ok(PixelSeriesResult {
                layer_id: target.layer_id,
                layer_name: target.layer_name.clone(),
                formula_or_band: spec.formula_or_band_label(),
                unit: spec.output_units(),
                crs: spec.crs_label(),
                scl_mask_bits: spec.scl_mask_bits_if_enabled(),
                lat_deg: point.lat,
                lon_deg: point.lon,
                points: vec![pt],
            })
        }
        AnalyticsTargetKind::Timeline {
            epochs,
            band_math_style,
            band_math_formula_label,
            preferred_band_index,
        } => {
            let total = epochs.len();
            let mut points = Vec::with_capacity(total);
            let mut formula_or_band = band_math_formula_label
                .clone()
                .unwrap_or_else(|| "Band 1".to_owned());
            let mut unit: Option<String> = None;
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
                    formula_or_band = spec.formula_or_band_label();
                    unit = spec.output_units();
                    crs = spec.crs_label();
                    scl_mask_bits = spec.scl_mask_bits_if_enabled();
                }

                let eval_res = eval_pixel_on_spec(target, &mut spec, point.lat, point.lon, &ctx);
                // Drop `spec` (and any per-epoch `HttpRangeSource` heads) right away!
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

/// Evaluate all AOI polygons across one opened [`ScalarEvalSpec`] using
/// chunk-batched base-IFD reads, direct pixel-to-pixel affines when projections
/// match, and bounded-memory [`ZonalAccumulator`]s.
#[expect(
    clippy::too_many_arguments,
    reason = "internal helper threading epoch context and progress callback without extra wrapper boilerplate"
)]
fn scan_zonal_epoch(
    target: &AnalyticsLayerTarget,
    spec: &mut ScalarEvalSpec,
    polygons: &[AoiPolygonInfo],
    weighting: WeightMode,
    epoch_index: usize,
    date_label: &str,
    timestamp_utc: &str,
    completed_epochs: usize,
    total_epochs: usize,
    ctx: &DecodeContext<'_>,
    on_progress: &mut impl FnMut(AnalyticsProgress),
) -> Result<Vec<PolygonEpochRow>, String> {
    let ref_band = spec.reference_input();
    let ref_frame = Arc::clone(&ref_band.frame);
    let ref_w = ref_band.width();
    let ref_h = ref_band.height();

    // Project all AOI polygons into `bands[0]` pixel space once for this epoch.
    let mut projected: Vec<ProjectedAoiPolygon> = Vec::new();
    let mut union_x0 = u32::MAX;
    let mut union_y0 = u32::MAX;
    let mut union_x1 = 0u32;
    let mut union_y1 = 0u32;
    let mut bbox_px_sum = 0u64;

    for poly in polygons {
        if let Some(p) = project_aoi_polygon_to_grid(poly, &ref_frame, ref_w, ref_h) {
            let area_px = u64::from(p.bounds.width).saturating_mul(u64::from(p.bounds.height));
            bbox_px_sum = bbox_px_sum.saturating_add(area_px);
            union_x0 = union_x0.min(p.bounds.x0);
            union_y0 = union_y0.min(p.bounds.y0);
            union_x1 = union_x1.max(p.bounds.x1());
            union_y1 = union_y1.max(p.bounds.y1());
            projected.push(p);
        }
    }

    let mut accumulators: Vec<ZonalAccumulator> = polygons
        .iter()
        .map(|p| {
            let seed = ((epoch_index as u64).wrapping_add(1) << 32) ^ (p.polygon_index as u64 + 1);
            ZonalAccumulator::new(p.area_m2, seed)
        })
        .collect();

    if projected.is_empty() {
        return Ok(finalize_zonal_rows(
            polygons,
            accumulators,
            epoch_index,
            date_label,
            timestamp_utc,
        ));
    }

    if bbox_px_sum > MAX_AOI_PIXELS_PER_EPOCH {
        return Err(format!(
            "AOI bounding boxes cover {:.1}M pixels on this raster (exceeding the {:.0}M-pixel safety guardrail); narrow the AOI or select fewer parcels",
            (bbox_px_sum as f64) / 1e6,
            (MAX_AOI_PIXELS_PER_EPOCH as f64) / 1e6,
        ));
    }

    let union_rect = PixelRect::from_bounds(union_x0, union_y0, union_x1, union_y1);

    match spec {
        ScalarEvalSpec::Single { input, .. } => {
            let mut refreshed_once = false;
            let all_plans = input
                .source
                .plan_region_chunks(input.band, input.format, union_rect)
                .map_err(|e| e.to_string())?;
            let plans: Vec<RegionChunkPlan> = all_plans
                .into_iter()
                .filter(|plan| {
                    projected
                        .iter()
                        .any(|p| rects_intersect(p.bounds, plan.rect))
                })
                .collect();
            let total_chunks = plans.len().max(1);
            let batch_cap = safe_remote_batch_cap_bytes(input, target.net());
            let batches = partition_ref_batches(&plans, batch_cap);
            let mut done_chunks = 0usize;

            for range in batches {
                on_progress(AnalyticsProgress {
                    completed_epochs,
                    total_epochs,
                    completed_chunks: done_chunks,
                    total_chunks,
                    current_label: date_label.to_owned(),
                });
                let _pin = prefetch_band_batch_with_retry(
                    target,
                    input,
                    &plans,
                    range.clone(),
                    &mut refreshed_once,
                    ctx.cancel,
                )?;
                let mut batch_chunks = Vec::with_capacity(range.len());
                for plan in &plans[range] {
                    if ctx.cancel.is_cancelled() {
                        return Err("cancelled".to_owned());
                    }
                    let chunk = input
                        .source
                        .read_region_chunk(
                            input.band,
                            input.format,
                            plan.chunk_index,
                            ChunkCachePolicy::ReadOnly,
                            ctx,
                        )
                        .map_err(|e| {
                            if e.is_cancelled() {
                                "cancelled".to_owned()
                            } else {
                                e.to_string()
                            }
                        })?;
                    batch_chunks.push(chunk);
                    done_chunks += 1;
                }
                drop(_pin);

                for chunk in &batch_chunks {
                    for proj in &projected {
                        if !rects_intersect(proj.bounds, chunk.rect) {
                            continue;
                        }
                        let acc = &mut accumulators[proj.polygon_index];
                        proj.for_each_covered_pixel(chunk.rect, |px, py| {
                            match chunk.sample_f64(px, py) {
                                Some(v) => {
                                    let w =
                                        pixel_weight(weighting, &ref_frame, ref_w, ref_h, px, py);
                                    acc.push_valid(v, w);
                                }
                                None => acc.push_nodata(),
                            }
                        });
                    }
                }
            }
        }
        ScalarEvalSpec::BandMath {
            formula,
            bands,
            scl,
            scl_mask,
            ..
        } => {
            let (first_slice, rest_bands) = bands
                .split_first_mut()
                .ok_or_else(|| "Band Math spec missing reference band".to_owned())?;
            let mut ref_refreshed = false;
            let mut sec_refreshed = vec![false; rest_bands.len()];
            let mut scl_refreshed = false;
            let all_plans = first_slice
                .source
                .plan_region_chunks(first_slice.band, first_slice.format, union_rect)
                .map_err(|e| e.to_string())?;
            let plans: Vec<RegionChunkPlan> = all_plans
                .into_iter()
                .filter(|plan| {
                    projected
                        .iter()
                        .any(|p| rects_intersect(p.bounds, plan.rect))
                })
                .collect();
            let total_chunks = plans.len().max(1);
            let batch_cap = safe_remote_batch_cap_bytes(first_slice, target.net());
            let batches = partition_ref_batches(&plans, batch_cap);

            // Compose direct pixel-to-pixel affines once when secondary bands /
            // SCL share `bands[0]`'s projected CRS (zero per-pixel trig).
            let sec_affines: Vec<Option<[f64; 6]>> = rest_bands
                .iter()
                .map(|b| ref_frame.pixel_affine_to(ref_w, ref_h, &b.frame, b.width(), b.height()))
                .collect();
            let scl_affine: Option<[f64; 6]> = scl.as_ref().and_then(|s| {
                ref_frame.pixel_affine_to(ref_w, ref_h, &s.frame, s.width(), s.height())
            });

            let mut done_chunks = 0usize;
            for range in batches {
                on_progress(AnalyticsProgress {
                    completed_epochs,
                    total_epochs,
                    completed_chunks: done_chunks,
                    total_chunks,
                    current_label: date_label.to_owned(),
                });

                // 1. Prefetch + decode `bands[0]` chunks for this batch, then drop pin.
                let _pin = prefetch_band_batch_with_retry(
                    target,
                    first_slice,
                    &plans,
                    range.clone(),
                    &mut ref_refreshed,
                    ctx.cancel,
                )?;
                let mut ref_chunks = Vec::with_capacity(range.len());
                let mut bx0 = u32::MAX;
                let mut by0 = u32::MAX;
                let mut bx1 = 0u32;
                let mut by1 = 0u32;
                for plan in &plans[range] {
                    if ctx.cancel.is_cancelled() {
                        return Err("cancelled".to_owned());
                    }
                    let chunk = first_slice
                        .source
                        .read_region_chunk(
                            first_slice.band,
                            first_slice.format,
                            plan.chunk_index,
                            ChunkCachePolicy::ReadOnly,
                            ctx,
                        )
                        .map_err(|e| {
                            if e.is_cancelled() {
                                "cancelled".to_owned()
                            } else {
                                e.to_string()
                            }
                        })?;
                    bx0 = bx0.min(chunk.rect.x0);
                    by0 = by0.min(chunk.rect.y0);
                    bx1 = bx1.max(chunk.rect.x1());
                    by1 = by1.max(chunk.rect.y1());
                    ref_chunks.push(chunk);
                    done_chunks += 1;
                }
                drop(_pin);

                let batch_rect = PixelRect::from_bounds(bx0, by0, bx1, by1);

                // 2. Decode matching secondary band windows sequentially (each
                //    prefetch pin dropped before the next band begins).
                let mut sec_windows: Vec<Option<DecodedBandWindow>> =
                    Vec::with_capacity(rest_bands.len());
                for (i, band) in rest_bands.iter_mut().enumerate() {
                    if let Some(mapped_rect) = map_ref_rect_to_band_rect(
                        batch_rect,
                        &ref_frame,
                        ref_w,
                        ref_h,
                        band,
                        sec_affines[i],
                    ) {
                        let win = decode_band_rect_batched(
                            target,
                            band,
                            mapped_rect,
                            ChunkCachePolicy::ReadOnly,
                            &mut sec_refreshed[i],
                            ctx,
                        )?;
                        sec_windows.push(Some(win));
                    } else {
                        sec_windows.push(None);
                    }
                }

                // 3. Decode matching `SCL` window only when `SCL` masking is active.
                let scl_window = if scl_mask.enabled
                    && let Some(scl_band) = scl.as_mut()
                    && let Some(mapped_rect) = map_ref_rect_to_band_rect(
                        batch_rect, &ref_frame, ref_w, ref_h, scl_band, scl_affine,
                    ) {
                    Some(decode_band_rect_batched(
                        target,
                        scl_band,
                        mapped_rect,
                        ChunkCachePolicy::ReadOnly,
                        &mut scl_refreshed,
                        ctx,
                    )?)
                } else {
                    None
                };

                // 4. Evaluate covered pixels across intersecting polygons.
                let mut band_vals: Vec<Option<f64>> = vec![None; 1 + rest_bands.len()];
                for chunk in &ref_chunks {
                    for proj in &projected {
                        if !rects_intersect(proj.bounds, chunk.rect) {
                            continue;
                        }
                        let acc = &mut accumulators[proj.polygon_index];
                        proj.for_each_covered_pixel(chunk.rect, |px, py| {
                            let scl_class = match (&scl_window, scl.as_ref()) {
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
                                Some(*formula),
                                &band_vals,
                                false,
                                scl_class,
                                false,
                                *scl_mask,
                            ) {
                                EvalPixelOutcome::Value(v) => {
                                    let w =
                                        pixel_weight(weighting, &ref_frame, ref_w, ref_h, px, py);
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
        }
    }

    Ok(finalize_zonal_rows(
        polygons,
        accumulators,
        epoch_index,
        date_label,
        timestamp_utc,
    ))
}

#[inline]
fn rects_intersect(a: PixelRect, b: PixelRect) -> bool {
    a.x0 < b.x1() && b.x0 < a.x1() && a.y0 < b.y1() && b.y0 < a.y1()
}

#[inline]
fn pixel_weight(
    weighting: WeightMode,
    frame: &Frame,
    width: u32,
    height: u32,
    px: u32,
    py: u32,
) -> f64 {
    match weighting {
        WeightMode::Unweighted => 1.0,
        WeightMode::CosLat => {
            let fx = (f64::from(px) + 0.5) / f64::from(width.max(1));
            let fy = (f64::from(py) + 0.5) / f64::from(height.max(1));
            let (lat_deg, _) = frame.geodetic(fx, fy);
            if lat_deg.is_finite() {
                lat_deg.to_radians().cos().max(0.0)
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
                0,
                "Current",
                "",
                0,
                1,
                &ctx,
                &mut on_progress,
            )?;
            Ok(ZonalSeriesResult {
                layer_id: target.layer_id,
                layer_name: target.layer_name.clone(),
                aoi_name: aoi_name.to_owned(),
                formula_or_band: spec.formula_or_band_label(),
                unit: spec.output_units(),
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
        AnalyticsTargetKind::Timeline {
            epochs,
            band_math_style,
            band_math_formula_label,
            preferred_band_index,
        } => {
            let total = epochs.len();
            let mut epoch_infos = Vec::with_capacity(total);
            let mut all_rows = Vec::with_capacity(total.saturating_mul(polygons.len()));
            let mut formula_or_band = band_math_formula_label
                .clone()
                .unwrap_or_else(|| "Band 1".to_owned());
            let mut unit: Option<String> = None;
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
                    formula_or_band = spec.formula_or_band_label();
                    unit = spec.output_units();
                    crs = spec.crs_label();
                    scl_mask_bits = spec.scl_mask_bits_if_enabled();
                }

                let scan_res = scan_zonal_epoch(
                    target,
                    &mut spec,
                    &polygons,
                    weighting,
                    ep.epoch_idx,
                    &ep.date_label,
                    &timestamp_utc,
                    done_idx,
                    total,
                    &ctx,
                    &mut on_progress,
                );
                // Immediately release per-epoch `HttpRangeSource` heads & file handles.
                drop(spec);

                match scan_res {
                    Ok(rows) => all_rows.extend(rows),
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
