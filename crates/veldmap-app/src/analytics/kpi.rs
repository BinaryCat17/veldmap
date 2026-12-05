//! Unified multi-domain zonal KPI computation (`Area ha`, `Mean`, `Δ vs Ref`,
//! `Slope (°)`, `QA/Cloud%`, Agronomy stress alerts, USGS/EFFIS `dNBR` burn
//! severity) and `< 1 ms` row-aligned vector choropleth RGBA table generation.
//!
//! Strictly pure & presentation-safe (zero `egui`, `VectorManager`, or OS/net
//! imports) so `ui/context_drawer/` and `app/` share one canonical KPI source.

use std::cmp::Ordering;

use crate::colormap::{ColormapId, sample_colormap_srgb};

use super::types::{EpochRowStatus, PolygonEpochRow, SecondaryZonalMetric, ZonalSeriesResult};

/// Default reference-epoch negative delta threshold triggering a zonal change
/// alert (`Δ vs Ref <= -0.10`, e.g. NDVI drop of 0.10 or more).
pub(crate) const DEFAULT_ZONAL_ALERT_DELTA: f64 = -0.10;

/// Default fill alpha for ephemeral analytics vector choropleth overrides.
pub(crate) const DEFAULT_ANALYTICS_CHOROPLETH_ALPHA: f32 = 0.55;

/// Configurable zonal leaderboard alert thresholds.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ZonalAlertConfig {
    /// Flag a polygon when `delta_vs_ref <= delta_threshold` (e.g. `-0.10`).
    pub(crate) delta_threshold: f64,
    /// Optional absolute floor flagging a polygon when `mean <= min_mean`.
    pub(crate) min_mean: Option<f64>,
}

impl Default for ZonalAlertConfig {
    fn default() -> Self {
        Self {
            delta_threshold: DEFAULT_ZONAL_ALERT_DELTA,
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

    /// Concise table cell label for the masked percentage (`"n/a"`, `"—"`, or `"12%"`).
    #[cfg(test)]
    pub(crate) fn format_cell(self) -> String {
        match self {
            Self::Disabled => "n/a".to_owned(),
            Self::NoPixels => "—".to_owned(),
            Self::Percent(pct) => format!("{pct:.0}%"),
        }
    }

    /// Percentage of unmasked valid pixels (`100.0 - masked_pct`), or `None`
    /// when QA masking is disabled or no pixels exist.
    pub(crate) fn valid_percent(self) -> Option<f64> {
        match self {
            Self::Percent(masked_pct) => Some((100.0 - masked_pct).clamp(0.0, 100.0)),
            Self::NoPixels | Self::Disabled => None,
        }
    }

    /// Concise table cell label for the `Valid%` column (`"n/a"`, `"—"`, or
    /// `"88%"`, showing `"0%"` when all AOI pixels are QA-masked).
    pub(crate) fn format_valid_cell(self) -> String {
        match self {
            Self::Disabled => "n/a".to_owned(),
            Self::NoPixels => "—".to_owned(),
            Self::Percent(masked_pct) => {
                let valid = (100.0 - masked_pct).clamp(0.0, 100.0);
                format!("{valid:.0}%")
            }
        }
    }

    /// Sort key placing numeric valid percentages before `NoPixels` / `Disabled`.
    pub(crate) fn sort_value(self) -> Option<f64> {
        self.valid_percent()
    }
}

/// Alert state for one field row in the Agronomy Field Leaderboard.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum FieldAlertStatus {
    Normal,
    Alert(String),
    /// Polygon epoch has no valid finite samples (`status != EpochRowStatus::Ok`,
    /// `valid_px == 0`, or `mean.is_none()`).
    NoData,
}

impl FieldAlertStatus {
    /// Sort rank ordering `Alert` > `Normal` > `NoData`.
    pub(crate) const fn sort_rank(&self) -> u8 {
        match self {
            Self::NoData => 0,
            Self::Normal => 1,
            Self::Alert(_) => 2,
        }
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
    Min,
    Max,
    StdDev,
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

/// Analytics view configuration (vector choropleth metric/colormap, reference
/// epoch index, zonal alert thresholds, and zonal table sort order) owned by
/// `VeldmapApp` and edited by the Analytics/Inspector UI.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct AnalyticsViewConfig {
    pub(crate) choropleth_metric: ChoroplethMetric,
    pub(crate) choropleth_colormap: ColormapId,
    pub(crate) ref_epoch_pos: Option<usize>,
    /// `true` once the user explicitly chooses a `Ref:` epoch in the Inspector
    /// dropdown for the current zonal result, preventing automatic Timeline
    /// `Epoch A` sync from overriding their choice.
    pub(crate) ref_epoch_user_overridden: bool,
    pub(crate) alert_config: ZonalAlertConfig,
    pub(crate) zonal_sort_col: ZonalSortColumn,
    pub(crate) zonal_sort_asc: bool,
}

impl Default for AnalyticsViewConfig {
    fn default() -> Self {
        Self {
            choropleth_metric: ChoroplethMetric::Mean,
            choropleth_colormap: ColormapId::RdYlGn,
            ref_epoch_pos: None,
            ref_epoch_user_overridden: false,
            alert_config: ZonalAlertConfig::default(),
            zonal_sort_col: ZonalSortColumn::Mean,
            zonal_sort_asc: false,
        }
    }
}

/// Automatically align `view.ref_epoch_pos` with the active Timeline Compare
/// `Epoch A` date (exact ISO match or nearest parseable reference epoch in
/// `zonal.epochs[..len-1]`) unless the user explicitly picked a different
/// `Ref:` epoch for the current run. Returns `true` if `ref_epoch_pos` changed.
pub(crate) fn sync_ref_epoch_with_compare_epoch_a(
    zonal: &ZonalSeriesResult,
    epoch_a: veldmap_core::clock::UtcDate,
    view: &mut AnalyticsViewConfig,
) -> bool {
    if view.ref_epoch_user_overridden || zonal.epochs.len() < 2 {
        return false;
    }
    let candidates = &zonal.epochs[..zonal.epochs.len() - 1];
    let target_iso = epoch_a.format_iso();
    let matched = candidates
        .iter()
        .position(|e| e.date_label == target_iso)
        .or_else(|| {
            candidates
                .iter()
                .enumerate()
                .filter_map(|(idx, ep)| {
                    let prefix = ep.date_label.get(..10)?;
                    let parsed = veldmap_core::clock::UtcDate::parse_iso(prefix)?;
                    let diff = (parsed.days_since_epoch() - epoch_a.days_since_epoch()).abs();
                    Some((diff, idx))
                })
                .min_by_key(|&(diff, _)| diff)
                .map(|(_, idx)| idx)
        });
    if let Some(pos) = matched
        && view.ref_epoch_pos != Some(pos)
    {
        view.ref_epoch_pos = Some(pos);
        return true;
    }
    false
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
    pub(crate) area_m2: f64,
    pub(crate) area_ha: f64,
    pub(crate) mean: Option<f64>,
    pub(crate) median: Option<f64>,
    pub(crate) min: Option<f64>,
    pub(crate) max: Option<f64>,
    pub(crate) std_dev: Option<f64>,
    pub(crate) valid_px: u64,
    pub(crate) qa_masked_px: u64,
    pub(crate) sum_w: f64,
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
    alert_cfg: ZonalAlertConfig,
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

        let latest_ok = latest.filter(|r| r.status == EpochRowStatus::Ok);
        let mean = latest_ok
            .and_then(|r| r.stats.mean)
            .filter(|v| v.is_finite());
        let median = latest_ok
            .and_then(|r| r.stats.median)
            .filter(|v| v.is_finite());
        let min = latest_ok
            .and_then(|r| r.stats.min)
            .filter(|v| v.is_finite());
        let max = latest_ok
            .and_then(|r| r.stats.max)
            .filter(|v| v.is_finite());
        let std_dev = latest_ok
            .and_then(|r| r.stats.std_dev)
            .filter(|v| v.is_finite());
        let ref_mean = reference
            .and_then(|r| (r.status == EpochRowStatus::Ok).then_some(r.stats.mean))
            .flatten()
            .filter(|v| v.is_finite());
        let delta_vs_ref = match (mean, ref_mean) {
            (Some(cur), Some(r)) => Some(cur - r),
            _ => None,
        };
        let (valid_px, qa_masked_px, sum_w, status, date_label, scene_id) = match latest {
            Some(r) => (
                r.stats.valid_px,
                r.stats.qa_masked_px,
                r.stats.sum_w,
                r.status,
                r.date_label.clone(),
                r.scene_id.clone(),
            ),
            None => (
                0,
                0,
                0.0,
                EpochRowStatus::Nodata,
                fallback_date.to_owned(),
                None,
            ),
        };
        let qa_masked = QaMaskPercent::compute(qa_enabled, valid_px, qa_masked_px);
        let alert = evaluate_field_alert(status, valid_px, mean, delta_vs_ref, alert_cfg);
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
            area_m2: poly.area_m2,
            area_ha: poly.area_m2 / 10_000.0,
            mean,
            median,
            min,
            max,
            std_dev,
            valid_px,
            qa_masked_px,
            sum_w,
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

/// Mathematically pooled multi-polygon AOI summary KPIs computed from
/// [`ZonalSummaryRow`] entries (exact weighted mean, Chan / parallel variance
/// decomposition for pooled population standard deviation, exact pixel-ratio
/// `Valid %`, and global extrema).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct PooledZonalKpi {
    pub(crate) total_area_m2: f64,
    pub(crate) mean: Option<f64>,
    pub(crate) min: Option<f64>,
    pub(crate) max: Option<f64>,
    pub(crate) std_dev: Option<f64>,
    /// Pooled `Valid % = 100.0 * sum(valid_px) / sum(valid_px + qa_masked_px)`
    /// when QA masking is enabled and `sum(valid_px + qa_masked_px) > 0`;
    /// `None` when QA masking is disabled or no AOI pixels exist.
    pub(crate) valid_pct: Option<f64>,
    pub(crate) qa_enabled: bool,
}

impl PooledZonalKpi {
    /// Format pooled `Valid %` consistently with single-polygon
    /// [`QaMaskPercent::format_valid_cell`] (`"n/a"` when QA disabled, `"—"`
    /// when zero pixels, `"80%"` otherwise).
    pub(crate) fn format_valid_cell(self) -> String {
        if !self.qa_enabled {
            "n/a".to_owned()
        } else {
            match self.valid_pct {
                Some(pct) => format!("{pct:.0}%"),
                None => "—".to_owned(),
            }
        }
    }
}

fn zonal_row_weight(row: &ZonalSummaryRow) -> f64 {
    if row.sum_w.is_finite() && row.sum_w > 0.0 {
        row.sum_w
    } else if row.valid_px > 0 {
        row.valid_px as f64
    } else {
        0.0
    }
}

/// Pool multi-polygon [`ZonalSummaryRow`] statistics into a single AOI-wide
/// [`PooledZonalKpi`] using exact pixel/weight pooling:
/// - Pooled weighted mean `mu = sum(w_i * mu_i) / sum(w_i)` (using `sum_w`
///   when `> 0.0`, else `valid_px as f64`),
/// - Pooled population standard deviation via Chan / parallel variance
///   decomposition `sigma = sqrt(sum(w_i * (sigma_i^2 + (mu_i - mu)^2)) / sum(w_i))`,
/// - Pooled `Valid % = 100.0 * sum(valid_px) / sum(valid_px + qa_masked_px)`
///   (returning `None` / `"—"` only when `sum(valid_px + qa_masked_px) == 0`).
pub(crate) fn aggregate_zonal_kpi(rows: &[ZonalSummaryRow]) -> PooledZonalKpi {
    let total_area_m2: f64 = rows
        .iter()
        .map(|r| r.area_m2)
        .filter(|a| a.is_finite())
        .sum();
    let min = rows
        .iter()
        .filter_map(|r| r.min.filter(|v| v.is_finite()))
        .reduce(f64::min);
    let max = rows
        .iter()
        .filter_map(|r| r.max.filter(|v| v.is_finite()))
        .reduce(f64::max);

    let mut total_w = 0.0_f64;
    let mut sum_wy = 0.0_f64;
    let mut std_w = 0.0_f64;
    let mut std_wy = 0.0_f64;
    let mut std_terms: Vec<(f64, f64, f64)> = Vec::new();

    for r in rows {
        let Some(mu_i) = r.mean.filter(|v| v.is_finite()) else {
            continue;
        };
        let w_i = zonal_row_weight(r);
        if w_i <= 0.0 {
            continue;
        }
        total_w += w_i;
        sum_wy += w_i * mu_i;
        if let Some(sigma_i) = r.std_dev.filter(|v| v.is_finite() && *v >= 0.0) {
            std_w += w_i;
            std_wy += w_i * mu_i;
            std_terms.push((w_i, mu_i, sigma_i));
        }
    }

    let mean = (total_w > 0.0).then(|| sum_wy / total_w);
    let std_dev = (std_w > 0.0).then(|| {
        let mu_std = std_wy / std_w;
        let m2: f64 = std_terms
            .iter()
            .map(|&(w_i, mu_i, sigma_i)| {
                let d = mu_i - mu_std;
                w_i * (sigma_i * sigma_i + d * d)
            })
            .sum();
        (m2 / std_w).max(0.0).sqrt()
    });

    let qa_enabled = rows
        .iter()
        .any(|r| !matches!(r.qa_masked, QaMaskPercent::Disabled));
    let total_valid: u64 = rows
        .iter()
        .fold(0u64, |acc, r| acc.saturating_add(r.valid_px));
    let total_masked: u64 = rows
        .iter()
        .fold(0u64, |acc, r| acc.saturating_add(r.qa_masked_px));
    let denom = total_valid.saturating_add(total_masked);
    let valid_pct = if qa_enabled && denom > 0 {
        Some(((total_valid as f64 / denom as f64) * 100.0).clamp(0.0, 100.0))
    } else {
        None
    };

    PooledZonalKpi {
        total_area_m2,
        mean,
        min,
        max,
        std_dev,
        valid_pct,
        qa_enabled,
    }
}

fn evaluate_field_alert(
    status: EpochRowStatus,
    valid_px: u64,
    mean: Option<f64>,
    delta_vs_ref: Option<f64>,
    cfg: ZonalAlertConfig,
) -> FieldAlertStatus {
    if status != EpochRowStatus::Ok || valid_px == 0 || mean.is_none() {
        return FieldAlertStatus::NoData;
    }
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
            ZonalSortColumn::Min => cmp_opt_f64(a.min, b.min, ascending),
            ZonalSortColumn::Max => cmp_opt_f64(a.max, b.max, ascending),
            ZonalSortColumn::StdDev => cmp_opt_f64(a.std_dev, b.std_dev, ascending),
            ZonalSortColumn::DeltaVsRef => cmp_opt_f64(a.delta_vs_ref, b.delta_vs_ref, ascending),
            ZonalSortColumn::SlopeDeg => cmp_opt_f64(a.slope_mean_deg, b.slope_mean_deg, ascending),
            ZonalSortColumn::QaPct => cmp_opt_f64(
                a.qa_masked.sort_value(),
                b.qa_masked.sort_value(),
                ascending,
            ),
            ZonalSortColumn::Alert => {
                let ord = a.alert.sort_rank().cmp(&b.alert.sort_rank());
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

#[cfg(test)]
mod ref_sync_tests {
    use veldmap_core::clock::UtcDate;

    use super::*;
    use crate::analytics::types::{WeightMode, ZonalEpochInfo};

    #[test]
    fn sync_ref_epoch_tracks_compare_epoch_a_until_user_overrides() {
        let zonal = ZonalSeriesResult {
            layer_id: crate::layers::LayerId::from_raw_for_test(1),
            layer_name: "Sentinel-2 L2A".to_owned(),
            aoi_name: "Fields".to_owned(),
            formula_or_band: "NDVI".to_owned(),
            unit: None,
            crs: "EPSG:32632".to_owned(),
            weighting: WeightMode::Unweighted,
            qa_mask_bits: None,
            polygons: Vec::new(),
            epochs: vec![
                ZonalEpochInfo {
                    epoch_index: 0,
                    date_label: "2024-05-01".to_owned(),
                    timestamp_utc: "2024-05-01T00:00:00Z".to_owned(),
                },
                ZonalEpochInfo {
                    epoch_index: 1,
                    date_label: "2024-06-15".to_owned(),
                    timestamp_utc: "2024-06-15T00:00:00Z".to_owned(),
                },
                ZonalEpochInfo {
                    epoch_index: 2,
                    date_label: "2024-07-20".to_owned(),
                    timestamp_utc: "2024-07-20T00:00:00Z".to_owned(),
                },
            ],
            rows: Vec::new(),
            secondary_metrics: Vec::new(),
        };
        let mut view = AnalyticsViewConfig::default();

        // Exact ISO match syncs ref_epoch_pos to epoch 1 ("2024-06-15").
        let d_june = UtcDate::new(2024, 6, 15).expect("june");
        assert!(sync_ref_epoch_with_compare_epoch_a(
            &zonal, d_june, &mut view
        ));
        assert_eq!(view.ref_epoch_pos, Some(1));
        assert!(!sync_ref_epoch_with_compare_epoch_a(
            &zonal, d_june, &mut view
        ));

        // User override prevents Compare Epoch A from overwriting manual selection.
        view.ref_epoch_pos = Some(0);
        view.ref_epoch_user_overridden = true;
        assert!(!sync_ref_epoch_with_compare_epoch_a(
            &zonal, d_june, &mut view
        ));
        assert_eq!(view.ref_epoch_pos, Some(0));
    }

    #[test]
    fn aggregate_zonal_kpi_pools_weighted_mean_parallel_std_and_valid_pct_across_unequal_and_masked_polygons()
     {
        use crate::analytics::types::PolygonZonalStats;
        use crate::analytics::types_for_test::make_aoi_poly;

        // Polygon 0: 100 valid px, constant value 0.2 (std_dev = 0.0), 0 QA-masked px.
        // Polygon 1: 300 valid px, constant value 0.6 (std_dev = 0.0), 0 QA-masked px.
        // Polygon 2: 0 valid px, 100 QA-masked px (`QaMasked`, Valid% == 0%).
        //
        // Exact pooled stats across all 400 valid pixels:
        //   mean    = (100 * 0.2 + 300 * 0.6) / 400 = 0.5
        //   var     = (100 * (0.2 - 0.5)^2 + 300 * (0.6 - 0.5)^2) / 400 = (9 + 3) / 400 = 0.03
        //   std_dev = sqrt(0.03) ≈ 0.17320508075688773  (NOT naive avg of [0.0, 0.0] == 0.0!)
        //   Valid % = 100 * 400 / (400 + 100) = 80.0%   (NOT naive avg of [100%, 100%, 0%] == 66.7%!)
        let zonal = ZonalSeriesResult {
            layer_id: crate::layers::LayerId::from_raw_for_test(1),
            layer_name: "Sentinel-2 L2A".to_owned(),
            aoi_name: "Fields".to_owned(),
            formula_or_band: "NDVI".to_owned(),
            unit: None,
            crs: "EPSG:32632".to_owned(),
            weighting: WeightMode::Unweighted,
            qa_mask_bits: Some(1 << 9),
            polygons: vec![
                make_aoi_poly(0, 0, "F-1", 10_000.0),
                make_aoi_poly(1, 1, "F-2", 30_000.0),
                make_aoi_poly(2, 2, "F-3", 10_000.0),
            ],
            epochs: vec![ZonalEpochInfo {
                epoch_index: 0,
                date_label: "2026-07-15".to_owned(),
                timestamp_utc: "2026-07-15T10:00:00Z".to_owned(),
            }],
            rows: vec![
                PolygonEpochRow {
                    polygon_index: 0,
                    polygon_id: "F-1".to_owned(),
                    polygon_name: "F-1".to_owned(),
                    epoch_index: 0,
                    date_label: "2026-07-15".to_owned(),
                    timestamp_utc: "2026-07-15T10:00:00Z".to_owned(),
                    scene_id: None,
                    status: EpochRowStatus::Ok,
                    stats: PolygonZonalStats {
                        valid_px: 100,
                        qa_masked_px: 0,
                        nodata_px: 0,
                        sum_w: 100.0,
                        area_m2: 10_000.0,
                        mean: Some(0.2),
                        min: Some(0.2),
                        max: Some(0.2),
                        std_dev: Some(0.0),
                        ..PolygonZonalStats::default()
                    },
                    error: None,
                },
                PolygonEpochRow {
                    polygon_index: 1,
                    polygon_id: "F-2".to_owned(),
                    polygon_name: "F-2".to_owned(),
                    epoch_index: 0,
                    date_label: "2026-07-15".to_owned(),
                    timestamp_utc: "2026-07-15T10:00:00Z".to_owned(),
                    scene_id: None,
                    status: EpochRowStatus::Ok,
                    stats: PolygonZonalStats {
                        valid_px: 300,
                        qa_masked_px: 0,
                        nodata_px: 0,
                        sum_w: 300.0,
                        area_m2: 30_000.0,
                        mean: Some(0.6),
                        min: Some(0.6),
                        max: Some(0.6),
                        std_dev: Some(0.0),
                        ..PolygonZonalStats::default()
                    },
                    error: None,
                },
                PolygonEpochRow {
                    polygon_index: 2,
                    polygon_id: "F-3".to_owned(),
                    polygon_name: "F-3".to_owned(),
                    epoch_index: 0,
                    date_label: "2026-07-15".to_owned(),
                    timestamp_utc: "2026-07-15T10:00:00Z".to_owned(),
                    scene_id: None,
                    status: EpochRowStatus::QaMasked,
                    stats: PolygonZonalStats {
                        valid_px: 0,
                        qa_masked_px: 100,
                        nodata_px: 0,
                        sum_w: 0.0,
                        area_m2: 10_000.0,
                        ..PolygonZonalStats::default()
                    },
                    error: None,
                },
            ],
            secondary_metrics: Vec::new(),
        };

        let summary_rows = build_zonal_summary_rows(&zonal, None, ZonalAlertConfig::default());
        assert_eq!(summary_rows.len(), 3);
        assert_eq!(summary_rows[2].qa_masked.valid_percent(), Some(0.0));

        let pooled = aggregate_zonal_kpi(&summary_rows);
        assert!((pooled.total_area_m2 - 50_000.0).abs() < 1e-9);
        assert!((pooled.mean.expect("pooled mean") - 0.5).abs() < 1e-12);
        assert!((pooled.min.expect("pooled min") - 0.2).abs() < 1e-12);
        assert!((pooled.max.expect("pooled max") - 0.6).abs() < 1e-12);
        assert!(
            (pooled.std_dev.expect("pooled std") - 0.03_f64.sqrt()).abs() < 1e-12,
            "expected exact Chan parallel std sqrt(0.03), got {:?}",
            pooled.std_dev
        );
        assert!((pooled.valid_pct.expect("pooled valid %") - 80.0).abs() < 1e-12);
        assert_eq!(pooled.format_valid_cell(), "80%");

        // Verify `sum_w` takes precedence over `valid_px` (CosLat area weighting),
        // and verify non-zero within-polygon variances combine via parallel variance.
        let mut cos_rows = summary_rows[..2].to_vec();
        // Poly 0: valid_px=100, sum_w=10.0 (equator), mean=1.0, std=2.0
        // Poly 1: valid_px=100, sum_w=30.0 (higher weight), mean=5.0, std=4.0
        // Pooled mean = (10*1 + 30*5) / 40 = 4.0
        // Pooled var  = (10*(4 + 9) + 30*(16 + 1)) / 40 = (130 + 510) / 40 = 16.0 -> std = 4.0
        cos_rows[0].sum_w = 10.0;
        cos_rows[0].mean = Some(1.0);
        cos_rows[0].std_dev = Some(2.0);
        cos_rows[1].sum_w = 30.0;
        cos_rows[1].mean = Some(5.0);
        cos_rows[1].std_dev = Some(4.0);
        let pooled_w = aggregate_zonal_kpi(&cos_rows);
        assert!((pooled_w.mean.expect("weighted mean") - 4.0).abs() < 1e-12);
        assert!((pooled_w.std_dev.expect("weighted std") - 4.0).abs() < 1e-12);

        // Zero total pixels (all Nodata, QA enabled) -> valid_pct is None / "—".
        let mut empty_rows = summary_rows[..1].to_vec();
        empty_rows[0].valid_px = 0;
        empty_rows[0].qa_masked_px = 0;
        empty_rows[0].sum_w = 0.0;
        empty_rows[0].mean = None;
        empty_rows[0].std_dev = None;
        empty_rows[0].qa_masked = QaMaskPercent::NoPixels;
        let pooled_empty = aggregate_zonal_kpi(&empty_rows);
        assert_eq!(pooled_empty.mean, None);
        assert_eq!(pooled_empty.std_dev, None);
        assert_eq!(pooled_empty.valid_pct, None);
        assert_eq!(pooled_empty.format_valid_cell(), "—");

        // QA disabled -> "n/a".
        empty_rows[0].qa_masked = QaMaskPercent::Disabled;
        let pooled_no_qa = aggregate_zonal_kpi(&empty_rows);
        assert!(!pooled_no_qa.qa_enabled);
        assert_eq!(pooled_no_qa.valid_pct, None);
        assert_eq!(pooled_no_qa.format_valid_cell(), "n/a");
    }
}
