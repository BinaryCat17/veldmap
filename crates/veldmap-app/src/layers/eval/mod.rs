//! Canonical shared CPU raster, Band Math (`BandExpr`), data-driven
//! `QaMaskSchema` masking, batched chunk-window reading, polygon-mask
//! rasterization, and multi-temporal evaluation seam (`veldmap-app::layers::eval`).
//!
//! Shared across [`super::cursor::CursorProber`], `crate::analytics` (Slice
//! 5B-2b multi-polygon AOI zonal statistics & 1D time-series), Click-to-Inspect,
//! and Float32 GeoTIFF export (Slice 5B-2c) so `BandExpr` math, `DiffSign`,
//! `QaMaskSchema` masking, finest-GSD canonical reference grids, `DemMosaic`
//! operands (e.g. `CHM = DSM - COP-DEM`), batched prefetch safety, polygon
//! masks, and off-UI-thread `Timeline` epoch streaming never diverge or couple
//! `export` to `analytics`.

mod batch;
mod open;
mod polygon_mask;
mod snapshot;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use veldmap_core::domain::QaMaskSchema;
use veldmap_core::expr::{CompiledBandExpr, DiffSign};
use veldmap_core::geo::Frame;
use veldmap_core::tile::{BandKey, NodataOverride, PixelFormat, TileStreamSpec};
use veldmap_raster::{ChunkCachePolicy, DecodeContext, PixelRect, RasterSource};

use super::asset::RasterAsset;
use super::band_math::{BandMathLayerData, BandMathOperand, BandMathStyle};
use super::dem_mosaic::GeocellCoord;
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
    open_catalog_item_for_eval, open_dem_mosaic_geocell_for_eval, open_timeline_epoch_for_eval,
    refresh_and_reopen_remote_band_ctx,
};
pub(in crate::layers) use open::{open_dem_mosaic_geocell_url, refresh_remote_cog_blocking};
pub(crate) use polygon_mask::{ProjectedPolygonMask, table_geocells};
pub(crate) use snapshot::{
    AnalyticsEpochPlan, AnalyticsTargetKind, CatalogMosaicEvalScene, CatalogMosaicEvalTarget,
    CatalogMosaicSeriesPlan, DemMosaicTarget, EvalLayerTarget, EvalRuntimeCtx, GeoTiffExportKind,
};
pub(in crate::layers) use snapshot::{
    snapshot_dem_mosaic_target, snapshot_layer_for_analytics, snapshot_layer_for_geotiff_export,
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

/// Extract a maskable QA nodata value directly from an opened `RasterSource` +
/// `BandKey` when the schema+mask covers that nodata code (e.g. Sentinel-2
/// `SCL` `GDAL_NODATA = 0` or Landsat C2 `QA_PIXEL` Fill `GDAL_NODATA = 1`).
pub(crate) fn qa_maskable_nodata_for_source(
    source: &dyn RasterSource,
    band: BandKey,
    schema: &QaMaskSchema,
    mask_bits: u32,
) -> Option<u32> {
    let nd = super::asset::categorical_nodata_for_source(source, band)?;
    schema.covers_nodata(nd, mask_bits).then_some(nd)
}

/// Snapshot of `BandMath` data-driven QA cloud/fill mask settings shared across
/// CPU cursor probing, off-UI-thread analytics, and Float32 GeoTIFF export.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct QaMaskConfig {
    pub(crate) schema: QaMaskSchema,
    pub(crate) enabled: bool,
    pub(crate) mask_bits: u32,
}

impl QaMaskConfig {
    pub(crate) fn disabled() -> Self {
        Self {
            schema: QaMaskSchema::sentinel2_scl(),
            enabled: false,
            mask_bits: 0,
        }
    }

    pub(super) fn from_style(style: &BandMathStyle) -> Self {
        Self {
            schema: style.qa_schema().clone(),
            enabled: style.qa_mask_enabled(),
            mask_bits: style.qa_mask_bits(),
        }
    }

    #[inline]
    pub(crate) fn is_masked(&self, qa_value: u32) -> bool {
        self.enabled && self.schema.is_value_masked(qa_value, self.mask_bits)
    }

    /// Return `Some(mask_bits)` when masking is active, or `None` when disabled.
    pub(crate) const fn active_bits(&self) -> Option<u32> {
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
    QaMasked(Option<u32>),
    Nodata,
    Unavailable,
}

/// Canonical `CompiledBandExpr` + `QaMaskSchema` evaluation over per-band
/// physical samples.
///
/// Precedence matches GPU shaders and `CursorProber`:
/// 1. QA mask (`qa_mask.is_masked(val)`) → [`EvalPixelOutcome::QaMasked`];
/// 2. Any unavailable input band or unavailable active QA → [`EvalPixelOutcome::Unavailable`];
/// 3. Expression evaluation (`None` = single-band passthrough; `Some(compiled)` =
///    `CompiledBandExpr::eval_f64`) → [`EvalPixelOutcome::Value`] or [`EvalPixelOutcome::Nodata`].
#[inline]
pub(crate) fn eval_scalar_from_samples(
    expr: Option<&CompiledBandExpr>,
    band_values: &[Option<f64>],
    has_unavailable_band: bool,
    qa_value: Option<u32>,
    qa_unavailable: bool,
    qa_mask: &QaMaskConfig,
) -> EvalPixelOutcome {
    if qa_mask.enabled {
        if let Some(v) = qa_value
            && qa_mask.is_masked(v)
        {
            return EvalPixelOutcome::QaMasked(Some(v));
        }
        if qa_unavailable {
            return EvalPixelOutcome::Unavailable;
        }
    }
    if has_unavailable_band {
        return EvalPixelOutcome::Unavailable;
    }
    let computed = match expr {
        None => band_values
            .first()
            .copied()
            .flatten()
            .filter(|v| v.is_finite()),
        Some(compiled) => {
            let n = compiled.required_bands();
            if band_values.len() < n {
                None
            } else {
                let mut vals = [f64::NAN; 4];
                for (i, slot) in vals.iter_mut().enumerate().take(n) {
                    if let Some(v) = band_values[i]
                        && v.is_finite()
                    {
                        *slot = v;
                    }
                }
                let v = compiled.eval_f64(&vals);
                v.is_finite().then_some(v)
            }
        }
    };
    match computed {
        Some(v) => EvalPixelOutcome::Value(v),
        None => EvalPixelOutcome::Nodata,
    }
}

/// Canonical dual-epoch scalar delta evaluation honoring [`DiffSign`]
/// (`PostMinusPre`: `B - A`, `PreMinusPost`: `A - B` e.g. `dNBR`), preserving
/// independent QA masking and `0.0` deltas.
#[inline]
pub(crate) fn eval_temporal_delta(
    sample_a: EvalPixelOutcome,
    sample_b: EvalPixelOutcome,
    diff_sign: DiffSign,
) -> EvalPixelOutcome {
    match (sample_a, sample_b) {
        (EvalPixelOutcome::QaMasked(c), _) | (_, EvalPixelOutcome::QaMasked(c)) => {
            EvalPixelOutcome::QaMasked(c)
        }
        (EvalPixelOutcome::Unavailable, _) | (_, EvalPixelOutcome::Unavailable) => {
            EvalPixelOutcome::Unavailable
        }
        (EvalPixelOutcome::Value(a), EvalPixelOutcome::Value(b)) => {
            let d = diff_sign.apply(a, b);
            if d.is_finite() {
                EvalPixelOutcome::Value(d)
            } else {
                EvalPixelOutcome::Nodata
            }
        }
        _ => EvalPixelOutcome::Nodata,
    }
}

/// One prepared band evaluator slot inside [`PreparedScalarEvaluator`]: either
/// a single raster band or a live virtual `DemMosaic` operand (e.g. `COP-DEM
/// GLO-30` in `CHM = Local DSM - COP-DEM`).
enum PreparedBandSlot {
    Single {
        band: Box<BandInputSpec>,
        affine: Option<[f64; 6]>,
        is_identity: bool,
        refreshed: bool,
        reader: BandWindowReader,
    },
    DemMosaic {
        target: DemMosaicTarget,
        value_scale: f64,
        /// Per-geocell `(BandInputSpec, BandWindowReader, refreshed)` cache
        /// opened lazily for the current batch's covering geocells.
        geocell_readers: HashMap<GeocellCoord, (BandInputSpec, BandWindowReader, bool)>,
        absent_geocells: HashSet<GeocellCoord>,
    },
}

fn geocells_covering_rects(
    out_frame: &Frame,
    out_w: u32,
    out_h: u32,
    rects: &[PixelRect],
) -> Vec<GeocellCoord> {
    if out_w == 0 || out_h == 0 || rects.is_empty() {
        return Vec::new();
    }
    let mut min_lat = f64::INFINITY;
    let mut max_lat = f64::NEG_INFINITY;
    let mut min_lon = f64::INFINITY;
    let mut max_lon = f64::NEG_INFINITY;
    for r in rects {
        if r.is_empty() {
            continue;
        }
        let xs = [
            f64::from(r.x0),
            0.5 * (f64::from(r.x0) + f64::from(r.x1())),
            f64::from(r.x1()),
        ];
        let ys = [
            f64::from(r.y0),
            0.5 * (f64::from(r.y0) + f64::from(r.y1())),
            f64::from(r.y1()),
        ];
        for &y in &ys {
            for &x in &xs {
                let (lat, lon) = out_frame.geodetic(x / f64::from(out_w), y / f64::from(out_h));
                if lat.is_finite() && lon.is_finite() {
                    min_lat = min_lat.min(lat);
                    max_lat = max_lat.max(lat);
                    min_lon = min_lon.min(lon);
                    max_lon = max_lon.max(lon);
                }
            }
        }
    }
    if !min_lat.is_finite() {
        return Vec::new();
    }
    let lat0 = (min_lat.floor() as i16).clamp(-90, 89);
    let lat1 = (max_lat.floor() as i16).clamp(-90, 89);
    let lon0 = (min_lon.floor() as i16).clamp(-180, 179);
    let lon1 = (max_lon.floor() as i16).clamp(-180, 179);
    let mut out = Vec::new();
    for lat_deg in lat0..=lat1 {
        for lon_deg in lon0..=lon1 {
            out.push(GeocellCoord { lat_deg, lon_deg });
        }
    }
    out
}

/// Prepared evaluation state for one [`ScalarEvalSpec`] relative to a
/// canonical output grid `(out_frame, out_w, out_h)`, backed by per-band
/// [`BandWindowReader`]s so sequential strip exports and zonal scans reuse
/// decoded tile chunks without re-decoding or bloating `SharedChunkCache`.
pub(crate) struct PreparedScalarEvaluator {
    out_frame: Arc<Frame>,
    out_w: u32,
    out_h: u32,
    expr: Option<CompiledBandExpr>,
    slots: Vec<PreparedBandSlot>,
    qa: Option<BandInputSpec>,
    qa_affine: Option<[f64; 6]>,
    qa_mask: QaMaskConfig,
    qa_refreshed: bool,
    qa_reader: BandWindowReader,
}

impl PreparedScalarEvaluator {
    pub(crate) fn new(
        spec: ScalarEvalSpec,
        out_frame: Arc<Frame>,
        out_w: u32,
        out_h: u32,
        use_spec_canonical_grid: bool,
    ) -> Self {
        let canonical_idx = if use_spec_canonical_grid {
            spec.canonical_band_idx()
        } else {
            usize::MAX
        };
        let (expr, inputs, qa, qa_mask) = match spec {
            ScalarEvalSpec::Single { input, .. } => (
                None,
                vec![EvalBandInput::Single(Box::new(input))],
                None,
                QaMaskConfig::disabled(),
            ),
            ScalarEvalSpec::BandMath {
                expr,
                bands,
                qa,
                qa_mask,
                ..
            } => (Some(*expr), bands, qa.map(|b| *b), qa_mask),
        };
        let slots: Vec<PreparedBandSlot> = inputs
            .into_iter()
            .enumerate()
            .map(|(i, input)| match input {
                EvalBandInput::Single(b) => {
                    let is_identity = (i == canonical_idx)
                        || (b.width() == out_w
                            && b.height() == out_h
                            && b.frame.as_ref() == out_frame.as_ref());
                    let affine = if is_identity {
                        None
                    } else {
                        out_frame.pixel_affine_to(out_w, out_h, &b.frame, b.width(), b.height())
                    };
                    PreparedBandSlot::Single {
                        band: b,
                        affine,
                        is_identity,
                        refreshed: false,
                        reader: BandWindowReader::new(),
                    }
                }
                EvalBandInput::DemMosaic {
                    target,
                    value_scale,
                } => {
                    let absent_geocells = target.negative_ocean.clone();
                    PreparedBandSlot::DemMosaic {
                        target,
                        value_scale,
                        geocell_readers: HashMap::new(),
                        absent_geocells,
                    }
                }
            })
            .collect();
        let qa_affine = qa
            .as_ref()
            .filter(|_| qa_mask.enabled)
            .and_then(|s| out_frame.pixel_affine_to(out_w, out_h, &s.frame, s.width(), s.height()));
        Self {
            out_frame,
            out_w,
            out_h,
            expr,
            slots,
            qa,
            qa_affine,
            qa_mask,
            qa_refreshed: false,
            qa_reader: BandWindowReader::new(),
        }
    }

    /// Maximum pixel-area density ratio of any non-identity secondary band
    /// relative to the canonical reference grid (`>= 1.0`).
    pub(crate) fn max_secondary_area_ratio(&self) -> f64 {
        let mut max_ratio = 1.0_f64;
        for slot in &self.slots {
            if let PreparedBandSlot::Single {
                band,
                affine,
                is_identity,
                ..
            } = slot
                && !*is_identity
            {
                let ratio = affine
                    .map(|m| (m[0] * m[4] - m[1] * m[3]).abs())
                    .filter(|r| r.is_finite() && *r > 0.0)
                    .unwrap_or_else(|| {
                        let ref_px = f64::from(self.out_w.max(1)) * f64::from(self.out_h.max(1));
                        let dst_px =
                            f64::from(band.width().max(1)) * f64::from(band.height().max(1));
                        dst_px / ref_px
                    });
                max_ratio = max_ratio.max(ratio);
            }
        }
        max_ratio
    }

    /// Update all bands (`0..`) and active QA mask readers for `ref_rects`.
    pub(crate) fn update_for_rects(
        &mut self,
        eval_ctx: &EvalRuntimeCtx,
        ref_rects: &[PixelRect],
        cache_policy: ChunkCachePolicy,
        ctx: &DecodeContext<'_>,
    ) -> Result<(), String> {
        for slot in &mut self.slots {
            match slot {
                PreparedBandSlot::Single {
                    band,
                    affine,
                    is_identity,
                    refreshed,
                    reader,
                } => {
                    if *is_identity {
                        reader.update_for_rects(
                            eval_ctx,
                            band,
                            ref_rects,
                            cache_policy,
                            refreshed,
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
                                    *affine,
                                )
                            })
                            .collect();
                        reader.update_for_rects(
                            eval_ctx,
                            band,
                            &mapped,
                            cache_policy,
                            refreshed,
                            ctx,
                        )?;
                    }
                }
                PreparedBandSlot::DemMosaic {
                    target,
                    geocell_readers,
                    absent_geocells,
                    ..
                } => {
                    let needed_coords =
                        geocells_covering_rects(&self.out_frame, self.out_w, self.out_h, ref_rects);
                    for coord in needed_coords {
                        if absent_geocells.contains(&coord) {
                            continue;
                        }
                        if let std::collections::hash_map::Entry::Vacant(e) =
                            geocell_readers.entry(coord)
                        {
                            let opened = if let Some(existing) = target.open_geocells.get(&coord) {
                                Some(existing.clone())
                            } else {
                                open_dem_mosaic_geocell_for_eval(
                                    eval_ctx,
                                    target.preset,
                                    &target.base_url,
                                    coord,
                                    ctx.cancel,
                                )?
                            };
                            match opened {
                                Some(spec) => {
                                    e.insert((spec, BandWindowReader::new(), false));
                                }
                                None => {
                                    absent_geocells.insert(coord);
                                    continue;
                                }
                            }
                        }
                        if let Some((spec, reader, refreshed)) = geocell_readers.get_mut(&coord) {
                            let mapped: Vec<PixelRect> = ref_rects
                                .iter()
                                .filter_map(|&r| {
                                    map_ref_rect_to_band_rect(
                                        r,
                                        &self.out_frame,
                                        self.out_w,
                                        self.out_h,
                                        spec,
                                        None,
                                    )
                                })
                                .collect();
                            reader.update_for_rects(
                                eval_ctx,
                                spec,
                                &mapped,
                                cache_policy,
                                refreshed,
                                ctx,
                            )?;
                        }
                    }
                }
            }
        }

        if self.qa_mask.enabled
            && let Some(qa_band) = self.qa.as_mut()
        {
            let mapped: Vec<PixelRect> = ref_rects
                .iter()
                .filter_map(|&r| {
                    map_ref_rect_to_band_rect(
                        r,
                        &self.out_frame,
                        self.out_w,
                        self.out_h,
                        qa_band,
                        self.qa_affine,
                    )
                })
                .collect();
            self.qa_reader.update_for_rects(
                eval_ctx,
                qa_band,
                &mapped,
                cache_policy,
                &mut self.qa_refreshed,
                ctx,
            )?;
        } else {
            self.qa_reader.clear();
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
        let qa_value = if self.qa_mask.enabled
            && let Some(qa_band) = self.qa.as_ref()
        {
            map_ref_pixel_to_band(
                px,
                py,
                &self.out_frame,
                self.out_w,
                self.out_h,
                qa_band,
                self.qa_affine,
            )
            .and_then(|(sx, sy)| {
                self.qa_reader
                    .sample_qa_value(sx, sy, qa_band.qa_maskable_nodata)
            })
        } else {
            None
        };
        scratch.clear();
        for slot in &mut self.slots {
            let val = match slot {
                PreparedBandSlot::Single {
                    band,
                    affine,
                    is_identity,
                    reader,
                    ..
                } => {
                    let raw = if *is_identity {
                        reader.sample_f64(px, py)
                    } else {
                        map_ref_pixel_to_band(
                            px,
                            py,
                            &self.out_frame,
                            self.out_w,
                            self.out_h,
                            band,
                            *affine,
                        )
                        .and_then(|(bx, by)| reader.sample_f64(bx, by))
                    };
                    raw.map(|v| v * band.value_scale)
                }
                PreparedBandSlot::DemMosaic {
                    value_scale,
                    geocell_readers,
                    ..
                } => {
                    let fx = (f64::from(px) + 0.5) / f64::from(self.out_w.max(1));
                    let fy = (f64::from(py) + 0.5) / f64::from(self.out_h.max(1));
                    let (lat, lon) = self.out_frame.geodetic(fx, fy);
                    GeocellCoord::from_lat_lon(lat, lon).and_then(|coord| {
                        let (spec, reader, _) = geocell_readers.get_mut(&coord)?;
                        let (gx, gy) = spec.pixel_at(lat, lon)?;
                        reader
                            .sample_f64(gx, gy)
                            .map(|v| v * spec.vertical_to_metres * *value_scale)
                    })
                }
            };
            scratch.push(val);
        }
        eval_scalar_from_samples(
            self.expr.as_ref(),
            scratch,
            false,
            qa_value,
            false,
            &self.qa_mask,
        )
    }
}

/// Owned, `Send + Sync + 'static` descriptor for one analytical raster band
/// (or QA mask) usable off the UI thread without holding `&LayerStack`.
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
    /// Maskable QA nodata code when this band is a QA mask and its declared
    /// `GDAL_NODATA` is covered by the active [`QaMaskSchema`] + `mask_bits`.
    pub(crate) qa_maskable_nodata: Option<u32>,
    pub(crate) units: Option<String>,
    /// Metres-per-vertical-unit scale factor for quantitative slope gradients
    /// (resolved from GeoTIFF `4099`/`4096`, `GDAL_METADATA UNITTYPE`, or STAC
    /// `raster:bands[].unit`, defaulting to `1.0`).
    pub(crate) vertical_to_metres: f64,
    /// Optional multiplier applied during `BandMath` evaluation (e.g. feet→m
    /// normalization for `CHM = DSM - DEM`; `1.0` otherwise).
    pub(crate) value_scale: f64,
    /// Optional remote reopen/refresh descriptor so mid-scan `401`/`403` errors
    /// on already-open remote assets can perform a 1-retry STAC URL refresh.
    pub(crate) refresh_remote: Option<RemoteCogSourceSpec>,
}

/// Resolve physical units for `band` on `desc`, applying canonical vertical
/// unit precedence (explicit `4099` > `band.units` > inferred `4096`) strictly
/// for single-band non-QA rasters so multi-band orthophotos in compound CRSs
/// never tag reflectance as metres.
fn resolve_eval_band_units(
    desc: &veldmap_raster::RasterDescription,
    band: BandKey,
    is_qa: bool,
) -> Option<String> {
    if !is_qa && desc.data_bands().count() == 1 {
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

    pub(crate) fn pixel_area_m2(&self) -> f64 {
        let Some((dx, dy)) = self.frame.pixel_size_m(self.width(), self.height()) else {
            return f64::INFINITY;
        };
        let area = dx * dy;
        if area.is_finite() && area > 0.0 {
            area
        } else {
            f64::INFINITY
        }
    }

    /// Construct a [`BandInputSpec`] directly from an opened [`RasterSource`]
    /// and [`Frame`], resolving stream spec, maskable QA nodata value, units,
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
        qa_mask: Option<(&QaMaskSchema, u32)>,
        nodata_override: NodataOverride,
        prefetcher: Option<RemotePrefetcher>,
        refresh_remote: Option<RemoteCogSourceSpec>,
    ) -> Self {
        let is_qa = qa_mask.is_some();
        let nodata_override = if is_qa {
            NodataOverride::Source
        } else {
            nodata_override.sanitized()
        };
        let spec = veldmap_raster::stream_spec_for_band(band, format)
            .with_nodata_override(nodata_override);
        let desc = source.description();
        let qa_maskable_nodata = qa_mask
            .and_then(|(schema, bits)| qa_maskable_nodata_for_source(&*source, band, schema, bits));
        let units = resolve_eval_band_units(desc, band, is_qa);
        let vertical_to_metres = super::asset::resolve_vertical_to_metres(desc, band);
        Self {
            source,
            frame,
            spec,
            nodata_override,
            prefetcher,
            qa_maskable_nodata,
            units,
            vertical_to_metres,
            value_scale: 1.0,
            refresh_remote,
        }
    }

    fn from_asset(
        asset: &RasterAsset,
        band: BandKey,
        format: PixelFormat,
        qa_mask: Option<(&QaMaskSchema, u32)>,
        refresh_remote: Option<RemoteCogSourceSpec>,
    ) -> Self {
        let refresh_remote =
            refresh_remote.or_else(|| asset.remote_meta().and_then(|m| m.to_refresh_remote_spec()));
        Self::from_source(
            Arc::clone(asset.source()),
            Arc::clone(asset.geo().frame()),
            band,
            format,
            qa_mask,
            asset.nodata_override(),
            asset.remote_prefetcher().cloned(),
            refresh_remote,
        )
    }
}

/// One input band inside [`ScalarEvalSpec::BandMath`]: either a concrete raster
/// band or a virtual `DemMosaic` elevation operand.
#[derive(Clone)]
pub(crate) enum EvalBandInput {
    Single(Box<BandInputSpec>),
    DemMosaic {
        target: DemMosaicTarget,
        value_scale: f64,
    },
}

impl EvalBandInput {
    pub(crate) fn as_single(&self) -> Option<&BandInputSpec> {
        match self {
            Self::Single(b) => Some(b),
            Self::DemMosaic { .. } => None,
        }
    }

    pub(crate) fn is_remote(&self) -> bool {
        match self {
            Self::Single(b) => b.is_remote(),
            Self::DemMosaic { .. } => true,
        }
    }
}

/// Choose the finest-GSD concrete [`EvalBandInput::Single`] index (falling back
/// to `0` if none have finite pixel area).
pub(super) fn finest_gsd_eval_band_index(bands: &[EvalBandInput]) -> usize {
    let mut best_idx = None;
    let mut best_area = f64::INFINITY;
    for (idx, band) in bands.iter().enumerate() {
        let Some(single) = band.as_single() else {
            continue;
        };
        let area = single.pixel_area_m2();
        if best_idx.is_none() || area < best_area {
            best_idx = Some(idx);
            best_area = area;
        }
    }
    best_idx.unwrap_or(0)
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
        expr: Box<CompiledBandExpr>,
        diff_sign: DiffSign,
        formula_label: String,
        output_unit: Option<String>,
        bands: Vec<EvalBandInput>,
        canonical_band_idx: usize,
        canonical_ref: Box<BandInputSpec>,
        qa: Option<Box<BandInputSpec>>,
        qa_mask: QaMaskConfig,
    },
}

impl ScalarEvalSpec {
    /// Canonical finest-GSD reference band (`bands[canonical_band_idx]` for
    /// `BandMath`, `input` for `Single`).
    pub(crate) fn reference_input(&self) -> &BandInputSpec {
        match self {
            Self::Single { input, .. } => input,
            Self::BandMath { canonical_ref, .. } => canonical_ref,
        }
    }

    pub(crate) fn canonical_band_idx(&self) -> usize {
        match self {
            Self::Single { .. } => 0,
            Self::BandMath {
                canonical_band_idx, ..
            } => *canonical_band_idx,
        }
    }

    pub(crate) fn diff_sign(&self) -> DiffSign {
        match self {
            Self::Single { .. } => DiffSign::PostMinusPre,
            Self::BandMath { diff_sign, .. } => *diff_sign,
        }
    }

    pub(crate) fn output_units(&self) -> Option<String> {
        match self {
            Self::Single { input, .. } => input.units.clone(),
            Self::BandMath { output_unit, .. } => output_unit.clone(),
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

    pub(crate) fn qa_mask_bits_if_enabled(&self) -> Option<u32> {
        match self {
            Self::Single { .. } => None,
            Self::BandMath { qa, qa_mask, .. } => qa.as_ref().and_then(|_| qa_mask.active_bits()),
        }
    }

    /// Return whether any input band (or active QA band) is backed by a remote
    /// HTTP Range COG or DEM mosaic.
    pub(crate) fn is_remote(&self) -> bool {
        match self {
            Self::Single { input, .. } => input.is_remote(),
            Self::BandMath {
                bands, qa, qa_mask, ..
            } => {
                bands.iter().any(EvalBandInput::is_remote)
                    || (qa_mask.enabled && qa.as_deref().is_some_and(BandInputSpec::is_remote))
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
                .data_bands()
                .next()
                .map(|b| b.band_key)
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
            None,
            refresh_remote,
        );
        Ok(Self::Single { input, band_label })
    }

    fn build_band_math_eval_spec(
        eval_bands: Vec<EvalBandInput>,
        qa: Option<&RasterAsset>,
        style: &BandMathStyle,
        qa_remote: Option<RemoteCogSourceSpec>,
        output_unit_override: Option<Option<String>>,
    ) -> Result<Self, String> {
        let Some(expr) = style.compiled_expr() else {
            return Err(format!(
                "'{}' is an RGB composite; switch to a scalar formula or recipe for quantitative statistics",
                style.recipe_label()
            ));
        };
        let required = expr.required_bands();
        if eval_bands.len() < required {
            return Err(format!(
                "Band Math layer '{}' requires at least {required} bands for scalar evaluation",
                style.recipe_label()
            ));
        }
        let canonical_band_idx = finest_gsd_eval_band_index(&eval_bands);
        let canonical_ref = eval_bands
            .get(canonical_band_idx)
            .and_then(EvalBandInput::as_single)
            .or_else(|| eval_bands.iter().find_map(EvalBandInput::as_single))
            .cloned()
            .ok_or_else(|| {
                "Band Math layer must include at least one concrete raster band for canonical grid export/analytics"
                    .to_owned()
            })?;
        let qa_mask = QaMaskConfig::from_style(style);
        let qa_input = qa.map(|a| {
            let s = a.meta().spec;
            BandInputSpec::from_asset(
                a,
                s.band,
                s.format,
                Some((&qa_mask.schema, qa_mask.mask_bits)),
                qa_remote,
            )
        });
        let output_unit = output_unit_override
            .unwrap_or_else(|| style.resolve_output_units_str(canonical_ref.units.as_deref()));
        Ok(Self::BandMath {
            expr: Box::new(expr),
            diff_sign: style.diff_sign(),
            formula_label: style.recipe_label().to_owned(),
            output_unit,
            bands: eval_bands,
            canonical_band_idx,
            canonical_ref: Box::new(canonical_ref),
            qa: qa_input.map(Box::new),
            qa_mask,
        })
    }

    fn from_band_set(
        bands: &[RasterAsset],
        qa: Option<&RasterAsset>,
        style: &BandMathStyle,
        band_remotes: &[Option<RemoteCogSourceSpec>],
        qa_remote: Option<RemoteCogSourceSpec>,
    ) -> Result<Self, String> {
        let eval_bands: Vec<EvalBandInput> = bands
            .iter()
            .enumerate()
            .map(|(i, a)| {
                let s = a.meta().spec;
                let remote = band_remotes.get(i).and_then(Clone::clone);
                EvalBandInput::Single(Box::new(BandInputSpec::from_asset(
                    a,
                    s.band,
                    PixelFormat::R32Float,
                    None,
                    remote,
                )))
            })
            .collect();
        Self::build_band_math_eval_spec(eval_bands, qa, style, qa_remote, None)
    }

    fn from_band_math(
        bm: &BandMathLayerData,
        band_remotes: &[Option<RemoteCogSourceSpec>],
        qa_remote: Option<RemoteCogSourceSpec>,
    ) -> Result<Self, String> {
        let mut eval_bands = Vec::with_capacity(bm.bands.len());
        for (i, b) in bm.bands.iter().enumerate() {
            match &b.operand {
                BandMathOperand::Asset(asset) => {
                    let s = asset.meta().spec;
                    let remote = band_remotes.get(i).and_then(Clone::clone);
                    let mut spec = BandInputSpec::from_asset(
                        asset,
                        s.band,
                        PixelFormat::R32Float,
                        None,
                        remote,
                    );
                    spec.value_scale = b.value_scale;
                    eval_bands.push(EvalBandInput::Single(Box::new(spec)));
                }
                BandMathOperand::DemMosaic(dm) => {
                    eval_bands.push(EvalBandInput::DemMosaic {
                        target: snapshot_dem_mosaic_target(dm),
                        value_scale: b.value_scale,
                    });
                }
            }
        }
        Self::build_band_math_eval_spec(
            eval_bands,
            bm.qa.as_ref(),
            &bm.style,
            qa_remote,
            Some(bm.output_units()),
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
            SceneContent::BandSet { bands, qa } => {
                let style = band_math_style
                    .ok_or_else(|| "Timeline Band Math layer is missing its style".to_owned())?;
                let (band_remotes, qa_remote) = match source {
                    TimelineEpochSourceSpec::BandMath { bands, qa } => {
                        let br = bands
                            .iter()
                            .map(|spec| match spec {
                                BandMathAssetOpenSpec::Remote { remote, .. } => {
                                    Some(remote.clone())
                                }
                                BandMathAssetOpenSpec::Local { .. }
                                | BandMathAssetOpenSpec::DemMosaic { .. } => None,
                            })
                            .collect::<Vec<_>>();
                        let sr = qa.as_ref().and_then(|spec| match spec {
                            BandMathAssetOpenSpec::Remote { remote, .. } => Some(remote.clone()),
                            BandMathAssetOpenSpec::Local { .. }
                            | BandMathAssetOpenSpec::DemMosaic { .. } => None,
                        });
                        (br, sr)
                    }
                    _ => (Vec::new(), None),
                };
                Self::from_band_set(bands, qa.as_deref(), style, &band_remotes, qa_remote)
            }
        }
    }
}
