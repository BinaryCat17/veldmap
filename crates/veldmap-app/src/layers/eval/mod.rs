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
mod open;
mod polygon_mask;
mod snapshot;

use std::sync::Arc;

use veldmap_core::geo::Frame;
use veldmap_core::tile::{BandKey, NodataOverride, PixelFormat, TileStreamSpec};
use veldmap_raster::{ChunkCachePolicy, DecodeContext, PixelRect, RasterSource};

use crate::band_math::BandMathFormula;

use super::asset::RasterAsset;
use super::band_math::{BandMathLayerData, BandMathStyle, is_scl_class_masked};
use super::prefetch::RemotePrefetcher;
use super::scene_content::SceneContent;
use super::timeline::TimelineEpochSourceSpec;
use super::{BandMathAssetOpenSpec, RemoteCogSourceSpec};

pub(crate) use batch::{
    BandWindowReader, MAX_REF_BATCH_DECODED_BYTES, map_ref_pixel_to_band,
    map_ref_rect_to_band_rect, partition_ref_batches, safe_remote_batch_cap_bytes,
};
pub(in crate::layers) use batch::{EvalRemoteError, RemoteRetryFailure, with_remote_retry};
pub(crate) use open::{
    open_dem_mosaic_geocell_for_eval, open_timeline_epoch_for_eval,
    refresh_and_reopen_remote_band_ctx,
};
pub(in crate::layers) use open::{open_dem_mosaic_geocell_url, refresh_remote_cog_blocking};
pub(crate) use polygon_mask::{ProjectedPolygonMask, collection_geocells};
pub(crate) use snapshot::{
    AnalyticsEpochPlan, AnalyticsTargetKind, CatalogMosaicEvalScene, CatalogMosaicEvalTarget,
    DemMosaicTarget, EvalLayerTarget, EvalRuntimeCtx, GeoTiffExportKind,
};
pub(in crate::layers) use snapshot::{
    snapshot_layer_for_analytics, snapshot_layer_for_geotiff_export,
};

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
/// `RasterSource` + `BandKey` (matching [`super::band_math::scl_cpu_maskable_nodata_class`]).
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

    /// Update all bands (`0..`) and active `SCL` readers for `ref_rects`.
    pub(crate) fn update_for_rects(
        &mut self,
        eval_ctx: &EvalRuntimeCtx,
        ref_rects: &[PixelRect],
        cache_policy: ChunkCachePolicy,
        ctx: &DecodeContext<'_>,
    ) -> Result<(), String> {
        for i in 0..self.bands.len() {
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
        &mut self,
        pixel: (u32, u32),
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
            let val = if self.band_is_identity[i] {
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
    pub(crate) spec: TileStreamSpec,
    /// Decode-time user NoData override applied when reading this band.
    pub(crate) nodata_override: NodataOverride,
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

    /// Construct a [`BandInputSpec`] directly from an opened [`RasterSource`]
    /// and [`Frame`], resolving stream spec, `SCL` `< 32` nodata class, units,
    /// and vertical metre scaling uniformly across asset snapshots and
    /// off-UI-thread openers.
    #[expect(
        clippy::too_many_arguments,
        reason = "canonical BandInputSpec constructor shared across asset snapshots and off-UI-thread openers"
    )]
    fn from_source(
        source: Arc<dyn RasterSource>,
        frame: Arc<Frame>,
        band: BandKey,
        format: PixelFormat,
        is_scl: bool,
        nodata_override: NodataOverride,
        prefetcher: Option<RemotePrefetcher>,
        refresh_remote: Option<RemoteCogSourceSpec>,
    ) -> Self {
        let nodata_override = if is_scl {
            NodataOverride::Source
        } else {
            nodata_override.sanitized()
        };
        let spec = veldmap_raster::stream_spec_for_band(band, format)
            .with_nodata_override(nodata_override);
        let desc = source.description();
        let nodata_class_lt_32 = is_scl
            .then(|| scl_maskable_nodata_class_for_source(&*source, band))
            .flatten();
        let units = resolve_eval_band_units(desc, band, is_scl);
        let vertical_to_metres = super::asset::resolve_vertical_to_metres(desc, band);
        Self {
            source,
            frame,
            spec,
            nodata_override,
            prefetcher,
            nodata_class_lt_32,
            units,
            vertical_to_metres,
            refresh_remote,
        }
    }

    fn from_asset(
        asset: &RasterAsset,
        band: BandKey,
        format: PixelFormat,
        is_scl: bool,
        refresh_remote: Option<RemoteCogSourceSpec>,
    ) -> Self {
        let refresh_remote =
            refresh_remote.or_else(|| asset.remote_meta().and_then(|m| m.to_refresh_remote_spec()));
        Self::from_source(
            Arc::clone(asset.source()),
            Arc::clone(asset.geo().frame()),
            band,
            format,
            is_scl,
            asset.nodata_override(),
            asset.remote_prefetcher().cloned(),
            refresh_remote,
        )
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
    /// Uses the currently active `BandKey::Index(b)` or `BandKey::Named(h)` as
    /// `R32Float`, or falls back to the first quantitative band when the layer
    /// is on `Display` (`Rgba8UnormSrgb`). Rejects display-only PNG/JPEG images
    /// that have no quantitative numeric bands.
    fn from_single_asset(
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

    fn from_band_set(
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

    fn from_band_math(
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

    fn from_timeline_content(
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
