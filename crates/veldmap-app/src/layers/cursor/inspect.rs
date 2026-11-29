//! Multi-layer Click-to-Inspect raster probing with on-click remote COG
//! single-chunk `f64` / categorical / Display reads routed strictly to
//! `veldmap-remote-io` (never `fast_pool`) while keeping hover cache-only.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};

use veldmap_core::geo::GeoPoint;
use veldmap_core::sync::{CancelToken, Wakeup};
use veldmap_core::tile::{
    BandKey, NodataOverride, PixelFormat, RASTER_TILE_SIZE, sample_terrain_from_3x3_scaled,
};
use veldmap_net::{
    HttpRangeConfig, HttpRangeSource, PrefetchPin, RANGE_BLOCK_SIZE, RangeOpenError,
    StacItemFlightCache,
};
use veldmap_raster::{
    BandSample, ByteRange, ChunkCachePolicy, DEFAULT_COALESCE_MAX_SPAN_BYTES, DecodeContext,
    DecodeJob, DecodeJobKey, ExternalBandMeta, PixelRect, RegionChunkValues,
    aligned_block_footprint_bytes, coalesce_byte_ranges, relief_stream_spec_for_band,
};

use super::super::LayerId;
use super::super::asset::resolve_vertical_to_metres;
use super::super::eval::{frame_pixel_at, refresh_remote_cog_blocking};
use super::super::opener::open_remote_cog_source;
use super::super::runtime::OverlayRuntime;
use super::super::stack::LayerStack;
use super::resolve::resolve_all_layer_probes;
use super::sample::{
    ProbeBandInput, ProbeSampler, ProbeStep, TerrainWindowOutcome, build_layer_probe_job,
    eval_layer_probe_job, is_lossless_in_chunk_cache, sample_local_terrain_3x3,
    sample_terrain_3x3_via_sample_band,
};
use super::{CursorReadout, CursorReadoutValue};

/// One raster layer row inside the Click-to-Inspect popover.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ClickInspectLayerEntry {
    pub(crate) readout: CursorReadout,
}

struct InspectMsg {
    session_id: u64,
    slot_idx: usize,
    value: CursorReadoutValue,
}

struct InspectSlotGuard {
    tx: Sender<InspectMsg>,
    wakeup: Wakeup,
    disarmed: Arc<AtomicBool>,
    session_id: u64,
    slot_idx: usize,
    value: Option<CursorReadoutValue>,
}

impl InspectSlotGuard {
    fn resolve(mut self, value: CursorReadoutValue) {
        self.value = Some(value);
    }
}

impl Drop for InspectSlotGuard {
    fn drop(&mut self) {
        if self.disarmed.load(Ordering::Acquire) {
            return;
        }
        let value = self.value.take().unwrap_or(CursorReadoutValue::Unavailable);
        let _ = self.tx.send(InspectMsg {
            session_id: self.session_id,
            slot_idx: self.slot_idx,
            value,
        });
        (self.wakeup)();
    }
}

struct InspectRefreshEnv {
    workspace_epoch: u64,
    flight_cache: StacItemFlightCache,
}

enum PrefetchOutcome {
    Pinned(Option<PrefetchPin>),
    RefreshedRetry,
    Cancelled,
    Unavailable,
}

/// Coalesce `ranges` with `gap = 0` (avoiding budget inflation across gaps) and
/// pin up to `max(cap / 2, RANGE_BLOCK_SIZE)` bytes on `veldmap-remote-io`,
/// handling single-attempt STAC `401`/`403` refresh.
fn prefetch_ranges_with_retry(
    rt: &OverlayRuntime,
    env: &InspectRefreshEnv,
    input: &mut ProbeBandInput,
    ranges: &mut Vec<ByteRange>,
    refreshed_once: &mut bool,
    cancel: &CancelToken,
) -> PrefetchOutcome {
    coalesce_byte_ranges(ranges, 0, DEFAULT_COALESCE_MAX_SPAN_BYTES);
    let (Some(range_src), Some(net)) = (input.range.as_ref(), rt.net.as_ref()) else {
        return PrefetchOutcome::Pinned(None);
    };
    let pairs: Vec<(u64, u64)> = ranges.iter().map(|r| (r.offset, r.len)).collect();
    let footprint = aligned_block_footprint_bytes(ranges, RANGE_BLOCK_SIZE);
    let safe_cap = (range_src.prefetch_budget_cap_bytes() / 2).max(RANGE_BLOCK_SIZE);
    if pairs.is_empty() || footprint > safe_cap {
        return PrefetchOutcome::Pinned(None);
    }
    match net
        .handle()
        .block_on(range_src.prefetch_ranges_async(&pairs, cancel))
    {
        Ok(pin) => PrefetchOutcome::Pinned(Some(pin)),
        Err(err) if err.is_cancelled() => PrefetchOutcome::Cancelled,
        Err(err)
            if matches!(err.http_status(), Some(401 | 403))
                && !*refreshed_once
                && input.refresh_remote.is_some() =>
        {
            *refreshed_once = true;
            if try_refresh_inspect_band(rt, env, input, cancel) {
                PrefetchOutcome::RefreshedRetry
            } else {
                PrefetchOutcome::Unavailable
            }
        }
        Err(_) => PrefetchOutcome::Unavailable,
    }
}

/// Probe one pixel of `input` on click:
/// - Local rasters use `RasterSource::sample_band` (native-`f64` for
///   `U32`/`I32`/`F64` scientific bands).
/// - Remote lossless scientific (`U8`/`I8`/`U16`/`I16`/`F16`/`F32`),
///   categorical, and Display COGs fast-path warm `SharedChunkCache` entries
///   via `sample_band` before issuing single-chunk/tile HTTP Range prefetches
///   on `veldmap-remote-io` (with 1-retry STAC `401`/`403` refresh).
/// - Remote `U32`/`I32`/`F64` scientific COGs always read native `f64` from the
///   base IFD via `read_region_chunk` (`ChunkCachePolicy::ReadWrite`).
fn probe_band_on_click(
    rt: &OverlayRuntime,
    env: &InspectRefreshEnv,
    input: &mut ProbeBandInput,
    cancel: &CancelToken,
) -> ProbeStep<BandSample> {
    if cancel.is_cancelled() {
        return ProbeStep::Cancelled;
    }
    let Some((px, py)) = input.pixel else {
        return ProbeStep::Ok(BandSample::Nodata);
    };
    let ctx = rt.decode_context_with_nodata(cancel, input.nodata_override);
    if !input.source.is_remote() {
        return match input.source.sample_band(input.spec, px, py, &ctx) {
            Ok(sample) => ProbeStep::Ok(sample),
            Err(err) if err.is_cancelled() => ProbeStep::Cancelled,
            Err(_) => ProbeStep::Ok(BandSample::Unavailable),
        };
    }

    match input.spec.format {
        PixelFormat::R32Float | PixelFormat::R8Uint | PixelFormat::R16Uint => {
            probe_remote_region_single_pixel(rt, env, input, px, py, &ctx)
        }
        PixelFormat::Rgba8UnormSrgb => {
            probe_remote_display_single_pixel(rt, env, input, px, py, &ctx)
        }
    }
}

fn probe_remote_region_single_pixel(
    rt: &OverlayRuntime,
    env: &InspectRefreshEnv,
    input: &mut ProbeBandInput,
    px: u32,
    py: u32,
    ctx: &DecodeContext<'_>,
) -> ProbeStep<BandSample> {
    // Fast path for lossless scientific/categorical COGs already warm in
    // `SharedChunkCache` (avoids unnecessary HTTP GETs after RangeBlockPool
    // eviction or presigned URL expiry while keeping U32/I32/F64 native f64).
    if is_lossless_in_chunk_cache(input) {
        match input.source.sample_band(input.spec, px, py, ctx) {
            Ok(BandSample::Unavailable) => {}
            Ok(other) => return ProbeStep::Ok(other),
            Err(err) if err.is_cancelled() => return ProbeStep::Cancelled,
            Err(_) => {}
        }
    }

    let mut refreshed_once = false;
    loop {
        if ctx.cancel.is_cancelled() {
            return ProbeStep::Cancelled;
        }
        let plans = match input
            .source
            .plan_region_chunks(input.spec, PixelRect::new(px, py, 1, 1))
        {
            Ok(p) => p,
            Err(err) if err.is_cancelled() => return ProbeStep::Cancelled,
            Err(_) => return ProbeStep::Ok(BandSample::Unavailable),
        };
        let Some(plan) = plans.first() else {
            return ProbeStep::Ok(BandSample::Nodata);
        };

        let mut ranges = plan.byte_ranges.clone();
        let pin = match prefetch_ranges_with_retry(
            rt,
            env,
            input,
            &mut ranges,
            &mut refreshed_once,
            ctx.cancel,
        ) {
            PrefetchOutcome::Pinned(pin) => pin,
            PrefetchOutcome::RefreshedRetry => continue,
            PrefetchOutcome::Cancelled => return ProbeStep::Cancelled,
            PrefetchOutcome::Unavailable => return ProbeStep::Ok(BandSample::Unavailable),
        };

        let read_res = input.source.read_region_chunk(
            input.spec,
            plan.chunk_index,
            ChunkCachePolicy::ReadWrite,
            ctx,
        );
        drop(pin);

        match read_res {
            Ok(chunk) => match &chunk.values {
                RegionChunkValues::ScalarF64(_) => {
                    let Some(physical) = chunk.sample_f64(px, py) else {
                        return ProbeStep::Ok(BandSample::Nodata);
                    };
                    let (scale, offset) = input.scale_offset;
                    let raw = if scale.abs() > 1e-18 {
                        (physical - offset) / scale
                    } else {
                        physical
                    };
                    return ProbeStep::Ok(BandSample::Scalar { raw, physical });
                }
                RegionChunkValues::CategoricalU16 { nodata, .. } => {
                    if let Some(cls) = chunk.sample_u16_raw(px, py)
                        && *nodata != Some(u32::from(cls))
                    {
                        return ProbeStep::Ok(BandSample::Categorical(cls));
                    }
                    return ProbeStep::Ok(BandSample::Nodata);
                }
            },
            Err(err) if err.is_cancelled() => return ProbeStep::Cancelled,
            Err(err)
                if matches!(err.http_status(), Some(401 | 403))
                    && !refreshed_once
                    && input.refresh_remote.is_some() =>
            {
                refreshed_once = true;
                if try_refresh_inspect_band(rt, env, input, ctx.cancel) {
                    continue;
                }
                return ProbeStep::Ok(BandSample::Unavailable);
            }
            Err(_) => return ProbeStep::Ok(BandSample::Unavailable),
        }
    }
}

struct ClickInspectSampler<'a> {
    rt: &'a OverlayRuntime,
    env: &'a InspectRefreshEnv,
    cancel: &'a CancelToken,
}

impl ClickInspectSampler<'_> {
    /// Probe a `3×3` elevation neighborhood on click for a remote COG using a
    /// single batched `plan_region_chunks` + `prefetch_ranges_with_retry` pass
    /// (fast-pathing warm lossless `SharedChunkCache` hits with zero HTTP I/O).
    fn probe_remote_terrain_3x3(
        &self,
        input: &mut ProbeBandInput,
        px: u32,
        py: u32,
        width: u32,
        height: u32,
    ) -> ProbeStep<TerrainWindowOutcome> {
        if px >= width || py >= height {
            return ProbeStep::Ok(TerrainWindowOutcome::Nodata);
        }
        if is_lossless_in_chunk_cache(input) {
            match sample_terrain_3x3_via_sample_band(
                self.rt,
                input,
                px,
                py,
                width,
                height,
                self.cancel,
            ) {
                ProbeStep::Cancelled => return ProbeStep::Cancelled,
                ProbeStep::Ok(TerrainWindowOutcome::Nodata) => {
                    return ProbeStep::Ok(TerrainWindowOutcome::Nodata);
                }
                ProbeStep::Ok(TerrainWindowOutcome::Window {
                    window,
                    has_unavailable: false,
                }) => {
                    return ProbeStep::Ok(TerrainWindowOutcome::Window {
                        window,
                        has_unavailable: false,
                    });
                }
                ProbeStep::Ok(_) => {}
            }
        }

        let x0 = px.saturating_sub(1);
        let y0 = py.saturating_sub(1);
        let x1 = px.saturating_add(1).min(width.saturating_sub(1));
        let y1 = py.saturating_add(1).min(height.saturating_sub(1));
        let rect = PixelRect::from_bounds(x0, y0, x1.saturating_add(1), y1.saturating_add(1));
        let ctx = self
            .rt
            .decode_context_with_nodata(self.cancel, input.nodata_override);

        let mut refreshed_once = false;
        'retry: loop {
            if self.cancel.is_cancelled() {
                return ProbeStep::Cancelled;
            }
            let plans = match input.source.plan_region_chunks(input.spec, rect) {
                Ok(p) => p,
                Err(err) if err.is_cancelled() => return ProbeStep::Cancelled,
                Err(_) => return ProbeStep::Ok(TerrainWindowOutcome::Unavailable),
            };
            if plans.is_empty() {
                return ProbeStep::Ok(TerrainWindowOutcome::Nodata);
            }

            let mut ranges: Vec<ByteRange> = plans
                .iter()
                .flat_map(|p| p.byte_ranges.iter().copied())
                .collect();
            let pin = match prefetch_ranges_with_retry(
                self.rt,
                self.env,
                input,
                &mut ranges,
                &mut refreshed_once,
                self.cancel,
            ) {
                PrefetchOutcome::Pinned(pin) => pin,
                PrefetchOutcome::RefreshedRetry => continue 'retry,
                PrefetchOutcome::Cancelled => return ProbeStep::Cancelled,
                PrefetchOutcome::Unavailable => {
                    return ProbeStep::Ok(TerrainWindowOutcome::Unavailable);
                }
            };

            let mut window = [[None; 3]; 3];
            for plan in &plans {
                if self.cancel.is_cancelled() {
                    drop(pin);
                    return ProbeStep::Cancelled;
                }
                let chunk = match input.source.read_region_chunk(
                    input.spec,
                    plan.chunk_index,
                    ChunkCachePolicy::ReadWrite,
                    &ctx,
                ) {
                    Ok(c) => c,
                    Err(err) if err.is_cancelled() => {
                        drop(pin);
                        return ProbeStep::Cancelled;
                    }
                    Err(err)
                        if matches!(err.http_status(), Some(401 | 403))
                            && !refreshed_once
                            && input.refresh_remote.is_some() =>
                    {
                        drop(pin);
                        refreshed_once = true;
                        if try_refresh_inspect_band(self.rt, self.env, input, self.cancel) {
                            continue 'retry;
                        }
                        return ProbeStep::Ok(TerrainWindowOutcome::Unavailable);
                    }
                    Err(_) => {
                        drop(pin);
                        return ProbeStep::Ok(TerrainWindowOutcome::Unavailable);
                    }
                };
                if !matches!(chunk.values, RegionChunkValues::ScalarF64(_)) {
                    drop(pin);
                    return ProbeStep::Ok(TerrainWindowOutcome::Unavailable);
                }
                for dy in -1_i32..=1 {
                    let ny_i = py as i64 + i64::from(dy);
                    if ny_i < 0 || ny_i >= i64::from(height) {
                        continue;
                    }
                    for dx in -1_i32..=1 {
                        let nx_i = px as i64 + i64::from(dx);
                        if nx_i < 0 || nx_i >= i64::from(width) {
                            continue;
                        }
                        if let Some(v) = chunk.sample_f64(nx_i as u32, ny_i as u32) {
                            window[(dy + 1) as usize][(dx + 1) as usize] = Some(v);
                        }
                    }
                }
            }
            drop(pin);

            return if window[1][1].is_none() {
                ProbeStep::Ok(TerrainWindowOutcome::Nodata)
            } else {
                ProbeStep::Ok(TerrainWindowOutcome::Window {
                    window,
                    has_unavailable: false,
                })
            };
        }
    }
}

impl ProbeSampler for ClickInspectSampler<'_> {
    fn sample_band(&mut self, input: &mut ProbeBandInput) -> ProbeStep<BandSample> {
        probe_band_on_click(self.rt, self.env, input, self.cancel)
    }

    fn sample_terrain_3x3(
        &mut self,
        input: &mut ProbeBandInput,
        px: u32,
        py: u32,
        width: u32,
        height: u32,
    ) -> ProbeStep<TerrainWindowOutcome> {
        if !input.source.is_remote() {
            sample_local_terrain_3x3(self.rt, input, px, py, width, height, self.cancel)
        } else {
            self.probe_remote_terrain_3x3(input, px, py, width, height)
        }
    }

    fn probe_unopened_dem_geocell(
        &mut self,
        url: &str,
        lat_deg: f64,
        lon_deg: f64,
        vertical_label: Option<String>,
    ) -> ProbeStep<CursorReadoutValue> {
        if self.cancel.is_cancelled() {
            return ProbeStep::Cancelled;
        }
        let Some(net) = self.rt.net.clone() else {
            return ProbeStep::Ok(CursorReadoutValue::Unavailable);
        };
        let range_source = match net.handle().block_on(HttpRangeSource::open_async(
            Arc::clone(&net),
            url,
            HttpRangeConfig::default(),
            self.cancel,
        )) {
            Ok(src) => src,
            Err(err) if err.is_cancelled() => return ProbeStep::Cancelled,
            Err(RangeOpenError::HttpStatus { code: 404, .. }) => {
                return ProbeStep::Ok(CursorReadoutValue::Nodata);
            }
            Err(_) => return ProbeStep::Ok(CursorReadoutValue::Unavailable),
        };
        if self.cancel.is_cancelled() {
            return ProbeStep::Cancelled;
        }
        let external_bands = [ExternalBandMeta {
            scale: None,
            offset: None,
            nodata: None,
            unit: Some("m".to_owned()),
        }];
        let (source, frame) = match open_remote_cog_source(
            range_source.clone(),
            &external_bands,
            &self.rt.budget,
            self.cancel,
        ) {
            Ok(opened) => opened,
            Err(_) if self.cancel.is_cancelled() => return ProbeStep::Cancelled,
            Err(_) => return ProbeStep::Ok(CursorReadoutValue::Unavailable),
        };
        let desc = source.description();
        let Some((px, py)) = frame_pixel_at(&frame, desc.width, desc.height, lat_deg, lon_deg)
        else {
            return ProbeStep::Ok(CursorReadoutValue::Nodata);
        };
        let spec = relief_stream_spec_for_band(BandKey::Index(0));
        let scale_offset = desc
            .band_info(BandKey::Index(0))
            .map_or((1.0, 0.0), |b| (b.scale, b.offset));
        let z_to_metres = resolve_vertical_to_metres(desc, BandKey::Index(0));
        let mut input = ProbeBandInput {
            label: "DEM".to_owned(),
            source: Arc::clone(&source),
            spec,
            nodata_override: NodataOverride::Source,
            range: Some(range_source),
            refresh_remote: None,
            pixel: Some((px, py)),
            scale_offset,
            nodata_class_lt_32: None,
        };
        let (window, has_unavailable) =
            match self.probe_remote_terrain_3x3(&mut input, px, py, desc.width, desc.height) {
                ProbeStep::Cancelled => return ProbeStep::Cancelled,
                ProbeStep::Ok(TerrainWindowOutcome::Nodata) => {
                    return ProbeStep::Ok(CursorReadoutValue::Nodata);
                }
                ProbeStep::Ok(TerrainWindowOutcome::Unavailable) => {
                    return ProbeStep::Ok(CursorReadoutValue::Unavailable);
                }
                ProbeStep::Ok(TerrainWindowOutcome::Window {
                    window,
                    has_unavailable,
                }) => (window, has_unavailable),
            };
        let Some(sample) = sample_terrain_from_3x3_scaled(
            &frame,
            desc.width,
            desc.height,
            px,
            py,
            window,
            z_to_metres,
        ) else {
            return ProbeStep::Ok(CursorReadoutValue::Nodata);
        };
        let resolved_vertical_label = desc
            .vertical_label_for_band(BandKey::Index(0))
            .or(vertical_label);
        ProbeStep::Ok(CursorReadoutValue::Terrain {
            elevation: sample.elevation_m,
            slope_deg: sample.slope_deg,
            aspect_deg: sample.aspect_deg,
            vertical_label: resolved_vertical_label,
            has_unavailable,
        })
    }
}

fn probe_remote_display_single_pixel(
    rt: &OverlayRuntime,
    env: &InspectRefreshEnv,
    input: &mut ProbeBandInput,
    px: u32,
    py: u32,
    ctx: &DecodeContext<'_>,
) -> ProbeStep<BandSample> {
    // Fast path: already warm in `SharedChunkCache`.
    match input.source.sample_band(input.spec, px, py, ctx) {
        Ok(BandSample::Unavailable) => {}
        Ok(other) => return ProbeStep::Ok(other),
        Err(err) if err.is_cancelled() => return ProbeStep::Cancelled,
        Err(_) => return ProbeStep::Ok(BandSample::Unavailable),
    }

    let tx = px / RASTER_TILE_SIZE;
    let ty = py / RASTER_TILE_SIZE;
    let lx = (px % RASTER_TILE_SIZE) as usize;
    let ly = (py % RASTER_TILE_SIZE) as usize;

    let mut refreshed_once = false;
    loop {
        if ctx.cancel.is_cancelled() {
            return ProbeStep::Cancelled;
        }
        let mut ranges =
            match input
                .source
                .plan_pointwise_byte_ranges(input.spec, 0, &[(tx, ty)], &rt.budget)
            {
                Ok(r) => r,
                Err(err) if err.is_cancelled() => return ProbeStep::Cancelled,
                Err(_) => return ProbeStep::Ok(BandSample::Unavailable),
            };
        if input.source.needs_display_stretch(input.nodata_override)
            && let Ok(stretch_ranges) = input.source.plan_stretch_byte_ranges(input.nodata_override)
        {
            ranges.extend(stretch_ranges);
        }

        let pin = match prefetch_ranges_with_retry(
            rt,
            env,
            input,
            &mut ranges,
            &mut refreshed_once,
            ctx.cancel,
        ) {
            PrefetchOutcome::Pinned(pin) => pin,
            PrefetchOutcome::RefreshedRetry => continue,
            PrefetchOutcome::Cancelled => return ProbeStep::Cancelled,
            PrefetchOutcome::Unavailable => return ProbeStep::Ok(BandSample::Unavailable),
        };

        let tile_res = input
            .source
            .decode_pointwise_tile(input.spec, 0, tx, ty, ctx);
        drop(pin);

        match tile_res {
            Ok(tile) => {
                if lx >= tile.valid_w() as usize || ly >= tile.valid_h() as usize {
                    return ProbeStep::Ok(BandSample::Unavailable);
                }
                let off = (ly * tile.width() as usize + lx) * 4;
                let Some(px_bytes) = tile.data().get(off..off + 4) else {
                    return ProbeStep::Ok(BandSample::Unavailable);
                };
                let rgba = [px_bytes[0], px_bytes[1], px_bytes[2], px_bytes[3]];
                return ProbeStep::Ok(if rgba[3] > 0 {
                    BandSample::Rgba(rgba)
                } else {
                    BandSample::Nodata
                });
            }
            Err(err) if err.is_cancelled() => return ProbeStep::Cancelled,
            Err(err)
                if matches!(err.http_status(), Some(401 | 403))
                    && !refreshed_once
                    && input.refresh_remote.is_some() =>
            {
                refreshed_once = true;
                if try_refresh_inspect_band(rt, env, input, ctx.cancel) {
                    continue;
                }
                return ProbeStep::Ok(BandSample::Unavailable);
            }
            Err(_) => return ProbeStep::Ok(BandSample::Unavailable),
        }
    }
}

fn try_refresh_inspect_band(
    rt: &OverlayRuntime,
    env: &InspectRefreshEnv,
    input: &mut ProbeBandInput,
    cancel: &CancelToken,
) -> bool {
    let Some(remote) = input.refresh_remote.as_ref() else {
        return false;
    };
    let Ok((range, source, _frame)) =
        refresh_remote_cog_blocking(rt, env.workspace_epoch, &env.flight_cache, remote, cancel)
    else {
        return false;
    };
    input.source = source;
    input.range = Some(range);
    true
}

/// Coordinates on-click multi-layer raster stack probes across local and remote
/// COG layers with cancellation on new click / clear / shutdown.
pub(in crate::layers) struct ClickInspector {
    next_session_id: u64,
    next_job_nonce: u64,
    active_session_id: u64,
    active_cancel: Option<CancelToken>,
    active_point: Option<GeoPoint>,
    entries: Vec<ClickInspectLayerEntry>,
    tx: Sender<InspectMsg>,
    rx: Receiver<InspectMsg>,
}

impl ClickInspector {
    pub(in crate::layers) fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            next_session_id: 1,
            next_job_nonce: 1,
            active_session_id: 0,
            active_cancel: None,
            active_point: None,
            entries: Vec::new(),
            tx,
            rx,
        }
    }

    /// Cancel any active click-inspect session and clear stored entries.
    pub(in crate::layers) fn clear(&mut self) {
        if let Some(tok) = self.active_cancel.take() {
            tok.cancel();
        }
        self.active_session_id = 0;
        self.active_point = None;
        self.entries.clear();
    }

    /// Start a new multi-layer Click-to-Inspect session at `pt`, resolving all
    /// visible covering raster layers top-to-bottom and dispatching on-click
    /// probes (`veldmap-remote-io` for remote COGs, `fast_pool` for local).
    pub(in crate::layers) fn start(
        &mut self,
        pt: GeoPoint,
        stack: &LayerStack,
        runtime: &Arc<OverlayRuntime>,
        workspace_epoch: u64,
        flight_cache: StacItemFlightCache,
        excluded_layer: Option<LayerId>,
    ) {
        self.clear();
        let session_id = self.next_session_id;
        self.next_session_id = self.next_session_id.saturating_add(1);
        let cancel = runtime.shutdown.child_token();
        self.active_session_id = session_id;
        self.active_cancel = Some(cancel.clone());
        self.active_point = Some(pt);

        let probes = resolve_all_layer_probes(stack, pt.lat, pt.lon, excluded_layer);
        self.entries = probes
            .iter()
            .map(|p| ClickInspectLayerEntry {
                readout: p.build_readout(CursorReadoutValue::Pending),
            })
            .collect();

        for (slot_idx, resolved) in probes.iter().enumerate() {
            let (layer_job, is_remote) = build_layer_probe_job(resolved, true);
            let nonce = self.next_job_nonce;
            self.next_job_nonce = self.next_job_nonce.saturating_add(1);
            let disarmed = Arc::new(AtomicBool::new(false));
            let guard = InspectSlotGuard {
                tx: self.tx.clone(),
                wakeup: Arc::clone(&runtime.wakeup),
                disarmed: Arc::clone(&disarmed),
                session_id,
                slot_idx,
                value: None,
            };
            let rt = Arc::clone(runtime);
            let job_cancel = cancel.clone();
            let env = InspectRefreshEnv {
                workspace_epoch,
                flight_cache: flight_cache.clone(),
            };
            let job = DecodeJob {
                key: DecodeJobKey::ClickInspect(nonce),
                queued_bytes: 8 * 1024,
                cancel: cancel.clone(),
                work: Box::new(move || {
                    let mut sampler = ClickInspectSampler {
                        rt: &rt,
                        env: &env,
                        cancel: &job_cancel,
                    };
                    if let Some(val) = eval_layer_probe_job(layer_job, &mut sampler) {
                        guard.resolve(val);
                    } else {
                        guard.disarmed.store(true, Ordering::Release);
                    }
                }),
            };
            let pool = runtime.pool_for_source(is_remote);
            let disarm_on_reject = Arc::clone(&disarmed);
            let submitted = runtime.try_submit_guarded(pool, job, false, move || {
                disarm_on_reject.store(true, Ordering::Release);
            });
            if !submitted && let Some(entry) = self.entries.get_mut(slot_idx) {
                entry.readout.value = CursorReadoutValue::Unavailable;
            }
        }
    }

    /// Drain completed per-layer click-inspect results. Returns `true` if any
    /// active entry updated.
    pub(in crate::layers) fn poll(&mut self) -> bool {
        let mut changed = false;
        while let Ok(msg) = self.rx.try_recv() {
            if msg.session_id != self.active_session_id {
                continue;
            }
            if let Some(entry) = self.entries.get_mut(msg.slot_idx) {
                entry.readout.value = msg.value;
                changed = true;
            }
        }
        changed
    }

    pub(in crate::layers) fn active_point(&self) -> Option<GeoPoint> {
        self.active_point
    }

    pub(in crate::layers) fn entries(&self) -> &[ClickInspectLayerEntry] {
        &self.entries
    }
}
