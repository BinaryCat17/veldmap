//! Background CPU pixel sampling jobs for single-raster, `BandMath`, and
//! dual-epoch `TemporalDiff` cursor probes.

use std::sync::Arc;

use veldmap_core::sync::CancelToken;
use veldmap_core::tile::{NodataOverride, TileStreamSpec};
use veldmap_raster::{BandSample, DecodeContext, DecodeJob, DecodeJobKey, RasterSource};

use crate::band_math::BandMathFormula;
use crate::colormap::{CategoricalPaletteId, sentinel2_scl_class_name};

use super::super::asset::RasterAsset;
use super::super::band_math::{
    BandChannelSample, BandMathLayerData, BandMathReadout, is_scl_class_masked,
    scl_cpu_maskable_nodata_class,
};
use super::super::eval::{
    EvalPixelOutcome, SclMaskConfig, eval_scalar_from_samples, eval_temporal_delta,
};
use super::super::runtime::OverlayRuntime;
use super::super::style::LayerStyle;
use super::super::timeline::TimelineEpochContent;
use super::resolve::{
    ProbeTarget, ResolvedProbe, ResolvedProbeTarget, asset_pixel_at, content_is_remote,
};
use super::{CursorProbeGuard, CursorReadoutValue, DiffEpochSample, TemporalDiffReadout};

struct SingleProbeJobSpec {
    source: Arc<dyn RasterSource>,
    spec: TileStreamSpec,
    nodata_override: NodataOverride,
    is_scl_palette: bool,
    pixel: (u32, u32),
}

fn sample_single_pixel(
    rt: &OverlayRuntime,
    job: SingleProbeJobSpec,
    cancel: &CancelToken,
    probe_guard: CursorProbeGuard,
) {
    let ctx = rt.decode_context_with_nodata(cancel, job.nodata_override);
    match job
        .source
        .sample_band(job.spec, job.pixel.0, job.pixel.1, &ctx)
    {
        Ok(BandSample::Rgba(rgba)) => probe_guard.resolve(CursorReadoutValue::Rgba(rgba)),
        Ok(BandSample::Scalar { raw, physical }) => {
            probe_guard.resolve(CursorReadoutValue::Scalar { raw, physical })
        }
        Ok(BandSample::Categorical(class_id)) => {
            probe_guard.resolve(CursorReadoutValue::Categorical {
                class_id,
                class_name: job
                    .is_scl_palette
                    .then(|| sentinel2_scl_class_name(class_id))
                    .flatten(),
            })
        }
        Ok(BandSample::Nodata) => probe_guard.resolve(CursorReadoutValue::Nodata),
        Ok(BandSample::Unavailable) => probe_guard.resolve(CursorReadoutValue::Unavailable),
        Err(err) if err.is_cancelled() => probe_guard.clear_transient(),
        Err(_) => probe_guard.resolve(CursorReadoutValue::Unavailable),
    }
}

struct BandMathBandProbeSpec {
    label: String,
    source: Arc<dyn RasterSource>,
    spec: TileStreamSpec,
    nodata_override: NodataOverride,
    pixel: Option<(u32, u32)>,
    /// For `SCL` masks whose TIFF/STAC metadata declares a maskable class ID
    /// (`< 32`, e.g. `nodata = 0` = ESA "No Data"), preserve that class on
    /// `BandSample::Nodata` so CPU cursor readouts match GPU `SCL` bitmasking.
    nodata_class_lt_32: Option<u16>,
}

fn make_band_probe_spec(
    asset: &RasterAsset,
    lat_deg: f64,
    lon_deg: f64,
    is_scl: bool,
) -> BandMathBandProbeSpec {
    let spec = asset.meta().spec;
    let nodata_class_lt_32 = is_scl
        .then(|| scl_cpu_maskable_nodata_class(asset))
        .flatten();
    BandMathBandProbeSpec {
        label: asset.label().to_owned(),
        source: Arc::clone(asset.source()),
        spec,
        nodata_override: asset.nodata_override(),
        pixel: asset_pixel_at(asset, lat_deg, lon_deg),
        nodata_class_lt_32,
    }
}

struct BandMathProbeJobSpec {
    formula: BandMathFormula,
    formula_label: String,
    scl_mask_enabled: bool,
    scl_mask_bits: u32,
    bands: Vec<BandMathBandProbeSpec>,
    scl: Option<BandMathBandProbeSpec>,
}

enum SampleStep<T> {
    Ok(T),
    Cancelled,
}

fn sample_scalar_band(
    b: &BandMathBandProbeSpec,
    ctx: &DecodeContext<'_>,
) -> SampleStep<BandChannelSample> {
    let Some((px, py)) = b.pixel else {
        return SampleStep::Ok(BandChannelSample::Nodata);
    };
    let band_ctx = DecodeContext {
        nodata_override: b.nodata_override,
        ..*ctx
    };
    match b.source.sample_band(b.spec, px, py, &band_ctx) {
        Ok(BandSample::Scalar { physical, .. }) => {
            SampleStep::Ok(BandChannelSample::Value(physical))
        }
        Ok(BandSample::Nodata) => SampleStep::Ok(BandChannelSample::Nodata),
        Err(err) if err.is_cancelled() => SampleStep::Cancelled,
        _ => SampleStep::Ok(BandChannelSample::Unavailable),
    }
}

struct SclSampleResult {
    class: Option<u16>,
    unavailable: bool,
}

fn sample_scl_mask(
    scl: Option<&BandMathBandProbeSpec>,
    ctx: &DecodeContext<'_>,
) -> SampleStep<SclSampleResult> {
    let Some(scl) = scl else {
        return SampleStep::Ok(SclSampleResult {
            class: None,
            unavailable: false,
        });
    };
    let Some((px, py)) = scl.pixel else {
        return SampleStep::Ok(SclSampleResult {
            class: None,
            unavailable: false,
        });
    };
    match scl.source.sample_band(scl.spec, px, py, ctx) {
        Ok(BandSample::Categorical(c)) => SampleStep::Ok(SclSampleResult {
            class: Some(c),
            unavailable: false,
        }),
        Ok(BandSample::Nodata) => SampleStep::Ok(SclSampleResult {
            class: scl.nodata_class_lt_32,
            unavailable: false,
        }),
        Err(err) if err.is_cancelled() => SampleStep::Cancelled,
        Ok(BandSample::Unavailable) | Err(_) => SampleStep::Ok(SclSampleResult {
            class: None,
            unavailable: true,
        }),
        _ => SampleStep::Ok(SclSampleResult {
            class: None,
            unavailable: false,
        }),
    }
}

fn sample_band_math_pixel(
    rt: &OverlayRuntime,
    spec: BandMathProbeJobSpec,
    cancel: &CancelToken,
    probe_guard: CursorProbeGuard,
) {
    let ctx = rt.decode_context(cancel);
    let mut channels: Vec<(String, BandChannelSample)> = Vec::with_capacity(spec.bands.len());
    let mut has_unavailable = false;

    for b in &spec.bands {
        let SampleStep::Ok(sample) = sample_scalar_band(b, &ctx) else {
            probe_guard.clear_transient();
            return;
        };
        if matches!(sample, BandChannelSample::Unavailable) {
            has_unavailable = true;
        }
        channels.push((b.label.clone(), sample));
    }

    // BandMath always samples SCL when present so the status bar can still display
    // the ESA SCL class name even when cloud masking is toggled off.
    let SampleStep::Ok(scl_res) = sample_scl_mask(spec.scl.as_ref(), &ctx) else {
        probe_guard.clear_transient();
        return;
    };
    let scl_class = scl_res.class;
    if scl_res.unavailable && spec.scl_mask_enabled {
        has_unavailable = true;
    }

    if channels
        .iter()
        .all(|(_, v)| matches!(v, BandChannelSample::Unavailable))
        && scl_class.is_none()
    {
        probe_guard.resolve(CursorReadoutValue::Unavailable);
        return;
    }

    let scl_masked = scl_class
        .is_some_and(|c| is_scl_class_masked(spec.scl_mask_enabled, spec.scl_mask_bits, c));

    let computed = if spec.formula.is_scalar() && channels.len() >= 2 {
        match (channels[0].1.value(), channels[1].1.value()) {
            (Some(a), Some(b)) => spec.formula.evaluate_scalar(a, b),
            _ => None,
        }
    } else {
        None
    };

    probe_guard.resolve(CursorReadoutValue::BandMath(BandMathReadout {
        formula_label: spec.formula_label,
        is_scalar: spec.formula.is_scalar(),
        computed,
        channels,
        scl_class,
        scl_class_name: scl_class.and_then(sentinel2_scl_class_name),
        scl_masked,
        has_unavailable,
    }))
}

struct DiffEpochProbeSpec {
    formula: Option<BandMathFormula>,
    scl_mask_enabled: bool,
    scl_mask_bits: u32,
    bands: Vec<BandMathBandProbeSpec>,
    scl: Option<BandMathBandProbeSpec>,
}

struct TemporalDiffProbeJobSpec {
    formula_label: String,
    label_a: String,
    label_b: String,
    epoch_a: DiffEpochProbeSpec,
    epoch_b: DiffEpochProbeSpec,
}

enum EpochScalarEval {
    Sample(DiffEpochSample),
    Cancelled,
}

fn eval_diff_epoch_scalar(
    rt: &OverlayRuntime,
    spec: &DiffEpochProbeSpec,
    cancel: &CancelToken,
) -> EpochScalarEval {
    let ctx = rt.decode_context(cancel);
    let mut vals: Vec<Option<f64>> = Vec::with_capacity(spec.bands.len());
    let mut has_unavailable = false;
    for b in &spec.bands {
        let SampleStep::Ok(sample) = sample_scalar_band(b, &ctx) else {
            return EpochScalarEval::Cancelled;
        };
        if matches!(sample, BandChannelSample::Unavailable) {
            has_unavailable = true;
        }
        vals.push(sample.value());
    }
    let (scl_class, scl_unavailable) = if spec.scl_mask_enabled {
        let SampleStep::Ok(scl_res) = sample_scl_mask(spec.scl.as_ref(), &ctx) else {
            return EpochScalarEval::Cancelled;
        };
        (scl_res.class, scl_res.unavailable)
    } else {
        (None, false)
    };
    let scl_mask = SclMaskConfig {
        enabled: spec.scl_mask_enabled,
        mask_bits: spec.scl_mask_bits,
    };
    let outcome = eval_scalar_from_samples(
        spec.formula,
        &vals,
        has_unavailable,
        scl_class,
        scl_unavailable,
        scl_mask,
    );
    EpochScalarEval::Sample(match outcome {
        EvalPixelOutcome::Value(v) => DiffEpochSample::Value(v),
        EvalPixelOutcome::SclMasked(_) => DiffEpochSample::Masked,
        EvalPixelOutcome::Unavailable => DiffEpochSample::Unavailable,
        EvalPixelOutcome::Nodata => DiffEpochSample::Nodata,
    })
}

fn sample_temporal_diff_pixel(
    rt: &OverlayRuntime,
    spec: TemporalDiffProbeJobSpec,
    cancel: &CancelToken,
    probe_guard: CursorProbeGuard,
) {
    let EpochScalarEval::Sample(sample_a) = eval_diff_epoch_scalar(rt, &spec.epoch_a, cancel)
    else {
        probe_guard.clear_transient();
        return;
    };
    let EpochScalarEval::Sample(sample_b) = eval_diff_epoch_scalar(rt, &spec.epoch_b, cancel)
    else {
        probe_guard.clear_transient();
        return;
    };
    let has_unavailable = matches!(sample_a, DiffEpochSample::Unavailable)
        || matches!(sample_b, DiffEpochSample::Unavailable);
    if matches!(sample_a, DiffEpochSample::Unavailable)
        && matches!(sample_b, DiffEpochSample::Unavailable)
    {
        probe_guard.resolve(CursorReadoutValue::Unavailable);
        return;
    }
    let to_outcome = |s: DiffEpochSample| match s {
        DiffEpochSample::Value(v) => EvalPixelOutcome::Value(v),
        DiffEpochSample::Masked => EvalPixelOutcome::SclMasked(None),
        DiffEpochSample::Nodata => EvalPixelOutcome::Nodata,
        DiffEpochSample::Unavailable => EvalPixelOutcome::Unavailable,
    };
    let delta = match eval_temporal_delta(to_outcome(sample_a), to_outcome(sample_b)) {
        EvalPixelOutcome::Value(d) => Some(d),
        _ => None,
    };
    probe_guard.resolve(CursorReadoutValue::TemporalDiff(TemporalDiffReadout {
        formula_label: spec.formula_label,
        label_a: spec.label_a,
        label_b: spec.label_b,
        sample_a,
        sample_b,
        delta,
        has_unavailable,
    }));
}

fn make_band_math_probe_inputs(
    bm: &BandMathLayerData,
    target: ProbeTarget,
) -> (Vec<BandMathBandProbeSpec>, Option<BandMathBandProbeSpec>) {
    let bands = bm
        .bands
        .iter()
        .map(|a| make_band_probe_spec(a, target.lat_deg, target.lon_deg, false))
        .collect();
    let scl = bm
        .scl
        .as_ref()
        .map(|a| make_band_probe_spec(a, target.lat_deg, target.lon_deg, true));
    (bands, scl)
}

fn make_probe_decode_job(
    ref_asset: &RasterAsset,
    pixel: (u32, u32),
    queued_bytes: usize,
    cancel: CancelToken,
    work: impl FnOnce() + Send + 'static,
) -> DecodeJob {
    let ref_spec = ref_asset.meta().spec;
    DecodeJob {
        key: DecodeJobKey::Probe {
            source: ref_asset.source_id(),
            band: ref_spec.band,
            format: ref_spec.format,
            decode_rev: ref_spec.decode_rev,
            x: pixel.0,
            y: pixel.1,
        },
        queued_bytes,
        cancel,
        work: Box::new(work),
    }
}

fn build_single_probe_job(
    asset: &RasterAsset,
    style: &LayerStyle,
    pixel: (u32, u32),
    cancel: CancelToken,
    rt: Arc<OverlayRuntime>,
    probe_guard: CursorProbeGuard,
) -> (DecodeJob, bool) {
    let spec = asset.meta().spec;
    let source = Arc::clone(asset.source());
    let is_remote = source.is_remote();
    let is_scl_palette = style.categorical_palette() == CategoricalPaletteId::Sentinel2Scl;
    let job_spec = SingleProbeJobSpec {
        source,
        spec,
        nodata_override: asset.nodata_override(),
        is_scl_palette,
        pixel,
    };
    let job_cancel = cancel.clone();
    let job = make_probe_decode_job(asset, pixel, 4096, cancel, move || {
        sample_single_pixel(&rt, job_spec, &job_cancel, probe_guard);
    });
    (job, is_remote)
}

fn build_band_math_probe_job(
    bm: &BandMathLayerData,
    target: ProbeTarget,
    cancel: CancelToken,
    rt: Arc<OverlayRuntime>,
    probe_guard: CursorProbeGuard,
) -> (DecodeJob, bool) {
    let any_remote = bm.assets().any(|a| a.source().is_remote());
    let (bands, scl) = make_band_math_probe_inputs(bm, target);
    let job_spec = BandMathProbeJobSpec {
        formula: bm.style.formula(),
        formula_label: bm.style.recipe_label().to_owned(),
        scl_mask_enabled: bm.style.scl_mask_enabled(),
        scl_mask_bits: bm.style.scl_mask_bits(),
        bands,
        scl,
    };
    let job_cancel = cancel.clone();
    let job = make_probe_decode_job(
        bm.reference_asset(),
        target.pixel,
        8192,
        cancel,
        move || {
            sample_band_math_pixel(&rt, job_spec, &job_cancel, probe_guard);
        },
    );
    (job, any_remote)
}

fn make_diff_epoch_probe_spec(
    content: &TimelineEpochContent,
    target: ProbeTarget,
) -> DiffEpochProbeSpec {
    match content {
        TimelineEpochContent::Single { asset, .. } => DiffEpochProbeSpec {
            formula: None,
            scl_mask_enabled: false,
            scl_mask_bits: 0,
            bands: vec![make_band_probe_spec(
                asset,
                target.lat_deg,
                target.lon_deg,
                false,
            )],
            scl: None,
        },
        TimelineEpochContent::BandMath(bm) => {
            let (bands, scl) = make_band_math_probe_inputs(bm, target);
            DiffEpochProbeSpec {
                formula: Some(bm.style.formula()),
                scl_mask_enabled: bm.style.scl_mask_enabled(),
                scl_mask_bits: bm.style.scl_mask_bits(),
                bands,
                scl,
            }
        }
    }
}

fn build_temporal_diff_probe_job(
    epoch_a: (&str, &TimelineEpochContent),
    epoch_b: (&str, &TimelineEpochContent),
    target: ProbeTarget,
    cancel: CancelToken,
    rt: Arc<OverlayRuntime>,
    probe_guard: CursorProbeGuard,
) -> (DecodeJob, bool) {
    let (label_a, content_a) = epoch_a;
    let (label_b, content_b) = epoch_b;
    let formula_label = match content_b {
        TimelineEpochContent::BandMath(bm) => format!("Δ{}", bm.style.recipe_label()),
        TimelineEpochContent::Single { .. } => "Δ".to_owned(),
    };
    let is_remote = content_is_remote(content_a) || content_is_remote(content_b);
    let job_spec = TemporalDiffProbeJobSpec {
        formula_label,
        label_a: label_a.to_owned(),
        label_b: label_b.to_owned(),
        epoch_a: make_diff_epoch_probe_spec(content_a, target),
        epoch_b: make_diff_epoch_probe_spec(content_b, target),
    };
    let job_cancel = cancel.clone();
    let job = make_probe_decode_job(
        content_b.reference_asset(),
        target.pixel,
        12_288,
        cancel,
        move || {
            sample_temporal_diff_pixel(&rt, job_spec, &job_cancel, probe_guard);
        },
    );
    (job, is_remote)
}

pub(super) fn build_probe_job(
    resolved: &ResolvedProbe<'_>,
    cancel: CancelToken,
    rt: Arc<OverlayRuntime>,
    probe_guard: CursorProbeGuard,
) -> (DecodeJob, bool) {
    match resolved.kind {
        ResolvedProbeTarget::Single { asset, style } => {
            build_single_probe_job(asset, style, resolved.target.pixel, cancel, rt, probe_guard)
        }
        ResolvedProbeTarget::BandMath(bm) => {
            build_band_math_probe_job(bm, resolved.target, cancel, rt, probe_guard)
        }
        ResolvedProbeTarget::TemporalDiff {
            label_a,
            label_b,
            content_a,
            content_b,
            ..
        } => build_temporal_diff_probe_job(
            (label_a, content_a),
            (label_b, content_b),
            resolved.target,
            cancel,
            rt,
            probe_guard,
        ),
    }
}
