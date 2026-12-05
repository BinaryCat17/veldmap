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

/// Temporal evaluation scope for AOI Zonal statistics on multi-epoch /
/// live catalog layers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ZonalTemporalScope {
    /// Evaluate only the currently active date / trailing composite (or active
    /// Compare `Δ` diff), reusing already-open scenes and warm cache.
    #[default]
    CurrentDate,
    /// Discover and evaluate a chronological multi-pass time series over the
    /// selected [`SeriesRangePreset`] window.
    TimeSeries,
}

/// Bounded lookback window preset for multi-pass temporal analytics (`AOI Zonal`
/// `Time Series` mode and `1D Pixel` time series).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum SeriesRangePreset {
    Days30,
    #[default]
    Days90,
    Months6,
    Year1,
}

impl SeriesRangePreset {
    pub(crate) const ALL: [Self; 4] = [Self::Days30, Self::Days90, Self::Months6, Self::Year1];

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Days30 => "30d",
            Self::Days90 => "90d",
            Self::Months6 => "6M",
            Self::Year1 => "1Y",
        }
    }

    pub(crate) const fn lookback_days(self) -> i64 {
        match self {
            Self::Days30 => 30,
            Self::Days90 => 90,
            Self::Months6 => 180,
            Self::Year1 => 365,
        }
    }

    pub(crate) const fn max_epochs(self) -> usize {
        match self {
            Self::Days30 => 8,
            Self::Days90 => 14,
            Self::Months6 => 20,
            Self::Year1 => 24,
        }
    }

    pub(crate) const fn summary_label(self) -> &'static str {
        match self {
            Self::Days30 => "Last 30 days (up to 8 passes)",
            Self::Days90 => "Last 90 days (up to 14 passes)",
            Self::Months6 => "Last 6 months (up to 20 passes)",
            Self::Year1 => "Last 12 months (up to 24 passes)",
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
            Self::Unweighted => "Uniform (per pixel)",
            Self::CosLat => "Area-weighted",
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

/// Execution phase for live analytics progress reporting.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum AnalyticsPhase {
    /// Discovering catalog acquisition passes (`0%..10%` of a multi-phase bar).
    Discovering,
    /// Batch-hydrating item asset metadata (`10%..15%` of a multi-phase bar).
    Hydrating,
    /// Sampling raster chunks/pixels (`15%..100%` multi-phase, or `0%..100%` single-phase).
    #[default]
    Sampling,
}

const PHASE_DISCOVER_END: f32 = 0.10;
const PHASE_HYDRATE_END: f32 = 0.15;

/// Live progress state emitted from the background analytics worker.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct AnalyticsProgress {
    pub(crate) phase: AnalyticsPhase,
    /// `true` when this job performs catalog discovery/hydration before
    /// sampling so [`Self::fraction`] allocates fixed non-overlapping phase
    /// bands (`0..10%`, `10..15%`, `15..100%`).
    pub(crate) multi_phase: bool,
    pub(crate) completed_epochs: usize,
    pub(crate) total_epochs: usize,
    pub(crate) completed_chunks: usize,
    pub(crate) total_chunks: usize,
    pub(crate) current_label: String,
    /// Explicit composite progress fraction in `0.0..=1.0` for multi-pass joins,
    /// avoiding synthetic permille chunk counts.
    fraction_override: Option<f32>,
    /// Explicit primary headline override for multi-pass joins so nested passes
    /// never duplicate `"Sampling pass 1/2 · Pass 1/2..."`.
    headline_override: Option<String>,
    /// Explicit secondary detail line override preserving the active inner
    /// pass's honest chunk/query detail.
    detail_override: Option<String>,
    /// Monotonic high-water floor in `0.0..=1.0` ensuring [`Self::fraction`]
    /// never regresses across phases or multi-tile groups.
    pub(crate) min_fraction: f32,
}

impl AnalyticsProgress {
    /// Construct a single-phase sampling progress update (`0%..100%`).
    pub(crate) fn sampling(
        completed_epochs: usize,
        total_epochs: usize,
        completed_chunks: usize,
        total_chunks: usize,
        current_label: String,
        multi_phase: bool,
    ) -> Self {
        Self {
            phase: AnalyticsPhase::Sampling,
            multi_phase,
            completed_epochs,
            total_epochs,
            completed_chunks,
            total_chunks,
            current_label,
            fraction_override: None,
            headline_override: None,
            detail_override: None,
            min_fraction: 0.0,
        }
    }

    /// Construct a catalog discovery progress update (`0%..10%`).
    pub(crate) fn discovering(
        completed_queries: usize,
        total_queries: usize,
        current_label: String,
    ) -> Self {
        Self {
            phase: AnalyticsPhase::Discovering,
            multi_phase: true,
            completed_epochs: 0,
            total_epochs: 0,
            completed_chunks: completed_queries,
            total_chunks: total_queries.max(1),
            current_label,
            fraction_override: None,
            headline_override: None,
            detail_override: None,
            min_fraction: 0.0,
        }
    }

    /// Construct a catalog hydration progress update (`10%..15%`).
    pub(crate) fn hydrating(
        completed_batches: usize,
        total_batches: usize,
        total_passes: usize,
        current_label: String,
    ) -> Self {
        Self {
            phase: AnalyticsPhase::Hydrating,
            multi_phase: true,
            completed_epochs: 0,
            total_epochs: total_passes,
            completed_chunks: completed_batches,
            total_chunks: total_batches.max(1),
            current_label,
            fraction_override: None,
            headline_override: None,
            detail_override: None,
            min_fraction: PHASE_DISCOVER_END,
        }
    }

    /// Wrap an inner pass's [`AnalyticsProgress`] into a normalized multi-pass
    /// join update (`Pass k/N (title) · <inner headline>`) while preserving the
    /// inner pass's true chunk/query counts and honest detail line.
    pub(crate) fn join_pass(
        pass_idx: usize,
        total_passes: usize,
        pass_title: &str,
        inner: Self,
    ) -> Self {
        let total = total_passes.max(1);
        let pass_num = (pass_idx + 1).min(total);
        let inner_frac = inner.fraction();
        let combined_frac = (((pass_idx as f32) + inner_frac) / (total as f32)).clamp(0.0, 1.0);
        let headline = format!(
            "Pass {pass_num}/{total} ({pass_title}) · {}",
            inner.status_headline()
        );
        let detail = inner.status_detail();
        Self {
            phase: inner.phase,
            multi_phase: inner.multi_phase,
            completed_epochs: pass_idx,
            total_epochs: total,
            completed_chunks: inner.completed_chunks,
            total_chunks: inner.total_chunks,
            current_label: headline.clone(),
            fraction_override: Some(combined_frac),
            headline_override: Some(headline),
            detail_override: Some(detail),
            min_fraction: 0.0,
        }
    }

    /// Raw phase-weighted progress fraction in `0.0..=1.0` prior to monotonic clamping.
    fn raw_fraction(&self) -> f32 {
        if let Some(frac) = self.fraction_override {
            return frac.clamp(0.0, 1.0);
        }
        let step_frac = if self.total_chunks > 0 {
            (self.completed_chunks.min(self.total_chunks) as f32) / (self.total_chunks as f32)
        } else {
            0.0
        };
        match self.phase {
            AnalyticsPhase::Discovering => {
                (step_frac * PHASE_DISCOVER_END).clamp(0.0, PHASE_DISCOVER_END)
            }
            AnalyticsPhase::Hydrating => (PHASE_DISCOVER_END
                + step_frac * (PHASE_HYDRATE_END - PHASE_DISCOVER_END))
                .clamp(PHASE_DISCOVER_END, PHASE_HYDRATE_END),
            AnalyticsPhase::Sampling => {
                let sample_frac = if self.total_epochs == 0 {
                    0.0
                } else {
                    let done = (self.completed_epochs as f32) + step_frac;
                    (done / (self.total_epochs as f32)).clamp(0.0, 1.0)
                };
                if self.multi_phase {
                    (PHASE_HYDRATE_END + sample_frac * (1.0 - PHASE_HYDRATE_END))
                        .clamp(PHASE_HYDRATE_END, 1.0)
                } else {
                    sample_frac
                }
            }
        }
    }

    /// Normalized, monotonically clamped progress fraction in `0.0..=1.0`.
    pub(crate) fn fraction(&self) -> f32 {
        self.raw_fraction().max(self.min_fraction).clamp(0.0, 1.0)
    }

    /// Clamp [`Self::min_fraction`] upward against `high_water` and advance
    /// `high_water` in place so emitted progress is strictly non-decreasing.
    pub(crate) fn clamp_monotonic(&mut self, high_water: &mut f32) {
        let frac = self.fraction().max(*high_water).clamp(0.0, 1.0);
        *high_water = frac;
        self.min_fraction = frac;
    }

    /// Honest primary status headline for the Inspector progress card.
    pub(crate) fn status_headline(&self) -> String {
        if let Some(ref headline) = self.headline_override {
            return headline.clone();
        }
        match self.phase {
            AnalyticsPhase::Discovering => {
                if self.total_chunks > 0 {
                    let cur = (self.completed_chunks + 1).min(self.total_chunks);
                    format!("Finding passes ({cur}/{})…", self.total_chunks)
                } else {
                    "Finding passes…".to_owned()
                }
            }
            AnalyticsPhase::Hydrating => {
                if self.total_epochs > 0 {
                    let noun = if self.total_epochs == 1 {
                        "pass"
                    } else {
                        "passes"
                    };
                    format!("Preparing {} {noun}…", self.total_epochs)
                } else if !self.current_label.is_empty() {
                    self.current_label.clone()
                } else {
                    "Preparing passes…".to_owned()
                }
            }
            AnalyticsPhase::Sampling => {
                let total = self.total_epochs.max(1);
                let cur = (self.completed_epochs + 1).min(total);
                if total == 1 {
                    if self.current_label.is_empty() {
                        "Sampling active pass…".to_owned()
                    } else {
                        format!("Sampling {}…", self.current_label)
                    }
                } else if self.current_label.is_empty() {
                    format!("Sampling pass {cur}/{total}…")
                } else {
                    format!("Sampling pass {cur}/{total} · {}", self.current_label)
                }
            }
        }
    }

    /// Secondary detail line rendered beneath the Inspector progress bar.
    pub(crate) fn status_detail(&self) -> String {
        if let Some(ref detail) = self.detail_override {
            return detail.clone();
        }
        match self.phase {
            AnalyticsPhase::Discovering => {
                if !self.current_label.is_empty() {
                    self.current_label.clone()
                } else {
                    format!("Queries {}/{}", self.completed_chunks, self.total_chunks)
                }
            }
            AnalyticsPhase::Hydrating => {
                if !self.current_label.is_empty() {
                    self.current_label.clone()
                } else if self.total_chunks > 1 {
                    format!(
                        "Metadata batch {}/{}",
                        (self.completed_chunks + 1).min(self.total_chunks),
                        self.total_chunks
                    )
                } else {
                    "Loading pass metadata…".to_owned()
                }
            }
            AnalyticsPhase::Sampling => {
                format!("Chunks {}/{}", self.completed_chunks, self.total_chunks)
            }
        }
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
    /// Total accumulated positive pixel weight (`valid_px as f64` for
    /// [`WeightMode::Unweighted`], `sum(cos(lat_rad))` for [`WeightMode::CosLat`]).
    pub(crate) sum_w: f64,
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
