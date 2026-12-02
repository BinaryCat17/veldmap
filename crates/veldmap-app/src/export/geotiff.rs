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
    CrsSpec, ExportCrs, FeatureTable, Frame, FrameExportGeoref, shift_pixel_affine_origin,
};
use veldmap_core::sync::{CancelToken, Wakeup};
use veldmap_raster::{
    ChunkCachePolicy, DEFAULT_GEOTIFF_ROWS_PER_STRIP, Float32GeoTiffSpec, Float32GeoTiffWriter,
    GeoTiffCompression, GeoTiffRasterType, PixelRect,
};
use veldmap_storage::{StorageError, write_atomic_durable, write_file_atomic_durable};

use crate::layers::GeocellCoord;
use crate::layers::eval::{
    BandInputSpec, CatalogMosaicEvalScene, CatalogMosaicEvalTarget, DemMosaicTarget,
    EvalLayerTarget, EvalPixelOutcome, GeoTiffExportKind, PreparedScalarEvaluator,
    ProjectedPolygonMask, ScalarEvalSpec, eval_temporal_delta, table_geocells,
};
use crate::worker::JobController;

use super::geotiff_types::{
    GeoTiffCompressionChoice, GeoTiffExportBounds, GeoTiffExportOutcome, GeoTiffExportPreview,
    GeoTiffExportProgress,
};

/// Upper guardrail on exported pixels for local rasters (`256 MiPx` = exact
/// `1024 MiB` uncompressed Float32; safely below the 4 GiB Classic TIFF offset
/// limit while keeping working memory bounded via strip streaming).
pub(crate) const MAX_GEOTIFF_EXPORT_PIXELS_LOCAL: u64 = 268_435_456;

/// Upper guardrail on exported pixels for remote HTTP Range COGs (16M px = 64
/// MiB uncompressed Float32) to prevent accidental multi-hundred-megabyte
/// full-Sentinel-2 downloads.
pub(crate) const MAX_GEOTIFF_EXPORT_PIXELS_REMOTE: u64 = 16_000_000;

/// Soft warning threshold for remote COG exports (4M px = 16 MiB uncompressed).
pub(crate) const WARN_GEOTIFF_EXPORT_PIXELS_REMOTE: u64 = 4_000_000;

/// Maximum `1°×1°` DEM mosaic geocells stitched in one Float32 GeoTIFF export.
pub(crate) const MAX_EXPORT_DEM_GEOCELLS: usize = 16;

/// Maximum horizontal column slice width (pixels) per strip decode pass so
/// wide tiled rasters stay bounded in working RAM while normal rasters
/// (`<= 4096 px`) decode in a single slice with full tile-row reuse across strips.
const EXPORT_STRIP_COL_SLICE_WIDTH: u32 = 4096;

/// Decoded `f64` tile-row retain budget (`64 MiB`) for local GeoTIFF exports so
/// wide tiled rasters (`> 4096 px`, e.g. `16,384 px` wide × `512×512` tiles)
/// reuse the full active tile row across horizontal slices and strips instead
/// of re-decoding tiles `8×`.
const LOCAL_EXPORT_TILE_ROW_RETAIN_BYTES: usize = 64 * 1024 * 1024;

/// Dynamic strip height bounding each uncompressed Float32 strip buffer to
/// `<= 16 MiB` (`4,194,304` pixels) even for ultra-wide aspect ratios.
pub(crate) fn compute_export_rows_per_strip(width: u32) -> u32 {
    (4_194_304 / width.max(1)).clamp(1, DEFAULT_GEOTIFF_ROWS_PER_STRIP)
}

impl GeoTiffCompressionChoice {
    fn into_raster_codec(self) -> (GeoTiffCompression, bool) {
        match self {
            Self::DeflatePredictor3 => (GeoTiffCompression::Deflate, true),
            Self::ZstdPredictor3 => (GeoTiffCompression::Zstd, true),
            Self::Uncompressed => (GeoTiffCompression::None, false),
        }
    }
}

/// Resolved export plan computed from an [`EvalLayerTarget<GeoTiffExportKind>`],
/// bounds mode, optional AOI polygon collection, and optional viewport
/// `[west, south, east, north]` bounding box.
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

fn validate_dem_geocell_grid_span(cells: &[GeocellCoord]) -> Result<(), String> {
    if cells.len() <= 1 {
        return Ok(());
    }
    let mut min_lat = i16::MAX;
    let mut max_lat = i16::MIN;
    let mut min_lon = i16::MAX;
    let mut max_lon = i16::MIN;
    let mut has_pos_179 = false;
    let mut has_neg_180 = false;
    for c in cells {
        min_lat = min_lat.min(c.lat_deg);
        max_lat = max_lat.max(c.lat_deg);
        min_lon = min_lon.min(c.lon_deg);
        max_lon = max_lon.max(c.lon_deg);
        if c.lon_deg == 179 {
            has_pos_179 = true;
        }
        if c.lon_deg == -180 {
            has_neg_180 = true;
        }
    }
    if has_pos_179 && has_neg_180 {
        return Err(
            "Multi-geocell DEM mosaic GeoTIFF export cannot span the ±180° antimeridian. Export each hemisphere separately."
                .to_owned(),
        );
    }
    let span_lat = (i32::from(max_lat) - i32::from(min_lat) + 1) as usize;
    let span_lon = (i32::from(max_lon) - i32::from(min_lon) + 1) as usize;
    if span_lat.saturating_mul(span_lon) > MAX_EXPORT_DEM_GEOCELLS {
        return Err(format!(
            "Selected extent spans a {span_lon}×{span_lat} geocell bounding grid, exceeding the {MAX_EXPORT_DEM_GEOCELLS}-geocell DEM mosaic export limit. Narrow the Active AOI or zoom in."
        ));
    }
    Ok(())
}

fn resolve_dem_mosaic_geocells(
    bounds: GeoTiffExportBounds,
    aoi_table: Option<&FeatureTable>,
    viewport_bbox: Option<[f64; 4]>,
) -> Result<Vec<GeocellCoord>, String> {
    let mut cells = match bounds {
        GeoTiffExportBounds::FullExtent => {
            return Err(format!(
                "Global DEM mosaics cannot be exported at Full Extent. Select an Active AOI (up to {MAX_EXPORT_DEM_GEOCELLS} 1°×1° geocells) or zoom in and choose Current Viewport."
            ));
        }
        GeoTiffExportBounds::CurrentViewport => {
            let [west, south, east, north] = viewport_bbox
                .ok_or_else(|| "Current viewport does not intersect the globe.".to_owned())?;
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
            let cells = GeocellCoord::geocells_for_bbox(
                west,
                south,
                east,
                north,
                MAX_EXPORT_DEM_GEOCELLS,
            )
            .map_err(|count| {
                format!(
                    "Current viewport spans {count} 1°×1° geocells, exceeding the {MAX_EXPORT_DEM_GEOCELLS}-geocell DEM mosaic export limit. Zoom in or clip to a smaller Active AOI."
                )
            })?;
            if cells.is_empty() {
                return Err("Current viewport covers no valid geocell.".to_owned());
            }
            if cells.len() > 1 && east < west {
                return Err(
                    "Multi-geocell DEM mosaic GeoTIFF export cannot span the ±180° antimeridian. Export each hemisphere separately."
                        .to_owned(),
                );
            }
            cells
        }
        GeoTiffExportBounds::ActiveAoi(_) => {
            let table = aoi_table.ok_or_else(|| {
                "Selected AOI vector layer is unavailable or contains no polygons.".to_owned()
            })?;
            let cells = table_geocells(table, MAX_EXPORT_DEM_GEOCELLS).map_err(|count| {
                format!(
                    "Active AOI spans {count} 1°×1° geocells, exceeding the {MAX_EXPORT_DEM_GEOCELLS}-geocell DEM mosaic export limit. Narrow the Active AOI."
                )
            })?;
            if cells.is_empty() {
                return Err("Selected AOI vector layer contains no valid polygons.".to_owned());
            }
            cells
        }
    };
    validate_dem_geocell_grid_span(&cells)?;
    cells.sort();
    Ok(cells)
}

fn build_stitched_dem_target(
    target: &EvalLayerTarget<GeoTiffExportKind>,
    stitched_dm: DemMosaicTarget,
    cells: &[GeocellCoord],
    ready_bands: &[BandInputSpec],
    description: String,
) -> Result<EvalLayerTarget<GeoTiffExportKind>, String> {
    let mut min_lat = i16::MAX;
    let mut max_lat = i16::MIN;
    let mut min_lon = i16::MAX;
    let mut max_lon = i16::MIN;
    for c in cells {
        min_lat = min_lat.min(c.lat_deg);
        max_lat = max_lat.max(c.lat_deg);
        min_lon = min_lon.min(c.lon_deg);
        max_lon = max_lon.max(c.lon_deg);
    }

    let mut finest_dx = f64::INFINITY;
    let mut finest_dy = f64::INFINITY;
    for band in ready_bands {
        if let FrameExportGeoref::Affine { pixel_affine, .. } =
            band.frame.export_georef(band.width(), band.height())
        {
            let bdx = pixel_affine[0].abs();
            let bdy = pixel_affine[4].abs();
            if bdx.is_finite() && bdx > 0.0 {
                finest_dx = finest_dx.min(bdx);
            }
            if bdy.is_finite() && bdy > 0.0 {
                finest_dy = finest_dy.min(bdy);
            }
        }
    }
    if !(finest_dx.is_finite() && finest_dy.is_finite() && finest_dx > 0.0 && finest_dy > 0.0) {
        return Err(
            "Ready DEM geocells lack a valid affine pixel resolution for stitching.".to_owned(),
        );
    }

    let west = f64::from(min_lon);
    let east = f64::from(max_lon) + 1.0;
    let south = f64::from(min_lat);
    let north = f64::from(max_lat) + 1.0;
    let width_f = ((east - west) / finest_dx).round();
    let height_f = ((north - south) / finest_dy).round();
    if !(width_f.is_finite()
        && height_f.is_finite()
        && width_f >= 1.0
        && height_f >= 1.0
        && width_f <= f64::from(u32::MAX)
        && height_f <= f64::from(u32::MAX))
    {
        return Err("Stitched DEM mosaic output grid dimensions overflowed.".to_owned());
    }
    let width = width_f as u32;
    let height = height_f as u32;
    let actual_dx = (east - west) / f64::from(width);
    let actual_dy = (north - south) / f64::from(height);
    // Align stitched pixel centers to the source COP-DEM `PixelIsPoint` lattice
    // (`(west + px * actual_dx, north - py * actual_dy)`) by placing the
    // `PixelIsArea` top-left corner at `(west - 0.5 * actual_dx, north + 0.5 * actual_dy)`,
    // matching the single-geocell fast path with zero 0.5 px shift or floor() jitter.
    let pixel_affine = [
        actual_dx,
        0.0,
        west - 0.5 * actual_dx,
        0.0,
        -actual_dy,
        north + 0.5 * actual_dy,
    ];
    let crs = CrsSpec::from_epsg(4326)
        .map_err(|e| format!("EPSG:4326 CRS unavailable for stitched DEM mosaic: {e}"))?;
    let frame = Arc::new(
        Frame::from_crs_pixel_affine(&crs, pixel_affine, width, height)
            .ok_or_else(|| "failed to build stitched DEM frame.".to_owned())?,
    );

    Ok(EvalLayerTarget {
        layer_id: target.layer_id,
        layer_name: target.layer_name.clone(),
        ctx: target.ctx.clone(),
        kind: GeoTiffExportKind::StitchedDemMosaic {
            target: stitched_dm,
            selected_cells: cells.to_vec(),
            frame,
            width,
            height,
            description,
        },
    })
}

fn resolve_export_plan(
    target: &EvalLayerTarget<GeoTiffExportKind>,
    bounds: GeoTiffExportBounds,
    aoi_table: Option<&FeatureTable>,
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
            let table = aoi_table.ok_or_else(|| {
                ExportPlanError::WithoutRect(
                    "Selected AOI vector layer is unavailable or contains no polygons.".to_owned(),
                )
            })?;
            let mask =
                ProjectedPolygonMask::from_table(table, frame, width, height).ok_or_else(|| {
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

fn catalog_scene_intersects_bounds(
    scene: &CatalogMosaicEvalScene,
    bounds: GeoTiffExportBounds,
    aoi_table: Option<&FeatureTable>,
    viewport_bbox: Option<[f64; 4]>,
) -> bool {
    let r = scene.spec.reference_input();
    match bounds {
        GeoTiffExportBounds::FullExtent => true,
        GeoTiffExportBounds::CurrentViewport => viewport_bbox
            .and_then(|bbox| viewport_bbox_to_pixel_rect(bbox, &r.frame, r.width(), r.height()))
            .is_some(),
        GeoTiffExportBounds::ActiveAoi(_) => aoi_table
            .and_then(|table| {
                ProjectedPolygonMask::from_table(table, &r.frame, r.width(), r.height())
            })
            .is_some(),
    }
}

fn resolve_catalog_mosaic_export_target(
    target: &EvalLayerTarget<GeoTiffExportKind>,
    mosaic: &CatalogMosaicEvalTarget,
    bounds: GeoTiffExportBounds,
    aoi_table: Option<&FeatureTable>,
    viewport_bbox: Option<[f64; 4]>,
) -> Result<EvalLayerTarget<GeoTiffExportKind>, String> {
    if matches!(bounds, GeoTiffExportBounds::FullExtent) {
        return Err(
            "Live catalog mosaics cannot be exported at Full Extent. Select an Active AOI inside one scene or zoom into a single scene and choose Current Viewport."
                .to_owned(),
        );
    }
    if matches!(bounds, GeoTiffExportBounds::CurrentViewport) && viewport_bbox.is_none() {
        return Err("Current viewport does not intersect the globe.".to_owned());
    }
    if matches!(bounds, GeoTiffExportBounds::ActiveAoi(_)) && aoi_table.is_none() {
        return Err("Selected AOI vector layer is unavailable or contains no polygons.".to_owned());
    }

    let matching_b: Vec<&CatalogMosaicEvalScene> = mosaic
        .scenes_b
        .iter()
        .filter(|s| catalog_scene_intersects_bounds(s, bounds, aoi_table, viewport_bbox))
        .collect();
    if matching_b.is_empty() {
        return Err(
            "No open catalog mosaic scenes intersect the selected export bounds.".to_owned(),
        );
    }
    if matching_b.len() > 1 {
        return Err(format!(
            "Multi-scene catalog mosaic GeoTIFF stitching ({} scenes) is not supported in v1.0. Switch to Single Pass mode or narrow the Active AOI / Current Viewport to a single scene.",
            matching_b.len()
        ));
    }
    let scene_b = matching_b[0];

    let kind = if mosaic.is_scalar_diff {
        let matching_a: Vec<&CatalogMosaicEvalScene> = mosaic
            .scenes_a
            .iter()
            .filter(|s| catalog_scene_intersects_bounds(s, bounds, aoi_table, viewport_bbox))
            .collect();
        if matching_a.is_empty() {
            return Err(
                "No open Epoch A catalog mosaic scenes intersect the selected export bounds."
                    .to_owned(),
            );
        }
        if matching_a.len() > 1 {
            return Err(format!(
                "Multi-scene catalog mosaic Epoch A GeoTIFF stitching ({} scenes) is not supported in v1.0. Switch to Single Pass mode or narrow bounds to a single scene.",
                matching_a.len()
            ));
        }
        let scene_a = matching_a[0];
        GeoTiffExportKind::TemporalDiff {
            epoch_a: Box::new(scene_a.spec.clone()),
            epoch_b: Box::new(scene_b.spec.clone()),
            diff_sign: mosaic.diff_sign,
            label_a: format!(
                "{} ({})",
                scene_a.provenance.date_label, scene_a.provenance.scene_id
            ),
            label_b: format!(
                "{} ({})",
                scene_b.provenance.date_label, scene_b.provenance.scene_id
            ),
        }
    } else {
        let mut spec_b = scene_b.spec.clone();
        if let ScalarEvalSpec::BandMath { formula_label, .. } = &mut spec_b {
            *formula_label = format!(
                "{formula_label} ({}, {})",
                scene_b.provenance.date_label, scene_b.provenance.scene_id
            );
        }
        GeoTiffExportKind::Single(Box::new(spec_b))
    };

    Ok(EvalLayerTarget {
        layer_id: target.layer_id,
        layer_name: target.layer_name.clone(),
        ctx: target.ctx.clone(),
        kind,
    })
}

enum ConcreteGeoTiffTarget<'a> {
    Borrowed(&'a EvalLayerTarget<GeoTiffExportKind>),
    Owned(Box<EvalLayerTarget<GeoTiffExportKind>>),
    DeferredDemMosaic {
        total_cells: usize,
        first_coord: GeocellCoord,
        unopened_count: usize,
    },
}

impl ConcreteGeoTiffTarget<'_> {
    fn as_ready(&self) -> Option<&EvalLayerTarget<GeoTiffExportKind>> {
        match self {
            Self::Borrowed(t) => Some(t),
            Self::Owned(t) => Some(t.as_ref()),
            Self::DeferredDemMosaic { .. } => None,
        }
    }
}

struct TargetResolveError {
    description_override: Option<String>,
    message: String,
}

/// Resolve virtual mosaic targets (`DemMosaic` / `CatalogMosaic`) into a
/// concrete single-grid, stitched multi-geocell DEM, or temporal-diff
/// [`EvalLayerTarget`] without recursion.
///
/// When `cancel` is `None` (UI-thread preview), unopened `DemMosaic` geocells
/// yield [`ConcreteGeoTiffTarget::DeferredDemMosaic`]; when `Some(cancel)`
/// (off-UI-thread export job), it opens all non-ocean geocells via
/// `DemMosaicTarget::resolve_geocell`.
fn resolve_geotiff_concrete_target<'a>(
    target: &'a EvalLayerTarget<GeoTiffExportKind>,
    bounds: GeoTiffExportBounds,
    aoi_table: Option<&FeatureTable>,
    viewport_bbox: Option<[f64; 4]>,
    cancel: Option<&CancelToken>,
) -> Result<ConcreteGeoTiffTarget<'a>, TargetResolveError> {
    match &target.kind {
        GeoTiffExportKind::Single(_)
        | GeoTiffExportKind::TemporalDiff { .. }
        | GeoTiffExportKind::StitchedDemMosaic { .. } => {
            Ok(ConcreteGeoTiffTarget::Borrowed(target))
        }
        GeoTiffExportKind::DemMosaic(dm) => {
            let cells = resolve_dem_mosaic_geocells(bounds, aoi_table, viewport_bbox).map_err(
                |message| TargetResolveError {
                    description_override: None,
                    message,
                },
            )?;
            if cells.len() == 1 {
                let coord = cells[0];
                let description_with_coord =
                    format!("{} [{}]", target.kind.description(), coord.short_label());
                let ocean_err = || TargetResolveError {
                    description_override: Some(description_with_coord.clone()),
                    message: format!(
                        "Geocell {} has no COP-DEM land coverage (ocean / HTTP 404).",
                        coord.short_label()
                    ),
                };
                if dm.negative_ocean.contains(&coord) {
                    return Err(ocean_err());
                }
                let band = if let Some(open) = dm.open_geocells.get(&coord) {
                    open.clone()
                } else if let Some(cancel) = cancel {
                    dm.resolve_geocell(&target.ctx, coord, cancel)
                        .map_err(|message| TargetResolveError {
                            description_override: Some(description_with_coord.clone()),
                            message,
                        })?
                        .ok_or_else(ocean_err)?
                } else {
                    return Ok(ConcreteGeoTiffTarget::DeferredDemMosaic {
                        total_cells: 1,
                        first_coord: coord,
                        unopened_count: 1,
                    });
                };
                return Ok(ConcreteGeoTiffTarget::Owned(Box::new(EvalLayerTarget {
                    layer_id: target.layer_id,
                    layer_name: target.layer_name.clone(),
                    ctx: target.ctx.clone(),
                    kind: GeoTiffExportKind::Single(Box::new(ScalarEvalSpec::Single {
                        input: band,
                        band_label: description_with_coord,
                    })),
                })));
            }

            // Multi-geocell (`2..=16`) stitched export path.
            let description = format!("{} [{} geocells]", target.kind.description(), cells.len());
            let non_ocean: Vec<GeocellCoord> = cells
                .iter()
                .copied()
                .filter(|c| !dm.negative_ocean.contains(c))
                .collect();
            if non_ocean.is_empty() {
                return Err(TargetResolveError {
                    description_override: Some(description),
                    message: format!(
                        "All {} selected geocells have no COP-DEM land coverage (ocean / HTTP 404).",
                        cells.len()
                    ),
                });
            }

            let Some(cancel) = cancel else {
                let mut ready_bands = Vec::with_capacity(non_ocean.len());
                let mut unopened_count = 0usize;
                for coord in &non_ocean {
                    if let Some(open) = dm.open_geocells.get(coord) {
                        ready_bands.push(open.clone());
                    } else {
                        unopened_count += 1;
                    }
                }
                if unopened_count > 0 {
                    return Ok(ConcreteGeoTiffTarget::DeferredDemMosaic {
                        total_cells: cells.len(),
                        first_coord: cells[0],
                        unopened_count,
                    });
                }
                let stitched = build_stitched_dem_target(
                    target,
                    dm.clone(),
                    &cells,
                    &ready_bands,
                    description.clone(),
                )
                .map_err(|message| TargetResolveError {
                    description_override: Some(description),
                    message,
                })?;
                return Ok(ConcreteGeoTiffTarget::Owned(Box::new(stitched)));
            };

            let mut stitched_dm = dm.clone();
            let mut ready_bands = Vec::with_capacity(non_ocean.len());
            for coord in non_ocean {
                if cancel.is_cancelled() {
                    return Err(TargetResolveError {
                        description_override: Some(description),
                        message: "cancelled".to_owned(),
                    });
                }
                if let Some(open) = stitched_dm.open_geocells.get(&coord) {
                    ready_bands.push(open.clone());
                } else {
                    match stitched_dm.resolve_geocell(&target.ctx, coord, cancel) {
                        Ok(Some(band)) => {
                            stitched_dm.open_geocells.insert(coord, band.clone());
                            ready_bands.push(band);
                        }
                        Ok(None) => {
                            stitched_dm.negative_ocean.insert(coord);
                        }
                        Err(message) => {
                            return Err(TargetResolveError {
                                description_override: Some(description),
                                message,
                            });
                        }
                    }
                }
            }
            if ready_bands.is_empty() {
                return Err(TargetResolveError {
                    description_override: Some(description),
                    message: format!(
                        "All {} selected geocells have no COP-DEM land coverage (ocean / HTTP 404).",
                        cells.len()
                    ),
                });
            }
            let stitched = build_stitched_dem_target(
                target,
                stitched_dm,
                &cells,
                &ready_bands,
                description.clone(),
            )
            .map_err(|message| TargetResolveError {
                description_override: Some(description),
                message,
            })?;
            Ok(ConcreteGeoTiffTarget::Owned(Box::new(stitched)))
        }
        GeoTiffExportKind::CatalogMosaic(mosaic) => {
            resolve_catalog_mosaic_export_target(target, mosaic, bounds, aoi_table, viewport_bbox)
                .map(|resolved| ConcreteGeoTiffTarget::Owned(Box::new(resolved)))
                .map_err(|message| TargetResolveError {
                    description_override: None,
                    message,
                })
        }
    }
}

fn unresolved_preview_crs_label(kind: &GeoTiffExportKind) -> String {
    match kind {
        GeoTiffExportKind::DemMosaic(_) | GeoTiffExportKind::StitchedDemMosaic { .. } => {
            "EPSG:4326".to_owned()
        }
        GeoTiffExportKind::CatalogMosaic(mosaic) => mosaic
            .scenes_b
            .first()
            .map_or_else(|| "Unknown".to_owned(), |s| s.spec.crs_label()),
        _ => "Unknown".to_owned(),
    }
}

/// Build an upfront presentation preview (dimensions, estimated Float32 bytes,
/// CRS/PRJ note, warnings, or blocking guardrail errors) before saving.
pub(crate) fn preview_geotiff_export(
    target: &EvalLayerTarget<GeoTiffExportKind>,
    bounds: GeoTiffExportBounds,
    aoi_table: Option<&FeatureTable>,
    viewport_bbox: Option<[f64; 4]>,
) -> GeoTiffExportPreview {
    let concrete =
        match resolve_geotiff_concrete_target(target, bounds, aoi_table, viewport_bbox, None) {
            Ok(ConcreteGeoTiffTarget::DeferredDemMosaic {
                total_cells,
                first_coord,
                unopened_count,
            }) => {
                let (description, warning) = if total_cells == 1 {
                    (
                        format!(
                            "{} [{}]",
                            target.kind.description(),
                            first_coord.short_label()
                        ),
                        format!(
                            "Geocell {} is not yet loaded and will be streamed on export.",
                            first_coord.short_label()
                        ),
                    )
                } else if unopened_count == total_cells {
                    (
                        format!("{} [{total_cells} geocells]", target.kind.description()),
                        format!("{total_cells} geocells will be streamed and stitched on export."),
                    )
                } else {
                    (
                        format!("{} [{total_cells} geocells]", target.kind.description()),
                        format!(
                            "{unopened_count} of {total_cells} geocells will be streamed and stitched on export."
                        ),
                    )
                };
                return GeoTiffExportPreview {
                    layer_id: target.layer_id,
                    layer_name: target.layer_name.clone(),
                    description,
                    crs_label: "EPSG:4326".to_owned(),
                    is_remote: true,
                    will_write_prj: false,
                    output_width: 0,
                    output_height: 0,
                    estimated_uncompressed_bytes: 0,
                    deferred_dimensions: true,
                    guardrail_warning: Some(warning),
                    blocking_error: None,
                };
            }
            Ok(resolved) => resolved,
            Err(err) => {
                return GeoTiffExportPreview {
                    layer_id: target.layer_id,
                    layer_name: target.layer_name.clone(),
                    description: err
                        .description_override
                        .unwrap_or_else(|| target.kind.description()),
                    crs_label: unresolved_preview_crs_label(&target.kind),
                    is_remote: target.is_remote(),
                    will_write_prj: false,
                    output_width: 0,
                    output_height: 0,
                    estimated_uncompressed_bytes: 0,
                    deferred_dimensions: false,
                    guardrail_warning: None,
                    blocking_error: Some(err.message),
                };
            }
        };
    let Some(target) = concrete.as_ready() else {
        unreachable!("DeferredDemMosaic handled above");
    };

    let is_remote = target.is_remote();
    let description = target.kind.description();
    let (crs_label, will_write_prj) = match target.export_georef() {
        Some(FrameExportGeoref::Affine { crs, .. }) => {
            (crs.label().to_owned(), crs.companion_wkt().is_some())
        }
        Some(FrameExportGeoref::DenseTieGrid { label }) => (label, false),
        None => ("Unknown".to_owned(), false),
    };

    match resolve_export_plan(target, bounds, aoi_table, viewport_bbox) {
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
    target: &EvalLayerTarget<GeoTiffExportKind>,
    output_path: &Path,
    bounds: GeoTiffExportBounds,
    compression_choice: GeoTiffCompressionChoice,
    aoi_table: Option<&FeatureTable>,
    viewport_bbox: Option<[f64; 4]>,
    cancel: &CancelToken,
    mut on_progress: impl FnMut(GeoTiffExportProgress),
) -> Result<GeoTiffExportOutcome, String> {
    if cancel.is_cancelled() {
        return Err("cancelled".to_owned());
    }
    let concrete =
        resolve_geotiff_concrete_target(target, bounds, aoi_table, viewport_bbox, Some(cancel))
            .map_err(|err| err.message)?;
    let Some(target) = concrete.as_ready() else {
        return Err("DEM mosaic geocell could not be resolved for export.".to_owned());
    };

    let plan = resolve_export_plan(target, bounds, aoi_table, viewport_bbox)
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

    let rows_per_strip = compute_export_rows_per_strip(plan.rect.width);
    let spec = Float32GeoTiffSpec {
        width: plan.rect.width,
        height: plan.rect.height,
        rows_per_strip,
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

    let (mut spec_primary, mut spec_epoch_a, diff_sign) = match target.kind.clone() {
        GeoTiffExportKind::Single(s) => (
            PreparedScalarEvaluator::new(*s, Arc::clone(&out_frame), out_w_full, out_h_full, true),
            None,
            veldmap_core::expr::DiffSign::PostMinusPre,
        ),
        GeoTiffExportKind::TemporalDiff {
            epoch_a,
            epoch_b,
            diff_sign,
            ..
        } => (
            PreparedScalarEvaluator::new(
                *epoch_b,
                Arc::clone(&out_frame),
                out_w_full,
                out_h_full,
                true,
            ),
            Some(PreparedScalarEvaluator::new(
                *epoch_a, out_frame, out_w_full, out_h_full, false,
            )),
            diff_sign,
        ),
        GeoTiffExportKind::StitchedDemMosaic {
            target: dm_target,
            selected_cells,
            ..
        } => (
            PreparedScalarEvaluator::for_dem_mosaic(
                dm_target,
                &selected_cells,
                Arc::clone(&out_frame),
                out_w_full,
                out_h_full,
            ),
            None,
            veldmap_core::expr::DiffSign::PostMinusPre,
        ),
        GeoTiffExportKind::DemMosaic(_) | GeoTiffExportKind::CatalogMosaic(_) => {
            return Err("Unresolved mosaic export target.".to_owned());
        }
    };

    let local_retain_per_eval = if target.is_remote() {
        0
    } else if spec_epoch_a.is_some() {
        LOCAL_EXPORT_TILE_ROW_RETAIN_BYTES / 2
    } else {
        LOCAL_EXPORT_TILE_ROW_RETAIN_BYTES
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

                spec_primary.update_for_strip_slice(
                    &target.ctx,
                    slice_rect,
                    strip_y0,
                    local_retain_per_eval,
                    ChunkCachePolicy::ReadOnly,
                    &decode_ctx,
                )?;
                if let Some(epoch_a) = spec_epoch_a.as_mut() {
                    epoch_a.update_for_strip_slice(
                        &target.ctx,
                        slice_rect,
                        strip_y0,
                        local_retain_per_eval,
                        ChunkCachePolicy::ReadOnly,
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
                        let outcome_b = spec_primary.eval_pixel((px, py), &mut scratch_b);
                        let final_outcome = match (spec_epoch_a.as_mut(), outcome_b) {
                            (Some(epoch_a), EvalPixelOutcome::Value(_)) => {
                                let outcome_a = epoch_a.eval_pixel((px, py), &mut scratch_a);
                                eval_temporal_delta(outcome_a, outcome_b, diff_sign)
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
        target: Box<EvalLayerTarget<GeoTiffExportKind>>,
        output_path: PathBuf,
        bounds: GeoTiffExportBounds,
        compression: GeoTiffCompressionChoice,
        aoi_table: Option<Arc<FeatureTable>>,
        viewport_bbox: Option<[f64; 4]>,
    },
}

/// Dedicated off-UI-thread Float32 GeoTIFF export controller owned by
/// `SceneState` so shutdown cancels in Phase 1 and joins in Phase 3 strictly
/// before `NetContext::shutdown()`.
pub(crate) struct GeoTiffExportController {
    jobs: JobController<ExportCmd, GeoTiffExportProgress, GeoTiffExportOutcome>,
    last_outcome: Option<Result<GeoTiffExportOutcome, String>>,
}

impl GeoTiffExportController {
    pub(crate) fn new(wakeup: Wakeup, shutdown: CancelToken) -> Self {
        let jobs = JobController::spawn(
            "veldmap-geotiff-export",
            wakeup,
            shutdown,
            |cmd, cancel, on_progress| match cmd {
                ExportCmd::Run {
                    target,
                    output_path,
                    bounds,
                    compression,
                    aoi_table,
                    viewport_bbox,
                } => run_geotiff_export_job(
                    &target,
                    &output_path,
                    bounds,
                    compression,
                    aoi_table.as_deref(),
                    viewport_bbox,
                    cancel,
                    on_progress,
                ),
            },
        );
        Self {
            jobs,
            last_outcome: None,
        }
    }

    pub(crate) fn progress(&self) -> Option<&GeoTiffExportProgress> {
        self.jobs.progress()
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
        target: EvalLayerTarget<GeoTiffExportKind>,
        output_path: PathBuf,
        bounds: GeoTiffExportBounds,
        compression: GeoTiffCompressionChoice,
        aoi_table: Option<Arc<FeatureTable>>,
        viewport_bbox: Option<[f64; 4]>,
    ) -> Result<(), String> {
        let initial_progress = GeoTiffExportProgress {
            layer_name: target.layer_name.clone(),
            completed_strips: 0,
            total_strips: 1,
            width: 0,
            height: 0,
        };
        self.jobs
            .start(
                ExportCmd::Run {
                    target: Box::new(target),
                    output_path,
                    bounds,
                    compression,
                    aoi_table,
                    viewport_bbox,
                },
                initial_progress,
            )
            .map_err(|()| "GeoTIFF export worker is shut down".to_owned())?;
        self.last_outcome = None;
        Ok(())
    }

    /// Cancel any active GeoTIFF export job immediately.
    pub(crate) fn cancel(&mut self) {
        self.jobs.cancel();
    }

    /// Drain worker progress and completion events. Returns `(changed, completed_outcome)`.
    pub(crate) fn poll(&mut self) -> (bool, Option<Result<GeoTiffExportOutcome, String>>) {
        let poll = self.jobs.poll();
        let mut completed = None;
        if let Some((_job_id, outcome)) = poll.finished
            && !matches!(&outcome, Err(msg) if msg == "cancelled")
        {
            self.last_outcome = Some(outcome.clone());
            completed = Some(outcome);
        }
        (poll.changed, completed)
    }

    /// Phase 1 shutdown: cancel any active export and close the command channel.
    pub(crate) fn begin_shutdown(&mut self) {
        self.jobs.begin_shutdown();
    }

    /// Phase 3 shutdown: deterministically join the export worker thread
    /// strictly before `NetContext::shutdown()`.
    pub(crate) fn join(&mut self) {
        self.jobs.join();
    }
}

#[cfg(test)]
#[path = "geotiff_tests.rs"]
mod tests;
