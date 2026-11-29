//! Multi-layer Click-to-Inspect raster probing with on-click remote COG
//! single-chunk `f64` / categorical / Display reads routed strictly to
//! `veldmap-remote-io` (never `fast_pool`) while keeping hover cache-only.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};

use veldmap_core::geo::GeoPoint;
use veldmap_core::sync::{CancelToken, Wakeup};
use veldmap_core::tile::{NodataOverride, PixelFormat, RASTER_TILE_SIZE, TileStreamSpec};
use veldmap_net::{HttpRangeSource, RANGE_BLOCK_SIZE, StacItemFlightCache};
use veldmap_raster::{
    BandSample, ChunkCachePolicy, DEFAULT_COALESCE_GAP_BYTES, DEFAULT_COALESCE_MAX_SPAN_BYTES,
    DecodeContext, DecodeJob, DecodeJobKey, PixelRect, RasterSource, RegionChunkValues,
    aligned_block_footprint_bytes, coalesce_byte_ranges,
};

use crate::band_math::BandMathFormula;
use crate::colormap::{CategoricalPaletteId, sentinel2_scl_class_name};

use super::super::LayerId;
use super::super::RemoteCogSourceSpec;
use super::super::asset::RasterAsset;
use super::super::band_math::{
    BandChannelSample, BandMathLayerData, BandMathReadout, is_scl_class_masked,
    scl_cpu_maskable_nodata_class,
};
use super::super::eval::{
    EvalPixelOutcome, SclMaskConfig, eval_scalar_from_samples, eval_temporal_delta,
    refresh_remote_cog_blocking,
};
use super::super::runtime::OverlayRuntime;
use super::super::stack::LayerStack;
use super::super::timeline::TimelineEpochContent;
use super::resolve::{
    ProbeTarget, ResolvedProbe, ResolvedProbeTarget, asset_pixel_at, content_is_remote,
    resolve_all_layer_probes,
};
use super::{CursorReadout, CursorReadoutValue, DiffEpochSample, TemporalDiffReadout};

/// One raster layer row inside the Click-to-Inspect popover.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ClickInspectLayerEntry {
    pub(crate) layer_id: LayerId,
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

#[derive(Clone)]
struct InspectBandInput {
    label: String,
    source: Arc<dyn RasterSource>,
    spec: TileStreamSpec,
    nodata_override: NodataOverride,
    range: Option<HttpRangeSource>,
    refresh_remote: Option<RemoteCogSourceSpec>,
    pixel: Option<(u32, u32)>,
    scale_offset: (f64, f64),
    nodata_class_lt_32: Option<u16>,
}

impl InspectBandInput {
    fn from_asset(asset: &RasterAsset, pixel: Option<(u32, u32)>, is_scl: bool) -> Self {
        let spec = asset.meta().spec;
        let nodata_class_lt_32 = is_scl
            .then(|| scl_cpu_maskable_nodata_class(asset))
            .flatten();
        let refresh_remote = asset.remote_meta().and_then(|m| m.to_refresh_remote_spec());
        Self {
            label: asset.label().to_owned(),
            source: Arc::clone(asset.source()),
            spec,
            nodata_override: if is_scl {
                NodataOverride::Source
            } else {
                asset.nodata_override()
            },
            range: asset.remote_range().cloned(),
            refresh_remote,
            pixel,
            scale_offset: asset.band_scale_offset(),
            nodata_class_lt_32,
        }
    }
}

struct InspectRefreshEnv {
    workspace_epoch: u64,
    flight_cache: StacItemFlightCache,
}

enum InspectStep<T> {
    Ok(T),
    Cancelled,
}

/// Probe one pixel of `input` on click:
/// - Local rasters use `RasterSource::sample_band` (already native-`f64` for
///   `U32`/`I32`/`F64` scientific bands).
/// - Remote scientific/categorical COGs plan the single base-IFD chunk
///   (`PixelRect::new(px, py, 1, 1)`), prefetch its byte range(s) via
///   `HttpRangeSource::prefetch_ranges_async` on `veldmap-remote-io` (with
///   1-retry STAC `401`/`403` refresh), and decode via `read_region_chunk`
///   (`ChunkCachePolicy::ReadWrite`) for exact native-`f64` / `u16` values.
/// - Remote Display RGBA COGs try cache-only `sample_band` first and fall back
///   to single-tile level-0 prefetch + `decode_pointwise_tile`.
fn probe_band_on_click(
    rt: &OverlayRuntime,
    env: &InspectRefreshEnv,
    input: &mut InspectBandInput,
    cancel: &CancelToken,
) -> InspectStep<BandSample> {
    if cancel.is_cancelled() {
        return InspectStep::Cancelled;
    }
    let Some((px, py)) = input.pixel else {
        return InspectStep::Ok(BandSample::Nodata);
    };
    let ctx = rt.decode_context_with_nodata(cancel, input.nodata_override);
    if !input.source.is_remote() {
        return match input.source.sample_band(input.spec, px, py, &ctx) {
            Ok(sample) => InspectStep::Ok(sample),
            Err(err) if err.is_cancelled() => InspectStep::Cancelled,
            Err(_) => InspectStep::Ok(BandSample::Unavailable),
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
    input: &mut InspectBandInput,
    px: u32,
    py: u32,
    ctx: &DecodeContext<'_>,
) -> InspectStep<BandSample> {
    let mut refreshed_once = false;
    loop {
        if ctx.cancel.is_cancelled() {
            return InspectStep::Cancelled;
        }
        let plans = match input
            .source
            .plan_region_chunks(input.spec, PixelRect::new(px, py, 1, 1))
        {
            Ok(p) => p,
            Err(err) if err.is_cancelled() => return InspectStep::Cancelled,
            Err(_) => return InspectStep::Ok(BandSample::Unavailable),
        };
        let Some(plan) = plans.first() else {
            return InspectStep::Ok(BandSample::Nodata);
        };

        let mut pin = None;
        if let (Some(range_src), Some(net)) = (input.range.as_ref(), rt.net.as_ref()) {
            let mut ranges = plan.byte_ranges.clone();
            coalesce_byte_ranges(
                &mut ranges,
                DEFAULT_COALESCE_GAP_BYTES,
                DEFAULT_COALESCE_MAX_SPAN_BYTES,
            );
            let pairs: Vec<(u64, u64)> = ranges.iter().map(|r| (r.offset, r.len)).collect();
            let footprint = aligned_block_footprint_bytes(&ranges, RANGE_BLOCK_SIZE);
            if !pairs.is_empty() && footprint <= range_src.prefetch_budget_cap_bytes() {
                match net
                    .handle()
                    .block_on(range_src.prefetch_ranges_async(&pairs, ctx.cancel))
                {
                    Ok(p) => pin = Some(p),
                    Err(err) if err.is_cancelled() => return InspectStep::Cancelled,
                    Err(err)
                        if matches!(err.http_status(), Some(401 | 403))
                            && !refreshed_once
                            && input.refresh_remote.is_some() =>
                    {
                        refreshed_once = true;
                        if try_refresh_inspect_band(rt, env, input, ctx.cancel) {
                            continue;
                        }
                        return InspectStep::Ok(BandSample::Unavailable);
                    }
                    Err(_) => return InspectStep::Ok(BandSample::Unavailable),
                }
            }
        }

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
                        return InspectStep::Ok(BandSample::Nodata);
                    };
                    let (scale, offset) = input.scale_offset;
                    let raw = if scale.abs() > 1e-18 {
                        (physical - offset) / scale
                    } else {
                        physical
                    };
                    return InspectStep::Ok(BandSample::Scalar { raw, physical });
                }
                RegionChunkValues::CategoricalU16 { nodata, .. } => {
                    if let Some(cls) = chunk.sample_u16_raw(px, py)
                        && *nodata != Some(u32::from(cls))
                    {
                        return InspectStep::Ok(BandSample::Categorical(cls));
                    }
                    return InspectStep::Ok(BandSample::Nodata);
                }
            },
            Err(err) if err.is_cancelled() => return InspectStep::Cancelled,
            Err(err)
                if matches!(err.http_status(), Some(401 | 403))
                    && !refreshed_once
                    && input.refresh_remote.is_some() =>
            {
                refreshed_once = true;
                if try_refresh_inspect_band(rt, env, input, ctx.cancel) {
                    continue;
                }
                return InspectStep::Ok(BandSample::Unavailable);
            }
            Err(_) => return InspectStep::Ok(BandSample::Unavailable),
        }
    }
}

fn probe_remote_display_single_pixel(
    rt: &OverlayRuntime,
    env: &InspectRefreshEnv,
    input: &mut InspectBandInput,
    px: u32,
    py: u32,
    ctx: &DecodeContext<'_>,
) -> InspectStep<BandSample> {
    // Fast path: already warm in `SharedChunkCache`.
    match input.source.sample_band(input.spec, px, py, ctx) {
        Ok(BandSample::Unavailable) => {}
        Ok(other) => return InspectStep::Ok(other),
        Err(err) if err.is_cancelled() => return InspectStep::Cancelled,
        Err(_) => return InspectStep::Ok(BandSample::Unavailable),
    }

    let tx = px / RASTER_TILE_SIZE;
    let ty = py / RASTER_TILE_SIZE;
    let lx = (px % RASTER_TILE_SIZE) as usize;
    let ly = (py % RASTER_TILE_SIZE) as usize;

    let mut refreshed_once = false;
    loop {
        if ctx.cancel.is_cancelled() {
            return InspectStep::Cancelled;
        }
        let mut ranges =
            match input
                .source
                .plan_pointwise_byte_ranges(input.spec, 0, &[(tx, ty)], &rt.budget)
            {
                Ok(r) => r,
                Err(err) if err.is_cancelled() => return InspectStep::Cancelled,
                Err(_) => return InspectStep::Ok(BandSample::Unavailable),
            };
        if input.source.needs_display_stretch(input.nodata_override)
            && let Ok(stretch_ranges) = input.source.plan_stretch_byte_ranges(input.nodata_override)
        {
            ranges.extend(stretch_ranges);
        }
        coalesce_byte_ranges(
            &mut ranges,
            DEFAULT_COALESCE_GAP_BYTES,
            DEFAULT_COALESCE_MAX_SPAN_BYTES,
        );

        let mut pin = None;
        if let (Some(range_src), Some(net)) = (input.range.as_ref(), rt.net.as_ref()) {
            let pairs: Vec<(u64, u64)> = ranges.iter().map(|r| (r.offset, r.len)).collect();
            let footprint = aligned_block_footprint_bytes(&ranges, RANGE_BLOCK_SIZE);
            if !pairs.is_empty() && footprint <= range_src.prefetch_budget_cap_bytes() {
                match net
                    .handle()
                    .block_on(range_src.prefetch_ranges_async(&pairs, ctx.cancel))
                {
                    Ok(p) => pin = Some(p),
                    Err(err) if err.is_cancelled() => return InspectStep::Cancelled,
                    Err(err)
                        if matches!(err.http_status(), Some(401 | 403))
                            && !refreshed_once
                            && input.refresh_remote.is_some() =>
                    {
                        refreshed_once = true;
                        if try_refresh_inspect_band(rt, env, input, ctx.cancel) {
                            continue;
                        }
                        return InspectStep::Ok(BandSample::Unavailable);
                    }
                    Err(_) => return InspectStep::Ok(BandSample::Unavailable),
                }
            }
        }

        let tile_res = input
            .source
            .decode_pointwise_tile(input.spec, 0, tx, ty, ctx);
        drop(pin);

        match tile_res {
            Ok(tile) => {
                if lx >= tile.valid_w() as usize || ly >= tile.valid_h() as usize {
                    return InspectStep::Ok(BandSample::Unavailable);
                }
                let off = (ly * tile.width() as usize + lx) * 4;
                let Some(px_bytes) = tile.data().get(off..off + 4) else {
                    return InspectStep::Ok(BandSample::Unavailable);
                };
                let rgba = [px_bytes[0], px_bytes[1], px_bytes[2], px_bytes[3]];
                return InspectStep::Ok(if rgba[3] > 0 {
                    BandSample::Rgba(rgba)
                } else {
                    BandSample::Nodata
                });
            }
            Err(err) if err.is_cancelled() => return InspectStep::Cancelled,
            Err(err)
                if matches!(err.http_status(), Some(401 | 403))
                    && !refreshed_once
                    && input.refresh_remote.is_some() =>
            {
                refreshed_once = true;
                if try_refresh_inspect_band(rt, env, input, ctx.cancel) {
                    continue;
                }
                return InspectStep::Ok(BandSample::Unavailable);
            }
            Err(_) => return InspectStep::Ok(BandSample::Unavailable),
        }
    }
}

fn try_refresh_inspect_band(
    rt: &OverlayRuntime,
    env: &InspectRefreshEnv,
    input: &mut InspectBandInput,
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

fn eval_scl_on_click(
    rt: &OverlayRuntime,
    env: &InspectRefreshEnv,
    scl: Option<&mut InspectBandInput>,
    cancel: &CancelToken,
) -> InspectStep<(Option<u16>, bool)> {
    let Some(scl) = scl else {
        return InspectStep::Ok((None, false));
    };
    if scl.pixel.is_none() {
        return InspectStep::Ok((None, false));
    }
    match probe_band_on_click(rt, env, scl, cancel) {
        InspectStep::Cancelled => InspectStep::Cancelled,
        InspectStep::Ok(BandSample::Categorical(c)) => InspectStep::Ok((Some(c), false)),
        InspectStep::Ok(BandSample::Nodata) => InspectStep::Ok((scl.nodata_class_lt_32, false)),
        InspectStep::Ok(BandSample::Unavailable) => InspectStep::Ok((None, true)),
        InspectStep::Ok(_) => InspectStep::Ok((None, false)),
    }
}

enum InspectLayerJob {
    Single {
        input: InspectBandInput,
        is_scl_palette: bool,
    },
    BandMath {
        formula: BandMathFormula,
        formula_label: String,
        scl_mask_enabled: bool,
        scl_mask_bits: u32,
        bands: Vec<InspectBandInput>,
        scl: Option<InspectBandInput>,
    },
    TemporalDiff {
        formula_label: String,
        label_a: String,
        label_b: String,
        epoch_a: Box<InspectDiffEpoch>,
        epoch_b: Box<InspectDiffEpoch>,
    },
}

struct InspectDiffEpoch {
    formula: Option<BandMathFormula>,
    scl_mask_enabled: bool,
    scl_mask_bits: u32,
    bands: Vec<InspectBandInput>,
    scl: Option<InspectBandInput>,
}

fn eval_diff_epoch_on_click(
    rt: &OverlayRuntime,
    env: &InspectRefreshEnv,
    ep: &mut InspectDiffEpoch,
    cancel: &CancelToken,
) -> InspectStep<EvalPixelOutcome> {
    let mut vals = Vec::with_capacity(ep.bands.len());
    let mut has_unavailable = false;
    for b in &mut ep.bands {
        match probe_band_on_click(rt, env, b, cancel) {
            InspectStep::Cancelled => return InspectStep::Cancelled,
            InspectStep::Ok(BandSample::Scalar { physical, .. }) => vals.push(Some(physical)),
            InspectStep::Ok(BandSample::Nodata) => vals.push(None),
            InspectStep::Ok(_) => {
                has_unavailable = true;
                vals.push(None);
            }
        }
    }
    let (scl_class, scl_unavail) = if ep.scl_mask_enabled {
        let InspectStep::Ok(res) = eval_scl_on_click(rt, env, ep.scl.as_mut(), cancel) else {
            return InspectStep::Cancelled;
        };
        res
    } else {
        (None, false)
    };
    InspectStep::Ok(eval_scalar_from_samples(
        ep.formula,
        &vals,
        has_unavailable,
        scl_class,
        scl_unavail,
        SclMaskConfig {
            enabled: ep.scl_mask_enabled,
            mask_bits: ep.scl_mask_bits,
        },
    ))
}

fn outcome_to_diff_sample(o: EvalPixelOutcome) -> DiffEpochSample {
    match o {
        EvalPixelOutcome::Value(v) => DiffEpochSample::Value(v),
        EvalPixelOutcome::SclMasked(_) => DiffEpochSample::Masked,
        EvalPixelOutcome::Nodata => DiffEpochSample::Nodata,
        EvalPixelOutcome::Unavailable => DiffEpochSample::Unavailable,
    }
}

fn run_inspect_layer_job(
    rt: &OverlayRuntime,
    env: &InspectRefreshEnv,
    job: InspectLayerJob,
    cancel: &CancelToken,
) -> Option<CursorReadoutValue> {
    match job {
        InspectLayerJob::Single {
            mut input,
            is_scl_palette,
        } => match probe_band_on_click(rt, env, &mut input, cancel) {
            InspectStep::Cancelled => None,
            InspectStep::Ok(BandSample::Rgba(rgba)) => Some(CursorReadoutValue::Rgba(rgba)),
            InspectStep::Ok(BandSample::Scalar { raw, physical }) => {
                Some(CursorReadoutValue::Scalar { raw, physical })
            }
            InspectStep::Ok(BandSample::Categorical(class_id)) => {
                Some(CursorReadoutValue::Categorical {
                    class_id,
                    class_name: is_scl_palette
                        .then(|| sentinel2_scl_class_name(class_id))
                        .flatten(),
                })
            }
            InspectStep::Ok(BandSample::Nodata) => Some(CursorReadoutValue::Nodata),
            InspectStep::Ok(BandSample::Unavailable) => Some(CursorReadoutValue::Unavailable),
        },
        InspectLayerJob::BandMath {
            formula,
            formula_label,
            scl_mask_enabled,
            scl_mask_bits,
            mut bands,
            mut scl,
        } => {
            let mut channels = Vec::with_capacity(bands.len());
            let mut has_unavailable = false;
            for b in &mut bands {
                match probe_band_on_click(rt, env, b, cancel) {
                    InspectStep::Cancelled => return None,
                    InspectStep::Ok(BandSample::Scalar { physical, .. }) => {
                        channels.push((b.label.clone(), BandChannelSample::Value(physical)));
                    }
                    InspectStep::Ok(BandSample::Nodata) => {
                        channels.push((b.label.clone(), BandChannelSample::Nodata));
                    }
                    InspectStep::Ok(_) => {
                        has_unavailable = true;
                        channels.push((b.label.clone(), BandChannelSample::Unavailable));
                    }
                }
            }
            let InspectStep::Ok((scl_class, scl_unavail)) =
                eval_scl_on_click(rt, env, scl.as_mut(), cancel)
            else {
                return None;
            };
            if scl_unavail && scl_mask_enabled {
                has_unavailable = true;
            }
            if channels
                .iter()
                .all(|(_, v)| matches!(v, BandChannelSample::Unavailable))
                && scl_class.is_none()
            {
                return Some(CursorReadoutValue::Unavailable);
            }
            let scl_masked =
                scl_class.is_some_and(|c| is_scl_class_masked(scl_mask_enabled, scl_mask_bits, c));
            let computed = if formula.is_scalar() && channels.len() >= 2 {
                match (channels[0].1.value(), channels[1].1.value()) {
                    (Some(a), Some(b)) => formula.evaluate_scalar(a, b),
                    _ => None,
                }
            } else {
                None
            };
            Some(CursorReadoutValue::BandMath(BandMathReadout {
                formula_label,
                is_scalar: formula.is_scalar(),
                computed,
                channels,
                scl_class,
                scl_class_name: scl_class.and_then(sentinel2_scl_class_name),
                scl_masked,
                has_unavailable,
            }))
        }
        InspectLayerJob::TemporalDiff {
            formula_label,
            label_a,
            label_b,
            mut epoch_a,
            mut epoch_b,
        } => {
            let InspectStep::Ok(outcome_a) =
                eval_diff_epoch_on_click(rt, env, &mut epoch_a, cancel)
            else {
                return None;
            };
            let InspectStep::Ok(outcome_b) =
                eval_diff_epoch_on_click(rt, env, &mut epoch_b, cancel)
            else {
                return None;
            };
            let sample_a = outcome_to_diff_sample(outcome_a);
            let sample_b = outcome_to_diff_sample(outcome_b);
            let has_unavailable = matches!(sample_a, DiffEpochSample::Unavailable)
                || matches!(sample_b, DiffEpochSample::Unavailable);
            if matches!(sample_a, DiffEpochSample::Unavailable)
                && matches!(sample_b, DiffEpochSample::Unavailable)
            {
                return Some(CursorReadoutValue::Unavailable);
            }
            let delta = match eval_temporal_delta(outcome_a, outcome_b) {
                EvalPixelOutcome::Value(d) => Some(d),
                _ => None,
            };
            Some(CursorReadoutValue::TemporalDiff(TemporalDiffReadout {
                formula_label,
                label_a,
                label_b,
                sample_a,
                sample_b,
                delta,
                has_unavailable,
            }))
        }
    }
}

fn make_bm_inputs(
    bm: &BandMathLayerData,
    target: ProbeTarget,
) -> (Vec<InspectBandInput>, Option<InspectBandInput>) {
    let bands = bm
        .bands
        .iter()
        .map(|a| {
            InspectBandInput::from_asset(
                a,
                asset_pixel_at(a, target.lat_deg, target.lon_deg),
                false,
            )
        })
        .collect();
    let scl = bm.scl.as_ref().map(|a| {
        InspectBandInput::from_asset(a, asset_pixel_at(a, target.lat_deg, target.lon_deg), true)
    });
    (bands, scl)
}

fn make_diff_epoch(content: &TimelineEpochContent, target: ProbeTarget) -> InspectDiffEpoch {
    match content {
        TimelineEpochContent::Single { asset, .. } => InspectDiffEpoch {
            formula: None,
            scl_mask_enabled: false,
            scl_mask_bits: 0,
            bands: vec![InspectBandInput::from_asset(
                asset,
                asset_pixel_at(asset, target.lat_deg, target.lon_deg),
                false,
            )],
            scl: None,
        },
        TimelineEpochContent::BandMath(bm) => {
            let (bands, scl) = make_bm_inputs(bm, target);
            InspectDiffEpoch {
                formula: Some(bm.style.formula()),
                scl_mask_enabled: bm.style.scl_mask_enabled(),
                scl_mask_bits: bm.style.scl_mask_bits(),
                bands,
                scl,
            }
        }
    }
}

fn build_inspect_job(resolved: &ResolvedProbe<'_>) -> (InspectLayerJob, bool) {
    match resolved.kind {
        ResolvedProbeTarget::Single { asset, style } => (
            InspectLayerJob::Single {
                input: InspectBandInput::from_asset(asset, Some(resolved.target.pixel), false),
                is_scl_palette: style.categorical_palette() == CategoricalPaletteId::Sentinel2Scl,
            },
            asset.source().is_remote(),
        ),
        ResolvedProbeTarget::BandMath(bm) => {
            let any_remote = bm.assets().any(|a| a.source().is_remote());
            let (bands, scl) = make_bm_inputs(bm, resolved.target);
            (
                InspectLayerJob::BandMath {
                    formula: bm.style.formula(),
                    formula_label: bm.style.recipe_label().to_owned(),
                    scl_mask_enabled: bm.style.scl_mask_enabled(),
                    scl_mask_bits: bm.style.scl_mask_bits(),
                    bands,
                    scl,
                },
                any_remote,
            )
        }
        ResolvedProbeTarget::TemporalDiff {
            label_a,
            label_b,
            content_a,
            content_b,
            ..
        } => {
            let any_remote = content_is_remote(content_a) || content_is_remote(content_b);
            let formula_label = match content_b {
                TimelineEpochContent::BandMath(bm) => format!("Δ{}", bm.style.recipe_label()),
                TimelineEpochContent::Single { .. } => "Δ".to_owned(),
            };
            (
                InspectLayerJob::TemporalDiff {
                    formula_label,
                    label_a: label_a.to_owned(),
                    label_b: label_b.to_owned(),
                    epoch_a: Box::new(make_diff_epoch(content_a, resolved.target)),
                    epoch_b: Box::new(make_diff_epoch(content_b, resolved.target)),
                },
                any_remote,
            )
        }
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
                layer_id: p.layer_id,
                readout: p.build_readout(CursorReadoutValue::Pending),
            })
            .collect();

        for (slot_idx, resolved) in probes.iter().enumerate() {
            let (layer_job, is_remote) = build_inspect_job(resolved);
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
                    if let Some(val) = run_inspect_layer_job(&rt, &env, layer_job, &job_cancel) {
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
