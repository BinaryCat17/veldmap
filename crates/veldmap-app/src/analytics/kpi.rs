//! Unified multi-domain zonal KPI computation (`Area ha`, `Mean`, `Δ vs Ref`,
//! `Slope (°)`, `QA/Cloud%`, Agronomy stress alerts, USGS/EFFIS `dNBR` burn
//! severity) and `< 1 ms` row-aligned vector choropleth RGBA table generation.
//!
//! Strictly pure & presentation-safe (zero `egui`, `VectorManager`, or OS/net
//! imports) so `ui/context_drawer/` and `app/` share one canonical KPI source.

use std::cmp::Ordering;

use crate::colormap::{ColormapId, sample_colormap_srgb};

use super::types::{EpochRowStatus, PolygonEpochRow, SecondaryZonalMetric, ZonalSeriesResult};

/// Default reference-epoch negative delta threshold triggering an Agronomy
/// stress alert (`Δ vs Ref <= -0.10`, e.g. NDVI drop of 0.10 or more).
pub(crate) const DEFAULT_AGRONOMY_ALERT_DELTA: f64 = -0.10;

/// Default fill alpha for ephemeral analytics vector choropleth overrides.
pub(crate) const DEFAULT_ANALYTICS_CHOROPLETH_ALPHA: f32 = 0.55;

/// Configurable Agronomy Field Leaderboard alert thresholds.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct AgronomyAlertConfig {
    /// Flag a field when `delta_vs_ref <= delta_threshold` (e.g. `-0.10`).
    pub(crate) delta_threshold: f64,
    /// Optional absolute floor flagging a field when `mean <= min_mean`.
    pub(crate) min_mean: Option<f64>,
}

impl Default for AgronomyAlertConfig {
    fn default() -> Self {
        Self {
            delta_threshold: DEFAULT_AGRONOMY_ALERT_DELTA,
            min_mean: None,
        }
    }
}

/// Explicit per-polygon QA/cloud-mask percentage state distinguishing disabled
/// QA masking (`"n/a"`), zero-coverage polygons (`"—"`), and valid ratios.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum QaMaskPercent {
    /// QA cloud/fill masking is disabled (`qa_mask_bits` is `None` or `Some(0)`).
    Disabled,
    /// QA masking is enabled, but `valid_px + qa_masked_px == 0`.
    NoPixels,
    /// QA masking is enabled with `100.0 * qa_masked_px / (valid_px + qa_masked_px)`.
    Percent(f64),
}

impl QaMaskPercent {
    /// Compute per-polygon QA/cloud-mask percentage from pixel counts and
    /// explicit `qa_enabled` state.
    pub(crate) fn compute(qa_enabled: bool, valid_px: u64, qa_masked_px: u64) -> Self {
        if !qa_enabled {
            return Self::Disabled;
        }
        let denom = valid_px.saturating_add(qa_masked_px);
        if denom == 0 {
            Self::NoPixels
        } else {
            Self::Percent((qa_masked_px as f64 / denom as f64) * 100.0)
        }
    }

    /// Concise table cell label (`"n/a"`, `"—"`, or `"12%"`).
    pub(crate) fn format_cell(self) -> String {
        match self {
            Self::Disabled => "n/a".to_owned(),
            Self::NoPixels => "—".to_owned(),
            Self::Percent(pct) => format!("{pct:.0}%"),
        }
    }

    /// Sort key placing numeric percentages before `NoPixels` / `Disabled`.
    pub(crate) fn sort_value(self) -> Option<f64> {
        match self {
            Self::Percent(p) => Some(p),
            Self::NoPixels | Self::Disabled => None,
        }
    }
}

/// Alert state for one field row in the Agronomy Field Leaderboard.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum FieldAlertStatus {
    Normal,
    Alert(String),
}

impl FieldAlertStatus {
    pub(crate) const fn is_alert(&self) -> bool {
        matches!(self, Self::Alert(_))
    }
}

/// Standard USGS/EFFIS burn-severity class derived from `dNBR = Pre − Post`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum BurnSeverityClass {
    Regrowth,
    Unburned,
    Low,
    ModerateLow,
    ModerateHigh,
    High,
}

impl BurnSeverityClass {
    /// Classify a finite `dNBR = Pre − Post` value using standard USGS thresholds.
    pub(crate) fn from_dnbr(dnbr: f64) -> Self {
        if dnbr < -0.10 {
            Self::Regrowth
        } else if dnbr < 0.10 {
            Self::Unburned
        } else if dnbr < 0.27 {
            Self::Low
        } else if dnbr < 0.44 {
            Self::ModerateLow
        } else if dnbr < 0.66 {
            Self::ModerateHigh
        } else {
            Self::High
        }
    }

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Regrowth => "Regrowth",
            Self::Unburned => "Unburned",
            Self::Low => "Low",
            Self::ModerateLow => "Mod-Low",
            Self::ModerateHigh => "Mod-High",
            Self::High => "High",
        }
    }

    pub(crate) const fn rank(self) -> u8 {
        match self {
            Self::Regrowth => 0,
            Self::Unburned => 1,
            Self::Low => 2,
            Self::ModerateLow => 3,
            Self::ModerateHigh => 4,
            Self::High => 5,
        }
    }
}

/// Unified sortable columns shared across Agronomy Leaderboard and Forestry
/// Multi-Metric Stand tables.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ZonalSortColumn {
    Name,
    AreaHa,
    #[default]
    Mean,
    DeltaVsRef,
    SlopeDeg,
    QaPct,
    Alert,
    Severity,
}

/// Choropleth value source for ephemeral `< 1 ms` vector re-coloring.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ChoroplethMetric {
    #[default]
    Off,
    Mean,
    DeltaVsRef,
    SlopeDeg,
}

impl ChoroplethMetric {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Mean => "Mean",
            Self::DeltaVsRef => "Δ vs Ref",
            Self::SlopeDeg => "Slope (°)",
        }
    }
}

/// Domain analytics view configuration (vector choropleth metric/colormap,
/// reference epoch index, Agronomy alert thresholds, and zonal table sort
/// order) owned by `VeldmapApp` and edited by the Right Context Drawer UI.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct AnalyticsViewConfig {
    pub(crate) choropleth_metric: ChoroplethMetric,
    pub(crate) choropleth_colormap: ColormapId,
    pub(crate) ref_epoch_pos: Option<usize>,
    pub(crate) alert_config: AgronomyAlertConfig,
    pub(crate) zonal_sort_col: ZonalSortColumn,
    pub(crate) zonal_sort_asc: bool,
}

impl Default for AnalyticsViewConfig {
    fn default() -> Self {
        Self {
            choropleth_metric: ChoroplethMetric::Mean,
            choropleth_colormap: ColormapId::RdYlGn,
            ref_epoch_pos: None,
            alert_config: AgronomyAlertConfig::default(),
            zonal_sort_col: ZonalSortColumn::Mean,
            zonal_sort_asc: false,
        }
    }
}

impl AnalyticsViewConfig {
    /// Align default choropleth metric/colormap and reset unsupported sort
    /// columns when switching between Domain Packs.
    pub(crate) fn apply_domain_pack_defaults(&mut self, domain_id: &str) {
        match domain_id {
            "cadastral" => {}
            "agronomy" => {
                if matches!(
                    self.zonal_sort_col,
                    ZonalSortColumn::SlopeDeg | ZonalSortColumn::Severity
                ) {
                    self.zonal_sort_col = ZonalSortColumn::Mean;
                    self.zonal_sort_asc = false;
                }
                if matches!(
                    self.choropleth_metric,
                    ChoroplethMetric::Off | ChoroplethMetric::SlopeDeg
                ) {
                    if self.choropleth_metric == ChoroplethMetric::SlopeDeg {
                        self.choropleth_colormap = ColormapId::RdYlGn;
                    }
                    self.choropleth_metric = ChoroplethMetric::Mean;
                }
            }
            "forestry" => {
                if matches!(
                    self.zonal_sort_col,
                    ZonalSortColumn::DeltaVsRef | ZonalSortColumn::Alert
                ) {
                    self.zonal_sort_col = ZonalSortColumn::Mean;
                    self.zonal_sort_asc = false;
                }
                if matches!(
                    self.choropleth_metric,
                    ChoroplethMetric::Off | ChoroplethMetric::DeltaVsRef
                ) {
                    self.choropleth_metric = ChoroplethMetric::Mean;
                    self.choropleth_colormap = ColormapId::RdBu;
                }
            }
            _ => {
                if self.choropleth_metric == ChoroplethMetric::SlopeDeg {
                    self.choropleth_metric = ChoroplethMetric::Mean;
                    self.choropleth_colormap = ColormapId::RdYlGn;
                }
            }
        }
    }
}

/// Unified per-polygon zonal summary row serving both Agronomy Field
/// Leaderboards (`Δ vs Ref` + stress alerts) and Forestry Multi-Metric Stand
/// tables (optical `dNBR`/index joined with native-grid `DemMosaic` `Slope (°)`
/// by `feature_row_index` + USGS burn severity).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ZonalSummaryRow {
    pub(crate) polygon_index: usize,
    pub(crate) feature_row_index: usize,
    pub(crate) name: String,
    pub(crate) area_ha: f64,
    pub(crate) mean: Option<f64>,
    pub(crate) status: EpochRowStatus,
    pub(crate) qa_masked: QaMaskPercent,
    pub(crate) date_label: String,
    pub(crate) scene_id: Option<String>,
    pub(crate) ref_mean: Option<f64>,
    pub(crate) delta_vs_ref: Option<f64>,
    pub(crate) alert: FieldAlertStatus,
    pub(crate) slope_mean_deg: Option<f64>,
    pub(crate) slope_status: Option<EpochRowStatus>,
    pub(crate) severity: Option<BurnSeverityClass>,
}

/// Return whether QA masking was genuinely enabled for `result` (`Some(bits)`
/// with `bits != 0`).
pub(crate) fn is_zonal_qa_enabled(result: &ZonalSeriesResult) -> bool {
    result.qa_mask_bits.is_some_and(|bits| bits != 0)
}

/// Locate the joined `Slope (°)` secondary metric inside `result`, if any.
pub(crate) fn find_slope_secondary_metric(
    result: &ZonalSeriesResult,
) -> Option<&SecondaryZonalMetric> {
    result
        .secondary_metrics
        .iter()
        .find(|m| m.metric_label.eq_ignore_ascii_case("slope") || m.unit.as_deref() == Some("°"))
}

/// Build unified per-polygon [`ZonalSummaryRow`] entries from a
/// [`ZonalSeriesResult`], comparing the latest epoch against `ref_epoch_pos`
/// (defaulting to the earliest epoch `0` when `epochs.len() >= 2`), evaluating
/// `alert_cfg`, classifying `dNBR` burn severity when applicable, and joining
/// any secondary `Slope (°)` pass strictly by original `feature_row_index`.
pub(crate) fn build_zonal_summary_rows(
    result: &ZonalSeriesResult,
    ref_epoch_pos: Option<usize>,
    alert_cfg: AgronomyAlertConfig,
) -> Vec<ZonalSummaryRow> {
    let qa_enabled = is_zonal_qa_enabled(result);
    let is_dnbr = result.formula_or_band.eq_ignore_ascii_case("dnbr");
    let epoch_count = result.epochs.len();
    let latest_epoch = result.epochs.last();
    let latest_epoch_id = latest_epoch.map(|e| e.epoch_index);
    let fallback_date = latest_epoch
        .map(|e| e.date_label.as_str())
        .unwrap_or("Current");
    let ref_epoch_id = if epoch_count >= 2 {
        let pos = ref_epoch_pos
            .unwrap_or(0)
            .min(epoch_count.saturating_sub(2));
        result.epochs.get(pos).map(|e| e.epoch_index)
    } else {
        None
    };
    let slope_metric = find_slope_secondary_metric(result);

    let find_row = |poly_idx: usize, epoch_id: Option<usize>| -> Option<&PolygonEpochRow> {
        let eid = epoch_id?;
        result
            .rows
            .iter()
            .find(|r| r.polygon_index == poly_idx && r.epoch_index == eid)
    };

    let mut out = Vec::with_capacity(result.polygons.len());
    for poly in &result.polygons {
        let latest = find_row(poly.polygon_index, latest_epoch_id);
        let reference = find_row(poly.polygon_index, ref_epoch_id);

        let mean = latest
            .and_then(|r| (r.status == EpochRowStatus::Ok).then_some(r.stats.mean))
            .flatten()
            .filter(|v| v.is_finite());
        let ref_mean = reference
            .and_then(|r| (r.status == EpochRowStatus::Ok).then_some(r.stats.mean))
            .flatten()
            .filter(|v| v.is_finite());
        let delta_vs_ref = match (mean, ref_mean) {
            (Some(cur), Some(r)) => Some(cur - r),
            _ => None,
        };
        let (valid_px, qa_masked_px, status, date_label, scene_id) = match latest {
            Some(r) => (
                r.stats.valid_px,
                r.stats.qa_masked_px,
                r.status,
                r.date_label.clone(),
                r.scene_id.clone(),
            ),
            None => (0, 0, EpochRowStatus::Nodata, fallback_date.to_owned(), None),
        };
        let qa_masked = QaMaskPercent::compute(qa_enabled, valid_px, qa_masked_px);
        let alert = evaluate_field_alert(mean, delta_vs_ref, alert_cfg);
        let severity = is_dnbr
            .then_some(mean)
            .flatten()
            .map(BurnSeverityClass::from_dnbr);

        // Join strictly by original `feature_row_index` so mixed-geometry or
        // null-row `.gpkg`/`.shp` tables never misalign DEM slope and optical dNBR.
        let slope_row = slope_metric.and_then(|m| {
            m.rows
                .iter()
                .find(|r| r.feature_row_index == poly.feature_row_index)
        });
        let slope_mean_deg = slope_row
            .and_then(|r| (r.status == EpochRowStatus::Ok).then_some(r.stats.mean))
            .flatten()
            .filter(|v| v.is_finite());
        let slope_status = slope_row.map(|r| r.status);

        out.push(ZonalSummaryRow {
            polygon_index: poly.polygon_index,
            feature_row_index: poly.feature_row_index,
            name: poly.name.clone(),
            area_ha: poly.area_m2 / 10_000.0,
            mean,
            status,
            qa_masked,
            date_label,
            scene_id,
            ref_mean,
            delta_vs_ref,
            alert,
            slope_mean_deg,
            slope_status,
            severity,
        });
    }
    out
}

fn evaluate_field_alert(
    mean: Option<f64>,
    delta_vs_ref: Option<f64>,
    cfg: AgronomyAlertConfig,
) -> FieldAlertStatus {
    if let Some(d) = delta_vs_ref
        && cfg.delta_threshold.is_finite()
        && d <= cfg.delta_threshold
    {
        return FieldAlertStatus::Alert(format!("Δ {d:+.2}"));
    }
    if let (Some(m), Some(min_m)) = (mean, cfg.min_mean)
        && min_m.is_finite()
        && m <= min_m
    {
        return FieldAlertStatus::Alert(format!("Low {m:.2}"));
    }
    FieldAlertStatus::Normal
}

fn cmp_opt_f64(a: Option<f64>, b: Option<f64>, ascending: bool) -> Ordering {
    match (a.filter(|v| v.is_finite()), b.filter(|v| v.is_finite())) {
        (Some(x), Some(y)) => {
            if ascending {
                x.total_cmp(&y)
            } else {
                y.total_cmp(&x)
            }
        }
        // Always place missing or non-finite values at the bottom regardless of sort order.
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

/// Sort [`ZonalSummaryRow`] entries stably by `column` and `ascending`.
pub(crate) fn sort_zonal_summary_rows(
    rows: &mut [ZonalSummaryRow],
    column: ZonalSortColumn,
    ascending: bool,
) {
    rows.sort_by(|a, b| {
        let primary = match column {
            ZonalSortColumn::Name => {
                let ord = a.name.to_lowercase().cmp(&b.name.to_lowercase());
                if ascending { ord } else { ord.reverse() }
            }
            ZonalSortColumn::AreaHa => cmp_opt_f64(Some(a.area_ha), Some(b.area_ha), ascending),
            ZonalSortColumn::Mean => cmp_opt_f64(a.mean, b.mean, ascending),
            ZonalSortColumn::DeltaVsRef => cmp_opt_f64(a.delta_vs_ref, b.delta_vs_ref, ascending),
            ZonalSortColumn::SlopeDeg => cmp_opt_f64(a.slope_mean_deg, b.slope_mean_deg, ascending),
            ZonalSortColumn::QaPct => cmp_opt_f64(
                a.qa_masked.sort_value(),
                b.qa_masked.sort_value(),
                ascending,
            ),
            ZonalSortColumn::Alert => {
                let ord = a.alert.is_alert().cmp(&b.alert.is_alert());
                if ascending { ord } else { ord.reverse() }
            }
            ZonalSortColumn::Severity => cmp_opt_f64(
                a.severity.map(|s| f64::from(s.rank())),
                b.severity.map(|s| f64::from(s.rank())),
                ascending,
            ),
        };
        primary.then_with(|| a.polygon_index.cmp(&b.polygon_index))
    });
}

/// Compute a `FeatureTable`-row-indexed RGBA color table (`Vec<[u8; 4]>`) for
/// ephemeral `< 1 ms` vector choropleth rendering on the globe across all four
/// [`ChoroplethMetric`] variants (`Off | Mean | DeltaVsRef | SlopeDeg`).
///
/// Colors are written strictly at each polygon's original
/// [`super::types::AoiPolygonInfo::feature_row_index`] so mixed-geometry or
/// null-row `.gpkg` / `.shp` layers never suffer color misalignment. Returns
/// `None` when `metric == ChoroplethMetric::Off` or no finite values exist.
pub(crate) fn build_zonal_choropleth_colors(
    rows: &[ZonalSummaryRow],
    table_row_count: usize,
    metric: ChoroplethMetric,
    colormap: ColormapId,
    fill_alpha: f32,
) -> Option<Vec<[u8; 4]>> {
    if metric == ChoroplethMetric::Off || table_row_count == 0 {
        return None;
    }

    let values: Vec<(usize, Option<f64>)> = rows
        .iter()
        .map(|r| {
            let v = match metric {
                ChoroplethMetric::Off => None,
                ChoroplethMetric::Mean => r.mean,
                ChoroplethMetric::DeltaVsRef => r.delta_vs_ref,
                ChoroplethMetric::SlopeDeg => r.slope_mean_deg,
            };
            (r.feature_row_index, v.filter(|x| x.is_finite()))
        })
        .collect();

    let (lo, hi) = match metric {
        ChoroplethMetric::Off => return None,
        ChoroplethMetric::Mean => finite_min_max_range(&values)?,
        ChoroplethMetric::DeltaVsRef => {
            let max_abs = values
                .iter()
                .filter_map(|&(_, v)| v.map(f64::abs))
                .fold(0.0_f64, f64::max);
            if max_abs <= 0.0 || !max_abs.is_finite() {
                // Still render neutral midpoint if finite 0.0 deltas exist.
                if values.iter().any(|&(_, v)| v.is_some()) {
                    (-0.1, 0.1)
                } else {
                    return None;
                }
            } else {
                let bound = max_abs.max(0.05);
                (-bound, bound)
            }
        }
        ChoroplethMetric::SlopeDeg => {
            let max_s = values
                .iter()
                .filter_map(|&(_, v)| v)
                .fold(f64::NEG_INFINITY, f64::max);
            if !max_s.is_finite() {
                return None;
            }
            (0.0, max_s.max(30.0))
        }
    };

    Some(map_values_to_choropleth_rgba(
        &values,
        table_row_count,
        lo,
        hi,
        colormap,
        fill_alpha,
    ))
}

fn finite_min_max_range(values: &[(usize, Option<f64>)]) -> Option<(f64, f64)> {
    let mut min_v = f64::INFINITY;
    let mut max_v = f64::NEG_INFINITY;
    for &(_, v) in values {
        if let Some(x) = v {
            min_v = min_v.min(x);
            max_v = max_v.max(x);
        }
    }
    if !min_v.is_finite() || !max_v.is_finite() {
        return None;
    }
    if (max_v - min_v).abs() < 1e-9 {
        Some((min_v - 0.5, max_v + 0.5))
    } else {
        Some((min_v, max_v))
    }
}

fn map_values_to_choropleth_rgba(
    values: &[(usize, Option<f64>)],
    table_row_count: usize,
    lo: f64,
    hi: f64,
    colormap: ColormapId,
    fill_alpha: f32,
) -> Vec<[u8; 4]> {
    let alpha = (fill_alpha.clamp(0.0, 1.0) * 255.0).round() as u8;
    let nodata_rgba = [148, 160, 174, (alpha / 2).max(24)];
    // Non-polygon rows stay transparent; polygon rows receive either their mapped
    // color or the neutral nodata fill.
    let mut table_colors = vec![[0, 0, 0, 0]; table_row_count];
    let span = (hi - lo).max(1e-9);

    for &(row_idx, val_opt) in values {
        if row_idx >= table_row_count {
            continue;
        }
        table_colors[row_idx] = match val_opt {
            Some(v) => {
                let t = ((v - lo) / span).clamp(0.0, 1.0) as f32;
                let rgb = sample_colormap_srgb(colormap, t, false);
                [rgb[0], rgb[1], rgb[2], alpha]
            }
            None => nodata_rgba,
        };
    }

    table_colors
}
