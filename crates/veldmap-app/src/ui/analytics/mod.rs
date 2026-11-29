//! Presentation-only collapsible bottom Analytics drawer for 1D pixel
//! time-series, multi-polygon AOI zonal statistics, linked chart↔globe
//! highlighting, live progress/cancel UX, and RFC 4180 CSV export.
//!
//! Strictly honors the `ui/` isolation boundary (zero `veldmap-net`,
//! `veldmap-raster`, `veldmap-storage`, `SceneState`, or worker imports).

mod charts;

use eframe::egui;

use crate::analytics::{
    AnalyticsAoiOption, AnalyticsMetric, AnalyticsMode, AnalyticsProgress, AnalyticsResult,
    EpochRowStatus, WeightMode,
};
use crate::format;
use crate::layers::{LayerId, LayerListEntry};
use crate::vectors::VectorLayerId;

use super::{BADGE_RECIPE_COLOR, ERROR_TEXT_COLOR, WARN_TEXT_COLOR};

/// Transient presentation state for the bottom Analytics panel.
#[derive(Clone, Debug, Default)]
pub(crate) struct AnalyticsPanelState {
    pub(crate) open: bool,
    pub(crate) mode: AnalyticsMode,
    pub(crate) selected_layer: Option<LayerId>,
    pub(crate) selected_vector_id: Option<VectorLayerId>,
    pub(crate) weighting: WeightMode,
    pub(crate) metric: AnalyticsMetric,
}

impl AnalyticsPanelState {
    /// Ensure selected raster layer stays valid as layers load or are removed
    /// without disturbing `selected_vector_id`.
    pub(crate) fn reconcile_layers(&mut self, layers: &[LayerListEntry]) {
        if self
            .selected_layer
            .is_none_or(|id| !layers.iter().any(|l| l.id == id))
        {
            self.selected_layer = layers.last().map(|l| l.id);
        }
        let supports_slope = self
            .selected_layer
            .and_then(|id| layers.iter().find(|l| l.id == id))
            .is_some_and(|l| l.supports_slope_metric);
        if !supports_slope {
            self.metric = AnalyticsMetric::Default;
        }
    }

    /// Ensure selected raster layer and AOI vector ID stay valid as layers load
    /// or are removed.
    pub(crate) fn reconcile(&mut self, layers: &[LayerListEntry], aois: &[AnalyticsAoiOption]) {
        self.reconcile_layers(layers);
        if self
            .selected_vector_id
            .is_none_or(|id| !aois.iter().any(|a| a.vector_layer_id == id))
        {
            self.selected_vector_id = aois.last().map(|a| a.vector_layer_id);
        }
    }
}

/// Read-only snapshot passed into [`show_analytics_panel`].
pub(crate) struct AnalyticsPanelInputs<'a> {
    pub(crate) layers: &'a [LayerListEntry],
    pub(crate) aois: &'a [AnalyticsAoiOption],
    pub(crate) running: bool,
    pub(crate) progress: Option<&'a AnalyticsProgress>,
    pub(crate) result: Option<&'a AnalyticsResult>,
    pub(crate) last_error: Option<&'a str>,
    pub(crate) picked_point: Option<(f64, f64)>,
    pub(crate) selected_polygon: Option<usize>,
    pub(crate) hovered_polygon: Option<usize>,
}

/// Typed user actions emitted by the Analytics panel and applied by `VeldmapApp`.
#[derive(Clone, Debug)]
pub(crate) enum AnalyticsUiAction {
    Close,
    ModeChanged,
    RunZonal {
        layer_id: LayerId,
        vector_layer_id: VectorLayerId,
        weighting: WeightMode,
        metric: AnalyticsMetric,
    },
    RunPixel {
        layer_id: LayerId,
        metric: AnalyticsMetric,
    },
    Cancel,
    DrawPolygonAoi,
    ExportCsv,
    HoverPolygon(Option<usize>),
    SelectPolygon(Option<usize>),
}

/// Render the collapsible bottom Analytics drawer when `state.open == true`.
pub(crate) fn show_analytics_panel(
    ui: &mut egui::Ui,
    inputs: AnalyticsPanelInputs<'_>,
    state: &mut AnalyticsPanelState,
) -> Vec<AnalyticsUiAction> {
    if !state.open {
        return Vec::new();
    }
    state.reconcile(inputs.layers, inputs.aois);

    let mut actions = Vec::new();
    egui::Panel::bottom("analytics_panel")
        .resizable(true)
        .default_size(240.0)
        .size_range(160.0..=440.0)
        .show(ui, |ui| {
            show_header_controls(ui, &inputs, state, &mut actions);
            ui.separator();

            if inputs.running {
                if let Some(prog) = inputs.progress {
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::ProgressBar::new(prog.fraction())
                                .desired_width(180.0)
                                .show_percentage(),
                        );
                        ui.small(format!(
                            "Epoch {}/{} · {} (chunks {}/{})",
                            (prog.completed_epochs + 1).min(prog.total_epochs.max(1)),
                            prog.total_epochs.max(1),
                            prog.current_label,
                            prog.completed_chunks,
                            prog.total_chunks
                        ));
                    });
                } else {
                    ui.weak("Running analytical scan…");
                }
            }

            if let Some(err) = inputs.last_error {
                ui.colored_label(ERROR_TEXT_COLOR, err);
            }

            let Some(result) = inputs.result else {
                show_empty_hint(
                    ui,
                    state.mode,
                    inputs.picked_point,
                    !inputs.layers.is_empty(),
                    !inputs.aois.is_empty(),
                );
                return;
            };

            show_result_body(
                ui,
                result,
                inputs.selected_polygon,
                inputs.hovered_polygon,
                &mut actions,
            );
        });

    actions
}

fn show_header_controls(
    ui: &mut egui::Ui,
    inputs: &AnalyticsPanelInputs<'_>,
    state: &mut AnalyticsPanelState,
    actions: &mut Vec<AnalyticsUiAction>,
) {
    ui.horizontal_wrapped(|ui| {
        ui.strong("Analytics");
        ui.separator();

        if ui
            .selectable_label(state.mode == AnalyticsMode::PixelSeries, "1D Pixel")
            .on_hover_text("Click on the globe to inspect a 1D pixel time-series")
            .clicked()
            && state.mode != AnalyticsMode::PixelSeries
        {
            state.mode = AnalyticsMode::PixelSeries;
            actions.push(AnalyticsUiAction::ModeChanged);
        }
        if ui
            .selectable_label(state.mode == AnalyticsMode::ZonalAoi, "AOI Zonal Stats")
            .on_hover_text("Compute multi-polygon zonal statistics & temporal series")
            .clicked()
            && state.mode != AnalyticsMode::ZonalAoi
        {
            state.mode = AnalyticsMode::ZonalAoi;
            actions.push(AnalyticsUiAction::ModeChanged);
        }

        ui.separator();
        let selected_layer_entry = state
            .selected_layer
            .and_then(|id| inputs.layers.iter().find(|l| l.id == id));
        let selected_layer_name =
            selected_layer_entry.map_or("No raster layer", |l| l.name.as_str());
        let supports_slope = selected_layer_entry.is_some_and(|l| l.supports_slope_metric);
        egui::ComboBox::from_id_salt("analytics_layer_combo")
            .selected_text(selected_layer_name)
            .width(170.0)
            .show_ui(ui, |ui| {
                for l in inputs.layers.iter().rev() {
                    ui.selectable_value(&mut state.selected_layer, Some(l.id), &l.name);
                }
            });

        if supports_slope {
            egui::ComboBox::from_id_salt("analytics_metric_combo")
                .selected_text(state.metric.label())
                .width(120.0)
                .show_ui(ui, |ui| {
                    ui.selectable_value(
                        &mut state.metric,
                        AnalyticsMetric::Default,
                        AnalyticsMetric::Default.label(),
                    )
                    .on_hover_text("Native band / elevation values");
                    ui.selectable_value(
                        &mut state.metric,
                        AnalyticsMetric::SlopeDeg,
                        AnalyticsMetric::SlopeDeg.label(),
                    )
                    .on_hover_text("Horn 3×3 terrain slope in degrees (normalised to metres)");
                });
        }

        if state.mode == AnalyticsMode::ZonalAoi {
            let selected_aoi_label = state
                .selected_vector_id
                .and_then(|id| inputs.aois.iter().find(|a| a.vector_layer_id == id))
                .map_or_else(
                    || "No polygon AOI".to_owned(),
                    |a| format!("{} ({})", a.name, a.polygon_count),
                );
            egui::ComboBox::from_id_salt("analytics_aoi_combo")
                .selected_text(selected_aoi_label)
                .width(160.0)
                .show_ui(ui, |ui| {
                    for aoi in inputs.aois {
                        let lbl = format!("{} ({} poly)", aoi.name, aoi.polygon_count);
                        ui.selectable_value(
                            &mut state.selected_vector_id,
                            Some(aoi.vector_layer_id),
                            lbl,
                        );
                    }
                });

            if ui
                .button("Draw Polygon AOI")
                .on_hover_text("Draw a polygon on the globe using the Measure Area tool")
                .clicked()
            {
                actions.push(AnalyticsUiAction::DrawPolygonAoi);
            }

            egui::ComboBox::from_id_salt("analytics_weight_combo")
                .selected_text(state.weighting.label())
                .width(96.0)
                .show_ui(ui, |ui| {
                    ui.selectable_value(
                        &mut state.weighting,
                        WeightMode::Unweighted,
                        WeightMode::Unweighted.label(),
                    )
                    .on_hover_text("Equal pixel weights (projected / UTM rasters)");
                    ui.selectable_value(
                        &mut state.weighting,
                        WeightMode::CosLat,
                        WeightMode::CosLat.label(),
                    )
                    .on_hover_text("Latitude cosine area weights (geographic EPSG:4326 rasters)");
                });
        }

        if inputs.running {
            if ui.button("Cancel").clicked() {
                actions.push(AnalyticsUiAction::Cancel);
            }
        } else {
            match state.mode {
                AnalyticsMode::ZonalAoi => {
                    let can_run =
                        state.selected_layer.is_some() && state.selected_vector_id.is_some();
                    if ui
                        .add_enabled(can_run, egui::Button::new("Run Zonal Stats"))
                        .clicked()
                        && let (Some(layer_id), Some(vector_layer_id)) =
                            (state.selected_layer, state.selected_vector_id)
                    {
                        actions.push(AnalyticsUiAction::RunZonal {
                            layer_id,
                            vector_layer_id,
                            weighting: state.weighting,
                            metric: state.metric,
                        });
                    }
                }
                AnalyticsMode::PixelSeries => {
                    let can_rerun = state.selected_layer.is_some() && inputs.picked_point.is_some();
                    if ui
                        .add_enabled(can_rerun, egui::Button::new("Re-run Pixel"))
                        .on_hover_text("Click anywhere on the globe to sample a new pixel")
                        .clicked()
                        && let Some(layer_id) = state.selected_layer
                    {
                        actions.push(AnalyticsUiAction::RunPixel {
                            layer_id,
                            metric: state.metric,
                        });
                    }
                }
            }
        }

        if ui
            .add_enabled(inputs.result.is_some(), egui::Button::new("Export CSV…"))
            .on_hover_text("Export current time-series or zonal statistics as RFC 4180 CSV")
            .clicked()
        {
            actions.push(AnalyticsUiAction::ExportCsv);
        }

        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui
                .small_button("×")
                .on_hover_text("Close Analytics panel")
                .clicked()
            {
                actions.push(AnalyticsUiAction::Close);
            }
        });
    });
}

fn show_empty_hint(
    ui: &mut egui::Ui,
    mode: AnalyticsMode,
    picked_point: Option<(f64, f64)>,
    has_layers: bool,
    has_aois: bool,
) {
    ui.add_space(6.0);
    if !has_layers {
        ui.weak("Load a GeoTIFF, Band Math layer, or Timeline to run quantitative analytics.");
        return;
    }
    match mode {
        AnalyticsMode::PixelSeries => {
            if let Some((lat, lon)) = picked_point {
                ui.weak(format!(
                    "Picked {} — click another location on the globe or press Re-run Pixel.",
                    format::format_lat_lon(lat, lon)
                ));
            } else {
                ui.weak(
                    "Click anywhere on the 3D globe to extract a zoom-invariant 1D pixel time-series.",
                );
            }
        }
        AnalyticsMode::ZonalAoi => {
            if has_aois {
                ui.weak(
                    "Select a raster/timeline layer and a polygon AOI layer above, then click Run Zonal Stats.",
                );
            } else {
                ui.weak(
                    "Load a GeoJSON polygon file or click Draw Polygon AOI to run multi-polygon zonal statistics.",
                );
            }
        }
    }
}

fn show_result_body(
    ui: &mut egui::Ui,
    result: &AnalyticsResult,
    selected_polygon: Option<usize>,
    hovered_polygon: Option<usize>,
    actions: &mut Vec<AnalyticsUiAction>,
) {
    let avail = ui.available_size();
    let chart_h = (avail.y - 26.0).clamp(110.0, 380.0);

    match result {
        AnalyticsResult::Pixel(px) => {
            ui.horizontal(|ui| {
                ui.small(format!(
                    "{} · {} · {} · {} epochs",
                    px.layer_name,
                    px.formula_or_band,
                    format::format_lat_lon(px.lat_deg, px.lon_deg),
                    px.points.len()
                ));
            });
            ui.columns(2, |cols| {
                let cw = cols[0].available_width().max(120.0);
                charts::paint_pixel_time_series_chart(&mut cols[0], px, cw, chart_h);

                egui::ScrollArea::vertical()
                    .id_salt("analytics_pixel_table")
                    .max_height(chart_h + 12.0)
                    .show(&mut cols[1], |ui| {
                        egui::Grid::new("pixel_table_grid")
                            .striped(true)
                            .spacing([10.0, 2.0])
                            .show(ui, |ui| {
                                ui.strong("Date");
                                ui.strong("Status");
                                ui.strong("Value");
                                ui.strong("SCL");
                                ui.end_row();
                                for pt in &px.points {
                                    ui.monospace(&pt.date_label);
                                    let status_col = status_color(pt.status);
                                    ui.colored_label(status_col, pt.status.label());
                                    if let Some(v) = pt.value {
                                        ui.monospace(format!("{v:.4}"));
                                    } else {
                                        ui.weak("—");
                                    }
                                    if let Some(lbl) = &pt.scl_label {
                                        ui.small(lbl);
                                    } else if let Some(err) = &pt.error {
                                        ui.colored_label(ERROR_TEXT_COLOR, err);
                                    } else {
                                        ui.weak("—");
                                    }
                                    ui.end_row();
                                }
                            });
                    });
            });
        }
        AnalyticsResult::Zonal(zonal) => {
            let approx_note = if zonal.rows.iter().any(|r| r.stats.quantiles_approx) {
                " · approx quantiles"
            } else {
                ""
            };
            ui.horizontal(|ui| {
                ui.small(format!(
                    "{} · {} · {} ({} polygons, {} epochs, {}{})",
                    zonal.layer_name,
                    zonal.formula_or_band,
                    zonal.aoi_name,
                    zonal.polygons.len(),
                    zonal.epochs.len(),
                    zonal.weighting.label(),
                    approx_note
                ));
            });

            let mut next_hover: Option<usize> = None;
            ui.columns(2, |cols| {
                let cw = cols[0].available_width().max(120.0);
                let interaction = charts::paint_zonal_chart(
                    &mut cols[0],
                    zonal,
                    selected_polygon,
                    hovered_polygon,
                    cw,
                    chart_h,
                );
                if interaction.hovered_polygon.is_some() {
                    next_hover = interaction.hovered_polygon;
                }
                if let Some(clicked) = interaction.clicked_polygon {
                    let toggled = if selected_polygon == Some(clicked) {
                        None
                    } else {
                        Some(clicked)
                    };
                    actions.push(AnalyticsUiAction::SelectPolygon(toggled));
                }

                egui::ScrollArea::vertical()
                    .id_salt("analytics_zonal_table")
                    .max_height(chart_h + 12.0)
                    .show(&mut cols[1], |ui| {
                        egui::Grid::new("zonal_table_grid")
                            .striped(true)
                            .spacing([8.0, 2.0])
                            .show(ui, |ui| {
                                ui.strong("Polygon");
                                if zonal.epochs.len() > 1 {
                                    ui.strong("Date");
                                }
                                ui.strong("Mean");
                                ui.strong("Med");
                                ui.strong("Std");
                                ui.strong("Valid/Mask");
                                ui.strong("Area");
                                ui.end_row();

                                for row in &zonal.rows {
                                    let is_sel = selected_polygon == Some(row.polygon_index);
                                    let resp = ui
                                        .horizontal(|ui| {
                                            let (swatch_rect, _) = ui.allocate_exact_size(
                                                egui::vec2(8.0, 8.0),
                                                egui::Sense::hover(),
                                            );
                                            ui.painter().rect_filled(
                                                swatch_rect,
                                                2.0,
                                                charts::series_color(row.polygon_index),
                                            );
                                            ui.selectable_label(is_sel, &row.polygon_name)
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
                                        actions.push(AnalyticsUiAction::SelectPolygon(toggled));
                                    }
                                    if zonal.epochs.len() > 1 {
                                        ui.monospace(&row.date_label);
                                    }
                                    if row.status == EpochRowStatus::Ok {
                                        ui.monospace(charts::fmt_opt_4(row.stats.mean));
                                        ui.monospace(charts::fmt_opt_4(row.stats.median));
                                        ui.monospace(charts::fmt_opt_4(row.stats.std_dev));
                                    } else {
                                        let lbl = ui.colored_label(
                                            status_color(row.status),
                                            row.status.label(),
                                        );
                                        if let Some(err) = &row.error {
                                            lbl.on_hover_text(err);
                                        }
                                        ui.weak("—");
                                        ui.weak("—");
                                    }
                                    ui.monospace(format!(
                                        "{}/{}",
                                        row.stats.valid_px, row.stats.scl_masked_px
                                    ));
                                    ui.small(format::format_area_m2(row.stats.area_m2));
                                    ui.end_row();
                                }
                            });
                    });
            });

            if next_hover != hovered_polygon {
                actions.push(AnalyticsUiAction::HoverPolygon(next_hover));
            }
        }
    }
}

fn status_color(status: EpochRowStatus) -> egui::Color32 {
    match status {
        EpochRowStatus::Ok => BADGE_RECIPE_COLOR,
        EpochRowStatus::SclMasked => WARN_TEXT_COLOR,
        EpochRowStatus::Nodata => egui::Color32::from_gray(160),
        EpochRowStatus::Failed => ERROR_TEXT_COLOR,
    }
}
