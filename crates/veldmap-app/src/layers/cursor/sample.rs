//! Shared CPU pixel probe job definitions and hover-mode cache-only sampling
//! for single-raster, `BandMath`, and dual-epoch `TemporalDiff` layers.
//!
//! Both passive hover (`CursorProber`) and on-click multi-layer probing
//! (`ClickInspector`) share [`LayerProbeJob`] and [`eval_layer_probe_job`] so
//! Band Math formulas, `SCL` masking, and dual-epoch delta rules stay strictly
//! identical across hover and Click-to-Inspect.

use std::sync::Arc;

use veldmap_core::geo::Frame;
use veldmap_core::sync::CancelToken;
use veldmap_core::tile::{NodataOverride, PixelFormat, TileStreamSpec, sample_terrain_from_3x3};
use veldmap_raster::{
    BandSample, ChunkCachePolicy, DecodeJob, DecodeJobKey, PixelRect, RasterSource,
    RegionChunkValues, SampleType,
};

use crate::band_math::BandMathFormula;
use crate::colormap::{CategoricalPaletteId, sentinel2_scl_class_name};

use super::super::RemoteCogSourceSpec;
use super::super::asset::RasterAsset;
use super::super::band_math::{
    BandChannelSample, BandMathReadout, BandMathStyle, is_scl_class_masked,
    scl_cpu_maskable_nodata_class,
};
use super::super::eval::{
    EvalPixelOutcome, SclMaskConfig, eval_scalar_from_samples, eval_temporal_delta,
    gather_3x3_window,
};
use super::super::mosaic::SceneProvenance;
use super::super::prefetch::RemotePrefetcher;
use super::super::runtime::OverlayRuntime;
use super::super::scene_content::SceneContent;
use super::resolve::{
    CatalogCoveringScene, ProbeTarget, ResolvedProbe, ResolvedProbeTarget, asset_pixel_at,
    content_is_remote,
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
            nodata_override: if is_scl {
                NodataOverride::Source
            } else {
                asset.nodata_override()
            },
            prefetcher,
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

pub(super) enum CatalogSceneProbeContent {
    Visual(ProbeBandInput),
    BandMath {
        formula: BandMathFormula,
        formula_label: String,
        scl_mask_enabled: bool,
        scl_mask_bits: u32,
        bands: Vec<ProbeBandInput>,
        scl: Option<ProbeBandInput>,
    },
}

pub(super) struct CatalogSceneProbeJob {
    pub(super) provenance: SceneProvenance,
    pub(super) pixel: (u32, u32),
    pub(super) content: CatalogSceneProbeContent,
}

pub(super) struct CatalogDiffSceneJob {
    pub(super) provenance: SceneProvenance,
    pub(super) pixel: (u32, u32),
    pub(super) spec: DiffEpochProbeSpec,
}

pub(super) enum LayerProbeJob {
    Single {
        input: ProbeBandInput,
        is_scl_palette: bool,
    },
    Terrain {
        input: ProbeBandInput,
        frame: Arc<Frame>,
        width: u32,
        height: u32,
        vertical_label: Option<String>,
        z_to_metres: f64,
    },
    DemMosaicUnopened {
        url: String,
        lat_deg: f64,
        lon_deg: f64,
        vertical_label: Option<String>,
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
    CatalogMosaic {
        /// Ordered topmost-first (matching GPU fragment-`discard` precedence).
        scenes: Vec<CatalogSceneProbeJob>,
    },
    CatalogMosaicDiff {
        formula_label: String,
        label_a: String,
        label_b: String,
        scenes_a: Vec<CatalogDiffSceneJob>,
        scenes_b: Vec<CatalogDiffSceneJob>,
    },
}

fn make_bm_inputs(
    bands: &[RasterAsset],
    scl: Option<&RasterAsset>,
    target: ProbeTarget,
    capture_remote_refresh: bool,
) -> (Vec<ProbeBandInput>, Option<ProbeBandInput>) {
    let band_inputs = bands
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
    let scl_input = scl.map(|a| {
        ProbeBandInput::from_asset(
            a,
            asset_pixel_at(a, target.lat_deg, target.lon_deg),
            true,
            capture_remote_refresh,
        )
    });
    (band_inputs, scl_input)
}

fn build_catalog_scene_job(
    scene: &CatalogCoveringScene<'_>,
    style: &BandMathStyle,
    target: ProbeTarget,
    capture_remote_refresh: bool,
) -> CatalogSceneProbeJob {
    let content = match &scene.slot.content {
        SceneContent::Single(asset) => CatalogSceneProbeContent::Visual(
            ProbeBandInput::from_asset(asset, Some(scene.pixel), false, capture_remote_refresh),
        ),
        SceneContent::BandSet { bands, scl } => {
            let (band_inputs, scl_input) =
                make_bm_inputs(bands, scl.as_deref(), target, capture_remote_refresh);
            CatalogSceneProbeContent::BandMath {
                formula: style.formula(),
                formula_label: style.recipe_label().to_owned(),
                scl_mask_enabled: style.scl_mask_enabled(),
                scl_mask_bits: style.scl_mask_bits(),
                bands: band_inputs,
                scl: scl_input,
            }
        }
    };
    CatalogSceneProbeJob {
        provenance: scene.slot.provenance.clone(),
        pixel: scene.pixel,
        content,
    }
}

fn build_catalog_diff_scene_job(
    scene: &CatalogCoveringScene<'_>,
    style: &BandMathStyle,
    target: ProbeTarget,
    capture_remote_refresh: bool,
) -> CatalogDiffSceneJob {
    CatalogDiffSceneJob {
        provenance: scene.slot.provenance.clone(),
        pixel: scene.pixel,
        spec: make_diff_epoch(
            &scene.slot.content,
            Some(style),
            target,
            capture_remote_refresh,
        ),
    }
}

fn make_diff_epoch(
    content: &SceneContent,
    style: Option<&BandMathStyle>,
    target: ProbeTarget,
    capture_remote_refresh: bool,
) -> DiffEpochProbeSpec {
    match content {
        SceneContent::Single(asset) => DiffEpochProbeSpec {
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
        SceneContent::BandSet { bands, scl } => {
            let (band_inputs, scl_input) =
                make_bm_inputs(bands, scl.as_deref(), target, capture_remote_refresh);
            DiffEpochProbeSpec {
                formula: style.map(BandMathStyle::formula),
                scl_mask_enabled: style.is_some_and(BandMathStyle::scl_mask_enabled),
                scl_mask_bits: style.map_or(0, BandMathStyle::scl_mask_bits),
                bands: band_inputs,
                scl: scl_input,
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
    match &resolved.kind {
        ResolvedProbeTarget::Single { asset, style } => {
            let input = ProbeBandInput::from_asset(
                asset,
                Some(resolved.target.pixel),
                false,
                capture_remote_refresh,
            );
            let is_remote = asset.source().is_remote();
            if style.is_relief() && asset.meta().spec.format == PixelFormat::R32Float {
                let desc = asset.source().description();
                (
                    LayerProbeJob::Terrain {
                        input,
                        frame: Arc::clone(asset.geo().frame()),
                        width: desc.width,
                        height: desc.height,
                        vertical_label: asset.vertical_label(),
                        z_to_metres: asset.vertical_to_metres(),
                    },
                    is_remote,
                )
            } else {
                (
                    LayerProbeJob::Single {
                        input,
                        is_scl_palette: style.categorical_palette()
                            == CategoricalPaletteId::Sentinel2Scl,
                    },
                    is_remote,
                )
            }
        }
        ResolvedProbeTarget::BandMath { bands, scl, style } => {
            let any_remote = bands
                .iter()
                .chain(scl.iter().copied())
                .any(|a| a.source().is_remote());
            let (band_inputs, scl_input) =
                make_bm_inputs(bands, *scl, resolved.target, capture_remote_refresh);
            (
                LayerProbeJob::BandMath {
                    formula: style.formula(),
                    formula_label: style.recipe_label().to_owned(),
                    scl_mask_enabled: style.scl_mask_enabled(),
                    scl_mask_bits: style.scl_mask_bits(),
                    bands: band_inputs,
                    scl: scl_input,
                },
                any_remote,
            )
        }
        ResolvedProbeTarget::TemporalDiff {
            label_a,
            label_b,
            content_a,
            content_b,
            band_math_style,
            ..
        } => {
            let any_remote = content_is_remote(content_a) || content_is_remote(content_b);
            let formula_label = match (content_b, band_math_style) {
                (SceneContent::BandSet { .. }, Some(style)) => {
                    format!("Δ{}", style.recipe_label())
                }
                _ => "Δ".to_owned(),
            };
            (
                LayerProbeJob::TemporalDiff {
                    formula_label,
                    label_a: (*label_a).to_owned(),
                    label_b: (*label_b).to_owned(),
                    epoch_a: Box::new(make_diff_epoch(
                        content_a,
                        *band_math_style,
                        resolved.target,
                        capture_remote_refresh,
                    )),
                    epoch_b: Box::new(make_diff_epoch(
                        content_b,
                        *band_math_style,
                        resolved.target,
                        capture_remote_refresh,
                    )),
                },
                any_remote,
            )
        }
        ResolvedProbeTarget::DemMosaicOpen {
            asset,
            vertical_label,
        } => {
            let input = ProbeBandInput::from_asset(
                asset,
                Some(resolved.target.pixel),
                false,
                capture_remote_refresh,
            );
            let desc = asset.source().description();
            (
                LayerProbeJob::Terrain {
                    input,
                    frame: Arc::clone(asset.geo().frame()),
                    width: desc.width,
                    height: desc.height,
                    vertical_label: asset
                        .vertical_label()
                        .or_else(|| Some((*vertical_label).to_owned())),
                    z_to_metres: asset.vertical_to_metres(),
                },
                true,
            )
        }
        ResolvedProbeTarget::DemMosaicUnopened {
            url,
            vertical_label,
            ..
        } => (
            LayerProbeJob::DemMosaicUnopened {
                url: url.clone(),
                lat_deg: resolved.target.lat_deg,
                lon_deg: resolved.target.lon_deg,
                vertical_label: Some((*vertical_label).to_owned()),
            },
            true,
        ),
        ResolvedProbeTarget::CatalogMosaic {
            scenes,
            band_math_style,
            ..
        } => {
            let any_remote = scenes.iter().any(|s| content_is_remote(&s.slot.content));
            let jobs = scenes
                .iter()
                .map(|s| {
                    build_catalog_scene_job(
                        s,
                        band_math_style,
                        resolved.target,
                        capture_remote_refresh,
                    )
                })
                .collect();
            (LayerProbeJob::CatalogMosaic { scenes: jobs }, any_remote)
        }
        ResolvedProbeTarget::CatalogMosaicDiff {
            label_a,
            label_b,
            scenes_a,
            scenes_b,
            band_math_style,
            ..
        } => {
            let any_remote = scenes_a
                .iter()
                .chain(scenes_b.iter())
                .any(|s| content_is_remote(&s.slot.content));
            let formula_label = format!("Δ{}", band_math_style.recipe_label());
            let jobs_a = scenes_a
                .iter()
                .map(|s| {
                    build_catalog_diff_scene_job(
                        s,
                        band_math_style,
                        resolved.target,
                        capture_remote_refresh,
                    )
                })
                .collect();
            let jobs_b = scenes_b
                .iter()
                .map(|s| {
                    build_catalog_diff_scene_job(
                        s,
                        band_math_style,
                        resolved.target,
                        capture_remote_refresh,
                    )
                })
                .collect();
            (
                LayerProbeJob::CatalogMosaicDiff {
                    formula_label,
                    label_a: label_a.clone(),
                    label_b: label_b.clone(),
                    scenes_a: jobs_a,
                    scenes_b: jobs_b,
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
    formula: BandMathFormula,
    formula_label: String,
    scl_mask_enabled: bool,
    scl_mask_bits: u32,
    bands: &mut [ProbeBandInput],
    scl: Option<&mut ProbeBandInput>,
    sampler: &mut impl ProbeSampler,
) -> ProbeStep<CursorReadoutValue> {
    let mut channels = Vec::with_capacity(bands.len());
    let mut has_unavailable = false;
    for b in bands {
        match sampler.sample_band(b) {
            ProbeStep::Cancelled => return ProbeStep::Cancelled,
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
    let ProbeStep::Ok((scl_class, scl_unavail)) =
        eval_scl_band(scl, &mut |b| sampler.sample_band(b))
    else {
        return ProbeStep::Cancelled;
    };
    if scl_unavail && scl_mask_enabled {
        has_unavailable = true;
    }
    if channels
        .iter()
        .all(|(_, v)| matches!(v, BandChannelSample::Unavailable))
        && scl_class.is_none()
    {
        return ProbeStep::Ok(CursorReadoutValue::Unavailable);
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
    ProbeStep::Ok(CursorReadoutValue::BandMath(BandMathReadout {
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

struct CatalogDiffStackEval {
    outcome: EvalPixelOutcome,
    provenance: Option<SceneProvenance>,
    pixel: Option<(u32, u32)>,
}

fn eval_catalog_diff_stack(
    scenes: &mut [CatalogDiffSceneJob],
    sampler: &mut impl ProbeSampler,
) -> ProbeStep<CatalogDiffStackEval> {
    let mut fallback: Option<CatalogDiffStackEval> = None;
    for scene in scenes {
        let ProbeStep::Ok(outcome) =
            eval_diff_epoch(&mut scene.spec, &mut |b| sampler.sample_band(b))
        else {
            return ProbeStep::Cancelled;
        };
        match outcome {
            EvalPixelOutcome::Value(_) | EvalPixelOutcome::Unavailable => {
                return ProbeStep::Ok(CatalogDiffStackEval {
                    outcome,
                    provenance: Some(scene.provenance.clone()),
                    pixel: Some(scene.pixel),
                });
            }
            EvalPixelOutcome::SclMasked(_) | EvalPixelOutcome::Nodata => {
                if fallback.is_none() {
                    fallback = Some(CatalogDiffStackEval {
                        outcome,
                        provenance: Some(scene.provenance.clone()),
                        pixel: Some(scene.pixel),
                    });
                }
            }
        }
    }
    ProbeStep::Ok(fallback.unwrap_or(CatalogDiffStackEval {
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
        LayerProbeJob::Single {
            mut input,
            is_scl_palette,
        } => match sampler.sample_band(&mut input) {
            ProbeStep::Cancelled => None,
            ProbeStep::Ok(BandSample::Rgba(rgba)) => {
                Some(EvaluatedProbe::value_only(CursorReadoutValue::Rgba(rgba)))
            }
            ProbeStep::Ok(BandSample::Scalar { raw, physical }) => {
                Some(EvaluatedProbe::value_only(CursorReadoutValue::Scalar {
                    raw,
                    physical,
                }))
            }
            ProbeStep::Ok(BandSample::Categorical(class_id)) => Some(EvaluatedProbe::value_only(
                CursorReadoutValue::Categorical {
                    class_id,
                    class_name: is_scl_palette
                        .then(|| sentinel2_scl_class_name(class_id))
                        .flatten(),
                },
            )),
            ProbeStep::Ok(BandSample::Nodata) => {
                Some(EvaluatedProbe::value_only(CursorReadoutValue::Nodata))
            }
            ProbeStep::Ok(BandSample::Unavailable) => {
                Some(EvaluatedProbe::value_only(CursorReadoutValue::Unavailable))
            }
        },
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
        LayerProbeJob::BandMath {
            formula,
            formula_label,
            scl_mask_enabled,
            scl_mask_bits,
            mut bands,
            mut scl,
        } => match eval_band_math_inputs(
            formula,
            formula_label,
            scl_mask_enabled,
            scl_mask_bits,
            &mut bands,
            scl.as_mut(),
            sampler,
        ) {
            ProbeStep::Cancelled => None,
            ProbeStep::Ok(val) => Some(EvaluatedProbe::value_only(val)),
        },
        LayerProbeJob::TemporalDiff {
            formula_label,
            label_a,
            label_b,
            mut epoch_a,
            mut epoch_b,
        } => {
            let ProbeStep::Ok(outcome_a) =
                eval_diff_epoch(&mut epoch_a, &mut |b| sampler.sample_band(b))
            else {
                return None;
            };
            let ProbeStep::Ok(outcome_b) =
                eval_diff_epoch(&mut epoch_b, &mut |b| sampler.sample_band(b))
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
                return Some(EvaluatedProbe::value_only(CursorReadoutValue::Unavailable));
            }
            let delta = match eval_temporal_delta(outcome_a, outcome_b) {
                EvalPixelOutcome::Value(d) => Some(d),
                _ => None,
            };
            Some(EvaluatedProbe::value_only(
                CursorReadoutValue::TemporalDiff(TemporalDiffReadout {
                    formula_label,
                    label_a,
                    label_b,
                    sample_a,
                    sample_b,
                    delta,
                    has_unavailable,
                }),
            ))
        }
        LayerProbeJob::CatalogMosaic { mut scenes } => {
            let mut fallback: Option<EvaluatedProbe> = None;
            for scene in &mut scenes {
                let val = match &mut scene.content {
                    CatalogSceneProbeContent::Visual(input) => match sampler.sample_band(input) {
                        ProbeStep::Cancelled => return None,
                        ProbeStep::Ok(BandSample::Rgba(rgba)) if rgba[3] > 0 => {
                            return Some(EvaluatedProbe {
                                value: CursorReadoutValue::Rgba(rgba),
                                provenance: Some(scene.provenance.clone()),
                                pixel: Some(scene.pixel),
                            });
                        }
                        ProbeStep::Ok(BandSample::Rgba(_)) | ProbeStep::Ok(BandSample::Nodata) => {
                            CursorReadoutValue::Nodata
                        }
                        ProbeStep::Ok(BandSample::Unavailable) => {
                            return Some(EvaluatedProbe {
                                value: CursorReadoutValue::Unavailable,
                                provenance: Some(scene.provenance.clone()),
                                pixel: Some(scene.pixel),
                            });
                        }
                        ProbeStep::Ok(BandSample::Scalar { raw, physical }) => {
                            return Some(EvaluatedProbe {
                                value: CursorReadoutValue::Scalar { raw, physical },
                                provenance: Some(scene.provenance.clone()),
                                pixel: Some(scene.pixel),
                            });
                        }
                        ProbeStep::Ok(BandSample::Categorical(class_id)) => {
                            return Some(EvaluatedProbe {
                                value: CursorReadoutValue::Categorical {
                                    class_id,
                                    class_name: None,
                                },
                                provenance: Some(scene.provenance.clone()),
                                pixel: Some(scene.pixel),
                            });
                        }
                    },
                    CatalogSceneProbeContent::BandMath {
                        formula,
                        formula_label,
                        scl_mask_enabled,
                        scl_mask_bits,
                        bands,
                        scl,
                    } => {
                        let ProbeStep::Ok(val) = eval_band_math_inputs(
                            *formula,
                            formula_label.clone(),
                            *scl_mask_enabled,
                            *scl_mask_bits,
                            bands,
                            scl.as_mut(),
                            sampler,
                        ) else {
                            return None;
                        };
                        match &val {
                            CursorReadoutValue::Unavailable => {
                                return Some(EvaluatedProbe {
                                    value: val,
                                    provenance: Some(scene.provenance.clone()),
                                    pixel: Some(scene.pixel),
                                });
                            }
                            CursorReadoutValue::BandMath(bm) => {
                                if bm.has_unavailable {
                                    return Some(EvaluatedProbe {
                                        value: val,
                                        provenance: Some(scene.provenance.clone()),
                                        pixel: Some(scene.pixel),
                                    });
                                }
                                let is_valid_unmasked = !bm.scl_masked
                                    && if bm.is_scalar {
                                        bm.computed.is_some()
                                    } else {
                                        !bm.channels.is_empty()
                                            && bm.channels.iter().all(|(_, s)| s.value().is_some())
                                    };
                                if is_valid_unmasked {
                                    return Some(EvaluatedProbe {
                                        value: val,
                                        provenance: Some(scene.provenance.clone()),
                                        pixel: Some(scene.pixel),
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
                        provenance: Some(scene.provenance.clone()),
                        pixel: Some(scene.pixel),
                    });
                }
            }
            Some(fallback.unwrap_or_else(|| EvaluatedProbe::value_only(CursorReadoutValue::Nodata)))
        }
        LayerProbeJob::CatalogMosaicDiff {
            formula_label,
            label_a,
            label_b,
            mut scenes_a,
            mut scenes_b,
        } => {
            let ProbeStep::Ok(eval_a) = eval_catalog_diff_stack(&mut scenes_a, sampler) else {
                return None;
            };
            let ProbeStep::Ok(eval_b) = eval_catalog_diff_stack(&mut scenes_b, sampler) else {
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
            let delta = match eval_temporal_delta(outcome_a, outcome_b) {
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
        ResolvedProbeTarget::Single { asset, .. }
        | ResolvedProbeTarget::DemMosaicOpen { asset, .. } => (*asset, 4096),
        ResolvedProbeTarget::BandMath { bands, .. } => (&bands[0], 8192),
        ResolvedProbeTarget::TemporalDiff { content_b, .. } => {
            (content_b.reference_asset(), 12_288)
        }
        ResolvedProbeTarget::CatalogMosaic { scenes, .. } => {
            (scenes.first()?.slot.content.reference_asset(), 12_288)
        }
        ResolvedProbeTarget::CatalogMosaicDiff {
            scenes_a, scenes_b, ..
        } => {
            let first = scenes_b.first().or_else(|| scenes_a.first())?;
            (first.slot.content.reference_asset(), 16_384)
        }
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
