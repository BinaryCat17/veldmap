//! Streaming off-UI-thread Float32 GeoTIFF export engine and dedicated
//! [`GeoTiffExportController`] worker (`veldmap-geotiff-export`).
//!
//! Strictly decoupled from `crate::analytics`: reuses only canonical shared
//! evaluation, batched chunk-window decoding, and pixel-center polygon masking
//! primitives from `crate::layers::eval`, writes strips through
//! [`veldmap_raster::Float32GeoTiffWriter`] inside
//! [`veldmap_storage::write_file_atomic_durable`], and writes companion `.prj`
//! WKT sidecars via [`veldmap_storage::write_atomic_durable`] when exporting
//! non-EPSG / regional CRS (such as MSK-61).

use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use veldmap_core::geo::{
    ExportCrs, Frame, FrameExportGeoref, GeoJsonFeatureCollection, shift_pixel_affine_origin,
};
use veldmap_core::sync::{CancelToken, Wakeup};
use veldmap_raster::{
    ChunkCachePolicy, DEFAULT_GEOTIFF_ROWS_PER_STRIP, DecodeContext, Float32GeoTiffSpec,
    Float32GeoTiffWriter, GeoTiffCompression, GeoTiffRasterType, PixelRect,
};
use veldmap_storage::{StorageError, write_atomic_durable, write_file_atomic_durable};

use crate::layers::GeocellCoord;
use crate::layers::eval::{
    BandInputSpec, EvalPixelOutcome, EvalRuntimeCtx, GeoTiffExportKind, GeoTiffExportTarget,
    ProjectedPolygonMask, ScalarEvalSpec, SclMaskConfig, SlidingBandCache, collection_geocells,
    eval_scalar_from_samples, eval_temporal_delta, map_ref_pixel_to_band,
    map_ref_rect_to_band_rect, open_dem_mosaic_geocell_for_eval,
};
use crate::worker::SingleThreadWorker;

use super::geotiff_types::{
    GeoTiffCompressionChoice, GeoTiffExportBounds, GeoTiffExportOutcome, GeoTiffExportPreview,
    GeoTiffExportProgress,
};

/// Upper guardrail on exported pixels for local rasters (64M px = 256 MiB
/// uncompressed Float32; comfortably bounded in RAM & Classic TIFF offsets).
pub(crate) const MAX_GEOTIFF_EXPORT_PIXELS_LOCAL: u64 = 64_000_000;

/// Upper guardrail on exported pixels for remote HTTP Range COGs (16M px = 64
/// MiB uncompressed Float32) to prevent accidental multi-hundred-megabyte
/// full-Sentinel-2 downloads.
pub(crate) const MAX_GEOTIFF_EXPORT_PIXELS_REMOTE: u64 = 16_000_000;

/// Soft warning threshold for remote COG exports (4M px = 16 MiB uncompressed).
pub(crate) const WARN_GEOTIFF_EXPORT_PIXELS_REMOTE: u64 = 4_000_000;

/// Maximum horizontal column slice width (pixels) per strip decode pass so
/// wide tiled rasters stay bounded in working RAM while normal rasters
/// (`<= 4096 px`) decode in a single slice with full tile-row reuse across strips.
const EXPORT_STRIP_COL_SLICE_WIDTH: u32 = 4096;

impl GeoTiffCompressionChoice {
    fn into_raster_codec(self) -> (GeoTiffCompression, bool) {
        match self {
            Self::DeflatePredictor3 => (GeoTiffCompression::Deflate, true),
            Self::ZstdPredictor3 => (GeoTiffCompression::Zstd, true),
            Self::Uncompressed => (GeoTiffCompression::None, false),
        }
    }
}

/// Resolved export plan computed from a [`GeoTiffExportTarget`], bounds mode,
/// optional AOI polygon collection, and optional viewport `[west, south, east,
/// north]` bounding box.
struct ResolvedExportPlan {
    rect: PixelRect,
    crs: ExportCrs,
    shifted_affine: [f64; 6],
    aoi_mask: Option<ProjectedPolygonMask>,
}

/// Compute a conservative pixel sub-rect covering a WGS84 viewport bbox
/// `[west, south, east, north]` (handling `west > east` antimeridian wraps and
/// cases where the viewport completely contains the raster).
pub(crate) fn viewport_bbox_to_pixel_rect(
    bbox: [f64; 4],
    frame: &Frame,
    width: u32,
    height: u32,
) -> Option<PixelRect> {
    if width == 0 || height == 0 {
        return None;
    }
    let [west, south, east, north] = bbox;
    if !(west.is_finite() && south.is_finite() && east.is_finite() && north.is_finite())
        || north <= south
    {
        return None;
    }
    let lon_span = if east >= west {
        east - west
    } else {
        (east + 360.0) - west
    };
    if lon_span <= 1e-9 {
        return None;
    }

    // Disjoint spherical pre-check prevents antipodal viewports from triggering
    // discontinuous TM / wrapped-longitude blowups that falsely clamp to full extent.
    let footprint = frame.footprint_bounds();
    if let Some(fp) = footprint
        && !fp.might_intersect_bbox_deg(south, west, north, east, 1.0)
    {
        return None;
    }

    let lon_in_bbox = |lon: f64| -> bool {
        let norm = ((lon - west).rem_euclid(360.0)).min(360.0);
        norm <= lon_span + 1e-6 || (360.0 - norm) <= 1e-6
    };

    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    let w = f64::from(width);
    let h = f64::from(height);

    // 1. Sample a 7x7 grid across the viewport bbox into raster pixel space.
    //    For localized rasters (`radius_deg < 60°`), skip far-side samples
    //    (`> 85°` from footprint center) so wide hemispheric viewports don't
    //    blow up Transverse Mercator inverse projections; Step 2 handles
    //    rasters enclosed by a zoomed-out viewport.
    const STEPS: u32 = 6;
    for iy in 0..=STEPS {
        let ty = f64::from(iy) / f64::from(STEPS);
        let lat = south + (north - south) * ty;
        for ix in 0..=STEPS {
            let tx = f64::from(ix) / f64::from(STEPS);
            let mut lon = west + lon_span * tx;
            if lon > 180.0 {
                lon -= 360.0;
            }
            if let Some(fp) = footprint
                && fp.radius_deg < 60.0
                && fp.separation_deg(lat, lon) > 85.0
            {
                continue;
            }
            if let Some((fx, fy)) = frame.fraction_at_unclamped(lat, lon) {
                let px = fx * w;
                let py = fy * h;
                if px.is_finite() && py.is_finite() {
                    min_x = min_x.min(px);
                    min_y = min_y.min(py);
                    max_x = max_x.max(px);
                    max_y = max_y.max(py);
                }
            }
        }
    }

    // 2. Include any raster boundary sample that falls inside the viewport bbox
    //    (handles zoomed-out viewports that enclose the entire raster).
    for &(fx, fy) in &[
        (0.0, 0.0),
        (0.5, 0.0),
        (1.0, 0.0),
        (0.0, 0.5),
        (0.5, 0.5),
        (1.0, 0.5),
        (0.0, 1.0),
        (0.5, 1.0),
        (1.0, 1.0),
    ] {
        let (lat, lon) = frame.geodetic(fx, fy);
        if lat >= south - 1e-6 && lat <= north + 1e-6 && lon_in_bbox(lon) {
            min_x = min_x.min(fx * w);
            min_y = min_y.min(fy * h);
            max_x = max_x.max(fx * w);
            max_y = max_y.max(fy * h);
        }
    }

    if !min_x.is_finite() {
        return None;
    }

    let x0 = (min_x.floor() as i64).clamp(0, i64::from(width)) as u32;
    let y0 = (min_y.floor() as i64).clamp(0, i64::from(height)) as u32;
    let x1 = (max_x.ceil() as i64).clamp(0, i64::from(width)) as u32;
    let y1 = (max_y.ceil() as i64).clamp(0, i64::from(height)) as u32;
    let rect = PixelRect::from_bounds(x0, y0, x1, y1);
    (!rect.is_empty()).then_some(rect)
}

enum ExportPlanError {
    WithoutRect(String),
    Guardrail { rect: PixelRect, message: String },
}

impl ExportPlanError {
    fn into_message(self) -> String {
        match self {
            Self::WithoutRect(msg) | Self::Guardrail { message: msg, .. } => msg,
        }
    }
}

fn resolve_dem_mosaic_single_geocell(
    bounds: GeoTiffExportBounds,
    aoi_collection: Option<&GeoJsonFeatureCollection>,
    viewport_bbox: Option<[f64; 4]>,
) -> Result<GeocellCoord, String> {
    match bounds {
        GeoTiffExportBounds::FullExtent => Err(
            "Global DEM mosaics cannot be exported at Full Extent. Select an Active AOI inside one 1°×1° geocell or zoom into a single 1°×1° geocell and choose Current Viewport."
                .to_owned(),
        ),
        GeoTiffExportBounds::CurrentViewport => {
            let [west, south, east, north] = viewport_bbox.ok_or_else(|| {
                "Current viewport does not intersect the globe.".to_owned()
            })?;
            let lon_span = if east >= west {
                east - west
            } else {
                (east + 360.0) - west
            };
            if !(west.is_finite() && south.is_finite() && east.is_finite() && north.is_finite())
                || north <= south
                || lon_span <= 1e-9
            {
                return Err("Current viewport covers no valid geocell.".to_owned());
            }
            match GeocellCoord::geocells_for_bbox(west, south, east, north, 1) {
                Ok(cells) if cells.len() == 1 => Ok(cells[0]),
                Ok(_) => Err("Current viewport covers no valid geocell.".to_owned()),
                Err(_) => Err(
                    "Multi-geocell DEM mosaic GeoTIFF stitching (more than 1 geocell) is not supported in v1.0. Zoom into a single 1°×1° geocell or clip to an Active AOI within one 1°×1° geocell."
                        .to_owned(),
                ),
            }
        }
        GeoTiffExportBounds::ActiveAoi(_) => {
            let col = aoi_collection.ok_or_else(|| {
                "Selected AOI vector layer is unavailable or contains no polygons.".to_owned()
            })?;
            match collection_geocells(col, 1) {
                Ok(cells) if cells.len() == 1 => Ok(cells[0]),
                Ok(_) => Err(
                    "Selected AOI vector layer contains no valid polygons.".to_owned(),
                ),
                Err(_) => Err(
                    "Multi-geocell DEM mosaic GeoTIFF stitching (more than 1 geocell) is not supported in v1.0. Narrow the Active AOI to fit inside a single 1°×1° geocell."
                        .to_owned(),
                ),
            }
        }
    }
}

fn resolve_export_plan(
    target: &GeoTiffExportTarget,
    bounds: GeoTiffExportBounds,
    aoi_collection: Option<&GeoJsonFeatureCollection>,
    viewport_bbox: Option<[f64; 4]>,
) -> Result<ResolvedExportPlan, ExportPlanError> {
    let Some((width, height)) = target.dimensions() else {
        return Err(ExportPlanError::WithoutRect(
            "Export target does not have a single resolved raster grid.".to_owned(),
        ));
    };
    let Some(frame) = target.frame() else {
        return Err(ExportPlanError::WithoutRect(
            "Export target does not have a single resolved georeference frame.".to_owned(),
        ));
    };
    let (crs, pixel_affine) = match target.export_georef() {
        Some(FrameExportGeoref::Affine { crs, pixel_affine }) => (crs, pixel_affine),
        Some(FrameExportGeoref::DenseTieGrid { label }) => {
            return Err(ExportPlanError::WithoutRect(format!(
                "'{label}' uses a dense curvilinear tie-point grid that cannot be represented as a single GeoTIFF affine transform without resampling."
            )));
        }
        None => {
            return Err(ExportPlanError::WithoutRect(
                "Export target does not have an exportable georeference.".to_owned(),
            ));
        }
    };
    if !crs.is_geotiff_exportable() {
        return Err(ExportPlanError::WithoutRect(format!(
            "CRS '{}' lacks standard EPSG, explicit datum/TM GeoKeys, or companion WKT provenance needed to write a valid GeoTIFF.",
            crs.label()
        )));
    }

    let (rect, aoi_mask) = match bounds {
        GeoTiffExportBounds::FullExtent => (PixelRect::new(0, 0, width, height), None),
        GeoTiffExportBounds::CurrentViewport => {
            let bbox = viewport_bbox.ok_or_else(|| {
                ExportPlanError::WithoutRect(
                    "Current viewport does not intersect the globe.".to_owned(),
                )
            })?;
            let rect = viewport_bbox_to_pixel_rect(bbox, frame, width, height).ok_or_else(|| {
                ExportPlanError::WithoutRect(
                    "Selected raster does not intersect the current viewport. Pan to the raster or choose Active AOI / Full Extent.".to_owned(),
                )
            })?;
            (rect, None)
        }
        GeoTiffExportBounds::ActiveAoi(_) => {
            let col = aoi_collection.ok_or_else(|| {
                ExportPlanError::WithoutRect(
                    "Selected AOI vector layer is unavailable or contains no polygons.".to_owned(),
                )
            })?;
            let mask = ProjectedPolygonMask::from_collection(col, frame, width, height)
                .ok_or_else(|| {
                    ExportPlanError::WithoutRect(
                        "Selected AOI polygons do not intersect this raster's footprint."
                            .to_owned(),
                    )
                })?;
            (mask.bounds, Some(mask))
        }
    };

    if rect.is_empty() {
        return Err(ExportPlanError::WithoutRect(
            "Resolved export extent is empty (0 pixels).".to_owned(),
        ));
    }

    let pixel_count = u64::from(rect.width).saturating_mul(u64::from(rect.height));
    let max_pixels = if target.is_remote() {
        MAX_GEOTIFF_EXPORT_PIXELS_REMOTE
    } else {
        MAX_GEOTIFF_EXPORT_PIXELS_LOCAL
    };
    if pixel_count > max_pixels {
        let est_mib = (pixel_count.saturating_mul(4) as f64) / (1024.0 * 1024.0);
        let cap_mib = (max_pixels.saturating_mul(4) as f64) / (1024.0 * 1024.0);
        let scope = if target.is_remote() {
            "remote COG"
        } else {
            "local raster"
        };
        return Err(ExportPlanError::Guardrail {
            rect,
            message: format!(
                "Export extent ({} × {} px, ~{est_mib:.1} MiB Float32) exceeds the {scope} safety guardrail ({:.0}M px / {cap_mib:.0} MiB). Clip to an Active AOI or zoom in and use Current Viewport.",
                rect.width,
                rect.height,
                (max_pixels as f64) / 1e6,
            ),
        });
    }

    let shifted_affine = shift_pixel_affine_origin(pixel_affine, rect.x0, rect.y0);
    Ok(ResolvedExportPlan {
        rect,
        crs,
        shifted_affine,
        aoi_mask,
    })
}

/// Build an upfront presentation preview (dimensions, estimated Float32 bytes,
/// CRS/PRJ note, warnings, or blocking guardrail errors) before saving.
pub(crate) fn preview_geotiff_export(
    target: &GeoTiffExportTarget,
    bounds: GeoTiffExportBounds,
    aoi_collection: Option<&GeoJsonFeatureCollection>,
    viewport_bbox: Option<[f64; 4]>,
) -> GeoTiffExportPreview {
    if let GeoTiffExportKind::DemMosaic {
        open_geocells,
        negative_ocean,
        ..
    } = &target.kind
    {
        let description = target.kind.description();
        return match resolve_dem_mosaic_single_geocell(bounds, aoi_collection, viewport_bbox) {
            Err(message) => GeoTiffExportPreview {
                layer_id: target.layer_id,
                layer_name: target.layer_name.clone(),
                description,
                crs_label: "EPSG:4326".to_owned(),
                is_remote: true,
                will_write_prj: false,
                output_width: 0,
                output_height: 0,
                estimated_uncompressed_bytes: 0,
                deferred_dimensions: false,
                guardrail_warning: None,
                blocking_error: Some(message),
            },
            Ok(coord) if negative_ocean.contains(&coord) => GeoTiffExportPreview {
                layer_id: target.layer_id,
                layer_name: target.layer_name.clone(),
                description: format!("{description} [{}]", coord.short_label()),
                crs_label: "EPSG:4326".to_owned(),
                is_remote: true,
                will_write_prj: false,
                output_width: 0,
                output_height: 0,
                estimated_uncompressed_bytes: 0,
                deferred_dimensions: false,
                guardrail_warning: None,
                blocking_error: Some(format!(
                    "Geocell {} has no COP-DEM land coverage (ocean / HTTP 404).",
                    coord.short_label()
                )),
            },
            Ok(coord) => {
                if let Some(band) = open_geocells.get(&coord) {
                    let single_target = GeoTiffExportTarget {
                        layer_id: target.layer_id,
                        layer_name: target.layer_name.clone(),
                        ctx: target.ctx.clone(),
                        kind: GeoTiffExportKind::Single(Box::new(ScalarEvalSpec::Single {
                            input: band.clone(),
                            band_label: format!("{description} [{}]", coord.short_label()),
                        })),
                    };
                    return preview_geotiff_export(
                        &single_target,
                        bounds,
                        aoi_collection,
                        viewport_bbox,
                    );
                }
                GeoTiffExportPreview {
                    layer_id: target.layer_id,
                    layer_name: target.layer_name.clone(),
                    description: format!("{description} [{}]", coord.short_label()),
                    crs_label: "EPSG:4326".to_owned(),
                    is_remote: true,
                    will_write_prj: false,
                    output_width: 0,
                    output_height: 0,
                    estimated_uncompressed_bytes: 0,
                    deferred_dimensions: true,
                    guardrail_warning: Some(format!(
                        "Geocell {} is not yet loaded and will be streamed on export.",
                        coord.short_label()
                    )),
                    blocking_error: None,
                }
            }
        };
    }

    let is_remote = target.is_remote();
    let description = target.kind.description();
    let (crs_label, will_write_prj) = match target.export_georef() {
        Some(FrameExportGeoref::Affine { crs, .. }) => {
            (crs.label().to_owned(), crs.companion_wkt().is_some())
        }
        Some(FrameExportGeoref::DenseTieGrid { label }) => (label, false),
        None => ("Unknown".to_owned(), false),
    };

    match resolve_export_plan(target, bounds, aoi_collection, viewport_bbox) {
        Ok(plan) => {
            let pixels = u64::from(plan.rect.width).saturating_mul(u64::from(plan.rect.height));
            let est_bytes = pixels.saturating_mul(4);
            let mut warning = None;
            if is_remote && pixels > WARN_GEOTIFF_EXPORT_PIXELS_REMOTE {
                let mib = (est_bytes as f64) / (1024.0 * 1024.0);
                warning = Some(format!(
                    "Large remote COG transfer: {} × {} px (~{mib:.1} MiB uncompressed Float32). Consider clipping to an Active AOI.",
                    plan.rect.width, plan.rect.height
                ));
            } else if is_remote && matches!(bounds, GeoTiffExportBounds::FullExtent) {
                warning = Some(
                    "Full Extent on a remote COG will stream all chunks over the network."
                        .to_owned(),
                );
            }
            GeoTiffExportPreview {
                layer_id: target.layer_id,
                layer_name: target.layer_name.clone(),
                description,
                crs_label,
                is_remote,
                will_write_prj,
                output_width: plan.rect.width,
                output_height: plan.rect.height,
                estimated_uncompressed_bytes: est_bytes,
                deferred_dimensions: false,
                guardrail_warning: warning,
                blocking_error: None,
            }
        }
        Err(ExportPlanError::Guardrail { rect, message }) => GeoTiffExportPreview {
            layer_id: target.layer_id,
            layer_name: target.layer_name.clone(),
            description,
            crs_label,
            is_remote,
            will_write_prj,
            output_width: rect.width,
            output_height: rect.height,
            estimated_uncompressed_bytes: u64::from(rect.width)
                .saturating_mul(u64::from(rect.height))
                .saturating_mul(4),
            deferred_dimensions: false,
            guardrail_warning: None,
            blocking_error: Some(message),
        },
        Err(ExportPlanError::WithoutRect(message)) => GeoTiffExportPreview {
            layer_id: target.layer_id,
            layer_name: target.layer_name.clone(),
            description,
            crs_label,
            is_remote,
            will_write_prj,
            output_width: 0,
            output_height: 0,
            estimated_uncompressed_bytes: 0,
            deferred_dimensions: false,
            guardrail_warning: None,
            blocking_error: Some(message),
        },
    }
}

/// Prepared evaluation state for one [`ScalarEvalSpec`] relative to a
/// canonical output grid `(out_frame, out_w, out_h)`, backed by per-band
/// [`SlidingBandCache`]s so sequential 64-row strips reuse decoded tile rows
/// without re-decoding or bloating `SharedChunkCache`.
struct PreparedSpec {
    formula: Option<crate::band_math::BandMathFormula>,
    bands: Vec<BandInputSpec>,
    /// Precomputed pixel-to-pixel affines from output canonical grid to each
    /// band (None when cross-CRS or identity).
    band_affines: Vec<Option<[f64; 6]>>,
    /// True when `bands[i]` IS the canonical grid itself (1:1 pixel coords).
    band_is_identity: Vec<bool>,
    band_refreshed: Vec<bool>,
    band_caches: Vec<SlidingBandCache>,
    scl: Option<BandInputSpec>,
    scl_affine: Option<[f64; 6]>,
    scl_mask: SclMaskConfig,
    scl_refreshed: bool,
    scl_cache: SlidingBandCache,
}

impl PreparedSpec {
    fn new(
        spec: ScalarEvalSpec,
        out_frame: &Frame,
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
                    || (b.width() == out_w && b.height() == out_h && b.frame.as_ref() == out_frame)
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
        let band_caches = (0..n).map(|_| SlidingBandCache::new()).collect();
        Self {
            formula,
            bands,
            band_affines,
            band_is_identity,
            band_refreshed: vec![false; n],
            band_caches,
            scl,
            scl_affine,
            scl_mask,
            scl_refreshed: false,
            scl_cache: SlidingBandCache::new(),
        }
    }

    fn update_for_slice(
        &mut self,
        eval_ctx: &EvalRuntimeCtx,
        slice_rect: PixelRect,
        out_frame: &Frame,
        out_w: u32,
        out_h: u32,
        ctx: &DecodeContext<'_>,
    ) -> Result<(), String> {
        for (i, band) in self.bands.iter_mut().enumerate() {
            let mapped = if self.band_is_identity[i] {
                Some(slice_rect)
            } else {
                map_ref_rect_to_band_rect(
                    slice_rect,
                    out_frame,
                    out_w,
                    out_h,
                    band,
                    self.band_affines[i],
                )
            };
            match mapped {
                Some(r) => self.band_caches[i].update_for_rect(
                    eval_ctx,
                    band,
                    r,
                    ChunkCachePolicy::ReadOnly,
                    &mut self.band_refreshed[i],
                    ctx,
                )?,
                None => self.band_caches[i].clear(),
            }
        }

        if self.scl_mask.enabled
            && let Some(scl_band) = self.scl.as_mut()
        {
            match map_ref_rect_to_band_rect(
                slice_rect,
                out_frame,
                out_w,
                out_h,
                scl_band,
                self.scl_affine,
            ) {
                Some(r) => self.scl_cache.update_for_rect(
                    eval_ctx,
                    scl_band,
                    r,
                    ChunkCachePolicy::ReadOnly,
                    &mut self.scl_refreshed,
                    ctx,
                )?,
                None => self.scl_cache.clear(),
            }
        } else {
            self.scl_cache.clear();
        }
        Ok(())
    }

    #[inline]
    fn eval_pixel(
        &self,
        pixel: (u32, u32),
        out_frame: &Frame,
        out_dims: (u32, u32),
        scratch: &mut Vec<Option<f64>>,
    ) -> EvalPixelOutcome {
        let (px, py) = pixel;
        let (out_w, out_h) = out_dims;
        let scl_class = if self.scl_mask.enabled
            && let Some(scl_band) = self.scl.as_ref()
        {
            map_ref_pixel_to_band(px, py, out_frame, out_w, out_h, scl_band, self.scl_affine)
                .and_then(|(sx, sy)| {
                    self.scl_cache
                        .sample_scl_class(sx, sy, scl_band.nodata_class_lt_32)
                })
        } else {
            None
        };
        scratch.clear();
        for (i, band) in self.bands.iter().enumerate() {
            let val = if self.band_is_identity[i] {
                self.band_caches[i].sample_f64(px, py)
            } else {
                map_ref_pixel_to_band(px, py, out_frame, out_w, out_h, band, self.band_affines[i])
                    .and_then(|(bx, by)| self.band_caches[i].sample_f64(bx, by))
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

/// Companion `.prj` sidecar path for a GeoTIFF path (`foo.tif` -> `foo.prj`).
pub(crate) fn companion_prj_path(tif_path: &Path) -> PathBuf {
    tif_path.with_extension("prj")
}

/// Execute a complete streaming Float32 GeoTIFF export off the UI thread.
///
/// Writes the GeoTIFF atomically via [`write_file_atomic_durable`] (so cancel
/// or error cleans up the temporary file and never leaves a corrupt partial
/// `.tif`), and writes a companion `.prj` WKT file via [`write_atomic_durable`]
/// whenever `crs.companion_wkt()` is `Some`.
#[expect(
    clippy::too_many_arguments,
    reason = "explicit job parameters keep export engine pure and testable without bundling UI state"
)]
pub(crate) fn run_geotiff_export_job(
    target: &GeoTiffExportTarget,
    output_path: &Path,
    bounds: GeoTiffExportBounds,
    compression_choice: GeoTiffCompressionChoice,
    aoi_collection: Option<&GeoJsonFeatureCollection>,
    viewport_bbox: Option<[f64; 4]>,
    cancel: &CancelToken,
    mut on_progress: impl FnMut(GeoTiffExportProgress),
) -> Result<GeoTiffExportOutcome, String> {
    if cancel.is_cancelled() {
        return Err("cancelled".to_owned());
    }
    if let GeoTiffExportKind::DemMosaic {
        preset,
        base_url,
        open_geocells,
        negative_ocean,
    } = &target.kind
    {
        let coord = resolve_dem_mosaic_single_geocell(bounds, aoi_collection, viewport_bbox)?;
        if negative_ocean.contains(&coord) {
            return Err(format!(
                "Geocell {} has no COP-DEM land coverage (ocean / HTTP 404).",
                coord.short_label()
            ));
        }
        let band = if let Some(open) = open_geocells.get(&coord) {
            open.clone()
        } else {
            open_dem_mosaic_geocell_for_eval(&target.ctx, *preset, base_url, coord, cancel)?
                .ok_or_else(|| {
                    format!(
                        "Geocell {} has no COP-DEM land coverage (ocean / HTTP 404).",
                        coord.short_label()
                    )
                })?
        };
        let resolved_target = GeoTiffExportTarget {
            layer_id: target.layer_id,
            layer_name: target.layer_name.clone(),
            ctx: target.ctx.clone(),
            kind: GeoTiffExportKind::Single(Box::new(ScalarEvalSpec::Single {
                input: band,
                band_label: format!("{} [{}]", target.kind.description(), coord.short_label()),
            })),
        };
        return run_geotiff_export_job(
            &resolved_target,
            output_path,
            bounds,
            compression_choice,
            aoi_collection,
            viewport_bbox,
            cancel,
            on_progress,
        );
    }

    let plan = resolve_export_plan(target, bounds, aoi_collection, viewport_bbox)
        .map_err(ExportPlanError::into_message)?;
    let (out_w_full, out_h_full) = target
        .dimensions()
        .ok_or_else(|| "Export target missing raster dimensions.".to_owned())?;
    let out_frame = Arc::clone(
        target
            .frame()
            .ok_or_else(|| "Export target missing georeference frame.".to_owned())?,
    );
    let (compression, use_predictor3) = compression_choice.into_raster_codec();
    let companion_wkt = plan.crs.companion_wkt().map(str::to_owned);

    let spec = Float32GeoTiffSpec {
        width: plan.rect.width,
        height: plan.rect.height,
        rows_per_strip: DEFAULT_GEOTIFF_ROWS_PER_STRIP,
        compression,
        use_predictor3,
        raster_type: GeoTiffRasterType::PixelIsArea,
        pixel_affine: plan.shifted_affine,
        crs: plan.crs,
        nodata: Some(f32::NAN),
        units: target.kind.output_units(),
        description: Some(target.kind.description()),
    };
    let total_strips = spec.strip_count();
    let rps = spec.effective_rows_per_strip();
    let layer_name = target.layer_name.clone();

    let (mut spec_primary, mut spec_epoch_a) = match target.kind.clone() {
        GeoTiffExportKind::Single(s) => (
            PreparedSpec::new(*s, &out_frame, out_w_full, out_h_full, true),
            None,
        ),
        GeoTiffExportKind::TemporalDiff {
            epoch_a, epoch_b, ..
        } => (
            PreparedSpec::new(*epoch_b, &out_frame, out_w_full, out_h_full, true),
            Some(PreparedSpec::new(
                *epoch_a, &out_frame, out_w_full, out_h_full, false,
            )),
        ),
        GeoTiffExportKind::DemMosaic { .. } => {
            return Err("Unresolved DEM mosaic export target.".to_owned());
        }
    };

    let decode_ctx = target.ctx.decode_context(cancel);
    let mut valid_pixels = 0u64;
    let mut nodata_pixels = 0u64;

    enum AtomicWriteErr {
        Storage(StorageError),
        Msg(String),
    }
    impl From<StorageError> for AtomicWriteErr {
        fn from(e: StorageError) -> Self {
            Self::Storage(e)
        }
    }
    impl From<String> for AtomicWriteErr {
        fn from(s: String) -> Self {
            Self::Msg(s)
        }
    }
    impl AtomicWriteErr {
        fn into_string(self) -> String {
            match self {
                Self::Storage(e) => e.to_string(),
                Self::Msg(s) => s,
            }
        }
    }

    write_file_atomic_durable(output_path, |file| -> Result<(), AtomicWriteErr> {
        let mut writer = Float32GeoTiffWriter::new(BufWriter::new(file), spec)
            .map_err(|e| format!("failed to initialize GeoTIFF writer: {e}"))?;
        let mut strip_f32: Vec<f32> = Vec::new();
        let mut aoi_strip_mask: Vec<bool> = Vec::new();
        let mut scratch_b: Vec<Option<f64>> = Vec::with_capacity(4);
        let mut scratch_a: Vec<Option<f64>> = Vec::with_capacity(4);

        for strip_idx in 0..total_strips {
            if cancel.is_cancelled() {
                return Err("cancelled".to_owned().into());
            }
            on_progress(GeoTiffExportProgress {
                layer_name: layer_name.clone(),
                completed_strips: strip_idx,
                total_strips,
                width: plan.rect.width,
                height: plan.rect.height,
            });

            let strip_rows = writer
                .spec()
                .rows_in_strip(strip_idx)
                .ok_or_else(|| "internal strip row calculation error".to_owned())?;
            let strip_y0 = plan.rect.y0 + strip_idx * rps;
            let strip_rect = PixelRect::new(plan.rect.x0, strip_y0, plan.rect.width, strip_rows);
            let strip_len = (plan.rect.width as usize) * (strip_rows as usize);

            strip_f32.clear();
            strip_f32.resize(strip_len, f32::NAN);

            // When clipping to an Active AOI, build a strip-local boolean mask,
            // tighten the decoded x-span to `[min_lx..=max_lx]`, and short-circuit
            // empty strips without touching any raster I/O.
            let has_aoi_mask = plan.aoi_mask.is_some();
            let rw = strip_rect.width as usize;
            let (active_lx0, active_lx1) = if let Some(mask) = plan.aoi_mask.as_ref() {
                aoi_strip_mask.clear();
                aoi_strip_mask.resize(strip_len, false);
                let mut min_lx = usize::MAX;
                let mut max_lx = 0usize;
                mask.for_each_covered_pixel(strip_rect, |px, py| {
                    let lx = (px - strip_rect.x0) as usize;
                    let ly = (py - strip_rect.y0) as usize;
                    aoi_strip_mask[ly * rw + lx] = true;
                    min_lx = min_lx.min(lx);
                    max_lx = max_lx.max(lx);
                });
                if min_lx == usize::MAX {
                    nodata_pixels = nodata_pixels.saturating_add(strip_len as u64);
                    writer
                        .write_strip(&strip_f32)
                        .map_err(|e| format!("failed to write GeoTIFF strip: {e}"))?;
                    continue;
                }
                (min_lx, max_lx + 1)
            } else {
                (0, rw)
            };

            // Account for AOI-excluded columns outside `[active_lx0..active_lx1)`.
            let skipped_cols = rw - (active_lx1 - active_lx0);
            if skipped_cols > 0 {
                nodata_pixels =
                    nodata_pixels.saturating_add((skipped_cols as u64) * u64::from(strip_rows));
            }

            // Slice wide strips horizontally so peak decoded working RAM stays
            // bounded; normal strips (`<= EXPORT_STRIP_COL_SLICE_WIDTH`) run in
            // one slice and retain their full tile row across subsequent strips.
            let mut slice_lx0 = active_lx0;
            while slice_lx0 < active_lx1 {
                if cancel.is_cancelled() {
                    return Err("cancelled".to_owned().into());
                }
                let slice_lx1 = (slice_lx0 + EXPORT_STRIP_COL_SLICE_WIDTH as usize).min(active_lx1);
                let slice_rect = PixelRect::new(
                    strip_rect.x0 + slice_lx0 as u32,
                    strip_rect.y0,
                    (slice_lx1 - slice_lx0) as u32,
                    strip_rows,
                );

                spec_primary.update_for_slice(
                    &target.ctx,
                    slice_rect,
                    &out_frame,
                    out_w_full,
                    out_h_full,
                    &decode_ctx,
                )?;
                if let Some(epoch_a) = spec_epoch_a.as_mut() {
                    epoch_a.update_for_slice(
                        &target.ctx,
                        slice_rect,
                        &out_frame,
                        out_w_full,
                        out_h_full,
                        &decode_ctx,
                    )?;
                }

                for ly in 0..(strip_rows as usize) {
                    let py = strip_rect.y0 + ly as u32;
                    let row_off = ly * rw;
                    for lx in slice_lx0..slice_lx1 {
                        let idx = row_off + lx;
                        if has_aoi_mask && !aoi_strip_mask[idx] {
                            nodata_pixels = nodata_pixels.saturating_add(1);
                            continue;
                        }
                        let px = strip_rect.x0 + lx as u32;
                        let outcome_b = spec_primary.eval_pixel(
                            (px, py),
                            &out_frame,
                            (out_w_full, out_h_full),
                            &mut scratch_b,
                        );
                        let final_outcome = match (&spec_epoch_a, outcome_b) {
                            (Some(epoch_a), EvalPixelOutcome::Value(_)) => {
                                let outcome_a = epoch_a.eval_pixel(
                                    (px, py),
                                    &out_frame,
                                    (out_w_full, out_h_full),
                                    &mut scratch_a,
                                );
                                eval_temporal_delta(outcome_a, outcome_b)
                            }
                            _ => outcome_b,
                        };
                        match final_outcome {
                            EvalPixelOutcome::Value(v) if v.is_finite() => {
                                let vf = v as f32;
                                if vf.is_finite() {
                                    strip_f32[idx] = vf;
                                    valid_pixels = valid_pixels.saturating_add(1);
                                } else {
                                    nodata_pixels = nodata_pixels.saturating_add(1);
                                }
                            }
                            _ => {
                                nodata_pixels = nodata_pixels.saturating_add(1);
                            }
                        }
                    }
                }
                slice_lx0 = slice_lx1;
            }

            writer
                .write_strip(&strip_f32)
                .map_err(|e| format!("failed to write GeoTIFF strip: {e}"))?;
        }

        if cancel.is_cancelled() {
            return Err("cancelled".to_owned().into());
        }
        let buf_writer = writer
            .finish()
            .map_err(|e| format!("failed to finalize GeoTIFF: {e}"))?;
        let mut inner_file = buf_writer
            .into_inner()
            .map_err(|e| format!("failed to flush GeoTIFF buffer: {}", e.error()))?;
        std::io::Write::flush(&mut inner_file)
            .map_err(|e| format!("failed to flush GeoTIFF file: {e}"))?;
        if cancel.is_cancelled() {
            return Err("cancelled".to_owned().into());
        }
        Ok(())
    })
    .map_err(|e| {
        if cancel.is_cancelled() {
            "cancelled".to_owned()
        } else {
            e.into_string()
        }
    })?;

    on_progress(GeoTiffExportProgress {
        layer_name,
        completed_strips: total_strips,
        total_strips,
        width: plan.rect.width,
        height: plan.rect.height,
    });

    let prj_path = if let Some(wkt) = companion_wkt {
        let p = companion_prj_path(output_path);
        write_atomic_durable(&p, wkt.as_bytes())
            .map_err(|e| format!("GeoTIFF written, but failed to write companion .prj: {e}"))?;
        Some(p)
    } else {
        None
    };

    Ok(GeoTiffExportOutcome {
        path: output_path.to_path_buf(),
        prj_path,
        width: plan.rect.width,
        height: plan.rect.height,
        valid_pixels,
        nodata_pixels,
    })
}

enum ExportCmd {
    Run {
        job_id: u64,
        target: Box<GeoTiffExportTarget>,
        output_path: PathBuf,
        bounds: GeoTiffExportBounds,
        compression: GeoTiffCompressionChoice,
        aoi_collection: Option<Arc<GeoJsonFeatureCollection>>,
        viewport_bbox: Option<[f64; 4]>,
        cancel: CancelToken,
    },
}

enum ExportEvent {
    Progress {
        job_id: u64,
        progress: GeoTiffExportProgress,
    },
    Finished {
        job_id: u64,
        outcome: Result<GeoTiffExportOutcome, String>,
    },
}

/// Dedicated off-UI-thread Float32 GeoTIFF export controller owned by
/// `SceneState` so shutdown cancels in Phase 1 and joins in Phase 3 strictly
/// before `NetContext::shutdown()`.
pub(crate) struct GeoTiffExportController {
    worker: SingleThreadWorker<ExportCmd, ExportEvent>,
    shutdown: CancelToken,
    active_cancel: CancelToken,
    next_job_id: u64,
    active_job_id: Option<u64>,
    progress: Option<GeoTiffExportProgress>,
    last_outcome: Option<Result<GeoTiffExportOutcome, String>>,
}

impl GeoTiffExportController {
    pub(crate) fn new(wakeup: Wakeup, shutdown: CancelToken) -> Self {
        let active_cancel = shutdown.child_token();
        let worker = SingleThreadWorker::spawn("veldmap-geotiff-export", move |rx, tx| {
            while let Ok(cmd) = rx.recv() {
                match cmd {
                    ExportCmd::Run {
                        job_id,
                        target,
                        output_path,
                        bounds,
                        compression,
                        aoi_collection,
                        viewport_bbox,
                        cancel,
                    } => {
                        if cancel.is_cancelled() {
                            continue;
                        }
                        let wake_prog = Arc::clone(&wakeup);
                        let wake_done = Arc::clone(&wakeup);
                        let outcome = run_geotiff_export_job(
                            &target,
                            &output_path,
                            bounds,
                            compression,
                            aoi_collection.as_deref(),
                            viewport_bbox,
                            &cancel,
                            |progress| {
                                let _ = tx.send(ExportEvent::Progress { job_id, progress });
                                (wake_prog)();
                            },
                        );
                        let _ = tx.send(ExportEvent::Finished { job_id, outcome });
                        (wake_done)();
                    }
                }
            }
        });
        Self {
            worker,
            shutdown,
            active_cancel,
            next_job_id: 1,
            active_job_id: None,
            progress: None,
            last_outcome: None,
        }
    }

    pub(crate) fn progress(&self) -> Option<&GeoTiffExportProgress> {
        self.progress.as_ref()
    }

    pub(crate) fn last_outcome(&self) -> Option<&Result<GeoTiffExportOutcome, String>> {
        self.last_outcome.as_ref()
    }

    pub(crate) fn clear_last_outcome(&mut self) {
        self.last_outcome = None;
    }

    /// Start a new GeoTIFF export job, cancelling any previous in-flight export.
    pub(crate) fn start(
        &mut self,
        target: GeoTiffExportTarget,
        output_path: PathBuf,
        bounds: GeoTiffExportBounds,
        compression: GeoTiffCompressionChoice,
        aoi_collection: Option<Arc<GeoJsonFeatureCollection>>,
        viewport_bbox: Option<[f64; 4]>,
    ) -> Result<(), String> {
        self.active_cancel.cancel();
        let cancel = self.shutdown.child_token();
        self.active_cancel = cancel.clone();
        let job_id = self.next_job_id;
        self.next_job_id = self.next_job_id.wrapping_add(1);
        let initial_name = target.layer_name.clone();
        if !self.worker.send(ExportCmd::Run {
            job_id,
            target: Box::new(target),
            output_path,
            bounds,
            compression,
            aoi_collection,
            viewport_bbox,
            cancel,
        }) {
            return Err("GeoTIFF export worker is shut down".to_owned());
        }
        self.active_job_id = Some(job_id);
        self.last_outcome = None;
        self.progress = Some(GeoTiffExportProgress {
            layer_name: initial_name,
            completed_strips: 0,
            total_strips: 1,
            width: 0,
            height: 0,
        });
        Ok(())
    }

    /// Cancel any active GeoTIFF export job immediately.
    pub(crate) fn cancel(&mut self) {
        self.active_cancel.cancel();
        self.active_job_id = None;
        self.progress = None;
    }

    /// Drain worker progress and completion events. Returns `(changed, completed_outcome)`.
    pub(crate) fn poll(&mut self) -> (bool, Option<Result<GeoTiffExportOutcome, String>>) {
        let mut changed = false;
        let mut completed = None;
        while let Some(ev) = self.worker.try_recv() {
            match ev {
                ExportEvent::Progress { job_id, progress } => {
                    if self.active_job_id == Some(job_id) {
                        self.progress = Some(progress);
                        changed = true;
                    }
                }
                ExportEvent::Finished { job_id, outcome } => {
                    if self.active_job_id == Some(job_id) {
                        self.active_job_id = None;
                        self.progress = None;
                        if !matches!(&outcome, Err(msg) if msg == "cancelled") {
                            self.last_outcome = Some(outcome.clone());
                            completed = Some(outcome);
                        }
                        changed = true;
                    }
                }
            }
        }
        (changed, completed)
    }

    /// Phase 1 shutdown: cancel any active export and close the command channel.
    pub(crate) fn begin_shutdown(&mut self) {
        self.active_cancel.cancel();
        self.active_job_id = None;
        self.progress = None;
        self.worker.close_channel();
    }

    /// Phase 3 shutdown: deterministically join the export worker thread
    /// strictly before `NetContext::shutdown()`.
    pub(crate) fn join(&mut self) {
        self.worker.join();
    }
}

#[cfg(test)]
#[path = "geotiff_tests.rs"]
mod tests;
