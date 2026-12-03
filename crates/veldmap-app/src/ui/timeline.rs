//! Contextual bottom-center floating dark-glass **Timeline** pill
//! (`Order::Background` + `.interactable(true)`), rendered **ONLY** when a
//! temporal layer (`CatalogMosaic`, `Timeline`) or `NasaGibsViirs` basemap is
//! active.
//!
//! Strictly presentation-only (`ui_forbidden`-compliant).

use std::collections::{BTreeMap, BTreeSet};

use eframe::egui;
use veldmap_core::clock::{DEFAULT_COMPOSITE_WINDOW_DAYS, SceneClock, SceneTemporalMode, UtcDate};
use veldmap_core::expr::DiffSign;

use crate::layers::{
    CatalogMosaicCompareMode, LayerId, LayerSummary, LayerSummaryKind, TimelineCompareMode,
    find_primary_temporal_layer,
};
use crate::storage::settings::BasemapSelection;

use super::layers::catalog_mosaic::format_catalog_mosaic_status;
use super::shell::SHELL_MARGIN_PT;
use super::theme;
use super::widgets::{floating_pill_frame, track_response_drag_commit};
use super::{BADGE_CLOUD_COLOR, BADGE_RECIPE_COLOR, SELECTION_ACCENT_COLOR};

/// Color for clear-sky acquisition ticks (`< 15%` cloud cover).
const TICK_CLEAR_COLOR: egui::Color32 = egui::Color32::from_rgb(100, 215, 130);
/// Color for partly cloudy acquisition ticks (`15%..50%` cloud cover).
const TICK_PARTLY_CLOUDY_COLOR: egui::Color32 = egui::Color32::from_rgb(240, 195, 85);
/// Color for cloudy acquisition ticks (`>= 50%` cloud cover).
const TICK_CLOUDY_COLOR: egui::Color32 = egui::Color32::from_rgb(220, 110, 100);
/// Color for acquisition ticks with unknown cloud metadata (e.g. local dated folders).
const TICK_UNKNOWN_CLOUD_COLOR: egui::Color32 = egui::Color32::from_rgb(115, 185, 240);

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
#[derive(Clone, Debug, Default)]
pub(crate) struct TimelineState {
    pub(crate) clouds_and_scenes_open: bool,
    pub(crate) compare_focus: CompareDateFocus,
}

/// Active temporal comparison mode surfaced on the Timeline pill.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum TimelineCompareChoice {
    #[default]
    Off,
    EpochSwipe,
    ScalarDiff,
    CrossFade,
}

/// Aggregated temporal context projected from the active raster layer stack
/// for [`show_timeline`].
#[derive(Clone, Debug, Default)]
pub(crate) struct TimelineContext {
    /// Sorted unique `(date, min_cloud_cover)` acquisition ticks across active
    /// `CatalogMosaic` / `Timeline` layers.
    pub(crate) ticks: Vec<(UtcDate, Option<f32>)>,
    /// Primary temporal layer `(layer_id, is_catalog)` controlled by the
    /// timeline (preferring the topmost visible `CatalogMosaic`/`Timeline`
    /// before hidden fallbacks).
    pub(crate) active_temporal_layer: Option<(LayerId, bool)>,
    /// Active max cloud cover filter (`0..=100%`) on the primary temporal layer.
    pub(crate) max_cloud_cover: Option<f32>,
    /// Current comparison mode on the primary temporal layer.
    pub(crate) compare_choice: TimelineCompareChoice,
    /// Whether the primary temporal layer currently supports `Δ` scalar diff.
    pub(crate) supports_scalar_diff: bool,
    /// Whether the primary temporal layer currently supports RGB cross-fade.
    pub(crate) supports_cross_fade: bool,
    /// Active recipe's [`DiffSign`] (`PostMinusPre` vs `PreMinusPost`).
    pub(crate) diff_sign: DiffSign,
    /// Short human-readable diff label (e.g. `"Δ Map (B−A)"` or `"dNBR (A−B)"`).
    pub(crate) diff_label: String,
    /// Winning center-scene acquisition date reported by the active catalog
    /// mosaic, if any.
    pub(crate) winning_center_date: Option<UtcDate>,
    /// Compact scene streaming summary shown inside `▸ Clouds & Scenes`.
    pub(crate) scene_status: Option<String>,
}

/// Project a [`TimelineContext`] from the read-only layer summaries slice.
pub(crate) fn project_timeline_context(layers: &[LayerSummary]) -> TimelineContext {
    let mut by_date: BTreeMap<UtcDate, Option<f32>> = BTreeMap::new();
    let mut record = |date: UtcDate, cloud: Option<f32>| {
        let finite = cloud.filter(|c| c.is_finite()).map(|c| c.clamp(0.0, 100.0));
        by_date
            .entry(date)
            .and_modify(|existing| match (*existing, finite) {
                (Some(cur), Some(next)) if next < cur => *existing = Some(next),
                (None, Some(next)) => *existing = Some(next),
                _ => {}
            })
            .or_insert(finite);
    };

    for layer in layers {
        match &layer.kind {
            LayerSummaryKind::CatalogMosaic(cm) => {
                for &(date, cc) in &cm.discovered_ticks {
                    record(date, cc);
                }
            }
            LayerSummaryKind::Timeline(tl) => {
                for ep in &tl.epochs {
                    if let Some(date) = UtcDate::parse_iso(&ep.date_label) {
                        record(date, ep.cloud_cover);
                    }
                }
            }
            _ => {}
        }
    }

    let primary_temporal = find_primary_temporal_layer(layers);

    let mut ctx = TimelineContext {
        ticks: by_date.into_iter().collect(),
        active_temporal_layer: primary_temporal
            .map(|l| (l.id, matches!(l.kind, LayerSummaryKind::CatalogMosaic(_)))),
        diff_sign: DiffSign::PostMinusPre,
        diff_label: "Δ Change (B−A)".to_owned(),
        ..TimelineContext::default()
    };

    if let Some(layer) = primary_temporal {
        match &layer.kind {
            LayerSummaryKind::CatalogMosaic(cm) => {
                ctx.max_cloud_cover = Some(cm.max_cloud_cover);
                ctx.winning_center_date = if layer.visible && !cm.too_coarse {
                    cm.winning_center_date
                } else {
                    None
                };
                ctx.supports_scalar_diff = cm.lens.is_analytical() && cm.band_math.is_scalar;
                ctx.supports_cross_fade = !ctx.supports_scalar_diff;
                ctx.diff_sign = cm.band_math.diff_sign;
                ctx.diff_label = format_diff_button_label(cm.band_math.diff_sign, &cm.lens.label());
                ctx.compare_choice = if !cm.has_clock_comparison {
                    TimelineCompareChoice::Off
                } else {
                    match cm.compare {
                        CatalogMosaicCompareMode::Single => TimelineCompareChoice::Off,
                        CatalogMosaicCompareMode::EpochSwipe => TimelineCompareChoice::EpochSwipe,
                        CatalogMosaicCompareMode::ScalarDiff => TimelineCompareChoice::ScalarDiff,
                        CatalogMosaicCompareMode::CrossFade { .. } => {
                            TimelineCompareChoice::CrossFade
                        }
                    }
                };
                ctx.scene_status = Some(format_catalog_mosaic_status(cm));
            }
            LayerSummaryKind::Timeline(tl) => {
                ctx.max_cloud_cover = tl.max_cloud_cover;
                ctx.supports_scalar_diff = tl.supports_scalar_diff;
                ctx.supports_cross_fade = tl.supports_cross_fade;
                let diff_sign = tl
                    .band_math
                    .as_ref()
                    .map_or(DiffSign::PostMinusPre, |bm| bm.diff_sign);
                ctx.diff_sign = diff_sign;
                let recipe = tl
                    .band_math
                    .as_ref()
                    .map_or("Change", |bm| bm.recipe_label.as_str());
                ctx.diff_label = format_diff_button_label(diff_sign, recipe);
                ctx.compare_choice = match tl.compare {
                    TimelineCompareMode::Single => TimelineCompareChoice::Off,
                    TimelineCompareMode::EpochSwipe { .. } => TimelineCompareChoice::EpochSwipe,
                    TimelineCompareMode::ScalarDiff { .. } => TimelineCompareChoice::ScalarDiff,
                    TimelineCompareMode::CrossFade { .. } => TimelineCompareChoice::CrossFade,
                };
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

fn format_diff_button_label(sign: DiffSign, lens_label: &str) -> String {
    match sign {
        DiffSign::PreMinusPost => {
            if lens_label.eq_ignore_ascii_case("NBR") {
                "dNBR (A−B)".to_owned()
            } else {
                "Δ Map (A−B)".to_owned()
            }
        }
        DiffSign::PostMinusPre => "Δ Map (B−A)".to_owned(),
    }
}

/// Read-only inputs for [`show_timeline`].
pub(crate) struct TimelineInputs<'a> {
    pub(crate) clock: SceneClock,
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
                for &(date, _) in &cm.discovered_ticks {
                    dates.insert(date);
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
    SetCompareChoice(TimelineCompareChoice),
    StepEpochADays(i64),
    StepEpochAAcquisition(i8),
    SetMaxCloudCover {
        layer_id: LayerId,
        is_catalog: bool,
        max_cloud_cover: f32,
        commit: bool,
    },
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

/// Paint the interactive cloud-coded acquisition tick track and emit
/// [`TimelineAction::SetDate`] (or [`TimelineAction::SetEpochA`] when Compare
/// mode is active with `Pre (A)` focus) on click or scrub.
fn show_tick_track(
    ui: &mut egui::Ui,
    clock: SceneClock,
    compare_focus: CompareDateFocus,
    range_min: UtcDate,
    range_max: UtcDate,
    ticks: &[(UtcDate, Option<f32>)],
    actions: &mut Vec<TimelineAction>,
) {
    let span_days = range_max.days_since(range_min).max(0);
    let active_date = clock.active_date();
    let cmp_opt = clock.comparison();
    let editing_pre_a = cmp_opt.is_some() && compare_focus == CompareDateFocus::PreA;

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        ui.label(
            egui::RichText::new(range_min.format_iso())
                .small()
                .monospace()
                .color(theme::TEXT_MUTED),
        );
        let track_w = (ui.available_width() - 88.0).max(60.0);
        let (track_rect, resp) =
            ui.allocate_exact_size(egui::vec2(track_w, 18.0), egui::Sense::click_and_drag());
        let painter = ui.painter_at(track_rect);

        let rail_y = track_rect.center().y;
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
            let a_size = if editing_pre_a {
                egui::vec2(5.0, 16.0)
            } else {
                egui::vec2(4.0, 14.0)
            };
            painter.rect_filled(
                egui::Rect::from_center_size(egui::pos2(xa, rail_y), a_size),
                1.5,
                if editing_pre_a {
                    SELECTION_ACCENT_COLOR
                } else {
                    BADGE_CLOUD_COLOR
                },
            );
        }

        let mut hovered_tick: Option<(UtcDate, Option<f32>)> = None;
        let hover_pos = resp.hover_pos();
        let mut best_hover_dist = 7.0_f32;
        for &(date, cloud_cover) in ticks {
            if date < range_min || date > range_max {
                continue;
            }
            let x = date_to_track_x(date, range_min, span_days, track_rect);
            let color = tick_cloud_color(cloud_cover);
            let tick_rect =
                egui::Rect::from_center_size(egui::pos2(x, rail_y), egui::vec2(3.0, 12.0));
            painter.rect_filled(tick_rect, 1.0, color);
            if let Some(hp) = hover_pos {
                let d = (hp.x - x).abs();
                if d < best_hover_dist {
                    best_hover_dist = d;
                    hovered_tick = Some((date, cloud_cover));
                }
            }
        }

        let playhead_x = date_to_track_x(active_date, range_min, span_days, track_rect);
        let b_size = if editing_pre_a {
            egui::vec2(4.0, 14.0)
        } else {
            egui::vec2(5.0, 16.0)
        };
        painter.rect_filled(
            egui::Rect::from_center_size(egui::pos2(playhead_x, rail_y), b_size),
            1.5,
            if editing_pre_a {
                BADGE_CLOUD_COLOR
            } else {
                SELECTION_ACCENT_COLOR
            },
        );

        let click_hint = if editing_pre_a {
            "click to set Pre (A)"
        } else if cmp_opt.is_some() {
            "click to set Post (B)"
        } else {
            "click to jump"
        };
        let tip = if let Some((d, cc)) = hovered_tick {
            match cc {
                Some(pct) => format!("{} · {pct:.0}% cloud ({click_hint})", d.format_iso()),
                None => format!("{} ({click_hint})", d.format_iso()),
            }
        } else {
            format!(
                "Scrub {} UTC date ({} .. {})",
                if editing_pre_a {
                    "Pre (A)"
                } else if cmp_opt.is_some() {
                    "Post (B)"
                } else {
                    "active"
                },
                range_min.format_iso(),
                range_max.format_iso()
            )
        };
        let resp = resp.on_hover_text(tip);

        let emit_target = |target: UtcDate, actions: &mut Vec<TimelineAction>| {
            if let Some(cmp) = cmp_opt
                && compare_focus == CompareDateFocus::PreA
            {
                if target != cmp.epoch_a_date() {
                    actions.push(TimelineAction::SetEpochA(target));
                }
            } else if target != active_date {
                actions.push(TimelineAction::SetDate(target));
            }
        };
        if resp.clicked()
            && let Some(pos) = resp.interact_pointer_pos()
        {
            let snapped = ticks
                .iter()
                .filter(|&&(d, _)| d >= range_min && d <= range_max)
                .map(|&(d, _)| {
                    (
                        d,
                        (date_to_track_x(d, range_min, span_days, track_rect) - pos.x).abs(),
                    )
                })
                .filter(|&(_, dist)| dist <= 7.0)
                .min_by(|a, b| a.1.total_cmp(&b.1))
                .map(|(d, _)| d);
            let target =
                snapped.unwrap_or_else(|| track_x_to_date(pos.x, range_min, span_days, track_rect));
            emit_target(target, actions);
        } else if resp.dragged()
            && let Some(pos) = resp.interact_pointer_pos()
        {
            let target = track_x_to_date(pos.x, range_min, span_days, track_rect);
            emit_target(target, actions);
        }

        ui.label(
            egui::RichText::new(range_max.format_iso())
                .small()
                .monospace()
                .color(theme::TEXT_MUTED),
        );
    });
}

/// Render the contextual bottom-center floating dark-glass **Timeline** pill
/// (`Order::Background` + `.interactable(true)`), centered in `safe_rect` with
/// width clamped to `(safe_rect.width() - 24.0).clamp(280.0, 620.0)`.
///
/// Compare `A↔B` (`Pre (A) ↔ Post (B) [Swipe | Δ]`) wraps cleanly onto a
/// compact 2nd row inside the pill so the bar stays balanced and bounded.
pub(crate) fn show_timeline(
    ctx: &egui::Context,
    viewport_rect: egui::Rect,
    safe_rect: egui::Rect,
    inputs: TimelineInputs<'_>,
    state: &mut TimelineState,
) -> (Vec<TimelineAction>, egui::Rect) {
    let mut actions = Vec::new();
    let active_date = inputs.clock.active_date();
    let (range_min, range_max) = if inputs.date_range.0 <= inputs.date_range.1 {
        inputs.date_range
    } else {
        (inputs.date_range.1, inputs.date_range.0)
    };
    let active_iso = active_date.format_iso();
    let single_pass_iso = inputs
        .context
        .winning_center_date
        .unwrap_or(active_date)
        .format_iso();
    let has_ticks = !inputs.context.ticks.is_empty();

    if inputs.clock.comparison().is_none() {
        state.compare_focus = CompareDateFocus::PostB;
    }

    let pill_w = (safe_rect.width() - 24.0).clamp(280.0, 620.0);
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
                    ui.set_width((pill_w - 20.0).max(260.0));
                    let editing_pre_a = inputs.clock.comparison().is_some()
                        && state.compare_focus == CompareDateFocus::PreA;

                    // Row 1: Step buttons, Single Pass / Cloud-Free pill, Clouds shelf toggle, Compare A↔B.
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 5.0;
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

                        let cmp_active = inputs.clock.comparison().is_some();
                        let (mode_pill_label, next_mode, mode_tip) =
                            match (cmp_active, inputs.clock.mode()) {
                                (true, SceneTemporalMode::SinglePass) => (
                                    "Compare A↔B".to_owned(),
                                    SceneTemporalMode::cloud_free_composite(
                                        DEFAULT_COMPOSITE_WINDOW_DAYS,
                                    ),
                                    "Dual-epoch comparison (Single Pass; click to switch to 14-day Cloud-Free Composite)",
                                ),
                                (true, SceneTemporalMode::CloudFreeComposite { window_days }) => (
                                    format!("Compare A↔B ({window_days}d)"),
                                    SceneTemporalMode::SinglePass,
                                    "Dual-epoch comparison (trailing Cloud-Free Composite; click to switch back to Single Pass)",
                                ),
                                (false, SceneTemporalMode::SinglePass) => (
                                    format!("Single Pass · {single_pass_iso}"),
                                    SceneTemporalMode::cloud_free_composite(
                                        DEFAULT_COMPOSITE_WINDOW_DAYS,
                                    ),
                                    "Single-pass provenance (exact acquisition date; click to switch to 14-day Cloud-Free Composite)",
                                ),
                                (false, SceneTemporalMode::CloudFreeComposite { window_days }) => (
                                    format!("Cloud-Free ({window_days}d) · {active_iso}"),
                                    SceneTemporalMode::SinglePass,
                                    "Trailing cloud-free composite mode (click to switch back to Single Pass provenance)",
                                ),
                            };
                        let is_composite = matches!(
                            inputs.clock.mode(),
                            SceneTemporalMode::CloudFreeComposite { .. }
                        );
                        let pill_text = if is_composite {
                            egui::RichText::new(mode_pill_label)
                                .small()
                                .strong()
                                .color(BADGE_CLOUD_COLOR)
                        } else {
                            egui::RichText::new(mode_pill_label)
                                .small()
                                .strong()
                                .color(BADGE_RECIPE_COLOR)
                        };
                        if ui
                            .add(egui::Button::new(pill_text).small())
                            .on_hover_text(mode_tip)
                            .clicked()
                        {
                            actions.push(TimelineAction::SetMode(next_mode));
                        }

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

                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 5.0;
                            let cmp_active = inputs.clock.comparison().is_some();
                            if inputs.context.active_temporal_layer.is_some() || cmp_active {
                                if ui
                                    .selectable_label(
                                        cmp_active,
                                        egui::RichText::new("Compare A↔B").small().strong(),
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
                                ui.separator();
                            }

                            let chevron_label = if state.clouds_and_scenes_open {
                                "▾ Clouds & Scenes"
                            } else {
                                "▸ Clouds & Scenes"
                            };
                            if ui
                                .selectable_label(
                                    state.clouds_and_scenes_open,
                                    egui::RichText::new(chevron_label).small(),
                                )
                                .on_hover_text(
                                    "Expand cloud cover filter, composite window, and scene status",
                                )
                                .clicked()
                            {
                                state.clouds_and_scenes_open = !state.clouds_and_scenes_open;
                            }
                        });
                    });

                    // Compact Row 2 (only when Compare A↔B is active):
                    // `Pre (A) YYYY-MM-DD ↔ Post (B) YYYY-MM-DD | [Swipe | Δ / Fade]`.
                    if let Some(cmp) = inputs.clock.comparison() {
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = 5.0;
                            let pre_active = state.compare_focus == CompareDateFocus::PreA;
                            let post_active = state.compare_focus == CompareDateFocus::PostB;
                            if ui
                                .selectable_label(
                                    pre_active,
                                    egui::RichText::new(format!(
                                        "Pre (A) {}",
                                        cmp.epoch_a_date().format_iso()
                                    ))
                                    .small()
                                    .monospace(),
                                )
                                .on_hover_text(
                                    "Focus Pre (A): click any acquisition tick below to assign pre-event Epoch A directly",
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
                                        "Post (B) {}",
                                        cmp.epoch_b_date().format_iso()
                                    ))
                                    .small()
                                    .monospace(),
                                )
                                .on_hover_text(
                                    "Focus Post (B): click any acquisition tick below to assign post-event Epoch B directly",
                                )
                                .clicked()
                            {
                                state.compare_focus = CompareDateFocus::PostB;
                            }

                            ui.separator();

                            let swipe_sel =
                                inputs.context.compare_choice == TimelineCompareChoice::EpochSwipe;
                            if ui
                                .selectable_label(swipe_sel, egui::RichText::new("Swipe").small())
                                .on_hover_text("Split-screen Epoch A <-> B Swipe Curtain")
                                .clicked()
                                && !swipe_sel
                            {
                                actions.push(TimelineAction::SetCompareChoice(
                                    TimelineCompareChoice::EpochSwipe,
                                ));
                            }
                            if inputs.context.supports_scalar_diff {
                                let diff_sel = inputs.context.compare_choice
                                    == TimelineCompareChoice::ScalarDiff;
                                let diff_tip = match inputs.context.diff_sign {
                                    DiffSign::PreMinusPost => {
                                        "Dual-epoch scalar change map (Pre A − Post B, e.g. USGS dNBR)"
                                    }
                                    DiffSign::PostMinusPre => {
                                        "Dual-epoch scalar change map (Post B − Pre A)"
                                    }
                                };
                                if ui
                                    .selectable_label(
                                        diff_sel,
                                        egui::RichText::new(&inputs.context.diff_label).small(),
                                    )
                                    .on_hover_text(diff_tip)
                                    .clicked()
                                    && !diff_sel
                                {
                                    actions.push(TimelineAction::SetCompareChoice(
                                        TimelineCompareChoice::ScalarDiff,
                                    ));
                                }
                            } else if inputs.context.supports_cross_fade {
                                let fade_sel = inputs.context.compare_choice
                                    == TimelineCompareChoice::CrossFade;
                                if ui
                                    .selectable_label(fade_sel, egui::RichText::new("Fade").small())
                                    .on_hover_text("Dual-epoch RGB cross-fade")
                                    .clicked()
                                    && !fade_sel
                                {
                                    actions.push(TimelineAction::SetCompareChoice(
                                        TimelineCompareChoice::CrossFade,
                                    ));
                                }
                            }
                        });
                    }

                    // Interactive cloud-coded acquisition tick track.
                    show_tick_track(
                        ui,
                        inputs.clock,
                        state.compare_focus,
                        range_min,
                        range_max,
                        &inputs.context.ticks,
                        &mut actions,
                    );

                    // Optional expandable `▸ Clouds & Scenes` shelf (zero stray leading `|`).
                    if state.clouds_and_scenes_open {
                        ui.separator();
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            let mut has_item = false;

                            if let Some((layer_id, is_catalog)) =
                                inputs.context.active_temporal_layer
                            {
                                has_item = true;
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
                                        is_catalog,
                                        max_cloud_cover: max_cc,
                                        commit,
                                    });
                                }
                            }

                            if let SceneTemporalMode::CloudFreeComposite { window_days } =
                                inputs.clock.mode()
                            {
                                if has_item {
                                    ui.separator();
                                }
                                has_item = true;
                                ui.label(egui::RichText::new("Window").small());
                                for days in [7u16, 14, 30] {
                                    let active = window_days == days;
                                    if ui
                                        .selectable_label(
                                            active,
                                            egui::RichText::new(format!("{days}d")).small(),
                                        )
                                        .clicked()
                                        && !active
                                    {
                                        actions.push(TimelineAction::SetMode(
                                            SceneTemporalMode::cloud_free_composite(days),
                                        ));
                                    }
                                }
                            }

                            if inputs.clock.comparison().is_some() {
                                if has_item {
                                    ui.separator();
                                }
                                has_item = true;
                                ui.label(egui::RichText::new("Ref A:").small());
                                for (lbl, delta) in
                                    [("-30d", -30), ("-7d", -7), ("+7d", 7), ("+30d", 30)]
                                {
                                    if ui.small_button(lbl).clicked() {
                                        actions.push(TimelineAction::StepEpochADays(delta));
                                    }
                                }
                            }

                            if let Some(status) = &inputs.context.scene_status {
                                if has_item {
                                    ui.separator();
                                }
                                has_item = true;
                                ui.label(
                                    egui::RichText::new(status).small().color(theme::TEXT_MUTED),
                                );
                            }

                            let tick_count = inputs.context.ticks.len();
                            if tick_count > 0 {
                                if has_item {
                                    ui.separator();
                                }
                                has_item = true;
                                ui.label(
                                    egui::RichText::new(format!(
                                        "{tick_count} acquisition{}",
                                        if tick_count == 1 { "" } else { "s" }
                                    ))
                                    .small()
                                    .color(theme::TEXT_MUTED),
                                );
                            }

                            if !has_item {
                                ui.label(
                                    egui::RichText::new(
                                        "No temporal layers loaded — add Sentinel-2 Live Mosaic or open a dated folder for cloud filtering.",
                                    )
                                    .small()
                                    .color(theme::TEXT_MUTED),
                                );
                            }
                        });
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
