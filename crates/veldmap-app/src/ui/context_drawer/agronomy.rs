//! Agronomy Domain Workspace view inside the Right Context Drawer:
//! - Live `< 1 ms` vector choropleth toggle (`Off | Mean | Δ vs Ref`)
//! - Vertically stacked Seasonal Curve chart (`ui/analytics/charts.rs`)
//! - Sortable Field Leaderboard (`Field | Area ha | Mean | Δ vs Ref |
//!   QA/Cloud% | Alert`) with configurable alert threshold and unified
//!   `FeatureRef` selection.

use eframe::egui;

use crate::analytics::{AnalyticsMode, AnalyticsResult, AnalyticsViewConfig};

use super::super::analytics::{
    show_analytics_controls, show_analytics_empty_hint, show_analytics_progress_and_error,
};
use super::{
    ContextDrawerAction, ContextDrawerInputs, ContextDrawerState, ZonalTableMode,
    show_default_choropleth_strip, show_missing_starter_actions, show_pixel_series_body,
    show_zonal_chart_and_table,
};

pub(super) fn show_agronomy_section(
    ui: &mut egui::Ui,
    inputs: &ContextDrawerInputs<'_>,
    analytics_view: &mut AnalyticsViewConfig,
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
        show_pixel_series_body(ui, inputs, &mut analytics_actions, actions);
        return;
    }

    // Agronomy Zonal Leaderboard controls: Choropleth binding + Alert threshold + Ref epoch.
    if let Some(AnalyticsResult::Zonal(zonal)) = inputs.result {
        let has_multi_epoch = zonal.epochs.len() >= 2;
        show_default_choropleth_strip(ui, has_multi_epoch, analytics_view, actions);

        ui.horizontal_wrapped(|ui| {
            ui.label(egui::RichText::new("Alert Δ ≤").small());
            ui.add(
                egui::DragValue::new(&mut analytics_view.alert_config.delta_threshold)
                    .speed(0.01)
                    .range(-1.0..=0.0)
                    .fixed_decimals(2),
            )
            .on_hover_text("Flag fields whose Δ vs Ref drops at or below this threshold");

            if has_multi_epoch {
                let ref_max = zonal.epochs.len().saturating_sub(2);
                let ref_pos = analytics_view.ref_epoch_pos.unwrap_or(0).min(ref_max);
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
                                && analytics_view.ref_epoch_pos != Some(pos)
                            {
                                analytics_view.ref_epoch_pos = Some(pos);
                                actions.push(ContextDrawerAction::ChoroplethChanged);
                            }
                        }
                    });
            }
        });
    }

    ui.separator();
    show_analytics_progress_and_error(ui, inputs.running, inputs.progress, inputs.last_error);

    match inputs.result {
        Some(AnalyticsResult::Zonal(zonal)) => {
            show_zonal_chart_and_table(
                ui,
                inputs,
                zonal,
                ZonalTableMode::Agronomy,
                analytics_view,
                &mut analytics_actions,
            );
        }
        _ => {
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
        }
    }

    for act in analytics_actions {
        actions.push(ContextDrawerAction::Analytics(act));
    }
}
