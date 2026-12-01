//! Presentation-safe DTOs, enums, and results for `veldmap-app::analytics`.
//!
//! Kept strictly free of `veldmap-raster`, `veldmap-net`, `veldmap-storage`,
//! worker, and rendering types so `crate::ui::analytics` can consume read-only
//! snapshots while honoring the presentation-only `ui/` architecture boundary.

use veldmap_core::geo::GeoJsonGeometry;

use crate::layers::LayerId;

/// Active analytical workflow mode inside the Analytics panel.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum AnalyticsMode {
    /// Single-pixel 1D temporal time-series (or static single-pixel evaluation)
    /// driven by clicking the globe.
    #[default]
    PixelSeries,
    /// Multi-polygon AOI zonal statistics (single-epoch distribution or
    /// multi-epoch temporal series) over a GeoJSON or drawn polygon layer.
    ZonalAoi,
}

/// Quantitative metric evaluated during analytics scans.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum AnalyticsMetric {
    /// Native band or Band Math formula value (e.g. Elevation, NDVI, reflectance).
    #[default]
    Default,
    /// Horn 3×3 terrain slope in degrees (`0°–90°`), normalized to metres via
    /// vertical-unit metadata (`4099`/`4096`/`GDAL_METADATA UNITTYPE`/STAC `unit`).
    SlopeDeg,
}

impl AnalyticsMetric {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Default => "Value / Elevation",
            Self::SlopeDeg => "Slope (°)",
        }
    }
}

/// Spatial pixel weighting mode for zonal statistics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum WeightMode {
    /// Equal weight (`w = 1.0`) per pixel — standard for equal-area and UTM
    /// projected grids.
    #[default]
    Unweighted,
    /// Geographic latitude-cosine area weighting (`w = cos(lat)`), compensating
    /// for meridian convergence on geographic (`EPSG:4326`) rasters.
    CosLat,
}

impl WeightMode {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Unweighted => "Unweighted",
            Self::CosLat => "cos(lat)",
        }
    }

    pub(crate) const fn csv_code(self) -> &'static str {
        match self {
            Self::Unweighted => "unweighted",
            Self::CosLat => "cos_lat",
        }
    }
}

/// Explicit row status distinguishing valid analytical values from `QA`
/// masking, nodata/uncovered pixels, and partial remote fetch failures.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EpochRowStatus {
    /// At least one valid unmasked sample contributed to the row.
    Ok,
    /// Pixel or entire polygon was excluded by the active `QA` mask
    /// (`valid_px == 0 && qa_masked_px > 0`).
    QaMasked,
    /// Pixel or polygon had no valid data (nodata or outside raster footprint).
    Nodata,
    /// Remote epoch failed to open or fetch after retry (partial-failure row).
    Failed,
}

impl EpochRowStatus {
    pub(crate) const fn csv_code(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::QaMasked => "qa_masked",
            Self::Nodata => "nodata",
            Self::Failed => "failed",
        }
    }

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Ok => "OK",
            Self::QaMasked => "QA masked",
            Self::Nodata => "NoData",
            Self::Failed => "Failed",
        }
    }
}

/// Live progress state emitted from the background analytics worker.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct AnalyticsProgress {
    pub(crate) completed_epochs: usize,
    pub(crate) total_epochs: usize,
    pub(crate) completed_chunks: usize,
    pub(crate) total_chunks: usize,
    pub(crate) current_label: String,
}

impl AnalyticsProgress {
    /// Normalized progress fraction in `0.0..=1.0`.
    pub(crate) fn fraction(&self) -> f32 {
        if self.total_epochs == 0 {
            return 0.0;
        }
        let epoch_sub = if self.total_chunks > 0 {
            (self.completed_chunks.min(self.total_chunks) as f32) / (self.total_chunks as f32)
        } else {
            0.0
        };
        let done = (self.completed_epochs as f32) + epoch_sub;
        (done / (self.total_epochs as f32)).clamp(0.0, 1.0)
    }
}

/// One epoch observation in a 1D single-pixel time-series.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PixelEpochPoint {
    pub(crate) epoch_index: usize,
    pub(crate) date_label: String,
    pub(crate) timestamp_utc: String,
    pub(crate) scene_id: Option<String>,
    pub(crate) status: EpochRowStatus,
    pub(crate) value: Option<f64>,
    pub(crate) qa_value: Option<u32>,
    pub(crate) qa_label: Option<String>,
    pub(crate) cloud_cover: Option<f32>,
    pub(crate) error: Option<String>,
}

/// Completed (or partial-failure-resilient) 1D pixel time-series result.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PixelSeriesResult {
    pub(crate) layer_id: LayerId,
    pub(crate) layer_name: String,
    pub(crate) formula_or_band: String,
    pub(crate) unit: Option<String>,
    pub(crate) crs: String,
    pub(crate) qa_mask_bits: Option<u32>,
    pub(crate) lat_deg: f64,
    pub(crate) lon_deg: f64,
    pub(crate) points: Vec<PixelEpochPoint>,
}

/// Aggregated quantitative zonal statistics for one polygon in one epoch.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct PolygonZonalStats {
    pub(crate) valid_px: u64,
    pub(crate) qa_masked_px: u64,
    pub(crate) nodata_px: u64,
    pub(crate) area_m2: f64,
    pub(crate) quantiles_approx: bool,
    pub(crate) mean: Option<f64>,
    pub(crate) median: Option<f64>,
    /// Population standard deviation (`sqrt(m2 / sum_w)`, matching GDAL/QGIS).
    pub(crate) std_dev: Option<f64>,
    pub(crate) min: Option<f64>,
    pub(crate) max: Option<f64>,
    pub(crate) p10: Option<f64>,
    pub(crate) p25: Option<f64>,
    pub(crate) p75: Option<f64>,
    pub(crate) p90: Option<f64>,
}

/// Metadata & geometry for one resolved polygon feature inside an AOI layer.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct AoiPolygonInfo {
    /// Dense 0-based index into [`ZonalSeriesResult::polygons`].
    pub(crate) polygon_index: usize,
    /// Original 0-based row index inside the source `FeatureTable` so
    /// per-feature choropleth overrides and `FeatureRef` selections stay
    /// row-aligned on mixed-geometry or null-row `.gpkg`/`.shp` layers.
    pub(crate) feature_row_index: usize,
    pub(crate) id: String,
    pub(crate) name: String,
    /// Exact WGS84 Karney geodesic area in square metres.
    pub(crate) area_m2: f64,
    /// Optional source-CRS planar shoelace area in square metres (when the
    /// vector layer has a projected CRS with linear units).
    pub(crate) planar_area_m2: Option<f64>,
    pub(crate) geometry: GeoJsonGeometry,
}

/// One `(polygon, epoch)` zonal statistics observation.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PolygonEpochRow {
    pub(crate) polygon_index: usize,
    pub(crate) polygon_id: String,
    pub(crate) polygon_name: String,
    pub(crate) epoch_index: usize,
    pub(crate) date_label: String,
    pub(crate) timestamp_utc: String,
    pub(crate) scene_id: Option<String>,
    pub(crate) status: EpochRowStatus,
    pub(crate) stats: PolygonZonalStats,
    pub(crate) error: Option<String>,
}

/// Epoch header metadata for a zonal result (`(epoch_index, date_label, timestamp_utc)`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ZonalEpochInfo {
    pub(crate) epoch_index: usize,
    pub(crate) date_label: String,
    pub(crate) timestamp_utc: String,
}

/// One polygon's summary value for a secondary joined native-grid metric,
/// keyed by original `feature_row_index` for exact alignment across multi-layer
/// zonal passes.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SecondaryMetricPolygonRow {
    pub(crate) polygon_index: usize,
    pub(crate) feature_row_index: usize,
    pub(crate) status: EpochRowStatus,
    pub(crate) stats: PolygonZonalStats,
    pub(crate) error: Option<String>,
}

/// Independent secondary native-grid metric pass joined onto
/// [`ZonalSeriesResult`] by `feature_row_index` (e.g. `COP-DEM GLO-30`
/// `Slope (°)` with `WeightMode::CosLat` joined onto Forestry optical `dNBR`).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SecondaryZonalMetric {
    pub(crate) layer_id: Option<LayerId>,
    pub(crate) layer_name: String,
    pub(crate) metric_label: String,
    pub(crate) unit: Option<String>,
    pub(crate) crs: String,
    pub(crate) weighting: WeightMode,
    /// Non-`None` when the secondary layer was missing or failed independently
    /// while the primary metric pass ran.
    pub(crate) error: Option<String>,
    pub(crate) rows: Vec<SecondaryMetricPolygonRow>,
}

/// Secondary native-grid zonal pass requested alongside a primary AOI zonal
/// scan (e.g. `COP-DEM GLO-30` `Slope (°)` with `WeightMode::CosLat` joined
/// onto Forestry optical `dNBR` strictly by `feature_row_index`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SecondaryZonalRequest {
    /// Target raster layer ID, or `None` when the secondary layer is not
    /// currently loaded (recorded as an independent missing-metric note so
    /// the primary pass still runs).
    pub(crate) layer_id: Option<LayerId>,
    pub(crate) fallback_layer_name: String,
    pub(crate) metric: AnalyticsMetric,
    pub(crate) metric_label: String,
    pub(crate) unit: Option<String>,
    pub(crate) weighting: WeightMode,
    pub(crate) missing_reason: String,
}

impl SecondaryZonalRequest {
    /// Standard Forestry secondary `COP-DEM GLO-30` `Slope (°)`
    /// (`WeightMode::CosLat`) pass.
    pub(crate) fn dem_slope(layer_id: Option<LayerId>) -> Self {
        Self {
            layer_id,
            fallback_layer_name: "COP-DEM GLO-30".to_owned(),
            metric: AnalyticsMetric::SlopeDeg,
            metric_label: "Slope".to_owned(),
            unit: Some("°".to_owned()),
            weighting: WeightMode::CosLat,
            missing_reason:
                "No DEM layer loaded — enable COP-DEM 30 m or open a local DEM to include stand slope."
                    .to_owned(),
        }
    }
}

/// Completed multi-polygon AOI zonal statistics / temporal series result.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ZonalSeriesResult {
    pub(crate) layer_id: LayerId,
    pub(crate) layer_name: String,
    pub(crate) aoi_name: String,
    pub(crate) formula_or_band: String,
    pub(crate) unit: Option<String>,
    pub(crate) crs: String,
    pub(crate) qa_mask_bits: Option<u32>,
    pub(crate) weighting: WeightMode,
    pub(crate) polygons: Vec<AoiPolygonInfo>,
    pub(crate) epochs: Vec<ZonalEpochInfo>,
    pub(crate) rows: Vec<PolygonEpochRow>,
    /// Optional joined secondary native-grid metrics (empty for standard
    /// single-layer zonal scans).
    pub(crate) secondary_metrics: Vec<SecondaryZonalMetric>,
}

/// Unified analytics output payload.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum AnalyticsResult {
    Pixel(PixelSeriesResult),
    Zonal(ZonalSeriesResult),
}
