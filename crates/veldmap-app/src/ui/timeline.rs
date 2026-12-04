//! Contextual bottom-center floating dark-glass **Timeline** pill
//! (`Order::Background` + `.interactable(true)`), rendered **ONLY** when a
//! temporal layer (`CatalogMosaic`, `Timeline`) or `NasaGibsViirs` basemap is
//! active.
//!
//! Strictly presentation-only (`ui_forbidden`-compliant).

use std::collections::{BTreeMap, BTreeSet};

use eframe::egui;
use veldmap_core::clock::{
    DEFAULT_COMPOSITE_WINDOW_DAYS, SceneClock, SceneEpochComparison, SceneTemporalMode, UtcDate,
    days_in_month,
};

use crate::layers::{
    DiscoveredTick, LayerId, LayerSummary, LayerSummaryKind, find_primary_temporal_layer,
};
use crate::storage::settings::BasemapSelection;

use super::layers::catalog_mosaic::format_catalog_mosaic_status;
use super::shell::SHELL_MARGIN_PT;
use super::theme;
use super::widgets::{
    compact_button, floating_pill_frame, section_header, submitted_with_enter,
    track_response_drag_commit,
};
use super::{BADGE_CLOUD_COLOR, BADGE_RECIPE_COLOR, ERROR_TEXT_COLOR, SELECTION_ACCENT_COLOR};

/// Color for clear-sky acquisition ticks (`< 15%` cloud cover).
const TICK_CLEAR_COLOR: egui::Color32 = egui::Color32::from_rgb(100, 215, 130);
/// Color for partly cloudy acquisition ticks (`15%..50%` cloud cover).
const TICK_PARTLY_CLOUDY_COLOR: egui::Color32 = egui::Color32::from_rgb(240, 195, 85);
/// Color for cloudy acquisition ticks (`>= 50%` cloud cover).
const TICK_CLOUDY_COLOR: egui::Color32 = egui::Color32::from_rgb(220, 110, 100);
/// Color for acquisition ticks with unknown cloud metadata (e.g. local dated folders).
const TICK_UNKNOWN_CLOUD_COLOR: egui::Color32 = egui::Color32::from_rgb(115, 185, 240);

/// Earliest Sentinel-2 L2A archive date (`2017-01-01`).
pub(crate) const SENTINEL2_ARCHIVE_MIN: UtcDate = match UtcDate::new(2017, 1, 1) {
    Some(d) => d,
    None => unreachable!(),
};

/// Earliest NASA GIBS VIIRS SNPP daily imagery date (`2015-11-24`).
pub(crate) const GIBS_VIIRS_ARCHIVE_MIN: UtcDate = match UtcDate::new(2015, 11, 24) {
    Some(d) => d,
    None => unreachable!(),
};

/// Default rolling Timeline browse window span in days (`90` = 3 months).
pub(crate) const DEFAULT_BROWSE_SPAN_DAYS: i64 = 90;

const BROWSE_SPAN_PRESETS: [(i64, &str); 4] = [(30, "1M"), (90, "3M"), (180, "6M"), (365, "1Y")];

const MONTH_ABBREVS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

const DATE_PICKER_WIDTH_PT: f32 = 304.0;

/// Active temporal source driving adaptive Timeline chrome & bounds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum TimelineSourceKind {
    /// Live STAC / Sentinel-2 `CatalogMosaic` (full archive `2017-01-01..=today`,
    /// Single/Cloud-Free toggle, Clouds shelf, Compare).
    #[default]
    CatalogMosaic,
    /// Local dated-folder `Timeline` (no `CatalogMosaic`; clamped to natural
    /// folder bounds, hides Cloud-Free & archive year presets, keeps Compare & ticks).
    LocalTimeline,
    /// `NasaGibsViirs` daily basemap only (no temporal raster layers; compact
    /// Date Picker + window scrubber `2015-11-24..=today`, hides Single/Cloud-Free,
    /// Clouds, and Compare).
    GibsViirsOnly,
}

/// Browse window span mode for the decoupled Timeline scrubber.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TimelineBrowseSpan {
    /// Rolling window of `days` (`30` = 1M, `90` = 3M default, `180` = 6M, `365` = 1Y).
    Days(i64),
    /// Explicit user-selected custom `[start, end]` range.
    Custom { start: UtcDate, end: UtcDate },
}

impl Default for TimelineBrowseSpan {
    fn default() -> Self {
        Self::Days(DEFAULT_BROWSE_SPAN_DAYS)
    }
}

/// Persistent UI browse-window state decoupled from `discovered_ticks` so
/// users are never trapped inside the 1–2 currently cached STAC months.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct TimelineBrowseState {
    pub(crate) span: TimelineBrowseSpan,
    pub(crate) anchor_end: Option<UtcDate>,
    last_active_date: Option<UtcDate>,
}

impl TimelineBrowseState {
    /// Resolve the active `[window_start, window_end]` clamped to
    /// `[archive_min, archive_max]`, automatically recentering whenever
    /// `active_date` moves outside the visible window (while preserving
    /// explicit `«`/`»` window pans when `active_date` itself did not change).
    pub(crate) fn resolve_window(
        &mut self,
        active_date: UtcDate,
        archive_min: UtcDate,
        archive_max: UtcDate,
        comparison: Option<SceneEpochComparison>,
    ) -> (UtcDate, UtcDate) {
        let (min_d, max_d) = if archive_min <= archive_max {
            (archive_min, archive_max)
        } else {
            (archive_max, archive_min)
        };
        let clamped_active = active_date.clamp(min_d, max_d);
        let active_moved = self.last_active_date != Some(clamped_active);
        self.last_active_date = Some(clamped_active);

        let (mut lo, mut hi) = match self.span {
            TimelineBrowseSpan::Days(raw_days) => {
                let span = raw_days.max(7);
                let mut end = self
                    .anchor_end
                    .unwrap_or_else(|| clamped_active.add_days(span / 4).min(max_d))
                    .clamp(min_d, max_d);
                let mut start = end.add_days(-span).max(min_d);
                if end.days_since(start) < span && start == min_d {
                    end = min_d.add_days(span).min(max_d);
                }
                if (active_moved || self.anchor_end.is_none())
                    && (clamped_active < start || clamped_active > end)
                {
                    end = clamped_active.add_days(span / 2).min(max_d);
                    start = end.add_days(-span).max(min_d);
                    if start > clamped_active {
                        start = clamped_active;
                        end = start.add_days(span).min(max_d);
                    }
                    self.anchor_end = Some(end);
                } else if self.anchor_end.is_none() {
                    self.anchor_end = Some(end);
                }
                (start, end)
            }
            TimelineBrowseSpan::Custom { start, end } => {
                let mut s = start.min(end).clamp(min_d, max_d);
                let mut e = start.max(end).clamp(min_d, max_d);
                if active_moved && (clamped_active < s || clamped_active > e) {
                    let width = e.days_since(s).max(7);
                    e = clamped_active.add_days(width / 2).min(max_d);
                    s = e.add_days(-width).max(min_d);
                    if s > clamped_active {
                        s = clamped_active;
                        e = s.add_days(width).min(max_d);
                    }
                    self.span = TimelineBrowseSpan::Custom { start: s, end: e };
                    self.anchor_end = Some(e);
                }
                (s, e)
            }
        };

        if let Some(cmp) = comparison {
            let ca = cmp.epoch_a_date().clamp(min_d, max_d);
            let cb = cmp.epoch_b_date().clamp(min_d, max_d);
            lo = lo.min(ca).min(cb);
            hi = hi.max(ca).max(cb);
        }

        (lo, hi)
    }

    /// Switch to a rolling span preset (`1M`, `3M`, `6M`, `1Y`) centered
    /// cleanly around `active_date`.
    pub(crate) fn set_span_days(
        &mut self,
        days: i64,
        active_date: UtcDate,
        archive_min: UtcDate,
        archive_max: UtcDate,
    ) {
        let span = days.max(7);
        let (min_d, max_d) = if archive_min <= archive_max {
            (archive_min, archive_max)
        } else {
            (archive_max, archive_min)
        };
        let clamped = active_date.clamp(min_d, max_d);
        let mut end = clamped.add_days(span / 4).min(max_d);
        let start = end.add_days(-span).max(min_d);
        if end.days_since(start) < span && start == min_d {
            end = min_d.add_days(span).min(max_d);
        }
        self.span = TimelineBrowseSpan::Days(span);
        self.anchor_end = Some(end);
        self.last_active_date = Some(clamped);
    }

    /// Set an explicit custom `[start, end]` browse period clamped to archive bounds.
    pub(crate) fn set_custom_range(
        &mut self,
        start: UtcDate,
        end: UtcDate,
        archive_min: UtcDate,
        archive_max: UtcDate,
    ) {
        let (min_d, max_d) = if archive_min <= archive_max {
            (archive_min, archive_max)
        } else {
            (archive_max, archive_min)
        };
        let lo = start.min(end).clamp(min_d, max_d);
        let hi = start.max(end).clamp(min_d, max_d);
        self.span = TimelineBrowseSpan::Custom { start: lo, end: hi };
        self.anchor_end = Some(hi);
    }

    /// Shift the browse window backward (`direction < 0`) or forward
    /// (`direction > 0`) by 1 span without forcing `active_date` to jump.
    pub(crate) fn shift_window(
        &mut self,
        direction: i8,
        active_date: UtcDate,
        archive_min: UtcDate,
        archive_max: UtcDate,
    ) {
        let sign = i64::from(direction.signum());
        if sign == 0 {
            return;
        }
        let (min_d, max_d) = if archive_min <= archive_max {
            (archive_min, archive_max)
        } else {
            (archive_max, archive_min)
        };
        let (cur_lo, cur_hi) = self.resolve_window(active_date, min_d, max_d, None);
        let step = cur_hi.days_since(cur_lo).max(30);
        match self.span {
            TimelineBrowseSpan::Days(span_days) => {
                let span = span_days.max(7);
                let min_end = min_d.add_days(span).min(max_d);
                let next_end = cur_hi.add_days(sign * step).clamp(min_end, max_d);
                self.anchor_end = Some(next_end);
            }
            TimelineBrowseSpan::Custom { start, end } => {
                let width = end.days_since(start).max(1);
                let mut next_lo = cur_lo.add_days(sign * step);
                let mut next_hi = next_lo.add_days(width);
                if next_lo < min_d {
                    next_lo = min_d;
                    next_hi = min_d.add_days(width).min(max_d);
                } else if next_hi > max_d {
                    next_hi = max_d;
                    next_lo = max_d.add_days(-width).max(min_d);
                }
                self.span = TimelineBrowseSpan::Custom {
                    start: next_lo,
                    end: next_hi,
                };
                self.anchor_end = Some(next_hi);
            }
        }
    }
}

/// Return `true` only when the scene contains a temporal layer
/// (`CatalogMosaic` or `Timeline`) or `BasemapSelection::NasaGibsViirs` is active.
pub(crate) fn should_show_timeline(
    layers: &[LayerSummary],
    active_basemap: BasemapSelection,
) -> bool {
    if active_basemap == BasemapSelection::NasaGibsViirs {
        return true;
    }
    layers.iter().any(|layer| {
        matches!(
            layer.kind,
            LayerSummaryKind::CatalogMosaic(_) | LayerSummaryKind::Timeline(_)
        )
    })
}

/// Which epoch handle receives direct acquisition-tick clicks / scrubbing while
/// `Compare A <-> B` mode is active.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum CompareDateFocus {
    /// Assign clicked/scrubbed ticks directly to pre-event reference `Epoch A`.
    PreA,
    /// Assign clicked/scrubbed ticks directly to post-event active `Epoch B`.
    #[default]
    PostB,
}

/// Transient UI state for the floating contextual Timeline pill.
#[derive(Clone, Debug)]
pub(crate) struct TimelineState {
    pub(crate) clouds_and_scenes_open: bool,
    pub(crate) compare_focus: CompareDateFocus,
    pub(crate) browse: TimelineBrowseState,
    pub(crate) last_composite_window_days: u16,
    date_input: String,
    date_input_error: Option<String>,
    picker_year: i32,
    custom_start_input: String,
    custom_end_input: String,
    custom_range_error: Option<String>,
    picker_was_open: bool,
}

impl Default for TimelineState {
    fn default() -> Self {
        Self {
            clouds_and_scenes_open: false,
            compare_focus: CompareDateFocus::PostB,
            browse: TimelineBrowseState::default(),
            last_composite_window_days: DEFAULT_COMPOSITE_WINDOW_DAYS,
            date_input: String::new(),
            date_input_error: None,
            picker_year: UtcDate::today_utc().year(),
            custom_start_input: String::new(),
            custom_end_input: String::new(),
            custom_range_error: None,
            picker_was_open: false,
        }
    }
}

impl TimelineState {
    fn sync_picker_drafts(&mut self, focus_date: UtcDate, range_min: UtcDate, range_max: UtcDate) {
        self.date_input = focus_date.format_iso();
        self.date_input_error = None;
        self.picker_year = focus_date.year();
        self.custom_start_input = range_min.format_iso();
        self.custom_end_input = range_max.format_iso();
        self.custom_range_error = None;
    }
}

/// Aggregated temporal context projected from the active raster layer stack
/// for [`show_timeline`].
#[derive(Clone, Debug, Default)]
pub(crate) struct TimelineContext {
    /// Active source kind driving adaptive Timeline UI and archive bounds.
    pub(crate) source_kind: TimelineSourceKind,
    /// Sorted unique acquisition ticks across active `CatalogMosaic` /
    /// `Timeline` layers (with cloud cover, snow/ice %, and eligibility).
    pub(crate) ticks: Vec<DiscoveredTick>,
    /// Primary temporal layer `(layer_id, is_catalog)` controlled by the
    /// timeline (preferring the topmost visible `CatalogMosaic`/`Timeline`
    /// before hidden fallbacks).
    pub(crate) active_temporal_layer: Option<(LayerId, bool)>,
    /// Natural `(first_epoch, last_epoch)` bounds for local dated-folder
    /// `Timeline` layers.
    pub(crate) local_date_bounds: Option<(UtcDate, UtcDate)>,
    /// `true` when the active primary `CatalogMosaic` is `too_coarse`.
    pub(crate) too_coarse: bool,
    /// Active max cloud cover filter (`0..=100%`) on the primary temporal layer.
    pub(crate) max_cloud_cover: Option<f32>,
    /// Winning center-scene acquisition date reported by the active catalog
    /// mosaic, if any.
    pub(crate) winning_center_date: Option<UtcDate>,
    /// Compact scene streaming summary shown inside `▸ Clouds`.
    pub(crate) scene_status: Option<String>,
}

/// Project a [`TimelineContext`] from the read-only layer summaries slice.
pub(crate) fn project_timeline_context(layers: &[LayerSummary]) -> TimelineContext {
    let mut by_date: BTreeMap<UtcDate, DiscoveredTick> = BTreeMap::new();
    let mut record = |tick: DiscoveredTick| {
        let finite_cloud = tick
            .cloud_cover
            .filter(|c| c.is_finite())
            .map(|c| c.clamp(0.0, 100.0));
        let finite_snow = tick
            .snow_ice_percentage
            .filter(|s| s.is_finite())
            .map(|s| s.clamp(0.0, 100.0));
        let normalized = DiscoveredTick {
            date: tick.date,
            cloud_cover: finite_cloud,
            snow_ice_percentage: finite_snow,
            eligible: tick.eligible,
        };
        by_date
            .entry(tick.date)
            .and_modify(|existing| match (existing.cloud_cover, finite_cloud) {
                (Some(cur), Some(next)) if next < cur => *existing = normalized,
                (None, Some(_)) => *existing = normalized,
                _ => {
                    existing.eligible |= normalized.eligible;
                    if existing.snow_ice_percentage.is_none() {
                        existing.snow_ice_percentage = finite_snow;
                    }
                }
            })
            .or_insert(normalized);
    };

    let mut local_min: Option<UtcDate> = None;
    let mut local_max: Option<UtcDate> = None;
    for layer in layers {
        match &layer.kind {
            LayerSummaryKind::CatalogMosaic(cm) => {
                // `CatalogTemporalMosaic::discovered_ticks()` already retains center-tile
                // ticks through regional zoom-out (`<= 1,000 m/px`) and returns empty at
                // orbital zoom so stale cross-region ticks never leak onto the Timeline.
                for &tick in &cm.discovered_ticks {
                    record(tick);
                }
            }
            LayerSummaryKind::Timeline(tl) => {
                let max_cc = tl.max_cloud_cover.unwrap_or(100.0).clamp(0.0, 100.0);
                for ep in &tl.epochs {
                    if let Some(date) = UtcDate::parse_iso(&ep.date_label) {
                        let eligible = ep
                            .cloud_cover
                            .filter(|c| c.is_finite())
                            .is_none_or(|c| c.clamp(0.0, 100.0) <= max_cc + 1e-4);
                        record(DiscoveredTick::new(date, ep.cloud_cover, None, eligible));
                        local_min = Some(local_min.map_or(date, |cur| cur.min(date)));
                        local_max = Some(local_max.map_or(date, |cur| cur.max(date)));
                    }
                }
            }
            _ => {}
        }
    }

    let primary_temporal = find_primary_temporal_layer(layers);
    let source_kind = match primary_temporal.map(|l| &l.kind) {
        Some(LayerSummaryKind::CatalogMosaic(_)) => TimelineSourceKind::CatalogMosaic,
        Some(LayerSummaryKind::Timeline(_)) => TimelineSourceKind::LocalTimeline,
        _ => TimelineSourceKind::GibsViirsOnly,
    };

    let mut ctx = TimelineContext {
        source_kind,
        ticks: by_date.into_values().collect(),
        active_temporal_layer: primary_temporal
            .map(|l| (l.id, matches!(l.kind, LayerSummaryKind::CatalogMosaic(_)))),
        local_date_bounds: local_min.zip(local_max),
        too_coarse: false,
        ..TimelineContext::default()
    };

    if let Some(layer) = primary_temporal {
        match &layer.kind {
            LayerSummaryKind::CatalogMosaic(cm) => {
                ctx.too_coarse = cm.too_coarse;
                ctx.max_cloud_cover = Some(cm.max_cloud_cover);
                ctx.winning_center_date = if layer.visible && !cm.too_coarse {
                    cm.winning_center_date
                } else {
                    None
                };
                ctx.scene_status = Some(format_catalog_mosaic_status(cm));
            }
            LayerSummaryKind::Timeline(tl) => {
                ctx.max_cloud_cover = tl.max_cloud_cover;
                ctx.scene_status = Some(format!(
                    "Timeline · {} / {} epochs",
                    tl.filtered_indices.len(),
                    tl.epochs.len()
                ));
            }
            _ => {}
        }
    }

    ctx
}

/// Resolve the valid `(archive_min, archive_max)` bounds for `context`
/// relative to `today`.
pub(crate) fn archive_bounds_for_context(
    context: &TimelineContext,
    active_date: UtcDate,
    today: UtcDate,
) -> (UtcDate, UtcDate) {
    match context.source_kind {
        TimelineSourceKind::CatalogMosaic => (SENTINEL2_ARCHIVE_MIN, today.max(active_date)),
        TimelineSourceKind::GibsViirsOnly => (GIBS_VIIRS_ARCHIVE_MIN, today.max(active_date)),
        TimelineSourceKind::LocalTimeline => match context.local_date_bounds {
            Some((lo, hi)) => (lo, hi),
            None => (active_date.add_days(-30), active_date),
        },
    }
}

/// Read-only inputs for [`show_timeline`].
pub(crate) struct TimelineInputs<'a> {
    pub(crate) clock: SceneClock,
    /// Full archive bounds `(archive_min, archive_max)` for the active source.
    pub(crate) archive_bounds: (UtcDate, UtcDate),
    /// Currently visible track window `(range_min, range_max)`.
    pub(crate) date_range: (UtcDate, UtcDate),
    pub(crate) context: &'a TimelineContext,
}

/// Collect sorted unique acquisition dates across all loaded `CatalogMosaic`
/// and `Timeline` layers for tick-snapping step buttons.
pub(crate) fn collect_unique_acquisition_dates(layers: &[LayerSummary]) -> Vec<UtcDate> {
    let mut dates = BTreeSet::new();
    for layer in layers {
        match &layer.kind {
            LayerSummaryKind::CatalogMosaic(cm) => {
                for tick in &cm.discovered_ticks {
                    dates.insert(tick.date);
                }
            }
            LayerSummaryKind::Timeline(tl) => {
                for ep in &tl.epochs {
                    if let Some(date) = UtcDate::parse_iso(&ep.date_label) {
                        dates.insert(date);
                    }
                }
            }
            _ => {}
        }
    }
    dates.into_iter().collect()
}

/// Step `current` backward (`direction < 0`) or forward (`direction > 0`) to
/// the previous/next unique acquisition date in `sorted_unique_ticks`, falling
/// back to `±1` calendar day when no earlier/later acquisition tick exists.
pub(crate) fn step_acquisition_date(
    current: UtcDate,
    sorted_unique_ticks: &[UtcDate],
    direction: i8,
) -> UtcDate {
    let sign = i64::from(direction.signum());
    if sign == 0 {
        return current;
    }
    if sign < 0 {
        sorted_unique_ticks
            .iter()
            .copied()
            .rev()
            .find(|&d| d < current)
            .unwrap_or_else(|| current.add_days(-1))
    } else {
        sorted_unique_ticks
            .iter()
            .copied()
            .find(|&d| d > current)
            .unwrap_or_else(|| current.add_days(1))
    }
}

/// User intents emitted by [`show_timeline`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum TimelineAction {
    SetDate(UtcDate),
    SetEpochA(UtcDate),
    StepDays(i64),
    StepAcquisition(i8),
    SetMode(SceneTemporalMode),
    ToggleCompare,
    StepEpochADays(i64),
    StepEpochAAcquisition(i8),
    SetMaxCloudCover {
        layer_id: LayerId,
        is_catalog: bool,
        max_cloud_cover: f32,
        commit: bool,
    },
    /// Smoothly fly camera down to streaming altitude for a `too_coarse` catalog layer.
    ZoomToStreamingAltitude(LayerId),
}

/// Classify a cloud cover percentage into a tick color for the Timeline.
pub(crate) fn tick_cloud_color(cloud_cover: Option<f32>) -> egui::Color32 {
    match cloud_cover {
        Some(cc) if cc.is_finite() && cc < 15.0 => TICK_CLEAR_COLOR,
        Some(cc) if cc.is_finite() && cc < 50.0 => TICK_PARTLY_CLOUDY_COLOR,
        Some(cc) if cc.is_finite() => TICK_CLOUDY_COLOR,
        _ => TICK_UNKNOWN_CLOUD_COLOR,
    }
}

fn date_to_track_x(date: UtcDate, range_min: UtcDate, span_days: i64, rect: egui::Rect) -> f32 {
    if span_days <= 0 {
        return rect.center().x;
    }
    let pad = 6.0;
    let inner_w = (rect.width() - pad * 2.0).max(1.0);
    let offset = date.days_since(range_min).clamp(0, span_days);
    let t = (offset as f64 / span_days as f64) as f32;
    rect.left() + pad + t * inner_w
}

fn track_x_to_date(x: f32, range_min: UtcDate, span_days: i64, rect: egui::Rect) -> UtcDate {
    if span_days <= 0 {
        return range_min;
    }
    let pad = 6.0;
    let inner_w = (rect.width() - pad * 2.0).max(1.0);
    let t = ((x - (rect.left() + pad)) / inner_w).clamp(0.0, 1.0);
    let offset = (f64::from(t) * span_days as f64).round() as i64;
    range_min.add_days(offset.clamp(0, span_days))
}

fn emit_focused_date(
    target: UtcDate,
    clock: SceneClock,
    compare_focus: CompareDateFocus,
    actions: &mut Vec<TimelineAction>,
) {
    if let Some(cmp) = clock.comparison()
        && compare_focus == CompareDateFocus::PreA
    {
        if target != cmp.epoch_a_date() {
            actions.push(TimelineAction::SetEpochA(target));
        }
    } else if target != clock.active_date() {
        actions.push(TimelineAction::SetDate(target));
    }
}

/// Pick the best landing date inside `(year, month)`: prefers the clearest
/// discovered acquisition tick in that month if any, otherwise mid-month
/// (`15th`) clamped cleanly inside `[archive_min, archive_max]`.
fn pick_date_in_month(
    year: i32,
    month: u8,
    archive_min: UtcDate,
    archive_max: UtcDate,
    ticks: &[DiscoveredTick],
) -> UtcDate {
    let best_tick = ticks
        .iter()
        .filter(|t| t.date.year() == year && t.date.month() == month)
        .min_by(|a, b| {
            let ca_v = a.cloud_cover.unwrap_or(50.0);
            let cb_v = b.cloud_cover.unwrap_or(50.0);
            ca_v.total_cmp(&cb_v).then_with(|| b.date.cmp(&a.date))
        })
        .map(|t| t.date);
    if let Some(d) = best_tick {
        return d.clamp(archive_min, archive_max);
    }
    let mid = UtcDate::new(year, month, 15.min(days_in_month(year, month))).unwrap_or(archive_max);
    if mid > archive_max {
        archive_max.add_days(-2).max(archive_min)
    } else {
        mid.clamp(archive_min, archive_max)
    }
}

/// Render the upward-opening **Date & Period Picker** popup above the Timeline.
#[expect(
    clippy::too_many_arguments,
    reason = "Date & Period popover requires clock, source kind, bounds, ticks, anchor rect, and mutable state."
)]
fn show_date_period_popover(
    ctx: &egui::Context,
    anchor_btn_resp: &egui::Response,
    popup_id: egui::Id,
    viewport_rect: egui::Rect,
    clock: SceneClock,
    source_kind: TimelineSourceKind,
    archive_min: UtcDate,
    archive_max: UtcDate,
    range_min: UtcDate,
    range_max: UtcDate,
    ticks: &[DiscoveredTick],
    state: &mut TimelineState,
    actions: &mut Vec<TimelineAction>,
) {
    let is_open = egui::Popup::is_id_open(ctx, popup_id);
    let focus_date = match (clock.comparison(), state.compare_focus) {
        (Some(cmp), CompareDateFocus::PreA) => cmp.epoch_a_date(),
        _ => clock.active_date(),
    };
    if is_open && !state.picker_was_open {
        state.sync_picker_drafts(focus_date, range_min, range_max);
    }
    state.picker_was_open = is_open;

    let left_x = anchor_btn_resp.rect.left().clamp(
        viewport_rect.left() + 8.0,
        (viewport_rect.right() - DATE_PICKER_WIDTH_PT - 8.0).max(viewport_rect.left() + 8.0),
    );
    let anchor_y = (anchor_btn_resp.rect.top() - 8.0).max(viewport_rect.top() + 48.0);
    let is_archive = source_kind != TimelineSourceKind::LocalTimeline;

    egui::Popup::new(
        popup_id,
        ctx.clone(),
        egui::PopupAnchor::Position(egui::pos2(left_x, anchor_y)),
        anchor_btn_resp.layer_id,
    )
    .open_memory(None)
    .align(egui::RectAlign::TOP_START)
    .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
    .frame(
        egui::Frame::NONE
            .fill(theme::POPUP_MENU_BG)
            .stroke(egui::Stroke::new(1.0, theme::HAIRLINE_BORDER_STRONG))
            .corner_radius(theme::RADIUS_CARD)
            .inner_margin(egui::Margin::same(10)),
    )
    .width(DATE_PICKER_WIDTH_PT)
    .show(|ui| {
        let mut close_now = false;
        let header_title = if is_archive {
            "DATE & PERIOD"
        } else {
            "JUMP TO EPOCH"
        };
        ui.horizontal(|ui| {
            section_header(ui, header_title);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(
                    egui::RichText::new(format!("{}–{}", archive_min.year(), archive_max.year()))
                        .small()
                        .monospace()
                        .color(theme::TEXT_MUTED),
                );
            });
        });
        ui.separator();

        // 1. Direct YYYY-MM-DD text input + Go button (Enter submits).
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("Date").small().color(theme::TEXT_MUTED));
            let edit_resp = ui.add(
                egui::TextEdit::singleline(&mut state.date_input)
                    .id_salt("timeline_date_picker_input")
                    .desired_width(116.0)
                    .hint_text("YYYY-MM-DD"),
            );
            if edit_resp.changed() {
                state.date_input_error = None;
            }
            let submitted =
                submitted_with_enter(ui, &edit_resp) || compact_button(ui, "Go").clicked();
            if submitted {
                match UtcDate::parse_iso(&state.date_input) {
                    Some(parsed) => {
                        let clamped = parsed.clamp(archive_min, archive_max);
                        emit_focused_date(clamped, clock, state.compare_focus, actions);
                        state.date_input_error = None;
                        close_now = true;
                    }
                    None => {
                        state.date_input_error =
                            Some("Use YYYY-MM-DD (e.g. 2025-07-15)".to_owned());
                    }
                }
            }
        });
        if let Some(ref err) = state.date_input_error {
            ui.colored_label(ERROR_TEXT_COLOR, egui::RichText::new(err).small());
        }

        if is_archive {
            ui.add_space(4.0);
            // 2. Year selector + 12-Month button grid (Jan..Dec).
            let min_year = archive_min.year();
            let max_year = archive_max.year();
            state.picker_year = state.picker_year.clamp(min_year, max_year);
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(state.picker_year > min_year, egui::Button::new("‹").small())
                    .on_hover_text("Previous year")
                    .clicked()
                {
                    state.picker_year = (state.picker_year - 1).max(min_year);
                }
                egui::ComboBox::from_id_salt("timeline_picker_year_combo")
                    .selected_text(
                        egui::RichText::new(state.picker_year.to_string())
                            .small()
                            .strong(),
                    )
                    .width(74.0)
                    .show_ui(ui, |ui| {
                        for yr in (min_year..=max_year).rev() {
                            ui.selectable_value(&mut state.picker_year, yr, yr.to_string());
                        }
                    });
                if ui
                    .add_enabled(state.picker_year < max_year, egui::Button::new("›").small())
                    .on_hover_text("Next year")
                    .clicked()
                {
                    state.picker_year = (state.picker_year + 1).min(max_year);
                }
            });

            ui.add_space(2.0);
            let cell_w = ((DATE_PICKER_WIDTH_PT - 24.0) / 4.0).floor().max(52.0);
            for row in 0..3usize {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    for col in 0..4usize {
                        let month = (row * 4 + col + 1) as u8;
                        let month_start =
                            UtcDate::new(state.picker_year, month, 1).unwrap_or(archive_min);
                        let month_end = UtcDate::new(
                            state.picker_year,
                            month,
                            days_in_month(state.picker_year, month),
                        )
                        .unwrap_or(archive_max);
                        let enabled = month_end >= archive_min && month_start <= archive_max;
                        let selected =
                            focus_date.year() == state.picker_year && focus_date.month() == month;
                        let btn = egui::Button::new(
                            egui::RichText::new(MONTH_ABBREVS[usize::from(month - 1)])
                                .small()
                                .color(if selected {
                                    SELECTION_ACCENT_COLOR
                                } else if enabled {
                                    theme::TEXT_PRIMARY
                                } else {
                                    theme::TEXT_MUTED
                                }),
                        )
                        .selected(selected)
                        .min_size(egui::vec2(cell_w, 22.0));
                        if ui.add_enabled(enabled, btn).clicked() {
                            let target = pick_date_in_month(
                                state.picker_year,
                                month,
                                archive_min,
                                archive_max,
                                ticks,
                            );
                            emit_focused_date(target, clock, state.compare_focus, actions);
                            close_now = true;
                        }
                    }
                });
            }

            ui.add_space(4.0);
            // 3. Quick jump presets: Latest, -1M, -3M, -6M, -1Y.
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                let latest_live = archive_max.add_days(-2).max(archive_min);
                if compact_button(ui, "Latest")
                    .on_hover_text(format!(
                        "Jump to latest available ({})",
                        latest_live.format_iso()
                    ))
                    .clicked()
                {
                    emit_focused_date(latest_live, clock, state.compare_focus, actions);
                    close_now = true;
                }
                for (label, delta_days) in
                    [("-1M", -30i64), ("-3M", -90), ("-6M", -180), ("-1Y", -365)]
                {
                    if compact_button(ui, label).clicked() {
                        let target = focus_date
                            .add_days(delta_days)
                            .clamp(archive_min, archive_max);
                        emit_focused_date(target, clock, state.compare_focus, actions);
                        close_now = true;
                    }
                }
            });

            ui.separator();
            // 4. Browse Window Span pills: 1M | 3M | 6M | 1Y.
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                ui.label(
                    egui::RichText::new("Window")
                        .small()
                        .color(theme::TEXT_MUTED),
                );
                for (days, lbl) in BROWSE_SPAN_PRESETS {
                    let active = state.browse.span == TimelineBrowseSpan::Days(days);
                    if ui
                        .selectable_label(active, egui::RichText::new(lbl).small().strong())
                        .clicked()
                    {
                        state
                            .browse
                            .set_span_days(days, focus_date, archive_min, archive_max);
                        let (lo, hi) =
                            state
                                .browse
                                .resolve_window(focus_date, archive_min, archive_max, None);
                        state.custom_start_input = lo.format_iso();
                        state.custom_end_input = hi.format_iso();
                        state.custom_range_error = None;
                    }
                }
            });

            // 5. Optional custom Start / End browse period inputs.
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                let s_resp = ui.add(
                    egui::TextEdit::singleline(&mut state.custom_start_input)
                        .id_salt("timeline_custom_start")
                        .desired_width(86.0)
                        .hint_text("Start"),
                );
                ui.label(egui::RichText::new("–").small().color(theme::TEXT_MUTED));
                let e_resp = ui.add(
                    egui::TextEdit::singleline(&mut state.custom_end_input)
                        .id_salt("timeline_custom_end")
                        .desired_width(86.0)
                        .hint_text("End"),
                );
                if s_resp.changed() || e_resp.changed() {
                    state.custom_range_error = None;
                }
                let apply = compact_button(ui, "Apply").clicked()
                    || submitted_with_enter(ui, &s_resp)
                    || submitted_with_enter(ui, &e_resp);
                if apply {
                    match (
                        UtcDate::parse_iso(&state.custom_start_input),
                        UtcDate::parse_iso(&state.custom_end_input),
                    ) {
                        (Some(s), Some(e)) if s > e => {
                            state.custom_range_error =
                                Some("Start date must be on or before end date.".to_owned());
                        }
                        (Some(s), Some(e)) => {
                            state
                                .browse
                                .set_custom_range(s, e, archive_min, archive_max);
                            let lo = s.clamp(archive_min, archive_max);
                            let hi = e.clamp(archive_min, archive_max);
                            if focus_date < lo || focus_date > hi {
                                emit_focused_date(hi, clock, state.compare_focus, actions);
                            }
                            state.custom_range_error = None;
                            close_now = true;
                        }
                        _ => {
                            state.custom_range_error =
                                Some("Enter valid YYYY-MM-DD start & end dates.".to_owned());
                        }
                    }
                }
            });
            if let Some(ref err) = state.custom_range_error {
                ui.colored_label(ERROR_TEXT_COLOR, egui::RichText::new(err).small());
            }
        } else {
            // Local dated-folder Timeline: natural First / Latest quick jumps.
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                if compact_button(ui, "First").clicked() {
                    emit_focused_date(archive_min, clock, state.compare_focus, actions);
                    close_now = true;
                }
                if compact_button(ui, "Latest").clicked() {
                    emit_focused_date(archive_max, clock, state.compare_focus, actions);
                    close_now = true;
                }
            });
        }

        if close_now {
            ui.close();
        }
    });
}

/// Paint the interactive cloud-coded acquisition tick track with optional
/// `«`/`»` archive window steppers and clickable start/end date labels.
#[expect(
    clippy::too_many_arguments,
    reason = "Tick track renders range steppers, clickable labels, ticks, comparison handles, and emits actions."
)]
fn show_tick_track(
    ui: &mut egui::Ui,
    clock: SceneClock,
    source_kind: TimelineSourceKind,
    archive_min: UtcDate,
    archive_max: UtcDate,
    range_min: UtcDate,
    range_max: UtcDate,
    ticks: &[DiscoveredTick],
    date_picker_popup_id: egui::Id,
    state: &mut TimelineState,
    actions: &mut Vec<TimelineAction>,
) {
    let span_days = range_max.days_since(range_min).max(0);
    let active_date = clock.active_date();
    let cmp_opt = clock.comparison();
    let editing_pre_a = cmp_opt.is_some() && state.compare_focus == CompareDateFocus::PreA;
    let show_window_steppers = source_kind != TimelineSourceKind::LocalTimeline;

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        if show_window_steppers {
            let can_prev = range_min > archive_min;
            if ui
                .add_enabled(
                    can_prev,
                    egui::Button::new(egui::RichText::new("«").small()).small(),
                )
                .on_hover_text("Shift browse window backward")
                .clicked()
            {
                state
                    .browse
                    .shift_window(-1, active_date, archive_min, archive_max);
            }
        }

        if ui
            .add(
                egui::Button::new(
                    egui::RichText::new(range_min.format_iso())
                        .small()
                        .monospace()
                        .color(theme::TEXT_MUTED),
                )
                .frame(false),
            )
            .on_hover_text("Click to change date or browse period")
            .clicked()
        {
            egui::Popup::open_id(ui.ctx(), date_picker_popup_id);
        }

        let right_reserve = if show_window_steppers { 104.0 } else { 78.0 };
        let track_w = (ui.available_width() - right_reserve).max(60.0);
        let track_h = if cmp_opt.is_some() { 24.0 } else { 18.0 };
        let (track_rect, resp) =
            ui.allocate_exact_size(egui::vec2(track_w, track_h), egui::Sense::click_and_drag());
        let painter = ui.painter_at(track_rect);

        let rail_y = if cmp_opt.is_some() {
            track_rect.bottom() - 7.0
        } else {
            track_rect.center().y
        };
        painter.rect_filled(
            egui::Rect::from_min_max(
                egui::pos2(track_rect.left() + 4.0, rail_y - 2.0),
                egui::pos2(track_rect.right() - 4.0, rail_y + 2.0),
            ),
            2.0,
            egui::Color32::from_rgba_unmultiplied_const(140, 155, 175, 55),
        );

        if let Some(cmp) = cmp_opt {
            let xa = date_to_track_x(cmp.epoch_a_date(), range_min, span_days, track_rect);
            let xb = date_to_track_x(cmp.epoch_b_date(), range_min, span_days, track_rect);
            let lo_x = xa.min(xb);
            let hi_x = xa.max(xb);
            painter.rect_filled(
                egui::Rect::from_min_max(
                    egui::pos2(lo_x, rail_y - 3.5),
                    egui::pos2(hi_x, rail_y + 3.5),
                ),
                2.0,
                egui::Color32::from_rgba_unmultiplied_const(100, 195, 255, 70),
            );
        }

        let mut hovered_tick: Option<DiscoveredTick> = None;
        let hover_pos = resp.hover_pos();
        let mut best_hover_dist = 7.0_f32;
        for &tick in ticks {
            if tick.date < range_min || tick.date > range_max {
                continue;
            }
            let x = date_to_track_x(tick.date, range_min, span_days, track_rect);
            let color = tick_cloud_color(tick.cloud_cover);
            let tick_rect =
                egui::Rect::from_center_size(egui::pos2(x, rail_y), egui::vec2(3.0, 11.0));
            painter.rect_filled(tick_rect, 1.0, color);
            if let Some(hp) = hover_pos {
                let d = (hp.x - x).abs();
                if d < best_hover_dist {
                    best_hover_dist = d;
                    hovered_tick = Some(tick);
                }
            }
        }

        // Paint playhead / distinct labeled `A` and `B` handles on top of ticks.
        if let Some(cmp) = cmp_opt {
            let xa = date_to_track_x(cmp.epoch_a_date(), range_min, span_days, track_rect);
            let xb = date_to_track_x(cmp.epoch_b_date(), range_min, span_days, track_rect);
            let mut pill_xa = xa;
            let mut pill_xb = xb;
            if (pill_xb - pill_xa).abs() < 16.0 {
                let mid = (pill_xa + pill_xb) * 0.5;
                if pill_xa <= pill_xb {
                    pill_xa = mid - 8.5;
                    pill_xb = mid + 8.5;
                } else {
                    pill_xb = mid - 8.5;
                    pill_xa = mid + 8.5;
                }
            }
            let min_pill_x = track_rect.left() + 8.0;
            let max_pill_x = (track_rect.right() - 8.0).max(min_pill_x);
            pill_xa = pill_xa.clamp(min_pill_x, max_pill_x);
            pill_xb = pill_xb.clamp(min_pill_x, max_pill_x);

            let paint_epoch_handle = |tick_x: f32, badge_x: f32, label: &str, focused: bool| {
                let (stem_color, fill_color, border_color, text_color) = if focused {
                    (
                        SELECTION_ACCENT_COLOR,
                        theme::ACCENT_PRIMARY,
                        theme::ACTIVE_BORDER,
                        egui::Color32::WHITE,
                    )
                } else {
                    (
                        BADGE_CLOUD_COLOR,
                        theme::ELEVATED_CARD_BG,
                        BADGE_CLOUD_COLOR,
                        theme::TEXT_PRIMARY,
                    )
                };
                painter.rect_filled(
                    egui::Rect::from_center_size(egui::pos2(tick_x, rail_y), egui::vec2(2.5, 11.0)),
                    1.0,
                    stem_color,
                );
                let pill_rect = egui::Rect::from_center_size(
                    egui::pos2(badge_x, track_rect.top() + 6.5),
                    egui::vec2(14.0, 12.0),
                );
                painter.rect_filled(pill_rect, 3.0, fill_color);
                painter.rect_stroke(
                    pill_rect,
                    3.0,
                    egui::Stroke::new(1.0, border_color),
                    egui::StrokeKind::Inside,
                );
                painter.text(
                    pill_rect.center(),
                    egui::Align2::CENTER_CENTER,
                    label,
                    egui::FontId::proportional(9.0),
                    text_color,
                );
            };

            if editing_pre_a {
                paint_epoch_handle(xb, pill_xb, "B", false);
                paint_epoch_handle(xa, pill_xa, "A", true);
            } else {
                paint_epoch_handle(xa, pill_xa, "A", false);
                paint_epoch_handle(xb, pill_xb, "B", true);
            }
        } else if active_date >= range_min && active_date <= range_max {
            let playhead_x = date_to_track_x(active_date, range_min, span_days, track_rect);
            painter.rect_filled(
                egui::Rect::from_center_size(egui::pos2(playhead_x, rail_y), egui::vec2(5.0, 16.0)),
                1.5,
                SELECTION_ACCENT_COLOR,
            );
        }

        let click_hint = if editing_pre_a {
            "click to set A"
        } else if cmp_opt.is_some() {
            "click to set B"
        } else {
            "click to jump"
        };
        let tip = if let Some(tick) = hovered_tick {
            let mut parts = vec![tick.date.format_iso()];
            if let Some(pct) = tick.cloud_cover {
                parts.push(format!("{pct:.0}% cloud"));
            }
            if let Some(snow) = tick.snow_ice_percentage
                && snow >= 5.0
            {
                parts.push(format!("{snow:.0}% snow"));
            }
            format!("{} ({click_hint})", parts.join(" · "))
        } else {
            format!(
                "Scrub {} UTC date ({} .. {})",
                if editing_pre_a {
                    "Date A"
                } else if cmp_opt.is_some() {
                    "Date B"
                } else {
                    "active"
                },
                range_min.format_iso(),
                range_max.format_iso()
            )
        };
        let resp = resp.on_hover_text(tip);

        if resp.clicked()
            && let Some(pos) = resp.interact_pointer_pos()
        {
            let snapped = ticks
                .iter()
                .filter(|t| t.date >= range_min && t.date <= range_max)
                .map(|t| {
                    (
                        t.date,
                        (date_to_track_x(t.date, range_min, span_days, track_rect) - pos.x).abs(),
                    )
                })
                .filter(|&(_, dist)| dist <= 7.0)
                .min_by(|a, b| a.1.total_cmp(&b.1))
                .map(|(d, _)| d);
            let target =
                snapped.unwrap_or_else(|| track_x_to_date(pos.x, range_min, span_days, track_rect));
            emit_focused_date(target, clock, state.compare_focus, actions);
        } else if resp.dragged()
            && let Some(pos) = resp.interact_pointer_pos()
        {
            let target = track_x_to_date(pos.x, range_min, span_days, track_rect);
            emit_focused_date(target, clock, state.compare_focus, actions);
        }

        if ui
            .add(
                egui::Button::new(
                    egui::RichText::new(range_max.format_iso())
                        .small()
                        .monospace()
                        .color(theme::TEXT_MUTED),
                )
                .frame(false),
            )
            .on_hover_text("Click to change date or browse period")
            .clicked()
        {
            egui::Popup::open_id(ui.ctx(), date_picker_popup_id);
        }

        if show_window_steppers {
            let can_next = range_max < archive_max;
            if ui
                .add_enabled(
                    can_next,
                    egui::Button::new(egui::RichText::new("»").small()).small(),
                )
                .on_hover_text("Shift browse window forward")
                .clicked()
            {
                state
                    .browse
                    .shift_window(1, active_date, archive_min, archive_max);
            }
        }
    });
}

/// Render the contextual bottom-center floating dark-glass **Timeline** pill
/// (`Order::Background` + `.interactable(true)`), centered in `safe_rect` with
/// width clamped to `(safe_rect.width() - 24.0).clamp(280.0, 620.0)`.
pub(crate) fn show_timeline(
    ctx: &egui::Context,
    viewport_rect: egui::Rect,
    safe_rect: egui::Rect,
    inputs: TimelineInputs<'_>,
    state: &mut TimelineState,
) -> (Vec<TimelineAction>, egui::Rect) {
    let mut actions = Vec::new();
    let active_date = inputs.clock.active_date();
    let (archive_min, archive_max) = if inputs.archive_bounds.0 <= inputs.archive_bounds.1 {
        inputs.archive_bounds
    } else {
        (inputs.archive_bounds.1, inputs.archive_bounds.0)
    };
    let (range_min, range_max) = if inputs.date_range.0 <= inputs.date_range.1 {
        inputs.date_range
    } else {
        (inputs.date_range.1, inputs.date_range.0)
    };
    let source_kind = inputs.context.source_kind;
    let is_catalog = source_kind == TimelineSourceKind::CatalogMosaic;
    let is_gibs_only = source_kind == TimelineSourceKind::GibsViirsOnly;
    let has_ticks = !inputs.context.ticks.is_empty();

    if let SceneTemporalMode::CloudFreeComposite { window_days } = inputs.clock.mode() {
        state.last_composite_window_days = window_days;
    }
    if inputs.clock.comparison().is_none() {
        state.compare_focus = CompareDateFocus::PostB;
    }
    if is_gibs_only {
        state.clouds_and_scenes_open = false;
    }

    let date_picker_popup_id = egui::Id::unique("timeline_date_period_popover");
    let composite_window_popup_id = egui::Id::unique("timeline_composite_window_popover");

    let max_pill_w = if is_gibs_only { 460.0 } else { 620.0 };
    let pill_w = (safe_rect.width() - 24.0).clamp(280.0, max_pill_w);
    let anchor = egui::pos2(
        safe_rect.center().x,
        viewport_rect.bottom() - SHELL_MARGIN_PT,
    );

    let area_resp = egui::Area::new(egui::Id::unique("floating_contextual_timeline"))
        .order(egui::Order::Background)
        .pivot(egui::Align2::CENTER_BOTTOM)
        .fixed_pos(anchor)
        .constrain_to(viewport_rect)
        .interactable(true)
        .show(ctx, |ui| {
            floating_pill_frame()
                .show(ui, |ui| {
                    let inner_w = (pill_w - 20.0).max(260.0);
                    ui.set_width(inner_w);
                    let editing_pre_a = inputs.clock.comparison().is_some()
                        && state.compare_focus == CompareDateFocus::PreA;
                    let cmp_active = inputs.clock.comparison().is_some();
                    let show_compare = inputs.context.active_temporal_layer.is_some() || cmp_active;
                    let split_mode_row = is_catalog && inner_w < 460.0;
                    let needed_right_w = if is_gibs_only {
                        108.0
                    } else if show_compare {
                        142.0
                    } else {
                        72.0
                    };

                    let render_mode_controls =
                        |ui: &mut egui::Ui,
                         state: &mut TimelineState,
                         actions: &mut Vec<TimelineAction>| {
                            let is_single = inputs.clock.mode().is_single_pass();
                            let cf_days = inputs
                                .clock
                                .mode()
                                .window_days()
                                .unwrap_or(state.last_composite_window_days);

                            let single_text = egui::RichText::new("Single")
                                .small()
                                .strong()
                                .color(if is_single {
                                    BADGE_RECIPE_COLOR
                                } else {
                                    theme::TEXT_MUTED
                                });
                            if ui
                                .add(egui::Button::new(single_text).selected(is_single).small())
                                .on_hover_text("Single-pass provenance (exact acquisition date)")
                                .clicked()
                                && !is_single
                            {
                                actions.push(TimelineAction::SetMode(
                                    SceneTemporalMode::SinglePass,
                                ));
                            }

                            let cf_text = egui::RichText::new(format!("Cloud-Free {cf_days}d ▾"))
                                .small()
                                .strong()
                                .color(if !is_single {
                                    BADGE_CLOUD_COLOR
                                } else {
                                    theme::TEXT_MUTED
                                });
                            let cf_btn_resp = ui
                                .add(egui::Button::new(cf_text).selected(!is_single).small())
                                .on_hover_text(if is_single {
                                    "Activate trailing Cloud-Free Composite (click again to change 7d / 14d / 30d window)"
                                } else {
                                    "Trailing Cloud-Free Composite active (click to pick 7d / 14d / 30d window)"
                                });
                            if cf_btn_resp.clicked() {
                                if is_single {
                                    actions.push(TimelineAction::SetMode(
                                        SceneTemporalMode::cloud_free_composite(cf_days),
                                    ));
                                } else {
                                    egui::Popup::toggle_id(ctx, composite_window_popup_id);
                                }
                            }
                            let cf_anchor = egui::pos2(
                                cf_btn_resp.rect.left(),
                                (cf_btn_resp.rect.top() - 6.0).max(viewport_rect.top() + 48.0),
                            );
                            egui::Popup::new(
                                composite_window_popup_id,
                                ctx.clone(),
                                egui::PopupAnchor::Position(cf_anchor),
                                cf_btn_resp.layer_id,
                            )
                            .open_memory(None)
                            .align(egui::RectAlign::TOP_START)
                            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                            .frame(
                                egui::Frame::NONE
                                    .fill(theme::POPUP_MENU_BG)
                                    .stroke(egui::Stroke::new(1.0, theme::HAIRLINE_BORDER_STRONG))
                                    .corner_radius(theme::RADIUS_CARD)
                                    .inner_margin(egui::Margin::same(6)),
                            )
                            .show(|ui| {
                                ui.label(
                                    egui::RichText::new("Composite window")
                                        .small()
                                        .color(theme::TEXT_MUTED),
                                );
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 4.0;
                                    for days in [7u16, 14, 30] {
                                        let active = !is_single && cf_days == days;
                                        if ui
                                            .selectable_label(
                                                active,
                                                egui::RichText::new(format!("{days}d"))
                                                    .small()
                                                    .strong(),
                                            )
                                            .clicked()
                                        {
                                            state.last_composite_window_days = days;
                                            actions.push(TimelineAction::SetMode(
                                                SceneTemporalMode::cloud_free_composite(days),
                                            ));
                                            ui.close();
                                        }
                                    }
                                });
                            });
                        };

                    let render_right_controls =
                        |ui: &mut egui::Ui,
                         right_aligned: bool,
                         state: &mut TimelineState,
                         actions: &mut Vec<TimelineAction>| {
                            let draw_items = |ui: &mut egui::Ui,
                                              rtl: bool,
                                              state: &mut TimelineState,
                                              actions: &mut Vec<TimelineAction>| {
                                ui.spacing_mut().item_spacing.x = 5.0;
                                if is_gibs_only {
                                    ui.label(
                                        egui::RichText::new("NASA GIBS VIIRS")
                                            .small()
                                            .color(theme::TEXT_MUTED),
                                    );
                                    return;
                                }
                                let draw_clouds =
                                    |ui: &mut egui::Ui, state: &mut TimelineState| {
                                        let chevron_label = if state.clouds_and_scenes_open {
                                            "▾ Clouds"
                                        } else {
                                            "▸ Clouds"
                                        };
                                        if ui
                                            .selectable_label(
                                                state.clouds_and_scenes_open,
                                                egui::RichText::new(chevron_label).small(),
                                            )
                                            .on_hover_text(
                                                "Expand cloud cover filter and scene status",
                                            )
                                            .clicked()
                                        {
                                            state.clouds_and_scenes_open =
                                                !state.clouds_and_scenes_open;
                                        }
                                    };
                                let draw_compare = |ui: &mut egui::Ui,
                                                    actions: &mut Vec<TimelineAction>| {
                                    if ui
                                        .selectable_label(
                                            cmp_active,
                                            egui::RichText::new("Compare").small().strong(),
                                        )
                                        .on_hover_text(if cmp_active {
                                            "Exit Epoch A <-> B comparison"
                                        } else {
                                            "1-click Epoch A <-> B comparison (Swipe Curtain or Δ Change Map)"
                                        })
                                        .clicked()
                                    {
                                        actions.push(TimelineAction::ToggleCompare);
                                    }
                                };
                                if rtl {
                                    draw_clouds(ui, state);
                                    if show_compare {
                                        ui.separator();
                                        draw_compare(ui, actions);
                                    }
                                } else {
                                    if show_compare {
                                        draw_compare(ui, actions);
                                        ui.separator();
                                    }
                                    draw_clouds(ui, state);
                                }
                            };
                            if right_aligned {
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| draw_items(ui, true, state, actions),
                                );
                            } else {
                                draw_items(ui, false, state, actions);
                            }
                        };

                    // Row 1: `◀ [ YYYY-MM-DD ▾ ] ▶ | [ Single | Cloud-Free 14d ▾ ] | Compare | ▾ Clouds`
                    // On narrow widths (`inner_w < 460 pt`), split `[ Single | Cloud-Free 14d ▾ ]`
                    // cleanly onto Row 1b and guard right-aligned controls against available width
                    // so widgets NEVER collide or overlap.
                    let mut right_drawn_on_row1 = false;
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        let prev_tip = match (editing_pre_a, has_ticks) {
                            (true, true) => "Previous Pre (A) acquisition (Shift: -1 day)",
                            (true, false) => "Previous Pre (A) day (-1 day)",
                            (false, true) => "Previous acquisition (Shift: -1 day)",
                            (false, false) => "Previous day (-1 day)",
                        };
                        if ui.small_button("◀").on_hover_text(prev_tip).clicked() {
                            let shift_held = ui.input(|i| i.modifiers.shift);
                            let action = match (editing_pre_a, shift_held) {
                                (true, true) => TimelineAction::StepEpochADays(-1),
                                (true, false) => TimelineAction::StepEpochAAcquisition(-1),
                                (false, true) => TimelineAction::StepDays(-1),
                                (false, false) => TimelineAction::StepAcquisition(-1),
                            };
                            actions.push(action);
                        }

                        // Clickable `[ YYYY-MM-DD ▾ ]` Date & Period Popover trigger.
                        let displayed_date = active_date.format_iso();
                        let picker_open = egui::Popup::is_id_open(ctx, date_picker_popup_id);
                        let date_btn_resp = ui
                            .add(
                                egui::Button::new(
                                    egui::RichText::new(format!("{displayed_date} ▾"))
                                        .small()
                                        .monospace()
                                        .strong()
                                        .color(theme::TEXT_PRIMARY),
                                )
                                .selected(picker_open)
                                .small(),
                            )
                            .on_hover_text("Pick date, year/month, or browse window");
                        if date_btn_resp.clicked() {
                            egui::Popup::toggle_id(ctx, date_picker_popup_id);
                        }
                        show_date_period_popover(
                            ctx,
                            &date_btn_resp,
                            date_picker_popup_id,
                            viewport_rect,
                            inputs.clock,
                            source_kind,
                            archive_min,
                            archive_max,
                            range_min,
                            range_max,
                            &inputs.context.ticks,
                            state,
                            &mut actions,
                        );

                        let next_tip = match (editing_pre_a, has_ticks) {
                            (true, true) => "Next Pre (A) acquisition (Shift: +1 day)",
                            (true, false) => "Next Pre (A) day (+1 day)",
                            (false, true) => "Next acquisition (Shift: +1 day)",
                            (false, false) => "Next day (+1 day)",
                        };
                        if ui.small_button("▶").on_hover_text(next_tip).clicked() {
                            let shift_held = ui.input(|i| i.modifiers.shift);
                            let action = match (editing_pre_a, shift_held) {
                                (true, true) => TimelineAction::StepEpochADays(1),
                                (true, false) => TimelineAction::StepEpochAAcquisition(1),
                                (false, true) => TimelineAction::StepDays(1),
                                (false, false) => TimelineAction::StepAcquisition(1),
                            };
                            actions.push(action);
                        }

                        // Inline `[ Single | Cloud-Free 14d ▾ ]` on wide desktop widths.
                        if is_catalog && !split_mode_row {
                            ui.separator();
                            render_mode_controls(ui, state, &mut actions);
                        }

                        if ui.available_width() >= needed_right_w {
                            render_right_controls(ui, true, state, &mut actions);
                            right_drawn_on_row1 = true;
                        }
                    });

                    if split_mode_row || !right_drawn_on_row1 {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            if split_mode_row {
                                render_mode_controls(ui, state, &mut actions);
                            }
                            if !right_drawn_on_row1 {
                                let right_aligned =
                                    split_mode_row && ui.available_width() >= needed_right_w;
                                render_right_controls(ui, right_aligned, state, &mut actions);
                            }
                        });
                    }

                    // Compact Row 2 (only when Compare Dates is active and not GIBS-only):
                    // strictly focused on picking Date A and Date B (`A: YYYY-MM-DD ↔ B: YYYY-MM-DD`).
                    if !is_gibs_only
                        && let Some(cmp) = inputs.clock.comparison()
                    {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            let pre_active = state.compare_focus == CompareDateFocus::PreA;
                            let post_active = state.compare_focus == CompareDateFocus::PostB;
                            if ui
                                .selectable_label(
                                    pre_active,
                                    egui::RichText::new(format!(
                                        "A: {}",
                                        cmp.epoch_a_date().format_iso()
                                    ))
                                    .small()
                                    .monospace(),
                                )
                                .on_hover_text(
                                    "Focus Date A: click any acquisition tick below to assign Epoch A",
                                )
                                .clicked()
                            {
                                state.compare_focus = CompareDateFocus::PreA;
                            }
                            ui.label(egui::RichText::new("↔").small().color(theme::TEXT_MUTED));
                            if ui
                                .selectable_label(
                                    post_active,
                                    egui::RichText::new(format!(
                                        "B: {}",
                                        cmp.epoch_b_date().format_iso()
                                    ))
                                    .small()
                                    .monospace(),
                                )
                                .on_hover_text(
                                    "Focus Date B: click any acquisition tick below to assign Epoch B",
                                )
                                .clicked()
                            {
                                state.compare_focus = CompareDateFocus::PostB;
                            }
                            if ui.available_width() >= 140.0 {
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        ui.label(
                                            egui::RichText::new("Click track to set A / B")
                                                .small()
                                                .color(theme::TEXT_MUTED),
                                        );
                                    },
                                );
                            }
                        });
                    }

                    // Track Row: clear hint + [Zoom in] CTA only when orbital-coarse
                    // (zero center-tile ticks); regional zoom-out keeps Timeline ticks alive.
                    if is_catalog
                        && inputs.context.too_coarse
                        && inputs.context.ticks.is_empty()
                        && let Some((layer_id, true)) = inputs.context.active_temporal_layer
                    {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            ui.label(
                                egui::RichText::new("Zoom in to view acquisitions here")
                                    .small()
                                    .color(theme::TEXT_MUTED),
                            );
                            if compact_button(ui, "Zoom in")
                                .on_hover_text(
                                    "Fly smoothly to 10 m Sentinel-2 streaming altitude",
                                )
                                .clicked()
                            {
                                actions.push(TimelineAction::ZoomToStreamingAltitude(layer_id));
                            }
                        });
                    } else {
                        show_tick_track(
                            ui,
                            inputs.clock,
                            source_kind,
                            archive_min,
                            archive_max,
                            range_min,
                            range_max,
                            &inputs.context.ticks,
                            date_picker_popup_id,
                            state,
                            &mut actions,
                        );
                    }

                    // Optional expandable `▸ Clouds` shelf (hidden on GIBS-only).
                    if !is_gibs_only && state.clouds_and_scenes_open {
                        ui.separator();
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            let mut has_ctrl = false;

                            if let Some((layer_id, is_cat)) = inputs.context.active_temporal_layer {
                                has_ctrl = true;
                                let mut max_cc = inputs.context.max_cloud_cover.unwrap_or(80.0);
                                ui.label(egui::RichText::new("Max cloud").small());
                                let r = ui.add(
                                    egui::Slider::new(&mut max_cc, 0.0..=100.0)
                                        .step_by(5.0)
                                        .suffix("%")
                                        .fixed_decimals(0),
                                );
                                if let Some(commit) =
                                    track_response_drag_commit(ui, ("ribbon_cloud", layer_id), &r)
                                        .into_commit()
                                {
                                    actions.push(TimelineAction::SetMaxCloudCover {
                                        layer_id,
                                        is_catalog: is_cat,
                                        max_cloud_cover: max_cc,
                                        commit,
                                    });
                                }
                            }

                            if inputs.clock.comparison().is_some() {
                                if has_ctrl {
                                    ui.separator();
                                }
                                ui.label(egui::RichText::new("Ref A:").small());
                                for (lbl, delta) in
                                    [("-30d", -30), ("-7d", -7), ("+7d", 7), ("+30d", 30)]
                                {
                                    if ui.small_button(lbl).clicked() {
                                        actions.push(TimelineAction::StepEpochADays(delta));
                                    }
                                }
                            }
                        });

                        // Single non-wrapping telemetry summary line (zero broken "acquisitions" wrap).
                        let mut summary_parts = Vec::new();
                        if let Some(status) = &inputs.context.scene_status {
                            summary_parts.push(status.clone());
                        }
                        let tick_count = inputs.context.ticks.len();
                        if tick_count > 0 {
                            summary_parts.push(format!(
                                "{tick_count} acquisition{}",
                                if tick_count == 1 { "" } else { "s" }
                            ));
                        }
                        if !summary_parts.is_empty() {
                            let summary_line = summary_parts.join(" · ");
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(&summary_line)
                                        .small()
                                        .color(theme::TEXT_MUTED),
                                )
                                .truncate(),
                            )
                            .on_hover_text(summary_line);
                        }
                    }
                })
                .response
                .rect
        });

    (actions, area_resp.inner)
}

#[cfg(test)]
#[path = "timeline_tests.rs"]
mod tests;
