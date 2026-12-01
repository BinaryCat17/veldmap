//! Forestry Domain Workspace view inside the Right Context Drawer:
//! - 2-layer native-grid zonal join launcher (`DemMosaic` `EPSG:4326` `cos(lat)`
//!   `Slope (°)` + optical `dNBR` `Pre − Post` / `NBR` / `NDMI` `Unweighted`)
//! - Independent `Hillshade Multiply` Terrain Drape quick control
//! - Live `< 1 ms` vector choropleth toggle (`Off | Mean / dNBR | Slope (°)`)
//! - Vertically stacked chart (`ui/analytics/charts.rs`)
//! - Sortable Multi-Metric Stand Table (`Stand | Area ha | dNBR / Mean |
//!   Slope ° | QA% | Severity`) with exact acquisition-date provenance and
//!   unified `FeatureRef` selection.
//!
//! Strictly presentation-only (`ui_forbidden`-compliant).

use eframe::egui;

use crate::analytics::{
    AnalyticsMetric, AnalyticsMode, AnalyticsResult, AnalyticsViewConfig, ChoroplethMetric,
    EpochRowStatus, SecondaryZonalRequest, WeightMode, find_slope_secondary_metric,
};
use crate::colormap::ColormapId;
use crate::layers::{LayerId, LayerSummaryKind};
use crate::terrain::ReliefMode;

use super::super::analytics::{
    AnalyticsUiAction, show_analytics_controls, show_analytics_empty_hint,
    show_analytics_progress_and_error,
};
use super::super::{BADGE_RECIPE_COLOR, WARN_TEXT_COLOR, WorkspaceCommand};
use super::{
    ChoroplethChoice, ContextDrawerAction, ContextDrawerInputs, ContextDrawerState, ZonalTableMode,
    show_choropleth_strip, show_missing_starter_actions, show_pixel_series_body,
    show_zonal_chart_and_table,
};

fn find_loaded_dem_layer(inputs: &ContextDrawerInputs<'_>) -> Option<(LayerId, String)> {
    inputs
        .layer_summaries
        .iter()
        .rev()
        .find(|l| matches!(l.kind, LayerSummaryKind::DemMosaic(_)))
        .map(|l| (l.id, l.name.clone()))
}

pub(super) fn show_forestry_section(
    ui: &mut egui::Ui,
    inputs: &ContextDrawerInputs<'_>,
    analytics_view: &mut AnalyticsViewConfig,
    state: &mut ContextDrawerState,
    actions: &mut Vec<ContextDrawerAction>,
) {
    let mut analytics_actions = Vec::new();

    // Independent Hillshade Multiply drape status pill for Forestry stands.
    let drape_layer = inputs.layer_summaries.iter().rev().find(|l| {
        matches!(
            &l.kind,
            LayerSummaryKind::DemMosaic(dm) if dm.terrain_drape
        )
    });
    let hillshade_active = drape_layer.is_some_and(|l| {
        l.visible
            && matches!(
                &l.kind,
                LayerSummaryKind::DemMosaic(dm) if dm.relief.mode == ReliefMode::Hillshade
            )
    });
    ui.horizontal_wrapped(|ui| {
        ui.weak(egui::RichText::new("Burn severity (dNBR = Pre − Post) + native DEM Slope (°)").small());
        if !hillshade_active
            && ui
                .small_button("Enable Hillshade Drape")
                .on_hover_text("Enable independent COP-DEM GLO-30 Hillshade Multiply drape above active optical lens")
                .clicked()
        {
            actions.push(ContextDrawerAction::EnableHillshadeDrape);
        }
    });

    // Mode tabs (`Stand Table` | `1D Pixel`).
    ui.horizontal(|ui| {
        if ui
            .selectable_label(
                state.analytics.mode == AnalyticsMode::ZonalAoi,
                "Stand Table",
            )
            .on_hover_text("Multi-metric Forestry stand zonal join (dNBR / index + DEM Slope °)")
            .clicked()
            && state.analytics.mode != AnalyticsMode::ZonalAoi
        {
            state.analytics.mode = AnalyticsMode::ZonalAoi;
            analytics_actions.push(AnalyticsUiAction::ModeChanged);
        }
        if ui
            .selectable_label(
                state.analytics.mode == AnalyticsMode::PixelSeries,
                "1D Pixel",
            )
            .on_hover_text("Click the globe to open Inspect Point, then click Plot 1D Time-Series")
            .clicked()
            && state.analytics.mode != AnalyticsMode::PixelSeries
        {
            state.analytics.mode = AnalyticsMode::PixelSeries;
            analytics_actions.push(AnalyticsUiAction::ModeChanged);
        }
    });

    if state.analytics.mode == AnalyticsMode::PixelSeries {
        show_analytics_controls(
            ui,
            inputs.layers,
            inputs.aois,
            inputs.running,
            inputs.picked_point,
            inputs.result.is_some(),
            false,
            &mut state.analytics,
            &mut analytics_actions,
        );
        show_pixel_series_body(ui, inputs, &mut analytics_actions, actions);
        return;
    }

    // Forestry 2-layer native-grid Zonal Join controls.
    // Prefer an optical / non-DemMosaic layer as the primary Forestry target so
    // `COP-DEM GLO-30` stays paired as the secondary Slope (°) pass.
    let is_dem_entry = |id: LayerId| -> bool {
        inputs
            .layer_summaries
            .iter()
            .find(|l| l.id == id)
            .is_some_and(|l| matches!(l.kind, LayerSummaryKind::DemMosaic(_)))
            || inputs
                .layers
                .iter()
                .find(|l| l.id == id)
                .is_some_and(|l| l.is_terrain_drape)
    };
    let has_optical_layer = inputs.layers.iter().any(|entry| !is_dem_entry(entry.id));
    if has_optical_layer
        && let Some(sel) = state.analytics.selected_layer
        && is_dem_entry(sel)
        && let Some(opt_layer) = inputs
            .layers
            .iter()
            .rev()
            .find(|entry| !is_dem_entry(entry.id))
    {
        state.analytics.selected_layer = Some(opt_layer.id);
    }

    let selected_layer_name = state
        .analytics
        .selected_layer
        .and_then(|id| inputs.layers.iter().find(|l| l.id == id))
        .map_or("No optical layer", |l| l.name.as_str());
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new("Optical:").small());
        egui::ComboBox::from_id_salt("forestry_optical_layer_combo")
            .selected_text(selected_layer_name)
            .width((ui.available_width() - 8.0).clamp(120.0, 250.0))
            .show_ui(ui, |ui| {
                for l in inputs
                    .layers
                    .iter()
                    .rev()
                    .filter(|entry| !has_optical_layer || !is_dem_entry(entry.id))
                {
                    ui.selectable_value(&mut state.analytics.selected_layer, Some(l.id), &l.name);
                }
            });
    });

    let selected_aoi_label = state
        .analytics
        .selected_vector_id
        .and_then(|id| inputs.aois.iter().find(|a| a.id == id))
        .map_or_else(
            || "No stand AOI".to_owned(),
            |a| format!("{} ({})", a.name, a.polygon_count),
        );
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new("Stands:").small());
        egui::ComboBox::from_id_salt("forestry_aoi_combo")
            .selected_text(selected_aoi_label)
            .width((ui.available_width() - 8.0).clamp(120.0, 250.0))
            .show_ui(ui, |ui| {
                for aoi in inputs.aois {
                    let lbl = format!("{} ({} poly)", aoi.name, aoi.polygon_count);
                    ui.selectable_value(&mut state.analytics.selected_vector_id, Some(aoi.id), lbl);
                }
            });
    });

    let dem_layer = find_loaded_dem_layer(inputs);
    ui.horizontal_wrapped(|ui| {
        ui.checkbox(
            &mut state.forestry_include_dem_slope,
            egui::RichText::new("Join DEM Slope (°)").small(),
        )
        .on_hover_text(
            "Run sequential Pass 1 DEM Slope (°) with EPSG:4326 cos(lat) weighting, then Pass 2 optical dNBR/index joined by feature_row_index",
        );
        if state.forestry_include_dem_slope {
            if let Some((_, ref dem_name)) = dem_layer {
                ui.colored_label(
                    BADGE_RECIPE_COLOR,
                    egui::RichText::new(format!("{dem_name} (cos lat)")).small(),
                );
            } else {
                ui.colored_label(
                    WARN_TEXT_COLOR,
                    egui::RichText::new("No DEM loaded").small(),
                );
                if ui.small_button("+ COP-DEM 30 m").clicked() {
                    actions.push(ContextDrawerAction::EnableHillshadeDrape);
                }
            }
        }
    });

    ui.horizontal_wrapped(|ui| {
        if inputs.running {
            if ui.button("Cancel").clicked() {
                analytics_actions.push(AnalyticsUiAction::Cancel);
            }
        } else {
            let can_run = state.analytics.selected_layer.is_some()
                && state.analytics.selected_vector_id.is_some();
            let btn_label = if state.forestry_include_dem_slope {
                "Run Stand Join"
            } else {
                "Run Stand Stats"
            };
            if ui
                .add_enabled(can_run, egui::Button::new(btn_label))
                .on_hover_text(
                    "Compute multi-metric Forestry stand table (optical dNBR/index + native-grid DEM Slope °)",
                )
                .clicked()
                && let (Some(layer_id), Some(vector_layer_id)) = (
                    state.analytics.selected_layer,
                    state.analytics.selected_vector_id,
                )
            {
                let secondary = if state.forestry_include_dem_slope {
                    vec![SecondaryZonalRequest::dem_slope(
                        dem_layer.as_ref().map(|(id, _)| *id),
                    )]
                } else {
                    Vec::new()
                };
                analytics_actions.push(AnalyticsUiAction::RunZonal {
                    layer_id,
                    vector_layer_id,
                    weighting: WeightMode::Unweighted,
                    metric: AnalyticsMetric::Default,
                    secondary,
                });
            }
        }

        if ui
            .small_button("Draw AOI")
            .on_hover_text("Draw a forest stand polygon on the globe")
            .clicked()
        {
            analytics_actions.push(AnalyticsUiAction::Workspace(
                WorkspaceCommand::DrawPolygonAoi,
            ));
        }

        if ui
            .add_enabled(inputs.result.is_some(), egui::Button::new("Export CSV…"))
            .on_hover_text("Export multi-metric stand table as RFC 4180 CSV")
            .clicked()
        {
            analytics_actions.push(AnalyticsUiAction::ExportCsv);
        }
    });

    if let Some(AnalyticsResult::Zonal(zonal)) = inputs.result {
        let slope_sec = find_slope_secondary_metric(zonal);
        let has_slope = slope_sec.is_some_and(|s| {
            s.rows
                .iter()
                .any(|r| r.status == EpochRowStatus::Ok && r.stats.mean.is_some())
        });
        let choices = [
            ChoroplethChoice {
                metric: ChoroplethMetric::Off,
                label: "Off",
                enabled: true,
                default_colormap: None,
            },
            ChoroplethChoice {
                metric: ChoroplethMetric::Mean,
                label: &zonal.formula_or_band,
                enabled: true,
                default_colormap: Some(ColormapId::RdBu),
            },
            ChoroplethChoice {
                metric: ChoroplethMetric::SlopeDeg,
                label: "Slope (°)",
                enabled: has_slope,
                default_colormap: Some(ColormapId::Inferno),
            },
        ];
        show_choropleth_strip(
            ui,
            "forestry_choropleth_cmap",
            &choices,
            &[
                ColormapId::RdBu,
                ColormapId::Inferno,
                ColormapId::RdYlGn,
                ColormapId::Viridis,
                ColormapId::BrBG,
            ],
            analytics_view,
            actions,
        );
    }

    ui.separator();
    show_analytics_progress_and_error(ui, inputs.running, inputs.progress, inputs.last_error);

    match inputs.result {
        Some(AnalyticsResult::Zonal(zonal)) => {
            if let Some(sec) = find_slope_secondary_metric(zonal)
                && let Some(err) = &sec.error
            {
                ui.group(|ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.colored_label(
                            WARN_TEXT_COLOR,
                            egui::RichText::new(format!("DEM Slope unavailable: {err}")).small(),
                        );
                        if sec.layer_id.is_none()
                            && ui.small_button("Enable COP-DEM 30 m").clicked()
                        {
                            actions.push(ContextDrawerAction::EnableHillshadeDrape);
                        }
                    });
                });
            }
            show_zonal_chart_and_table(
                ui,
                inputs,
                zonal,
                ZonalTableMode::Forestry,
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
                "forestry",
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
