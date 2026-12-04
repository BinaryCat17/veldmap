//! Shared batched chunk-window prefetching, STAC `401`/`403` single-retry
//! reopen, and cross-band/cross-CRS pixel mapping helpers shared across
//! `crate::analytics` and `crate::export` so both consumers stay strictly
//! decoupled and reuse identical memory/prefetch safety invariants.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;

use veldmap_core::geo::Frame;
use veldmap_core::io::IoError;
use veldmap_core::sync::CancelToken;
use veldmap_core::tile::{DecodedTile, NodataOverride, PixelFormat, TileStreamSpec};
use veldmap_net::NetContext;
use veldmap_raster::{
    ChunkCachePolicy, DecodeContext, PixelRect, PrefetchPlan, RasterError, RasterSource,
    RegionChunk, RegionChunkPlan, batch_region_chunk_plans, collect_batch_prefetch_plan,
};

use super::super::RemoteCogSourceSpec;
use super::super::opener::validate_refreshed_source_matches;
use super::super::prefetch::{RemotePin, RemotePrefetcher};
use super::{BandInputSpec, EvalRuntimeCtx, refresh_remote_cog_blocking};

/// Soft cap on decoded `bands[0]` `f64` bytes held in RAM for a single batch
/// (`16 MiB` = 2M `f64` samples).
pub(crate) const MAX_REF_BATCH_DECODED_BYTES: usize = 16 * 1024 * 1024;

/// Default fallback prefetch batch cap when a source has no remote prefetcher.
pub(crate) const DEFAULT_LOCAL_BATCH_BYTES: usize = 8 * 1024 * 1024;

/// Owned, `Send + Sync + 'static` sync worker handle for a single raster band
/// bundling its backing [`RasterSource`], active [`TileStreamSpec`],
/// decode-time [`NodataOverride`], optional [`RemotePrefetcher`], optional
/// STAC `401`/`403` refresh spec, and single-retry latch (`refreshed_once`).
///
/// Embedded directly in both [`BandInputSpec`] (analytics & Float32 GeoTIFF
/// export) and `ProbeBandInput` (hover & Click-to-Inspect) so prefetching,
/// chunk/tile reads, and 1-retry STAC URL refreshes share one canonical path.
#[derive(Clone)]
pub(crate) struct ManagedBandSource {
    pub(crate) source: Arc<dyn RasterSource>,
    pub(crate) spec: TileStreamSpec,
    pub(crate) nodata_override: NodataOverride,
    pub(crate) prefetcher: Option<RemotePrefetcher>,
    pub(crate) refresh_remote: Option<RemoteCogSourceSpec>,
    pub(crate) refreshed_once: bool,
}

impl ManagedBandSource {
    pub(crate) fn new(
        source: Arc<dyn RasterSource>,
        spec: TileStreamSpec,
        nodata_override: NodataOverride,
        prefetcher: Option<RemotePrefetcher>,
        refresh_remote: Option<RemoteCogSourceSpec>,
    ) -> Self {
        Self {
            source,
            spec,
            nodata_override,
            prefetcher,
            refresh_remote,
            refreshed_once: false,
        }
    }

    pub(crate) fn width(&self) -> u32 {
        self.source.description().width
    }

    pub(crate) fn height(&self) -> u32 {
        self.source.description().height
    }

    pub(crate) fn is_remote(&self) -> bool {
        self.prefetcher.is_some()
    }

    pub(crate) fn safe_remote_batch_cap_bytes(&self, net: Option<&Arc<NetContext>>) -> usize {
        let cap = self
            .prefetcher
            .as_ref()
            .map(RemotePrefetcher::budget_cap_bytes)
            .or_else(|| net.map(|n| n.prefetch_budget_cap_bytes()))
            .unwrap_or(DEFAULT_LOCAL_BATCH_BYTES);
        (cap / 2).max(RemotePrefetcher::block_alignment_bytes())
    }

    fn refresh_blocking(
        &mut self,
        eval_ctx: &EvalRuntimeCtx,
        cancel: &CancelToken,
    ) -> Result<(), String> {
        let remote = self
            .refresh_remote
            .as_ref()
            .ok_or_else(|| "remote asset has no STAC refresh metadata".to_owned())?;
        let (prefetcher, source, _frame) = refresh_remote_cog_blocking(
            &eval_ctx.runtime,
            eval_ctx.workspace_epoch,
            &eval_ctx.flight_cache,
            remote,
            cancel,
        )?;
        validate_refreshed_source_matches(self.source.as_ref(), source.as_ref())?;
        self.source = source;
        self.prefetcher = Some(prefetcher);
        Ok(())
    }

    /// Execute `op(self)` with at most one STAC `401`/`403` refresh and reopen.
    pub(in crate::layers) fn with_retry<T, E: RemoteRetryError>(
        &mut self,
        eval_ctx: &EvalRuntimeCtx,
        cancel: &CancelToken,
        op: impl FnMut(&Self) -> Result<T, E>,
    ) -> Result<T, RemoteRetryFailure> {
        let mut refreshed_once = self.refreshed_once;
        let res = with_remote_retry(
            self,
            cancel,
            |m| {
                m.refresh_remote
                    .as_ref()
                    .is_some_and(RemoteCogSourceSpec::can_refresh)
            },
            &mut refreshed_once,
            op,
            |m| m.refresh_blocking(eval_ctx, cancel),
        );
        self.refreshed_once = refreshed_once;
        res
    }

    /// Prefetch `plan` for a remote band on `NetContext` (skipping pinning when
    /// a single oversized chunk exceeds `budget_cap_bytes()` so chunk reads
    /// stream safely through `RangeBlockPool`), performing at most one STAC
    /// `401`/`403` refresh and reopen.
    pub(in crate::layers) fn prefetch_plan_with_retry(
        &mut self,
        eval_ctx: &EvalRuntimeCtx,
        plan: &PrefetchPlan,
        cancel: &CancelToken,
    ) -> Result<Option<RemotePin>, RemoteRetryFailure> {
        if cancel.is_cancelled() {
            return Err(RemoteRetryFailure::Cancelled);
        }
        if self.prefetcher.is_none() || plan.is_empty() {
            return Ok(None);
        }
        let Some(net) = eval_ctx.net() else {
            return Err(RemoteRetryFailure::Failed(
                "Offline Mode is enabled".to_owned(),
            ));
        };
        self.with_retry(eval_ctx, cancel, |m| {
            let Some(prefetcher) = m.prefetcher.as_ref() else {
                return Ok(None);
            };
            let cap = prefetcher.budget_cap_bytes();
            prefetcher.prefetch_blocking(&net, plan.clone(), 0, Some(cap), cancel)
        })
    }

    /// Read a single region chunk with at most one STAC `401`/`403` refresh
    /// and reopen (covering the oversized-chunk fallback where
    /// [`Self::prefetch_plan_with_retry`] skips pinning).
    pub(in crate::layers) fn read_region_chunk_with_retry(
        &mut self,
        eval_ctx: &EvalRuntimeCtx,
        chunk_index: u32,
        cache_policy: ChunkCachePolicy,
        ctx: &DecodeContext<'_>,
    ) -> Result<RegionChunk, RemoteRetryFailure> {
        self.with_retry(eval_ctx, ctx.cancel, |m| {
            let band_ctx = DecodeContext {
                nodata_override: m.nodata_override,
                ..*ctx
            };
            m.source
                .read_region_chunk(m.spec, chunk_index, cache_policy, &band_ctx)
        })
    }

    /// Plan, prefetch (capped at `safe_batch_cap_bytes()`), and read all
    /// [`RegionChunk`]s covering `rect` with at most one STAC `401`/`403`
    /// refresh and reopen.
    pub(in crate::layers) fn read_region_chunks_with_retry(
        &mut self,
        eval_ctx: &EvalRuntimeCtx,
        rect: PixelRect,
        cache_policy: ChunkCachePolicy,
        ctx: &DecodeContext<'_>,
    ) -> Result<Vec<RegionChunk>, RemoteRetryFailure> {
        self.with_retry(
            eval_ctx,
            ctx.cancel,
            |m| -> Result<Vec<RegionChunk>, EvalRemoteError> {
                let plans = m.source.plan_region_chunks(m.spec, rect)?;
                if plans.is_empty() {
                    return Ok(Vec::new());
                }
                let mut combined_plan = PrefetchPlan::None;
                for p in &plans {
                    combined_plan.extend(p.prefetch.clone());
                }
                let pin = if let (Some(prefetcher), Some(net)) =
                    (m.prefetcher.as_ref(), eval_ctx.net())
                {
                    let safe_cap = prefetcher.safe_batch_cap_bytes();
                    prefetcher.prefetch_blocking(
                        &net,
                        combined_plan,
                        0,
                        Some(safe_cap),
                        ctx.cancel,
                    )?
                } else {
                    None
                };
                let band_ctx = DecodeContext {
                    nodata_override: m.nodata_override,
                    ..*ctx
                };
                let mut chunks = Vec::with_capacity(plans.len());
                for plan in &plans {
                    if ctx.cancel.is_cancelled() {
                        drop(pin);
                        return Err(EvalRemoteError::Io(IoError::Cancelled));
                    }
                    let chunk = m.source.read_region_chunk(
                        m.spec,
                        plan.chunk_index,
                        cache_policy,
                        &band_ctx,
                    )?;
                    chunks.push(chunk);
                }
                drop(pin);
                Ok(chunks)
            },
        )
    }

    /// Plan, prefetch (capped at `safe_batch_cap_bytes()`), and sample a single
    /// exact native-precision pixel `(px, py)` (returning exact `{ raw, physical }`
    /// without back-computing `raw` from scaled physical values) with at most
    /// one STAC `401`/`403` refresh and reopen.
    pub(in crate::layers) fn sample_pixel_exact_with_retry(
        &mut self,
        eval_ctx: &EvalRuntimeCtx,
        px: u32,
        py: u32,
        ctx: &DecodeContext<'_>,
    ) -> Result<veldmap_raster::BandSample, RemoteRetryFailure> {
        self.with_retry(
            eval_ctx,
            ctx.cancel,
            |m| -> Result<veldmap_raster::BandSample, EvalRemoteError> {
                let plans = m
                    .source
                    .plan_region_chunks(m.spec, PixelRect::new(px, py, 1, 1))?;
                let mut combined_plan = PrefetchPlan::None;
                for p in &plans {
                    combined_plan.extend(p.prefetch.clone());
                }
                let pin = if let (Some(prefetcher), Some(net)) =
                    (m.prefetcher.as_ref(), eval_ctx.net())
                {
                    let safe_cap = prefetcher.safe_batch_cap_bytes();
                    prefetcher.prefetch_blocking(
                        &net,
                        combined_plan,
                        0,
                        Some(safe_cap),
                        ctx.cancel,
                    )?
                } else {
                    None
                };
                let band_ctx = DecodeContext {
                    nodata_override: m.nodata_override,
                    ..*ctx
                };
                let sample = m.source.sample_band_exact(m.spec, px, py, &band_ctx)?;
                drop(pin);
                Ok(sample)
            },
        )
    }

    /// Plan, prefetch (capped at `safe_batch_cap_bytes()`, including display
    /// stretch prefetch when needed), and decode a single pointwise tile
    /// `(level, tx, ty)` with at most one STAC `401`/`403` refresh and reopen.
    pub(in crate::layers) fn decode_pointwise_tile_with_retry(
        &mut self,
        eval_ctx: &EvalRuntimeCtx,
        level: u8,
        tx: u32,
        ty: u32,
        ctx: &DecodeContext<'_>,
    ) -> Result<DecodedTile, RemoteRetryFailure> {
        self.with_retry(
            eval_ctx,
            ctx.cancel,
            |m| -> Result<DecodedTile, EvalRemoteError> {
                let mut plan = m.source.plan_pointwise_prefetch(
                    m.spec,
                    level,
                    &[(tx, ty)],
                    &eval_ctx.runtime.budget,
                )?;
                if m.spec.format == PixelFormat::Rgba8UnormSrgb
                    && m.source.needs_display_stretch(m.nodata_override)
                    && let Ok(stretch_plan) = m.source.plan_stretch_prefetch(m.nodata_override)
                {
                    plan.extend(stretch_plan);
                }
                let pin = if let (Some(prefetcher), Some(net)) =
                    (m.prefetcher.as_ref(), eval_ctx.net())
                {
                    let safe_cap = prefetcher.safe_batch_cap_bytes();
                    prefetcher.prefetch_blocking(&net, plan, 0, Some(safe_cap), ctx.cancel)?
                } else {
                    None
                };
                let band_ctx = DecodeContext {
                    nodata_override: m.nodata_override,
                    ..*ctx
                };
                let tile_res = m
                    .source
                    .decode_pointwise_tile(m.spec, level, tx, ty, &band_ctx);
                drop(pin);
                Ok(tile_res?)
            },
        )
    }
}

/// Compute the safe per-batch remote prefetch cap (`<= PrefetchBudget / 2`,
/// floored at one block alignment unit).
pub(crate) fn safe_remote_batch_cap_bytes(
    band: &BandInputSpec,
    net: Option<&Arc<NetContext>>,
) -> usize {
    band.managed.safe_remote_batch_cap_bytes(net)
}

/// Trait unifying cancellation and HTTP status inspection across `IoError`,
/// `RasterError`, and [`EvalRemoteError`] for [`with_remote_retry`].
pub(in crate::layers) trait RemoteRetryError: std::fmt::Display {
    fn is_cancelled(&self) -> bool;
    fn http_status(&self) -> Option<u16>;
}

impl RemoteRetryError for IoError {
    fn is_cancelled(&self) -> bool {
        IoError::is_cancelled(self)
    }

    fn http_status(&self) -> Option<u16> {
        IoError::http_status(self)
    }
}

impl RemoteRetryError for RasterError {
    fn is_cancelled(&self) -> bool {
        RasterError::is_cancelled(self) || matches!(self, RasterError::Io(io) if io.is_cancelled())
    }

    fn http_status(&self) -> Option<u16> {
        RasterError::http_status(self)
    }
}

/// Combined I/O and raster decode error for operations that run planning,
/// prefetching, and chunk decoding inside a single [`with_remote_retry`] loop.
pub(in crate::layers) enum EvalRemoteError {
    Io(IoError),
    Raster(RasterError),
}

impl From<IoError> for EvalRemoteError {
    fn from(err: IoError) -> Self {
        Self::Io(err)
    }
}

impl From<RasterError> for EvalRemoteError {
    fn from(err: RasterError) -> Self {
        Self::Raster(err)
    }
}

impl std::fmt::Display for EvalRemoteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(err) => err.fmt(f),
            Self::Raster(err) => err.fmt(f),
        }
    }
}

impl RemoteRetryError for EvalRemoteError {
    fn is_cancelled(&self) -> bool {
        match self {
            Self::Io(err) => err.is_cancelled(),
            Self::Raster(err) => <RasterError as RemoteRetryError>::is_cancelled(err),
        }
    }

    fn http_status(&self) -> Option<u16> {
        match self {
            Self::Io(err) => err.http_status(),
            Self::Raster(err) => err.http_status(),
        }
    }
}

/// Outcome of a failed [`with_remote_retry`] operation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::layers) enum RemoteRetryFailure {
    Cancelled,
    Failed(String),
}

impl RemoteRetryFailure {
    pub(in crate::layers) fn into_string(self) -> String {
        match self {
            Self::Cancelled => "cancelled".to_owned(),
            Self::Failed(msg) => msg,
        }
    }
}

/// Execute `op(state)` with at most one STAC `401`/`403` refresh and retry
/// when `!*refreshed_once && can_refresh(state)`.
pub(in crate::layers) fn with_remote_retry<S, T, E: RemoteRetryError>(
    state: &mut S,
    cancel: &CancelToken,
    can_refresh: impl Fn(&S) -> bool,
    refreshed_once: &mut bool,
    mut op: impl FnMut(&S) -> Result<T, E>,
    mut on_refresh: impl FnMut(&mut S) -> Result<(), String>,
) -> Result<T, RemoteRetryFailure> {
    if cancel.is_cancelled() {
        return Err(RemoteRetryFailure::Cancelled);
    }
    let first_err = match op(state) {
        Ok(val) => return Ok(val),
        Err(err) if err.is_cancelled() || cancel.is_cancelled() => {
            return Err(RemoteRetryFailure::Cancelled);
        }
        Err(err) => err,
    };
    if matches!(first_err.http_status(), Some(401 | 403)) && !*refreshed_once && can_refresh(state)
    {
        *refreshed_once = true;
        on_refresh(state).map_err(|msg| {
            if cancel.is_cancelled() || msg == "cancelled" {
                RemoteRetryFailure::Cancelled
            } else {
                RemoteRetryFailure::Failed(msg)
            }
        })?;
        if cancel.is_cancelled() {
            return Err(RemoteRetryFailure::Cancelled);
        }
        op(state).map_err(|err| {
            if err.is_cancelled() || cancel.is_cancelled() {
                RemoteRetryFailure::Cancelled
            } else {
                RemoteRetryFailure::Failed(err.to_string())
            }
        })
    } else {
        Err(RemoteRetryFailure::Failed(first_err.to_string()))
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

/// Reusable chunk-window decoder and sliding cache keyed by `chunk_index` with
/// zero-hash `last_slot` fast-path and O(1) pitch-indexed pixel lookup.
///
/// Serves one-shot rect/multi-rect decoding (`decode_rect` / `decode_rects`),
/// sequential strip/slice updates (`update_for_rects`), and row-major
/// budget-bounded halo scans (`update_for_rect_with_retain_budget`) while
/// prefetching missing chunks in `<= cap / 2` remote batches without holding
/// two `RemotePin`s simultaneously.
pub(crate) struct BandWindowReader {
    chunks: Vec<RegionChunk>,
    id_to_slot: HashMap<u32, usize>,
    by_origin: HashMap<(u32, u32), usize>,
    last_slot: usize,
    origin_x: u32,
    origin_y: u32,
    pitch_x: u32,
    pitch_y: u32,
}

impl BandWindowReader {
    pub(crate) fn new() -> Self {
        Self {
            chunks: Vec::new(),
            id_to_slot: HashMap::new(),
            by_origin: HashMap::new(),
            last_slot: 0,
            origin_x: 0,
            origin_y: 0,
            pitch_x: 1,
            pitch_y: 1,
        }
    }

    pub(crate) fn clear(&mut self) {
        self.chunks.clear();
        self.id_to_slot.clear();
        self.by_origin.clear();
        self.last_slot = 0;
        self.origin_x = 0;
        self.origin_y = 0;
        self.pitch_x = 1;
        self.pitch_y = 1;
    }

    /// Prefetch and decode all chunks in `band` covering `rects` (in `<= cap / 2`
    /// sub-batches, never holding two `RemotePin`s at once).
    pub(crate) fn decode_rects(
        eval_ctx: &EvalRuntimeCtx,
        band: &mut BandInputSpec,
        rects: &[PixelRect],
        cache_policy: ChunkCachePolicy,
        ctx: &DecodeContext<'_>,
    ) -> Result<Self, String> {
        let mut reader = Self::new();
        reader.update_for_rects(eval_ctx, band, rects, cache_policy, ctx)?;
        Ok(reader)
    }

    /// Prefetch and decode all chunks in `band` covering a single `rect`.
    pub(crate) fn decode_rect(
        eval_ctx: &EvalRuntimeCtx,
        band: &mut BandInputSpec,
        rect: PixelRect,
        cache_policy: ChunkCachePolicy,
        ctx: &DecodeContext<'_>,
    ) -> Result<Self, String> {
        Self::decode_rects(
            eval_ctx,
            band,
            std::slice::from_ref(&rect),
            cache_policy,
            ctx,
        )
    }

    pub(crate) fn update_for_rects(
        &mut self,
        eval_ctx: &EvalRuntimeCtx,
        band: &mut BandInputSpec,
        rects: &[PixelRect],
        cache_policy: ChunkCachePolicy,
        ctx: &DecodeContext<'_>,
    ) -> Result<(), String> {
        self.update_for_rects_inner(eval_ctx, band, rects, None, cache_policy, ctx)
    }

    /// Variant of [`Self::update_for_rects`] for row-major sliding-window scans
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
        ctx: &DecodeContext<'_>,
    ) -> Result<(), String> {
        self.update_for_rects_inner(
            eval_ctx,
            band,
            std::slice::from_ref(&rect),
            Some((keep_x0, keep_y0, max_bytes)),
            cache_policy,
            ctx,
        )
    }

    fn update_for_rects_inner(
        &mut self,
        eval_ctx: &EvalRuntimeCtx,
        band: &mut BandInputSpec,
        rects: &[PixelRect],
        retain_budget: Option<(u32, u32, usize)>,
        cache_policy: ChunkCachePolicy,
        ctx: &DecodeContext<'_>,
    ) -> Result<(), String> {
        let mut needed = HashSet::new();
        let mut plans = Vec::new();
        for &rect in rects {
            if rect.is_empty() {
                continue;
            }
            let rect_plans = band
                .managed
                .source
                .plan_region_chunks(band.managed.spec, rect)
                .map_err(|e| e.to_string())?;
            for plan in rect_plans {
                if needed.insert(plan.chunk_index) {
                    plans.push(plan);
                }
            }
        }
        if plans.is_empty() {
            self.clear();
            return Ok(());
        }

        let prev_len = self.chunks.len();
        if prev_len > 0 {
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
                        .filter(|c| {
                            let dead_above_left =
                                c.rect.y1() <= keep_y0.saturating_add(1) && c.rect.x1() <= keep_x0;
                            !needed.contains(&c.chunk_index)
                                && !dead_above_left
                                && c.rect.y1() > keep_y0
                        })
                        .map(|c| (c.rect.y0, c.rect.x0, c.chunk_index, chunk_f64_bytes(c.rect)))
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
                self.chunks.retain(|c| keep_ids.contains(&c.chunk_index));
            } else {
                self.chunks.retain(|c| needed.contains(&c.chunk_index));
            }
        }
        let mut changed = self.chunks.len() != prev_len;

        let mut missing: Vec<RegionChunkPlan> = plans
            .into_iter()
            .filter(|p| !self.id_to_slot.contains_key(&p.chunk_index))
            .collect();
        let mut res = Ok(());
        if !missing.is_empty() {
            missing.sort_unstable_by_key(|p| p.chunk_index);
            let batch_cap = safe_remote_batch_cap_bytes(band, eval_ctx.net().as_ref());
            let batches = batch_region_chunk_plans(
                &missing,
                batch_cap,
                RemotePrefetcher::block_alignment_bytes(),
            );
            'batches: for range in batches {
                let batch_plan = collect_batch_prefetch_plan(&missing, range.clone());
                let _pin = match band
                    .managed
                    .prefetch_plan_with_retry(eval_ctx, &batch_plan, ctx.cancel)
                    .map_err(RemoteRetryFailure::into_string)
                {
                    Ok(pin) => pin,
                    Err(err) => {
                        res = Err(err);
                        break 'batches;
                    }
                };
                for plan in &missing[range] {
                    match band
                        .managed
                        .read_region_chunk_with_retry(eval_ctx, plan.chunk_index, cache_policy, ctx)
                        .map_err(RemoteRetryFailure::into_string)
                    {
                        Ok(chunk) => {
                            self.chunks.push(chunk);
                            changed = true;
                        }
                        Err(err) => {
                            res = Err(err);
                            break 'batches;
                        }
                    }
                }
            }
        }

        if changed {
            self.rebuild_index();
        }
        res
    }

    fn rebuild_index(&mut self) {
        self.id_to_slot.clear();
        self.by_origin.clear();
        self.last_slot = 0;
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
        for (slot, c) in self.chunks.iter().enumerate() {
            self.id_to_slot.insert(c.chunk_index, slot);
            self.by_origin.insert((c.rect.x0, c.rect.y0), slot);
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

    #[inline]
    fn find_chunk(&mut self, px: u32, py: u32) -> Option<&RegionChunk> {
        let last = self.last_slot;
        if self
            .chunks
            .get(last)
            .is_some_and(|c| c.rect.contains(px, py))
        {
            return self.chunks.get(last);
        }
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
            if let Some(&slot) = self.by_origin.get(&(ox, oy))
                && self
                    .chunks
                    .get(slot)
                    .is_some_and(|c| c.rect.contains(px, py))
            {
                self.last_slot = slot;
                return self.chunks.get(slot);
            }
        }
        let slot = self.chunks.iter().position(|c| c.rect.contains(px, py))?;
        self.last_slot = slot;
        self.chunks.get(slot)
    }

    #[inline]
    pub(crate) fn sample_f64(&mut self, px: u32, py: u32) -> Option<f64> {
        self.find_chunk(px, py)?.sample_f64(px, py)
    }

    #[inline]
    pub(crate) fn sample_qa_value(
        &mut self,
        px: u32,
        py: u32,
        maskable_nodata: Option<u32>,
    ) -> Option<u32> {
        let chunk = self.find_chunk(px, py)?;
        chunk
            .sample_u16_raw(px, py)
            .map(u32::from)
            .or(maskable_nodata)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use veldmap_core::budget::MemoryBudget;
    use veldmap_core::geo::CrsSpec;
    use veldmap_core::tile::{
        BandKey, NodataOverride, PixelFormat, SourceFingerprint, SourceId, TileStreamSpec,
    };
    use veldmap_net::StacItemFlightCache;
    use veldmap_raster::{
        BandSample, PrefetchPlan, RasterDescription, RasterSource, RegionChunkValues,
        TwoLaneDecodePool, TwoLaneDecodePoolConfig, stream_spec_for_band,
    };

    use super::*;
    use crate::gpu_tiles::PendingUploads;
    use crate::layers::runtime::{OverlayRuntime, OverlayRuntimeDeps};

    #[test]
    fn with_remote_retry_treats_raster_io_cancelled_as_cancelled_without_refresh() {
        let cancel = CancelToken::new();
        let mut state = ();
        let mut refreshed_once = false;
        let refresh_calls = AtomicUsize::new(0);

        let err: Result<(), RemoteRetryFailure> = with_remote_retry(
            &mut state,
            &cancel,
            |_| true,
            &mut refreshed_once,
            |_| Err::<(), RasterError>(RasterError::Io(Arc::new(IoError::Cancelled))),
            |_| {
                refresh_calls.fetch_add(1, Ordering::Relaxed);
                Ok(())
            },
        );
        assert_eq!(err, Err(RemoteRetryFailure::Cancelled));
        assert!(!refreshed_once);
        assert_eq!(refresh_calls.load(Ordering::Relaxed), 0);

        let err_eval: Result<(), RemoteRetryFailure> = with_remote_retry(
            &mut state,
            &cancel,
            |_| true,
            &mut refreshed_once,
            |_| {
                Err::<(), EvalRemoteError>(EvalRemoteError::Raster(RasterError::Io(Arc::new(
                    IoError::Cancelled,
                ))))
            },
            |_| {
                refresh_calls.fetch_add(1, Ordering::Relaxed);
                Ok(())
            },
        );
        assert_eq!(err_eval, Err(RemoteRetryFailure::Cancelled));
        assert!(!refreshed_once);
        assert_eq!(refresh_calls.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn with_remote_retry_refreshes_once_on_401_and_403_only() {
        let cancel = CancelToken::new();
        let mut state = 0usize;
        let mut refreshed_once = false;
        let mut attempts = 0usize;

        let ok = with_remote_retry(
            &mut state,
            &cancel,
            |_| true,
            &mut refreshed_once,
            |s| {
                attempts += 1;
                if *s == 0 {
                    Err(IoError::HttpStatus {
                        code: 401,
                        message: "unauthorized".to_owned(),
                    })
                } else {
                    Ok(42)
                }
            },
            |s| {
                *s += 1;
                Ok(())
            },
        );
        assert_eq!(ok, Ok(42));
        assert!(refreshed_once);
        assert_eq!(state, 1);
        assert_eq!(attempts, 2);

        // Subsequent 403 must NOT trigger a second refresh once `refreshed_once == true`.
        let err = with_remote_retry(
            &mut state,
            &cancel,
            |_| true,
            &mut refreshed_once,
            |_| {
                Err::<(), IoError>(IoError::HttpStatus {
                    code: 403,
                    message: "forbidden".to_owned(),
                })
            },
            |s| {
                *s += 1;
                Ok(())
            },
        );
        assert!(matches!(err, Err(RemoteRetryFailure::Failed(_))));
        assert_eq!(state, 1);
    }

    struct PartialFailChunkSource {
        fp: SourceFingerprint,
        desc: RasterDescription,
        fail_chunk_2: AtomicBool,
    }

    impl PartialFailChunkSource {
        fn new() -> Self {
            let fp = SourceFingerprint::from_digest([0x5A; 32]);
            let desc = RasterDescription {
                width: 32,
                height: 32,
                bands: Vec::new(),
                ties: Vec::new(),
                placement: None,
                geographic_crs: None,
                vertical_datum: None,
                vertical_units: None,
                vertical_units_explicit: false,
                binding_trouble: None,
                levels: Vec::new(),
            };
            Self {
                fp,
                desc,
                fail_chunk_2: AtomicBool::new(true),
            }
        }

        fn chunk_rect(idx: u32) -> PixelRect {
            match idx {
                0 => PixelRect::new(0, 0, 16, 16),
                1 => PixelRect::new(16, 0, 16, 16),
                2 => PixelRect::new(0, 16, 16, 16),
                _ => PixelRect::new(16, 16, 16, 16),
            }
        }
    }

    impl RasterSource for PartialFailChunkSource {
        fn fingerprint(&self) -> SourceFingerprint {
            self.fp
        }

        fn source_id(&self) -> SourceId {
            SourceId::from_fingerprint(&self.fp)
        }

        fn description(&self) -> &RasterDescription {
            &self.desc
        }

        fn pass_peak_bytes(&self, _spec: TileStreamSpec) -> u64 {
            1024
        }

        fn produce_pass(
            &self,
            _spec: TileStreamSpec,
            _ctx: &DecodeContext<'_>,
            _emit: veldmap_raster::TileEmit<'_>,
        ) -> Result<(), RasterError> {
            Ok(())
        }

        fn sample_band(
            &self,
            _spec: TileStreamSpec,
            _px: u32,
            _py: u32,
            _ctx: &DecodeContext<'_>,
        ) -> Result<BandSample, RasterError> {
            Ok(BandSample::Unavailable)
        }

        fn plan_region_chunks(
            &self,
            _spec: TileStreamSpec,
            rect: PixelRect,
        ) -> Result<Vec<RegionChunkPlan>, RasterError> {
            let mut out = Vec::new();
            for chunk_index in 0..4_u32 {
                let cr = Self::chunk_rect(chunk_index);
                let intersects = cr.x0 < rect.x1()
                    && cr.x1() > rect.x0
                    && cr.y0 < rect.y1()
                    && cr.y1() > rect.y0;
                if intersects {
                    out.push(RegionChunkPlan {
                        chunk_index,
                        rect: cr,
                        prefetch: PrefetchPlan::None,
                    });
                }
            }
            Ok(out)
        }

        fn read_region_chunk(
            &self,
            _spec: TileStreamSpec,
            chunk_index: u32,
            _cache_policy: ChunkCachePolicy,
            _ctx: &DecodeContext<'_>,
        ) -> Result<RegionChunk, RasterError> {
            if chunk_index == 2 && self.fail_chunk_2.load(Ordering::Relaxed) {
                return Err(RasterError::Decode("injected chunk 2 failure".to_owned()));
            }
            let rect = Self::chunk_rect(chunk_index);
            let fill = f64::from(chunk_index + 1) * 10.0;
            Ok(RegionChunk {
                chunk_index,
                rect,
                values: RegionChunkValues::ScalarF64(vec![
                    fill;
                    (rect.width * rect.height) as usize
                ]),
            })
        }
    }

    #[test]
    fn band_window_reader_rebuilds_index_when_partial_read_errors() {
        let budget = MemoryBudget::default();
        let shutdown = CancelToken::new();
        let pool = TwoLaneDecodePool::spawn(
            TwoLaneDecodePoolConfig::from_budget(&budget),
            shutdown.clone(),
        );
        let mut pending = PendingUploads::with_max_queued_bytes(budget.queued_upload_bytes);
        let done_tx = pending.sender().expect("sender");
        let wakeup: veldmap_core::sync::Wakeup = Arc::new(|| {});
        let runtime = Arc::new(OverlayRuntime::new(OverlayRuntimeDeps {
            budget,
            disk_cache: None,
            tile_writer: None,
            net: None,
            cog_header_cache: None,
            fast_pool: pool.fast_handle(),
            bulk_pool: pool.bulk_handle(),
            remote_pool: pool.fast_handle(),
            done_tx,
            wakeup,
            shutdown: shutdown.clone(),
        }));
        let eval_ctx = EvalRuntimeCtx {
            workspace_epoch: 1,
            flight_cache: StacItemFlightCache::new(),
            runtime,
        };
        let source = Arc::new(PartialFailChunkSource::new());
        let frame = Arc::new(
            Frame::from_crs_pixel_affine(
                &CrsSpec::from_epsg(4326).expect("4326"),
                [0.0, 0.01, 0.0, 1.0, 0.0, -0.01],
                32,
                32,
            )
            .expect("frame"),
        );
        let mut band = BandInputSpec {
            managed: ManagedBandSource::new(
                source,
                stream_spec_for_band(BandKey::Index(0), PixelFormat::R32Float),
                NodataOverride::Source,
                None,
                None,
            ),
            frame,
            qa_maskable_nodata: None,
            units: None,
            vertical_to_metres: 1.0,
            value_scale: 1.0,
        };
        let decode_ctx = eval_ctx.decode_context(&shutdown);

        let mut reader = BandWindowReader::new();
        // 1. Load chunk 0 ([0..16, 0..16], value 10.0).
        reader
            .update_for_rects(
                &eval_ctx,
                &mut band,
                &[PixelRect::new(0, 0, 16, 16)],
                ChunkCachePolicy::ReadOnly,
                &decode_ctx,
            )
            .expect("chunk 0 load succeeds");
        assert_eq!(reader.sample_f64(4, 4), Some(10.0));
        assert_eq!(reader.by_origin.get(&(0, 0)), Some(&0));
        assert_eq!(reader.id_to_slot.get(&0), Some(&0));

        // 2. Request chunk 1 (succeeds, 20.0) and chunk 2 (fails), evicting chunk 0.
        //    `rebuild_index()` must run so `by_origin`, `id_to_slot`, `last_slot`,
        //    and `origin_x/y` reflect only chunk 1.
        let err = reader
            .update_for_rects(
                &eval_ctx,
                &mut band,
                &[PixelRect::new(16, 0, 16, 16), PixelRect::new(0, 16, 16, 16)],
                ChunkCachePolicy::ReadOnly,
                &decode_ctx,
            )
            .expect_err("chunk 2 failure must propagate");
        assert!(err.contains("injected chunk 2 failure"));
        assert_eq!(reader.chunks.len(), 1);
        assert_eq!(reader.chunks[0].chunk_index, 1);
        assert_eq!(reader.id_to_slot.get(&1), Some(&0));
        assert!(!reader.id_to_slot.contains_key(&0));
        assert_eq!(reader.by_origin.len(), 1);
        assert_eq!(reader.by_origin.get(&(16, 0)), Some(&0));
        assert!(!reader.by_origin.contains_key(&(0, 0)));
        assert_eq!(reader.last_slot, 0);
        assert_eq!(reader.origin_x, 16);
        assert_eq!(reader.origin_y, 0);
        assert_eq!(reader.sample_f64(4, 4), None);
        assert_eq!(reader.sample_f64(20, 4), Some(20.0));

        shutdown.cancel();
        pending.close();
        pool.shutdown();
    }
}
