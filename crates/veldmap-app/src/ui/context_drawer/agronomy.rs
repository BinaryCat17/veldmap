//! Agronomy Domain Workspace view inside the Right Context Drawer:
//! - Live `< 1 ms` vector choropleth toggle (`Off | Mean | Δ vs Ref`)
//! - Vertically stacked Seasonal Curve chart (`ui/analytics/charts.rs`)
//! - Sortable Field Leaderboard (`Field | Area ha | Mean | Δ vs Ref |
//!   QA/Cloud% | Alert`) with configurable alert threshold and unified
//!   `FeatureRef` selection.

use eframe::egui;

use crate::analytics::{
    AnalyticsMode, AnalyticsResult, FieldAlertStatus, LeaderboardSortColumn,
    build_field_leaderboard, sort_field_leaderboard,
};
use crate::vectors::FeatureRef;

use super::super::analytics::charts::{fmt_opt_4, paint_zonal_chart, series_color};
use super::super::analytics::{
    AnalyticsUiAction, show_analytics_controls, show_analytics_empty_hint,
    show_analytics_progress_and_error, show_analytics_result_vertical, status_color,
};
use super::super::{BADGE_RECIPE_COLOR, ERROR_TEXT_COLOR, WARN_TEXT_COLOR};
use super::{
    ContextDrawerAction, ContextDrawerInputs, ContextDrawerState, show_choropleth_strip,
    show_missing_starter_actions,
};

fn sort_header_button(
    ui: &mut egui::Ui,
    label: &str,
    col: LeaderboardSortColumn,
    state: &mut ContextDrawerState,
) {
    let active = state.leaderboard_sort_col == col;
    let text = if active {
        if state.leaderboard_sort_asc {
            format!("{label} ▲")
        } else {
            format!("{label} ▼")
        }
    } else {
        label.to_owned()
    };
    if ui
        .add(
            egui::Button::selectable(active, egui::RichText::new(text).small().strong())
                .frame(false),
        )
        .clicked()
    {
        if active {
            state.leaderboard_sort_asc = !state.leaderboard_sort_asc;
        } else {
            state.leaderboard_sort_col = col;
            state.leaderboard_sort_asc = matches!(col, LeaderboardSortColumn::Field);
        }
    }
}

pub(super) fn show_agronomy_section(
    ui: &mut egui::Ui,
    inputs: &ContextDrawerInputs<'_>,
    state: &mut ContextDrawerState,
    actions: &mut Vec<ContextDrawerAction>,
) {
    let mut analytics_actions = Vec::new();
    show_analytics_controls(
        ui,
        inputs.layers,
        inputs.aois,
        inputs.running,
        inputs.picked_point,
        inputs.result.is_some(),
        true,
        &mut state.analytics,
        &mut analytics_actions,
    );

    if state.analytics.mode == AnalyticsMode::PixelSeries {
        ui.separator();
        show_analytics_progress_and_error(ui, inputs.running, inputs.progress, inputs.last_error);
        match inputs.result {
            Some(result @ AnalyticsResult::Pixel(_)) => {
                show_analytics_result_vertical(
                    ui,
                    result,
                    inputs.selected_polygon,
                    inputs.hovered_polygon,
                    &mut analytics_actions,
                );
            }
            _ => {
                show_analytics_empty_hint(
                    ui,
                    AnalyticsMode::PixelSeries,
                    inputs.picked_point,
                    !inputs.layers.is_empty(),
                    !inputs.aois.is_empty(),
                );
            }
        }
        for act in analytics_actions {
            actions.push(ContextDrawerAction::Analytics(act));
        }
        return;
    }

    // Agronomy Zonal Leaderboard controls: Choropleth binding + Alert threshold + Ref epoch.
    if let Some(AnalyticsResult::Zonal(zonal)) = inputs.result {
        let has_multi_epoch = zonal.epochs.len() >= 2;
        show_choropleth_strip(ui, has_multi_epoch, state, actions);

        ui.horizontal_wrapped(|ui| {
            ui.label(egui::RichText::new("Alert Δ ≤").small());
            ui.add(
                egui::DragValue::new(&mut state.alert_config.delta_threshold)
                    .speed(0.01)
                    .range(-1.0..=0.0)
                    .fixed_decimals(2),
            )
            .on_hover_text("Flag fields whose Δ vs Ref drops at or below this threshold");

            if has_multi_epoch {
                let ref_max = zonal.epochs.len().saturating_sub(2);
                let ref_pos = state.ref_epoch_pos.unwrap_or(0).min(ref_max);
                let ref_label = zonal
                    .epochs
                    .get(ref_pos)
                    .map_or("Ref", |e| e.date_label.as_str());
                ui.label(egui::RichText::new("Ref:").small());
                egui::ComboBox::from_id_salt("agronomy_ref_epoch_combo")
                    .selected_text(egui::RichText::new(ref_label).small())
                    .width(90.0)
                    .show_ui(ui, |ui| {
                        for (pos, ep) in zonal.epochs.iter().take(ref_max + 1).enumerate() {
                            if ui
                                .selectable_label(pos == ref_pos, &ep.date_label)
                                .clicked()
                                && state.ref_epoch_pos != Some(pos)
                            {
                                state.ref_epoch_pos = Some(pos);
                                actions.push(ContextDrawerAction::ChoroplethChanged);
                            }
                        }
                    });
            }
        });
    }

    ui.separator();
    show_analytics_progress_and_error(ui, inputs.running, inputs.progress, inputs.last_error);

    let Some(AnalyticsResult::Zonal(zonal)) = inputs.result else {
        show_analytics_empty_hint(
            ui,
            AnalyticsMode::ZonalAoi,
            inputs.picked_point,
            !inputs.layers.is_empty(),
            !inputs.aois.is_empty(),
        );
        show_missing_starter_actions(
            ui,
            "agronomy",
            !inputs.layers.is_empty(),
            !inputs.vector_summaries.is_empty(),
            actions,
        );
        for act in analytics_actions {
            actions.push(ContextDrawerAction::Analytics(act));
        }
        return;
    };

    // Vertically stacked Seasonal Curve Chart above the Sortable Field Leaderboard.
    let chart_w = ui.available_width().max(200.0);
    let chart_h = 165.0;
    let latest_label = zonal
        .epochs
        .last()
        .map_or("Current", |e| e.date_label.as_str());
    ui.label(
        egui::RichText::new(format!(
            "{} · {} · {} ({} epochs)",
            zonal.layer_name,
            zonal.formula_or_band,
            latest_label,
            zonal.epochs.len()
        ))
        .small()
        .strong(),
    );

    let mut next_hover: Option<usize> = None;
    let interaction = paint_zonal_chart(
        ui,
        zonal,
        inputs.selected_polygon,
        inputs.hovered_polygon,
        chart_w,
        chart_h,
    );
    if interaction.hovered_polygon.is_some() {
        next_hover = interaction.hovered_polygon;
    }
    if let Some(clicked) = interaction.clicked_polygon {
        let toggled = if inputs.selected_polygon == Some(clicked) {
            None
        } else {
            Some(clicked)
        };
        analytics_actions.push(AnalyticsUiAction::SelectPolygon(toggled));
    }

    let mut rows = build_field_leaderboard(zonal, state.ref_epoch_pos, state.alert_config);
    sort_field_leaderboard(
        &mut rows,
        state.leaderboard_sort_col,
        state.leaderboard_sort_asc,
    );

    ui.add_space(6.0);
    egui::ScrollArea::vertical()
        .id_salt("agronomy_leaderboard_scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            egui::Grid::new("agronomy_leaderboard_grid")
                .striped(true)
                .spacing([6.0, 3.0])
                .show(ui, |ui| {
                    sort_header_button(ui, "Field", LeaderboardSortColumn::Field, state);
                    sort_header_button(ui, "Area ha", LeaderboardSortColumn::AreaHa, state);
                    sort_header_button(ui, "Mean", LeaderboardSortColumn::Mean, state);
                    sort_header_button(ui, "Δ vs Ref", LeaderboardSortColumn::DeltaVsRef, state);
                    sort_header_button(ui, "QA/Cloud%", LeaderboardSortColumn::QaPct, state);
                    sort_header_button(ui, "Alert", LeaderboardSortColumn::Alert, state);
                    ui.end_row();

                    for row in &rows {
                        let is_sel = inputs.selected_polygon == Some(row.polygon_index)
                            || inputs.result_vector_id.is_some_and(|lid| {
                                inputs.selected_feature
                                    == Some(FeatureRef {
                                        layer_id: lid,
                                        row_index: row.feature_row_index,
                                    })
                            });
                        let resp = ui
                            .horizontal(|ui| {
                                let (swatch_rect, _) = ui.allocate_exact_size(
                                    egui::vec2(7.0, 7.0),
                                    egui::Sense::hover(),
                                );
                                ui.painter().rect_filled(
                                    swatch_rect,
                                    1.5,
                                    series_color(row.polygon_index),
                                );
                                ui.selectable_label(
                                    is_sel,
                                    egui::RichText::new(&row.field_name).small(),
                                )
                            })
                            .inner;
                        if resp.hovered() {
                            next_hover = Some(row.polygon_index);
                        }
                        if resp.clicked() {
                            let toggled = if is_sel {
                                None
                            } else {
                                Some(row.polygon_index)
                            };
                            analytics_actions.push(AnalyticsUiAction::SelectPolygon(toggled));
                        }

                        ui.monospace(egui::RichText::new(format!("{:.1}", row.area_ha)).small());
                        if let Some(m) = row.mean {
                            ui.monospace(egui::RichText::new(format!("{m:.3}")).small());
                        } else {
                            ui.colored_label(
                                status_color(row.status),
                                egui::RichText::new(fmt_opt_4(None)).small(),
                            );
                        }

                        if let Some(d) = row.delta_vs_ref {
                            let col = if d <= state.alert_config.delta_threshold {
                                ERROR_TEXT_COLOR
                            } else if d > 0.01 {
                                BADGE_RECIPE_COLOR
                            } else {
                                ui.visuals().text_color()
                            };
                            ui.colored_label(
                                col,
                                egui::RichText::new(format!("{d:+.3}")).monospace().small(),
                            );
                        } else {
                            ui.weak(egui::RichText::new("—").small());
                        }

                        ui.monospace(egui::RichText::new(row.qa_masked.format_cell()).small());

                        match &row.alert {
                            FieldAlertStatus::Normal => {
                                ui.colored_label(
                                    BADGE_RECIPE_COLOR,
                                    egui::RichText::new("OK").small(),
                                );
                            }
                            FieldAlertStatus::Alert(msg) => {
                                ui.colored_label(
                                    WARN_TEXT_COLOR,
                                    egui::RichText::new(msg).small().strong(),
                                );
                            }
                        }
                        ui.end_row();
                    }
                });
        });

    if next_hover != inputs.hovered_polygon {
        analytics_actions.push(AnalyticsUiAction::HoverPolygon(next_hover));
    }

    for act in analytics_actions {
        actions.push(ContextDrawerAction::Analytics(act));
    }
}
