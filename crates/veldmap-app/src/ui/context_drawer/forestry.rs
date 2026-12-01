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
    AnalyticsMode, AnalyticsResult, BurnSeverityClass, ChoroplethMetric, EpochRowStatus,
    ForestrySortColumn, WeightMode, build_forestry_stand_table, find_slope_secondary_metric,
    sort_forestry_stand_table,
};
use crate::colormap::ColormapId;
use crate::layers::{LayerId, LayerSummaryKind};
use crate::terrain::ReliefMode;
use crate::vectors::FeatureRef;

use super::super::analytics::charts::{fmt_opt_4, paint_zonal_chart, series_color};
use super::super::analytics::{
    AnalyticsUiAction, show_analytics_controls, show_analytics_empty_hint,
    show_analytics_progress_and_error, show_analytics_result_vertical, status_color,
};
use super::super::{BADGE_CLOUD_COLOR, BADGE_RECIPE_COLOR, ERROR_TEXT_COLOR, WARN_TEXT_COLOR};
use super::{
    ContextDrawerAction, ContextDrawerInputs, ContextDrawerState, show_missing_starter_actions,
};

fn forestry_sort_header_button(
    ui: &mut egui::Ui,
    label: &str,
    col: ForestrySortColumn,
    state: &mut ContextDrawerState,
) {
    let active = state.forestry_sort_col == col;
    let text = if active {
        if state.forestry_sort_asc {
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
            state.forestry_sort_asc = !state.forestry_sort_asc;
        } else {
            state.forestry_sort_col = col;
            state.forestry_sort_asc = matches!(col, ForestrySortColumn::Stand);
        }
    }
}

fn severity_color(sev: BurnSeverityClass) -> egui::Color32 {
    match sev {
        BurnSeverityClass::Regrowth => BADGE_CLOUD_COLOR,
        BurnSeverityClass::Unburned => BADGE_RECIPE_COLOR,
        BurnSeverityClass::Low => egui::Color32::from_rgb(205, 220, 110),
        BurnSeverityClass::ModerateLow => WARN_TEXT_COLOR,
        BurnSeverityClass::ModerateHigh => egui::Color32::from_rgb(240, 140, 75),
        BurnSeverityClass::High => ERROR_TEXT_COLOR,
    }
}

fn show_forestry_choropleth_strip(
    ui: &mut egui::Ui,
    primary_label: &str,
    has_slope: bool,
    state: &mut ContextDrawerState,
    actions: &mut Vec<ContextDrawerAction>,
) {
    ui.horizontal_wrapped(|ui| {
        ui.label(egui::RichText::new("Globe Fill:").small().strong());
        let prev_metric = state.choropleth_metric;
        let choices = [
            (ChoroplethMetric::Off, "Off"),
            (ChoroplethMetric::Mean, primary_label),
            (ChoroplethMetric::SlopeDeg, "Slope (°)"),
        ];
        for (metric, label) in choices {
            let enabled = metric != ChoroplethMetric::SlopeDeg || has_slope;
            let active = state.choropleth_metric == metric;
            let resp = ui.add_enabled(
                enabled,
                egui::Button::selectable(active, egui::RichText::new(label).small()),
            );
            if enabled && resp.clicked() && !active {
                state.choropleth_metric = metric;
                if metric == ChoroplethMetric::SlopeDeg {
                    state.choropleth_colormap = ColormapId::Inferno;
                } else if metric == ChoroplethMetric::Mean {
                    state.choropleth_colormap = ColormapId::RdBu;
                }
            }
        }
        if state.choropleth_metric != ChoroplethMetric::Off {
            let prev_cmap = state.choropleth_colormap;
            egui::ComboBox::from_id_salt("forestry_choropleth_cmap")
                .selected_text(egui::RichText::new(state.choropleth_colormap.label()).small())
                .width(88.0)
                .show_ui(ui, |ui| {
                    for id in [
                        ColormapId::RdBu,
                        ColormapId::Inferno,
                        ColormapId::RdYlGn,
                        ColormapId::Viridis,
                        ColormapId::BrBG,
                    ] {
                        ui.selectable_value(&mut state.choropleth_colormap, id, id.label());
                    }
                });
            if state.choropleth_colormap != prev_cmap {
                actions.push(ContextDrawerAction::ChoroplethChanged);
            }
        }
        if state.choropleth_metric != prev_metric {
            actions.push(ContextDrawerAction::ChoroplethChanged);
        }
    });
}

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

    // Mode tabs (`AOI Zonal` | `1D Pixel`).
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
                let dem_layer_id = if state.forestry_include_dem_slope {
                    dem_layer.as_ref().map(|(id, _)| *id)
                } else {
                    None
                };
                analytics_actions.push(AnalyticsUiAction::RunForestryJoin {
                    optical_layer_id: layer_id,
                    dem_layer_id,
                    include_dem_slope: state.forestry_include_dem_slope,
                    vector_layer_id,
                    optical_weighting: WeightMode::Unweighted,
                });
            }
        }

        if ui
            .small_button("Draw AOI")
            .on_hover_text("Draw a forest stand polygon on the globe")
            .clicked()
        {
            analytics_actions.push(AnalyticsUiAction::DrawPolygonAoi);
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
        show_forestry_choropleth_strip(ui, &zonal.formula_or_band, has_slope, state, actions);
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
            "forestry",
            !inputs.layers.is_empty(),
            !inputs.vector_summaries.is_empty(),
            actions,
        );
        for act in analytics_actions {
            actions.push(ContextDrawerAction::Analytics(act));
        }
        return;
    };

    // Acquisition-date & native-grid provenance header.
    let latest_date = zonal
        .epochs
        .last()
        .map_or("Current", |e| e.date_label.as_str());
    ui.label(
        egui::RichText::new(format!(
            "{} · {} · {}",
            zonal.layer_name, zonal.formula_or_band, latest_date
        ))
        .small()
        .strong(),
    );
    let slope_sec = find_slope_secondary_metric(zonal);
    let grid_note = match slope_sec {
        Some(sec) if sec.error.is_none() => format!(
            "Optical: {} ({}) + Slope: {} ({})",
            if zonal.crs.is_empty() {
                "native"
            } else {
                &zonal.crs
            },
            zonal.weighting.label(),
            if sec.crs.is_empty() {
                "EPSG:4326"
            } else {
                &sec.crs
            },
            sec.weighting.label()
        ),
        _ => format!(
            "Optical: {} ({})",
            if zonal.crs.is_empty() {
                "native"
            } else {
                &zonal.crs
            },
            zonal.weighting.label()
        ),
    };
    ui.weak(egui::RichText::new(grid_note).small());

    if let Some(sec) = slope_sec
        && let Some(err) = &sec.error
    {
        ui.group(|ui| {
            ui.horizontal_wrapped(|ui| {
                ui.colored_label(
                    WARN_TEXT_COLOR,
                    egui::RichText::new(format!("DEM Slope unavailable: {err}")).small(),
                );
                if sec.layer_id.is_none() && ui.small_button("Enable COP-DEM 30 m").clicked() {
                    actions.push(ContextDrawerAction::EnableHillshadeDrape);
                }
            });
        });
    }

    // Vertically stacked chart above the Multi-Metric Stand Table.
    let chart_w = ui.available_width().max(200.0);
    let chart_h = 155.0;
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

    let mut rows = build_forestry_stand_table(zonal);
    sort_forestry_stand_table(&mut rows, state.forestry_sort_col, state.forestry_sort_asc);
    let show_severity = rows.iter().any(|r| r.severity.is_some());
    let primary_col_label = zonal.formula_or_band.as_str();

    ui.add_space(6.0);
    egui::ScrollArea::vertical()
        .id_salt("forestry_stand_table_scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            egui::Grid::new("forestry_stand_table_grid")
                .striped(true)
                .spacing([6.0, 3.0])
                .show(ui, |ui| {
                    forestry_sort_header_button(ui, "Stand", ForestrySortColumn::Stand, state);
                    forestry_sort_header_button(ui, "Area ha", ForestrySortColumn::AreaHa, state);
                    forestry_sort_header_button(
                        ui,
                        primary_col_label,
                        ForestrySortColumn::Primary,
                        state,
                    );
                    forestry_sort_header_button(ui, "Slope °", ForestrySortColumn::SlopeDeg, state);
                    forestry_sort_header_button(ui, "QA%", ForestrySortColumn::QaPct, state);
                    if show_severity {
                        forestry_sort_header_button(
                            ui,
                            "Severity",
                            ForestrySortColumn::Severity,
                            state,
                        );
                    }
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
                        let provenance_tip = match &row.scene_id {
                            Some(sid) => format!("Date: {}\nScenes: {sid}", row.date_label),
                            None => format!("Date: {}", row.date_label),
                        };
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
                                    egui::RichText::new(&row.stand_name).small(),
                                )
                                .on_hover_text(provenance_tip)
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
                        if let Some(m) = row.primary_mean {
                            ui.monospace(egui::RichText::new(format!("{m:+.3}")).small());
                        } else {
                            ui.colored_label(
                                status_color(row.primary_status),
                                egui::RichText::new(fmt_opt_4(None)).small(),
                            );
                        }

                        if let Some(slope) = row.slope_mean_deg {
                            ui.monospace(egui::RichText::new(format!("{slope:.1}°")).small());
                        } else if let Some(st) = row.slope_status {
                            ui.colored_label(status_color(st), egui::RichText::new("—").small());
                        } else {
                            ui.weak(egui::RichText::new("—").small());
                        }

                        ui.monospace(egui::RichText::new(row.qa_masked.format_cell()).small());

                        if show_severity {
                            if let Some(sev) = row.severity {
                                ui.colored_label(
                                    severity_color(sev),
                                    egui::RichText::new(sev.label()).small().strong(),
                                );
                            } else {
                                ui.weak(egui::RichText::new("—").small());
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
