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
    SeriesRangePreset, WeightMode, ZonalSeriesResult, ZonalSortColumn, ZonalSummaryRow,
    ZonalTemporalScope, aggregate_zonal_kpi, build_zonal_summary_rows, find_slope_secondary_metric,
    sort_zonal_summary_rows,
};
use crate::colormap::ColormapId;
use crate::format;
use crate::layers::{
    CatalogMosaicCompareMode, CatalogMosaicEdit, CatalogMosaicLens, LayerId, LayerListEntry,
    LayerSummary, LayerSummaryKind, LocalLensSpec, OverlayEdit,
};
use crate::ui::layers::LayerUiAction;
use crate::ui::theme;
use crate::ui::widgets::{
    elevated_card_frame, paint_color_swatch, primary_button, segmented_control, small_mono,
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
    /// AOI Zonal temporal scope for live catalog / multi-epoch layers
    /// (defaults to instant [`ZonalTemporalScope::CurrentDate`]).
    pub(crate) zonal_scope: ZonalTemporalScope,
    /// Multi-pass lookback preset for `Time Series` mode (`AOI Zonal` and
    /// `1D Pixel`, defaulting to `90d`).
    pub(crate) series_range: SeriesRangePreset,
    /// When `true` in `AnalyticsMode::PixelSeries`, the next globe click
    /// directly plots a 1D pixel time-series for `selected_layer` without
    /// detouring through the Point Readout popover.
    pub(crate) picking_pixel_point: bool,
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
        if self.selected_layer.is_none() {
            self.picking_pixel_point = false;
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
        temporal_scope: ZonalTemporalScope,
        series_range: SeriesRangePreset,
        secondary: Vec<SecondaryZonalRequest>,
    },
    RunPixel {
        layer_id: LayerId,
        metric: AnalyticsMetric,
        series_range: SeriesRangePreset,
    },
    SetPickPoint(bool),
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

/// Compact `9.0 pt` monospace text matching `RichText::small()` height for
/// dense numeric Inspector Zonal summary columns so `Min`, `Max`, and `Std`
/// fit unclipped at the default `348 pt` Inspector width.
fn table_mono(text: impl Into<String>) -> egui::RichText {
    egui::RichText::new(text).font(egui::FontId::monospace(9.0))
}

fn weight_mode_short_label(mode: WeightMode) -> &'static str {
    mode.label()
}

fn show_progress_and_error(
    ui: &mut egui::Ui,
    running: bool,
    progress: Option<&AnalyticsProgress>,
    last_error: Option<&str>,
) {
    if running {
        elevated_card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            if let Some(prog) = progress {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(
                        egui::RichText::new(prog.status_headline())
                            .small()
                            .strong()
                            .color(theme::TEXT_PRIMARY),
                    );
                });
                ui.add_space(2.0);
                ui.add(
                    egui::ProgressBar::new(prog.fraction())
                        .desired_width(ui.available_width().max(140.0))
                        .show_percentage(),
                );
                ui.label(
                    egui::RichText::new(prog.status_detail())
                        .small()
                        .color(theme::TEXT_MUTED),
                );
            } else {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(
                        egui::RichText::new("Running analysis…")
                            .small()
                            .strong()
                            .color(theme::TEXT_PRIMARY),
                    );
                });
            }
        });
    }
    if let Some(err) = last_error {
        ui.colored_label(ERROR_TEXT_COLOR, egui::RichText::new(err).small());
    }
}

/// Compact inline legend under time-series charts explaining valid passes,
/// amber `○` QA-masked / cloudy passes, and line gaps.
fn show_time_series_chart_legend(ui: &mut egui::Ui, valid_color: egui::Color32) {
    ui.add_space(2.0);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        let (dot_rect, _) = ui.allocate_exact_size(egui::vec2(8.0, 10.0), egui::Sense::hover());
        ui.painter()
            .circle_filled(dot_rect.center(), 3.0, valid_color);
        ui.label(
            egui::RichText::new("Valid pass")
                .small()
                .color(theme::TEXT_MUTED),
        );

        let (ring_rect, _) = ui.allocate_exact_size(egui::vec2(8.0, 10.0), egui::Sense::hover());
        ui.painter().circle_stroke(
            ring_rect.center(),
            3.0,
            egui::Stroke::new(1.4, WARN_TEXT_COLOR),
        );
        ui.label(
            egui::RichText::new("○ QA-masked / cloudy")
                .small()
                .color(theme::TEXT_MUTED),
        );

        ui.label(
            egui::RichText::new("· Gaps = no clear data")
                .small()
                .color(theme::TEXT_MUTED),
        );
    });
}

fn show_zonal_kpi_summary_card(
    ui: &mut egui::Ui,
    rows: &[ZonalSummaryRow],
    selected_polygon: Option<usize>,
    selected_feature: Option<FeatureRef>,
    result_vector_id: Option<VectorLayerId>,
) {
    if rows.is_empty() {
        return;
    }
    let focused_row = if rows.len() == 1 {
        rows.first()
    } else {
        rows.iter().find(|row| {
            selected_polygon == Some(row.polygon_index)
                || result_vector_id.is_some_and(|lid| {
                    selected_feature
                        == Some(FeatureRef {
                            layer_id: lid,
                            row_index: row.feature_row_index,
                        })
                })
        })
    };

    let (title, area_str, mean_str, valid_str, min_str, max_str, std_str) =
        if let Some(row) = focused_row {
            (
                if rows.len() > 1 {
                    Some(format!("Selected: {}", row.name))
                } else {
                    None
                },
                format::format_area_m2(row.area_m2),
                row.mean
                    .map_or_else(|| "—".to_owned(), |v| format!("{v:.3}")),
                row.qa_masked.format_valid_cell(),
                row.min
                    .map_or_else(|| "—".to_owned(), |v| format!("{v:.3}")),
                row.max
                    .map_or_else(|| "—".to_owned(), |v| format!("{v:.3}")),
                row.std_dev
                    .map_or_else(|| "—".to_owned(), |v| format!("{v:.3}")),
            )
        } else {
            let pooled = aggregate_zonal_kpi(rows);
            (
                Some(format!("AOI Summary ({} polygons)", rows.len())),
                format::format_area_m2(pooled.total_area_m2),
                pooled
                    .mean
                    .map_or_else(|| "—".to_owned(), |v| format!("{v:.3}")),
                pooled.format_valid_cell(),
                pooled
                    .min
                    .map_or_else(|| "—".to_owned(), |v| format!("{v:.3}")),
                pooled
                    .max
                    .map_or_else(|| "—".to_owned(), |v| format!("{v:.3}")),
                pooled
                    .std_dev
                    .map_or_else(|| "—".to_owned(), |v| format!("{v:.3}")),
            )
        };

    ui.add_space(4.0);
    elevated_card_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());
        if let Some(header) = title {
            ui.label(
                egui::RichText::new(header)
                    .small()
                    .strong()
                    .color(theme::TEXT_MUTED),
            );
            ui.add_space(2.0);
        }
        let col_w = ((ui.available_width() - 16.0) / 3.0).max(70.0);
        egui::Grid::new("inspector_zonal_kpi_grid")
            .num_columns(3)
            .min_col_width(col_w)
            .spacing([8.0, 4.0])
            .show(ui, |ui| {
                let kpi_cell = |ui: &mut egui::Ui, label: &str, val: &str| {
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 0.0;
                        ui.label(egui::RichText::new(label).small().color(theme::TEXT_MUTED));
                        ui.label(small_mono(val).strong().color(theme::TEXT_PRIMARY));
                    });
                };
                kpi_cell(ui, "Area", &area_str);
                kpi_cell(ui, "Mean", &mean_str);
                kpi_cell(ui, "Valid %", &valid_str);
                ui.end_row();
                kpi_cell(ui, "Min", &min_str);
                kpi_cell(ui, "Max", &max_str);
                kpi_cell(ui, "Std", &std_str);
                ui.end_row();
            });
    });
}

fn show_empty_hint(
    ui: &mut egui::Ui,
    mode: AnalyticsMode,
    picked_point: Option<(f64, f64)>,
    picking_pixel_point: bool,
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
            if picking_pixel_point {
                ui.colored_label(
                    BADGE_CLOUD_COLOR,
                    egui::RichText::new(
                        "Click anywhere on the globe to plot a 1D pixel time-series (Esc to cancel).",
                    )
                    .small(),
                );
            } else if let Some((lat, lon)) = picked_point {
                ui.label(
                    egui::RichText::new(format!(
                        "Picked {} — click Re-run Pixel, or click 'Pick Point on Map' to choose another location.",
                        format::format_lat_lon(lat, lon)
                    ))
                    .small()
                    .color(theme::TEXT_MUTED),
                );
            } else {
                ui.label(
                    egui::RichText::new(
                        "Click 'Pick Point on Map' above and click the globe to plot a 1D seasonal time-series.",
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
                .width(124.0)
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
                            analytics_view.ref_epoch_user_overridden = true;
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
) -> egui::Response {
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
    let resp = ui.add(
        egui::Button::selectable(active, egui::RichText::new(text).small().strong()).frame(false),
    );
    if resp.clicked() {
        if active {
            *sort_asc = !*sort_asc;
        } else {
            *current_col = col;
            *sort_asc = default_asc;
        }
    }
    resp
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

    let pass_count_label = if zonal.epochs.len() == 1 {
        "1 pass".to_owned()
    } else {
        format!("{} passes", zonal.epochs.len())
    };
    ui.label(
        egui::RichText::new(format!(
            "{} · {} · {} ({pass_count_label})",
            zonal.layer_name, zonal.formula_or_band, latest_label,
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

    let mut next_hover: Option<usize> = None;
    if zonal.epochs.len() > 1 || zonal.polygons.len() > 1 {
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
        next_hover = interaction.hovered_polygon;
        if zonal.epochs.len() >= 2 {
            show_time_series_chart_legend(ui, series_color(0));
        }
    }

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

    show_zonal_kpi_summary_card(
        ui,
        &rows,
        inputs.selected_polygon,
        inputs.selected_feature,
        inputs.result_vector_id,
    );

    let show_delta = zonal.epochs.len() >= 2;
    let show_slope = slope_sec.is_some();
    let show_severity = rows.iter().any(|r| r.severity.is_some());

    ui.add_space(6.0);
    let table_max_w = ui.available_width().max(200.0);
    let table_max_h = ui.available_height().max(120.0);
    egui::ScrollArea::both()
        .id_salt("inspector_zonal_results_scroll")
        .max_width(table_max_w)
        .max_height(table_max_h)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
            ui.spacing_mut().button_padding = egui::vec2(1.0, 1.0);
            ui.spacing_mut().item_spacing.x = 3.0;
            egui::Grid::new("inspector_zonal_results_grid")
                .striped(true)
                .min_col_width(0.0)
                .spacing([3.5, 3.0])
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
                    )
                    .on_hover_text("Geodesic area (WGS84)");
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
                        "Valid%",
                        ZonalSortColumn::QaPct,
                        false,
                        sort_col,
                        sort_asc,
                    )
                    .on_hover_text("Percentage of unmasked valid pixels in the AOI");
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
                    sort_header_button(ui, "Min", ZonalSortColumn::Min, true, sort_col, sort_asc);
                    sort_header_button(ui, "Max", ZonalSortColumn::Max, false, sort_col, sort_asc);
                    sort_header_button(
                        ui,
                        "Std",
                        ZonalSortColumn::StdDev,
                        false,
                        sort_col,
                        sort_asc,
                    )
                    .on_hover_text("Population standard deviation within the AOI");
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
                                ui.set_max_width(76.0);
                                ui.spacing_mut().item_spacing.x = 3.0;
                                paint_color_swatch(ui, 6.0, 1.5, series_color(row.polygon_index));
                                ui.add(
                                    egui::Button::selectable(
                                        is_sel,
                                        egui::RichText::new(&row.name).small(),
                                    )
                                    .truncate(),
                                )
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

                        ui.label(table_mono(format::format_area_m2(row.area_m2)));
                        if let Some(m) = row.mean {
                            ui.label(table_mono(format!("{m:.3}")));
                        } else {
                            ui.colored_label(status_color(row.status), table_mono(fmt_opt_4(None)));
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
                                ui.colored_label(col, table_mono(format!("{d:+.3}")));
                            } else {
                                ui.weak(table_mono("—"));
                            }
                        }

                        if show_slope {
                            if let Some(slope) = row.slope_mean_deg {
                                ui.label(table_mono(format!("{slope:.1}°")));
                            } else if let Some(st) = row.slope_status {
                                ui.colored_label(status_color(st), table_mono("—"));
                            } else {
                                ui.weak(table_mono("—"));
                            }
                        }

                        let valid_label = row.qa_masked.format_valid_cell();
                        let valid_resp = if row.qa_masked.valid_percent() == Some(0.0) {
                            ui.colored_label(WARN_TEXT_COLOR, table_mono(valid_label))
                        } else {
                            ui.label(table_mono(valid_label))
                        };
                        valid_resp.on_hover_text("Percentage of unmasked valid pixels in the AOI");

                        if show_severity {
                            if let Some(sev) = row.severity {
                                ui.colored_label(
                                    severity_color(sev),
                                    egui::RichText::new(sev.label()).small().strong(),
                                );
                            } else {
                                ui.weak(table_mono("—"));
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
                                FieldAlertStatus::NoData => {
                                    ui.colored_label(
                                        theme::TEXT_MUTED,
                                        egui::RichText::new("No Data").small(),
                                    );
                                }
                            }
                        }
                        for stat in [row.min, row.max, row.std_dev] {
                            if let Some(v) = stat {
                                ui.label(table_mono(format!("{v:.3}")));
                            } else {
                                ui.weak(table_mono("—"));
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
    let pass_label = if px.points.len() == 1 {
        "1 pass".to_owned()
    } else {
        format!("{} passes", px.points.len())
    };
    ui.label(
        egui::RichText::new(format!(
            "{} · {} · {pass_label}",
            px.layer_name, px.formula_or_band,
        ))
        .small()
        .strong(),
    );
    ui.label(small_mono(format::format_lat_lon(px.lat_deg, px.lon_deg)).color(theme::TEXT_MUTED));
    charts::paint_pixel_time_series_chart(ui, px, chart_w, chart_h);
    if px.points.len() >= 2 {
        show_time_series_chart_legend(ui, BADGE_CLOUD_COLOR);
    }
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
                            "Uniform (per pixel)",
                        )
                        .on_hover_text(
                            "Equal pixel weights for equal-area or UTM projected rasters",
                        );
                        ui.selectable_value(
                            &mut state.analytics.weighting,
                            WeightMode::CosLat,
                            "Area-weighted (EPSG:4326)",
                        )
                        .on_hover_text(
                            "Latitude cosine area weighting for geographic lon/lat rasters",
                        );
                    });
                ui.end_row();
            }
        });

    let selected_summary = state
        .analytics
        .selected_layer
        .and_then(|id| inputs.layer_summaries.iter().find(|s| s.id == id));
    let is_catalog_mosaic =
        selected_summary.is_some_and(|s| matches!(s.kind, LayerSummaryKind::CatalogMosaic(_)));
    let is_compare_diff = selected_summary.is_some_and(|s| {
        matches!(
            &s.kind,
            LayerSummaryKind::CatalogMosaic(cm)
                if cm.compare == CatalogMosaicCompareMode::ScalarDiff
        )
    });
    let is_zonal_compare_diff = state.analytics.mode == AnalyticsMode::ZonalAoi && is_compare_diff;
    let is_multi_epoch_timeline = selected_summary.is_some_and(|s| {
        matches!(
            &s.kind,
            LayerSummaryKind::Timeline(tl) if tl.filtered_indices.len() >= 2
        )
    });
    let is_temporal_layer = is_catalog_mosaic || is_multi_epoch_timeline;

    // 2b. Temporal Scope (`Current Date | Time Series`) + Range Preset (`30d | 90d | 6M | 1Y`).
    if state.analytics.mode == AnalyticsMode::ZonalAoi
        && is_temporal_layer
        && !is_zonal_compare_diff
    {
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("Scope:").small());
            if let Some(next_scope) = segmented_control(
                ui,
                state.analytics.zonal_scope,
                &[
                    (ZonalTemporalScope::CurrentDate, "Current Date"),
                    (ZonalTemporalScope::TimeSeries, "Time Series"),
                ],
            ) {
                state.analytics.zonal_scope = next_scope;
            }
        });
    }

    let show_range_presets = is_catalog_mosaic
        && !is_zonal_compare_diff
        && (state.analytics.mode == AnalyticsMode::PixelSeries
            || (state.analytics.mode == AnalyticsMode::ZonalAoi
                && state.analytics.zonal_scope == ZonalTemporalScope::TimeSeries));
    if show_range_presets {
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("Range:").small());
            let range_options = SeriesRangePreset::ALL.map(|p| (p, p.label()));
            if let Some(next_range) =
                segmented_control(ui, state.analytics.series_range, &range_options)
            {
                state.analytics.series_range = next_range;
            }
        });
    }

    // Plain-English scope summary right above `Run Analysis` / `Pick Point on Map`.
    let scope_summary: Option<String> = selected_summary.and_then(|s| match &s.kind {
        LayerSummaryKind::CatalogMosaic(cm) => {
            if is_zonal_compare_diff {
                let a = cm.epoch_a_date.as_deref().unwrap_or("Epoch A");
                Some(format!("Active Compare diff ({a} vs {})", cm.epoch_b_date))
            } else if state.analytics.mode == AnalyticsMode::ZonalAoi
                && state.analytics.zonal_scope == ZonalTemporalScope::CurrentDate
            {
                if let Some(win) = cm.winning_center_date {
                    Some(format!("Active composite (latest {})", win.format_iso()))
                } else {
                    Some(format!("Active composite ({})", cm.epoch_b_date))
                }
            } else {
                Some(state.analytics.series_range.summary_label().to_owned())
            }
        }
        LayerSummaryKind::Timeline(tl) if tl.filtered_indices.len() >= 2 => {
            if state.analytics.mode == AnalyticsMode::ZonalAoi
                && state.analytics.zonal_scope == ZonalTemporalScope::CurrentDate
            {
                let active_date = tl
                    .epochs
                    .get(tl.active_idx)
                    .map_or("active", |e| e.date_label.as_str());
                Some(format!("Active epoch ({active_date})"))
            } else {
                Some(format!("All {} timeline passes", tl.filtered_indices.len()))
            }
        }
        _ => None,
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

    // 3b. RGB lens guidance when in 1D Pixel mode (True Color / False Color / non-scalar).
    let selected_is_rgb_lens = selected_summary.is_some_and(|s| match &s.kind {
        LayerSummaryKind::CatalogMosaic(cm) => !cm.lens.is_analytical() || !cm.band_math.is_scalar,
        LayerSummaryKind::BandMath(bm) => !bm.is_scalar,
        LayerSummaryKind::SingleRaster(sr) => {
            sr.local_lens.active_recipe_id.is_none()
                && sr
                    .local_lens
                    .available_recipe_ids
                    .iter()
                    .any(|r| r.eq_ignore_ascii_case("ndvi"))
        }
        _ => false,
    });
    if state.analytics.mode == AnalyticsMode::PixelSeries
        && selected_is_rgb_lens
        && let Some(summary) = selected_summary
    {
        ui.add_space(4.0);
        elevated_card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.colored_label(
                    WARN_TEXT_COLOR,
                    egui::RichText::new("Switch layer to NDVI/NDWI/NBR to plot a 1D time-series.")
                        .small(),
                );
                match &summary.kind {
                    LayerSummaryKind::CatalogMosaic(_) => {
                        if ui
                            .small_button("Plot NDVI")
                            .on_hover_text("Switch this layer to NDVI and pick/plot a point")
                            .clicked()
                        {
                            actions.push(InspectorAction::Layer(Box::new(
                                LayerUiAction::edit_raster(
                                    summary.id,
                                    OverlayEdit::CatalogMosaic(CatalogMosaicEdit::SetLens(
                                        CatalogMosaicLens::analytical("ndvi"),
                                    )),
                                ),
                            )));
                            if inputs.picked_point.is_some() {
                                analytics_actions.push(AnalyticsUiAction::RunPixel {
                                    layer_id: summary.id,
                                    metric: state.analytics.metric,
                                    series_range: state.analytics.series_range,
                                });
                            } else {
                                analytics_actions.push(AnalyticsUiAction::SetPickPoint(true));
                            }
                        }
                    }
                    LayerSummaryKind::SingleRaster(sr) => {
                        if let Some(ndvi_id) = sr
                            .local_lens
                            .available_recipe_ids
                            .iter()
                            .find(|r| r.eq_ignore_ascii_case("ndvi"))
                            && ui
                                .small_button("Plot NDVI")
                                .on_hover_text("Switch this layer to NDVI and pick/plot a point")
                                .clicked()
                        {
                            let mut spec = LocalLensSpec::for_recipe(ndvi_id);
                            spec.role_overrides = sr.local_lens.role_overrides.clone();
                            actions.push(InspectorAction::Layer(Box::new(
                                LayerUiAction::SetLocalLens {
                                    id: summary.id,
                                    spec: Some(Box::new(spec)),
                                },
                            )));
                            if inputs.picked_point.is_some() {
                                analytics_actions.push(AnalyticsUiAction::RunPixel {
                                    layer_id: summary.id,
                                    metric: state.analytics.metric,
                                    series_range: state.analytics.series_range,
                                });
                            } else {
                                analytics_actions.push(AnalyticsUiAction::SetPickPoint(true));
                            }
                        }
                    }
                    _ => {}
                }
            });
        });
    }

    // 4. Primary action bar (`Run Analysis` / `Pick Point on Map` / `Re-run Pixel`, `Draw AOI`, `Export CSV…`)
    //    with uniform 24 pt height parity across primary and secondary buttons.
    if let Some(summary_line) = scope_summary {
        ui.add_space(3.0);
        ui.label(
            egui::RichText::new(summary_line)
                .small()
                .color(theme::TEXT_MUTED),
        );
    }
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
                            temporal_scope: state.analytics.zonal_scope,
                            series_range: state.analytics.series_range,
                            secondary,
                        });
                    }
                }
                AnalyticsMode::PixelSeries => {
                    let can_pick = state.analytics.selected_layer.is_some();
                    let picking = state.analytics.picking_pixel_point;
                    let pick_label = if picking {
                        "Cancel Pick"
                    } else {
                        "Pick Point on Map"
                    };
                    let pick_btn = if picking {
                        egui::Button::new(
                            egui::RichText::new(pick_label)
                                .small()
                                .strong()
                                .color(theme::ACCENT_PRIMARY),
                        )
                        .fill(theme::SURFACE_ACTIVE)
                        .stroke(egui::Stroke::new(1.0, theme::ACTIVE_BORDER))
                        .min_size(egui::vec2(0.0, 24.0))
                    } else {
                        egui::Button::new(egui::RichText::new(pick_label).small().strong())
                            .min_size(egui::vec2(0.0, 24.0))
                    };
                    if ui
                        .add_enabled(can_pick, pick_btn)
                        .on_hover_text(if picking {
                            "Cancel point selection on globe (Esc)"
                        } else {
                            "Click anywhere on the globe to directly plot a 1D time-series for this layer"
                        })
                        .clicked()
                    {
                        analytics_actions.push(AnalyticsUiAction::SetPickPoint(!picking));
                    }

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
                            series_range: state.analytics.series_range,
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
        _ if inputs.running => {}
        _ => {
            show_empty_hint(
                ui,
                state.analytics.mode,
                inputs.picked_point,
                state.analytics.picking_pixel_point,
                !inputs.layers.is_empty(),
                !inputs.aois.is_empty(),
            );
        }
    }

    for act in analytics_actions {
        actions.push(InspectorAction::Analytics(act));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconcile_layers_clears_pixel_pick_mode_when_all_rasters_removed() {
        let layer_id = LayerId::from_raw_for_test(7);
        let layer = LayerListEntry {
            id: layer_id,
            name: "Sentinel-2 L2A".to_owned(),
            visible: true,
            supports_slope_metric: false,
            is_terrain_drape: false,
        };
        let mut state = AnalyticsPanelState {
            mode: AnalyticsMode::PixelSeries,
            selected_layer: Some(layer_id),
            picking_pixel_point: true,
            ..AnalyticsPanelState::default()
        };

        // Keeping a valid raster preserves armed pixel picking.
        state.reconcile_layers(&[], &[layer]);
        assert_eq!(state.selected_layer, Some(layer_id));
        assert!(state.picking_pixel_point);

        // Removing all rasters clears selected_layer AND disarms pixel picking.
        state.reconcile_layers(&[], &[]);
        assert_eq!(state.selected_layer, None);
        assert!(!state.picking_pixel_point);
    }
}
