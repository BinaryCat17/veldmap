//! Multi-layer Click-to-Inspect raster probing with on-click remote COG
//! single-chunk `f64` / categorical / Display reads routed strictly to
//! `veldmap-remote-io` (never `fast_pool`) while keeping hover cache-only.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};

use veldmap_core::geo::GeoPoint;
use veldmap_core::io::IoError;
use veldmap_core::sync::{CancelToken, Wakeup};
use veldmap_core::tile::{BandKey, NodataOverride, PixelFormat, RASTER_TILE_SIZE};
use veldmap_net::StacItemFlightCache;
use veldmap_raster::{
    BandSample, ChunkCachePolicy, DecodeContext, DecodeJob, DecodeJobKey, PixelRect, PrefetchPlan,
    RegionChunk, RegionChunkValues,
};

use super::super::LayerId;
use super::super::eval::{
    EvalRemoteError, RemoteRetryFailure, frame_pixel_at, gather_3x3_window,
    open_dem_mosaic_geocell_url, refresh_remote_cog_blocking, with_remote_retry,
};
use super::super::mosaic::SceneProvenance;
use super::super::runtime::OverlayRuntime;
use super::super::stack::LayerStack;
use super::resolve::resolve_all_layer_probes;
use super::sample::{
    ProbeBandInput, ProbeSampler, ProbeStep, TerrainWindowOutcome, build_layer_probe_job,
    eval_layer_probe_job, is_lossless_in_chunk_cache, sample_local_terrain_3x3,
    sample_terrain_3x3_via_sample_band, terrain_readout_from_window,
};
use super::{CursorReadout, CursorReadoutValue, CursorSwipeFilter};

/// One raster layer row inside the Click-to-Inspect popover.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ClickInspectLayerEntry {
    pub(crate) layer_id: LayerId,
    pub(crate) supports_scalar_time_series: bool,
    pub(crate) readout: CursorReadout,
}

struct InspectMsg {
    session_id: u64,
    slot_idx: usize,
    value: CursorReadoutValue,
    pixel: Option<(u32, u32)>,
    source_pixel_size_m: Option<(f64, f64)>,
    provenance: Option<SceneProvenance>,
}

struct InspectSlotGuard {
    tx: Sender<InspectMsg>,
    wakeup: Wakeup,
    disarmed: Arc<AtomicBool>,
    session_id: u64,
    slot_idx: usize,
    value: Option<CursorReadoutValue>,
    pixel: Option<(u32, u32)>,
    source_pixel_size_m: Option<(f64, f64)>,
    provenance: Option<SceneProvenance>,
}

impl InspectSlotGuard {
    fn resolve(
        mut self,
        value: CursorReadoutValue,
        pixel: Option<(u32, u32)>,
        source_pixel_size_m: Option<(f64, f64)>,
        provenance: Option<SceneProvenance>,
    ) {
        self.value = Some(value);
        self.pixel = pixel;
        self.source_pixel_size_m = source_pixel_size_m;
        self.provenance = provenance;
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
            pixel: self.pixel,
            source_pixel_size_m: self.source_pixel_size_m,
            provenance: self.provenance.take(),
        });
        (self.wakeup)();
    }
}

struct InspectRefreshEnv {
    workspace_epoch: u64,
    flight_cache: StacItemFlightCache,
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
    let res = with_remote_retry(
        input,
        ctx.cancel,
        |i| i.refresh_remote.is_some(),
        &mut refreshed_once,
        |i| -> Result<Option<RegionChunk>, EvalRemoteError> {
            let plans = i
                .source
                .plan_region_chunks(i.spec, PixelRect::new(px, py, 1, 1))?;
            let Some(plan) = plans.first() else {
                return Ok(None);
            };
            let pin = if let (Some(prefetcher), Some(net)) = (i.prefetcher.as_ref(), rt.net()) {
                let safe_cap = prefetcher.safe_batch_cap_bytes();
                prefetcher.prefetch_blocking(
                    &net,
                    plan.prefetch.clone(),
                    0,
                    Some(safe_cap),
                    ctx.cancel,
                )?
            } else {
                None
            };
            let read_res = i.source.read_region_chunk(
                i.spec,
                plan.chunk_index,
                ChunkCachePolicy::ReadWrite,
                ctx,
            );
            drop(pin);
            Ok(Some(read_res?))
        },
        |i| try_refresh_inspect_band(rt, env, i, ctx.cancel),
    );

    match res {
        Ok(Some(chunk)) => match &chunk.values {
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
                ProbeStep::Ok(BandSample::Scalar { raw, physical })
            }
            RegionChunkValues::CategoricalU16 { nodata, .. } => {
                if let Some(cls) = chunk.sample_u16_raw(px, py)
                    && *nodata != Some(u32::from(cls))
                {
                    ProbeStep::Ok(BandSample::Categorical(u32::from(cls)))
                } else {
                    ProbeStep::Ok(BandSample::Nodata)
                }
            }
        },
        Ok(None) => ProbeStep::Ok(BandSample::Nodata),
        Err(RemoteRetryFailure::Cancelled) => ProbeStep::Cancelled,
        Err(RemoteRetryFailure::Failed(_)) => ProbeStep::Ok(BandSample::Unavailable),
    }
}

struct ClickInspectSampler<'a> {
    rt: &'a OverlayRuntime,
    env: &'a InspectRefreshEnv,
    cancel: &'a CancelToken,
    resolved_pixel: Option<(u32, u32)>,
    resolved_pixel_size_m: Option<(f64, f64)>,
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

        enum TerrainChunksOutcome {
            Nodata,
            Unavailable,
            Chunks(Vec<RegionChunk>),
        }

        let mut refreshed_once = false;
        let res = with_remote_retry(
            input,
            self.cancel,
            |i| i.refresh_remote.is_some(),
            &mut refreshed_once,
            |i| -> Result<TerrainChunksOutcome, EvalRemoteError> {
                let plans = i.source.plan_region_chunks(i.spec, rect)?;
                if plans.is_empty() {
                    return Ok(TerrainChunksOutcome::Nodata);
                }
                let mut combined_plan = PrefetchPlan::None;
                for p in &plans {
                    combined_plan.extend(p.prefetch.clone());
                }
                let pin =
                    if let (Some(prefetcher), Some(net)) = (i.prefetcher.as_ref(), self.rt.net()) {
                        let safe_cap = prefetcher.safe_batch_cap_bytes();
                        prefetcher.prefetch_blocking(
                            &net,
                            combined_plan,
                            0,
                            Some(safe_cap),
                            self.cancel,
                        )?
                    } else {
                        None
                    };
                let mut chunks = Vec::with_capacity(plans.len());
                for plan in &plans {
                    if self.cancel.is_cancelled() {
                        drop(pin);
                        return Err(EvalRemoteError::Io(IoError::Cancelled));
                    }
                    let chunk = i.source.read_region_chunk(
                        i.spec,
                        plan.chunk_index,
                        ChunkCachePolicy::ReadWrite,
                        &ctx,
                    )?;
                    if !matches!(chunk.values, RegionChunkValues::ScalarF64(_)) {
                        drop(pin);
                        return Ok(TerrainChunksOutcome::Unavailable);
                    }
                    chunks.push(chunk);
                }
                drop(pin);
                Ok(TerrainChunksOutcome::Chunks(chunks))
            },
            |i| try_refresh_inspect_band(self.rt, self.env, i, self.cancel),
        );

        let chunks = match res {
            Ok(TerrainChunksOutcome::Chunks(chunks)) => chunks,
            Ok(TerrainChunksOutcome::Nodata) => return ProbeStep::Ok(TerrainWindowOutcome::Nodata),
            Ok(TerrainChunksOutcome::Unavailable) | Err(RemoteRetryFailure::Failed(_)) => {
                return ProbeStep::Ok(TerrainWindowOutcome::Unavailable);
            }
            Err(RemoteRetryFailure::Cancelled) => return ProbeStep::Cancelled,
        };
        let window = gather_3x3_window(px, py, width, height, |nx, ny| {
            chunks.iter().find_map(|c| c.sample_f64(nx, ny))
        });
        if window[1][1].is_none() {
            ProbeStep::Ok(TerrainWindowOutcome::Nodata)
        } else {
            ProbeStep::Ok(TerrainWindowOutcome::Window {
                window,
                has_unavailable: false,
            })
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
        let band_spec = match open_dem_mosaic_geocell_url(self.rt, url, self.cancel) {
            Ok(Some(spec)) => spec,
            Ok(None) => return ProbeStep::Ok(CursorReadoutValue::Nodata),
            Err(_) if self.cancel.is_cancelled() => return ProbeStep::Cancelled,
            Err(_) => return ProbeStep::Ok(CursorReadoutValue::Unavailable),
        };
        let desc = band_spec.source.description();
        let Some((px, py)) =
            frame_pixel_at(&band_spec.frame, desc.width, desc.height, lat_deg, lon_deg)
        else {
            return ProbeStep::Ok(CursorReadoutValue::Nodata);
        };
        self.resolved_pixel = Some((px, py));
        self.resolved_pixel_size_m = band_spec.frame.pixel_size_m(desc.width, desc.height);
        let scale_offset = desc
            .band_info(BandKey::Index(0))
            .map_or((1.0, 0.0), |b| (b.scale, b.offset));
        let mut input = ProbeBandInput {
            label: "DEM".to_owned(),
            source: Arc::clone(&band_spec.source),
            spec: band_spec.spec,
            nodata_override: NodataOverride::Source,
            prefetcher: band_spec.prefetcher,
            refresh_remote: None,
            pixel: Some((px, py)),
            scale_offset,
            value_scale: 1.0,
            qa_maskable_nodata: None,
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
        let resolved_vertical_label = desc
            .vertical_label_for_band(BandKey::Index(0))
            .or(vertical_label);
        ProbeStep::Ok(terrain_readout_from_window(
            &band_spec.frame,
            desc.width,
            desc.height,
            px,
            py,
            window,
            band_spec.vertical_to_metres,
            resolved_vertical_label,
            has_unavailable,
        ))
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
    let res = with_remote_retry(
        input,
        ctx.cancel,
        |i| i.refresh_remote.is_some(),
        &mut refreshed_once,
        |i| -> Result<_, EvalRemoteError> {
            let mut plan = i
                .source
                .plan_pointwise_prefetch(i.spec, 0, &[(tx, ty)], &rt.budget)?;
            if i.source.needs_display_stretch(i.nodata_override)
                && let Ok(stretch_plan) = i.source.plan_stretch_prefetch(i.nodata_override)
            {
                plan.extend(stretch_plan);
            }
            let pin = if let (Some(prefetcher), Some(net)) = (i.prefetcher.as_ref(), rt.net()) {
                let safe_cap = prefetcher.safe_batch_cap_bytes();
                prefetcher.prefetch_blocking(&net, plan, 0, Some(safe_cap), ctx.cancel)?
            } else {
                None
            };
            let tile_res = i.source.decode_pointwise_tile(i.spec, 0, tx, ty, ctx);
            drop(pin);
            Ok(tile_res?)
        },
        |i| try_refresh_inspect_band(rt, env, i, ctx.cancel),
    );

    match res {
        Ok(tile) => {
            if lx >= tile.valid_w() as usize || ly >= tile.valid_h() as usize {
                return ProbeStep::Ok(BandSample::Unavailable);
            }
            let off = (ly * tile.width() as usize + lx) * 4;
            let Some(px_bytes) = tile.data().get(off..off + 4) else {
                return ProbeStep::Ok(BandSample::Unavailable);
            };
            let rgba = [px_bytes[0], px_bytes[1], px_bytes[2], px_bytes[3]];
            ProbeStep::Ok(if rgba[3] > 0 {
                BandSample::Rgba(rgba)
            } else {
                BandSample::Nodata
            })
        }
        Err(RemoteRetryFailure::Cancelled) => ProbeStep::Cancelled,
        Err(RemoteRetryFailure::Failed(_)) => ProbeStep::Ok(BandSample::Unavailable),
    }
}

fn try_refresh_inspect_band(
    rt: &OverlayRuntime,
    env: &InspectRefreshEnv,
    input: &mut ProbeBandInput,
    cancel: &CancelToken,
) -> Result<(), String> {
    let remote = input
        .refresh_remote
        .as_ref()
        .ok_or_else(|| "remote asset has no STAC refresh metadata".to_owned())?;
    let (prefetcher, source, _frame) =
        refresh_remote_cog_blocking(rt, env.workspace_epoch, &env.flight_cache, remote, cancel)?;
    input.source = source;
    input.prefetcher = Some(prefetcher);
    Ok(())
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
        swipe_filter: Option<CursorSwipeFilter>,
    ) {
        self.clear();
        let session_id = self.next_session_id;
        self.next_session_id = self.next_session_id.saturating_add(1);
        let cancel = runtime.shutdown.child_token();
        self.active_session_id = session_id;
        self.active_cancel = Some(cancel.clone());
        self.active_point = Some(pt);

        let probes = resolve_all_layer_probes(stack, pt.lat, pt.lon, swipe_filter);
        self.entries = probes
            .iter()
            .map(|p| ClickInspectLayerEntry {
                layer_id: p.layer_id,
                supports_scalar_time_series: p.supports_scalar_time_series,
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
                pixel: None,
                source_pixel_size_m: None,
                provenance: None,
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
                        resolved_pixel: None,
                        resolved_pixel_size_m: None,
                    };
                    if let Some(evaluated) = eval_layer_probe_job(layer_job, &mut sampler) {
                        guard.resolve(
                            evaluated.value,
                            evaluated.pixel.or(sampler.resolved_pixel),
                            sampler.resolved_pixel_size_m,
                            evaluated.provenance,
                        );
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
                if let Some(px) = msg.pixel {
                    entry.readout.pixel = Some(px);
                }
                if let Some(gsd) = msg.source_pixel_size_m {
                    entry.readout.source_pixel_size_m = Some(gsd);
                }
                if let Some(prov) = msg.provenance {
                    entry.readout.provenance = Some(prov);
                }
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
