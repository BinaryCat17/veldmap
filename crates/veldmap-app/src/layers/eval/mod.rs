//! Canonical shared CPU raster, Band Math, `SCL` cloud-masking, batched
//! chunk-window reading, polygon-mask rasterization, and multi-temporal
//! evaluation seam (`veldmap-app::layers::eval`).
//!
//! Shared across [`super::cursor::CursorProber`], `crate::analytics` (Slice
//! 5B-2b multi-polygon AOI zonal statistics & 1D time-series), Click-to-Inspect,
//! and Float32 GeoTIFF export (Slice 5B-2c) so formula math, `SCL` `< 32` class
//! masking, canonical `bands[0]` / Epoch B reference grids, batched prefetch
//! safety, polygon masks, and off-UI-thread `Timeline` epoch streaming never
//! diverge or couple `export` to `analytics`.

mod batch;
mod polygon_mask;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use veldmap_core::geo::{Frame, FrameExportGeoref};
use veldmap_core::sync::CancelToken;
use veldmap_core::tile::{BandKey, PixelFormat};
use veldmap_net::{NetContext, RangeOpenError, StacItemFlightCache};
use veldmap_raster::{ChunkCachePolicy, DecodeContext, ExternalBandMeta, PixelRect, RasterSource};

use crate::band_math::BandMathFormula;

use super::asset::RasterAsset;
use super::band_math::{
    BandMathLayerData, BandMathStyle, BandMathStyleSpec, is_scl_class_masked,
    scl_cpu_maskable_nodata_class,
};
use super::dem_mosaic::{DemMosaicLayerData, DemMosaicPreset, GeocellCoord};
use super::layer::{LayerKind, OverlayLayer};
use super::mosaic::{
    CatalogMosaicCompareMode, CatalogTemporalMosaic, DynamicSceneMosaic, SceneProvenance,
};
use super::opener::{open_local_raster, open_remote_cog_source};
use super::prefetch::RemotePrefetcher;
use super::remote_opener::{
    RemoteAssetMetaInput, RemoteOpenError, RemoteRefreshContext, build_remote_asset_meta,
    fetch_refreshed_prefetcher, open_prefetcher_with_optional_refresh,
};
use super::runtime::OverlayRuntime;
use super::scene_content::SceneContent;
use super::timeline::{TimelineCompareMode, TimelineEpochSourceSpec, TimelineLayerData};
use super::{BandMathAssetOpenSpec, LayerId, RemoteCogSourceSpec};

pub(crate) use batch::{
    BandWindowReader, MAX_REF_BATCH_DECODED_BYTES, map_ref_pixel_to_band,
    map_ref_rect_to_band_rect, partition_ref_batches, prefetch_band_batch_with_retry,
    read_region_chunk_with_retry, safe_remote_batch_cap_bytes,
};
pub(in crate::layers) use batch::{EvalRemoteError, RemoteRetryFailure, with_remote_retry};
pub(crate) use polygon_mask::{ProjectedPolygonMask, collection_geocells};

/// Gather a 3×3 spatial neighborhood centered at `(px, py)` with bounds checks.
#[inline]
pub(crate) fn gather_3x3_window(
    px: u32,
    py: u32,
    width: u32,
    height: u32,
    mut sample: impl FnMut(u32, u32) -> Option<f64>,
) -> [[Option<f64>; 3]; 3] {
    let mut window = [[None; 3]; 3];
    for dy in -1_i32..=1 {
        let ny = py as i64 + i64::from(dy);
        if ny < 0 || ny >= i64::from(height) {
            continue;
        }
        for dx in -1_i32..=1 {
            let nx = px as i64 + i64::from(dx);
            if nx < 0 || nx >= i64::from(width) {
                continue;
            }
            window[(dy + 1) as usize][(dx + 1) as usize] = sample(nx as u32, ny as u32);
        }
    }
    window
}

/// Map WGS84 `(lat_deg, lon_deg)` to integer pixel coordinates `(px, py)` on a
/// `width × height` raster bound by `frame` (`None` outside the raster footprint).
pub(crate) fn frame_pixel_at(
    frame: &Frame,
    width: u32,
    height: u32,
    lat_deg: f64,
    lon_deg: f64,
) -> Option<(u32, u32)> {
    if width == 0 || height == 0 {
        return None;
    }
    let (fx, fy) = frame.fraction_at(lat_deg, lon_deg)?;
    let px = ((fx * f64::from(width)).floor() as i64).clamp(0, i64::from(width - 1)) as u32;
    let py = ((fy * f64::from(height)).floor() as i64).clamp(0, i64::from(height - 1)) as u32;
    Some((px, py))
}

/// Map WGS84 `(lat_deg, lon_deg)` to integer base-IFD pixel coordinates `(px, py)`
/// on `asset` (`None` outside the asset footprint).
pub(super) fn asset_pixel_at(
    asset: &RasterAsset,
    lat_deg: f64,
    lon_deg: f64,
) -> Option<(u32, u32)> {
    let desc = asset.source().description();
    frame_pixel_at(
        asset.geo().frame(),
        desc.width,
        desc.height,
        lat_deg,
        lon_deg,
    )
}

/// Extract a maskable `< 32` `SCL` nodata class ID directly from an opened
/// `RasterSource` + `BandKey` (matching [`scl_cpu_maskable_nodata_class`]).
pub(crate) fn scl_maskable_nodata_class_for_source(
    source: &dyn RasterSource,
    band: BandKey,
) -> Option<u16> {
    let nd = super::asset::categorical_nodata_for_source(source, band)?;
    (nd < 32).then_some(nd as u16)
}

/// Snapshot of `BandMath` `SCL` cloud-mask settings shared across CPU cursor
/// probing and off-UI-thread analytics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SclMaskConfig {
    pub(crate) enabled: bool,
    pub(crate) mask_bits: u32,
}

impl SclMaskConfig {
    pub(crate) const DISABLED: Self = Self {
        enabled: false,
        mask_bits: 0,
    };

    #[inline]
    pub(crate) const fn is_masked(self, scl_class: u16) -> bool {
        is_scl_class_masked(self.enabled, self.mask_bits, scl_class)
    }

    /// Return `Some(mask_bits)` when masking is active, or `None` when disabled.
    pub(crate) const fn active_bits(self) -> Option<u32> {
        if self.enabled {
            Some(self.mask_bits)
        } else {
            None
        }
    }
}

/// Canonical scalar pixel evaluation result shared by cursor readouts,
/// dual-epoch diffs, 1D time-series, and zonal statistics.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum EvalPixelOutcome {
    Value(f64),
    SclMasked(Option<u16>),
    Nodata,
    Unavailable,
}

/// Canonical formula + `SCL` evaluation over per-band physical samples.
///
/// Precedence matches GPU shaders and `CursorProber`:
/// 1. `SCL` cloud mask (`scl_mask.is_masked(class)`) → [`EvalPixelOutcome::SclMasked`];
/// 2. Any unavailable input band or unavailable active `SCL` → [`EvalPixelOutcome::Unavailable`];
/// 3. Formula evaluation (`None` = single-band passthrough; `Some(formula)` =
///    `BandMathFormula::evaluate_scalar`) → [`EvalPixelOutcome::Value`] or [`EvalPixelOutcome::Nodata`].
#[inline]
pub(crate) fn eval_scalar_from_samples(
    formula: Option<BandMathFormula>,
    band_values: &[Option<f64>],
    has_unavailable_band: bool,
    scl_class: Option<u16>,
    scl_unavailable: bool,
    scl_mask: SclMaskConfig,
) -> EvalPixelOutcome {
    if scl_mask.enabled {
        if let Some(c) = scl_class
            && scl_mask.is_masked(c)
        {
            return EvalPixelOutcome::SclMasked(Some(c));
        }
        if scl_unavailable {
            return EvalPixelOutcome::Unavailable;
        }
    }
    if has_unavailable_band {
        return EvalPixelOutcome::Unavailable;
    }
    let computed = match formula {
        None => band_values
            .first()
            .copied()
            .flatten()
            .filter(|v| v.is_finite()),
        Some(f) if band_values.len() >= 2 => match (band_values[0], band_values[1]) {
            (Some(a), Some(b)) => f.evaluate_scalar(a, b),
            _ => None,
        },
        Some(_) => None,
    };
    match computed {
        Some(v) => EvalPixelOutcome::Value(v),
        None => EvalPixelOutcome::Nodata,
    }
}

/// Canonical dual-epoch scalar delta `Δ = B − A` evaluation preserving
/// independent `SCL` masking and `0.0` deltas.
#[inline]
pub(crate) fn eval_temporal_delta(
    sample_a: EvalPixelOutcome,
    sample_b: EvalPixelOutcome,
) -> EvalPixelOutcome {
    match (sample_a, sample_b) {
        (EvalPixelOutcome::SclMasked(c), _) | (_, EvalPixelOutcome::SclMasked(c)) => {
            EvalPixelOutcome::SclMasked(c)
        }
        (EvalPixelOutcome::Unavailable, _) | (_, EvalPixelOutcome::Unavailable) => {
            EvalPixelOutcome::Unavailable
        }
        (EvalPixelOutcome::Value(a), EvalPixelOutcome::Value(b)) => {
            let d = b - a;
            if d.is_finite() {
                EvalPixelOutcome::Value(d)
            } else {
                EvalPixelOutcome::Nodata
            }
        }
        _ => EvalPixelOutcome::Nodata,
    }
}

/// Prepared evaluation state for one [`ScalarEvalSpec`] relative to a
/// canonical output grid `(out_frame, out_w, out_h)`, backed by per-band
/// [`BandWindowReader`]s so sequential strip exports and zonal scans reuse
/// decoded tile chunks without re-decoding or bloating `SharedChunkCache`.
pub(crate) struct PreparedScalarEvaluator {
    out_frame: Arc<Frame>,
    out_w: u32,
    out_h: u32,
    formula: Option<BandMathFormula>,
    bands: Vec<BandInputSpec>,
    band_affines: Vec<Option<[f64; 6]>>,
    band_is_identity: Vec<bool>,
    band_refreshed: Vec<bool>,
    band_readers: Vec<BandWindowReader>,
    scl: Option<BandInputSpec>,
    scl_affine: Option<[f64; 6]>,
    scl_mask: SclMaskConfig,
    scl_refreshed: bool,
    scl_reader: BandWindowReader,
}

impl PreparedScalarEvaluator {
    pub(crate) fn new(
        spec: ScalarEvalSpec,
        out_frame: Arc<Frame>,
        out_w: u32,
        out_h: u32,
        band0_is_canonical: bool,
    ) -> Self {
        let (formula, bands, scl, scl_mask) = match spec {
            ScalarEvalSpec::Single { input, .. } => {
                (None, vec![input], None, SclMaskConfig::DISABLED)
            }
            ScalarEvalSpec::BandMath {
                formula,
                bands,
                scl,
                scl_mask,
                ..
            } => (Some(formula), bands, scl, scl_mask),
        };
        let band_is_identity: Vec<bool> = bands
            .iter()
            .enumerate()
            .map(|(i, b)| {
                (band0_is_canonical && i == 0)
                    || (b.width() == out_w
                        && b.height() == out_h
                        && b.frame.as_ref() == out_frame.as_ref())
            })
            .collect();
        let band_affines: Vec<Option<[f64; 6]>> = bands
            .iter()
            .enumerate()
            .map(|(i, b)| {
                if band_is_identity[i] {
                    None
                } else {
                    out_frame.pixel_affine_to(out_w, out_h, &b.frame, b.width(), b.height())
                }
            })
            .collect();
        let scl_affine = scl
            .as_ref()
            .filter(|_| scl_mask.enabled)
            .and_then(|s| out_frame.pixel_affine_to(out_w, out_h, &s.frame, s.width(), s.height()));
        let n = bands.len();
        let band_readers = (0..n).map(|_| BandWindowReader::new()).collect();
        Self {
            out_frame,
            out_w,
            out_h,
            formula,
            bands,
            band_affines,
            band_is_identity,
            band_refreshed: vec![false; n],
            band_readers,
            scl,
            scl_affine,
            scl_mask,
            scl_refreshed: false,
            scl_reader: BandWindowReader::new(),
        }
    }

    pub(crate) fn ref_band_and_refreshed_mut(&mut self) -> Option<(&mut BandInputSpec, &mut bool)> {
        let band = self.bands.first_mut()?;
        let refreshed = self.band_refreshed.first_mut()?;
        Some((band, refreshed))
    }

    /// Maximum pixel-area density ratio of any secondary band (`1..`) relative to
    /// the canonical reference grid (`>= 1.0`).
    pub(crate) fn max_secondary_area_ratio(&self) -> f64 {
        let mut max_ratio = 1.0_f64;
        for (i, band) in self.bands.iter().enumerate().skip(1) {
            let ratio = self.band_affines[i]
                .map(|m| (m[0] * m[4] - m[1] * m[3]).abs())
                .filter(|r| r.is_finite() && *r > 0.0)
                .unwrap_or_else(|| {
                    let ref_px = f64::from(self.out_w.max(1)) * f64::from(self.out_h.max(1));
                    let dst_px = f64::from(band.width().max(1)) * f64::from(band.height().max(1));
                    dst_px / ref_px
                });
            max_ratio = max_ratio.max(ratio);
        }
        max_ratio
    }

    pub(crate) fn has_secondary_or_scl(&self) -> bool {
        self.bands.len() > 1 || self.scl_mask.enabled
    }

    /// Update all bands (`0..`) and active `SCL` readers for `ref_rects`.
    pub(crate) fn update_for_rects(
        &mut self,
        eval_ctx: &EvalRuntimeCtx,
        ref_rects: &[PixelRect],
        cache_policy: ChunkCachePolicy,
        ctx: &DecodeContext<'_>,
    ) -> Result<(), String> {
        self.update_bands_range(0, eval_ctx, ref_rects, cache_policy, ctx)
    }

    /// Update only secondary bands (`1..`) and active `SCL` readers for
    /// `ref_rects` (leaving `bands[0]` for callers that stream reference chunks
    /// directly).
    pub(crate) fn update_secondary_for_rects(
        &mut self,
        eval_ctx: &EvalRuntimeCtx,
        ref_rects: &[PixelRect],
        cache_policy: ChunkCachePolicy,
        ctx: &DecodeContext<'_>,
    ) -> Result<(), String> {
        self.update_bands_range(1, eval_ctx, ref_rects, cache_policy, ctx)
    }

    fn update_bands_range(
        &mut self,
        start_idx: usize,
        eval_ctx: &EvalRuntimeCtx,
        ref_rects: &[PixelRect],
        cache_policy: ChunkCachePolicy,
        ctx: &DecodeContext<'_>,
    ) -> Result<(), String> {
        for i in start_idx..self.bands.len() {
            let band = &mut self.bands[i];
            if self.band_is_identity[i] {
                self.band_readers[i].update_for_rects(
                    eval_ctx,
                    band,
                    ref_rects,
                    cache_policy,
                    &mut self.band_refreshed[i],
                    ctx,
                )?;
            } else {
                let mapped: Vec<PixelRect> = ref_rects
                    .iter()
                    .filter_map(|&r| {
                        map_ref_rect_to_band_rect(
                            r,
                            &self.out_frame,
                            self.out_w,
                            self.out_h,
                            band,
                            self.band_affines[i],
                        )
                    })
                    .collect();
                self.band_readers[i].update_for_rects(
                    eval_ctx,
                    band,
                    &mapped,
                    cache_policy,
                    &mut self.band_refreshed[i],
                    ctx,
                )?;
            }
        }

        if self.scl_mask.enabled
            && let Some(scl_band) = self.scl.as_mut()
        {
            let mapped: Vec<PixelRect> = ref_rects
                .iter()
                .filter_map(|&r| {
                    map_ref_rect_to_band_rect(
                        r,
                        &self.out_frame,
                        self.out_w,
                        self.out_h,
                        scl_band,
                        self.scl_affine,
                    )
                })
                .collect();
            self.scl_reader.update_for_rects(
                eval_ctx,
                scl_band,
                &mapped,
                cache_policy,
                &mut self.scl_refreshed,
                ctx,
            )?;
        } else {
            self.scl_reader.clear();
        }
        Ok(())
    }

    #[inline]
    pub(crate) fn eval_pixel(
        &self,
        pixel: (u32, u32),
        scratch: &mut Vec<Option<f64>>,
    ) -> EvalPixelOutcome {
        self.eval_pixel_inner(pixel, None, scratch)
    }

    #[inline]
    pub(crate) fn eval_pixel_with_band0(
        &self,
        pixel: (u32, u32),
        band0_val: Option<f64>,
        scratch: &mut Vec<Option<f64>>,
    ) -> EvalPixelOutcome {
        self.eval_pixel_inner(pixel, Some(band0_val), scratch)
    }

    #[inline]
    fn eval_pixel_inner(
        &self,
        pixel: (u32, u32),
        band0_override: Option<Option<f64>>,
        scratch: &mut Vec<Option<f64>>,
    ) -> EvalPixelOutcome {
        let (px, py) = pixel;
        let scl_class = if self.scl_mask.enabled
            && let Some(scl_band) = self.scl.as_ref()
        {
            map_ref_pixel_to_band(
                px,
                py,
                &self.out_frame,
                self.out_w,
                self.out_h,
                scl_band,
                self.scl_affine,
            )
            .and_then(|(sx, sy)| {
                self.scl_reader
                    .sample_scl_class(sx, sy, scl_band.nodata_class_lt_32)
            })
        } else {
            None
        };
        scratch.clear();
        for (i, band) in self.bands.iter().enumerate() {
            let val = if i == 0
                && let Some(v0) = band0_override
            {
                v0
            } else if self.band_is_identity[i] {
                self.band_readers[i].sample_f64(px, py)
            } else {
                map_ref_pixel_to_band(
                    px,
                    py,
                    &self.out_frame,
                    self.out_w,
                    self.out_h,
                    band,
                    self.band_affines[i],
                )
                .and_then(|(bx, by)| self.band_readers[i].sample_f64(bx, by))
            };
            scratch.push(val);
        }
        eval_scalar_from_samples(
            self.formula,
            scratch,
            false,
            scl_class,
            false,
            self.scl_mask,
        )
    }
}

/// Owned, `Send + Sync + 'static` descriptor for one analytical raster band
/// (or `SCL` mask) usable off the UI thread without holding `&LayerStack`.
#[derive(Clone)]
pub(crate) struct BandInputSpec {
    pub(crate) source: Arc<dyn RasterSource>,
    pub(crate) frame: Arc<Frame>,
    /// Active stream spec (including band key, pixel format, and deterministic
    /// `decode_rev`) for `SharedChunkCache`-consistent region planning & reading.
    pub(crate) spec: veldmap_core::tile::TileStreamSpec,
    /// Decode-time user NoData override applied when reading this band.
    pub(crate) nodata_override: veldmap_core::tile::NodataOverride,
    pub(crate) prefetcher: Option<RemotePrefetcher>,
    pub(crate) nodata_class_lt_32: Option<u16>,
    pub(crate) units: Option<String>,
    /// Metres-per-vertical-unit scale factor for quantitative slope gradients
    /// (resolved from GeoTIFF `4099`/`4096`, `GDAL_METADATA UNITTYPE`, or STAC
    /// `raster:bands[].unit`, defaulting to `1.0`).
    pub(crate) vertical_to_metres: f64,
    /// Optional remote reopen/refresh descriptor so mid-scan `401`/`403` errors
    /// on already-open remote assets can perform a 1-retry STAC URL refresh.
    pub(crate) refresh_remote: Option<RemoteCogSourceSpec>,
}

/// Resolve physical units for `band` on `desc`, applying canonical vertical
/// unit precedence (explicit `4099` > `band.units` > inferred `4096`) strictly
/// for single-band non-SCL rasters so multi-band orthophotos in compound CRSs
/// never tag reflectance as metres.
fn resolve_eval_band_units(
    desc: &veldmap_raster::RasterDescription,
    band: BandKey,
    is_scl: bool,
) -> Option<String> {
    if !is_scl && desc.indexed_bands().count() == 1 {
        desc.vertical_unit_for_band(band).map(str::to_owned)
    } else {
        desc.band_info(band).and_then(|b| b.units.clone())
    }
}

impl BandInputSpec {
    pub(crate) fn width(&self) -> u32 {
        self.source.description().width
    }

    pub(crate) fn height(&self) -> u32 {
        self.source.description().height
    }

    pub(crate) fn is_remote(&self) -> bool {
        self.prefetcher.is_some()
    }

    pub(crate) fn pixel_at(&self, lat_deg: f64, lon_deg: f64) -> Option<(u32, u32)> {
        frame_pixel_at(&self.frame, self.width(), self.height(), lat_deg, lon_deg)
    }

    fn from_asset(
        asset: &RasterAsset,
        band: BandKey,
        format: PixelFormat,
        is_scl: bool,
        refresh_remote: Option<RemoteCogSourceSpec>,
    ) -> Self {
        let nodata_override = if is_scl {
            veldmap_core::tile::NodataOverride::Source
        } else {
            asset.nodata_override()
        };
        let base_spec = veldmap_raster::stream_spec_for_band(band, format);
        let spec = base_spec.with_nodata_override(nodata_override);
        let nodata_class_lt_32 = is_scl
            .then(|| scl_cpu_maskable_nodata_class(asset))
            .flatten();
        let units = resolve_eval_band_units(asset.source().description(), band, is_scl);
        let vertical_to_metres =
            super::asset::resolve_vertical_to_metres(asset.source().description(), band);
        let refresh_remote =
            refresh_remote.or_else(|| asset.remote_meta().and_then(|m| m.to_refresh_remote_spec()));
        Self {
            source: Arc::clone(asset.source()),
            frame: Arc::clone(asset.geo().frame()),
            spec,
            nodata_override,
            prefetcher: asset.remote_prefetcher().cloned(),
            nodata_class_lt_32,
            units,
            vertical_to_metres,
            refresh_remote,
        }
    }
}

/// Owned, `Send + Sync + 'static` scalar evaluation target for one epoch or
/// static layer (`Single` or `BandMath`).
#[derive(Clone)]
pub(crate) enum ScalarEvalSpec {
    Single {
        input: BandInputSpec,
        band_label: String,
    },
    BandMath {
        formula: BandMathFormula,
        formula_label: String,
        bands: Vec<BandInputSpec>,
        scl: Option<BandInputSpec>,
        scl_mask: SclMaskConfig,
    },
}

impl ScalarEvalSpec {
    /// Canonical reference band (`bands[0]` for `BandMath`, `input` for `Single`).
    pub(crate) fn reference_input(&self) -> &BandInputSpec {
        match self {
            Self::Single { input, .. } => input,
            Self::BandMath { bands, .. } => &bands[0],
        }
    }

    pub(crate) fn output_units(&self) -> Option<String> {
        match self {
            Self::Single { input, .. } => input.units.clone(),
            Self::BandMath { formula, bands, .. } => (*formula == BandMathFormula::Difference)
                .then(|| bands.first().and_then(|b| b.units.clone()))
                .flatten(),
        }
    }

    pub(crate) fn formula_or_band_label(&self) -> String {
        match self {
            Self::Single { band_label, .. } => band_label.clone(),
            Self::BandMath { formula_label, .. } => formula_label.clone(),
        }
    }

    pub(crate) fn crs_label(&self) -> String {
        self.reference_input().frame.crs_label()
    }

    pub(crate) fn scl_mask_bits_if_enabled(&self) -> Option<u32> {
        match self {
            Self::Single { .. } => None,
            Self::BandMath { scl, scl_mask, .. } => {
                scl.as_ref().and_then(|_| scl_mask.active_bits())
            }
        }
    }

    /// Return whether any input band (or active `SCL` band) is backed by a
    /// remote HTTP Range COG.
    pub(crate) fn is_remote(&self) -> bool {
        match self {
            Self::Single { input, .. } => input.is_remote(),
            Self::BandMath {
                bands,
                scl,
                scl_mask,
                ..
            } => {
                bands.iter().any(BandInputSpec::is_remote)
                    || (scl_mask.enabled && scl.as_ref().is_some_and(BandInputSpec::is_remote))
            }
        }
    }

    /// Resolve a `SingleRaster` asset into a scalar evaluation target.
    ///
    /// Uses the currently active `BandKey::Index(b)` as `R32Float`, or falls
    /// back to the first indexed data band when the layer is on `Display`
    /// (`Rgba8UnormSrgb`). Rejects display-only PNG/JPEG images that have no
    /// indexed numeric bands.
    pub(super) fn from_single_asset(
        asset: &RasterAsset,
        refresh_remote: Option<RemoteCogSourceSpec>,
    ) -> Result<Self, String> {
        let spec = asset.meta().spec;
        let desc = asset.source().description();
        let target_band = match spec.band {
            BandKey::Index(idx) => BandKey::Index(idx),
            BandKey::Named(hash) => BandKey::Named(hash),
            BandKey::Display => desc
                .bands
                .iter()
                .find_map(|b| {
                    matches!(b.band_key, BandKey::Index(_) | BandKey::Named(_))
                        .then_some(b.band_key)
                })
                .ok_or_else(|| {
                    format!(
                        "'{}' is a display-only image (PNG/JPEG); analytical statistics require a GeoTIFF/COG band or Band Math layer",
                        asset.label()
                    )
                })?,
        };
        let band_label = desc
            .band_info(target_band)
            .and_then(|info| info.name.clone())
            .unwrap_or_else(|| "Band 1".to_owned());
        let input = BandInputSpec::from_asset(
            asset,
            target_band,
            PixelFormat::R32Float,
            false,
            refresh_remote,
        );
        Ok(Self::Single { input, band_label })
    }

    pub(super) fn from_band_set(
        bands: &[RasterAsset],
        scl: Option<&RasterAsset>,
        style: &BandMathStyle,
        band_remotes: &[Option<RemoteCogSourceSpec>],
        scl_remote: Option<RemoteCogSourceSpec>,
    ) -> Result<Self, String> {
        let formula = style.formula();
        if !formula.is_scalar() {
            return Err(format!(
                "'{}' is an RGB composite; switch to a scalar formula (NDVI, NDWI, NBR, NDSI, Difference, or Ratio) for quantitative statistics",
                style.recipe_label()
            ));
        }
        if bands.len() < 2 {
            return Err(
                "Band Math layer requires at least 2 bands for scalar evaluation".to_owned(),
            );
        }
        let band_inputs = bands
            .iter()
            .enumerate()
            .map(|(i, a)| {
                let s = a.meta().spec;
                let remote = band_remotes.get(i).and_then(Clone::clone);
                BandInputSpec::from_asset(a, s.band, PixelFormat::R32Float, false, remote)
            })
            .collect();
        let scl_input = scl.map(|a| {
            let s = a.meta().spec;
            BandInputSpec::from_asset(a, s.band, s.format, true, scl_remote)
        });
        Ok(Self::BandMath {
            formula,
            formula_label: style.recipe_label().to_owned(),
            bands: band_inputs,
            scl: scl_input,
            scl_mask: SclMaskConfig {
                enabled: style.scl_mask_enabled(),
                mask_bits: style.scl_mask_bits(),
            },
        })
    }

    pub(super) fn from_band_math(
        bm: &BandMathLayerData,
        band_remotes: &[Option<RemoteCogSourceSpec>],
        scl_remote: Option<RemoteCogSourceSpec>,
    ) -> Result<Self, String> {
        Self::from_band_set(
            &bm.bands,
            bm.scl.as_ref(),
            &bm.style,
            band_remotes,
            scl_remote,
        )
    }

    pub(super) fn from_timeline_content(
        content: &SceneContent,
        band_math_style: Option<&BandMathStyle>,
        source: &TimelineEpochSourceSpec,
    ) -> Result<Self, String> {
        match content {
            SceneContent::Single(asset) => {
                let remote = match source {
                    TimelineEpochSourceSpec::RemoteSingle { remote, .. } => Some(remote.clone()),
                    _ => None,
                };
                Self::from_single_asset(asset, remote)
            }
            SceneContent::BandSet { bands, scl } => {
                let style = band_math_style
                    .ok_or_else(|| "Timeline Band Math layer is missing its style".to_owned())?;
                let (band_remotes, scl_remote) = match source {
                    TimelineEpochSourceSpec::BandMath { bands, scl } => {
                        let br = bands
                            .iter()
                            .map(|spec| match spec {
                                BandMathAssetOpenSpec::Remote { remote, .. } => {
                                    Some(remote.clone())
                                }
                                BandMathAssetOpenSpec::Local { .. } => None,
                            })
                            .collect::<Vec<_>>();
                        let sr = scl.as_ref().and_then(|spec| match spec {
                            BandMathAssetOpenSpec::Remote { remote, .. } => Some(remote.clone()),
                            BandMathAssetOpenSpec::Local { .. } => None,
                        });
                        (br, sr)
                    }
                    _ => (Vec::new(), None),
                };
                Self::from_band_set(bands, scl.as_deref(), style, &band_remotes, scl_remote)
            }
        }
    }
}

/// One chronological epoch entry inside [`AnalyticsTargetKind::Timeline`].
#[derive(Clone)]
pub(crate) struct AnalyticsEpochPlan {
    pub(crate) epoch_idx: usize,
    pub(crate) label: String,
    pub(crate) date_label: String,
    pub(crate) sort_key: String,
    pub(crate) cloud_cover: Option<f32>,
    /// Already-open epoch content cloned from `LayerStack` (avoids re-opening
    /// epochs currently resident in the interactive 6-epoch LRU).
    pub(crate) ready: Option<ScalarEvalSpec>,
    /// Source descriptor used to stream unopened epochs sequentially off the UI
    /// thread without mutating `LayerStack` or thrashing the 6-epoch GPU LRU.
    pub(crate) source: TimelineEpochSourceSpec,
}

/// Shared `DemMosaic` evaluation target snapshot (used by both Analytics and
/// Float32 GeoTIFF export).
#[derive(Clone)]
pub(crate) struct DemMosaicTarget {
    pub(crate) preset: DemMosaicPreset,
    pub(crate) base_url: String,
    pub(crate) open_geocells: HashMap<GeocellCoord, BandInputSpec>,
    pub(crate) negative_ocean: HashSet<GeocellCoord>,
}

/// One ready scene inside [`CatalogMosaicEvalTarget`] paired with exact
/// provenance (`scene_id`, UTC acquisition timestamp, MGRS tile, cloud cover).
#[derive(Clone)]
pub(crate) struct CatalogMosaicEvalScene {
    pub(crate) provenance: SceneProvenance,
    pub(crate) spec: ScalarEvalSpec,
}

/// Shared live `CatalogTemporalMosaic` evaluation target snapshot (used by both
/// Analytics and Float32 GeoTIFF export), with scenes ordered **topmost-first**
/// matching GPU fragment-`discard` precedence.
#[derive(Clone)]
pub(crate) struct CatalogMosaicEvalTarget {
    /// Ready scenes for Epoch B (or active single date), ordered topmost-first.
    pub(crate) scenes_b: Vec<CatalogMosaicEvalScene>,
    /// Ready scenes for Epoch A (when comparing), ordered topmost-first.
    pub(crate) scenes_a: Vec<CatalogMosaicEvalScene>,
    pub(crate) is_scalar_diff: bool,
    pub(crate) epoch_a_label: Option<String>,
    pub(crate) epoch_b_label: String,
    pub(crate) formula_label: String,
}

/// Target evaluation topology snapshotted from [`super::OverlayManager`] for
/// analytics.
#[derive(Clone)]
pub(crate) enum AnalyticsTargetKind {
    Static(ScalarEvalSpec),
    Timeline {
        epochs: Vec<AnalyticsEpochPlan>,
        band_math_style: Option<BandMathStyleSpec>,
        band_math_formula_label: Option<String>,
        preferred_band_index: Option<u16>,
        single_nodata_override: veldmap_core::tile::NodataOverride,
    },
    DemMosaic(DemMosaicTarget),
    CatalogMosaic(CatalogMosaicEvalTarget),
}

/// Shared off-UI-thread runtime context handed to analytical scan and Float32
/// GeoTIFF export workers so both share `SharedChunkCache`, `MemoryBudget`,
/// `NetContext`, and workspace `StacItemFlightCache` without borrowing
/// `LayerStack`.
#[derive(Clone)]
pub(crate) struct EvalRuntimeCtx {
    pub(super) workspace_epoch: u64,
    pub(super) flight_cache: StacItemFlightCache,
    pub(super) runtime: Arc<OverlayRuntime>,
}

impl EvalRuntimeCtx {
    /// Build a [`DecodeContext`] borrowing the shared `SharedChunkCache`,
    /// `DecodeBudgetTracker`, and `MemoryBudget` with the caller's `cancel`.
    pub(crate) fn decode_context<'a>(&'a self, cancel: &'a CancelToken) -> DecodeContext<'a> {
        self.runtime.decode_context(cancel)
    }

    /// Optional shared [`NetContext`] for async remote prefetching and STAC
    /// epoch streaming.
    pub(crate) fn net(&self) -> Option<Arc<NetContext>> {
        self.runtime.net()
    }
}

/// Immutable, `Send + 'static` layer snapshot handed to off-UI-thread
/// evaluation workers (`crate::analytics` and `crate::export::geotiff`).
#[derive(Clone)]
pub(crate) struct EvalLayerTarget<K> {
    pub(crate) layer_id: LayerId,
    pub(crate) layer_name: String,
    pub(crate) ctx: EvalRuntimeCtx,
    pub(crate) kind: K,
}

impl<K> EvalLayerTarget<K> {
    /// Build a [`DecodeContext`] borrowing the shared `SharedChunkCache`,
    /// `DecodeBudgetTracker`, and `MemoryBudget` with the caller's `cancel`.
    pub(crate) fn decode_context<'a>(&'a self, cancel: &'a CancelToken) -> DecodeContext<'a> {
        self.ctx.decode_context(cancel)
    }

    /// Optional shared [`NetContext`] for async remote prefetching and STAC
    /// epoch streaming.
    pub(crate) fn net(&self) -> Option<Arc<NetContext>> {
        self.ctx.net()
    }
}

/// Evaluation payload for a Float32 GeoTIFF export target.
#[derive(Clone)]
pub(crate) enum GeoTiffExportKind {
    /// Single scientific band or scalar Band Math recipe (including Timeline
    /// active single epoch).
    Single(Box<ScalarEvalSpec>),
    /// Dual-epoch temporal difference `Δ = B − A` rendered onto **Epoch B's**
    /// canonical `Frame` and pixel grid, resampling Epoch A via `Frame`
    /// (same-CRS affine or cross-CRS `geodetic -> fraction_at`) and applying
    /// independent `SCL` masks on both epochs.
    TemporalDiff {
        epoch_a: Box<ScalarEvalSpec>,
        epoch_b: Box<ScalarEvalSpec>,
        label_a: String,
        label_b: String,
    },
    /// Global virtual DEM mosaic (`LayerKind::DynamicMosaic(StaticGrid)`) —
    /// supports single-geocell Float32 GeoTIFF export (AOI or viewport strictly
    /// inside one `1°×1°` geocell); rejects multi-geocell stitching explicitly.
    DemMosaic(DemMosaicTarget),
    /// Live Sentinel-2 L2A catalog mosaic (`LayerKind::DynamicMosaic(CatalogTemporal)`)
    /// — supports single-scene (or single-scene `ScalarDiff`) Float32 GeoTIFF
    /// export clipped to Active AOI or Current Viewport; rejects multi-scene
    /// stitching explicitly.
    CatalogMosaic(CatalogMosaicEvalTarget),
}

impl GeoTiffExportKind {
    /// Canonical output reference band (`bands[0]` of the exported grid: for
    /// [`Self::TemporalDiff`], this is always Epoch B's reference band; `None`
    /// for unresolved [`Self::DemMosaic`] or [`Self::CatalogMosaic`]).
    pub(crate) fn canonical_reference(&self) -> Option<&BandInputSpec> {
        match self {
            Self::Single(spec) => Some(spec.reference_input()),
            Self::TemporalDiff { epoch_b, .. } => Some(epoch_b.reference_input()),
            Self::DemMosaic(_) | Self::CatalogMosaic(_) => None,
        }
    }

    pub(crate) fn is_remote(&self) -> bool {
        match self {
            Self::Single(spec) => spec.is_remote(),
            Self::TemporalDiff {
                epoch_a, epoch_b, ..
            } => epoch_a.is_remote() || epoch_b.is_remote(),
            Self::DemMosaic(_) => true,
            Self::CatalogMosaic(cm) => cm
                .scenes_b
                .iter()
                .chain(cm.scenes_a.iter())
                .any(|s| s.spec.is_remote()),
        }
    }

    pub(crate) fn output_units(&self) -> Option<String> {
        match self {
            Self::Single(spec) => spec.output_units(),
            Self::TemporalDiff { epoch_b, .. } => epoch_b.output_units(),
            Self::DemMosaic(_) => Some("m".to_owned()),
            Self::CatalogMosaic(cm) => cm.scenes_b.first().and_then(|s| s.spec.output_units()),
        }
    }

    pub(crate) fn description(&self) -> String {
        match self {
            Self::Single(spec) => spec.formula_or_band_label(),
            Self::TemporalDiff {
                epoch_b,
                label_a,
                label_b,
                ..
            } => format!(
                "{} delta ({label_b} - {label_a})",
                epoch_b.formula_or_band_label()
            ),
            Self::DemMosaic(dm) => dm.preset.default_title().to_owned(),
            Self::CatalogMosaic(cm) => {
                if cm.is_scalar_diff
                    && let Some(la) = &cm.epoch_a_label
                {
                    format!("{} delta ({} - {la})", cm.formula_label, cm.epoch_b_label)
                } else {
                    format!("{} ({})", cm.formula_label, cm.epoch_b_label)
                }
            }
        }
    }
}

impl EvalLayerTarget<GeoTiffExportKind> {
    /// Canonical output raster dimensions `(width, height)` in pixels (`None`
    /// for unresolved `DemMosaic`).
    pub(crate) fn dimensions(&self) -> Option<(u32, u32)> {
        let r = self.kind.canonical_reference()?;
        Some((r.width(), r.height()))
    }

    /// Canonical output georeference frame (`None` for unresolved `DemMosaic`).
    pub(crate) fn frame(&self) -> Option<&Arc<Frame>> {
        Some(&self.kind.canonical_reference()?.frame)
    }

    /// Extract exportable CRS provenance & top-left `PixelIsArea` affine (or
    /// [`FrameExportGeoref::DenseTieGrid`] for curvilinear swaths).
    pub(crate) fn export_georef(&self) -> Option<FrameExportGeoref> {
        let (w, h) = self.dimensions()?;
        Some(self.frame()?.export_georef(w, h))
    }

    /// Whether any source band involved in this export is backed by a remote
    /// HTTP Range COG.
    pub(crate) fn is_remote(&self) -> bool {
        self.kind.is_remote()
    }
}

fn snapshot_dem_mosaic_open_geocells(
    dm: &DemMosaicLayerData,
) -> HashMap<GeocellCoord, BandInputSpec> {
    dm.open_assets_iter()
        .map(|(coord, asset)| {
            let input = BandInputSpec::from_asset(
                asset,
                BandKey::Index(0),
                PixelFormat::R32Float,
                false,
                None,
            );
            (coord, input)
        })
        .collect()
}

fn snapshot_catalog_mosaic_target(
    cm: &CatalogTemporalMosaic,
) -> Result<CatalogMosaicEvalTarget, String> {
    let style = cm.band_math_style();
    if !cm.lens().is_analytical() || !style.formula().is_scalar() {
        return Err(format!(
            "'{}' is an RGB / visual view; switch to a scalar analytical lens (NDVI, NDWI, NBR, or NDSI) for quantitative statistics and Float32 GeoTIFF export",
            cm.lens().label()
        ));
    }

    let collect_scenes = |iter: Box<
        dyn DoubleEndedIterator<
                Item = (
                    &super::mosaic::CatalogSceneSlotKey,
                    &super::mosaic::CatalogSceneSlot,
                ),
            > + '_,
    >|
     -> Result<Vec<CatalogMosaicEvalScene>, String> {
        let mut out = Vec::new();
        // Reverse back-to-front painter's order so index 0 is topmost/last-drawn.
        for (_, slot) in iter.rev() {
            let spec = match &slot.content {
                SceneContent::BandSet { bands, scl } => {
                    ScalarEvalSpec::from_band_set(bands, scl.as_deref(), style, &[], None)?
                }
                SceneContent::Single(asset) => ScalarEvalSpec::from_single_asset(asset, None)?,
            };
            out.push(CatalogMosaicEvalScene {
                provenance: slot.provenance.clone(),
                spec,
            });
        }
        Ok(out)
    };

    let scenes_b = collect_scenes(Box::new(cm.ready_epoch_b_iter()))?;
    if scenes_b.is_empty() {
        return Err(
            "No open catalog mosaic scenes cover this area yet; zoom in to <= 150 m/px and wait for analytical scenes to load."
                .to_owned(),
        );
    }

    let is_scalar_diff =
        cm.compare() == CatalogMosaicCompareMode::ScalarDiff && cm.has_active_comparison();
    let scenes_a = if cm.has_active_comparison() {
        collect_scenes(Box::new(cm.ready_epoch_a_iter()))?
    } else {
        Vec::new()
    };
    if is_scalar_diff && scenes_a.is_empty() {
        return Err(
            "Reference Epoch A scenes are still loading; wait for both epochs to finish loading before exporting diff."
                .to_owned(),
        );
    }

    let (date_a_opt, date_b_utc) = cm.target_dates();
    let epoch_b_label = date_b_utc.format_iso();
    let epoch_a_label = date_a_opt.map(veldmap_core::clock::UtcDate::format_iso);
    Ok(CatalogMosaicEvalTarget {
        scenes_b,
        scenes_a,
        is_scalar_diff,
        epoch_a_label,
        epoch_b_label,
        formula_label: style.recipe_label().to_owned(),
    })
}

struct LayerTargetMappers<K> {
    single: fn(ScalarEvalSpec) -> K,
    dem: fn(DemMosaicTarget) -> K,
    catalog: fn(CatalogMosaicEvalTarget) -> K,
    timeline: fn(&TimelineLayerData) -> Result<K, String>,
}

fn snapshot_layer_target<K>(
    layer: &OverlayLayer,
    workspace_epoch: u64,
    flight_cache: StacItemFlightCache,
    runtime: Arc<OverlayRuntime>,
    mappers: LayerTargetMappers<K>,
) -> Result<EvalLayerTarget<K>, String> {
    let kind = match layer.kind() {
        LayerKind::SingleRaster { asset, .. } => {
            (mappers.single)(ScalarEvalSpec::from_single_asset(asset, None)?)
        }
        LayerKind::BandMath(bm) => (mappers.single)(ScalarEvalSpec::from_band_math(bm, &[], None)?),
        LayerKind::Timeline(tl) => (mappers.timeline)(tl)?,
        LayerKind::DynamicMosaic(mosaic) => match mosaic.as_ref() {
            DynamicSceneMosaic::StaticGrid(dm) => (mappers.dem)(DemMosaicTarget {
                preset: dm.preset(),
                base_url: dm.base_url().to_owned(),
                open_geocells: snapshot_dem_mosaic_open_geocells(dm),
                negative_ocean: dm.negative_ocean_snapshot(),
            }),
            DynamicSceneMosaic::CatalogTemporal(cm) => {
                (mappers.catalog)(snapshot_catalog_mosaic_target(cm)?)
            }
        },
    };
    Ok(EvalLayerTarget {
        layer_id: layer.id(),
        layer_name: layer.name().to_owned(),
        ctx: EvalRuntimeCtx {
            workspace_epoch,
            flight_cache,
            runtime,
        },
        kind,
    })
}

/// Snapshot an [`OverlayLayer`] into an immutable [`EvalLayerTarget<GeoTiffExportKind>`]
/// for Float32 GeoTIFF export.
pub(super) fn snapshot_layer_for_geotiff_export(
    layer: &OverlayLayer,
    workspace_epoch: u64,
    flight_cache: StacItemFlightCache,
    runtime: Arc<OverlayRuntime>,
) -> Result<EvalLayerTarget<GeoTiffExportKind>, String> {
    snapshot_layer_target(
        layer,
        workspace_epoch,
        flight_cache,
        runtime,
        LayerTargetMappers {
            single: |s| GeoTiffExportKind::Single(Box::new(s)),
            dem: GeoTiffExportKind::DemMosaic,
            catalog: GeoTiffExportKind::CatalogMosaic,
            timeline: snapshot_timeline_for_geotiff_export,
        },
    )
}

fn snapshot_timeline_for_geotiff_export(
    tl: &TimelineLayerData,
) -> Result<GeoTiffExportKind, String> {
    if let Some(style) = tl.band_math_style()
        && !style.formula().is_scalar()
    {
        return Err(format!(
            "Timeline '{}' uses RGB composite '{}'; Float32 GeoTIFF export requires a scalar formula or scientific band",
            style.recipe_label(),
            style.formula().short_label()
        ));
    }
    let active_idx = tl.active_idx();
    let active_ep = tl
        .epoch(active_idx)
        .ok_or_else(|| "Timeline has no active epoch to export".to_owned())?;
    let active_content = tl.epoch_content(active_idx).ok_or_else(|| {
        format!(
            "Active epoch '{}' is still loading; wait for it to finish opening before exporting",
            active_ep.date_label()
        )
    })?;
    let active_spec = ScalarEvalSpec::from_timeline_content(
        active_content,
        tl.band_math_style(),
        active_ep.source(),
    )?;

    match tl.compare() {
        TimelineCompareMode::ScalarDiff { ref_idx } if ref_idx != active_idx => {
            let ref_ep = tl
                .epoch(ref_idx)
                .ok_or_else(|| "Timeline reference epoch A is missing".to_owned())?;
            let ref_content = tl.epoch_content(ref_idx).ok_or_else(|| {
                format!(
                    "Reference epoch '{}' is still loading; wait for both epochs to finish opening before exporting diff",
                    ref_ep.date_label()
                )
            })?;
            let ref_spec = ScalarEvalSpec::from_timeline_content(
                ref_content,
                tl.band_math_style(),
                ref_ep.source(),
            )?;
            Ok(GeoTiffExportKind::TemporalDiff {
                epoch_a: Box::new(ref_spec),
                epoch_b: Box::new(active_spec),
                label_a: ref_ep.date_label().to_owned(),
                label_b: active_ep.date_label().to_owned(),
            })
        }
        TimelineCompareMode::Single
        | TimelineCompareMode::ScalarDiff { .. }
        | TimelineCompareMode::CrossFade { .. }
        | TimelineCompareMode::EpochSwipe { .. } => {
            Ok(GeoTiffExportKind::Single(Box::new(active_spec)))
        }
    }
}

/// Snapshot an [`OverlayLayer`] into an immutable [`EvalLayerTarget<AnalyticsTargetKind>`].
pub(super) fn snapshot_layer_for_analytics(
    layer: &OverlayLayer,
    workspace_epoch: u64,
    flight_cache: StacItemFlightCache,
    runtime: Arc<OverlayRuntime>,
) -> Result<EvalLayerTarget<AnalyticsTargetKind>, String> {
    snapshot_layer_target(
        layer,
        workspace_epoch,
        flight_cache,
        runtime,
        LayerTargetMappers {
            single: AnalyticsTargetKind::Static,
            dem: AnalyticsTargetKind::DemMosaic,
            catalog: AnalyticsTargetKind::CatalogMosaic,
            timeline: snapshot_timeline_for_analytics,
        },
    )
}

fn snapshot_timeline_for_analytics(tl: &TimelineLayerData) -> Result<AnalyticsTargetKind, String> {
    if let Some(style) = tl.band_math_style()
        && !style.formula().is_scalar()
    {
        return Err(format!(
            "Timeline '{}' uses RGB composite '{}'; select a scalar timeline (e.g. NDVI/NDWI/NBR/NDSI or single-band scientific) for quantitative analytics",
            style.recipe_label(),
            style.formula().short_label()
        ));
    }
    let filtered = tl.filtered_indices();
    if filtered.is_empty() {
        return Err("Timeline has no epochs matching the current filter".to_owned());
    }
    let band_math_style = tl.band_math_style().map(|s| s.to_spec());
    let band_math_formula_label = tl.band_math_style().map(|s| s.recipe_label().to_owned());
    let preferred_band_index = tl.single_style().and_then(|s| s.band_index);

    let mut epochs = Vec::with_capacity(filtered.len());
    for idx in filtered {
        let Some(ep) = tl.epoch(idx) else {
            continue;
        };
        let ready = tl.epoch_content(idx).and_then(|c| {
            ScalarEvalSpec::from_timeline_content(c, tl.band_math_style(), ep.source()).ok()
        });
        epochs.push(AnalyticsEpochPlan {
            epoch_idx: idx,
            label: ep.label().to_owned(),
            date_label: ep.date_label().to_owned(),
            sort_key: ep.sort_key().to_owned(),
            cloud_cover: ep.cloud_cover(),
            ready,
            source: ep.source().clone(),
        });
    }
    let single_nodata_override = tl
        .single_style()
        .map_or(veldmap_core::tile::NodataOverride::Source, |s| {
            s.nodata_override.sanitized()
        });
    Ok(AnalyticsTargetKind::Timeline {
        epochs,
        band_math_style,
        band_math_formula_label,
        preferred_band_index,
        single_nodata_override,
    })
}

/// Synchronously open a remote COG off the Tokio runtime (reusing the shared
/// `StacItemFlightCache` with the workspace `scope_epoch` for 1-retry `401`/`403`
/// asset refresh).
fn open_remote_cog_blocking(
    rt: &OverlayRuntime,
    workspace_epoch: u64,
    flight_cache: &StacItemFlightCache,
    remote: &RemoteCogSourceSpec,
    is_scl: bool,
    cancel: &CancelToken,
) -> Result<(RemotePrefetcher, Arc<dyn RasterSource>, Frame), String> {
    if cancel.is_cancelled() {
        return Err("cancelled".to_owned());
    }
    let net = rt.online_net()?;
    let (trimmed_url, meta) = build_remote_asset_meta(
        RemoteAssetMetaInput {
            url: remote.url.clone(),
            auth_mode: remote.auth_mode,
            external_bands: remote.external_bands.clone(),
            is_scl,
            stac_item_href: remote.stac_item_href.clone(),
            asset_key: remote.asset_key.clone(),
            refresh_policy: remote.refresh_policy.clone(),
        },
        None,
    )?;
    let refresh = RemoteRefreshContext::from_meta(workspace_epoch, &meta, flight_cache);
    let extra_headers = remote.extra_headers.clone();
    let prefetcher = net
        .handle()
        .block_on(open_prefetcher_with_optional_refresh(
            &net,
            &trimmed_url,
            extra_headers,
            refresh,
            cancel,
        ))
        .map_err(|err| map_remote_open_err(err, cancel))?;
    let (source, frame) =
        open_remote_cog_source(&prefetcher, &remote.external_bands, &rt.budget, cancel).map_err(
            |e| {
                if cancel.is_cancelled() {
                    "cancelled".to_owned()
                } else {
                    e.message
                }
            },
        )?;
    Ok((prefetcher, source, frame))
}

fn map_remote_open_err(err: RemoteOpenError, cancel: &CancelToken) -> String {
    if cancel.is_cancelled() || err.is_cancelled() {
        "cancelled".to_owned()
    } else {
        err.to_string()
    }
}

/// Perform a single-attempt STAC `stac_item_href` refresh and reopen for one
/// remote COG descriptor off the Tokio runtime, returning the fresh
/// `(RemotePrefetcher, Arc<dyn RasterSource>, Frame)`.
pub(super) fn refresh_remote_cog_blocking(
    rt: &OverlayRuntime,
    workspace_epoch: u64,
    flight_cache: &StacItemFlightCache,
    remote: &RemoteCogSourceSpec,
    cancel: &CancelToken,
) -> Result<(RemotePrefetcher, Arc<dyn RasterSource>, Frame), String> {
    if cancel.is_cancelled() {
        return Err("cancelled".to_owned());
    }
    let ref_ctx = RemoteRefreshContext::from_source_spec(workspace_epoch, remote, flight_cache)?;
    let net = rt.online_net()?;
    let prefetcher = net
        .handle()
        .block_on(fetch_refreshed_prefetcher(&net, &ref_ctx, cancel))
        .map_err(|err| map_remote_open_err(err, cancel))?;
    let (source, frame) =
        open_remote_cog_source(&prefetcher, &remote.external_bands, &rt.budget, cancel).map_err(
            |e| {
                if cancel.is_cancelled() {
                    "cancelled".to_owned()
                } else {
                    e.message
                }
            },
        )?;
    Ok((prefetcher, source, frame))
}

/// Perform a single-attempt STAC `stac_item_href` refresh and reopen for an
/// already-open remote [`BandInputSpec`] using [`EvalRuntimeCtx`].
pub(crate) fn refresh_and_reopen_remote_band_ctx(
    eval_ctx: &EvalRuntimeCtx,
    input: &BandInputSpec,
    cancel: &CancelToken,
) -> Result<BandInputSpec, String> {
    let Some(remote) = input.refresh_remote.as_ref() else {
        return Err("remote asset has no STAC refresh metadata".to_owned());
    };
    let (prefetcher, source, frame) = refresh_remote_cog_blocking(
        &eval_ctx.runtime,
        eval_ctx.workspace_epoch,
        &eval_ctx.flight_cache,
        remote,
        cancel,
    )?;

    let mut refreshed = input.clone();
    refreshed.source = source;
    refreshed.frame = Arc::new(frame);
    refreshed.prefetcher = Some(prefetcher);
    Ok(refreshed)
}

/// Stream/open an unopened `Timeline` epoch off the UI thread directly into an
/// owned [`ScalarEvalSpec`] without mutating `LayerStack` or touching the
/// interactive 6-epoch GPU LRU.
///
/// When `open_optional_scl` is `false` and `SCL` cloud masking is disabled,
/// remote/local `SCL` assets are skipped to avoid unnecessary HTTP Range opens
/// during zonal statistics scans.
///
/// Callers should drop the returned [`ScalarEvalSpec`] immediately after
/// scanning the epoch so per-epoch [`RemotePrefetcher`] handles are
/// released promptly.
#[expect(
    clippy::too_many_arguments,
    reason = "explicit timeline epoch parameters keep off-UI-thread opening stateless and decoupled from TimelineLayerData"
)]
pub(crate) fn open_timeline_epoch_for_eval(
    eval_ctx: &EvalRuntimeCtx,
    epoch: &AnalyticsEpochPlan,
    band_math_style: Option<&BandMathStyleSpec>,
    band_math_formula_label: Option<&str>,
    preferred_band_index: Option<u16>,
    single_nodata_override: veldmap_core::tile::NodataOverride,
    open_optional_scl: bool,
    cancel: &CancelToken,
) -> Result<ScalarEvalSpec, String> {
    if let Some(ready) = &epoch.ready {
        return Ok(ready.clone());
    }
    if cancel.is_cancelled() {
        return Err("cancelled".to_owned());
    }
    let rt = &eval_ctx.runtime;
    match &epoch.source {
        TimelineEpochSourceSpec::LocalSingle { path, crs_override } => {
            let (source, frame) = open_local_raster(
                path,
                &rt.fingerprint_cache,
                &rt.budget,
                false,
                crs_override.as_ref(),
                cancel,
            )
            .map_err(|e| e.message)?;
            build_single_epoch_eval_spec(
                &epoch.label,
                source,
                frame,
                None,
                None,
                preferred_band_index,
                single_nodata_override,
            )
        }
        TimelineEpochSourceSpec::RemoteSingle { remote, is_scl } => {
            let (range, source, frame) = open_remote_cog_blocking(
                rt,
                eval_ctx.workspace_epoch,
                &eval_ctx.flight_cache,
                remote,
                *is_scl,
                cancel,
            )?;
            build_single_epoch_eval_spec(
                &epoch.label,
                source,
                frame,
                Some(range),
                Some(remote.clone()),
                preferred_band_index,
                single_nodata_override,
            )
        }
        TimelineEpochSourceSpec::BandMath { bands, scl } => {
            let style = band_math_style.ok_or_else(|| {
                "Timeline Band Math epoch is missing BandMathStyleSpec".to_owned()
            })?;
            if !style.formula.is_scalar() {
                return Err("RGB composite timeline does not produce scalar values".to_owned());
            }
            let mut opened_bands = Vec::with_capacity(bands.len());
            for spec in bands {
                opened_bands.push(open_band_asset_for_eval(
                    rt,
                    eval_ctx.workspace_epoch,
                    &eval_ctx.flight_cache,
                    spec,
                    false,
                    cancel,
                )?);
            }
            if opened_bands.len() < 2 {
                return Err("Band Math epoch requires at least 2 bands".to_owned());
            }
            let opened_scl = match scl {
                Some(spec) if style.scl_mask_enabled => Some(
                    open_band_asset_for_eval(
                        rt,
                        eval_ctx.workspace_epoch,
                        &eval_ctx.flight_cache,
                        spec,
                        true,
                        cancel,
                    )
                    .map_err(|err| {
                        if cancel.is_cancelled() {
                            "cancelled".to_owned()
                        } else {
                            format!("SCL cloud mask failed to open: {err}")
                        }
                    })?,
                ),
                Some(spec) if open_optional_scl => match open_band_asset_for_eval(
                    rt,
                    eval_ctx.workspace_epoch,
                    &eval_ctx.flight_cache,
                    spec,
                    true,
                    cancel,
                ) {
                    Ok(input) => Some(input),
                    Err(err) => {
                        if cancel.is_cancelled() {
                            return Err("cancelled".to_owned());
                        }
                        tracing::warn!(
                            epoch = %epoch.date_label,
                            error = %err,
                            "Analytics continuing without disabled optional SCL asset for epoch"
                        );
                        None
                    }
                },
                Some(_) | None => None,
            };
            let formula_label = band_math_formula_label
                .map(str::to_owned)
                .unwrap_or_else(|| style.formula.short_label().to_owned());
            Ok(ScalarEvalSpec::BandMath {
                formula: style.formula,
                formula_label,
                bands: opened_bands,
                scl: opened_scl,
                scl_mask: SclMaskConfig {
                    enabled: style.scl_mask_enabled,
                    mask_bits: style.scl_mask_bits,
                },
            })
        }
    }
}

fn build_single_epoch_eval_spec(
    label: &str,
    source: Arc<dyn RasterSource>,
    frame: Frame,
    prefetcher: Option<RemotePrefetcher>,
    refresh_remote: Option<RemoteCogSourceSpec>,
    preferred_band_index: Option<u16>,
    nodata_override: veldmap_core::tile::NodataOverride,
) -> Result<ScalarEvalSpec, String> {
    let desc = source.description();
    let target_band = preferred_band_index
        .map(BandKey::Index)
        .filter(|&k| desc.band_info(k).is_some())
        .or_else(|| {
            desc.bands
                .iter()
                .find_map(|b| matches!(b.band_key, BandKey::Index(_)).then_some(b.band_key))
        })
        .ok_or_else(|| {
            format!("'{label}' has no quantitative GeoTIFF/COG bands for analytical evaluation")
        })?;
    let band_info = desc.band_info(target_band);
    let band_label = band_info
        .and_then(|info| info.name.clone())
        .unwrap_or_else(|| "Band 1".to_owned());
    let units = resolve_eval_band_units(desc, target_band, false);
    let vertical_to_metres = super::asset::resolve_vertical_to_metres(desc, target_band);
    let nodata_override = nodata_override.sanitized();
    let spec = veldmap_raster::stream_spec_for_band(target_band, PixelFormat::R32Float)
        .with_nodata_override(nodata_override);
    Ok(ScalarEvalSpec::Single {
        input: BandInputSpec {
            source,
            frame: Arc::new(frame),
            spec,
            nodata_override,
            prefetcher,
            nodata_class_lt_32: None,
            units,
            vertical_to_metres,
            refresh_remote,
        },
        band_label,
    })
}

fn open_band_asset_for_eval(
    rt: &OverlayRuntime,
    workspace_epoch: u64,
    flight_cache: &StacItemFlightCache,
    spec: &BandMathAssetOpenSpec,
    is_scl: bool,
    cancel: &CancelToken,
) -> Result<BandInputSpec, String> {
    let (source, frame, prefetcher, band_index, refresh_remote) = match spec {
        BandMathAssetOpenSpec::Local {
            label,
            path,
            crs_override,
            band_index,
        } => {
            let (source, frame) = open_local_raster(
                path,
                &rt.fingerprint_cache,
                &rt.budget,
                false,
                crs_override.as_ref(),
                cancel,
            )
            .map_err(|e| format!("{label}: {}", e.message))?;
            (source, frame, None, *band_index, None)
        }
        BandMathAssetOpenSpec::Remote {
            label,
            remote,
            band_index,
        } => {
            let (prefetcher, source, frame) =
                open_remote_cog_blocking(rt, workspace_epoch, flight_cache, remote, is_scl, cancel)
                    .map_err(|e| format!("{label}: {e}"))?;
            (
                source,
                frame,
                Some(prefetcher),
                *band_index,
                Some(remote.clone()),
            )
        }
    };

    let band = BandKey::Index(band_index);
    let desc = source.description();
    let format = if is_scl {
        desc.band_info(band)
            .and_then(|b| b.sample_type.categorical_pixel_format())
            .unwrap_or(PixelFormat::R8Uint)
    } else {
        PixelFormat::R32Float
    };
    let nodata_class_lt_32 = is_scl
        .then(|| scl_maskable_nodata_class_for_source(&*source, band))
        .flatten();
    let units = resolve_eval_band_units(desc, band, is_scl);
    let vertical_to_metres = super::asset::resolve_vertical_to_metres(desc, band);
    let stream_spec = veldmap_raster::stream_spec_for_band(band, format);

    Ok(BandInputSpec {
        source,
        frame: Arc::new(frame),
        spec: stream_spec,
        nodata_override: veldmap_core::tile::NodataOverride::Source,
        prefetcher,
        nodata_class_lt_32,
        units,
        vertical_to_metres,
        refresh_remote,
    })
}

/// Open a single unopened `1°×1°` `DemMosaic` geocell URL off the UI thread
/// (shared by analytics, GeoTIFF export, and on-click Click-to-Inspect),
/// releasing its initial HTTP head pin immediately and returning `Ok(None)`
/// when the server responds with HTTP `404 Not Found` (absent / ocean geocell).
pub(in crate::layers) fn open_dem_mosaic_geocell_url(
    rt: &OverlayRuntime,
    url: &str,
    cancel: &CancelToken,
) -> Result<Option<BandInputSpec>, String> {
    if cancel.is_cancelled() {
        return Err("cancelled".to_owned());
    }
    let net = rt.online_net()?;
    let prefetcher = match RemotePrefetcher::open_http_range_blocking(&net, url, Vec::new(), cancel)
    {
        Ok(src) => src,
        Err(err) if err.is_cancelled() || cancel.is_cancelled() => {
            return Err("cancelled".to_owned());
        }
        Err(RangeOpenError::HttpStatus { code: 404, .. }) => return Ok(None),
        Err(err) => return Err(err.to_string()),
    };
    if cancel.is_cancelled() {
        return Err("cancelled".to_owned());
    }
    let external_bands = [ExternalBandMeta {
        scale: None,
        offset: None,
        nodata: None,
        unit: Some("m".to_owned()),
    }];
    let (source, frame) = open_remote_cog_source(&prefetcher, &external_bands, &rt.budget, cancel)
        .map_err(|e| {
            if cancel.is_cancelled() {
                "cancelled".to_owned()
            } else {
                e.message
            }
        })?;

    let band = BandKey::Index(0);
    let desc = source.description();
    let units = resolve_eval_band_units(desc, band, false).or_else(|| Some("m".to_owned()));
    let vertical_to_metres = super::asset::resolve_vertical_to_metres(desc, band);
    let stream_spec = veldmap_raster::stream_spec_for_band(band, PixelFormat::R32Float);

    Ok(Some(BandInputSpec {
        source,
        frame: Arc::new(frame),
        spec: stream_spec,
        nodata_override: veldmap_core::tile::NodataOverride::Source,
        prefetcher: Some(prefetcher),
        nodata_class_lt_32: None,
        units,
        vertical_to_metres,
        refresh_remote: None,
    }))
}

/// Open a single unopened `1°×1°` `DemMosaic` geocell off the UI thread for
/// analytics or single-geocell Float32 GeoTIFF export, releasing its initial
/// HTTP head pin immediately and returning `Ok(None)` when the server responds
/// with HTTP `404 Not Found` (absent / ocean geocell).
pub(crate) fn open_dem_mosaic_geocell_for_eval(
    eval_ctx: &EvalRuntimeCtx,
    preset: DemMosaicPreset,
    base_url: &str,
    coord: GeocellCoord,
    cancel: &CancelToken,
) -> Result<Option<BandInputSpec>, String> {
    let url = preset.geocell_url(base_url, coord);
    open_dem_mosaic_geocell_url(&eval_ctx.runtime, &url, cancel)
}
