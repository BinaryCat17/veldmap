//! Viewport-docked global **Timeline Ribbon** and **Resolution / Metered HUD
//! Pill** (retiring the legacy single-row `clock_bar.rs`).
//!
//! Strictly presentation-only: reads [`TimelineRibbonInputs`] and
//! [`ResolutionHudInputs`] and emits action DTOs without importing
//! scene/net/storage/runtime types.

use std::collections::BTreeMap;

use eframe::egui;
use veldmap_core::clock::{DEFAULT_COMPOSITE_WINDOW_DAYS, SceneClock, SceneTemporalMode, UtcDate};
use veldmap_core::expr::DiffSign;

use crate::format::{format_bytes, format_resolution, format_source_pixel_size};
use crate::layers::{
    CatalogMosaicCompareMode, LayerId, LayerSummary, LayerSummaryKind, TimelineCompareMode,
};

use super::hud::{HUD_BORDER_STRONG, HUD_INK_PRIMARY, HUD_PANEL_BG};
use super::widgets::track_response_drag_commit;
use super::{BADGE_CLOUD_COLOR, BADGE_RECIPE_COLOR, SELECTION_ACCENT_COLOR, WARN_TEXT_COLOR};

/// Color for clear-sky acquisition ticks (`< 15%` cloud cover).
const TICK_CLEAR_COLOR: egui::Color32 = egui::Color32::from_rgb(100, 215, 130);
/// Color for partly cloudy acquisition ticks (`15%..50%` cloud cover).
const TICK_PARTLY_CLOUDY_COLOR: egui::Color32 = egui::Color32::from_rgb(240, 195, 85);
/// Color for cloudy acquisition ticks (`>= 50%` cloud cover).
const TICK_CLOUDY_COLOR: egui::Color32 = egui::Color32::from_rgb(220, 110, 100);
/// Color for acquisition ticks with unknown cloud metadata (e.g. local dated folders).
const TICK_UNKNOWN_CLOUD_COLOR: egui::Color32 = egui::Color32::from_rgb(115, 185, 240);

/// Transient UI state for the bottom Timeline Ribbon (`▸ Clouds & Scenes`
/// expander).
#[derive(Clone, Debug, Default)]
pub(crate) struct TimelineRibbonState {
    pub(crate) clouds_and_scenes_open: bool,
}

/// Active temporal comparison mode surfaced on the Timeline Ribbon.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum RibbonCompareChoice {
    #[default]
    Off,
    EpochSwipe,
    ScalarDiff,
    CrossFade,
}

/// Aggregated temporal context projected from the active raster layer stack
/// for [`show_timeline_ribbon`].
#[derive(Clone, Debug, Default)]
pub(crate) struct TimelineRibbonContext {
    /// Sorted unique `(date, min_cloud_cover)` acquisition ticks across active
    /// `CatalogMosaic` / `Timeline` layers.
    pub(crate) ticks: Vec<(UtcDate, Option<f32>)>,
    /// Primary temporal layer `(layer_id, is_catalog)` controlled by the ribbon
    /// (preferring the topmost visible `CatalogMosaic`/`Timeline` before hidden
    /// fallbacks).
    pub(crate) active_temporal_layer: Option<(LayerId, bool)>,
    /// Active max cloud cover filter (`0..=100%`) on the primary temporal layer.
    pub(crate) max_cloud_cover: Option<f32>,
    /// Current comparison mode on the primary temporal layer.
    pub(crate) compare_choice: RibbonCompareChoice,
    /// Whether the primary temporal layer currently supports `Δ` scalar diff.
    pub(crate) supports_scalar_diff: bool,
    /// Whether the primary temporal layer currently supports RGB cross-fade.
    pub(crate) supports_cross_fade: bool,
    /// Active recipe's [`DiffSign`] (`PostMinusPre` vs `PreMinusPost`).
    pub(crate) diff_sign: DiffSign,
    /// Short human-readable diff label (e.g. `"Δ Change (B−A)"` or `"dNBR (A−B)"`).
    pub(crate) diff_label: String,
    /// Winning center-scene acquisition date reported by the active catalog
    /// mosaic, if any.
    pub(crate) winning_center_date: Option<UtcDate>,
    /// Compact scene streaming summary shown inside `▸ Clouds & Scenes`.
    pub(crate) scene_status: Option<String>,
}

/// Project a [`TimelineRibbonContext`] from the read-only layer summaries slice.
pub(crate) fn project_timeline_ribbon_context(layers: &[LayerSummary]) -> TimelineRibbonContext {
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

    let primary_temporal = layers
        .iter()
        .rev()
        .find(|l| {
            l.visible
                && matches!(
                    l.kind,
                    LayerSummaryKind::CatalogMosaic(_) | LayerSummaryKind::Timeline(_)
                )
        })
        .or_else(|| {
            layers.iter().rev().find(|l| {
                matches!(
                    l.kind,
                    LayerSummaryKind::CatalogMosaic(_) | LayerSummaryKind::Timeline(_)
                )
            })
        });

    let mut ctx = TimelineRibbonContext {
        ticks: by_date.into_iter().collect(),
        active_temporal_layer: primary_temporal
            .map(|l| (l.id, matches!(l.kind, LayerSummaryKind::CatalogMosaic(_)))),
        diff_sign: DiffSign::PostMinusPre,
        diff_label: "Δ Change (B−A)".to_owned(),
        ..TimelineRibbonContext::default()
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
                    RibbonCompareChoice::Off
                } else {
                    match cm.compare {
                        CatalogMosaicCompareMode::Single => RibbonCompareChoice::Off,
                        CatalogMosaicCompareMode::EpochSwipe => RibbonCompareChoice::EpochSwipe,
                        CatalogMosaicCompareMode::ScalarDiff => RibbonCompareChoice::ScalarDiff,
                        CatalogMosaicCompareMode::CrossFade { .. } => {
                            RibbonCompareChoice::CrossFade
                        }
                    }
                };
                ctx.scene_status = Some(if cm.too_coarse {
                    format!(
                        "Zoom in to ≤{:.0} m/px (≤{} MGRS tiles) to stream 10 m {}",
                        cm.required_mpp,
                        cm.max_tiles,
                        cm.lens.label()
                    )
                } else {
                    let mut parts = vec![format!(
                        "{} open · {} MGRS",
                        cm.visible_open_scenes, cm.visible_mgrs_count
                    )];
                    if cm.discovering_pages > 0 {
                        parts.push(format!("{} catalog", cm.discovering_pages));
                    }
                    if cm.hydrating_items > 0 {
                        parts.push(format!("{} hydrating", cm.hydrating_items));
                    }
                    if cm.loading_scenes > 0 {
                        parts.push(format!("{} loading", cm.loading_scenes));
                    }
                    parts.join(" · ")
                });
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
                    TimelineCompareMode::Single => RibbonCompareChoice::Off,
                    TimelineCompareMode::EpochSwipe { .. } => RibbonCompareChoice::EpochSwipe,
                    TimelineCompareMode::ScalarDiff { .. } => RibbonCompareChoice::ScalarDiff,
                    TimelineCompareMode::CrossFade { .. } => RibbonCompareChoice::CrossFade,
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

/// Read-only inputs for [`show_timeline_ribbon`].
pub(crate) struct TimelineRibbonInputs<'a> {
    pub(crate) clock: SceneClock,
    pub(crate) date_range: (UtcDate, UtcDate),
    pub(crate) context: &'a TimelineRibbonContext,
}

/// User intents emitted by [`show_timeline_ribbon`] and
/// [`show_resolution_metered_hud`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum TimelineRibbonAction {
    SetDate(UtcDate),
    StepDays(i64),
    SetMode(SceneTemporalMode),
    ToggleCompare,
    SetCompareChoice(RibbonCompareChoice),
    StepEpochADays(i64),
    SetMaxCloudCover {
        layer_id: LayerId,
        is_catalog: bool,
        max_cloud_cover: f32,
        commit: bool,
    },
    SetAutoStreamPaused(bool),
}

/// Classify a cloud cover percentage into a tick color for the Timeline Ribbon.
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
/// [`TimelineRibbonAction::SetDate`] on click or scrub.
fn show_tick_track(
    ui: &mut egui::Ui,
    clock: SceneClock,
    range_min: UtcDate,
    range_max: UtcDate,
    ticks: &[(UtcDate, Option<f32>)],
    actions: &mut Vec<TimelineRibbonAction>,
) {
    let span_days = range_max.days_since(range_min).max(0);
    let active_date = clock.active_date();

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        ui.label(
            egui::RichText::new(range_min.format_iso())
                .small()
                .monospace()
                .weak(),
        );
        let track_w = (ui.available_width() - 96.0).max(60.0);
        let (track_rect, resp) =
            ui.allocate_exact_size(egui::vec2(track_w, 18.0), egui::Sense::click_and_drag());
        let painter = ui.painter_at(track_rect);

        // Background rail.
        let rail_y = track_rect.center().y;
        painter.rect_filled(
            egui::Rect::from_min_max(
                egui::pos2(track_rect.left() + 4.0, rail_y - 2.0),
                egui::pos2(track_rect.right() - 4.0, rail_y + 2.0),
            ),
            2.0,
            egui::Color32::from_rgba_unmultiplied(140, 155, 175, 55),
        );

        // Pinned Epoch A <-> B comparison span & Epoch A marker.
        if let Some(cmp) = clock.comparison() {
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
                egui::Color32::from_rgba_unmultiplied(100, 195, 255, 70),
            );
            painter.rect_filled(
                egui::Rect::from_center_size(egui::pos2(xa, rail_y), egui::vec2(4.0, 14.0)),
                1.5,
                BADGE_CLOUD_COLOR,
            );
        }

        // Cloud-coded acquisition ticks.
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

        // Active playhead marker.
        let playhead_x = date_to_track_x(active_date, range_min, span_days, track_rect);
        painter.rect_filled(
            egui::Rect::from_center_size(egui::pos2(playhead_x, rail_y), egui::vec2(4.0, 16.0)),
            1.5,
            SELECTION_ACCENT_COLOR,
        );

        // Hover tooltip.
        let tip = if let Some((d, cc)) = hovered_tick {
            match cc {
                Some(pct) => format!("{} · {pct:.0}% cloud (click to jump)", d.format_iso()),
                None => format!("{} (click to jump)", d.format_iso()),
            }
        } else {
            format!(
                "Scrub UTC date ({} .. {})",
                range_min.format_iso(),
                range_max.format_iso()
            )
        };
        let resp = resp.on_hover_text(tip);

        // Click (snap to nearby tick) or drag (continuous scrub).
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
            if target != active_date {
                actions.push(TimelineRibbonAction::SetDate(target));
            }
        } else if resp.dragged()
            && let Some(pos) = resp.interact_pointer_pos()
        {
            let target = track_x_to_date(pos.x, range_min, span_days, track_rect);
            if target != active_date {
                actions.push(TimelineRibbonAction::SetDate(target));
            }
        }

        ui.label(
            egui::RichText::new(range_max.format_iso())
                .small()
                .monospace()
                .weak(),
        );
    });
}

/// Render the viewport-docked global **Timeline Ribbon** directly below the
/// globe viewport column (after the left sidebar, above the status bar).
///
/// Returns `(actions, panel_rect)`.
pub(crate) fn show_timeline_ribbon(
    ui: &mut egui::Ui,
    inputs: TimelineRibbonInputs<'_>,
    state: &mut TimelineRibbonState,
) -> (Vec<TimelineRibbonAction>, egui::Rect) {
    let mut actions = Vec::new();
    let active_date = inputs.clock.active_date();
    let (range_min, range_max) = if inputs.date_range.0 <= inputs.date_range.1 {
        inputs.date_range
    } else {
        (inputs.date_range.1, inputs.date_range.0)
    };
    let display_date = inputs
        .context
        .winning_center_date
        .unwrap_or(active_date)
        .format_iso();

    let frame = egui::Frame::side_top_panel(ui.style()).inner_margin(egui::Margin::symmetric(8, 4));
    let panel_resp = egui::Panel::bottom("viewport_timeline_ribbon")
        .frame(frame)
        .resizable(false)
        .show(ui, |ui| {
            // Row 1: Step buttons, Single Pass / Cloud-Free · 14d provenance pill,
            // `▸ Clouds & Scenes` chevron, and 1-click `Compare A <-> B` controls.
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 5.0;
                if ui
                    .small_button("◀")
                    .on_hover_text("Previous day (-1 day)")
                    .clicked()
                {
                    actions.push(TimelineRibbonAction::StepDays(-1));
                }

                let (mode_pill_label, next_mode, mode_tip) = match inputs.clock.mode() {
                    SceneTemporalMode::SinglePass => (
                        format!("Single Pass · {display_date}"),
                        SceneTemporalMode::cloud_free_composite(DEFAULT_COMPOSITE_WINDOW_DAYS),
                        "Single-pass provenance (exact acquisition date; click to switch to 14-day Cloud-Free Composite)",
                    ),
                    SceneTemporalMode::CloudFreeComposite { window_days } => (
                        format!("Cloud-Free · {window_days}d"),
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
                    actions.push(TimelineRibbonAction::SetMode(next_mode));
                }

                if ui
                    .small_button("▶")
                    .on_hover_text("Next day (+1 day)")
                    .clicked()
                {
                    actions.push(TimelineRibbonAction::StepDays(1));
                }

                ui.separator();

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
                    .on_hover_text("Expand cloud cover filter, composite window, and scene status")
                    .clicked()
                {
                    state.clouds_and_scenes_open = !state.clouds_and_scenes_open;
                }

                ui.separator();

                let cmp_active = inputs.clock.comparison().is_some();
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
                    actions.push(TimelineRibbonAction::ToggleCompare);
                }

                if let Some(cmp) = inputs.clock.comparison() {
                    ui.label(
                        egui::RichText::new(format!(
                            "{} ↔ {}",
                            cmp.epoch_a_date().format_iso(),
                            cmp.epoch_b_date().format_iso()
                        ))
                        .small()
                        .monospace()
                        .weak(),
                    );
                    let swipe_sel = inputs.context.compare_choice == RibbonCompareChoice::EpochSwipe;
                    if ui
                        .selectable_label(swipe_sel, egui::RichText::new("Swipe").small())
                        .on_hover_text("Split-screen Epoch A <-> B Swipe Curtain (zero extra VRAM)")
                        .clicked()
                        && !swipe_sel
                    {
                        actions.push(TimelineRibbonAction::SetCompareChoice(
                            RibbonCompareChoice::EpochSwipe,
                        ));
                    }
                    if inputs.context.supports_scalar_diff {
                        let diff_sel =
                            inputs.context.compare_choice == RibbonCompareChoice::ScalarDiff;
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
                            actions.push(TimelineRibbonAction::SetCompareChoice(
                                RibbonCompareChoice::ScalarDiff,
                            ));
                        }
                    } else if inputs.context.supports_cross_fade {
                        let fade_sel =
                            inputs.context.compare_choice == RibbonCompareChoice::CrossFade;
                        if ui
                            .selectable_label(fade_sel, egui::RichText::new("Fade").small())
                            .on_hover_text("Dual-epoch RGB cross-fade")
                            .clicked()
                            && !fade_sel
                        {
                            actions.push(TimelineRibbonAction::SetCompareChoice(
                                RibbonCompareChoice::CrossFade,
                            ));
                        }
                    }
                }
            });

            // Row 2: Interactive cloud-coded acquisition tick track.
            show_tick_track(
                ui,
                inputs.clock,
                range_min,
                range_max,
                &inputs.context.ticks,
                &mut actions,
            );

            // Optional Row 3: `▸ Clouds & Scenes` progressive-disclosure shelf.
            if state.clouds_and_scenes_open {
                ui.separator();
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;

                    if let Some((layer_id, is_catalog)) = inputs.context.active_temporal_layer {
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
                            actions.push(TimelineRibbonAction::SetMaxCloudCover {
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
                        ui.separator();
                        ui.label(egui::RichText::new("Window").small());
                        for days in [7u16, 14, 30] {
                            let active = window_days == days;
                            if ui
                                .selectable_label(active, egui::RichText::new(format!("{days}d")).small())
                                .clicked()
                                && !active
                            {
                                actions.push(TimelineRibbonAction::SetMode(
                                    SceneTemporalMode::cloud_free_composite(days),
                                ));
                            }
                        }
                    }

                    if inputs.clock.comparison().is_some() {
                        ui.separator();
                        ui.label(egui::RichText::new("Ref A:").small());
                        for (lbl, delta) in [("-30d", -30), ("-7d", -7), ("+7d", 7), ("+30d", 30)] {
                            if ui.small_button(lbl).clicked() {
                                actions.push(TimelineRibbonAction::StepEpochADays(delta));
                            }
                        }
                    }

                    if let Some(status) = &inputs.context.scene_status {
                        ui.separator();
                        ui.weak(egui::RichText::new(status).small());
                    }

                    let tick_count = inputs.context.ticks.len();
                    if tick_count > 0 {
                        ui.separator();
                        ui.weak(
                            egui::RichText::new(format!(
                                "{tick_count} acquisition{}",
                                if tick_count == 1 { "" } else { "s" }
                            ))
                            .small(),
                        );
                    }
                });
            }
        });

    (actions, panel_resp.response.rect)
}

/// Pure status text projected for the floating Resolution / Metered HUD pill.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ResolutionHudMessage {
    pub(crate) primary: String,
    pub(crate) lens_badge: Option<String>,
    pub(crate) scale_hint: Option<String>,
    pub(crate) is_warn: bool,
    pub(crate) tooltip: String,
}

/// Derive the viewport Resolution HUD label, optional analytical lens badge,
/// and scale-mismatch warning (< 1 m/px over Sentinel-2) purely from viewport
/// GSD and loaded layer summaries.
pub(crate) fn format_resolution_hud(
    viewport_mpp: f64,
    layers: &[LayerSummary],
    basemap_label: &str,
) -> ResolutionHudMessage {
    // Find the topmost visible non-drape analytical/imagery layer so a local
    // high-resolution orthophoto stacked above Sentinel-2 suppresses the
    // Sentinel-2 scale-mismatch hint.
    let topmost_imagery = layers.iter().rev().find(|layer| {
        if !layer.visible {
            return false;
        }
        !matches!(
            &layer.kind,
            LayerSummaryKind::DemMosaic(dm) if dm.terrain_drape
        )
    });

    if let Some(layer) = topmost_imagery {
        match &layer.kind {
            LayerSummaryKind::CatalogMosaic(cm) => {
                let lens_label = cm.lens.label();
                if cm.too_coarse {
                    return ResolutionHudMessage {
                        primary: format!("Zoom in to stream 10 m {lens_label}"),
                        lens_badge: None,
                        scale_hint: None,
                        is_warn: true,
                        tooltip: format!(
                            "Live Sentinel-2 L2A streams at ≤{:.0} m/px and ≤{} visible MGRS tiles (currently {} tiles).",
                            cm.required_mpp, cm.max_tiles, cm.visible_mgrs_count
                        ),
                    };
                }
                let date_str = cm
                    .winning_center_date
                    .map(UtcDate::format_iso)
                    .unwrap_or_else(|| cm.epoch_b_date.clone());
                let primary = format!("10 m Sentinel-2 · {date_str}");
                let lens_badge = cm.lens.is_analytical().then_some(lens_label);
                let scale_mismatch =
                    viewport_mpp.is_finite() && viewport_mpp > 0.0 && viewport_mpp < 1.0;
                let scale_hint = scale_mismatch.then(|| "10 m native (<1 m/px)".to_owned());
                let tooltip = if scale_mismatch {
                    format!(
                        "Zoomed below 1 m/px ({}) over 10 m Sentinel-2 imagery; load a local orthophoto for sub-metre detail.",
                        format_resolution(viewport_mpp)
                    )
                } else {
                    format!(
                        "Active Sentinel-2 L2A live mosaic ({} open scene(s) across {} MGRS tile(s)).",
                        cm.visible_open_scenes, cm.visible_mgrs_count
                    )
                };
                return ResolutionHudMessage {
                    primary,
                    lens_badge,
                    scale_hint,
                    is_warn: scale_mismatch,
                    tooltip,
                };
            }
            LayerSummaryKind::SingleRaster(single) => {
                let gsd = layer
                    .source_pixel_size_m
                    .map(|(mx, my)| format_source_pixel_size(mx, my))
                    .unwrap_or_else(|| "Local".to_owned());
                let lens_badge = single.local_lens.active_recipe_label.clone();
                return ResolutionHudMessage {
                    primary: format!("{gsd} · {}", layer.name),
                    lens_badge,
                    scale_hint: None,
                    is_warn: false,
                    tooltip: format!("Local raster '{}' ({gsd})", layer.name),
                };
            }
            LayerSummaryKind::BandMath(bm) => {
                let gsd = layer
                    .source_pixel_size_m
                    .map(|(mx, my)| format_source_pixel_size(mx, my))
                    .unwrap_or_else(|| "Composite".to_owned());
                return ResolutionHudMessage {
                    primary: format!("{gsd} · {}", layer.name),
                    lens_badge: Some(bm.recipe_label.clone()),
                    scale_hint: None,
                    is_warn: false,
                    tooltip: format!("Band Math '{}' ({})", layer.name, bm.recipe_label),
                };
            }
            LayerSummaryKind::Timeline(tl) => {
                let date = tl
                    .epochs
                    .get(tl.active_idx)
                    .map(|e| e.date_label.as_str())
                    .unwrap_or("Timeline");
                let gsd = layer
                    .source_pixel_size_m
                    .map(|(mx, my)| format_source_pixel_size(mx, my))
                    .unwrap_or_else(|| "Timeline".to_owned());
                return ResolutionHudMessage {
                    primary: format!("{gsd} · {date}"),
                    lens_badge: tl.band_math.as_ref().map(|bm| bm.recipe_label.clone()),
                    scale_hint: None,
                    is_warn: false,
                    tooltip: format!("Timeline '{}' · active epoch {date}", layer.name),
                };
            }
            LayerSummaryKind::DemMosaic(dm) => {
                let primary = if dm.too_coarse {
                    "Zoom in to stream 30 m COP-DEM".to_owned()
                } else {
                    "30 m COP-DEM GLO-30".to_owned()
                };
                return ResolutionHudMessage {
                    primary,
                    lens_badge: Some(dm.relief.mode.label().to_owned()),
                    scale_hint: None,
                    is_warn: dm.too_coarse,
                    tooltip: format!(
                        "COP-DEM GLO-30 global terrain mosaic ({} open geocells).",
                        dm.open_geocells
                    ),
                };
            }
        }
    }

    let gsd_text = if viewport_mpp.is_finite() && viewport_mpp > 0.0 {
        format_resolution(viewport_mpp)
    } else {
        "Global".to_owned()
    };
    ResolutionHudMessage {
        primary: format!("{basemap_label} · {gsd_text}"),
        lens_badge: None,
        scale_hint: None,
        is_warn: false,
        tooltip: format!("Active basemap: {basemap_label} (viewport GSD {gsd_text})"),
    }
}

/// Read-only inputs for [`show_resolution_metered_hud`].
pub(crate) struct ResolutionHudInputs<'a> {
    pub(crate) viewport_mpp: f64,
    pub(crate) layers: &'a [LayerSummary],
    pub(crate) basemap_label: &'a str,
    pub(crate) auto_stream_paused: bool,
    pub(crate) offline_mode: bool,
    pub(crate) offline_locked: bool,
    pub(crate) received_bytes: u64,
    pub(crate) swipe_active: bool,
}

/// Render the floating viewport **Resolution / Metered HUD pill** anchored in
/// the top-left corner of `viewport_rect` (shifting below the Swipe controls
/// bar on narrow viewports so HUD overlays never overlap).
///
/// Returns `(optional_action, hud_rect)` so `ViewportInteraction` blocks globe
/// clicks beneath the pill.
pub(crate) fn show_resolution_metered_hud(
    ctx: &egui::Context,
    viewport_rect: egui::Rect,
    inputs: ResolutionHudInputs<'_>,
) -> (Option<TimelineRibbonAction>, egui::Rect) {
    let msg = format_resolution_hud(inputs.viewport_mpp, inputs.layers, inputs.basemap_label);
    let mut action = None;

    let top_offset = if inputs.swipe_active && viewport_rect.width() < 920.0 {
        50.0
    } else {
        12.0
    };
    let anchor = egui::pos2(
        viewport_rect.left() + 12.0,
        viewport_rect.top() + top_offset,
    );
    let max_width = (viewport_rect.width() - 92.0).max(180.0);

    let area_resp = egui::Area::new(egui::Id::unique("resolution_metered_hud_pill"))
        .order(egui::Order::Background)
        .fixed_pos(anchor)
        .constrain_to(viewport_rect)
        .interactable(true)
        .show(ctx, |ui| {
            ui.set_max_width(max_width);
            let frame = egui::Frame::NONE
                .fill(HUD_PANEL_BG)
                .stroke(egui::Stroke::new(1.0, HUD_BORDER_STRONG))
                .corner_radius(6.0)
                .inner_margin(egui::Margin::symmetric(8, 4));
            frame
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        let primary_color = if msg.is_warn {
                            WARN_TEXT_COLOR
                        } else {
                            HUD_INK_PRIMARY
                        };
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(&msg.primary)
                                    .small()
                                    .strong()
                                    .color(primary_color),
                            )
                            .truncate(),
                        )
                        .on_hover_text(&msg.tooltip);

                        if let Some(badge) = &msg.lens_badge {
                            ui.label(
                                egui::RichText::new(badge)
                                    .small()
                                    .strong()
                                    .color(BADGE_RECIPE_COLOR),
                            );
                        }
                        if let Some(hint) = &msg.scale_hint {
                            ui.label(
                                egui::RichText::new(hint)
                                    .small()
                                    .color(WARN_TEXT_COLOR),
                            )
                            .on_hover_text(&msg.tooltip);
                        }

                        ui.separator();

                        let rx_label = format_bytes(inputs.received_bytes);
                        ui.label(
                            egui::RichText::new(rx_label)
                                .small()
                                .monospace()
                                .color(HUD_INK_PRIMARY.gamma_multiply(0.8)),
                        )
                        .on_hover_text("HTTP payload bytes received this session");

                        let paused = inputs.auto_stream_paused;
                        let pause_text = if inputs.offline_locked {
                            egui::RichText::new("Air-gapped")
                                .small()
                                .color(WARN_TEXT_COLOR)
                        } else if paused {
                            egui::RichText::new("Paused (Metered)")
                                .small()
                                .strong()
                                .color(WARN_TEXT_COLOR)
                        } else if inputs.offline_mode {
                            egui::RichText::new("Pause / Metered").small().weak()
                        } else {
                            egui::RichText::new("Pause / Metered")
                                .small()
                                .color(HUD_INK_PRIMARY)
                        };
                        let btn = ui
                            .add_enabled(
                                !inputs.offline_locked,
                                egui::Button::new(pause_text).small(),
                            )
                            .on_hover_text(if inputs.offline_locked {
                                "Networking disabled by --offline / VELDMAP_OFFLINE"
                            } else if paused {
                                "Live streaming paused for metered connections (serving warm local caches; click to resume)"
                            } else {
                                "Pause background live streaming for metered connections while keeping warm caches active"
                            });
                        if btn.clicked() {
                            action = Some(TimelineRibbonAction::SetAutoStreamPaused(!paused));
                        }
                    });
                })
                .response
                .rect
        });

    (action, area_resp.inner)
}

#[cfg(test)]
#[path = "timeline_ribbon_tests.rs"]
mod tests;
