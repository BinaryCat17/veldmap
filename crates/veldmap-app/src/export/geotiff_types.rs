//! Pure presentation DTOs for the Float32 GeoTIFF export modal and progress
//! reporting.
//!
//! Kept strictly free of `veldmap_raster`, `veldmap_net`, `veldmap_storage`,
//! `wgpu`, and worker types so `ui/export_geotiff.rs` stays purely
//! presentation-only.

use std::path::PathBuf;

use crate::layers::LayerId;
use crate::vectors::VectorLayerId;

/// Compression preset selectable in the Export GeoTIFF modal.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) enum GeoTiffCompressionChoice {
    /// Adobe Deflate (`Compression = 8`) + `Predictor = 3` (maximum GIS
    /// compatibility: GDAL, QGIS, ArcGIS, `rasterio`).
    #[default]
    DeflatePredictor3,
    /// Zstandard (`Compression = 50000`) + `Predictor = 3` (faster & smaller
    /// in modern GDAL/QGIS).
    ZstdPredictor3,
    /// Uncompressed IEEE-754 Float32 strips (`Compression = 1`).
    Uncompressed,
}

impl GeoTiffCompressionChoice {
    pub(crate) const ALL: [Self; 3] = [
        Self::DeflatePredictor3,
        Self::ZstdPredictor3,
        Self::Uncompressed,
    ];

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::DeflatePredictor3 => "Deflate + Predictor 3 (Default, QGIS/GDAL)",
            Self::ZstdPredictor3 => "ZSTD + Predictor 3 (Compact)",
            Self::Uncompressed => "Uncompressed Float32",
        }
    }
}

/// Output spatial clipping mode for Float32 GeoTIFF export.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum GeoTiffExportBounds {
    /// Clip output extent and mask outside pixels to `NaN` using a loaded
    /// polygon GeoJSON AOI layer.
    ActiveAoi(VectorLayerId),
    /// Clip output extent to the current visible globe viewport.
    CurrentViewport,
    /// Export the entire raster extent (explicit user opt-in).
    FullExtent,
}

/// Live pre-flight preview computed before the user chooses a save path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct GeoTiffExportPreview {
    pub(crate) layer_id: LayerId,
    pub(crate) layer_name: String,
    pub(crate) description: String,
    pub(crate) crs_label: String,
    pub(crate) is_remote: bool,
    pub(crate) will_write_prj: bool,
    pub(crate) output_width: u32,
    pub(crate) output_height: u32,
    pub(crate) estimated_uncompressed_bytes: u64,
    /// True when the single-geocell dimensions are resolved lazily during the
    /// background export stream (e.g. an unopened `DemMosaic` geocell).
    pub(crate) deferred_dimensions: bool,
    pub(crate) guardrail_warning: Option<String>,
    pub(crate) blocking_error: Option<String>,
}

impl GeoTiffExportPreview {
    pub(crate) fn can_export(&self) -> bool {
        self.blocking_error.is_none()
            && (self.deferred_dimensions || (self.output_width > 0 && self.output_height > 0))
    }
}

/// Live strip-level progress emitted by the background export worker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct GeoTiffExportProgress {
    pub(crate) layer_name: String,
    pub(crate) completed_strips: u32,
    pub(crate) total_strips: u32,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

impl GeoTiffExportProgress {
    pub(crate) fn fraction(&self) -> f32 {
        if self.total_strips == 0 {
            0.0
        } else {
            (self.completed_strips as f32 / self.total_strips as f32).clamp(0.0, 1.0)
        }
    }
}

/// Completed Float32 GeoTIFF export summary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct GeoTiffExportOutcome {
    pub(crate) path: PathBuf,
    pub(crate) prj_path: Option<PathBuf>,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) valid_pixels: u64,
    pub(crate) nodata_pixels: u64,
}

/// Lightweight selectable layer option for the Export GeoTIFF modal dropdown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct GeoTiffLayerOption {
    pub(crate) id: LayerId,
    pub(crate) name: String,
}

/// Lightweight selectable polygon AOI option for the Export GeoTIFF modal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct GeoTiffAoiOption {
    pub(crate) id: VectorLayerId,
    pub(crate) name: String,
    pub(crate) polygon_count: usize,
}
