//! Legible Row 2 acquisition pass track with:
//! - Clear `«` / `»` browse-window shift buttons and compact `small_mono` bounds
//! - Visible shaded trailing bracket when `Cloud-Free` composite is active
//! - Color-coded `7 pt` rounded acquisition ticks (dimmed/hollow when ineligible)
//! - Tick-anchored hover tooltips rendered strictly ABOVE the Timeline pill
//! - Inline non-blocking loading shimmer & `"Finding passes…"` indicator.
//!
//! Strictly presentation-only (`ui_forbidden`-compliant).

use std::time::Duration;

use eframe::egui;
use veldmap_core::clock::{SceneClock, SceneTemporalMode, UtcDate};

use crate::layers::DiscoveredTick;
use crate::ui::theme;
use crate::ui::widgets::small_mono;
use crate::ui::{BADGE_CLOUD_COLOR, SELECTION_ACCENT_COLOR};

use super::browse::TimelineSourceKind;
use super::date_popover::MONTH_ABBREVS;
use super::{CompareDateFocus, TimelineAction, TimelineState, emit_focused_date};

/// Color for clear-sky acquisition ticks (`<= 15%` cloud cover).
const TICK_CLEAR_COLOR: egui::Color32 = egui::Color32::from_rgb(100, 215, 130);
/// Color for partly cloudy acquisition ticks (`15%..=50%` cloud cover).
const TICK_PARTLY_CLOUDY_COLOR: egui::Color32 = egui::Color32::from_rgb(240, 195, 85);
/// Color for cloudy acquisition ticks (`> 50%` cloud cover).
const TICK_CLOUDY_COLOR: egui::Color32 = egui::Color32::from_rgb(220, 110, 100);
/// Color for acquisition ticks with unknown cloud metadata (e.g. local dated folders).
const TICK_UNKNOWN_CLOUD_COLOR: egui::Color32 = egui::Color32::from_rgb(115, 185, 240);

/// Translucent fill for the `Cloud-Free` trailing composite bracket on the track.
const COMPOSITE_BRACKET_FILL: egui::Color32 =
    egui::Color32::from_rgba_unmultiplied_const(65, 165, 255, 42);
/// Border/cap accent for the `Cloud-Free` trailing composite bracket on the track.
const COMPOSITE_BRACKET_STROKE: egui::Color32 =
    egui::Color32::from_rgba_unmultiplied_const(100, 195, 255, 155);

/// Half-width hit radius (logical points) for tick hover detection and click snapping.
const TICK_HIT_RADIUS_PT: f32 = 10.0;
/// Width (logical points) of each rendered acquisition tick pill.
const TICK_PILL_WIDTH_PT: f32 = 7.0;
/// Height (logical points) of each rendered acquisition tick pill.
const TICK_PILL_HEIGHT_PT: f32 = 16.0;

/// Tick- or track-anchored hover tooltip payload painted strictly ABOVE the
/// Timeline pill after its outer rect settles.
#[derive(Clone, Debug)]
pub(super) struct HoveredTrackTip {
    pub(super) anchor_x: f32,
    pub(super) text: String,
    pub(super) dot_color: Option<egui::Color32>,
}

/// Classify a cloud cover percentage into a tick color for the Timeline
/// (`green <= 15%`, `amber 15–50%`, `red > 50%`).
pub(crate) fn tick_cloud_color(cloud_cover: Option<f32>) -> egui::Color32 {
    match cloud_cover {
        Some(cc) if cc.is_finite() && cc <= 15.0 => TICK_CLEAR_COLOR,
        Some(cc) if cc.is_finite() && cc <= 50.0 => TICK_PARTLY_CLOUDY_COLOR,
        Some(cc) if cc.is_finite() => TICK_CLOUDY_COLOR,
        _ => TICK_UNKNOWN_CLOUD_COLOR,
    }
}

/// Format compact month-day range labels (`"Nov 04"`, `"Dec 04"`, adding `'YY`
/// when spanning years or viewing a historical year).
pub(super) fn format_track_bound_date(date: UtcDate, other: UtcDate, today_year: i32) -> String {
    let mon = MONTH_ABBREVS[usize::from(date.month().saturating_sub(1).min(11))];
    if date.year() == other.year() && date.year() == today_year {
        format!("{mon} {:02}", date.day())
    } else {
        format!(
            "{mon} {:02} '{:02}",
            date.day(),
            date.year().rem_euclid(100)
        )
    }
}

/// Format honest, plain-English acquisition hover metadata for a tick or
/// calendar day cell (surfacing snow % whenever `>= 5%` and explaining cloud
/// filter exclusion cleanly).
pub(crate) fn format_tick_hover_tooltip(
    tick: DiscoveredTick,
    clock: SceneClock,
    source_kind: TimelineSourceKind,
    compare_focus: CompareDateFocus,
    max_cloud_cover: Option<f32>,
) -> String {
    let mut parts = vec![tick.date.format_iso()];
    if let Some(pct) = tick.cloud_cover {
        parts.push(format!("{pct:.0}% cloud"));
    }
    if let Some(snow) = tick.snow_ice_percentage
        && snow >= 5.0
    {
        parts.push(format!("{snow:.0}% snow"));
    }

    let cmp_opt = clock.comparison();
    let editing_pre_a = cmp_opt.is_some() && compare_focus == CompareDateFocus::PreA;
    let click_hint = if editing_pre_a {
        "click to set A"
    } else if cmp_opt.is_some() {
        "click to set B"
    } else {
        "click to view"
    };

    let is_composite_mode =
        source_kind == TimelineSourceKind::CatalogMosaic && !clock.mode().is_single_pass();
    let suffix = if !tick.eligible {
        let limit = max_cloud_cover.unwrap_or(80.0).clamp(0.0, 100.0);
        if is_composite_mode {
            format!("excluded by ≤{limit:.0}% filter · click in Single mode to view")
        } else {
            format!("exceeds ≤{limit:.0}% filter · {click_hint}")
        }
    } else {
        click_hint.to_owned()
    };

    format!("{} ({suffix})", parts.join(" · "))
}

pub(crate) fn date_to_track_x(
    date: UtcDate,
    range_min: UtcDate,
    span_days: i64,
    rect: egui::Rect,
) -> f32 {
    if span_days <= 0 {
        return rect.center().x;
    }
    let pad = 8.0;
    let inner_w = (rect.width() - pad * 2.0).max(1.0);
    let offset = date.days_since(range_min).clamp(0, span_days);
    let t = (offset as f64 / span_days as f64) as f32;
    rect.left() + pad + t * inner_w
}

pub(crate) fn track_x_to_date(
    x: f32,
    range_min: UtcDate,
    span_days: i64,
    rect: egui::Rect,
) -> UtcDate {
    if span_days <= 0 {
        return range_min;
    }
    let pad = 8.0;
    let inner_w = (rect.width() - pad * 2.0).max(1.0);
    let t = ((x - (rect.left() + pad)) / inner_w).clamp(0.0, 1.0);
    let offset = (f64::from(t) * span_days as f64).round() as i64;
    range_min.add_days(offset.clamp(0, span_days))
}

/// Paint the interactive cloud-coded acquisition pass track with `«`/`»`
/// browse-window steppers, compact `small_mono` bounds, `Cloud-Free` shaded
/// trailing bracket, legible `7 pt` ticks, and inline loading indicator.
#[expect(
    clippy::too_many_arguments,
    reason = "Tick track renders window steppers, range bounds, composite bracket, ticks, playhead/compare handles, loading shimmer, and hover metadata."
)]
pub(super) fn show_tick_track(
    ui: &mut egui::Ui,
    clock: SceneClock,
    source_kind: TimelineSourceKind,
    archive_min: UtcDate,
    archive_max: UtcDate,
    range_min: UtcDate,
    range_max: UtcDate,
    ticks: &[DiscoveredTick],
    winning_center_date: Option<UtcDate>,
    max_cloud_cover: Option<f32>,
    is_loading: bool,
    date_picker_popup_id: egui::Id,
    state: &mut TimelineState,
    actions: &mut Vec<TimelineAction>,
) -> Option<HoveredTrackTip> {
    let span_days = range_max.days_since(range_min).max(0);
    let active_date = clock.active_date();
    let cmp_opt = clock.comparison();
    let editing_pre_a = cmp_opt.is_some() && state.compare_focus == CompareDateFocus::PreA;
    let show_window_steppers = source_kind != TimelineSourceKind::LocalTimeline;
    let today_year = UtcDate::today_utc().year();

    let left_label = format_track_bound_date(range_min, range_max, today_year);
    let right_label = format_track_bound_date(range_max, range_min, today_year);
    let mut hovered_tip: Option<HoveredTrackTip> = None;

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;

        if show_window_steppers {
            let can_prev = range_min > archive_min;
            if ui
                .add_enabled(
                    can_prev,
                    egui::Button::new(egui::RichText::new("«").small().strong())
                        .min_size(egui::vec2(26.0, 26.0)),
                )
                .on_hover_text("Shift browse window earlier to load older passes")
                .clicked()
            {
                state
                    .browse
                    .shift_window(-1, active_date, archive_min, archive_max);
                ui.ctx().request_repaint();
            }
        }

        if ui
            .add(
                egui::Button::new(small_mono(&left_label).color(theme::TEXT_MUTED))
                    .frame(false)
                    .min_size(egui::vec2(0.0, 24.0)),
            )
            .on_hover_text(format!(
                "Window start: {} (click to open calendar)",
                range_min.format_iso()
            ))
            .clicked()
        {
            egui::Popup::open_id(ui.ctx(), date_picker_popup_id);
            ui.ctx().request_repaint();
        }

        // Measure right-side controls so the pass track smoothly takes every remaining point.
        let right_label_est = (right_label.len() as f32) * 6.5 + 8.0;
        let right_reserve = right_label_est + if show_window_steppers { 38.0 } else { 6.0 };
        let track_w = (ui.available_width() - right_reserve).max(72.0);
        let track_h = if cmp_opt.is_some() { 34.0 } else { 30.0 };
        let (track_rect, resp) =
            ui.allocate_exact_size(egui::vec2(track_w, track_h), egui::Sense::click_and_drag());
        if resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        let painter = ui.painter_at(track_rect);

        let rail_y = if cmp_opt.is_some() {
            track_rect.bottom() - 9.5
        } else {
            track_rect.center().y
        };

        // Subtle recessed track well + rail line.
        painter.rect_filled(
            egui::Rect::from_min_max(
                egui::pos2(track_rect.left() + 2.0, rail_y - 3.0),
                egui::pos2(track_rect.right() - 2.0, rail_y + 3.0),
            ),
            3.0,
            egui::Color32::from_rgba_unmultiplied_const(140, 155, 175, 48),
        );

        // Visible shaded trailing composite bracket when `Cloud-Free` is active on a live CatalogMosaic.
        if cmp_opt.is_none()
            && source_kind == TimelineSourceKind::CatalogMosaic
            && let SceneTemporalMode::CloudFreeComposite { window_days } = clock.mode()
        {
            let win_start = active_date.add_days(-(i64::from(window_days).saturating_sub(1)));
            let win_end = active_date;
            if win_end >= range_min && win_start <= range_max {
                let x0 = if win_start < range_min {
                    track_rect.left() + 4.0
                } else {
                    date_to_track_x(win_start, range_min, span_days, track_rect)
                };
                let x1 = if win_end > range_max {
                    track_rect.right() - 4.0
                } else {
                    date_to_track_x(win_end, range_min, span_days, track_rect)
                };
                let bracket_rect = egui::Rect::from_min_max(
                    egui::pos2(x0.min(x1), rail_y - 10.0),
                    egui::pos2(x0.max(x1).max(x0.min(x1) + 4.0), rail_y + 10.0),
                );
                painter.rect_filled(bracket_rect, 4.0, COMPOSITE_BRACKET_FILL);
                painter.rect_stroke(
                    bracket_rect,
                    4.0,
                    egui::Stroke::new(1.0, COMPOSITE_BRACKET_STROKE),
                    egui::StrokeKind::Inside,
                );
            }
        }

        // Compare A..B connecting span highlight.
        if let Some(cmp) = cmp_opt {
            let xa = date_to_track_x(cmp.epoch_a_date(), range_min, span_days, track_rect);
            let xb = date_to_track_x(cmp.epoch_b_date(), range_min, span_days, track_rect);
            painter.rect_filled(
                egui::Rect::from_min_max(
                    egui::pos2(xa.min(xb), rail_y - 5.0),
                    egui::pos2(xa.max(xb), rail_y + 5.0),
                ),
                3.0,
                egui::Color32::from_rgba_unmultiplied_const(100, 195, 255, 68),
            );
        }

        // Find hovered tick within 10 pt hit radius before painting so we can highlight it cleanly.
        let hover_pos = resp.hover_pos();
        let mut hovered_tick: Option<(DiscoveredTick, f32)> = None;
        let mut best_hover_dist = TICK_HIT_RADIUS_PT;
        for &tick in ticks {
            if tick.date < range_min || tick.date > range_max {
                continue;
            }
            let x = date_to_track_x(tick.date, range_min, span_days, track_rect);
            if let Some(hp) = hover_pos {
                let d = (hp.x - x).abs();
                if d <= best_hover_dist {
                    best_hover_dist = d;
                    hovered_tick = Some((tick, x));
                }
            }
        }

        // Paint legible 7 pt rounded acquisition ticks (dimmed/hollow when !tick.eligible).
        let hovered_date = hovered_tick.map(|(t, _)| t.date);
        for &tick in ticks {
            if tick.date < range_min || tick.date > range_max {
                continue;
            }
            let x = date_to_track_x(tick.date, range_min, span_days, track_rect);
            let color = tick_cloud_color(tick.cloud_cover);
            let is_hovered = hovered_date == Some(tick.date);
            let is_winning = cmp_opt.is_none() && winning_center_date == Some(tick.date);
            let pill_h = if is_hovered {
                TICK_PILL_HEIGHT_PT + 2.0
            } else {
                TICK_PILL_HEIGHT_PT
            };
            let tick_rect = egui::Rect::from_center_size(
                egui::pos2(x, rail_y),
                egui::vec2(TICK_PILL_WIDTH_PT, pill_h),
            );

            if tick.eligible {
                painter.rect_filled(tick_rect, 2.5, color);
                if is_winning || is_hovered {
                    painter.rect_stroke(
                        tick_rect.expand(0.75),
                        3.0,
                        egui::Stroke::new(
                            1.5,
                            if is_hovered {
                                egui::Color32::WHITE
                            } else {
                                SELECTION_ACCENT_COLOR
                            },
                        ),
                        egui::StrokeKind::Outside,
                    );
                }
            } else {
                // Dimmed & hollow so users instantly recognize cloud-excluded passes.
                painter.rect_filled(tick_rect, 2.5, color.gamma_multiply(0.18));
                painter.rect_stroke(
                    tick_rect,
                    2.5,
                    egui::Stroke::new(
                        1.5,
                        if is_hovered {
                            color
                        } else {
                            color.gamma_multiply(0.65)
                        },
                    ),
                    egui::StrokeKind::Inside,
                );
            }
        }

        // Paint playhead / distinct labeled `A` and `B` handles on top of ticks.
        if let Some(cmp) = cmp_opt {
            let xa = date_to_track_x(cmp.epoch_a_date(), range_min, span_days, track_rect);
            let xb = date_to_track_x(cmp.epoch_b_date(), range_min, span_days, track_rect);
            let mut pill_xa = xa;
            let mut pill_xb = xb;
            if (pill_xb - pill_xa).abs() < 18.0 {
                let mid = (pill_xa + pill_xb) * 0.5;
                if pill_xa <= pill_xb {
                    pill_xa = mid - 9.5;
                    pill_xb = mid + 9.5;
                } else {
                    pill_xb = mid - 9.5;
                    pill_xa = mid + 9.5;
                }
            }
            let min_pill_x = track_rect.left() + 9.0;
            let max_pill_x = (track_rect.right() - 9.0).max(min_pill_x);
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
                    egui::Rect::from_center_size(egui::pos2(tick_x, rail_y), egui::vec2(2.5, 16.0)),
                    1.0,
                    stem_color,
                );
                let pill_rect = egui::Rect::from_center_size(
                    egui::pos2(badge_x, track_rect.top() + 7.5),
                    egui::vec2(16.0, 13.0),
                );
                painter.rect_filled(pill_rect, 3.5, fill_color);
                painter.rect_stroke(
                    pill_rect,
                    3.5,
                    egui::Stroke::new(1.0, border_color),
                    egui::StrokeKind::Inside,
                );
                painter.text(
                    pill_rect.center(),
                    egui::Align2::CENTER_CENTER,
                    label,
                    egui::FontId::proportional(9.5),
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
            // Crisp vertical stem + top diamond cap so playhead never obscures the colored tick.
            painter.rect_filled(
                egui::Rect::from_center_size(egui::pos2(playhead_x, rail_y), egui::vec2(2.5, 22.0)),
                1.0,
                SELECTION_ACCENT_COLOR,
            );
            let cap_y = track_rect.top() + 2.5;
            painter.add(egui::Shape::convex_polygon(
                vec![
                    egui::pos2(playhead_x - 4.5, cap_y),
                    egui::pos2(playhead_x + 4.5, cap_y),
                    egui::pos2(playhead_x, cap_y + 4.5),
                ],
                SELECTION_ACCENT_COLOR,
                egui::Stroke::NONE,
            ));
        }

        // Inline non-blocking loading shimmer & `"Finding passes…"` indicator.
        if is_loading {
            let t = ui.input(|i| i.time) as f32;
            let phase = (t * 0.9) % 1.0;
            let bar_w = (track_rect.width() * 0.28).max(24.0);
            let x0 = track_rect.left() - bar_w + phase * (track_rect.width() + bar_w);
            let shimmer_y = track_rect.bottom() - 2.0;
            let hl = egui::Rect::from_min_max(
                egui::pos2(x0.max(track_rect.left() + 2.0), shimmer_y - 1.5),
                egui::pos2((x0 + bar_w).min(track_rect.right() - 2.0), shimmer_y + 1.0),
            );
            if hl.width() > 0.0 {
                painter.rect_filled(hl, 1.0, egui::Color32::from_rgb(80, 175, 245));
            }
            if ticks.is_empty() {
                painter.text(
                    track_rect.center(),
                    egui::Align2::CENTER_CENTER,
                    "Finding passes…",
                    egui::FontId::proportional(10.5),
                    theme::TEXT_MUTED,
                );
            }
            ui.ctx().request_repaint_after(Duration::from_millis(33));
        }

        // Record tick-anchored hover tooltip (painted strictly ABOVE the pill by `show_timeline`).
        if resp.hovered() {
            if let Some((tick, tick_x)) = hovered_tick {
                hovered_tip = Some(HoveredTrackTip {
                    anchor_x: tick_x,
                    text: format_tick_hover_tooltip(
                        tick,
                        clock,
                        source_kind,
                        state.compare_focus,
                        max_cloud_cover,
                    ),
                    dot_color: Some(tick_cloud_color(tick.cloud_cover)),
                });
            } else if let Some(hp) = hover_pos {
                let hovered_d = track_x_to_date(hp.x, range_min, span_days, track_rect);
                let target_label = if editing_pre_a {
                    "Date A"
                } else if cmp_opt.is_some() {
                    "Date B"
                } else {
                    "active date"
                };
                hovered_tip = Some(HoveredTrackTip {
                    anchor_x: hp.x,
                    text: format!(
                        "{} · click or drag to set {target_label}",
                        hovered_d.format_iso()
                    ),
                    dot_color: None,
                });
            }
        }

        // Click / drag date selection (`10 pt` tick snapping on click).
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
                .filter(|&(_, dist)| dist <= TICK_HIT_RADIUS_PT)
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
                egui::Button::new(small_mono(&right_label).color(theme::TEXT_MUTED))
                    .frame(false)
                    .min_size(egui::vec2(0.0, 24.0)),
            )
            .on_hover_text(format!(
                "Window end: {} (click to open calendar)",
                range_max.format_iso()
            ))
            .clicked()
        {
            egui::Popup::open_id(ui.ctx(), date_picker_popup_id);
            ui.ctx().request_repaint();
        }

        if show_window_steppers {
            let can_next = range_max < archive_max;
            if ui
                .add_enabled(
                    can_next,
                    egui::Button::new(egui::RichText::new("»").small().strong())
                        .min_size(egui::vec2(26.0, 26.0)),
                )
                .on_hover_text("Shift browse window later")
                .clicked()
            {
                state
                    .browse
                    .shift_window(1, active_date, archive_min, archive_max);
                ui.ctx().request_repaint();
            }
        }
    });

    hovered_tip
}

/// Paint the tick-anchored hover tooltip strictly ABOVE `pill_rect.top()`,
/// horizontally centered on `tip.anchor_x` and clamped inside `safe_rect` so
/// it NEVER overlaps the Timeline pill or the bottom Status Bar.
pub(super) fn show_tick_hover_tooltip(
    ctx: &egui::Context,
    tip: &HoveredTrackTip,
    pill_rect: egui::Rect,
    safe_rect: egui::Rect,
    viewport_rect: egui::Rect,
) {
    let tooltip_bottom_y = (pill_rect.top() - 8.0).max(viewport_rect.top() + 36.0);
    let bounds = egui::Rect::from_min_max(
        egui::pos2(safe_rect.left() + 4.0, viewport_rect.top() + 4.0),
        egui::pos2(
            (safe_rect.right() - 4.0).max(safe_rect.left() + 80.0),
            (pill_rect.top() - 4.0).max(viewport_rect.top() + 40.0),
        ),
    );
    let anchor_x = tip
        .anchor_x
        .clamp(bounds.left() + 16.0, bounds.right() - 16.0);

    egui::Area::new(egui::Id::unique("timeline_tick_hover_tooltip"))
        .order(egui::Order::Tooltip)
        .interactable(false)
        .pivot(egui::Align2::CENTER_BOTTOM)
        .fixed_pos(egui::pos2(anchor_x, tooltip_bottom_y))
        .constrain_to(bounds)
        .show(ctx, |ui| {
            egui::Frame::NONE
                .fill(theme::POPUP_MENU_BG)
                .stroke(egui::Stroke::new(1.0, theme::HAIRLINE_BORDER_STRONG))
                .corner_radius(theme::RADIUS_CONTROL)
                .inner_margin(egui::Margin::symmetric(9, 5))
                .show(ui, |ui| {
                    ui.set_max_width((bounds.width() - 20.0).max(120.0));
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        if let Some(col) = tip.dot_color {
                            let (dot_rect, _) =
                                ui.allocate_exact_size(egui::vec2(8.0, 8.0), egui::Sense::hover());
                            ui.painter().circle_filled(dot_rect.center(), 3.5, col);
                        }
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(&tip.text)
                                    .small()
                                    .color(theme::TEXT_PRIMARY),
                            )
                            .wrap(),
                        );
                    });
                });
        });
}
