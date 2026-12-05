//! Cartographic PNG export (quick viewport overlay & printable framed map
//! templates rendered off the UI thread via `skrifa` + bundled DejaVu Sans /
//! Sans Mono and [`veldmap_raster::encode_png_rgba8`]) and off-UI-thread
//! streaming Float32 GeoTIFF export.

mod font;
mod geotiff;
mod geotiff_types;
mod png;
mod png_types;

pub(crate) use geotiff::{GeoTiffExportController, preview_geotiff_export};
pub(crate) use geotiff_types::{
    GeoTiffCompressionChoice, GeoTiffExportBounds, GeoTiffExportOutcome, GeoTiffExportPreview,
    GeoTiffExportProgress,
};
pub(crate) use png::{composite_cartographic_export, preflight_png_export_bounds};
pub(crate) use png_types::{
    CartographicExportOptions, CartographicOverlaySpec, ExportCrsProvenance, ExportKpiColumn,
    ExportKpiTable, ExportLegend, ExportLegendSwatch, ExportMapLayout, ExportScaleFactor,
    ExportSwipeDivider, ExportVectorLabel, MAX_EXPORT_KPI_ROWS, MAX_EXPORT_LEGEND_SWATCHES,
    MAX_EXPORT_VECTOR_LABELS, PendingPngExport,
};
