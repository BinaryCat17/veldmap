//! Unified `Analytics` tab inside the Right Floating Inspector card:
//! - Segmented mode switch (`AOI Zonal` | `1D Pixel`)
//! - Vector AOI picker + Raster Layer picker (auto-preferring optical/index layers over DEM,
//!   with explicit Metric selector when a DEM is chosen)
//! - Labeled `Weighting:` (`Equal` / `Area (lat)`)
//! - Optional `+ Include Terrain Slope (°)` (`SecondaryZonalRequest::dem_slope` with
//!   1-click `+ Add COP-DEM 30 m` if missing, automatic `BurnSeverityClass` badges on dNBR,
//!   and optical + slope CRS provenance tooltip)
//! - Choropleth color-by strip (`Off | Mean | Δ vs Ref | Slope (°)` + colormap + `Alert Δ ≤` + `Ref:` epoch)
//! - Accented primary `Run Analysis` button, `Draw AOI`, `Export CSV…`
//! - `ScrollArea::both()` sortable results table + `1D Pixel` interactive chart & table.

use eframe::egui;

use crate::analytics::{
    AnalyticsMetric, AnalyticsMode, AnalyticsProgress, AnalyticsResult, AnalyticsViewConfig,
    BurnSeverityClass, ChoroplethMetric, EpochRowStatus, FieldAlertStatus, SecondaryZonalRequest,
    WeightMode, ZonalSeriesResult, ZonalSortColumn, build_zonal_summary_rows,
    find_slope_secondary_metric, sort_zonal_summary_rows,
};
use crate::colormap::ColormapId;
use crate::format;
use crate::layers::{LayerId, LayerListEntry, LayerSummary, LayerSummaryKind};
use crate::ui::theme;
use crate::ui::widgets::{
    elevated_card_frame, paint_color_swatch, primary_button, segmented_control,
};
use crate::ui::{
    BADGE_CLOUD_COLOR, BADGE_RECIPE_COLOR, ERROR_TEXT_COLOR, WARN_TEXT_COLOR, WorkspaceCommand,
};
use crate::vectors::{FeatureRef, PolygonAoiOption, VectorLayerId};

use super::charts::{self, fmt_opt_4, series_color};
use super::{InspectorAction, InspectorInputs, InspectorState};

/// Transient presentation state for Analytics controls inside Inspector.
#[derive(Clone, Debug, Default)]
pub(crate) struct AnalyticsPanelState {
    pub(crate) mode: AnalyticsMode,
    pub(crate) selected_layer: Option<LayerId>,
    pub(crate) selected_vector_id: Option<VectorLayerId>,
    pub(crate) weighting: WeightMode,
    pub(crate) metric: AnalyticsMetric,
}

fn is_dem_layer(layer_summaries: &[LayerSummary], entry: &LayerListEntry) -> bool {
    entry.is_terrain_drape
        || layer_summaries
            .iter()
            .find(|s| s.id == entry.id)
            .is_some_and(|s| matches!(s.kind, LayerSummaryKind::DemMosaic(_)))
}

impl AnalyticsPanelState {
    /// Ensure selected raster layer stays valid as layers load or are removed,
    /// auto-preferring optical/index layers over elevation-only DEMs when no
    /// layer is selected (or the previously selected layer was removed).
    pub(crate) fn reconcile_layers(
        &mut self,
        layer_summaries: &[LayerSummary],
        layers: &[LayerListEntry],
    ) {
        if self
            .selected_layer
            .is_none_or(|id| !layers.iter().any(|l| l.id == id))
        {
            self.selected_layer = layers
                .iter()
                .rev()
                .find(|l| !is_dem_layer(layer_summaries, l))
                .or_else(|| layers.last())
                .map(|l| l.id);
        }
        let supports_slope = self
            .selected_layer
            .and_then(|id| layers.iter().find(|l| l.id == id))
            .is_some_and(|l| l.supports_slope_metric);
        if !supports_slope {
            self.metric = AnalyticsMetric::Default;
        }
    }

    /// Ensure selected raster layer and AOI vector ID stay valid.
    pub(crate) fn reconcile(
        &mut self,
        layer_summaries: &[LayerSummary],
        layers: &[LayerListEntry],
        aois: &[PolygonAoiOption],
    ) {
        self.reconcile_layers(layer_summaries, layers);
        if self
            .selected_vector_id
            .is_none_or(|id| !aois.iter().any(|a| a.id == id))
        {
            self.selected_vector_id = aois.last().map(|a| a.id);
        }
    }
}

/// Typed user actions emitted by the Analytics tab inside Inspector.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum AnalyticsUiAction {
    ModeChanged,
    RunZonal {
        layer_id: LayerId,
        vector_layer_id: VectorLayerId,
        weighting: WeightMode,
        metric: AnalyticsMetric,
        secondary: Vec<SecondaryZonalRequest>,
    },
    RunPixel {
        layer_id: LayerId,
        metric: AnalyticsMetric,
    },
    Cancel,
    Workspace(WorkspaceCommand),
    ExportCsv,
    HoverPolygon(Option<usize>),
    SelectPolygon(Option<usize>),
}

fn find_loaded_dem_layer(layer_summaries: &[LayerSummary]) -> Option<(LayerId, String)> {
    layer_summaries
        .iter()
        .rev()
        .find(|l| matches!(l.kind, LayerSummaryKind::DemMosaic(_)))
        .map(|l| (l.id, l.name.clone()))
}

fn status_color(status: EpochRowStatus) -> egui::Color32 {
    match status {
        EpochRowStatus::Ok => BADGE_RECIPE_COLOR,
        EpochRowStatus::QaMasked => WARN_TEXT_COLOR,
        EpochRowStatus::Nodata => egui::Color32::from_gray(160),
        EpochRowStatus::Failed => ERROR_TEXT_COLOR,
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

fn weight_mode_short_label(mode: WeightMode) -> &'static str {
    match mode {
        WeightMode::Unweighted => "Equal",
        WeightMode::CosLat => "Area (lat)",
    }
}

fn show_progress_and_error(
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
            ui.label(
                egui::RichText::new(format!(
                    "Epoch {}/{} · {} (chunks {}/{})",
                    (prog.completed_epochs + 1).min(prog.total_epochs.max(1)),
                    prog.total_epochs.max(1),
                    prog.current_label,
                    prog.completed_chunks,
                    prog.total_chunks
                ))
                .small()
                .color(theme::TEXT_MUTED),
            );
        } else {
            ui.label(
                egui::RichText::new("Running analysis…")
                    .small()
                    .color(theme::TEXT_MUTED),
            );
        }
    }
    if let Some(err) = last_error {
        ui.colored_label(ERROR_TEXT_COLOR, egui::RichText::new(err).small());
    }
}

fn show_empty_hint(
    ui: &mut egui::Ui,
    mode: AnalyticsMode,
    picked_point: Option<(f64, f64)>,
    has_layers: bool,
    has_aois: bool,
) {
    ui.add_space(4.0);
    if !has_layers {
        ui.label(
            egui::RichText::new(
                "Add a GeoTIFF, Band Math layer, Timeline, or Live Sentinel-2 layer to run quantitative analysis.",
            )
            .small()
            .color(theme::TEXT_MUTED),
        );
        return;
    }
    match mode {
        AnalyticsMode::PixelSeries => {
            if let Some((lat, lon)) = picked_point {
                ui.label(
                    egui::RichText::new(format!(
                        "Picked {} — click Re-run Pixel, or click the globe and choose 'Plot 1D Time-Series →'.",
                        format::format_lat_lon(lat, lon)
                    ))
                    .small()
                    .color(theme::TEXT_MUTED),
                );
            } else {
                ui.label(
                    egui::RichText::new(
                        "Click anywhere on the globe to open Point Readout, then click 'Plot 1D Time-Series →' on any scalar layer.",
                    )
                    .small()
                    .color(theme::TEXT_MUTED),
                );
            }
        }
        AnalyticsMode::ZonalAoi => {
            if has_aois {
                ui.label(
                    egui::RichText::new(
                        "Pick a Raster layer and polygon AOI above, then click Run Analysis.",
                    )
                    .small()
                    .color(theme::TEXT_MUTED),
                );
            } else {
                ui.label(
                    egui::RichText::new(
                        "Open a .gpkg / .shp / .geojson polygon layer or click Draw AOI to compute multi-polygon zonal statistics.",
                    )
                    .small()
                    .color(theme::TEXT_MUTED),
                );
            }
        }
    }
}

fn show_choropleth_controls(
    ui: &mut egui::Ui,
    zonal: &ZonalSeriesResult,
    analytics_view: &mut AnalyticsViewConfig,
    actions: &mut Vec<InspectorAction>,
) {
    let has_multi_epoch = zonal.epochs.len() >= 2;
    let slope_sec = find_slope_secondary_metric(zonal);
    let has_slope = slope_sec.is_some_and(|s| {
        s.rows
            .iter()
            .any(|r| r.status == EpochRowStatus::Ok && r.stats.mean.is_some())
    });

    ui.horizontal_wrapped(|ui| {
        ui.label(egui::RichText::new("Color by:").small().strong());
        let prev_metric = analytics_view.choropleth_metric;
        let choices = [
            (ChoroplethMetric::Off, true, None),
            (ChoroplethMetric::Mean, true, Some(ColormapId::RdYlGn)),
            (
                ChoroplethMetric::DeltaVsRef,
                has_multi_epoch,
                Some(ColormapId::RdBu),
            ),
            (
                ChoroplethMetric::SlopeDeg,
                has_slope,
                Some(ColormapId::Inferno),
            ),
        ];
        for (metric, enabled, default_cmap) in choices {
            let active = analytics_view.choropleth_metric == metric;
            let resp = ui.add_enabled(
                enabled,
                egui::Button::selectable(active, egui::RichText::new(metric.label()).small()),
            );
            if enabled && resp.clicked() && !active {
                analytics_view.choropleth_metric = metric;
                if let Some(cmap) = default_cmap {
                    analytics_view.choropleth_colormap = cmap;
                }
            }
        }
        if analytics_view.choropleth_metric != ChoroplethMetric::Off {
            let prev_cmap = analytics_view.choropleth_colormap;
            egui::ComboBox::from_id_salt("inspector_choropleth_cmap")
                .selected_text(
                    egui::RichText::new(analytics_view.choropleth_colormap.label()).small(),
                )
                .width(86.0)
                .show_ui(ui, |ui| {
                    for id in [
                        ColormapId::RdYlGn,
                        ColormapId::RdBu,
                        ColormapId::Viridis,
                        ColormapId::BrBG,
                        ColormapId::Inferno,
                    ] {
                        ui.selectable_value(
                            &mut analytics_view.choropleth_colormap,
                            id,
                            id.label(),
                        );
                    }
                });
            if analytics_view.choropleth_colormap != prev_cmap {
                actions.push(InspectorAction::ChoroplethChanged);
            }
        }
        if analytics_view.choropleth_metric != prev_metric {
            actions.push(InspectorAction::ChoroplethChanged);
        }
    });

    if has_multi_epoch {
        ui.horizontal_wrapped(|ui| {
            ui.label(egui::RichText::new("Alert Δ ≤").small());
            ui.add(
                egui::DragValue::new(&mut analytics_view.alert_config.delta_threshold)
                    .speed(0.01)
                    .range(-1.0..=0.0)
                    .fixed_decimals(2),
            )
            .on_hover_text("Flag polygons whose Δ vs Ref drops at or below this threshold");

            let ref_max = zonal.epochs.len().saturating_sub(2);
            let ref_pos = analytics_view.ref_epoch_pos.unwrap_or(0).min(ref_max);
            let ref_label = zonal
                .epochs
                .get(ref_pos)
                .map_or("Ref", |e| e.date_label.as_str());
            ui.label(egui::RichText::new("Ref:").small());
            egui::ComboBox::from_id_salt("inspector_ref_epoch_combo")
                .selected_text(egui::RichText::new(ref_label).small())
                .width(88.0)
                .show_ui(ui, |ui| {
                    for (pos, ep) in zonal.epochs.iter().take(ref_max + 1).enumerate() {
                        if ui
                            .selectable_label(pos == ref_pos, &ep.date_label)
                            .clicked()
                            && analytics_view.ref_epoch_pos != Some(pos)
                        {
                            analytics_view.ref_epoch_pos = Some(pos);
                            actions.push(InspectorAction::ChoroplethChanged);
                        }
                    }
                });
        });
    }
}

fn sort_header_button<C: Copy + PartialEq>(
    ui: &mut egui::Ui,
    label: &str,
    col: C,
    default_asc: bool,
    current_col: &mut C,
    sort_asc: &mut bool,
) {
    let active = *current_col == col;
    let text = if active {
        if *sort_asc {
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
            *sort_asc = !*sort_asc;
        } else {
            *current_col = col;
            *sort_asc = default_asc;
        }
    }
}

fn show_zonal_results(
    ui: &mut egui::Ui,
    inputs: &InspectorInputs<'_>,
    zonal: &ZonalSeriesResult,
    analytics_view: &mut AnalyticsViewConfig,
    analytics_actions: &mut Vec<AnalyticsUiAction>,
    actions: &mut Vec<InspectorAction>,
) {
    let latest_label = zonal
        .epochs
        .last()
        .map_or("Current", |e| e.date_label.as_str());
    let slope_sec = find_slope_secondary_metric(zonal);
    let optical_crs = if zonal.crs.is_empty() {
        "native"
    } else {
        &zonal.crs
    };
    let provenance_tip = match slope_sec {
        Some(sec) if sec.error.is_none() => {
            let slope_crs = if sec.crs.is_empty() {
                "EPSG:4326"
            } else {
                &sec.crs
            };
            format!(
                "Primary: {optical_crs} ({})\nTerrain Slope: {slope_crs} ({})",
                zonal.weighting.label(),
                sec.weighting.label()
            )
        }
        _ => format!("Primary: {optical_crs} ({})", zonal.weighting.label()),
    };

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
    )
    .on_hover_text(&provenance_tip);

    if let Some(sec) = slope_sec
        && let Some(err) = &sec.error
    {
        elevated_card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.colored_label(
                    WARN_TEXT_COLOR,
                    egui::RichText::new(format!("Terrain Slope unavailable: {err}")).small(),
                );
                if sec.layer_id.is_none() && ui.small_button("+ Add COP-DEM 30 m").clicked() {
                    actions.push(InspectorAction::Workspace(
                        WorkspaceCommand::AttachCopDemGlo30,
                    ));
                }
            });
        });
    }

    let chart_w = ui.available_width().max(200.0);
    let chart_h = 156.0;
    let interaction = charts::paint_zonal_chart(
        ui,
        zonal,
        inputs.selected_polygon,
        inputs.hovered_polygon,
        chart_w,
        chart_h,
    );
    if let Some(clicked) = interaction.clicked_polygon {
        let toggled = if inputs.selected_polygon == Some(clicked) {
            None
        } else {
            Some(clicked)
        };
        analytics_actions.push(AnalyticsUiAction::SelectPolygon(toggled));
    }
    let mut next_hover = interaction.hovered_polygon;

    let mut rows = build_zonal_summary_rows(
        zonal,
        analytics_view.ref_epoch_pos,
        analytics_view.alert_config,
    );
    sort_zonal_summary_rows(
        &mut rows,
        analytics_view.zonal_sort_col,
        analytics_view.zonal_sort_asc,
    );

    let show_delta = zonal.epochs.len() >= 2;
    let show_slope = slope_sec.is_some();
    let show_severity = rows.iter().any(|r| r.severity.is_some());

    ui.add_space(6.0);
    egui::ScrollArea::both()
        .id_salt("inspector_zonal_results_scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            egui::Grid::new("inspector_zonal_results_grid")
                .striped(true)
                .spacing([8.0, 3.0])
                .show(ui, |ui| {
                    let sort_col = &mut analytics_view.zonal_sort_col;
                    let sort_asc = &mut analytics_view.zonal_sort_asc;
                    sort_header_button(ui, "Name", ZonalSortColumn::Name, true, sort_col, sort_asc);
                    sort_header_button(
                        ui,
                        "Area",
                        ZonalSortColumn::AreaHa,
                        false,
                        sort_col,
                        sort_asc,
                    );
                    sort_header_button(
                        ui,
                        "Mean",
                        ZonalSortColumn::Mean,
                        false,
                        sort_col,
                        sort_asc,
                    );
                    if show_delta {
                        sort_header_button(
                            ui,
                            "Δ",
                            ZonalSortColumn::DeltaVsRef,
                            false,
                            sort_col,
                            sort_asc,
                        );
                    }
                    if show_slope {
                        sort_header_button(
                            ui,
                            "Slope °",
                            ZonalSortColumn::SlopeDeg,
                            false,
                            sort_col,
                            sort_asc,
                        );
                    }
                    sort_header_button(
                        ui,
                        "QA%",
                        ZonalSortColumn::QaPct,
                        false,
                        sort_col,
                        sort_asc,
                    );
                    if show_severity {
                        sort_header_button(
                            ui,
                            "Severity",
                            ZonalSortColumn::Severity,
                            false,
                            sort_col,
                            sort_asc,
                        );
                    } else if show_delta {
                        sort_header_button(
                            ui,
                            "Alert",
                            ZonalSortColumn::Alert,
                            false,
                            sort_col,
                            sort_asc,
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
                        let row_tip = match &row.scene_id {
                            Some(sid) => {
                                format!("Date: {}\nScenes: {sid}\n{provenance_tip}", row.date_label)
                            }
                            None => format!("Date: {}\n{provenance_tip}", row.date_label),
                        };
                        let name_resp = ui
                            .horizontal(|ui| {
                                paint_color_swatch(ui, 7.0, 1.5, series_color(row.polygon_index));
                                ui.selectable_label(is_sel, egui::RichText::new(&row.name).small())
                                    .on_hover_text(&row_tip)
                            })
                            .inner;
                        if name_resp.clicked() {
                            let toggled = if is_sel {
                                None
                            } else {
                                Some(row.polygon_index)
                            };
                            analytics_actions.push(AnalyticsUiAction::SelectPolygon(toggled));
                        }
                        if name_resp.hovered() {
                            next_hover = Some(row.polygon_index);
                        }

                        ui.monospace(egui::RichText::new(format!("{:.1} ha", row.area_ha)).small());
                        if let Some(m) = row.mean {
                            ui.monospace(egui::RichText::new(format!("{m:.3}")).small());
                        } else {
                            ui.colored_label(
                                status_color(row.status),
                                egui::RichText::new(fmt_opt_4(None)).small(),
                            );
                        }

                        if show_delta {
                            if let Some(d) = row.delta_vs_ref {
                                let col = if d <= analytics_view.alert_config.delta_threshold {
                                    ERROR_TEXT_COLOR
                                } else if d > 0.01 {
                                    BADGE_RECIPE_COLOR
                                } else {
                                    theme::TEXT_PRIMARY
                                };
                                ui.colored_label(
                                    col,
                                    egui::RichText::new(format!("{d:+.3}")).monospace().small(),
                                );
                            } else {
                                ui.weak(egui::RichText::new("—").small());
                            }
                        }

                        if show_slope {
                            if let Some(slope) = row.slope_mean_deg {
                                ui.monospace(egui::RichText::new(format!("{slope:.1}°")).small());
                            } else if let Some(st) = row.slope_status {
                                ui.colored_label(
                                    status_color(st),
                                    egui::RichText::new("—").small(),
                                );
                            } else {
                                ui.weak(egui::RichText::new("—").small());
                            }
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
                        } else if show_delta {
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
                        }
                        ui.end_row();
                    }
                });
        });

    if next_hover != inputs.hovered_polygon {
        analytics_actions.push(AnalyticsUiAction::HoverPolygon(next_hover));
    }
}

fn show_pixel_results(ui: &mut egui::Ui, px: &crate::analytics::PixelSeriesResult) {
    let chart_w = ui.available_width().max(200.0);
    let chart_h = 165.0;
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
    ui.label(
        egui::RichText::new(format::format_lat_lon(px.lat_deg, px.lon_deg))
            .small()
            .monospace()
            .color(theme::TEXT_MUTED),
    );
    charts::paint_pixel_time_series_chart(ui, px, chart_w, chart_h);
    ui.add_space(6.0);
    egui::ScrollArea::both()
        .id_salt("inspector_pixel_table_scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            egui::Grid::new("inspector_pixel_table_grid")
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
                            ui.colored_label(ERROR_TEXT_COLOR, egui::RichText::new(err).small());
                        } else {
                            ui.weak("—");
                        }
                        ui.end_row();
                    }
                });
        });
}

pub(super) fn show_analytics_tab(
    ui: &mut egui::Ui,
    inputs: &InspectorInputs<'_>,
    analytics_view: &mut AnalyticsViewConfig,
    state: &mut InspectorState,
    actions: &mut Vec<InspectorAction>,
) {
    let mut analytics_actions = Vec::new();

    // 1. Segmented mode switch: AOI Zonal | 1D Pixel.
    if let Some(next_mode) = segmented_control(
        ui,
        state.analytics.mode,
        &[
            (AnalyticsMode::ZonalAoi, "AOI Zonal"),
            (AnalyticsMode::PixelSeries, "1D Pixel"),
        ],
    ) {
        state.analytics.mode = next_mode;
        analytics_actions.push(AnalyticsUiAction::ModeChanged);
    }
    ui.add_space(4.0);

    // 2. Layer + AOI selectors.
    let selected_layer_entry = state
        .analytics
        .selected_layer
        .and_then(|id| inputs.layers.iter().find(|l| l.id == id));
    let selected_layer_name = selected_layer_entry.map_or("No raster layer", |l| l.name.as_str());
    let selected_is_dem =
        selected_layer_entry.is_some_and(|e| is_dem_layer(inputs.layer_summaries, e));
    let supports_slope_metric = selected_layer_entry.is_some_and(|l| l.supports_slope_metric);
    let combo_w = (ui.available_width() - 68.0).clamp(120.0, 320.0);

    egui::Grid::new("inspector_analytics_pickers")
        .num_columns(2)
        .spacing([8.0, 4.0])
        .show(ui, |ui| {
            ui.label(egui::RichText::new("Raster:").small());
            egui::ComboBox::from_id_salt("inspector_analytics_layer_combo")
                .selected_text(selected_layer_name)
                .width(combo_w)
                .show_ui(ui, |ui| {
                    for l in inputs.layers.iter().rev() {
                        ui.selectable_value(
                            &mut state.analytics.selected_layer,
                            Some(l.id),
                            &l.name,
                        );
                    }
                });
            ui.end_row();

            if state.analytics.mode == AnalyticsMode::ZonalAoi {
                ui.label(egui::RichText::new("AOI:").small());
                let selected_aoi_label = state
                    .analytics
                    .selected_vector_id
                    .and_then(|id| inputs.aois.iter().find(|a| a.id == id))
                    .map_or_else(
                        || "No polygon AOI".to_owned(),
                        |a| format!("{} ({})", a.name, a.polygon_count),
                    );
                egui::ComboBox::from_id_salt("inspector_analytics_aoi_combo")
                    .selected_text(selected_aoi_label)
                    .width(combo_w)
                    .show_ui(ui, |ui| {
                        for aoi in inputs.aois {
                            let lbl = format!("{} ({} poly)", aoi.name, aoi.polygon_count);
                            ui.selectable_value(
                                &mut state.analytics.selected_vector_id,
                                Some(aoi.id),
                                lbl,
                            );
                        }
                    });
                ui.end_row();
            }

            if supports_slope_metric {
                ui.label(egui::RichText::new("Metric:").small());
                egui::ComboBox::from_id_salt("inspector_analytics_metric_combo")
                    .selected_text(state.analytics.metric.label())
                    .width(combo_w)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(
                            &mut state.analytics.metric,
                            AnalyticsMetric::Default,
                            AnalyticsMetric::Default.label(),
                        );
                        ui.selectable_value(
                            &mut state.analytics.metric,
                            AnalyticsMetric::SlopeDeg,
                            AnalyticsMetric::SlopeDeg.label(),
                        );
                    });
                ui.end_row();
            }

            if state.analytics.mode == AnalyticsMode::ZonalAoi {
                ui.label(egui::RichText::new("Weighting:").small());
                egui::ComboBox::from_id_salt("inspector_analytics_weight_combo")
                    .selected_text(weight_mode_short_label(state.analytics.weighting))
                    .width(combo_w)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(
                            &mut state.analytics.weighting,
                            WeightMode::Unweighted,
                            "Equal (projected / UTM)",
                        )
                        .on_hover_text(
                            "Equal pixel weights for equal-area or UTM projected rasters",
                        );
                        ui.selectable_value(
                            &mut state.analytics.weighting,
                            WeightMode::CosLat,
                            "Area (lat) (EPSG:4326)",
                        )
                        .on_hover_text(
                            "Latitude cosine area weighting for geographic lon/lat rasters",
                        );
                    });
                ui.end_row();
            }
        });

    // 3. Optional `+ Include Terrain Slope (°)` secondary zonal pass (when primary is optical/index).
    let dem_layer = find_loaded_dem_layer(inputs.layer_summaries);
    if state.analytics.mode == AnalyticsMode::ZonalAoi && !selected_is_dem {
        ui.add_space(2.0);
        ui.horizontal_wrapped(|ui| {
            ui.checkbox(
                &mut state.include_dem_slope,
                egui::RichText::new("+ Include Terrain Slope (°)").small(),
            )
            .on_hover_text(
                "Join native-grid DEM Slope (°) alongside primary optical/index statistics",
            );
            if state.include_dem_slope {
                if let Some((_, ref dem_name)) = dem_layer {
                    ui.colored_label(BADGE_RECIPE_COLOR, egui::RichText::new(dem_name).small());
                } else {
                    if ui
                        .small_button("+ Add COP-DEM 30 m")
                        .on_hover_text(
                            "Attach Global Terrain (COP-DEM 30 m) for terrain slope join",
                        )
                        .clicked()
                    {
                        actions.push(InspectorAction::Workspace(
                            WorkspaceCommand::AttachCopDemGlo30,
                        ));
                    }
                }
            }
        });
    }

    // 4. Primary action bar (`Run Analysis` / `Re-run Pixel`, `Draw AOI`, `Export CSV…`)
    //    with uniform 24 pt height parity across primary and secondary buttons.
    ui.add_space(4.0);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().interact_size.y = 24.0;
        if inputs.running {
            if ui
                .add(egui::Button::new("Cancel").min_size(egui::vec2(0.0, 24.0)))
                .clicked()
            {
                analytics_actions.push(AnalyticsUiAction::Cancel);
            }
        } else {
            match state.analytics.mode {
                AnalyticsMode::ZonalAoi => {
                    let can_run = state.analytics.selected_layer.is_some()
                        && state.analytics.selected_vector_id.is_some();
                    let clicked = ui
                        .add_enabled_ui(can_run, |ui| primary_button(ui, "Run Analysis"))
                        .inner
                        .on_hover_text(
                            "Compute zonal statistics over all polygons in the selected AOI",
                        )
                        .clicked();
                    if clicked
                        && let (Some(layer_id), Some(vector_layer_id)) = (
                            state.analytics.selected_layer,
                            state.analytics.selected_vector_id,
                        )
                    {
                        let secondary = if state.include_dem_slope && !selected_is_dem {
                            vec![SecondaryZonalRequest::dem_slope(
                                dem_layer.as_ref().map(|(id, _)| *id),
                            )]
                        } else {
                            Vec::new()
                        };
                        analytics_actions.push(AnalyticsUiAction::RunZonal {
                            layer_id,
                            vector_layer_id,
                            weighting: state.analytics.weighting,
                            metric: state.analytics.metric,
                            secondary,
                        });
                    }
                }
                AnalyticsMode::PixelSeries => {
                    let can_rerun =
                        state.analytics.selected_layer.is_some() && inputs.picked_point.is_some();
                    let clicked = ui
                        .add_enabled_ui(can_rerun, |ui| primary_button(ui, "Re-run Pixel"))
                        .inner
                        .on_hover_text("Re-run 1D pixel time-series at the currently picked point")
                        .clicked();
                    if clicked && let Some(layer_id) = state.analytics.selected_layer {
                        analytics_actions.push(AnalyticsUiAction::RunPixel {
                            layer_id,
                            metric: state.analytics.metric,
                        });
                    }
                }
            }
        }

        if state.analytics.mode == AnalyticsMode::ZonalAoi
            && ui
                .add(
                    egui::Button::new(egui::RichText::new("Draw AOI").small())
                        .min_size(egui::vec2(0.0, 24.0)),
                )
                .on_hover_text("Create a new polygon layer and draw an AOI on the globe")
                .clicked()
        {
            analytics_actions.push(AnalyticsUiAction::Workspace(
                WorkspaceCommand::DrawPolygonAoi,
            ));
        }

        if ui
            .add_enabled(
                inputs.result.is_some(),
                egui::Button::new(egui::RichText::new("Export CSV…").small())
                    .min_size(egui::vec2(0.0, 24.0)),
            )
            .on_hover_text("Export current time-series or zonal statistics as CSV")
            .clicked()
        {
            analytics_actions.push(AnalyticsUiAction::ExportCsv);
        }
    });

    // 5. Choropleth controls (when zonal results are active).
    if state.analytics.mode == AnalyticsMode::ZonalAoi
        && let Some(AnalyticsResult::Zonal(zonal)) = inputs.result
    {
        ui.add_space(4.0);
        show_choropleth_controls(ui, zonal, analytics_view, actions);
    }

    ui.separator();
    show_progress_and_error(ui, inputs.running, inputs.progress, inputs.last_error);

    match (state.analytics.mode, inputs.result) {
        (AnalyticsMode::ZonalAoi, Some(AnalyticsResult::Zonal(zonal))) => {
            show_zonal_results(
                ui,
                inputs,
                zonal,
                analytics_view,
                &mut analytics_actions,
                actions,
            );
        }
        (AnalyticsMode::PixelSeries, Some(AnalyticsResult::Pixel(px))) => {
            show_pixel_results(ui, px);
        }
        _ => {
            show_empty_hint(
                ui,
                state.analytics.mode,
                inputs.picked_point,
                !inputs.layers.is_empty(),
                !inputs.aois.is_empty(),
            );
        }
    }

    for act in analytics_actions {
        actions.push(InspectorAction::Analytics(act));
    }
}
