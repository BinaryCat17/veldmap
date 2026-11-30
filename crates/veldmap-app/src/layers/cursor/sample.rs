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
use veldmap_core::tile::{NodataOverride, PixelFormat, TileStreamSpec, sample_terrain_from_3x3};
use veldmap_raster::{
    BandSample, ChunkCachePolicy, DecodeJob, DecodeJobKey, PixelRect, RasterSource,
    RegionChunkValues, SampleType,
};

use crate::colormap::sentinel2_scl_class_name;

use super::super::RemoteCogSourceSpec;
use super::super::asset::RasterAsset;
use super::super::band_math::{
    BandChannelSample, BandMathBand, BandMathOperand, BandMathReadout, BandMathStyle,
    qa_cpu_maskable_nodata_value,
};
use super::super::dem_mosaic::GeocellCoord;
use super::super::eval::{
    EvalPixelOutcome, QaMaskConfig, eval_scalar_from_samples, eval_temporal_delta,
    gather_3x3_window,
};
use super::super::mosaic::SceneProvenance;
use super::super::prefetch::RemotePrefetcher;
use super::super::runtime::OverlayRuntime;
use super::resolve::{
    ProbeTarget, ResolvedProbe, ResolvedProbeTarget, ResolvedScene, ResolvedSceneContent,
    asset_pixel_at,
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
    pub(super) source: Arc<dyn RasterSource>,
    pub(super) spec: TileStreamSpec,
    pub(super) nodata_override: NodataOverride,
    pub(super) prefetcher: Option<RemotePrefetcher>,
    pub(super) refresh_remote: Option<RemoteCogSourceSpec>,
    pub(super) pixel: Option<(u32, u32)>,
    pub(super) scale_offset: (f64, f64),
    /// Multiplier applied to physical samples during `BandMath` evaluation
    /// (e.g. feet→metres normalization for `CHM`; `1.0` otherwise).
    pub(super) value_scale: f64,
    /// For QA masks whose TIFF/STAC metadata declares a maskable nodata code
    /// (e.g. Sentinel-2 `SCL` `nodata = 0` or Landsat `QA_PIXEL` Fill `= 1`),
    /// preserve that code on `BandSample::Nodata` so CPU cursor readouts match
    /// GPU boolean QA masking.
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
        let (prefetcher, refresh_remote) = if capture_remote_refresh {
            (
                asset.remote_prefetcher().cloned(),
                asset.remote_meta().and_then(|m| m.to_refresh_remote_spec()),
            )
        } else {
            (None, None)
        };
        Self {
            label: asset.label().to_owned(),
            source: Arc::clone(asset.source()),
            spec,
            nodata_override: if is_qa {
                NodataOverride::Source
            } else {
                asset.nodata_override()
            },
            prefetcher,
            refresh_remote,
            pixel,
            scale_offset: asset.band_scale_offset(),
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
        is_scl_palette: bool,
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
    /// Analytical `3×3` terrain relief (`Elevation`, `Slope (°)`, `Aspect`).
    Terrain {
        input: Box<ProbeBandInput>,
        frame: Arc<Frame>,
        width: u32,
        height: u32,
        vertical_label: Option<String>,
        z_to_metres: f64,
    },
    /// Unopened remote `DemMosaic` geocell (Click-to-Inspect only).
    DemMosaicUnopened {
        url: String,
        lat_deg: f64,
        lon_deg: f64,
        vertical_label: Option<String>,
    },
}

fn make_bm_inputs(
    bands: &[RasterAsset],
    qa: Option<&RasterAsset>,
    qa_mask: &QaMaskConfig,
    target: ProbeTarget,
    capture_remote_refresh: bool,
) -> (Vec<ProbeBandInput>, Option<ProbeBandInput>) {
    let band_inputs = bands
        .iter()
        .map(|a| {
            ProbeBandInput::from_asset(
                a,
                asset_pixel_at(a, target.lat_deg, target.lon_deg),
                None,
                1.0,
                capture_remote_refresh,
            )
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
    (band_inputs, qa_input)
}

fn make_bm_operand_slots(
    bands: &[BandMathBand],
    qa: Option<&RasterAsset>,
    qa_mask: &QaMaskConfig,
    target: ProbeTarget,
    capture_remote_refresh: bool,
) -> (Vec<ProbeBandSlot>, Option<ProbeBandInput>) {
    let coord = GeocellCoord::from_lat_lon(target.lat_deg, target.lon_deg);
    let band_slots = bands
        .iter()
        .map(|b| match &b.operand {
            BandMathOperand::Asset(a) => ProbeBandSlot::Open(Box::new(ProbeBandInput::from_asset(
                a,
                asset_pixel_at(a, target.lat_deg, target.lon_deg),
                None,
                b.value_scale,
                capture_remote_refresh,
            ))),
            BandMathOperand::DemMosaic(dm) => {
                if let Some(c) = coord
                    && let Some(a) = dm.open_asset(c)
                {
                    let scale = a.vertical_to_metres() * b.value_scale;
                    ProbeBandSlot::Open(Box::new(ProbeBandInput::from_asset(
                        a,
                        asset_pixel_at(a, target.lat_deg, target.lon_deg),
                        None,
                        scale,
                        capture_remote_refresh,
                    )))
                } else {
                    ProbeBandSlot::Unavailable { label: b.label() }
                }
            }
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
    is_scl_palette: bool,
    target: ProbeTarget,
    capture_remote_refresh: bool,
) -> SceneProbeJob {
    let content = match scene.content {
        ResolvedSceneContent::Single(asset) => SceneProbeContent::Single {
            input: Box::new(ProbeBandInput::from_asset(
                asset,
                scene.pixel,
                None,
                1.0,
                capture_remote_refresh,
            )),
            is_scl_palette,
        },
        ResolvedSceneContent::BandSet { bands, qa } => {
            if let Some(style) = band_math_style {
                let qa_mask = QaMaskConfig::from_style(style);
                let (band_inputs, qa_input) =
                    make_bm_inputs(bands, qa, &qa_mask, target, capture_remote_refresh);
                SceneProbeContent::BandMath {
                    expr: style.compiled_expr().map(Box::new),
                    formula_label: style.recipe_label().to_owned(),
                    qa_mask,
                    bands: band_inputs
                        .into_iter()
                        .map(|b| ProbeBandSlot::Open(Box::new(b)))
                        .collect(),
                    qa: qa_input.map(Box::new),
                }
            } else {
                SceneProbeContent::Single {
                    input: Box::new(ProbeBandInput::from_asset(
                        &bands[0],
                        scene.pixel,
                        None,
                        1.0,
                        capture_remote_refresh,
                    )),
                    is_scl_palette,
                }
            }
        }
        ResolvedSceneContent::BandOperands { bands, qa } => {
            let qa_mask =
                band_math_style.map_or_else(QaMaskConfig::disabled, QaMaskConfig::from_style);
            let (band_slots, qa_input) =
                make_bm_operand_slots(bands, qa, &qa_mask, target, capture_remote_refresh);
            SceneProbeContent::BandMath {
                expr: band_math_style
                    .and_then(BandMathStyle::compiled_expr)
                    .map(Box::new),
                formula_label: band_math_style
                    .map(|s| s.recipe_label().to_owned())
                    .unwrap_or_default(),
                qa_mask,
                bands: band_slots,
                qa: qa_input.map(Box::new),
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
    let spec = match scene.content {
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
        ResolvedSceneContent::BandSet { bands, qa } => {
            let qa_mask = band_math_style
                .map(QaMaskConfig::from_style)
                .unwrap_or_else(QaMaskConfig::disabled);
            let (band_inputs, qa_input) =
                make_bm_inputs(bands, qa, &qa_mask, target, capture_remote_refresh);
            DiffEpochProbeSpec {
                expr: band_math_style.and_then(BandMathStyle::compiled_expr),
                qa_mask,
                bands: band_inputs,
                qa: qa_input,
            }
        }
        ResolvedSceneContent::BandOperands { bands, qa } => {
            let qa_mask = band_math_style
                .map(QaMaskConfig::from_style)
                .unwrap_or_else(QaMaskConfig::disabled);
            let band_inputs = bands
                .iter()
                .filter_map(|b| b.as_asset().map(|a| (a, b.value_scale)))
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
            is_scl_palette,
            ..
        } => {
            let any_remote = scenes.iter().any(|s| s.content.is_remote());
            let jobs = scenes
                .iter()
                .map(|s| {
                    build_scene_probe_job(
                        s,
                        *band_math_style,
                        *is_scl_palette,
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
                    .map(|s| s.content),
                *band_math_style,
            ) {
                (
                    Some(
                        ResolvedSceneContent::BandSet { .. }
                        | ResolvedSceneContent::BandOperands { .. },
                    ),
                    Some(style),
                ) => {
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
            asset,
            vertical_label,
            ..
        } => {
            let input = ProbeBandInput::from_asset(
                asset,
                Some(resolved.target.pixel),
                None,
                1.0,
                capture_remote_refresh,
            );
            let desc = asset.source().description();
            (
                LayerProbeJob::Terrain {
                    input: Box::new(input),
                    frame: Arc::clone(asset.geo().frame()),
                    width: desc.width,
                    height: desc.height,
                    vertical_label: vertical_label.clone(),
                    z_to_metres: asset.vertical_to_metres(),
                },
                resolved.is_remote,
            )
        }
        ResolvedProbeTarget::DemMosaicUnopened {
            url,
            vertical_label,
        } => (
            LayerProbeJob::DemMosaicUnopened {
                url: url.clone(),
                lat_deg: resolved.target.lat_deg,
                lon_deg: resolved.target.lon_deg,
                vertical_label: Some((*vertical_label).to_owned()),
            },
            true,
        ),
    }
}

fn eval_qa_band(
    qa: Option<&mut ProbeBandInput>,
    sample_band: &mut impl FnMut(&mut ProbeBandInput) -> ProbeStep<BandSample>,
) -> ProbeStep<(Option<u32>, bool)> {
    let Some(qa) = qa else {
        return ProbeStep::Ok((None, false));
    };
    if qa.pixel.is_none() {
        return ProbeStep::Ok((None, false));
    }
    match sample_band(qa) {
        ProbeStep::Cancelled => ProbeStep::Cancelled,
        ProbeStep::Ok(BandSample::Categorical(c)) => ProbeStep::Ok((Some(c), false)),
        ProbeStep::Ok(BandSample::Nodata) => ProbeStep::Ok((qa.qa_maskable_nodata, false)),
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
    let (qa_value, qa_unavail) = if ep.qa_mask.enabled {
        let ProbeStep::Ok(res) = eval_qa_band(ep.qa.as_mut(), sample_band) else {
            return ProbeStep::Cancelled;
        };
        res
    } else {
        (None, false)
    };
    ProbeStep::Ok(eval_scalar_from_samples(
        ep.expr.as_ref(),
        &vals,
        has_unavailable,
        qa_value,
        qa_unavail,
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

/// Strategy supplying single-pixel band samples and `3×3` elevation windows to
/// [`eval_layer_probe_job`] (cache-only on hover vs. batched remote fetches on
/// Click-to-Inspect).
pub(super) trait ProbeSampler {
    fn sample_band(&mut self, input: &mut ProbeBandInput) -> ProbeStep<BandSample>;
    fn sample_terrain_3x3(
        &mut self,
        input: &mut ProbeBandInput,
        px: u32,
        py: u32,
        width: u32,
        height: u32,
    ) -> ProbeStep<TerrainWindowOutcome>;
    fn probe_unopened_dem_geocell(
        &mut self,
        _url: &str,
        _lat_deg: f64,
        _lon_deg: f64,
        _vertical_label: Option<String>,
    ) -> ProbeStep<CursorReadoutValue> {
        ProbeStep::Ok(CursorReadoutValue::Unavailable)
    }
}

/// Return `true` when `SharedChunkCache` (`f32` scientific / `u8|u16`
/// categorical) preserves the source band's exact numeric precision so warm
/// cache hits satisfy cursor & Click-to-Inspect probes without native-`f64`
/// `RegionChunk` re-decoding. `U32`/`I32`/`F64` scientific rasters return
/// `false` so they decode natively in `f64` via `read_region_chunk`.
pub(super) fn is_lossless_in_chunk_cache(input: &ProbeBandInput) -> bool {
    match input.spec.format {
        PixelFormat::R8Uint | PixelFormat::R16Uint => true,
        PixelFormat::R32Float => input
            .source
            .description()
            .band_info(input.spec.band)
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
    let ctx = rt.decode_context_with_nodata(cancel, input.nodata_override);
    let center = match input.source.sample_band(input.spec, px, py, &ctx) {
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
                .source
                .sample_band(input.spec, nx as u32, ny as u32, &ctx)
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
/// local raster while honoring `input.nodata_override` across all 9 neighbors:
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
    let x0 = px.saturating_sub(1);
    let y0 = py.saturating_sub(1);
    let x1 = px.saturating_add(1).min(width.saturating_sub(1));
    let y1 = py.saturating_add(1).min(height.saturating_sub(1));
    let rect = PixelRect::from_bounds(x0, y0, x1.saturating_add(1), y1.saturating_add(1));
    let plans = match input.source.plan_region_chunks(input.spec, rect) {
        Ok(plans) => plans,
        Err(err) if err.is_cancelled() => return ProbeStep::Cancelled,
        Err(_) => return ProbeStep::Ok(TerrainWindowOutcome::Unavailable),
    };
    let ctx = rt.decode_context_with_nodata(cancel, input.nodata_override);
    let mut chunks = Vec::with_capacity(plans.len());
    for plan in plans {
        if cancel.is_cancelled() {
            return ProbeStep::Cancelled;
        }
        let chunk = match input.source.read_region_chunk(
            input.spec,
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

/// Convert a sampled `3×3` elevation window into a quantitative
/// [`CursorReadoutValue::Terrain`] (or `Nodata` if center is missing), shared
/// across hover, open-geocell Click-to-Inspect, and unopened-geocell
/// Click-to-Inspect.
#[expect(
    clippy::too_many_arguments,
    reason = "internal terrain readout conversion helper"
)]
pub(super) fn terrain_readout_from_window(
    frame: &Frame,
    width: u32,
    height: u32,
    px: u32,
    py: u32,
    window: [[Option<f64>; 3]; 3],
    z_to_metres: f64,
    vertical_label: Option<String>,
    has_unavailable: bool,
) -> CursorReadoutValue {
    let Some(sample) = sample_terrain_from_3x3(frame, width, height, px, py, window, z_to_metres)
    else {
        return CursorReadoutValue::Nodata;
    };
    CursorReadoutValue::Terrain {
        elevation: sample.elevation,
        slope_deg: sample.slope_deg,
        aspect_deg: sample.aspect_deg,
        vertical_label,
        has_unavailable,
    }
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
    // QA class/flag description even when cloud masking is toggled off.
    let ProbeStep::Ok((qa_value, qa_unavail)) = eval_qa_band(qa, &mut |b| sampler.sample_band(b))
    else {
        return ProbeStep::Cancelled;
    };
    if qa_unavail && qa_mask.enabled {
        has_unavailable = true;
    }
    if channels
        .iter()
        .all(|(_, v)| matches!(v, BandChannelSample::Unavailable))
        && qa_value.is_none()
    {
        return ProbeStep::Ok(CursorReadoutValue::Unavailable);
    }
    let qa_masked = qa_value.is_some_and(|v| qa_mask.is_masked(v));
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
        let ProbeStep::Ok(outcome) =
            eval_diff_epoch(&mut scene.spec, &mut |b| sampler.sample_band(b))
        else {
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
                        is_scl_palette,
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
                                    class_name: (*is_scl_palette)
                                        .then(|| {
                                            u16::try_from(class_id)
                                                .ok()
                                                .and_then(sentinel2_scl_class_name)
                                        })
                                        .flatten(),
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
            mut input,
            frame,
            width,
            height,
            vertical_label,
            z_to_metres,
        } => {
            let Some((px, py)) = input.pixel else {
                return Some(EvaluatedProbe::value_only(CursorReadoutValue::Nodata));
            };
            let (window, has_unavailable) =
                match sampler.sample_terrain_3x3(&mut input, px, py, width, height) {
                    ProbeStep::Cancelled => return None,
                    ProbeStep::Ok(TerrainWindowOutcome::Nodata) => {
                        return Some(EvaluatedProbe::value_only(CursorReadoutValue::Nodata));
                    }
                    ProbeStep::Ok(TerrainWindowOutcome::Unavailable) => {
                        return Some(EvaluatedProbe::value_only(CursorReadoutValue::Unavailable));
                    }
                    ProbeStep::Ok(TerrainWindowOutcome::Window {
                        window,
                        has_unavailable,
                    }) => (window, has_unavailable),
                };
            Some(EvaluatedProbe::value_only(terrain_readout_from_window(
                &frame,
                width,
                height,
                px,
                py,
                window,
                z_to_metres,
                vertical_label,
                has_unavailable,
            )))
        }
        LayerProbeJob::DemMosaicUnopened {
            url,
            lat_deg,
            lon_deg,
            vertical_label,
        } => match sampler.probe_unopened_dem_geocell(&url, lat_deg, lon_deg, vertical_label) {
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
            .decode_context_with_nodata(self.cancel, input.nodata_override);
        match input.source.sample_band(input.spec, px, py, &ctx) {
            Ok(sample) => ProbeStep::Ok(sample),
            Err(err) if err.is_cancelled() => ProbeStep::Cancelled,
            Err(_) => ProbeStep::Ok(BandSample::Unavailable),
        }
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
            sample_terrain_3x3_via_sample_band(self.rt, input, px, py, width, height, self.cancel)
        }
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
                    ResolvedSceneContent::BandSet { .. }
                    | ResolvedSceneContent::BandOperands { .. } => 8192,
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
        ResolvedProbeTarget::Terrain { asset, .. } => (*asset, 4096),
        ResolvedProbeTarget::DemMosaicUnopened { .. } => return None,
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
