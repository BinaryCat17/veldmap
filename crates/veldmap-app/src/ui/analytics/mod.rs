//! Presentation-only reusable vertical-stack Analytics views (1D pixel
//! time-series, multi-polygon AOI zonal statistics, linked chart↔globe
//! hover/selection, live progress/cancel UX, and RFC 4180 CSV export) hosted
//! inside the collapsible Right Context Drawer (`ui/context_drawer/`).
//!
//! Strictly honors the `ui/` isolation boundary (zero `veldmap-net`,
//! `veldmap-raster`, `veldmap-storage`, `SceneState`, or worker imports).

pub(in crate::ui) mod charts;

use eframe::egui;

use crate::analytics::{
    AnalyticsMetric, AnalyticsMode, AnalyticsProgress, AnalyticsResult, EpochRowStatus, WeightMode,
    ZonalSeriesResult,
};
use crate::format;
use crate::layers::{LayerId, LayerListEntry};
use crate::vectors::{PolygonAoiOption, VectorLayerId};

use super::{BADGE_RECIPE_COLOR, ERROR_TEXT_COLOR, WARN_TEXT_COLOR};

/// Transient presentation state for Analytics controls inside the Right Context
/// Drawer.
#[derive(Clone, Debug, Default)]
pub(crate) struct AnalyticsPanelState {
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
    pub(crate) fn reconcile(&mut self, layers: &[LayerListEntry], aois: &[PolygonAoiOption]) {
        self.reconcile_layers(layers);
        if self
            .selected_vector_id
            .is_none_or(|id| !aois.iter().any(|a| a.id == id))
        {
            self.selected_vector_id = aois.last().map(|a| a.id);
        }
    }
}

/// Typed user actions emitted by Analytics controls inside the Right Context
/// Drawer and applied by `VeldmapApp`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum AnalyticsUiAction {
    ModeChanged,
    RunZonal {
        layer_id: LayerId,
        vector_layer_id: VectorLayerId,
        weighting: WeightMode,
        metric: AnalyticsMetric,
    },
    /// 2-layer native-grid Forestry stand zonal join (Pass 1 `DemMosaic`
    /// `EPSG:4326` `CosLat` `SlopeDeg` + Pass 2 optical `dNBR` / index
    /// `Unweighted`).
    RunForestryJoin {
        optical_layer_id: LayerId,
        dem_layer_id: Option<LayerId>,
        include_dem_slope: bool,
        vector_layer_id: VectorLayerId,
        optical_weighting: WeightMode,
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

/// Compact vertical control strip for selecting layer, AOI, metric, weighting,
/// and running/cancelling an analytical scan inside a `320–400 pt` Right
/// Context Drawer.
#[expect(
    clippy::too_many_arguments,
    reason = "compact vertical control strip bundles read-only layer/AOI slices, run state, and action sink"
)]
pub(in crate::ui) fn show_analytics_controls(
    ui: &mut egui::Ui,
    layers: &[LayerListEntry],
    aois: &[PolygonAoiOption],
    running: bool,
    picked_point: Option<(f64, f64)>,
    has_result: bool,
    show_mode_tabs: bool,
    state: &mut AnalyticsPanelState,
    actions: &mut Vec<AnalyticsUiAction>,
) {
    if show_mode_tabs {
        ui.horizontal(|ui| {
            if ui
                .selectable_label(state.mode == AnalyticsMode::ZonalAoi, "AOI Zonal")
                .on_hover_text("Multi-polygon zonal statistics & seasonal curves")
                .clicked()
                && state.mode != AnalyticsMode::ZonalAoi
            {
                state.mode = AnalyticsMode::ZonalAoi;
                actions.push(AnalyticsUiAction::ModeChanged);
            }
            if ui
                .selectable_label(state.mode == AnalyticsMode::PixelSeries, "1D Pixel")
                .on_hover_text(
                    "Click the globe to open Inspect Point, then click Plot 1D Time-Series",
                )
                .clicked()
                && state.mode != AnalyticsMode::PixelSeries
            {
                state.mode = AnalyticsMode::PixelSeries;
                actions.push(AnalyticsUiAction::ModeChanged);
            }
        });
    }

    let selected_layer_entry = state
        .selected_layer
        .and_then(|id| layers.iter().find(|l| l.id == id));
    let selected_layer_name = selected_layer_entry.map_or("No raster layer", |l| l.name.as_str());
    let supports_slope = selected_layer_entry.is_some_and(|l| l.supports_slope_metric);

    ui.horizontal(|ui| {
        ui.label(egui::RichText::new("Layer:").small());
        egui::ComboBox::from_id_salt("drawer_analytics_layer_combo")
            .selected_text(selected_layer_name)
            .width((ui.available_width() - 8.0).clamp(120.0, 260.0))
            .show_ui(ui, |ui| {
                for l in layers.iter().rev() {
                    ui.selectable_value(&mut state.selected_layer, Some(l.id), &l.name);
                }
            });
    });

    if state.mode == AnalyticsMode::ZonalAoi {
        let selected_aoi_label = state
            .selected_vector_id
            .and_then(|id| aois.iter().find(|a| a.id == id))
            .map_or_else(
                || "No polygon AOI".to_owned(),
                |a| format!("{} ({})", a.name, a.polygon_count),
            );
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("AOI:").small());
            egui::ComboBox::from_id_salt("drawer_analytics_aoi_combo")
                .selected_text(selected_aoi_label)
                .width((ui.available_width() - 8.0).clamp(120.0, 260.0))
                .show_ui(ui, |ui| {
                    for aoi in aois {
                        let lbl = format!("{} ({} poly)", aoi.name, aoi.polygon_count);
                        ui.selectable_value(&mut state.selected_vector_id, Some(aoi.id), lbl);
                    }
                });
        });
    }

    ui.horizontal_wrapped(|ui| {
        if supports_slope {
            egui::ComboBox::from_id_salt("drawer_analytics_metric_combo")
                .selected_text(state.metric.label())
                .width(120.0)
                .show_ui(ui, |ui| {
                    ui.selectable_value(
                        &mut state.metric,
                        AnalyticsMetric::Default,
                        AnalyticsMetric::Default.label(),
                    );
                    ui.selectable_value(
                        &mut state.metric,
                        AnalyticsMetric::SlopeDeg,
                        AnalyticsMetric::SlopeDeg.label(),
                    );
                });
        }
        if state.mode == AnalyticsMode::ZonalAoi {
            egui::ComboBox::from_id_salt("drawer_analytics_weight_combo")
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
            if ui
                .small_button("Draw AOI")
                .on_hover_text("Draw a polygon on the globe using the Measure Area tool")
                .clicked()
            {
                actions.push(AnalyticsUiAction::DrawPolygonAoi);
            }
        }
    });

    ui.horizontal_wrapped(|ui| {
        if running {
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
                    let can_rerun = state.selected_layer.is_some() && picked_point.is_some();
                    if ui
                        .add_enabled(can_rerun, egui::Button::new("Re-run Pixel"))
                        .on_hover_text("Re-run 1D pixel time-series at the currently picked point")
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
            .add_enabled(has_result, egui::Button::new("Export CSV…"))
            .on_hover_text("Export current time-series or zonal statistics as RFC 4180 CSV")
            .clicked()
        {
            actions.push(AnalyticsUiAction::ExportCsv);
        }
    });
}

/// Render live off-thread progress bar and error banner inside the Right
/// Context Drawer.
pub(in crate::ui) fn show_analytics_progress_and_error(
    ui: &mut egui::Ui,
    running: bool,
    progress: Option<&AnalyticsProgress>,
    last_error: Option<&str>,
) {
    if running {
        if let Some(prog) = progress {
            ui.add(
                egui::ProgressBar::new(prog.fraction())
                    .desired_width(ui.available_width().max(160.0))
                    .show_percentage(),
            );
            ui.weak(
                egui::RichText::new(format!(
                    "Epoch {}/{} · {} (chunks {}/{})",
                    (prog.completed_epochs + 1).min(prog.total_epochs.max(1)),
                    prog.total_epochs.max(1),
                    prog.current_label,
                    prog.completed_chunks,
                    prog.total_chunks
                ))
                .small(),
            );
        } else {
            ui.weak("Running analytical scan…");
        }
    }
    if let Some(err) = last_error {
        ui.colored_label(ERROR_TEXT_COLOR, egui::RichText::new(err).small());
    }
}

/// Updated empty-state hint reflecting `6B-1a-1`'s unified non-hijacking
/// Click-to-Inspect routing (`Inspect Point` → `"Plot 1D Time-Series"`).
pub(in crate::ui) fn show_analytics_empty_hint(
    ui: &mut egui::Ui,
    mode: AnalyticsMode,
    picked_point: Option<(f64, f64)>,
    has_layers: bool,
    has_aois: bool,
) {
    ui.add_space(4.0);
    if !has_layers {
        ui.weak(
            egui::RichText::new(
                "Load a GeoTIFF, Band Math recipe, Timeline, or Sentinel-2 Live Mosaic to run quantitative analytics.",
            )
            .small(),
        );
        return;
    }
    match mode {
        AnalyticsMode::PixelSeries => {
            if let Some((lat, lon)) = picked_point {
                ui.weak(
                    egui::RichText::new(format!(
                        "Picked {} — click Re-run Pixel, or click the globe and choose 'Plot 1D Time-Series' in Inspect Point.",
                        format::format_lat_lon(lat, lon)
                    ))
                    .small(),
                );
            } else {
                ui.weak(
                    egui::RichText::new(
                        "Click a location on the globe to open Inspect Point, then click 'Plot 1D Time-Series' on any scalar analytical layer.",
                    )
                    .small(),
                );
            }
        }
        AnalyticsMode::ZonalAoi => {
            if has_aois {
                ui.weak(
                    egui::RichText::new(
                        "Select a raster/mosaic layer and a polygon AOI above, then click Run Zonal Stats.",
                    )
                    .small(),
                );
            } else {
                ui.weak(
                    egui::RichText::new(
                        "Load a .gpkg / .shp / .geojson polygon layer or click Draw AOI to run multi-polygon zonal statistics.",
                    )
                    .small(),
                );
            }
        }
    }
}

/// Render an [`AnalyticsResult`] in a **vertical stack** (chart on top,
/// scrollable table below) sized cleanly for a `320–400 pt` Right Context
/// Drawer.
pub(in crate::ui) fn show_analytics_result_vertical(
    ui: &mut egui::Ui,
    result: &AnalyticsResult,
    selected_polygon: Option<usize>,
    hovered_polygon: Option<usize>,
    actions: &mut Vec<AnalyticsUiAction>,
) {
    let chart_w = ui.available_width().max(200.0);
    let chart_h = 170.0;

    match result {
        AnalyticsResult::Pixel(px) => {
            ui.label(
                egui::RichText::new(format!(
                    "{} · {} · {} epochs",
                    px.layer_name,
                    px.formula_or_band,
                    px.points.len()
                ))
                .small()
                .strong(),
            );
            ui.weak(
                egui::RichText::new(format::format_lat_lon(px.lat_deg, px.lon_deg))
                    .small()
                    .monospace(),
            );
            charts::paint_pixel_time_series_chart(ui, px, chart_w, chart_h);
            ui.add_space(6.0);
            egui::ScrollArea::vertical()
                .id_salt("drawer_pixel_table")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    egui::Grid::new("drawer_pixel_table_grid")
                        .striped(true)
                        .spacing([8.0, 2.0])
                        .show(ui, |ui| {
                            ui.strong("Date");
                            ui.strong("Status");
                            ui.strong("Value");
                            ui.strong("QA");
                            ui.end_row();
                            for pt in &px.points {
                                ui.monospace(&pt.date_label);
                                ui.colored_label(status_color(pt.status), pt.status.label());
                                if let Some(v) = pt.value {
                                    ui.monospace(format!("{v:.4}"));
                                } else {
                                    ui.weak("—");
                                }
                                if let Some(lbl) = &pt.qa_label {
                                    ui.small(lbl);
                                } else if let Some(err) = &pt.error {
                                    ui.colored_label(
                                        ERROR_TEXT_COLOR,
                                        egui::RichText::new(err).small(),
                                    );
                                } else {
                                    ui.weak("—");
                                }
                                ui.end_row();
                            }
                        });
                });
        }
        AnalyticsResult::Zonal(zonal) => {
            let approx_note = if zonal.rows.iter().any(|r| r.stats.quantiles_approx) {
                " · approx quantiles"
            } else {
                ""
            };
            ui.label(
                egui::RichText::new(format!(
                    "{} · {} ({} poly, {} epochs{})",
                    zonal.layer_name,
                    zonal.formula_or_band,
                    zonal.polygons.len(),
                    zonal.epochs.len(),
                    approx_note
                ))
                .small()
                .strong(),
            );

            let mut next_hover = paint_interactive_zonal_chart(
                ui,
                zonal,
                selected_polygon,
                hovered_polygon,
                chart_w,
                chart_h,
                actions,
            );

            ui.add_space(6.0);
            egui::ScrollArea::vertical()
                .id_salt("drawer_zonal_table")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    egui::Grid::new("drawer_zonal_table_grid")
                        .striped(true)
                        .spacing([6.0, 2.0])
                        .show(ui, |ui| {
                            ui.strong("Polygon");
                            if zonal.epochs.len() > 1 {
                                ui.strong("Date");
                            }
                            ui.strong("Mean");
                            ui.strong("Med");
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
                                } else {
                                    let lbl = ui.colored_label(
                                        status_color(row.status),
                                        row.status.label(),
                                    );
                                    if let Some(err) = &row.error {
                                        lbl.on_hover_text(err);
                                    }
                                    ui.weak("—");
                                }
                                ui.small(format::format_area_m2(row.stats.area_m2));
                                ui.end_row();
                            }
                        });
                });

            if next_hover != hovered_polygon {
                actions.push(AnalyticsUiAction::HoverPolygon(next_hover));
            }
        }
    }
}

/// Paint the zonal chart and translate click interactions into a toggled
/// [`AnalyticsUiAction::SelectPolygon`], returning the currently hovered
/// polygon index (if any).
pub(in crate::ui) fn paint_interactive_zonal_chart(
    ui: &mut egui::Ui,
    zonal: &ZonalSeriesResult,
    selected_polygon: Option<usize>,
    hovered_polygon: Option<usize>,
    chart_w: f32,
    chart_h: f32,
    actions: &mut Vec<AnalyticsUiAction>,
) -> Option<usize> {
    let interaction = charts::paint_zonal_chart(
        ui,
        zonal,
        selected_polygon,
        hovered_polygon,
        chart_w,
        chart_h,
    );
    if let Some(clicked) = interaction.clicked_polygon {
        let toggled = if selected_polygon == Some(clicked) {
            None
        } else {
            Some(clicked)
        };
        actions.push(AnalyticsUiAction::SelectPolygon(toggled));
    }
    interaction.hovered_polygon
}

pub(in crate::ui) fn status_color(status: EpochRowStatus) -> egui::Color32 {
    match status {
        EpochRowStatus::Ok => BADGE_RECIPE_COLOR,
        EpochRowStatus::QaMasked => WARN_TEXT_COLOR,
        EpochRowStatus::Nodata => egui::Color32::from_gray(160),
        EpochRowStatus::Failed => ERROR_TEXT_COLOR,
    }
}
