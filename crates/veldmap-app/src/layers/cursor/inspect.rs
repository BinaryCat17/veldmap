//! Multi-layer Click-to-Inspect raster probing with on-click remote COG
//! single-chunk `f64` / categorical / Display reads routed strictly to
//! `veldmap-remote-io` (never `fast_pool`) while keeping hover cache-only.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};

use veldmap_core::geo::GeoPoint;
use veldmap_core::sync::{CancelToken, Wakeup};
use veldmap_core::tile::{BandKey, PixelFormat, RASTER_TILE_SIZE};
use veldmap_net::StacItemFlightCache;
use veldmap_raster::{
    BandSample, ChunkCachePolicy, DecodeContext, DecodeJob, DecodeJobKey, PixelRect,
    RegionChunkValues,
};

use super::super::LayerId;
use super::super::eval::{
    EvalRuntimeCtx, QaEvalSample, QaMaskConfig, QaPixelSample, RemoteRetryFailure,
    expand_pixel_rect, frame_pixel_at, gather_3x3_window, open_dem_mosaic_geocell_url,
};
use super::super::mosaic::SceneProvenance;
use super::super::runtime::OverlayRuntime;
use super::super::stack::LayerStack;
use super::resolve::resolve_all_layer_probes;
use super::sample::{
    ProbeBandInput, ProbeSampler, ProbeStep, TerrainJobSource, TerrainWindowOutcome,
    build_layer_probe_job, eval_layer_probe_job, eval_open_terrain, is_lossless_in_chunk_cache,
    sample_local_terrain_3x3, sample_qa_neighborhood_via_sample_band,
    sample_terrain_3x3_via_sample_band,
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

/// Probe one pixel of `input` on click:
/// - Local rasters use `RasterSource::sample_band` (native-`f64` for
///   `U32`/`I32`/`F64` scientific bands).
/// - Remote lossless scientific (`U8`/`I8`/`U16`/`I16`/`F16`/`F32`),
///   categorical, and Display COGs fast-path warm `SharedChunkCache` entries
///   via `sample_band` before issuing single-chunk/tile HTTP Range prefetches
///   on `veldmap-remote-io` (with 1-retry STAC `401`/`403` refresh).
/// - Remote `U32`/`I32`/`F64` scientific COGs read exact native `f64`
///   `{ raw, physical }` directly from the base IFD via
///   `sample_pixel_exact_with_retry` / `sample_band_exact`.
fn probe_band_on_click(
    eval_ctx: &EvalRuntimeCtx,
    input: &mut ProbeBandInput,
    cancel: &CancelToken,
) -> ProbeStep<BandSample> {
    if cancel.is_cancelled() {
        return ProbeStep::Cancelled;
    }
    let Some((px, py)) = input.pixel else {
        return ProbeStep::Ok(BandSample::Nodata);
    };
    let ctx = eval_ctx
        .runtime()
        .decode_context_with_nodata(cancel, input.managed.nodata_override);
    if !input.managed.source.is_remote() {
        return match input
            .managed
            .source
            .sample_band(input.managed.spec, px, py, &ctx)
        {
            Ok(sample) => ProbeStep::Ok(sample),
            Err(err) if err.is_cancelled() => ProbeStep::Cancelled,
            Err(_) => ProbeStep::Ok(BandSample::Unavailable),
        };
    }

    match input.managed.spec.format {
        PixelFormat::R32Float | PixelFormat::R8Uint | PixelFormat::R16Uint => {
            probe_remote_region_single_pixel(eval_ctx, input, px, py, &ctx)
        }
        PixelFormat::Rgba8UnormSrgb => {
            probe_remote_display_single_pixel(eval_ctx, input, px, py, &ctx)
        }
    }
}

fn probe_remote_region_single_pixel(
    eval_ctx: &EvalRuntimeCtx,
    input: &mut ProbeBandInput,
    px: u32,
    py: u32,
    ctx: &DecodeContext<'_>,
) -> ProbeStep<BandSample> {
    // Fast path for lossless scientific/categorical COGs already warm in
    // `SharedChunkCache` (avoids unnecessary HTTP GETs after RangeBlockPool
    // eviction or presigned URL expiry while keeping U32/I32/F64 native f64).
    if is_lossless_in_chunk_cache(input) {
        match input
            .managed
            .source
            .sample_band_base_cached(input.managed.spec, px, py, ctx)
        {
            Ok(BandSample::Unavailable) => {}
            Ok(other) => return ProbeStep::Ok(other),
            Err(err) if err.is_cancelled() => return ProbeStep::Cancelled,
            Err(_) => {}
        }
    }

    match input
        .managed
        .sample_pixel_exact_with_retry(eval_ctx, px, py, ctx)
    {
        Ok(sample) => ProbeStep::Ok(sample),
        Err(RemoteRetryFailure::Cancelled) => ProbeStep::Cancelled,
        Err(RemoteRetryFailure::Failed(_)) => ProbeStep::Ok(BandSample::Unavailable),
    }
}

struct ClickInspectSampler<'a> {
    eval_ctx: &'a EvalRuntimeCtx,
    cancel: &'a CancelToken,
    resolved_pixel: Option<(u32, u32)>,
    resolved_pixel_size_m: Option<(f64, f64)>,
}

impl ClickInspectSampler<'_> {
    /// Probe a `3×3` elevation neighborhood on click for a remote COG using a
    /// single batched `ManagedBandSource::read_region_chunks_with_retry` pass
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
                self.eval_ctx.runtime(),
                input,
                px,
                py,
                width,
                height,
                false,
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

        let rect = PixelRect::neighborhood_3x3(px, py, width, height);
        let ctx = self
            .eval_ctx
            .runtime()
            .decode_context_with_nodata(self.cancel, input.managed.nodata_override);

        let chunks = match input.managed.read_region_chunks_with_retry(
            self.eval_ctx,
            rect,
            ChunkCachePolicy::ReadWrite,
            &ctx,
        ) {
            Ok(chunks) if chunks.is_empty() => return ProbeStep::Ok(TerrainWindowOutcome::Nodata),
            Ok(chunks)
                if !chunks
                    .iter()
                    .all(|c| matches!(c.values, RegionChunkValues::ScalarF64(_))) =>
            {
                return ProbeStep::Ok(TerrainWindowOutcome::Unavailable);
            }
            Ok(chunks) => chunks,
            Err(RemoteRetryFailure::Cancelled) => return ProbeStep::Cancelled,
            Err(RemoteRetryFailure::Failed(_)) => {
                return ProbeStep::Ok(TerrainWindowOutcome::Unavailable);
            }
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
        probe_band_on_click(self.eval_ctx, input, self.cancel)
    }

    fn sample_qa_neighborhood(
        &mut self,
        input: &mut ProbeBandInput,
        qa_mask: &QaMaskConfig,
    ) -> ProbeStep<QaEvalSample> {
        if self.cancel.is_cancelled() {
            return ProbeStep::Cancelled;
        }
        let Some((px, py)) = input.pixel else {
            return ProbeStep::Ok(QaEvalSample::default());
        };
        if !input.managed.source.is_remote() {
            return sample_qa_neighborhood_via_sample_band(
                self.eval_ctx.runtime(),
                input,
                qa_mask,
                false,
                self.cancel,
            );
        }
        if is_lossless_in_chunk_cache(input) {
            match sample_qa_neighborhood_via_sample_band(
                self.eval_ctx.runtime(),
                input,
                qa_mask,
                false,
                self.cancel,
            ) {
                ProbeStep::Cancelled => return ProbeStep::Cancelled,
                ProbeStep::Ok(eval) if !eval.any_unavailable() => return ProbeStep::Ok(eval),
                ProbeStep::Ok(_) => {}
            }
        }
        let (w, h) = (input.managed.width(), input.managed.height());
        let pad = u32::from(qa_mask.effective_dilation_px());
        let rect = expand_pixel_rect(PixelRect::new(px, py, 1, 1), pad, w, h);
        let ctx = self
            .eval_ctx
            .runtime()
            .decode_context_with_nodata(self.cancel, input.managed.nodata_override);
        let chunks = match input.managed.read_region_chunks_with_retry(
            self.eval_ctx,
            rect,
            ChunkCachePolicy::ReadWrite,
            &ctx,
        ) {
            Ok(chunks) if chunks.is_empty() => return ProbeStep::Ok(QaEvalSample::default()),
            Ok(chunks) => chunks,
            Err(RemoteRetryFailure::Cancelled) => return ProbeStep::Cancelled,
            Err(RemoteRetryFailure::Failed(_)) => {
                return ProbeStep::Ok(QaEvalSample {
                    center_value: None,
                    masked_by: None,
                    center_unavailable: true,
                    neighbor_unavailable: false,
                });
            }
        };
        let maskable_nd = input.qa_maskable_nodata;
        let eval = qa_mask
            .eval_neighborhood(px, py, w, h, |nx, ny| {
                let Some(chunk) = chunks.iter().find(|c| c.rect.contains(nx, ny)) else {
                    return QaPixelSample::Nodata;
                };
                match chunk.sample_u16_raw(nx, ny).map(u32::from).or(maskable_nd) {
                    Some(v) => QaPixelSample::Value(v),
                    None => QaPixelSample::Nodata,
                }
            })
            .unwrap_or_default();
        ProbeStep::Ok(eval)
    }

    fn sample_terrain(
        &mut self,
        source: TerrainJobSource,
        vertical_label: Option<String>,
    ) -> ProbeStep<CursorReadoutValue> {
        let (input, frame, width, height, z_to_metres, resolved_label) = match source {
            TerrainJobSource::Open {
                input,
                frame,
                width,
                height,
                z_to_metres,
            } => (*input, frame, width, height, z_to_metres, vertical_label),
            TerrainJobSource::LazyGeocellUrl {
                url,
                lat_deg,
                lon_deg,
            } => {
                let band_spec =
                    match open_dem_mosaic_geocell_url(self.eval_ctx.runtime(), &url, self.cancel) {
                        Ok(Some(spec)) => spec,
                        Ok(None) => return ProbeStep::Ok(CursorReadoutValue::Nodata),
                        Err(_) if self.cancel.is_cancelled() => return ProbeStep::Cancelled,
                        Err(_) => return ProbeStep::Ok(CursorReadoutValue::Unavailable),
                    };
                let (width, height) = (band_spec.width(), band_spec.height());
                let Some((px, py)) =
                    frame_pixel_at(&band_spec.frame, width, height, lat_deg, lon_deg)
                else {
                    return ProbeStep::Ok(CursorReadoutValue::Nodata);
                };
                self.resolved_pixel = Some((px, py));
                self.resolved_pixel_size_m = band_spec.frame.pixel_size_m(width, height);
                let desc = band_spec.managed.source.description();
                let resolved_label = desc
                    .vertical_label_for_band(BandKey::Index(0))
                    .or(vertical_label);
                let input = ProbeBandInput {
                    label: "DEM".to_owned(),
                    managed: band_spec.managed,
                    fingerprint_hex: String::new(),
                    max_level: 0,
                    pixel: Some((px, py)),
                    value_scale: 1.0,
                    qa_maskable_nodata: None,
                };
                (
                    input,
                    band_spec.frame,
                    width,
                    height,
                    band_spec.vertical_to_metres,
                    resolved_label,
                )
            }
        };
        eval_open_terrain(
            input,
            &frame,
            width,
            height,
            z_to_metres,
            resolved_label,
            |inp, px, py, w, h| {
                if !inp.managed.source.is_remote() {
                    sample_local_terrain_3x3(
                        self.eval_ctx.runtime(),
                        inp,
                        px,
                        py,
                        w,
                        h,
                        self.cancel,
                    )
                } else {
                    self.probe_remote_terrain_3x3(inp, px, py, w, h)
                }
            },
        )
    }
}

fn probe_remote_display_single_pixel(
    eval_ctx: &EvalRuntimeCtx,
    input: &mut ProbeBandInput,
    px: u32,
    py: u32,
    ctx: &DecodeContext<'_>,
) -> ProbeStep<BandSample> {
    // Fast path: already warm at base IFD 0 in `SharedChunkCache`.
    match input
        .managed
        .source
        .sample_band_base_cached(input.managed.spec, px, py, ctx)
    {
        Ok(BandSample::Unavailable) => {}
        Ok(other) => return ProbeStep::Ok(other),
        Err(err) if err.is_cancelled() => return ProbeStep::Cancelled,
        Err(_) => return ProbeStep::Ok(BandSample::Unavailable),
    }

    let tx = px / RASTER_TILE_SIZE;
    let ty = py / RASTER_TILE_SIZE;
    let lx = (px % RASTER_TILE_SIZE) as usize;
    let ly = (py % RASTER_TILE_SIZE) as usize;

    match input
        .managed
        .decode_pointwise_tile_with_retry(eval_ctx, 0, tx, ty, ctx)
    {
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
            let eval_ctx =
                EvalRuntimeCtx::new(workspace_epoch, flight_cache.clone(), Arc::clone(runtime));
            let job_cancel = cancel.clone();
            let job = DecodeJob {
                key: DecodeJobKey::ClickInspect(nonce),
                priority: veldmap_core::tile::TilePriority::default(),
                queued_bytes: 8 * 1024,
                cancel: cancel.clone(),
                work: Box::new(move || {
                    let mut sampler = ClickInspectSampler {
                        eval_ctx: &eval_ctx,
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
