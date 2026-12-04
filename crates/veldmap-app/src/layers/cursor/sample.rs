//! Shared CPU pixel probe job definitions and hover-mode cache-only sampling
//! for single-raster, `BandMath`, terrain relief, catalog mosaic, and
//! dual-epoch `ScalarDiff` layers.
//!
//! Both passive hover (`CursorProber`) and on-click multi-layer probing
//! (`ClickInspector`) share [`LayerProbeJob`] and [`eval_layer_probe_job`] so
//! `BandExpr` evaluation, `QaMaskSchema` masking, and `DiffSign` delta rules
//! stay strictly identical across hover and Click-to-Inspect.

use std::sync::Arc;

use veldmap_core::expr::{CompiledBandExpr, DiffSign};
use veldmap_core::geo::Frame;
use veldmap_core::sync::CancelToken;
use veldmap_core::tile::{NodataOverride, PixelFormat, sample_terrain_from_3x3};
use veldmap_raster::{
    BandSample, ChunkCachePolicy, DecodeJob, DecodeJobKey, PixelRect, RegionChunkValues, SampleType,
};

use crate::colormap::CategoricalPaletteId;

use super::super::asset::RasterAsset;
use super::super::band_math::{
    BandChannelSample, BandMathReadout, BandMathStyle, qa_cpu_maskable_nodata_value,
};
use super::super::eval::{
    EvalPixelOutcome, ManagedBandSource, QaEvalSample, QaMaskConfig, QaPixelSample,
    eval_scalar_from_qa_eval, eval_temporal_delta, gather_3x3_window,
};
use super::super::mosaic::SceneProvenance;
use super::super::runtime::OverlayRuntime;
use super::resolve::{
    ProbeTarget, ResolvedBandSlot, ResolvedProbe, ResolvedProbeTarget, ResolvedScene,
    ResolvedSceneContent, TerrainProbeSource, asset_pixel_at,
};
use super::{CursorProbeGuard, CursorReadoutValue, DiffEpochSample, TemporalDiffReadout};

/// Evaluated pixel readout together with optional winning scene provenance and
/// base-image pixel coordinates (for multi-scene catalog mosaics where
/// cloud-hole fallback selects an underlying scene).
pub(super) struct EvaluatedProbe {
    pub(super) value: CursorReadoutValue,
    pub(super) provenance: Option<SceneProvenance>,
    pub(super) pixel: Option<(u32, u32)>,
}

impl EvaluatedProbe {
    fn value_only(value: CursorReadoutValue) -> Self {
        Self {
            value,
            provenance: None,
            pixel: None,
        }
    }
}

pub(super) enum ProbeStep<T> {
    Ok(T),
    Cancelled,
}

#[derive(Clone)]
pub(super) struct ProbeBandInput {
    pub(super) label: String,
    pub(super) managed: ManagedBandSource,
    pub(super) pixel: Option<(u32, u32)>,
    /// Multiplier applied to physical samples during `BandMath` evaluation
    /// (e.g. feet→metres normalization for `CHM`; `1.0` otherwise).
    pub(super) value_scale: f64,
    /// For QA masks whose TIFF/STAC metadata declares a maskable nodata code
    /// (e.g. Sentinel-2 `SCL` `nodata = 0` or Landsat `QA_PIXEL` Fill `= 1`),
    /// preserve that code on `BandSample::Nodata` so CPU cursor readouts match
    /// GPU tri-state QA masking.
    pub(super) qa_maskable_nodata: Option<u32>,
}

impl ProbeBandInput {
    pub(super) fn from_asset(
        asset: &RasterAsset,
        pixel: Option<(u32, u32)>,
        qa_mask: Option<&QaMaskConfig>,
        value_scale: f64,
        capture_remote_refresh: bool,
    ) -> Self {
        let is_qa = qa_mask.is_some();
        let spec = asset.meta().spec;
        let qa_maskable_nodata =
            qa_mask.and_then(|cfg| qa_cpu_maskable_nodata_value(asset, &cfg.schema, cfg.mask_bits));
        let (source, prefetcher, refresh_remote) = if capture_remote_refresh {
            let (source, prefetcher) = asset.source_and_prefetcher();
            (
                source,
                prefetcher,
                asset.remote_meta().and_then(|m| m.to_refresh_remote_spec()),
            )
        } else {
            (asset.source(), None, None)
        };
        let nodata_override = if is_qa {
            NodataOverride::Source
        } else {
            asset.nodata_override()
        };
        Self {
            label: asset.label().to_owned(),
            managed: ManagedBandSource::new(
                source,
                spec,
                nodata_override,
                prefetcher,
                refresh_remote,
            ),
            pixel,
            value_scale,
            qa_maskable_nodata,
        }
    }
}

/// One band entry in a `BandMath` probe job: either an open raster asset or an
/// unavailable virtual `DemMosaic` geocell placeholder.
pub(super) enum ProbeBandSlot {
    Open(Box<ProbeBandInput>),
    Unavailable { label: String },
}

pub(super) struct DiffEpochProbeSpec {
    pub(super) expr: Option<CompiledBandExpr>,
    pub(super) qa_mask: QaMaskConfig,
    pub(super) bands: Vec<ProbeBandInput>,
    pub(super) qa: Option<ProbeBandInput>,
}

pub(super) enum SceneProbeContent {
    Single {
        input: Box<ProbeBandInput>,
        categorical_palette: Option<CategoricalPaletteId>,
    },
    BandMath {
        expr: Option<Box<CompiledBandExpr>>,
        formula_label: String,
        qa_mask: QaMaskConfig,
        bands: Vec<ProbeBandSlot>,
        qa: Option<Box<ProbeBandInput>>,
    },
}

pub(super) struct SceneProbeJob {
    pub(super) provenance: Option<SceneProvenance>,
    pub(super) pixel: Option<(u32, u32)>,
    pub(super) content: SceneProbeContent,
}

pub(super) struct DiffSceneJob {
    pub(super) provenance: Option<SceneProvenance>,
    pub(super) pixel: Option<(u32, u32)>,
    pub(super) spec: DiffEpochProbeSpec,
}

/// Backing source for [`LayerProbeJob::Terrain`]: either an already-open DEM
/// asset or an unopened remote `DemMosaic` geocell URL opened lazily on click.
pub(super) enum TerrainJobSource {
    Open {
        input: Box<ProbeBandInput>,
        frame: Arc<Frame>,
        width: u32,
        height: u32,
        z_to_metres: f64,
    },
    LazyGeocellUrl {
        url: String,
        lat_deg: f64,
        lon_deg: f64,
    },
}

pub(super) enum LayerProbeJob {
    /// 1 scene (`SingleRaster`, `BandMath`, non-diff `Timeline`) or 1..N
    /// topmost-first scenes (`CatalogMosaic`) with cloud-hole/nodata fallthrough.
    SceneStack { scenes: Vec<SceneProbeJob> },
    /// Dual-epoch scalar diff (`B - A` or `A - B` per `diff_sign`): 1-element
    /// stacks for `Timeline` `ScalarDiff` or 1..N topmost-first stacks for
    /// `CatalogMosaicDiff`.
    DiffStack {
        formula_label: String,
        label_a: String,
        label_b: String,
        diff_sign: DiffSign,
        scenes_a: Vec<DiffSceneJob>,
        scenes_b: Vec<DiffSceneJob>,
    },
    /// Analytical `3×3` terrain relief (`Elevation`, `Slope (°)`, `Aspect`),
    /// backed by an open DEM asset or a lazy unopened `DemMosaic` geocell URL.
    Terrain {
        source: TerrainJobSource,
        vertical_label: Option<String>,
    },
}

fn make_bm_band_slots(
    bands: &[ResolvedBandSlot<'_>],
    qa: Option<&RasterAsset>,
    qa_mask: &QaMaskConfig,
    target: ProbeTarget,
    capture_remote_refresh: bool,
) -> (Vec<ProbeBandSlot>, Option<ProbeBandInput>) {
    let band_slots = bands
        .iter()
        .map(|slot| match slot {
            ResolvedBandSlot::Open { asset, value_scale } => {
                ProbeBandSlot::Open(Box::new(ProbeBandInput::from_asset(
                    asset,
                    asset_pixel_at(asset, target.lat_deg, target.lon_deg),
                    None,
                    *value_scale,
                    capture_remote_refresh,
                )))
            }
            ResolvedBandSlot::Unavailable { label } => ProbeBandSlot::Unavailable {
                label: label.clone(),
            },
        })
        .collect();
    let qa_input = qa.map(|a| {
        ProbeBandInput::from_asset(
            a,
            asset_pixel_at(a, target.lat_deg, target.lon_deg),
            Some(qa_mask),
            1.0,
            capture_remote_refresh,
        )
    });
    (band_slots, qa_input)
}

fn build_scene_probe_job(
    scene: &ResolvedScene<'_>,
    band_math_style: Option<&BandMathStyle>,
    categorical_palette: Option<CategoricalPaletteId>,
    target: ProbeTarget,
    capture_remote_refresh: bool,
) -> SceneProbeJob {
    let content = match &scene.content {
        ResolvedSceneContent::Single(asset) => SceneProbeContent::Single {
            input: Box::new(ProbeBandInput::from_asset(
                asset,
                scene.pixel,
                None,
                1.0,
                capture_remote_refresh,
            )),
            categorical_palette,
        },
        ResolvedSceneContent::Bands { bands, qa, .. } => {
            if let Some(style) = band_math_style {
                let qa_mask = QaMaskConfig::from_style(style);
                let (band_slots, qa_input) =
                    make_bm_band_slots(bands, *qa, &qa_mask, target, capture_remote_refresh);
                SceneProbeContent::BandMath {
                    expr: style.compiled_expr().map(Box::new),
                    formula_label: style.recipe_label().to_owned(),
                    qa_mask,
                    bands: band_slots,
                    qa: qa_input.map(Box::new),
                }
            } else if let Some(first_asset) = bands.first().and_then(ResolvedBandSlot::asset) {
                SceneProbeContent::Single {
                    input: Box::new(ProbeBandInput::from_asset(
                        first_asset,
                        scene.pixel,
                        None,
                        1.0,
                        capture_remote_refresh,
                    )),
                    categorical_palette,
                }
            } else {
                SceneProbeContent::BandMath {
                    expr: None,
                    formula_label: String::new(),
                    qa_mask: QaMaskConfig::disabled(),
                    bands: Vec::new(),
                    qa: None,
                }
            }
        }
    };
    SceneProbeJob {
        provenance: scene.provenance.clone(),
        pixel: scene.pixel,
        content,
    }
}

fn build_diff_scene_job(
    scene: &ResolvedScene<'_>,
    band_math_style: Option<&BandMathStyle>,
    target: ProbeTarget,
    capture_remote_refresh: bool,
) -> DiffSceneJob {
    let spec = match &scene.content {
        ResolvedSceneContent::Single(asset) => DiffEpochProbeSpec {
            expr: None,
            qa_mask: QaMaskConfig::disabled(),
            bands: vec![ProbeBandInput::from_asset(
                asset,
                scene
                    .pixel
                    .or_else(|| asset_pixel_at(asset, target.lat_deg, target.lon_deg)),
                None,
                1.0,
                capture_remote_refresh,
            )],
            qa: None,
        },
        ResolvedSceneContent::Bands { bands, qa, .. } => {
            let qa_mask = band_math_style
                .map(QaMaskConfig::from_style)
                .unwrap_or_else(QaMaskConfig::disabled);
            let band_inputs = bands
                .iter()
                .filter_map(|slot| match slot {
                    ResolvedBandSlot::Open { asset, value_scale } => Some((*asset, *value_scale)),
                    ResolvedBandSlot::Unavailable { .. } => None,
                })
                .map(|(a, vs)| {
                    ProbeBandInput::from_asset(
                        a,
                        asset_pixel_at(a, target.lat_deg, target.lon_deg),
                        None,
                        vs,
                        capture_remote_refresh,
                    )
                })
                .collect();
            let qa_input = qa.map(|a| {
                ProbeBandInput::from_asset(
                    a,
                    asset_pixel_at(a, target.lat_deg, target.lon_deg),
                    Some(&qa_mask),
                    1.0,
                    capture_remote_refresh,
                )
            });
            DiffEpochProbeSpec {
                expr: band_math_style.and_then(BandMathStyle::compiled_expr),
                qa_mask,
                bands: band_inputs,
                qa: qa_input,
            }
        }
    };
    DiffSceneJob {
        provenance: scene.provenance.clone(),
        pixel: scene.pixel,
        spec,
    }
}

/// Build a self-contained [`LayerProbeJob`] snapshot for either cache-only
/// hover (`capture_remote_refresh = false`) or on-click remote-fetching inspect
/// (`capture_remote_refresh = true`), returning `(job, is_remote)`.
pub(super) fn build_layer_probe_job(
    resolved: &ResolvedProbe<'_>,
    capture_remote_refresh: bool,
) -> (LayerProbeJob, bool) {
    match &resolved.kind {
        ResolvedProbeTarget::SceneStack {
            scenes,
            band_math_style,
            categorical_palette,
            ..
        } => {
            let any_remote = scenes.iter().any(|s| s.content.is_remote());
            let jobs = scenes
                .iter()
                .map(|s| {
                    build_scene_probe_job(
                        s,
                        *band_math_style,
                        *categorical_palette,
                        resolved.target,
                        capture_remote_refresh,
                    )
                })
                .collect();
            (LayerProbeJob::SceneStack { scenes: jobs }, any_remote)
        }
        ResolvedProbeTarget::DiffStack {
            label_a,
            label_b,
            diff_sign,
            scenes_a,
            scenes_b,
            band_math_style,
            ..
        } => {
            let any_remote = scenes_a
                .iter()
                .chain(scenes_b.iter())
                .any(|s| s.content.is_remote());
            let formula_label = match (
                scenes_b
                    .first()
                    .or_else(|| scenes_a.first())
                    .map(|s| &s.content),
                *band_math_style,
            ) {
                (Some(ResolvedSceneContent::Bands { .. }), Some(style)) => {
                    format!("Δ{}", style.recipe_label())
                }
                _ => "Δ".to_owned(),
            };
            let jobs_a = scenes_a
                .iter()
                .map(|s| {
                    build_diff_scene_job(
                        s,
                        *band_math_style,
                        resolved.target,
                        capture_remote_refresh,
                    )
                })
                .collect();
            let jobs_b = scenes_b
                .iter()
                .map(|s| {
                    build_diff_scene_job(
                        s,
                        *band_math_style,
                        resolved.target,
                        capture_remote_refresh,
                    )
                })
                .collect();
            (
                LayerProbeJob::DiffStack {
                    formula_label,
                    label_a: label_a.clone(),
                    label_b: label_b.clone(),
                    diff_sign: *diff_sign,
                    scenes_a: jobs_a,
                    scenes_b: jobs_b,
                },
                any_remote,
            )
        }
        ResolvedProbeTarget::Terrain {
            source,
            vertical_label,
            ..
        } => match source {
            TerrainProbeSource::Open(asset) => {
                let input = ProbeBandInput::from_asset(
                    asset,
                    Some(resolved.target.pixel),
                    None,
                    1.0,
                    capture_remote_refresh,
                );
                let desc = asset.description();
                (
                    LayerProbeJob::Terrain {
                        source: TerrainJobSource::Open {
                            input: Box::new(input),
                            frame: Arc::clone(asset.geo().frame()),
                            width: desc.width,
                            height: desc.height,
                            z_to_metres: asset.vertical_to_metres(),
                        },
                        vertical_label: vertical_label.clone(),
                    },
                    resolved.is_remote,
                )
            }
            TerrainProbeSource::LazyGeocellUrl(url) => (
                LayerProbeJob::Terrain {
                    source: TerrainJobSource::LazyGeocellUrl {
                        url: url.clone(),
                        lat_deg: resolved.target.lat_deg,
                        lon_deg: resolved.target.lon_deg,
                    },
                    vertical_label: vertical_label.clone(),
                },
                true,
            ),
        },
    }
}

fn eval_qa_band(
    qa: Option<&mut ProbeBandInput>,
    qa_mask: &QaMaskConfig,
    sampler: &mut impl ProbeSampler,
) -> ProbeStep<QaEvalSample> {
    let Some(qa) = qa else {
        return ProbeStep::Ok(QaEvalSample::default());
    };
    if qa.pixel.is_none() {
        return ProbeStep::Ok(QaEvalSample::default());
    }
    sampler.sample_qa_neighborhood(qa, qa_mask)
}

fn eval_diff_epoch(
    ep: &mut DiffEpochProbeSpec,
    sampler: &mut impl ProbeSampler,
) -> ProbeStep<EvalPixelOutcome> {
    let mut vals = Vec::with_capacity(ep.bands.len());
    let mut has_unavailable = false;
    for b in &mut ep.bands {
        match sampler.sample_band(b) {
            ProbeStep::Cancelled => return ProbeStep::Cancelled,
            ProbeStep::Ok(BandSample::Scalar { physical, .. }) => {
                vals.push(Some(physical * b.value_scale));
            }
            ProbeStep::Ok(BandSample::Nodata) => vals.push(None),
            ProbeStep::Ok(_) => {
                has_unavailable = true;
                vals.push(None);
            }
        }
    }
    let qa_eval = if ep.qa_mask.enabled {
        let ProbeStep::Ok(res) = eval_qa_band(ep.qa.as_mut(), &ep.qa_mask, sampler) else {
            return ProbeStep::Cancelled;
        };
        res
    } else {
        QaEvalSample::default()
    };
    ProbeStep::Ok(eval_scalar_from_qa_eval(
        ep.expr.as_ref(),
        &vals,
        has_unavailable,
        qa_eval,
        &ep.qa_mask,
    ))
}

fn outcome_to_diff_sample(o: EvalPixelOutcome) -> DiffEpochSample {
    match o {
        EvalPixelOutcome::Value(v) => DiffEpochSample::Value(v),
        EvalPixelOutcome::QaMasked(_) => DiffEpochSample::Masked,
        EvalPixelOutcome::Nodata => DiffEpochSample::Nodata,
        EvalPixelOutcome::Unavailable => DiffEpochSample::Unavailable,
    }
}

/// Result of sampling a `3×3` physical elevation neighborhood for analytical
/// terrain relief cursor / Click-to-Inspect readouts.
pub(super) enum TerrainWindowOutcome {
    Window {
        window: [[Option<f64>; 3]; 3],
        has_unavailable: bool,
    },
    Nodata,
    Unavailable,
}

/// Strategy supplying single-pixel band samples and analytical `3×3` terrain
/// readouts to [`eval_layer_probe_job`] (cache-only on hover vs. batched
/// remote fetches + lazy geocell opens on Click-to-Inspect).
pub(super) trait ProbeSampler {
    fn sample_band(&mut self, input: &mut ProbeBandInput) -> ProbeStep<BandSample>;
    fn sample_qa_neighborhood(
        &mut self,
        input: &mut ProbeBandInput,
        qa_mask: &QaMaskConfig,
    ) -> ProbeStep<QaEvalSample>;
    fn sample_terrain(
        &mut self,
        source: TerrainJobSource,
        vertical_label: Option<String>,
    ) -> ProbeStep<CursorReadoutValue>;
}

/// Evaluate a QA band's center pixel and optional native-resolution dilation
/// neighborhood via `RasterSource::sample_band` (cache-only on remote COGs).
pub(super) fn sample_qa_neighborhood_via_sample_band(
    rt: &OverlayRuntime,
    input: &ProbeBandInput,
    qa_mask: &QaMaskConfig,
    cancel: &CancelToken,
) -> ProbeStep<QaEvalSample> {
    let Some((px, py)) = input.pixel else {
        return ProbeStep::Ok(QaEvalSample::default());
    };
    let (w, h) = (input.managed.width(), input.managed.height());
    let ctx = rt.decode_context_with_nodata(cancel, input.managed.nodata_override);
    let maskable_nd = input.qa_maskable_nodata;
    match qa_mask.eval_neighborhood(px, py, w, h, |nx, ny| {
        match input
            .managed
            .source
            .sample_band(input.managed.spec, nx, ny, &ctx)
        {
            Ok(BandSample::Categorical(c)) => QaPixelSample::Value(c),
            Ok(BandSample::Nodata) => match maskable_nd {
                Some(v) => QaPixelSample::Value(v),
                None => QaPixelSample::Nodata,
            },
            Ok(BandSample::Unavailable) => QaPixelSample::Unavailable,
            Ok(_) => QaPixelSample::Nodata,
            Err(err) if err.is_cancelled() => QaPixelSample::Cancelled,
            Err(_) => QaPixelSample::Unavailable,
        }
    }) {
        Some(eval) => ProbeStep::Ok(eval),
        None => ProbeStep::Cancelled,
    }
}

/// Return `true` when `SharedChunkCache` (`f32` scientific / `u8|u16`
/// categorical) preserves the source band's exact numeric precision so warm
/// cache hits satisfy cursor & Click-to-Inspect probes without native-`f64`
/// `RegionChunk` re-decoding. `U32`/`I32`/`F64` scientific rasters return
/// `false` so they decode natively in `f64` via `read_region_chunk`.
pub(super) fn is_lossless_in_chunk_cache(input: &ProbeBandInput) -> bool {
    match input.managed.spec.format {
        PixelFormat::R8Uint | PixelFormat::R16Uint => true,
        PixelFormat::R32Float => input
            .managed
            .source
            .description()
            .band_info(input.managed.spec.band)
            .is_some_and(|b| {
                matches!(
                    b.sample_type,
                    SampleType::U8
                        | SampleType::I8
                        | SampleType::U16
                        | SampleType::I16
                        | SampleType::F16
                        | SampleType::F32
                )
            }),
        PixelFormat::Rgba8UnormSrgb => true,
    }
}

/// Sample a `3×3` elevation neighborhood via `RasterSource::sample_band`,
/// probing the center pixel first (short-circuiting on `Nodata` or
/// `Unavailable`) and setting `has_unavailable` strictly when an in-bounds
/// neighbor returns `BandSample::Unavailable` (never on `Nodata`).
pub(super) fn sample_terrain_3x3_via_sample_band(
    rt: &OverlayRuntime,
    input: &ProbeBandInput,
    px: u32,
    py: u32,
    width: u32,
    height: u32,
    cancel: &CancelToken,
) -> ProbeStep<TerrainWindowOutcome> {
    if px >= width || py >= height {
        return ProbeStep::Ok(TerrainWindowOutcome::Nodata);
    }
    let ctx = rt.decode_context_with_nodata(cancel, input.managed.nodata_override);
    let center = match input
        .managed
        .source
        .sample_band(input.managed.spec, px, py, &ctx)
    {
        Ok(BandSample::Scalar { physical, .. }) => physical,
        Ok(BandSample::Nodata) => return ProbeStep::Ok(TerrainWindowOutcome::Nodata),
        Ok(_) => return ProbeStep::Ok(TerrainWindowOutcome::Unavailable),
        Err(err) if err.is_cancelled() => return ProbeStep::Cancelled,
        Err(_) => return ProbeStep::Ok(TerrainWindowOutcome::Unavailable),
    };
    let mut window = [[None; 3]; 3];
    window[1][1] = Some(center);
    let mut has_unavailable = false;
    for dy in -1_i32..=1 {
        let ny = py as i64 + i64::from(dy);
        if ny < 0 || ny >= i64::from(height) {
            continue;
        }
        for dx in -1_i32..=1 {
            if dx == 0 && dy == 0 {
                continue;
            }
            let nx = px as i64 + i64::from(dx);
            if nx < 0 || nx >= i64::from(width) {
                continue;
            }
            match input
                .managed
                .source
                .sample_band(input.managed.spec, nx as u32, ny as u32, &ctx)
            {
                Ok(BandSample::Scalar { physical, .. }) => {
                    window[(dy + 1) as usize][(dx + 1) as usize] = Some(physical);
                }
                Ok(BandSample::Nodata) => {}
                Ok(_) => {
                    has_unavailable = true;
                }
                Err(err) if err.is_cancelled() => return ProbeStep::Cancelled,
                Err(_) => {
                    has_unavailable = true;
                }
            }
        }
    }
    ProbeStep::Ok(TerrainWindowOutcome::Window {
        window,
        has_unavailable,
    })
}

/// Read the `3×3` physical elevation neighborhood around `(px, py)` from a
/// local raster while honoring `input.managed.nodata_override` across all 9 neighbors:
/// - Lossless `SharedChunkCache` types (`U8`/`I8`/`U16`/`I16`/`F16`/`F32`)
///   sample directly via `sample_band` (zero per-move `Vec<f64>` allocation and
///   enforces `MAX_CURSOR_CHUNK_BYTES`).
/// - High-precision `U32`/`I32`/`F64` rasters decode each covered chunk at most
///   once in native `f64` via `plan_region_chunks` + `read_region_chunk`.
pub(super) fn sample_local_terrain_3x3(
    rt: &OverlayRuntime,
    input: &ProbeBandInput,
    px: u32,
    py: u32,
    width: u32,
    height: u32,
    cancel: &CancelToken,
) -> ProbeStep<TerrainWindowOutcome> {
    if px >= width || py >= height {
        return ProbeStep::Ok(TerrainWindowOutcome::Nodata);
    }
    if is_lossless_in_chunk_cache(input) {
        return sample_terrain_3x3_via_sample_band(rt, input, px, py, width, height, cancel);
    }
    let rect = PixelRect::neighborhood_3x3(px, py, width, height);
    let plans = match input
        .managed
        .source
        .plan_region_chunks(input.managed.spec, rect)
    {
        Ok(plans) => plans,
        Err(err) if err.is_cancelled() => return ProbeStep::Cancelled,
        Err(_) => return ProbeStep::Ok(TerrainWindowOutcome::Unavailable),
    };
    let ctx = rt.decode_context_with_nodata(cancel, input.managed.nodata_override);
    let mut chunks = Vec::with_capacity(plans.len());
    for plan in plans {
        if cancel.is_cancelled() {
            return ProbeStep::Cancelled;
        }
        let chunk = match input.managed.source.read_region_chunk(
            input.managed.spec,
            plan.chunk_index,
            ChunkCachePolicy::ReadWrite,
            &ctx,
        ) {
            Ok(chunk) => chunk,
            Err(err) if err.is_cancelled() => return ProbeStep::Cancelled,
            Err(_) => return ProbeStep::Ok(TerrainWindowOutcome::Unavailable),
        };
        if !matches!(chunk.values, RegionChunkValues::ScalarF64(_)) {
            return ProbeStep::Ok(TerrainWindowOutcome::Unavailable);
        }
        chunks.push(chunk);
    }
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

/// Evaluate an already-open terrain band's `3×3` window via `sample_3x3` into
/// a quantitative [`CursorReadoutValue::Terrain`] readout, shared across hover
/// and Click-to-Inspect (both open and lazily-opened `DemMosaic` geocells).
pub(super) fn eval_open_terrain(
    mut input: ProbeBandInput,
    frame: &Frame,
    width: u32,
    height: u32,
    z_to_metres: f64,
    vertical_label: Option<String>,
    sample_3x3: impl FnOnce(&mut ProbeBandInput, u32, u32, u32, u32) -> ProbeStep<TerrainWindowOutcome>,
) -> ProbeStep<CursorReadoutValue> {
    let Some((px, py)) = input.pixel else {
        return ProbeStep::Ok(CursorReadoutValue::Nodata);
    };
    let (window, has_unavailable) = match sample_3x3(&mut input, px, py, width, height) {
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
    let Some(sample) = sample_terrain_from_3x3(frame, width, height, px, py, window, z_to_metres)
    else {
        return ProbeStep::Ok(CursorReadoutValue::Nodata);
    };
    ProbeStep::Ok(CursorReadoutValue::Terrain {
        elevation: sample.elevation,
        slope_deg: sample.slope_deg,
        aspect_deg: sample.aspect_deg,
        vertical_label,
        has_unavailable,
    })
}

fn eval_band_math_inputs(
    expr: Option<&CompiledBandExpr>,
    formula_label: String,
    qa_mask: &QaMaskConfig,
    bands: &mut [ProbeBandSlot],
    qa: Option<&mut ProbeBandInput>,
    sampler: &mut impl ProbeSampler,
) -> ProbeStep<CursorReadoutValue> {
    let mut channels = Vec::with_capacity(bands.len());
    let mut has_unavailable = false;
    for slot in bands {
        match slot {
            ProbeBandSlot::Open(b) => match sampler.sample_band(b) {
                ProbeStep::Cancelled => return ProbeStep::Cancelled,
                ProbeStep::Ok(BandSample::Scalar { physical, .. }) => {
                    channels.push((
                        b.label.clone(),
                        BandChannelSample::Value(physical * b.value_scale),
                    ));
                }
                ProbeStep::Ok(BandSample::Nodata) => {
                    channels.push((b.label.clone(), BandChannelSample::Nodata));
                }
                ProbeStep::Ok(_) => {
                    has_unavailable = true;
                    channels.push((b.label.clone(), BandChannelSample::Unavailable));
                }
            },
            ProbeBandSlot::Unavailable { label } => {
                has_unavailable = true;
                channels.push((label.clone(), BandChannelSample::Unavailable));
            }
        }
    }
    // Always sample QA when present so the readout can display the
    // QA class/flag description even when cloud masking is toggled off,
    // applying native-resolution dilation when QA masking is active.
    let ProbeStep::Ok(qa_eval) = eval_qa_band(qa, qa_mask, sampler) else {
        return ProbeStep::Cancelled;
    };
    let qa_value = qa_eval.center_value;
    if qa_eval.center_unavailable && qa_mask.enabled {
        has_unavailable = true;
    }
    if channels
        .iter()
        .all(|(_, v)| matches!(v, BandChannelSample::Unavailable))
        && qa_value.is_none()
    {
        return ProbeStep::Ok(CursorReadoutValue::Unavailable);
    }
    let qa_masked = qa_eval.is_masked();
    let qa_masked_by = qa_eval.masked_by;
    let qa_masked_label = qa_masked_by.and_then(|v| qa_mask.schema.describe_value(v));
    // Intentionally compute scalar expression even when `qa_masked` is true so
    // hover and Click-to-Inspect readouts show the underlying index alongside
    // the masked QA badge.
    let computed = expr.and_then(|compiled| {
        let n = compiled.required_bands();
        if channels.len() < n {
            return None;
        }
        let mut vals = [f64::NAN; 4];
        for (i, slot) in vals.iter_mut().enumerate().take(n) {
            if let Some(v) = channels[i].1.value() {
                *slot = v;
            }
        }
        let v = compiled.eval_f64(&vals);
        v.is_finite().then_some(v)
    });
    ProbeStep::Ok(CursorReadoutValue::BandMath(BandMathReadout {
        formula_label,
        is_scalar: expr.is_some(),
        computed,
        channels,
        qa_value,
        qa_label: qa_value.and_then(|v| qa_mask.schema.describe_value(v)),
        qa_masked,
        qa_masked_by,
        qa_masked_label,
        has_unavailable,
    }))
}

struct DiffStackEval {
    outcome: EvalPixelOutcome,
    provenance: Option<SceneProvenance>,
    pixel: Option<(u32, u32)>,
}

fn eval_diff_stack(
    scenes: &mut [DiffSceneJob],
    sampler: &mut impl ProbeSampler,
) -> ProbeStep<DiffStackEval> {
    let mut fallback: Option<DiffStackEval> = None;
    for scene in scenes {
        let ProbeStep::Ok(outcome) = eval_diff_epoch(&mut scene.spec, sampler) else {
            return ProbeStep::Cancelled;
        };
        match outcome {
            EvalPixelOutcome::Value(_) | EvalPixelOutcome::Unavailable => {
                return ProbeStep::Ok(DiffStackEval {
                    outcome,
                    provenance: scene.provenance.clone(),
                    pixel: scene.pixel,
                });
            }
            EvalPixelOutcome::QaMasked(_) | EvalPixelOutcome::Nodata => {
                if fallback.is_none() {
                    fallback = Some(DiffStackEval {
                        outcome,
                        provenance: scene.provenance.clone(),
                        pixel: scene.pixel,
                    });
                }
            }
        }
    }
    ProbeStep::Ok(fallback.unwrap_or(DiffStackEval {
        outcome: EvalPixelOutcome::Nodata,
        provenance: None,
        pixel: None,
    }))
}

/// Evaluate `job` using caller-provided [`ProbeSampler`], returning `None` if
/// cancelled.
pub(super) fn eval_layer_probe_job(
    job: LayerProbeJob,
    sampler: &mut impl ProbeSampler,
) -> Option<EvaluatedProbe> {
    match job {
        LayerProbeJob::SceneStack { mut scenes } => {
            let last_idx = scenes.len().saturating_sub(1);
            let mut fallback: Option<EvaluatedProbe> = None;
            for (idx, scene) in scenes.iter_mut().enumerate() {
                let has_fallthrough = idx < last_idx;
                let val = match &mut scene.content {
                    SceneProbeContent::Single {
                        input,
                        categorical_palette,
                    } => match sampler.sample_band(input) {
                        ProbeStep::Cancelled => return None,
                        ProbeStep::Ok(BandSample::Rgba(rgba))
                            if rgba[3] > 0 || (!has_fallthrough && fallback.is_none()) =>
                        {
                            return Some(EvaluatedProbe {
                                value: CursorReadoutValue::Rgba(rgba),
                                provenance: scene.provenance.clone(),
                                pixel: scene.pixel,
                            });
                        }
                        ProbeStep::Ok(BandSample::Rgba(_)) | ProbeStep::Ok(BandSample::Nodata) => {
                            CursorReadoutValue::Nodata
                        }
                        ProbeStep::Ok(BandSample::Scalar { raw, physical }) => {
                            return Some(EvaluatedProbe {
                                value: CursorReadoutValue::Scalar { raw, physical },
                                provenance: scene.provenance.clone(),
                                pixel: scene.pixel,
                            });
                        }
                        ProbeStep::Ok(BandSample::Categorical(class_id)) => {
                            return Some(EvaluatedProbe {
                                value: CursorReadoutValue::Categorical {
                                    class_id,
                                    class_name: categorical_palette
                                        .and_then(|pal| pal.class_name(class_id)),
                                },
                                provenance: scene.provenance.clone(),
                                pixel: scene.pixel,
                            });
                        }
                        ProbeStep::Ok(BandSample::Unavailable) => {
                            return Some(EvaluatedProbe {
                                value: CursorReadoutValue::Unavailable,
                                provenance: scene.provenance.clone(),
                                pixel: scene.pixel,
                            });
                        }
                    },
                    SceneProbeContent::BandMath {
                        expr,
                        formula_label,
                        qa_mask,
                        bands,
                        qa,
                    } => {
                        let ProbeStep::Ok(val) = eval_band_math_inputs(
                            expr.as_deref(),
                            formula_label.clone(),
                            qa_mask,
                            bands,
                            qa.as_deref_mut(),
                            sampler,
                        ) else {
                            return None;
                        };
                        if !has_fallthrough && fallback.is_none() {
                            return Some(EvaluatedProbe {
                                value: val,
                                provenance: scene.provenance.clone(),
                                pixel: scene.pixel,
                            });
                        }
                        match &val {
                            CursorReadoutValue::Unavailable => {
                                return Some(EvaluatedProbe {
                                    value: val,
                                    provenance: scene.provenance.clone(),
                                    pixel: scene.pixel,
                                });
                            }
                            CursorReadoutValue::BandMath(bm) => {
                                if bm.has_unavailable {
                                    return Some(EvaluatedProbe {
                                        value: val,
                                        provenance: scene.provenance.clone(),
                                        pixel: scene.pixel,
                                    });
                                }
                                let is_valid_unmasked = !bm.qa_masked
                                    && if bm.is_scalar {
                                        bm.computed.is_some()
                                    } else {
                                        !bm.channels.is_empty()
                                            && bm.channels.iter().all(|(_, s)| s.value().is_some())
                                    };
                                if is_valid_unmasked {
                                    return Some(EvaluatedProbe {
                                        value: val,
                                        provenance: scene.provenance.clone(),
                                        pixel: scene.pixel,
                                    });
                                }
                            }
                            _ => {}
                        }
                        val
                    }
                };
                if fallback.is_none() {
                    fallback = Some(EvaluatedProbe {
                        value: val,
                        provenance: scene.provenance.clone(),
                        pixel: scene.pixel,
                    });
                }
            }
            Some(fallback.unwrap_or_else(|| EvaluatedProbe::value_only(CursorReadoutValue::Nodata)))
        }
        LayerProbeJob::DiffStack {
            formula_label,
            label_a,
            label_b,
            diff_sign,
            mut scenes_a,
            mut scenes_b,
        } => {
            let ProbeStep::Ok(eval_a) = eval_diff_stack(&mut scenes_a, sampler) else {
                return None;
            };
            let ProbeStep::Ok(eval_b) = eval_diff_stack(&mut scenes_b, sampler) else {
                return None;
            };
            let (outcome_a, prov_a) = (eval_a.outcome, eval_a.provenance);
            let (outcome_b, prov_b, px_b) = (eval_b.outcome, eval_b.provenance, eval_b.pixel);
            let sample_a = outcome_to_diff_sample(outcome_a);
            let sample_b = outcome_to_diff_sample(outcome_b);
            let has_unavailable = matches!(sample_a, DiffEpochSample::Unavailable)
                || matches!(sample_b, DiffEpochSample::Unavailable);
            let provenance = prov_b.clone().or_else(|| prov_a.clone());
            if matches!(sample_a, DiffEpochSample::Unavailable)
                && matches!(sample_b, DiffEpochSample::Unavailable)
            {
                return Some(EvaluatedProbe {
                    value: CursorReadoutValue::Unavailable,
                    provenance,
                    pixel: px_b,
                });
            }
            let delta = match eval_temporal_delta(outcome_a, outcome_b, diff_sign) {
                EvalPixelOutcome::Value(d) => Some(d),
                _ => None,
            };
            let eff_label_a = prov_a.map_or(label_a, |p| p.date_label);
            let eff_label_b = prov_b.map_or(label_b, |p| p.date_label);
            Some(EvaluatedProbe {
                value: CursorReadoutValue::TemporalDiff(TemporalDiffReadout {
                    formula_label,
                    label_a: eff_label_a,
                    label_b: eff_label_b,
                    sample_a,
                    sample_b,
                    delta,
                    has_unavailable,
                }),
                provenance,
                pixel: px_b,
            })
        }
        LayerProbeJob::Terrain {
            source,
            vertical_label,
        } => match sampler.sample_terrain(source, vertical_label) {
            ProbeStep::Cancelled => None,
            ProbeStep::Ok(val) => Some(EvaluatedProbe::value_only(val)),
        },
    }
}

struct HoverSampler<'a> {
    rt: &'a OverlayRuntime,
    cancel: &'a CancelToken,
}

impl ProbeSampler for HoverSampler<'_> {
    fn sample_band(&mut self, input: &mut ProbeBandInput) -> ProbeStep<BandSample> {
        let Some((px, py)) = input.pixel else {
            return ProbeStep::Ok(BandSample::Nodata);
        };
        let ctx = self
            .rt
            .decode_context_with_nodata(self.cancel, input.managed.nodata_override);
        match input
            .managed
            .source
            .sample_band(input.managed.spec, px, py, &ctx)
        {
            Ok(sample) => ProbeStep::Ok(sample),
            Err(err) if err.is_cancelled() => ProbeStep::Cancelled,
            Err(_) => ProbeStep::Ok(BandSample::Unavailable),
        }
    }

    fn sample_qa_neighborhood(
        &mut self,
        input: &mut ProbeBandInput,
        qa_mask: &QaMaskConfig,
    ) -> ProbeStep<QaEvalSample> {
        sample_qa_neighborhood_via_sample_band(self.rt, input, qa_mask, self.cancel)
    }

    fn sample_terrain(
        &mut self,
        source: TerrainJobSource,
        vertical_label: Option<String>,
    ) -> ProbeStep<CursorReadoutValue> {
        let TerrainJobSource::Open {
            input,
            frame,
            width,
            height,
            z_to_metres,
        } = source
        else {
            return ProbeStep::Ok(CursorReadoutValue::Unavailable);
        };
        eval_open_terrain(
            *input,
            &frame,
            width,
            height,
            z_to_metres,
            vertical_label,
            |inp, px, py, w, h| {
                if !inp.managed.source.is_remote() {
                    sample_local_terrain_3x3(self.rt, inp, px, py, w, h, self.cancel)
                } else {
                    sample_terrain_3x3_via_sample_band(self.rt, inp, px, py, w, h, self.cancel)
                }
            },
        )
    }
}

pub(super) fn build_probe_job(
    resolved: &ResolvedProbe<'_>,
    cancel: CancelToken,
    rt: Arc<OverlayRuntime>,
    probe_guard: CursorProbeGuard,
) -> Option<(DecodeJob, bool)> {
    let (ref_asset, queued_bytes) = match &resolved.kind {
        ResolvedProbeTarget::SceneStack { scenes, .. } => {
            let first = scenes.first()?;
            let bytes = if scenes.len() > 1 {
                12_288
            } else {
                match first.content {
                    ResolvedSceneContent::Single(_) => 4096,
                    ResolvedSceneContent::Bands { .. } => 8192,
                }
            };
            (first.content.reference_asset()?, bytes)
        }
        ResolvedProbeTarget::DiffStack {
            scenes_a, scenes_b, ..
        } => {
            let first = scenes_b.first().or_else(|| scenes_a.first())?;
            let bytes = if scenes_a.len() > 1 || scenes_b.len() > 1 {
                16_384
            } else {
                12_288
            };
            (first.content.reference_asset()?, bytes)
        }
        ResolvedProbeTarget::Terrain {
            source: TerrainProbeSource::Open(asset),
            ..
        } => (*asset, 4096),
        ResolvedProbeTarget::Terrain {
            source: TerrainProbeSource::LazyGeocellUrl(_),
            ..
        } => return None,
    };
    let (layer_job, is_remote) = build_layer_probe_job(resolved, false);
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
        priority: veldmap_core::tile::TilePriority::default(),
        queued_bytes,
        cancel,
        work: Box::new(move || {
            let mut sampler = HoverSampler {
                rt: &rt,
                cancel: &job_cancel,
            };
            if let Some(evaluated) = eval_layer_probe_job(layer_job, &mut sampler) {
                probe_guard.resolve(evaluated.value, evaluated.provenance, evaluated.pixel);
            } else {
                probe_guard.clear_transient();
            }
        }),
    };
    Some((job, is_remote))
}

#[cfg(test)]
mod tests {
    use super::*;

    use veldmap_core::budget::MemoryBudget;
    use veldmap_core::domain::QaMaskSchema;
    use veldmap_core::expr::BandExpr;
    use veldmap_core::tile::{BandKey, SourceFingerprint, SourceId, TileStreamSpec};
    use veldmap_raster::{
        BandInfo, DecodeContext, LevelPlan, PyramidMeta, RasterDescription, RasterError,
        RasterSource, ServeMode, TileEmit, TwoLaneDecodePool, TwoLaneDecodePoolConfig,
    };

    use crate::gpu_tiles::PendingUploads;
    use crate::layers::runtime::{OverlayRuntime, OverlayRuntimeDeps};

    struct SeamTestSource<F> {
        id: SourceId,
        fp: SourceFingerprint,
        desc: RasterDescription,
        sample_fn: F,
    }

    impl<F> SeamTestSource<F>
    where
        F: Fn(u32, u32) -> BandSample + Send + Sync + 'static,
    {
        fn arc(
            key: &str,
            width: u32,
            height: u32,
            format: PixelFormat,
            sample_type: SampleType,
            sample_fn: F,
        ) -> Arc<dyn RasterSource> {
            let id = SourceId::from_stable_key(key);
            let mut digest = [0u8; 32];
            for (dst, &b) in digest.iter_mut().zip(key.as_bytes()) {
                *dst = b;
            }
            Arc::new(Self {
                id,
                fp: SourceFingerprint::from_digest(digest),
                desc: RasterDescription {
                    width,
                    height,
                    bands: vec![BandInfo {
                        band_key: BandKey::Index(0),
                        index: 0,
                        name: None,
                        units: None,
                        pixel_format: format,
                        sample_type,
                        scale: 1.0,
                        offset: 0.0,
                        has_embedded_scale_offset: false,
                        nodata: None,
                        channels: 1,
                        has_alpha: false,
                        has_sparse_chunks: false,
                    }],
                    ties: Vec::new(),
                    placement: None,
                    geographic_crs: None,
                    vertical_datum: None,
                    vertical_units: None,
                    vertical_units_explicit: false,
                    binding_trouble: None,
                    levels: vec![LevelPlan {
                        serve: ServeMode::Pointwise,
                        estimated_peak_bytes: 1024,
                        fits: true,
                    }],
                },
                sample_fn,
            })
        }
    }

    impl<F> RasterSource for SeamTestSource<F>
    where
        F: Fn(u32, u32) -> BandSample + Send + Sync + 'static,
    {
        fn fingerprint(&self) -> SourceFingerprint {
            self.fp
        }
        fn source_id(&self) -> SourceId {
            self.id
        }
        fn description(&self) -> &RasterDescription {
            &self.desc
        }
        fn pyramid_meta(&self, spec: TileStreamSpec) -> Result<PyramidMeta, RasterError> {
            Ok(PyramidMeta {
                source: self.id,
                spec,
                levels: self.desc.levels.clone(),
            })
        }
        fn pass_peak_bytes(&self, _spec: TileStreamSpec) -> u64 {
            1024
        }
        fn produce_pass(
            &self,
            _spec: TileStreamSpec,
            _ctx: &DecodeContext<'_>,
            _emit: TileEmit<'_>,
        ) -> Result<(), RasterError> {
            Ok(())
        }
        fn sample_band(
            &self,
            _spec: TileStreamSpec,
            px: u32,
            py: u32,
            _ctx: &DecodeContext<'_>,
        ) -> Result<BandSample, RasterError> {
            Ok((self.sample_fn)(px, py))
        }
    }

    fn test_runtime() -> (Arc<OverlayRuntime>, TwoLaneDecodePool, CancelToken) {
        let budget = MemoryBudget::default();
        let shutdown = CancelToken::new();
        let pool = TwoLaneDecodePool::spawn(
            TwoLaneDecodePoolConfig::from_budget(&budget),
            shutdown.clone(),
        );
        let pending = PendingUploads::with_max_queued_bytes(budget.queued_upload_bytes);
        let done_tx = pending.sender().expect("done_tx");
        let rt = Arc::new(OverlayRuntime::new(OverlayRuntimeDeps {
            budget,
            disk_cache: None,
            tile_writer: None,
            net: None,
            cog_header_cache: None,
            fast_pool: pool.fast_handle(),
            bulk_pool: pool.bulk_handle(),
            remote_pool: pool.fast_handle(),
            done_tx,
            wakeup: Arc::new(|| {}),
            shutdown: shutdown.clone(),
        }));
        (rt, pool, shutdown)
    }

    fn make_probe_input(
        label: &str,
        source: Arc<dyn RasterSource>,
        format: PixelFormat,
        pixel: (u32, u32),
    ) -> ProbeBandInput {
        let spec = TileStreamSpec::new(BandKey::Index(0), format, 0, 1);
        ProbeBandInput {
            label: label.to_owned(),
            managed: ManagedBandSource::new(source, spec, NodataOverride::default(), None, None),
            pixel: Some(pixel),
            value_scale: 1.0,
            qa_maskable_nodata: None,
        }
    }

    #[test]
    fn hover_sampler_returns_cached_center_next_to_uncached_qa_chunk_boundary_without_halting_fallthrough()
     {
        let (rt, _pool, shutdown) = test_runtime();
        let cancel = shutdown.child_token();

        let (w, h) = (32u32, 32u32);
        // Chunk boundary at x = 16: x < 16 is cached, x >= 16 is uncached (`Unavailable`).
        // Pixel (15, 5) sits directly adjacent to the uncached chunk seam!
        let qa_seam_clear = SeamTestSource::arc(
            "qa-seam-clear",
            w,
            h,
            PixelFormat::R8Uint,
            SampleType::U8,
            |x, _| {
                if x >= 16 {
                    BandSample::Unavailable
                } else {
                    BandSample::Categorical(4) // Vegetation
                }
            },
        );
        // Same seam, but cached left neighbor (14, 5) is SCL=9 Cloud High Prob.
        let qa_seam_cloud_edge = SeamTestSource::arc(
            "qa-seam-cloud-edge",
            w,
            h,
            PixelFormat::R8Uint,
            SampleType::U8,
            |x, y| {
                if x >= 16 {
                    BandSample::Unavailable
                } else if x == 14 && y == 5 {
                    BandSample::Categorical(9) // Cloud High Prob.
                } else {
                    BandSample::Categorical(4) // Vegetation
                }
            },
        );
        let nir_src = SeamTestSource::arc(
            "nir-seam",
            w,
            h,
            PixelFormat::R32Float,
            SampleType::F32,
            |_, _| BandSample::Scalar {
                raw: 0.75,
                physical: 0.75,
            },
        );
        let red_src = SeamTestSource::arc(
            "red-seam",
            w,
            h,
            PixelFormat::R32Float,
            SampleType::F32,
            |_, _| BandSample::Scalar {
                raw: 0.25,
                physical: 0.25,
            },
        );
        let nodata_src = SeamTestSource::arc(
            "nodata-seam",
            w,
            h,
            PixelFormat::R32Float,
            SampleType::F32,
            |_, _| BandSample::Nodata,
        );

        let schema = QaMaskSchema::sentinel2_scl();
        let qa_mask = QaMaskConfig {
            mask_bits: schema.default_masked_bits_for_recipe("ndvi"),
            schema,
            enabled: true,
            dilate_radius_px: 1,
        };
        let ndvi = BandExpr::normalized_diff(0, 1).compile().expect("compile");

        // 1. Verify decoupled center vs neighbor unavailability on `sample_qa_neighborhood_via_sample_band`:
        //    center (15, 5) is cached (`center_unavailable == false`), while neighbor (16, 5) is uncached
        //    (`neighbor_unavailable == true`), so `ClickInspectSampler`'s `!eval.any_unavailable()` check
        //    remains strict and triggers a batched remote fetch!
        let qa_in = make_probe_input(
            "SCL",
            Arc::clone(&qa_seam_clear),
            PixelFormat::R8Uint,
            (15, 5),
        );
        let ProbeStep::Ok(qa_eval) =
            sample_qa_neighborhood_via_sample_band(&rt, &qa_in, &qa_mask, &cancel)
        else {
            panic!("not cancelled");
        };
        assert_eq!(qa_eval.center_value, Some(4));
        assert_eq!(qa_eval.masked_by, None);
        assert!(!qa_eval.center_unavailable);
        assert!(qa_eval.neighbor_unavailable);
        assert!(qa_eval.any_unavailable());

        // 2. Single-scene BandMath hover next to uncached QA chunk boundary returns valid NDVI
        //    (`computed = 0.5`, `has_unavailable = false`), NEVER `Unavailable` / `n/a`!
        let mut hover = HoverSampler {
            rt: &rt,
            cancel: &cancel,
        };
        let job_single = LayerProbeJob::SceneStack {
            scenes: vec![SceneProbeJob {
                provenance: None,
                pixel: Some((15, 5)),
                content: SceneProbeContent::BandMath {
                    expr: Some(Box::new(ndvi)),
                    formula_label: "NDVI".to_owned(),
                    qa_mask: qa_mask.clone(),
                    bands: vec![
                        ProbeBandSlot::Open(Box::new(make_probe_input(
                            "NIR",
                            Arc::clone(&nir_src),
                            PixelFormat::R32Float,
                            (15, 5),
                        ))),
                        ProbeBandSlot::Open(Box::new(make_probe_input(
                            "Red",
                            Arc::clone(&red_src),
                            PixelFormat::R32Float,
                            (15, 5),
                        ))),
                    ],
                    qa: Some(Box::new(make_probe_input(
                        "SCL",
                        Arc::clone(&qa_seam_clear),
                        PixelFormat::R8Uint,
                        (15, 5),
                    ))),
                },
            }],
        };
        let eval_single = eval_layer_probe_job(job_single, &mut hover).expect("evaluated");
        let CursorReadoutValue::BandMath(bm) = eval_single.value else {
            panic!("expected BandMath readout, got {:?}", eval_single.value);
        };
        assert!((bm.computed.expect("computed") - 0.5).abs() < 1e-9);
        assert_eq!(bm.qa_value, Some(4));
        assert!(!bm.qa_masked);
        assert!(!bm.has_unavailable);

        // 3. Multi-scene SceneStack: Scene 1 has Nodata optical bands + cached QA center next to
        //    uncached QA seam -> HoverSampler MUST fall through to valid Scene 2 instead of halting!
        let prov2 = SceneProvenance {
            scene_id: "SCENE_2_FALLBACK".to_owned(),
            acquisition_utc: Some("2025-07-10T10:00:00Z".to_owned()),
            date_label: "2025-07-10".to_owned(),
            mgrs_tile: Some("32TLS".to_owned()),
            cloud_cover: Some(1.0),
        };
        let job_stack = LayerProbeJob::SceneStack {
            scenes: vec![
                SceneProbeJob {
                    provenance: None,
                    pixel: Some((15, 5)),
                    content: SceneProbeContent::BandMath {
                        expr: Some(Box::new(ndvi)),
                        formula_label: "NDVI".to_owned(),
                        qa_mask: qa_mask.clone(),
                        bands: vec![
                            ProbeBandSlot::Open(Box::new(make_probe_input(
                                "NIR",
                                Arc::clone(&nodata_src),
                                PixelFormat::R32Float,
                                (15, 5),
                            ))),
                            ProbeBandSlot::Open(Box::new(make_probe_input(
                                "Red",
                                Arc::clone(&nodata_src),
                                PixelFormat::R32Float,
                                (15, 5),
                            ))),
                        ],
                        qa: Some(Box::new(make_probe_input(
                            "SCL",
                            Arc::clone(&qa_seam_clear),
                            PixelFormat::R8Uint,
                            (15, 5),
                        ))),
                    },
                },
                SceneProbeJob {
                    provenance: Some(prov2.clone()),
                    pixel: Some((15, 5)),
                    content: SceneProbeContent::BandMath {
                        expr: Some(Box::new(ndvi)),
                        formula_label: "NDVI".to_owned(),
                        qa_mask: qa_mask.clone(),
                        bands: vec![
                            ProbeBandSlot::Open(Box::new(make_probe_input(
                                "NIR",
                                Arc::clone(&nir_src),
                                PixelFormat::R32Float,
                                (15, 5),
                            ))),
                            ProbeBandSlot::Open(Box::new(make_probe_input(
                                "Red",
                                Arc::clone(&red_src),
                                PixelFormat::R32Float,
                                (15, 5),
                            ))),
                        ],
                        qa: None,
                    },
                },
            ],
        };
        let eval_stack = eval_layer_probe_job(job_stack, &mut hover).expect("evaluated stack");
        assert_eq!(
            eval_stack.provenance.as_ref().map(|p| p.scene_id.as_str()),
            Some("SCENE_2_FALLBACK"),
            "uncached QA neighbor seam on Scene 1 must not block fallthrough to Scene 2"
        );
        let CursorReadoutValue::BandMath(bm_stack) = eval_stack.value else {
            panic!("expected BandMath readout");
        };
        assert!((bm_stack.computed.expect("scene 2 ndvi") - 0.5).abs() < 1e-9);

        // 4. DiffStack hover across uncached QA seam returns valid delta (0.0), not `Unavailable`.
        let diff_spec = || DiffEpochProbeSpec {
            expr: Some(ndvi),
            qa_mask: qa_mask.clone(),
            bands: vec![
                make_probe_input("NIR", Arc::clone(&nir_src), PixelFormat::R32Float, (15, 5)),
                make_probe_input("Red", Arc::clone(&red_src), PixelFormat::R32Float, (15, 5)),
            ],
            qa: Some(make_probe_input(
                "SCL",
                Arc::clone(&qa_seam_clear),
                PixelFormat::R8Uint,
                (15, 5),
            )),
        };
        let job_diff = LayerProbeJob::DiffStack {
            formula_label: "dNDVI".to_owned(),
            label_a: "A".to_owned(),
            label_b: "B".to_owned(),
            diff_sign: DiffSign::PostMinusPre,
            scenes_a: vec![DiffSceneJob {
                provenance: None,
                pixel: Some((15, 5)),
                spec: diff_spec(),
            }],
            scenes_b: vec![DiffSceneJob {
                provenance: None,
                pixel: Some((15, 5)),
                spec: diff_spec(),
            }],
        };
        let eval_diff = eval_layer_probe_job(job_diff, &mut hover).expect("evaluated diff");
        let CursorReadoutValue::TemporalDiff(td) = eval_diff.value else {
            panic!("expected TemporalDiff readout, got {:?}", eval_diff.value);
        };
        assert_eq!(td.delta, Some(0.0));
        assert!(!td.has_unavailable);

        // 5. Best-effort hover dilation STILL catches a cached cloud neighbor (14, 5) next to the
        //    uncached right seam and populates `qa_masked_by = Some(9)` / `qa_masked_label`.
        let job_dilated = LayerProbeJob::SceneStack {
            scenes: vec![SceneProbeJob {
                provenance: None,
                pixel: Some((15, 5)),
                content: SceneProbeContent::BandMath {
                    expr: Some(Box::new(ndvi)),
                    formula_label: "NDVI".to_owned(),
                    qa_mask,
                    bands: vec![
                        ProbeBandSlot::Open(Box::new(make_probe_input(
                            "NIR",
                            Arc::clone(&nir_src),
                            PixelFormat::R32Float,
                            (15, 5),
                        ))),
                        ProbeBandSlot::Open(Box::new(make_probe_input(
                            "Red",
                            Arc::clone(&red_src),
                            PixelFormat::R32Float,
                            (15, 5),
                        ))),
                    ],
                    qa: Some(Box::new(make_probe_input(
                        "SCL",
                        qa_seam_cloud_edge,
                        PixelFormat::R8Uint,
                        (15, 5),
                    ))),
                },
            }],
        };
        let eval_dilated =
            eval_layer_probe_job(job_dilated, &mut hover).expect("evaluated dilated");
        let CursorReadoutValue::BandMath(bm_dil) = eval_dilated.value else {
            panic!("expected BandMath readout");
        };
        assert_eq!(bm_dil.qa_value, Some(4));
        assert_eq!(bm_dil.qa_label.as_deref(), Some("Vegetation"));
        assert!(bm_dil.qa_masked);
        assert_eq!(bm_dil.qa_masked_by, Some(9));
        assert_eq!(bm_dil.qa_masked_label.as_deref(), Some("Cloud High Prob."));
        assert!(!bm_dil.has_unavailable);
    }
}
