//! Upward-opening **Calendar Date Picker** popover anchored above the Timeline
//! active date pill (`Mon..Sun` header, real `1..31` day cells, cloud-colored
//! pass dots with snow indicator, Month `◀`/`▶`, Year selector, direct ISO jump,
//! quick `[ Today ]`, and optional custom browse range).
//!
//! Strictly presentation-only (`ui_forbidden`-compliant).

use eframe::egui;
use veldmap_core::clock::{SceneClock, UtcDate, days_in_month};

use crate::layers::DiscoveredTick;
use crate::ui::shell::TOP_CHROME_OFFSET_PT;
use crate::ui::theme;
use crate::ui::widgets::{compact_button, section_header, small_mono, submitted_with_enter};
use crate::ui::{BADGE_CLOUD_COLOR, ERROR_TEXT_COLOR};

use super::browse::TimelineSourceKind;
use super::track::{format_tick_hover_tooltip, tick_cloud_color};
use super::{CompareDateFocus, TimelineAction, TimelineState, emit_focused_date};

pub(super) const MONTH_ABBREVS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

const MONTH_NAMES: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

const WEEKDAY_ABBREVS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];

const DATE_PICKER_WIDTH_PT: f32 = 304.0;
const SNOW_DOT_COLOR: egui::Color32 = egui::Color32::from_rgb(185, 232, 255);

/// Zero-based ISO weekday (`0 = Monday .. 6 = Sunday`) derived directly from
/// `UtcDate::days_since_epoch` (`1970-01-01` was Thursday = `3`).
pub(crate) const fn iso_weekday_zero_based(date: UtcDate) -> usize {
    (date.days_since_epoch() + 3).rem_euclid(7) as usize
}

/// Clamp `(year, month)` into the inclusive `[min_ym, max_ym]` month range.
fn clamp_year_month(year: &mut i32, month: &mut u8, min_ym: (i32, u8), max_ym: (i32, u8)) {
    *year = (*year).clamp(min_ym.0, max_ym.0);
    *month = (*month).clamp(1, 12);
    let cur = (*year, *month);
    if cur < min_ym {
        (*year, *month) = min_ym;
    } else if cur > max_ym {
        (*year, *month) = max_ym;
    }
}

/// Shift `(year, month)` backward or forward by one calendar month clamped to
/// `[archive_min, archive_max]`.
fn shift_year_month(
    year: i32,
    month: u8,
    delta_months: i8,
    archive_min: UtcDate,
    archive_max: UtcDate,
) -> (i32, u8) {
    let total = year * 12 + i32::from(month) - 1 + i32::from(delta_months.signum());
    let min_total = archive_min.year() * 12 + i32::from(archive_min.month()) - 1;
    let max_total = archive_max.year() * 12 + i32::from(archive_max.month()) - 1;
    let clamped = total.clamp(min_total, max_total);
    (clamped.div_euclid(12), (clamped.rem_euclid(12) + 1) as u8)
}

/// Render the upward-opening **Calendar Date Picker** popup above the Timeline.
#[expect(
    clippy::too_many_arguments,
    reason = "Date calendar popover requires clock, source kind, bounds, ticks, cloud filter, anchor rect, and mutable state."
)]
pub(super) fn show_date_calendar_popover(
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
    max_cloud_cover: Option<f32>,
    state: &mut TimelineState,
    actions: &mut Vec<TimelineAction>,
) {
    let is_open = egui::Popup::is_id_open(ctx, popup_id);
    let cmp_opt = clock.comparison();
    let editing_pre_a = cmp_opt.is_some() && state.compare_focus == CompareDateFocus::PreA;
    let focus_date = match (cmp_opt, state.compare_focus) {
        (Some(cmp), CompareDateFocus::PreA) => cmp.epoch_a_date(),
        (Some(cmp), CompareDateFocus::PostB) => cmp.epoch_b_date(),
        (None, _) => clock.active_date(),
    };
    let other_epoch_date = cmp_opt.map(|cmp| {
        if editing_pre_a {
            cmp.epoch_b_date()
        } else {
            cmp.epoch_a_date()
        }
    });

    if is_open && !state.picker_was_open {
        state.sync_picker_drafts(focus_date, range_min, range_max);
    }
    state.picker_was_open = is_open;

    let left_x = anchor_btn_resp.rect.left().clamp(
        viewport_rect.left() + 8.0,
        (viewport_rect.right() - DATE_PICKER_WIDTH_PT - 8.0).max(viewport_rect.left() + 8.0),
    );
    let anchor_y = (anchor_btn_resp.rect.top() - 8.0).max(viewport_rect.top() + 48.0);
    let max_body_h = (anchor_y - (viewport_rect.top() + TOP_CHROME_OFFSET_PT + 24.0)).max(160.0);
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
        ui.set_max_height(max_body_h);

        egui::ScrollArea::vertical()
            .id_salt("timeline_date_calendar_scroll")
            .max_height(max_body_h)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                // Header
                let header_title = match (cmp_opt, state.compare_focus) {
                    (Some(_), CompareDateFocus::PreA) => "SELECT DATE A",
                    (Some(_), CompareDateFocus::PostB) => "SELECT DATE B",
                    (None, _) => "SELECT DATE",
                };
                ui.horizontal(|ui| {
                    section_header(ui, header_title);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            small_mono(format!("{}–{}", archive_min.year(), archive_max.year()))
                                .color(theme::TEXT_MUTED),
                        );
                    });
                });
                ui.add_space(2.0);
                ui.separator();
                ui.add_space(2.0);

                // Clamp calendar view (picker_year, picker_month) into archive bounds.
                let min_year = archive_min.year();
                let max_year = archive_max.year();
                let min_ym = (min_year, archive_min.month());
                let max_ym = (max_year, archive_max.month());
                clamp_year_month(
                    &mut state.picker_year,
                    &mut state.picker_month,
                    min_ym,
                    max_ym,
                );

                // 1. Month ◀ / ▶ header + Year selector + quick [ Today ] button.
                let header_prev_ym = (state.picker_year, state.picker_month);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    let can_prev_month = (state.picker_year, state.picker_month) > min_ym;
                    if ui
                        .add_enabled(
                            can_prev_month,
                            egui::Button::new(egui::RichText::new("◀").small())
                                .min_size(egui::vec2(24.0, 22.0)),
                        )
                        .on_hover_text("Previous month")
                        .clicked()
                    {
                        (state.picker_year, state.picker_month) = shift_year_month(
                            state.picker_year,
                            state.picker_month,
                            -1,
                            archive_min,
                            archive_max,
                        );
                    }

                    let month_name = MONTH_NAMES[usize::from(state.picker_month - 1)];
                    ui.label(
                        egui::RichText::new(month_name)
                            .small()
                            .strong()
                            .color(theme::TEXT_PRIMARY),
                    );

                    egui::ComboBox::from_id_salt("timeline_picker_year_combo")
                        .selected_text(
                            egui::RichText::new(state.picker_year.to_string())
                                .small()
                                .strong(),
                        )
                        .width(64.0)
                        .show_ui(ui, |ui| {
                            for yr in (min_year..=max_year).rev() {
                                ui.selectable_value(&mut state.picker_year, yr, yr.to_string());
                            }
                        });
                    // Re-clamp immediately after changing year so `can_next_month` and the
                    // calendar grid below never flash a 1-frame out-of-range disabled month.
                    clamp_year_month(
                        &mut state.picker_year,
                        &mut state.picker_month,
                        min_ym,
                        max_ym,
                    );

                    let can_next_month = (state.picker_year, state.picker_month) < max_ym;
                    if ui
                        .add_enabled(
                            can_next_month,
                            egui::Button::new(egui::RichText::new("▶").small())
                                .min_size(egui::vec2(24.0, 22.0)),
                        )
                        .on_hover_text("Next month")
                        .clicked()
                    {
                        (state.picker_year, state.picker_month) = shift_year_month(
                            state.picker_year,
                            state.picker_month,
                            1,
                            archive_min,
                            archive_max,
                        );
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let today_target = if is_archive {
                            UtcDate::today_utc().clamp(archive_min, archive_max)
                        } else {
                            archive_max
                        };
                        let btn_label = if is_archive { "Today" } else { "Latest" };
                        if compact_button(ui, btn_label)
                            .on_hover_text(format!("Jump to {}", today_target.format_iso()))
                            .clicked()
                        {
                            emit_focused_date(today_target, clock, state.compare_focus, actions);
                            close_now = true;
                        }
                    });
                });
                clamp_year_month(
                    &mut state.picker_year,
                    &mut state.picker_month,
                    min_ym,
                    max_ym,
                );
                if (state.picker_year, state.picker_month) != header_prev_ym {
                    ui.ctx().request_repaint();
                }

                ui.add_space(4.0);

                // 2. Real Day-of-Month Calendar Grid (Mon..Sun, 1..31).
                let cell_gap = 2.0_f32;
                let cell_w = ((DATE_PICKER_WIDTH_PT - 20.0 - cell_gap * 6.0) / 7.0)
                    .floor()
                    .max(32.0);
                let cell_h = 28.0_f32;

                // Weekday column headers.
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = cell_gap;
                    for wd in WEEKDAY_ABBREVS {
                        let (rect, _) =
                            ui.allocate_exact_size(egui::vec2(cell_w, 16.0), egui::Sense::hover());
                        ui.painter().text(
                            rect.center(),
                            egui::Align2::CENTER_CENTER,
                            wd,
                            egui::FontId::proportional(10.0),
                            theme::TEXT_MUTED,
                        );
                    }
                });

                let first_of_month =
                    UtcDate::new(state.picker_year, state.picker_month, 1).unwrap_or(archive_min);
                let leading_blanks = iso_weekday_zero_based(first_of_month);
                let num_days = usize::from(days_in_month(state.picker_year, state.picker_month));
                let total_cells = leading_blanks + num_days;
                let num_rows = total_cells.div_ceil(7);

                for row in 0..num_rows {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = cell_gap;
                        for col in 0..7usize {
                            let slot = row * 7 + col;
                            if slot < leading_blanks || slot >= leading_blanks + num_days {
                                let _ = ui.allocate_exact_size(
                                    egui::vec2(cell_w, cell_h),
                                    egui::Sense::hover(),
                                );
                                continue;
                            }
                            let day = (slot - leading_blanks + 1) as u8;
                            let cell_date =
                                UtcDate::new(state.picker_year, state.picker_month, day)
                                    .unwrap_or(archive_max);
                            let enabled = cell_date >= archive_min && cell_date <= archive_max;
                            let is_selected = cell_date == focus_date;
                            let is_other_epoch = other_epoch_date == Some(cell_date);
                            let tick_opt = ticks
                                .binary_search_by_key(&cell_date, |t| t.date)
                                .ok()
                                .and_then(|idx| ticks.get(idx).copied());

                            let sense = if enabled {
                                egui::Sense::click()
                            } else {
                                egui::Sense::hover()
                            };
                            let (rect, mut resp) =
                                ui.allocate_exact_size(egui::vec2(cell_w, cell_h), sense);
                            if enabled && resp.hovered() {
                                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                            }

                            let painter = ui.painter();
                            if is_selected {
                                painter.rect_filled(rect, 5.0, theme::ACCENT_PRIMARY);
                                painter.rect_stroke(
                                    rect,
                                    5.0,
                                    egui::Stroke::new(1.0, theme::ACCENT_HOVER),
                                    egui::StrokeKind::Inside,
                                );
                            } else if is_other_epoch {
                                painter.rect_filled(rect, 5.0, theme::ELEVATED_CARD_BG);
                                painter.rect_stroke(
                                    rect,
                                    5.0,
                                    egui::Stroke::new(1.0, BADGE_CLOUD_COLOR),
                                    egui::StrokeKind::Inside,
                                );
                            } else if enabled && resp.hovered() {
                                painter.rect_filled(rect, 5.0, theme::SURFACE_HOVER);
                                painter.rect_stroke(
                                    rect,
                                    5.0,
                                    egui::Stroke::new(1.0, theme::HAIRLINE_BORDER_STRONG),
                                    egui::StrokeKind::Inside,
                                );
                            }

                            let day_color = if is_selected {
                                egui::Color32::WHITE
                            } else if !enabled {
                                theme::TEXT_MUTED.gamma_multiply(0.35)
                            } else if tick_opt.is_some() {
                                theme::TEXT_PRIMARY
                            } else {
                                theme::TEXT_MUTED
                            };
                            painter.text(
                                egui::pos2(rect.center().x, rect.top() + 10.5),
                                egui::Align2::CENTER_CENTER,
                                day.to_string(),
                                egui::FontId::proportional(11.0),
                                day_color,
                            );

                            // Cloud-colored acquisition dot (+ snow dot when snow >= 5%).
                            if let Some(tick) = tick_opt {
                                let dot_y = rect.bottom() - 5.5;
                                let dot_color = if is_selected {
                                    egui::Color32::WHITE
                                } else {
                                    tick_cloud_color(tick.cloud_cover)
                                };
                                let has_snow = tick.snow_ice_percentage.is_some_and(|s| s >= 5.0);
                                let cloud_dot_x = if has_snow {
                                    rect.center().x - 3.5
                                } else {
                                    rect.center().x
                                };
                                if tick.eligible {
                                    painter.circle_filled(
                                        egui::pos2(cloud_dot_x, dot_y),
                                        2.8,
                                        dot_color,
                                    );
                                } else {
                                    painter.circle_stroke(
                                        egui::pos2(cloud_dot_x, dot_y),
                                        2.6,
                                        egui::Stroke::new(1.2, dot_color.gamma_multiply(0.8)),
                                    );
                                }
                                if has_snow {
                                    let snow_color = if is_selected {
                                        egui::Color32::from_rgb(225, 245, 255)
                                    } else {
                                        SNOW_DOT_COLOR
                                    };
                                    painter.circle_filled(
                                        egui::pos2(rect.center().x + 3.5, dot_y),
                                        2.0,
                                        snow_color,
                                    );
                                }
                            }

                            let tip = if let Some(tick) = tick_opt {
                                format_tick_hover_tooltip(
                                    tick,
                                    clock,
                                    source_kind,
                                    state.compare_focus,
                                    max_cloud_cover,
                                )
                            } else {
                                cell_date.format_iso()
                            };
                            resp = resp.on_hover_text(tip);

                            if enabled && resp.clicked() {
                                emit_focused_date(cell_date, clock, state.compare_focus, actions);
                                close_now = true;
                            }
                        }
                    });
                    ui.add_space(2.0);
                }

                ui.add_space(2.0);
                ui.separator();
                ui.add_space(4.0);

                // 3. Direct ISO YYYY-MM-DD text jump + Go button (Enter submits).
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 5.0;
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
                                state.date_input_error = Some(format!(
                                    "Use YYYY-MM-DD (e.g. {})",
                                    archive_max.format_iso()
                                ));
                            }
                        }
                    }
                });
                if let Some(ref err) = state.date_input_error {
                    ui.colored_label(ERROR_TEXT_COLOR, egui::RichText::new(err).small());
                }

                // 4. Optional Custom Browse Range (archive sources) or First/Latest (local timeline).
                if is_archive {
                    ui.add_space(4.0);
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
                                    state.custom_range_error = Some(
                                        "Start date must be on or before end date.".to_owned(),
                                    );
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
                                    ui.ctx().request_repaint();
                                    close_now = true;
                                }
                                _ => {
                                    state.custom_range_error = Some(
                                        "Enter valid YYYY-MM-DD start & end dates.".to_owned(),
                                    );
                                }
                            }
                        }
                    });
                    if let Some(ref err) = state.custom_range_error {
                        ui.colored_label(ERROR_TEXT_COLOR, egui::RichText::new(err).small());
                    }
                } else {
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
            });

        if close_now {
            ui.close();
        }
    });
}
