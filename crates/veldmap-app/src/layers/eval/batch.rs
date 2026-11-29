//! Shared batched chunk-window prefetching, STAC `401`/`403` single-retry
//! reopen, and cross-band/cross-CRS pixel mapping helpers shared across
//! `crate::analytics` and `crate::export` so both consumers stay strictly
//! decoupled and reuse identical memory/prefetch safety invariants.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;

use veldmap_core::geo::Frame;
use veldmap_core::sync::CancelToken;
use veldmap_net::NetContext;
use veldmap_raster::{
    ChunkCachePolicy, DecodeContext, PixelRect, RegionChunk, RegionChunkPlan,
    batch_region_chunk_plans, collect_batch_prefetch_plan,
};

use super::super::prefetch::{RemotePin, RemotePrefetcher};
use super::{BandInputSpec, EvalRuntimeCtx, refresh_and_reopen_remote_band_ctx};

/// Soft cap on decoded `bands[0]` `f64` bytes held in RAM for a single batch
/// (`16 MiB` = 2M `f64` samples).
pub(crate) const MAX_REF_BATCH_DECODED_BYTES: usize = 16 * 1024 * 1024;

/// Default fallback prefetch batch cap when a source has no remote prefetcher.
pub(crate) const DEFAULT_LOCAL_BATCH_BYTES: usize = 8 * 1024 * 1024;

/// Compute the safe per-batch remote prefetch cap (`<= PrefetchBudget / 2`,
/// floored at one block alignment unit).
pub(crate) fn safe_remote_batch_cap_bytes(
    band: &BandInputSpec,
    net: Option<&Arc<NetContext>>,
) -> usize {
    let cap = band
        .prefetcher
        .as_ref()
        .map(RemotePrefetcher::budget_cap_bytes)
        .or_else(|| net.map(|n| n.prefetch_budget_cap_bytes()))
        .unwrap_or(DEFAULT_LOCAL_BATCH_BYTES);
    (cap / 2).max(RemotePrefetcher::block_alignment_bytes())
}

/// Prefetch `plans[batch_range]` for a remote band on `NetContext`, performing
/// at most one STAC `401`/`403` refresh + reopen if `refreshed_once` is false.
pub(crate) fn prefetch_band_batch_with_retry(
    eval_ctx: &EvalRuntimeCtx,
    band: &mut BandInputSpec,
    plans: &[RegionChunkPlan],
    batch_range: Range<usize>,
    refreshed_once: &mut bool,
    cancel: &CancelToken,
) -> Result<Option<RemotePin>, String> {
    if cancel.is_cancelled() {
        return Err("cancelled".to_owned());
    }
    let Some(prefetcher) = band.prefetcher.as_ref() else {
        return Ok(None);
    };
    let Some(net) = eval_ctx.net() else {
        return Err("Offline Mode is enabled".to_owned());
    };
    let plan = collect_batch_prefetch_plan(plans, batch_range);
    if plan.is_empty() {
        return Ok(None);
    }
    // If a single oversized chunk's aligned footprint exceeds the total
    // PrefetchBudget cap, skip pinning so `read_region_chunk` streams blocks
    // safely through `RangeBlockPool` instead of failing with `InvalidInput`.
    let cap = prefetcher.budget_cap_bytes();
    match prefetcher.prefetch_blocking(&net, plan.clone(), 0, Some(cap), cancel) {
        Ok(pin) => Ok(pin),
        Err(err) if err.is_cancelled() => Err("cancelled".to_owned()),
        Err(err)
            if matches!(err.http_status(), Some(401 | 403))
                && !*refreshed_once
                && band.refresh_remote.is_some() =>
        {
            *refreshed_once = true;
            let refreshed = refresh_and_reopen_remote_band_ctx(eval_ctx, band, cancel)?;
            *band = refreshed;
            let Some(new_prefetcher) = band.prefetcher.as_ref() else {
                return Ok(None);
            };
            let new_cap = new_prefetcher.budget_cap_bytes();
            new_prefetcher
                .prefetch_blocking(&net, plan, 0, Some(new_cap), cancel)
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

/// Read a single region chunk, performing at most one STAC `401`/`403` refresh
/// and reopen if `refreshed_once` is false (covering the oversized-chunk
/// fallback where `prefetch_band_batch_with_retry` skips pinning).
pub(crate) fn read_region_chunk_with_retry(
    eval_ctx: &EvalRuntimeCtx,
    band: &mut BandInputSpec,
    chunk_index: u32,
    cache_policy: ChunkCachePolicy,
    refreshed_once: &mut bool,
    ctx: &DecodeContext<'_>,
) -> Result<RegionChunk, String> {
    if ctx.cancel.is_cancelled() {
        return Err("cancelled".to_owned());
    }
    let band_ctx = DecodeContext {
        nodata_override: band.nodata_override,
        ..*ctx
    };
    match band
        .source
        .read_region_chunk(band.spec, chunk_index, cache_policy, &band_ctx)
    {
        Ok(chunk) => Ok(chunk),
        Err(err) if err.is_cancelled() => Err("cancelled".to_owned()),
        Err(err)
            if matches!(err.http_status(), Some(401 | 403))
                && !*refreshed_once
                && band.refresh_remote.is_some() =>
        {
            *refreshed_once = true;
            let refreshed = refresh_and_reopen_remote_band_ctx(eval_ctx, band, ctx.cancel)?;
            *band = refreshed;
            let retry_ctx = DecodeContext {
                nodata_override: band.nodata_override,
                ..*ctx
            };
            band.source
                .read_region_chunk(band.spec, chunk_index, cache_policy, &retry_ctx)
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

/// Map a pixel coordinate `(px + 0.5, py + 0.5)` from reference grid `ref_frame`
/// to secondary band `dst_band` using a precomputed pixel-to-pixel affine when
/// both share `Projection`, falling back to `Frame::geodetic` → `Frame::fraction_at`.
#[inline]
pub(crate) fn map_ref_pixel_to_band(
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
pub(crate) fn map_ref_rect_to_band_rect(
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
/// AND decoded `f64` batch working memory (`<= max_decoded_bytes`).
pub(crate) fn partition_ref_batches(
    plans: &[RegionChunkPlan],
    max_prefetch_bytes: usize,
    max_decoded_bytes: usize,
) -> Vec<Range<usize>> {
    let prefetch_batches = batch_region_chunk_plans(
        plans,
        max_prefetch_bytes,
        RemotePrefetcher::block_alignment_bytes(),
    );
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
                    && decoded_bytes.saturating_add(chunk_bytes) > max_decoded_bytes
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

/// Decoded chunk window keyed by chunk origin with O(1) pitch indexing.
pub(crate) struct DecodedBandWindow {
    chunks: Vec<RegionChunk>,
    by_origin: HashMap<(u32, u32), usize>,
    origin_x: u32,
    origin_y: u32,
    pitch_x: u32,
    pitch_y: u32,
}

impl DecodedBandWindow {
    pub(crate) fn from_chunks(chunks: Vec<RegionChunk>) -> Self {
        let mut by_origin = HashMap::with_capacity(chunks.len());
        let mut origin_x = u32::MAX;
        let mut origin_y = u32::MAX;
        let mut pitch_x = 1u32;
        let mut pitch_y = 1u32;
        for (i, c) in chunks.iter().enumerate() {
            by_origin.insert((c.rect.x0, c.rect.y0), i);
            origin_x = origin_x.min(c.rect.x0);
            origin_y = origin_y.min(c.rect.y0);
            pitch_x = pitch_x.max(c.rect.width);
            pitch_y = pitch_y.max(c.rect.height);
        }
        if chunks.is_empty() {
            origin_x = 0;
            origin_y = 0;
        }
        Self {
            chunks,
            by_origin,
            origin_x,
            origin_y,
            pitch_x,
            pitch_y,
        }
    }

    pub(crate) fn find_chunk(&self, px: u32, py: u32) -> Option<&RegionChunk> {
        if self.chunks.is_empty() {
            return None;
        }
        if let (Some(dx), Some(dy)) = (px.checked_sub(self.origin_x), py.checked_sub(self.origin_y))
        {
            let ox = self
                .origin_x
                .saturating_add((dx / self.pitch_x) * self.pitch_x);
            let oy = self
                .origin_y
                .saturating_add((dy / self.pitch_y) * self.pitch_y);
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

    pub(crate) fn sample_f64(&self, px: u32, py: u32) -> Option<f64> {
        self.find_chunk(px, py)?.sample_f64(px, py)
    }

    pub(crate) fn sample_scl_class(
        &self,
        px: u32,
        py: u32,
        nodata_class_lt_32: Option<u16>,
    ) -> Option<u16> {
        let chunk = self.find_chunk(px, py)?;
        chunk.sample_u16_raw(px, py).or(nodata_class_lt_32)
    }
}

/// Prefetch and decode all chunks in `band` covering `rects` (in `<= cap / 2`
/// sub-batches, never holding two `RemotePin`s at once).
pub(crate) fn decode_band_rects_batched(
    eval_ctx: &EvalRuntimeCtx,
    band: &mut BandInputSpec,
    rects: &[PixelRect],
    cache_policy: ChunkCachePolicy,
    refreshed_once: &mut bool,
    ctx: &DecodeContext<'_>,
) -> Result<DecodedBandWindow, String> {
    let mut seen_chunks = HashSet::new();
    let mut plans = Vec::new();
    for &rect in rects {
        if rect.is_empty() {
            continue;
        }
        let rect_plans = band
            .source
            .plan_region_chunks(band.spec, rect)
            .map_err(|e| e.to_string())?;
        for plan in rect_plans {
            if seen_chunks.insert(plan.chunk_index) {
                plans.push(plan);
            }
        }
    }
    if plans.is_empty() {
        return Ok(DecodedBandWindow::from_chunks(Vec::new()));
    }
    plans.sort_unstable_by_key(|p| p.chunk_index);

    let batch_cap = safe_remote_batch_cap_bytes(band, eval_ctx.net().as_ref());
    let batches =
        batch_region_chunk_plans(&plans, batch_cap, RemotePrefetcher::block_alignment_bytes());
    let mut chunks = Vec::with_capacity(plans.len());
    for range in batches {
        let _pin = prefetch_band_batch_with_retry(
            eval_ctx,
            band,
            &plans,
            range.clone(),
            refreshed_once,
            ctx.cancel,
        )?;
        for plan in &plans[range] {
            let chunk = read_region_chunk_with_retry(
                eval_ctx,
                band,
                plan.chunk_index,
                cache_policy,
                refreshed_once,
                ctx,
            )?;
            chunks.push(chunk);
        }
        // `_pin` drops here before the next batch prefetches.
    }
    Ok(DecodedBandWindow::from_chunks(chunks))
}

/// Prefetch and decode all chunks in `band` covering a single `rect`.
pub(crate) fn decode_band_rect_batched(
    eval_ctx: &EvalRuntimeCtx,
    band: &mut BandInputSpec,
    rect: PixelRect,
    cache_policy: ChunkCachePolicy,
    refreshed_once: &mut bool,
    ctx: &DecodeContext<'_>,
) -> Result<DecodedBandWindow, String> {
    decode_band_rects_batched(
        eval_ctx,
        band,
        std::slice::from_ref(&rect),
        cache_policy,
        refreshed_once,
        ctx,
    )
}

/// Reusable per-band sliding chunk cache for sequential strip exports.
///
/// On each strip or horizontal column slice, plans the needed `chunk_index`es,
/// retains only chunks still required for the current slice (safe across
/// north-up, south-up, rotated, mixed-GSD, cross-CRS Epoch A, and stripped
/// inputs), decodes only missing chunks in `<= cap / 2` remote prefetch
/// batches, and maintains O(1) pitch-indexed pixel lookup.
pub(crate) struct SlidingBandCache {
    chunks: HashMap<u32, RegionChunk>,
    by_origin: HashMap<(u32, u32), u32>,
    origin_x: u32,
    origin_y: u32,
    pitch_x: u32,
    pitch_y: u32,
}

impl SlidingBandCache {
    pub(crate) fn new() -> Self {
        Self {
            chunks: HashMap::new(),
            by_origin: HashMap::new(),
            origin_x: 0,
            origin_y: 0,
            pitch_x: 1,
            pitch_y: 1,
        }
    }

    pub(crate) fn clear(&mut self) {
        self.chunks.clear();
        self.by_origin.clear();
        self.origin_x = 0;
        self.origin_y = 0;
        self.pitch_x = 1;
        self.pitch_y = 1;
    }

    pub(crate) fn update_for_rect(
        &mut self,
        eval_ctx: &EvalRuntimeCtx,
        band: &mut BandInputSpec,
        rect: PixelRect,
        cache_policy: ChunkCachePolicy,
        refreshed_once: &mut bool,
        ctx: &DecodeContext<'_>,
    ) -> Result<(), String> {
        self.update_for_rect_inner(
            eval_ctx,
            band,
            rect,
            None,
            cache_policy,
            refreshed_once,
            ctx,
        )
    }

    /// Variant of [`Self::update_for_rect`] for row-major sliding-window scans
    /// (such as multi-chunk zonal `Slope (°)` halos) that retains additional
    /// already-decoded chunks at or below `(keep_x0, keep_y0)` up to
    /// `max_bytes` (after subtracting all chunks required for `rect`), avoiding
    /// redundant re-decodes across adjacent chunk rows/columns while keeping
    /// decoded memory strictly bounded.
    #[expect(
        clippy::too_many_arguments,
        reason = "internal sliding chunk cache update helper"
    )]
    pub(crate) fn update_for_rect_with_retain_budget(
        &mut self,
        eval_ctx: &EvalRuntimeCtx,
        band: &mut BandInputSpec,
        rect: PixelRect,
        keep_x0: u32,
        keep_y0: u32,
        max_bytes: usize,
        cache_policy: ChunkCachePolicy,
        refreshed_once: &mut bool,
        ctx: &DecodeContext<'_>,
    ) -> Result<(), String> {
        self.update_for_rect_inner(
            eval_ctx,
            band,
            rect,
            Some((keep_x0, keep_y0, max_bytes)),
            cache_policy,
            refreshed_once,
            ctx,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal sliding chunk cache update helper"
    )]
    fn update_for_rect_inner(
        &mut self,
        eval_ctx: &EvalRuntimeCtx,
        band: &mut BandInputSpec,
        rect: PixelRect,
        retain_budget: Option<(u32, u32, usize)>,
        cache_policy: ChunkCachePolicy,
        refreshed_once: &mut bool,
        ctx: &DecodeContext<'_>,
    ) -> Result<(), String> {
        if rect.is_empty() {
            self.clear();
            return Ok(());
        }
        let plans = band
            .source
            .plan_region_chunks(band.spec, rect)
            .map_err(|e| e.to_string())?;
        if plans.is_empty() {
            self.clear();
            return Ok(());
        }
        let needed: HashSet<u32> = plans.iter().map(|p| p.chunk_index).collect();
        let prev_len = self.chunks.len();
        if let Some((keep_x0, keep_y0, max_bytes)) = retain_budget {
            let chunk_f64_bytes = |r: PixelRect| -> usize {
                (r.width as usize)
                    .saturating_mul(r.height as usize)
                    .saturating_mul(8)
            };
            let needed_bytes: usize = plans
                .iter()
                .map(|p| chunk_f64_bytes(p.rect))
                .fold(0usize, usize::saturating_add);
            let extra_budget = max_bytes.saturating_sub(needed_bytes);
            let mut keep_ids = needed.clone();
            if extra_budget > 0 {
                // Sort eligible extra chunks deterministically by `(y0, x0)` so
                // upcoming chunks in the current and next chunk rows stay warm
                // while strictly dead above-left chunks drop immediately.
                let mut extras: Vec<(u32, u32, u32, usize)> = self
                    .chunks
                    .iter()
                    .filter(|(idx, c)| {
                        let dead_above_left =
                            c.rect.y1() <= keep_y0.saturating_add(1) && c.rect.x1() <= keep_x0;
                        !needed.contains(idx) && !dead_above_left && c.rect.y1() > keep_y0
                    })
                    .map(|(&idx, c)| (c.rect.y0, c.rect.x0, idx, chunk_f64_bytes(c.rect)))
                    .collect();
                extras.sort_unstable();
                let mut used_extra = 0usize;
                for (_, _, idx, bytes) in extras {
                    if used_extra.saturating_add(bytes) <= extra_budget {
                        keep_ids.insert(idx);
                        used_extra = used_extra.saturating_add(bytes);
                    }
                }
            }
            self.chunks.retain(|idx, _| keep_ids.contains(idx));
        } else {
            self.chunks.retain(|idx, _| needed.contains(idx));
        }
        let mut changed = self.chunks.len() != prev_len;

        let mut missing: Vec<RegionChunkPlan> = plans
            .into_iter()
            .filter(|p| !self.chunks.contains_key(&p.chunk_index))
            .collect();
        if !missing.is_empty() {
            missing.sort_unstable_by_key(|p| p.chunk_index);
            let batch_cap = safe_remote_batch_cap_bytes(band, eval_ctx.net().as_ref());
            let batches = batch_region_chunk_plans(
                &missing,
                batch_cap,
                RemotePrefetcher::block_alignment_bytes(),
            );
            for range in batches {
                let _pin = prefetch_band_batch_with_retry(
                    eval_ctx,
                    band,
                    &missing,
                    range.clone(),
                    refreshed_once,
                    ctx.cancel,
                )?;
                for plan in &missing[range] {
                    let chunk = read_region_chunk_with_retry(
                        eval_ctx,
                        band,
                        plan.chunk_index,
                        cache_policy,
                        refreshed_once,
                        ctx,
                    )?;
                    self.chunks.insert(plan.chunk_index, chunk);
                }
            }
            changed = true;
        }

        if changed {
            self.rebuild_index();
        }
        Ok(())
    }

    fn rebuild_index(&mut self) {
        self.by_origin.clear();
        if self.chunks.is_empty() {
            self.origin_x = 0;
            self.origin_y = 0;
            self.pitch_x = 1;
            self.pitch_y = 1;
            return;
        }
        let mut origin_x = u32::MAX;
        let mut origin_y = u32::MAX;
        let mut pitch_x = 1u32;
        let mut pitch_y = 1u32;
        for (&idx, c) in &self.chunks {
            self.by_origin.insert((c.rect.x0, c.rect.y0), idx);
            origin_x = origin_x.min(c.rect.x0);
            origin_y = origin_y.min(c.rect.y0);
            pitch_x = pitch_x.max(c.rect.width);
            pitch_y = pitch_y.max(c.rect.height);
        }
        self.origin_x = origin_x;
        self.origin_y = origin_y;
        self.pitch_x = pitch_x;
        self.pitch_y = pitch_y;
    }

    fn find_chunk(&self, px: u32, py: u32) -> Option<&RegionChunk> {
        if self.chunks.is_empty() {
            return None;
        }
        if let (Some(dx), Some(dy)) = (px.checked_sub(self.origin_x), py.checked_sub(self.origin_y))
        {
            let ox = self
                .origin_x
                .saturating_add((dx / self.pitch_x) * self.pitch_x);
            let oy = self
                .origin_y
                .saturating_add((dy / self.pitch_y) * self.pitch_y);
            if let Some(&idx) = self.by_origin.get(&(ox, oy))
                && let Some(c) = self.chunks.get(&idx)
                && px >= c.rect.x0
                && px < c.rect.x1()
                && py >= c.rect.y0
                && py < c.rect.y1()
            {
                return Some(c);
            }
        }
        self.chunks
            .values()
            .find(|c| px >= c.rect.x0 && px < c.rect.x1() && py >= c.rect.y0 && py < c.rect.y1())
    }

    pub(crate) fn sample_f64(&self, px: u32, py: u32) -> Option<f64> {
        self.find_chunk(px, py)?.sample_f64(px, py)
    }

    pub(crate) fn sample_scl_class(
        &self,
        px: u32,
        py: u32,
        nodata_class_lt_32: Option<u16>,
    ) -> Option<u16> {
        let chunk = self.find_chunk(px, py)?;
        chunk.sample_u16_raw(px, py).or(nodata_class_lt_32)
    }
}
