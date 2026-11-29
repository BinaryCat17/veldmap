//! Shared CPU pixel probe job definitions and hover-mode cache-only sampling
//! for single-raster, `BandMath`, and dual-epoch `TemporalDiff` layers.
//!
//! Both passive hover (`CursorProber`) and on-click multi-layer probing
//! (`ClickInspector`) share [`LayerProbeJob`] and [`eval_layer_probe_job`] so
//! Band Math formulas, `SCL` masking, and dual-epoch delta rules stay strictly
//! identical across hover and Click-to-Inspect.

use std::sync::Arc;

use veldmap_core::sync::CancelToken;
use veldmap_core::tile::{NodataOverride, TileStreamSpec};
use veldmap_net::HttpRangeSource;
use veldmap_raster::{BandSample, DecodeJob, DecodeJobKey, RasterSource};

use crate::band_math::BandMathFormula;
use crate::colormap::{CategoricalPaletteId, sentinel2_scl_class_name};

use super::super::RemoteCogSourceSpec;
use super::super::asset::RasterAsset;
use super::super::band_math::{
    BandChannelSample, BandMathLayerData, BandMathReadout, is_scl_class_masked,
    scl_cpu_maskable_nodata_class,
};
use super::super::eval::{
    EvalPixelOutcome, SclMaskConfig, eval_scalar_from_samples, eval_temporal_delta,
};
use super::super::runtime::OverlayRuntime;
use super::super::timeline::TimelineEpochContent;
use super::resolve::{
    ProbeTarget, ResolvedProbe, ResolvedProbeTarget, asset_pixel_at, content_is_remote,
};
use super::{CursorProbeGuard, CursorReadoutValue, DiffEpochSample, TemporalDiffReadout};

pub(super) enum ProbeStep<T> {
    Ok(T),
    Cancelled,
}

#[derive(Clone)]
pub(super) struct ProbeBandInput {
    pub(super) label: String,
    pub(super) source: Arc<dyn RasterSource>,
    pub(super) spec: TileStreamSpec,
    pub(super) nodata_override: NodataOverride,
    pub(super) range: Option<HttpRangeSource>,
    pub(super) refresh_remote: Option<RemoteCogSourceSpec>,
    pub(super) pixel: Option<(u32, u32)>,
    pub(super) scale_offset: (f64, f64),
    /// For `SCL` masks whose TIFF/STAC metadata declares a maskable class ID
    /// (`< 32`, e.g. `nodata = 0` = ESA "No Data"), preserve that class on
    /// `BandSample::Nodata` so CPU cursor readouts match GPU `SCL` bitmasking.
    pub(super) nodata_class_lt_32: Option<u16>,
}

impl ProbeBandInput {
    pub(super) fn from_asset(
        asset: &RasterAsset,
        pixel: Option<(u32, u32)>,
        is_scl: bool,
        capture_remote_refresh: bool,
    ) -> Self {
        let spec = asset.meta().spec;
        let nodata_class_lt_32 = is_scl
            .then(|| scl_cpu_maskable_nodata_class(asset))
            .flatten();
        let (range, refresh_remote) = if capture_remote_refresh {
            (
                asset.remote_range().cloned(),
                asset.remote_meta().and_then(|m| m.to_refresh_remote_spec()),
            )
        } else {
            (None, None)
        };
        Self {
            label: asset.label().to_owned(),
            source: Arc::clone(asset.source()),
            spec,
            nodata_override: if is_scl {
                NodataOverride::Source
            } else {
                asset.nodata_override()
            },
            range,
            refresh_remote,
            pixel,
            scale_offset: asset.band_scale_offset(),
            nodata_class_lt_32,
        }
    }
}

pub(super) struct DiffEpochProbeSpec {
    pub(super) formula: Option<BandMathFormula>,
    pub(super) scl_mask_enabled: bool,
    pub(super) scl_mask_bits: u32,
    pub(super) bands: Vec<ProbeBandInput>,
    pub(super) scl: Option<ProbeBandInput>,
}

pub(super) enum LayerProbeJob {
    Single {
        input: ProbeBandInput,
        is_scl_palette: bool,
    },
    BandMath {
        formula: BandMathFormula,
        formula_label: String,
        scl_mask_enabled: bool,
        scl_mask_bits: u32,
        bands: Vec<ProbeBandInput>,
        scl: Option<ProbeBandInput>,
    },
    TemporalDiff {
        formula_label: String,
        label_a: String,
        label_b: String,
        epoch_a: Box<DiffEpochProbeSpec>,
        epoch_b: Box<DiffEpochProbeSpec>,
    },
}

fn make_bm_inputs(
    bm: &BandMathLayerData,
    target: ProbeTarget,
    capture_remote_refresh: bool,
) -> (Vec<ProbeBandInput>, Option<ProbeBandInput>) {
    let bands = bm
        .bands
        .iter()
        .map(|a| {
            ProbeBandInput::from_asset(
                a,
                asset_pixel_at(a, target.lat_deg, target.lon_deg),
                false,
                capture_remote_refresh,
            )
        })
        .collect();
    let scl = bm.scl.as_ref().map(|a| {
        ProbeBandInput::from_asset(
            a,
            asset_pixel_at(a, target.lat_deg, target.lon_deg),
            true,
            capture_remote_refresh,
        )
    });
    (bands, scl)
}

fn make_diff_epoch(
    content: &TimelineEpochContent,
    target: ProbeTarget,
    capture_remote_refresh: bool,
) -> DiffEpochProbeSpec {
    match content {
        TimelineEpochContent::Single { asset, .. } => DiffEpochProbeSpec {
            formula: None,
            scl_mask_enabled: false,
            scl_mask_bits: 0,
            bands: vec![ProbeBandInput::from_asset(
                asset,
                asset_pixel_at(asset, target.lat_deg, target.lon_deg),
                false,
                capture_remote_refresh,
            )],
            scl: None,
        },
        TimelineEpochContent::BandMath(bm) => {
            let (bands, scl) = make_bm_inputs(bm, target, capture_remote_refresh);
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

/// Build a self-contained [`LayerProbeJob`] snapshot for either cache-only
/// hover (`capture_remote_refresh = false`) or on-click remote-fetching inspect
/// (`capture_remote_refresh = true`), returning `(job, is_remote)`.
pub(super) fn build_layer_probe_job(
    resolved: &ResolvedProbe<'_>,
    capture_remote_refresh: bool,
) -> (LayerProbeJob, bool) {
    match resolved.kind {
        ResolvedProbeTarget::Single { asset, style } => (
            LayerProbeJob::Single {
                input: ProbeBandInput::from_asset(
                    asset,
                    Some(resolved.target.pixel),
                    false,
                    capture_remote_refresh,
                ),
                is_scl_palette: style.categorical_palette() == CategoricalPaletteId::Sentinel2Scl,
            },
            asset.source().is_remote(),
        ),
        ResolvedProbeTarget::BandMath(bm) => {
            let any_remote = bm.assets().any(|a| a.source().is_remote());
            let (bands, scl) = make_bm_inputs(bm, resolved.target, capture_remote_refresh);
            (
                LayerProbeJob::BandMath {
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
                LayerProbeJob::TemporalDiff {
                    formula_label,
                    label_a: label_a.to_owned(),
                    label_b: label_b.to_owned(),
                    epoch_a: Box::new(make_diff_epoch(
                        content_a,
                        resolved.target,
                        capture_remote_refresh,
                    )),
                    epoch_b: Box::new(make_diff_epoch(
                        content_b,
                        resolved.target,
                        capture_remote_refresh,
                    )),
                },
                any_remote,
            )
        }
    }
}

fn eval_scl_band(
    scl: Option<&mut ProbeBandInput>,
    sample_band: &mut impl FnMut(&mut ProbeBandInput) -> ProbeStep<BandSample>,
) -> ProbeStep<(Option<u16>, bool)> {
    let Some(scl) = scl else {
        return ProbeStep::Ok((None, false));
    };
    if scl.pixel.is_none() {
        return ProbeStep::Ok((None, false));
    }
    match sample_band(scl) {
        ProbeStep::Cancelled => ProbeStep::Cancelled,
        ProbeStep::Ok(BandSample::Categorical(c)) => ProbeStep::Ok((Some(c), false)),
        ProbeStep::Ok(BandSample::Nodata) => ProbeStep::Ok((scl.nodata_class_lt_32, false)),
        ProbeStep::Ok(BandSample::Unavailable) => ProbeStep::Ok((None, true)),
        ProbeStep::Ok(_) => ProbeStep::Ok((None, false)),
    }
}

fn eval_diff_epoch(
    ep: &mut DiffEpochProbeSpec,
    sample_band: &mut impl FnMut(&mut ProbeBandInput) -> ProbeStep<BandSample>,
) -> ProbeStep<EvalPixelOutcome> {
    let mut vals = Vec::with_capacity(ep.bands.len());
    let mut has_unavailable = false;
    for b in &mut ep.bands {
        match sample_band(b) {
            ProbeStep::Cancelled => return ProbeStep::Cancelled,
            ProbeStep::Ok(BandSample::Scalar { physical, .. }) => vals.push(Some(physical)),
            ProbeStep::Ok(BandSample::Nodata) => vals.push(None),
            ProbeStep::Ok(_) => {
                has_unavailable = true;
                vals.push(None);
            }
        }
    }
    let (scl_class, scl_unavail) = if ep.scl_mask_enabled {
        let ProbeStep::Ok(res) = eval_scl_band(ep.scl.as_mut(), sample_band) else {
            return ProbeStep::Cancelled;
        };
        res
    } else {
        (None, false)
    };
    ProbeStep::Ok(eval_scalar_from_samples(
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

/// Evaluate `job` using caller-provided leaf band sampler `sample_band`,
/// returning `None` if cancelled.
pub(super) fn eval_layer_probe_job(
    job: LayerProbeJob,
    sample_band: &mut impl FnMut(&mut ProbeBandInput) -> ProbeStep<BandSample>,
) -> Option<CursorReadoutValue> {
    match job {
        LayerProbeJob::Single {
            mut input,
            is_scl_palette,
        } => match sample_band(&mut input) {
            ProbeStep::Cancelled => None,
            ProbeStep::Ok(BandSample::Rgba(rgba)) => Some(CursorReadoutValue::Rgba(rgba)),
            ProbeStep::Ok(BandSample::Scalar { raw, physical }) => {
                Some(CursorReadoutValue::Scalar { raw, physical })
            }
            ProbeStep::Ok(BandSample::Categorical(class_id)) => {
                Some(CursorReadoutValue::Categorical {
                    class_id,
                    class_name: is_scl_palette
                        .then(|| sentinel2_scl_class_name(class_id))
                        .flatten(),
                })
            }
            ProbeStep::Ok(BandSample::Nodata) => Some(CursorReadoutValue::Nodata),
            ProbeStep::Ok(BandSample::Unavailable) => Some(CursorReadoutValue::Unavailable),
        },
        LayerProbeJob::BandMath {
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
                match sample_band(b) {
                    ProbeStep::Cancelled => return None,
                    ProbeStep::Ok(BandSample::Scalar { physical, .. }) => {
                        channels.push((b.label.clone(), BandChannelSample::Value(physical)));
                    }
                    ProbeStep::Ok(BandSample::Nodata) => {
                        channels.push((b.label.clone(), BandChannelSample::Nodata));
                    }
                    ProbeStep::Ok(_) => {
                        has_unavailable = true;
                        channels.push((b.label.clone(), BandChannelSample::Unavailable));
                    }
                }
            }
            // Always sample SCL when present so the readout can display the
            // ESA SCL class name even when cloud masking is toggled off.
            let ProbeStep::Ok((scl_class, scl_unavail)) = eval_scl_band(scl.as_mut(), sample_band)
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
        LayerProbeJob::TemporalDiff {
            formula_label,
            label_a,
            label_b,
            mut epoch_a,
            mut epoch_b,
        } => {
            let ProbeStep::Ok(outcome_a) = eval_diff_epoch(&mut epoch_a, sample_band) else {
                return None;
            };
            let ProbeStep::Ok(outcome_b) = eval_diff_epoch(&mut epoch_b, sample_band) else {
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

fn sample_band_cache_only(
    rt: &OverlayRuntime,
    input: &mut ProbeBandInput,
    cancel: &CancelToken,
) -> ProbeStep<BandSample> {
    let Some((px, py)) = input.pixel else {
        return ProbeStep::Ok(BandSample::Nodata);
    };
    let ctx = rt.decode_context_with_nodata(cancel, input.nodata_override);
    match input.source.sample_band(input.spec, px, py, &ctx) {
        Ok(sample) => ProbeStep::Ok(sample),
        Err(err) if err.is_cancelled() => ProbeStep::Cancelled,
        Err(_) => ProbeStep::Ok(BandSample::Unavailable),
    }
}

pub(super) fn build_probe_job(
    resolved: &ResolvedProbe<'_>,
    cancel: CancelToken,
    rt: Arc<OverlayRuntime>,
    probe_guard: CursorProbeGuard,
) -> (DecodeJob, bool) {
    let (layer_job, is_remote) = build_layer_probe_job(resolved, false);
    let (ref_asset, queued_bytes) = match resolved.kind {
        ResolvedProbeTarget::Single { asset, .. } => (asset, 4096),
        ResolvedProbeTarget::BandMath(bm) => (bm.reference_asset(), 8192),
        ResolvedProbeTarget::TemporalDiff { content_b, .. } => {
            (content_b.reference_asset(), 12_288)
        }
    };
    let ref_spec = ref_asset.meta().spec;
    let job_cancel = cancel.clone();
    let job = DecodeJob {
        key: DecodeJobKey::Probe {
            source: ref_asset.source_id(),
            band: ref_spec.band,
            format: ref_spec.format,
            decode_rev: ref_spec.decode_rev,
            x: resolved.target.pixel.0,
            y: resolved.target.pixel.1,
        },
        queued_bytes,
        cancel,
        work: Box::new(move || {
            if let Some(val) = eval_layer_probe_job(layer_job, &mut |b| {
                sample_band_cache_only(&rt, b, &job_cancel)
            }) {
                probe_guard.resolve(val);
            } else {
                probe_guard.clear_transient();
            }
        }),
    };
    (job, is_remote)
}
