//! Collapsible **`320–400 pt` Right Context Drawer** tailored declaratively to
//! the active [`DomainPack`] (`Explore`, `Agronomy`, `Forestry`, `Cadastral`),
//! retiring the legacy bottom `analytics_panel`.
//!
//! Includes:
//! - Pure transition- and width-crossing-triggered `< 1000 pt` opposite-sidebar
//!   auto-collapse helper ([`PanelAutoCollapseState`])
//! - Agronomy Field Leaderboard (`Field | Area ha | Mean | Δ vs Ref | QA/Cloud%
//!   | Alert`) wired to `< 1 ms` vector choropleths & seasonal curve charts
//! - Cadastral searchable Parcel Attribute Table with side-by-side Planar CRS
//!   & WGS84 Geodesic areas, CRS/datum/`EPSG:3857` banners, inline style/label
//!   controls, and local orthophoto / BYOK XYZ emphasis
//! - Vertically stacked Explore & Forestry analytics views with actionable
//!   empty/blocked cards (`Offline Mode`, `TooCoarse` zoom, missing AOI/raster)
//!
//! Strictly presentation-only (`ui_forbidden`-compliant).

mod agronomy;
mod cadastral;
mod forestry;

use eframe::egui;
use veldmap_core::clock::SceneTemporalMode;
use veldmap_core::domain::DomainPack;

use crate::analytics::{
    AgronomyAlertConfig, AnalyticsMode, AnalyticsProgress, AnalyticsResult, BurnSeverityClass,
    ChoroplethMetric, FieldAlertStatus, ZonalSeriesResult, ZonalSortColumn,
    build_zonal_summary_rows, find_slope_secondary_metric, sort_zonal_summary_rows,
};
use crate::basemap::XyzOverlaySummary;
use crate::colormap::ColormapId;
use crate::layers::{LayerListEntry, LayerSummary, LayerSummaryKind};
use crate::storage::sites::{
    STARTER_SITE_AGRONOMY_ID, STARTER_SITE_CADASTRAL_ID, STARTER_SITE_FORESTRY_ID,
};
use crate::vectors::{
    FeatureRef, ParcelTableSnapshot, PolygonAoiOption, VectorLayerId, VectorLayerSummary,
};

use super::analytics::charts::{fmt_opt_4, series_color};
use super::analytics::{
    AnalyticsPanelState, AnalyticsUiAction, paint_interactive_zonal_chart, show_analytics_controls,
    show_analytics_empty_hint, show_analytics_progress_and_error, show_analytics_result_vertical,
    status_color,
};
use super::layers::LayerUiAction;
use super::{BADGE_CLOUD_COLOR, BADGE_RECIPE_COLOR, ERROR_TEXT_COLOR, WARN_TEXT_COLOR};

use agronomy::show_agronomy_section;
use cadastral::show_cadastral_section;
use forestry::show_forestry_section;

/// Viewport width threshold (logical points) below which opening one side
/// panel or crossing narrow width auto-collapses the opposite side panel so
/// the 3D globe retains usable horizontal space.
pub(crate) const NARROW_VIEWPORT_COLLAPSE_WIDTH_PT: f32 = 1000.0;

/// Which lateral drawer opened most recently (used as tie-breaker when
/// crossing below [`NARROW_VIEWPORT_COLLAPSE_WIDTH_PT`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum PanelSide {
    #[default]
    Left,
    Right,
}

/// Pure, stateful narrow-viewport opposite-sidebar auto-collapse coordinator.
///
/// Triggers **only** on open transitions (`false -> true`) or viewport width
/// crossings (`>= 1000 pt -> < 1000 pt`, or first narrow frame with both open)
/// rather than clamping statelessly on every frame.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct PanelAutoCollapseState {
    last_viewport_width: Option<f32>,
    last_left_open: bool,
    last_right_open: bool,
    most_recently_opened: PanelSide,
}

impl PanelAutoCollapseState {
    /// Reconcile `left_open` and `right_open` for the current frame's logical
    /// `viewport_width`. Returns `true` if either panel was auto-collapsed.
    pub(crate) fn reconcile(
        &mut self,
        viewport_width: f32,
        left_open: &mut bool,
        right_open: &mut bool,
    ) -> bool {
        if !viewport_width.is_finite() || viewport_width <= 0.0 {
            return false;
        }
        let left_just_opened = *left_open && !self.last_left_open;
        let right_just_opened = *right_open && !self.last_right_open;
        if right_just_opened {
            self.most_recently_opened = PanelSide::Right;
        } else if left_just_opened {
            self.most_recently_opened = PanelSide::Left;
        }

        let is_narrow = viewport_width < NARROW_VIEWPORT_COLLAPSE_WIDTH_PT;
        let crossed_narrow = match self.last_viewport_width {
            Some(prev) => prev >= NARROW_VIEWPORT_COLLAPSE_WIDTH_PT && is_narrow,
            None => is_narrow,
        };

        let mut collapsed = false;
        if is_narrow && *left_open && *right_open {
            if right_just_opened {
                *left_open = false;
                collapsed = true;
            } else if left_just_opened {
                *right_open = false;
                collapsed = true;
            } else if crossed_narrow {
                match self.most_recently_opened {
                    PanelSide::Right => *left_open = false,
                    PanelSide::Left => *right_open = false,
                }
                collapsed = true;
            }
        }

        self.last_viewport_width = Some(viewport_width);
        self.last_left_open = *left_open;
        self.last_right_open = *right_open;
        collapsed
    }
}

/// Active primary view mode inside the collapsible Right Context Drawer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ContextDrawerTab {
    /// Domain-tailored Analytics (Agronomy Leaderboard / Forestry / Explore
    /// vertical-stack Zonal & 1D Pixel views).
    #[default]
    Analytics,
    /// Cadastral searchable Parcel Attribute Table, CRS/datum banners, style &
    /// label controls, and orthophoto/BYOK XYZ quick actions.
    ParcelTable,
}

/// Transient presentation state for the collapsible Right Context Drawer.
#[derive(Clone, Debug)]
pub(crate) struct ContextDrawerState {
    pub(crate) open: bool,
    pub(crate) tab: ContextDrawerTab,
    pub(crate) analytics: AnalyticsPanelState,
    pub(crate) choropleth_metric: ChoroplethMetric,
    pub(crate) choropleth_colormap: ColormapId,
    pub(crate) zonal_sort_col: ZonalSortColumn,
    pub(crate) zonal_sort_asc: bool,
    pub(crate) forestry_include_dem_slope: bool,
    pub(crate) alert_config: AgronomyAlertConfig,
    pub(crate) ref_epoch_pos: Option<usize>,
    pub(crate) cadastral_vector_id: Option<VectorLayerId>,
    pub(crate) parcel_search: String,
    pub(crate) parcel_filter_column: Option<String>,
    pub(crate) cadastral_style_open: bool,
}

impl Default for ContextDrawerState {
    fn default() -> Self {
        Self {
            open: false,
            tab: ContextDrawerTab::Analytics,
            analytics: AnalyticsPanelState {
                mode: AnalyticsMode::ZonalAoi,
                ..AnalyticsPanelState::default()
            },
            choropleth_metric: ChoroplethMetric::Mean,
            choropleth_colormap: ColormapId::RdYlGn,
            zonal_sort_col: ZonalSortColumn::Mean,
            zonal_sort_asc: false,
            forestry_include_dem_slope: true,
            alert_config: AgronomyAlertConfig::default(),
            ref_epoch_pos: None,
            cadastral_vector_id: None,
            parcel_search: String::new(),
            parcel_filter_column: None,
            cadastral_style_open: false,
        }
    }
}

impl ContextDrawerState {
    /// Declaratively configure drawer defaults for `domain_pack_id` without
    /// destroying any user layers or cached analytics results.
    pub(crate) fn apply_domain_pack_defaults(
        &mut self,
        domain_pack_id: &str,
        has_active_result: bool,
    ) {
        match domain_pack_id {
            "cadastral" => {
                self.open = true;
                self.tab = ContextDrawerTab::ParcelTable;
            }
            "agronomy" => {
                self.open = true;
                self.tab = ContextDrawerTab::Analytics;
                self.analytics.mode = AnalyticsMode::ZonalAoi;
                if matches!(
                    self.zonal_sort_col,
                    ZonalSortColumn::SlopeDeg | ZonalSortColumn::Severity
                ) {
                    self.zonal_sort_col = ZonalSortColumn::Mean;
                    self.zonal_sort_asc = false;
                }
                if matches!(
                    self.choropleth_metric,
                    ChoroplethMetric::Off | ChoroplethMetric::SlopeDeg
                ) {
                    if self.choropleth_metric == ChoroplethMetric::SlopeDeg {
                        self.choropleth_colormap = ColormapId::RdYlGn;
                    }
                    self.choropleth_metric = ChoroplethMetric::Mean;
                }
            }
            "forestry" => {
                self.open = true;
                self.tab = ContextDrawerTab::Analytics;
                self.analytics.mode = AnalyticsMode::ZonalAoi;
                if matches!(
                    self.zonal_sort_col,
                    ZonalSortColumn::DeltaVsRef | ZonalSortColumn::Alert
                ) {
                    self.zonal_sort_col = ZonalSortColumn::Mean;
                    self.zonal_sort_asc = false;
                }
                if matches!(
                    self.choropleth_metric,
                    ChoroplethMetric::Off | ChoroplethMetric::DeltaVsRef
                ) {
                    self.choropleth_metric = ChoroplethMetric::Mean;
                    self.choropleth_colormap = ColormapId::RdBu;
                }
            }
            _ => {
                // Explore: non-destructive — keep open if results are visible,
                // otherwise collapse quietly to maximize the globe viewport.
                if !has_active_result {
                    self.open = false;
                }
                self.tab = ContextDrawerTab::Analytics;
                if self.choropleth_metric == ChoroplethMetric::SlopeDeg {
                    self.choropleth_metric = ChoroplethMetric::Mean;
                    self.choropleth_colormap = ColormapId::RdYlGn;
                }
            }
        }
    }

    /// Reconcile selected raster layer, AOI polygon layer, and Cadastral
    /// vector layer against the live stack.
    pub(crate) fn reconcile(
        &mut self,
        layers: &[LayerListEntry],
        aois: &[PolygonAoiOption],
        vectors: &[VectorLayerSummary],
    ) {
        self.analytics.reconcile(layers, aois);
        if self
            .cadastral_vector_id
            .is_none_or(|id| !vectors.iter().any(|v| v.id == id))
        {
            self.cadastral_vector_id = vectors.last().map(|v| v.id);
        }
    }
}

/// Read-only snapshot passed into [`show_context_drawer`].
pub(crate) struct ContextDrawerInputs<'a> {
    pub(crate) active_domain_pack: &'a DomainPack,
    pub(crate) temporal_mode: SceneTemporalMode,
    pub(crate) offline_mode: bool,
    pub(crate) layer_summaries: &'a [LayerSummary],
    pub(crate) layers: &'a [LayerListEntry],
    pub(crate) aois: &'a [PolygonAoiOption],
    pub(crate) vector_summaries: &'a [VectorLayerSummary],
    pub(crate) xyz_overlays: &'a [XyzOverlaySummary],
    pub(crate) xyz_profile_names: &'a [String],
    pub(crate) parcel_table: Option<&'a ParcelTableSnapshot>,
    pub(crate) running: bool,
    pub(crate) progress: Option<&'a AnalyticsProgress>,
    pub(crate) result: Option<&'a AnalyticsResult>,
    pub(crate) result_vector_id: Option<VectorLayerId>,
    pub(crate) last_error: Option<&'a str>,
    pub(crate) picked_point: Option<(f64, f64)>,
    pub(crate) selected_feature: Option<FeatureRef>,
    pub(crate) selected_polygon: Option<usize>,
    pub(crate) hovered_polygon: Option<usize>,
}

/// Typed user actions emitted by the Right Context Drawer and applied by
/// `VeldmapApp`.
#[derive(Clone, Debug)]
pub(crate) enum ContextDrawerAction {
    Close,
    Analytics(AnalyticsUiAction),
    Layer(Box<LayerUiAction>),
    SelectFeature(Option<FeatureRef>),
    ZoomToFeature(FeatureRef),
    ChoroplethChanged,
    OpenFileDialog,
    OpenXyzSettings,
    AddXyzOverlayProfile(String),
    ActivateStarterSite(&'static str),
    SetSinglePassMode,
    EnableHillshadeDrape,
}

fn show_blocked_and_status_cards(
    ui: &mut egui::Ui,
    inputs: &ContextDrawerInputs<'_>,
    actions: &mut Vec<ContextDrawerAction>,
) {
    let any_too_coarse = inputs.layer_summaries.iter().any(|l| {
        l.visible
            && matches!(
                &l.kind,
                LayerSummaryKind::CatalogMosaic(cm) if cm.too_coarse
            )
    });
    let any_cold_remote = inputs.offline_mode
        && inputs.layer_summaries.iter().any(|l| {
            l.visible
                && match &l.kind {
                    LayerSummaryKind::CatalogMosaic(cm) => cm.visible_open_scenes == 0,
                    LayerSummaryKind::DemMosaic(dm) => dm.open_geocells == 0,
                    _ => false,
                }
        });

    if any_cold_remote {
        ui.group(|ui| {
            ui.colored_label(
                WARN_TEXT_COLOR,
                egui::RichText::new("Offline Mode · Cold Cache").small().strong(),
            );
            ui.weak(
                egui::RichText::new(
                    "Live satellite/DEM scenes require cached tiles or going online via the status-bar Offline pill. Local rasters & vector layers remain fully usable.",
                )
                .small(),
            );
        });
    } else if any_too_coarse {
        ui.group(|ui| {
            ui.colored_label(
                BADGE_CLOUD_COLOR,
                egui::RichText::new("Zoom In to Stream 10 m Imagery").small().strong(),
            );
            ui.weak(
                egui::RichText::new(
                    "Sentinel-2 L2A scenes stream automatically at <= 150 m/px (<= 6 MGRS tiles). You can still run bounded seasonal analytics over loaded AOIs when online.",
                )
                .small(),
            );
        });
    }

    if inputs.active_domain_pack.id == "agronomy"
        && matches!(
            inputs.temporal_mode,
            SceneTemporalMode::CloudFreeComposite { .. }
        )
    {
        ui.group(|ui| {
            ui.horizontal_wrapped(|ui| {
                ui.colored_label(
                    BADGE_CLOUD_COLOR,
                    egui::RichText::new("Composite active").small().strong(),
                );
                ui.weak(
                    egui::RichText::new("Agronomy analytics default to Single Pass dates.").small(),
                );
                if ui.small_button("Switch to Single Pass").clicked() {
                    actions.push(ContextDrawerAction::SetSinglePassMode);
                }
            });
        });
    }
}

fn show_missing_starter_actions(
    ui: &mut egui::Ui,
    domain_pack_id: &str,
    has_layers: bool,
    has_vectors: bool,
    actions: &mut Vec<ContextDrawerAction>,
) {
    if has_layers && has_vectors {
        return;
    }
    let (site_id, label) = match domain_pack_id {
        "agronomy" => (STARTER_SITE_AGRONOMY_ID, "Load Agronomy Starter Site"),
        "forestry" => (STARTER_SITE_FORESTRY_ID, "Load Forestry Starter Site"),
        "cadastral" => (STARTER_SITE_CADASTRAL_ID, "Load Cadastral Starter Site"),
        _ => return,
    };
    ui.add_space(4.0);
    ui.horizontal_wrapped(|ui| {
        if ui.small_button(label).clicked() {
            actions.push(ContextDrawerAction::ActivateStarterSite(site_id));
        }
        if ui.small_button("Open Local File…").clicked() {
            actions.push(ContextDrawerAction::OpenFileDialog);
        }
    });
}

pub(super) struct ChoroplethChoice<'a> {
    pub(super) metric: ChoroplethMetric,
    pub(super) label: &'a str,
    pub(super) enabled: bool,
    pub(super) default_colormap: Option<ColormapId>,
}

pub(super) fn show_choropleth_strip(
    ui: &mut egui::Ui,
    combo_id_salt: &str,
    choices: &[ChoroplethChoice<'_>],
    colormaps: &[ColormapId],
    state: &mut ContextDrawerState,
    actions: &mut Vec<ContextDrawerAction>,
) {
    ui.horizontal_wrapped(|ui| {
        ui.label(egui::RichText::new("Globe Fill:").small().strong());
        let prev_metric = state.choropleth_metric;
        for choice in choices {
            let active = state.choropleth_metric == choice.metric;
            let resp = ui.add_enabled(
                choice.enabled,
                egui::Button::selectable(active, egui::RichText::new(choice.label).small()),
            );
            if choice.enabled && resp.clicked() && !active {
                state.choropleth_metric = choice.metric;
                if let Some(cmap) = choice.default_colormap {
                    state.choropleth_colormap = cmap;
                }
            }
        }
        if state.choropleth_metric != ChoroplethMetric::Off {
            let prev_cmap = state.choropleth_colormap;
            egui::ComboBox::from_id_salt(combo_id_salt)
                .selected_text(egui::RichText::new(state.choropleth_colormap.label()).small())
                .width(88.0)
                .show_ui(ui, |ui| {
                    for &id in colormaps {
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

pub(super) fn show_default_choropleth_strip(
    ui: &mut egui::Ui,
    has_multi_epoch: bool,
    state: &mut ContextDrawerState,
    actions: &mut Vec<ContextDrawerAction>,
) {
    let choices = [
        ChoroplethChoice {
            metric: ChoroplethMetric::Off,
            label: ChoroplethMetric::Off.label(),
            enabled: true,
            default_colormap: None,
        },
        ChoroplethChoice {
            metric: ChoroplethMetric::Mean,
            label: ChoroplethMetric::Mean.label(),
            enabled: true,
            default_colormap: Some(ColormapId::RdYlGn),
        },
        ChoroplethChoice {
            metric: ChoroplethMetric::DeltaVsRef,
            label: ChoroplethMetric::DeltaVsRef.label(),
            enabled: has_multi_epoch,
            default_colormap: Some(ColormapId::RdBu),
        },
    ];
    show_choropleth_strip(
        ui,
        "drawer_choropleth_cmap",
        &choices,
        &[
            ColormapId::RdYlGn,
            ColormapId::RdBu,
            ColormapId::Viridis,
            ColormapId::BrBG,
            ColormapId::Inferno,
        ],
        state,
        actions,
    );
}

/// Shared 1D Pixel time-series body rendered by both Agronomy and Forestry
/// sections when `AnalyticsMode::PixelSeries` is active.
pub(super) fn show_pixel_series_body(
    ui: &mut egui::Ui,
    inputs: &ContextDrawerInputs<'_>,
    analytics_actions: &mut Vec<AnalyticsUiAction>,
    actions: &mut Vec<ContextDrawerAction>,
) {
    ui.separator();
    show_analytics_progress_and_error(ui, inputs.running, inputs.progress, inputs.last_error);
    match inputs.result {
        Some(result @ AnalyticsResult::Pixel(_)) => {
            show_analytics_result_vertical(
                ui,
                result,
                inputs.selected_polygon,
                inputs.hovered_polygon,
                analytics_actions,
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
    for act in analytics_actions.drain(..) {
        actions.push(ContextDrawerAction::Analytics(act));
    }
}

/// Render the collapsible **`320–400 pt` Right Context Drawer** when
/// `state.open == true`, returning `(actions, panel_rect)`.
///
/// Must be registered **before** `show_timeline_ribbon` in `VeldmapApp::ui` so
/// the bottom Timeline Ribbon stays docked beneath the central globe viewport.
pub(crate) fn show_context_drawer(
    ui: &mut egui::Ui,
    inputs: ContextDrawerInputs<'_>,
    state: &mut ContextDrawerState,
) -> (Vec<ContextDrawerAction>, Option<egui::Rect>) {
    if !state.open {
        return (Vec::new(), None);
    }
    state.reconcile(inputs.layers, inputs.aois, inputs.vector_summaries);

    let mut actions = Vec::new();
    let domain_id = inputs.active_domain_pack.id.as_str();
    let resp = egui::Panel::right("context_drawer")
        .resizable(true)
        .default_size(360.0)
        .size_range(320.0..=400.0)
        .show(ui, |ui| {
            // Drawer Header: Domain badge + primary tab switcher + close button.
            ui.horizontal(|ui| {
                let title = match domain_id {
                    "agronomy" => "Agronomy Context",
                    "forestry" => "Forestry Context",
                    "cadastral" => "Cadastral Context",
                    _ => "Explore Context",
                };
                ui.strong(title);
                ui.colored_label(
                    BADGE_RECIPE_COLOR,
                    egui::RichText::new(&inputs.active_domain_pack.name).small(),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .small_button("×")
                        .on_hover_text("Close Right Context Drawer")
                        .clicked()
                    {
                        actions.push(ContextDrawerAction::Close);
                    }
                });
            });

            // Quick tab switcher between Analytics and Parcel Table when
            // Cadastral is active or vectors are loaded.
            ui.horizontal(|ui| {
                let analytics_label = match domain_id {
                    "agronomy" => "Field Leaderboard",
                    "forestry" => "Stand Analytics",
                    _ => "Analytics",
                };
                if ui
                    .selectable_label(
                        state.tab == ContextDrawerTab::Analytics,
                        egui::RichText::new(analytics_label).small(),
                    )
                    .clicked()
                {
                    state.tab = ContextDrawerTab::Analytics;
                }
                let parcel_label = if inputs.vector_summaries.is_empty() {
                    "Parcels".to_owned()
                } else {
                    let total: usize = inputs
                        .vector_summaries
                        .iter()
                        .map(|v| v.feature_count)
                        .sum();
                    format!("Parcels ({total})")
                };
                if ui
                    .selectable_label(
                        state.tab == ContextDrawerTab::ParcelTable,
                        egui::RichText::new(parcel_label).small(),
                    )
                    .clicked()
                {
                    state.tab = ContextDrawerTab::ParcelTable;
                }
            });
            ui.separator();

            show_blocked_and_status_cards(ui, &inputs, &mut actions);

            match state.tab {
                ContextDrawerTab::ParcelTable => {
                    show_cadastral_section(ui, &inputs, state, &mut actions);
                }
                ContextDrawerTab::Analytics => {
                    if domain_id == "agronomy" {
                        show_agronomy_section(ui, &inputs, state, &mut actions);
                    } else if domain_id == "forestry" {
                        show_forestry_section(ui, &inputs, state, &mut actions);
                    } else {
                        show_general_analytics_section(ui, &inputs, state, &mut actions);
                    }
                }
            }
        });

    (actions, Some(resp.response.rect))
}

fn show_general_analytics_section(
    ui: &mut egui::Ui,
    inputs: &ContextDrawerInputs<'_>,
    state: &mut ContextDrawerState,
    actions: &mut Vec<ContextDrawerAction>,
) {
    let domain_id = inputs.active_domain_pack.id.as_str();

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

    if let Some(AnalyticsResult::Zonal(zonal)) = inputs.result {
        show_default_choropleth_strip(ui, zonal.epochs.len() >= 2, state, actions);
    }

    ui.separator();
    show_analytics_progress_and_error(ui, inputs.running, inputs.progress, inputs.last_error);

    match inputs.result {
        Some(result) => {
            show_analytics_result_vertical(
                ui,
                result,
                inputs.selected_polygon,
                inputs.hovered_polygon,
                &mut analytics_actions,
            );
        }
        None => {
            show_analytics_empty_hint(
                ui,
                state.analytics.mode,
                inputs.picked_point,
                !inputs.layers.is_empty(),
                !inputs.aois.is_empty(),
            );
            show_missing_starter_actions(
                ui,
                domain_id,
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

/// Display variant for the shared vertically stacked zonal chart + sortable
/// summary table helper [`show_zonal_chart_and_table`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ZonalTableMode {
    Agronomy,
    Forestry,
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

/// Shared vertically stacked header, interactive zonal chart, sortable
/// `ScrollArea`/`Grid`, unified `FeatureRef` selection, and globe hover
/// forwarding for Agronomy Field Leaderboard and Forestry Stand tables.
pub(super) fn show_zonal_chart_and_table(
    ui: &mut egui::Ui,
    inputs: &ContextDrawerInputs<'_>,
    zonal: &ZonalSeriesResult,
    mode: ZonalTableMode,
    state: &mut ContextDrawerState,
    analytics_actions: &mut Vec<AnalyticsUiAction>,
) {
    let latest_label = zonal
        .epochs
        .last()
        .map_or("Current", |e| e.date_label.as_str());
    match mode {
        ZonalTableMode::Agronomy => {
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
        }
        ZonalTableMode::Forestry => {
            ui.label(
                egui::RichText::new(format!(
                    "{} · {} · {}",
                    zonal.layer_name, zonal.formula_or_band, latest_label
                ))
                .small()
                .strong(),
            );
            let slope_sec = find_slope_secondary_metric(zonal);
            let optical_crs = if zonal.crs.is_empty() {
                "native"
            } else {
                &zonal.crs
            };
            let grid_note = match slope_sec {
                Some(sec) if sec.error.is_none() => {
                    let slope_crs = if sec.crs.is_empty() {
                        "EPSG:4326"
                    } else {
                        &sec.crs
                    };
                    format!(
                        "Optical: {optical_crs} ({}) + Slope: {slope_crs} ({})",
                        zonal.weighting.label(),
                        sec.weighting.label()
                    )
                }
                _ => format!("Optical: {optical_crs} ({})", zonal.weighting.label()),
            };
            ui.weak(egui::RichText::new(grid_note).small());
        }
    }

    let chart_w = ui.available_width().max(200.0);
    let chart_h = match mode {
        ZonalTableMode::Agronomy => 165.0,
        ZonalTableMode::Forestry => 155.0,
    };
    let mut next_hover = paint_interactive_zonal_chart(
        ui,
        zonal,
        inputs.selected_polygon,
        inputs.hovered_polygon,
        chart_w,
        chart_h,
        analytics_actions,
    );

    let mut rows = build_zonal_summary_rows(zonal, state.ref_epoch_pos, state.alert_config);
    sort_zonal_summary_rows(&mut rows, state.zonal_sort_col, state.zonal_sort_asc);
    let show_severity =
        mode == ZonalTableMode::Forestry && rows.iter().any(|r| r.severity.is_some());
    let (scroll_salt, grid_salt) = match mode {
        ZonalTableMode::Agronomy => ("agronomy_leaderboard_scroll", "agronomy_leaderboard_grid"),
        ZonalTableMode::Forestry => ("forestry_stand_table_scroll", "forestry_stand_table_grid"),
    };

    ui.add_space(6.0);
    egui::ScrollArea::vertical()
        .id_salt(scroll_salt)
        .auto_shrink([false, false])
        .show(ui, |ui| {
            egui::Grid::new(grid_salt)
                .striped(true)
                .spacing([6.0, 3.0])
                .show(ui, |ui| {
                    let sort_col = &mut state.zonal_sort_col;
                    let sort_asc = &mut state.zonal_sort_asc;
                    let name_label = match mode {
                        ZonalTableMode::Agronomy => "Field",
                        ZonalTableMode::Forestry => "Stand",
                    };
                    sort_header_button(
                        ui,
                        name_label,
                        ZonalSortColumn::Name,
                        true,
                        sort_col,
                        sort_asc,
                    );
                    sort_header_button(
                        ui,
                        "Area ha",
                        ZonalSortColumn::AreaHa,
                        false,
                        sort_col,
                        sort_asc,
                    );
                    let mean_label = match mode {
                        ZonalTableMode::Agronomy => "Mean",
                        ZonalTableMode::Forestry => zonal.formula_or_band.as_str(),
                    };
                    sort_header_button(
                        ui,
                        mean_label,
                        ZonalSortColumn::Mean,
                        false,
                        sort_col,
                        sort_asc,
                    );
                    match mode {
                        ZonalTableMode::Agronomy => {
                            sort_header_button(
                                ui,
                                "Δ vs Ref",
                                ZonalSortColumn::DeltaVsRef,
                                false,
                                sort_col,
                                sort_asc,
                            );
                            sort_header_button(
                                ui,
                                "QA/Cloud%",
                                ZonalSortColumn::QaPct,
                                false,
                                sort_col,
                                sort_asc,
                            );
                            sort_header_button(
                                ui,
                                "Alert",
                                ZonalSortColumn::Alert,
                                false,
                                sort_col,
                                sort_asc,
                            );
                        }
                        ZonalTableMode::Forestry => {
                            sort_header_button(
                                ui,
                                "Slope °",
                                ZonalSortColumn::SlopeDeg,
                                false,
                                sort_col,
                                sort_asc,
                            );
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
                            }
                        }
                    }
                    ui.end_row();

                    for row in &rows {
                        let provenance_tip =
                            (mode == ZonalTableMode::Forestry).then(|| match &row.scene_id {
                                Some(sid) => format!("Date: {}\nScenes: {sid}", row.date_label),
                                None => format!("Date: {}", row.date_label),
                            });
                        if show_polygon_name_cell(
                            ui,
                            inputs,
                            row.polygon_index,
                            row.feature_row_index,
                            &row.name,
                            provenance_tip.as_deref(),
                            analytics_actions,
                        ) {
                            next_hover = Some(row.polygon_index);
                        }

                        ui.monospace(egui::RichText::new(format!("{:.1}", row.area_ha)).small());
                        if let Some(m) = row.mean {
                            let formatted = match mode {
                                ZonalTableMode::Agronomy => format!("{m:.3}"),
                                ZonalTableMode::Forestry => format!("{m:+.3}"),
                            };
                            ui.monospace(egui::RichText::new(formatted).small());
                        } else {
                            ui.colored_label(
                                status_color(row.status),
                                egui::RichText::new(fmt_opt_4(None)).small(),
                            );
                        }

                        match mode {
                            ZonalTableMode::Agronomy => {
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
                            }
                            ZonalTableMode::Forestry => {
                                if let Some(slope) = row.slope_mean_deg {
                                    ui.monospace(
                                        egui::RichText::new(format!("{slope:.1}°")).small(),
                                    );
                                } else if let Some(st) = row.slope_status {
                                    ui.colored_label(
                                        status_color(st),
                                        egui::RichText::new("—").small(),
                                    );
                                } else {
                                    ui.weak(egui::RichText::new("—").small());
                                }
                            }
                        }

                        ui.monospace(egui::RichText::new(row.qa_masked.format_cell()).small());

                        match mode {
                            ZonalTableMode::Agronomy => match &row.alert {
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
                            },
                            ZonalTableMode::Forestry => {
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

/// Shared sortable grid header button for Agronomy and Forestry drawer tables.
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

/// Render a polygon/stand name cell with series color swatch, unified
/// [`FeatureRef`] selection sync, optional hover tooltip, and click-to-toggle
/// [`AnalyticsUiAction::SelectPolygon`]. Returns `true` while hovered.
fn show_polygon_name_cell(
    ui: &mut egui::Ui,
    inputs: &ContextDrawerInputs<'_>,
    polygon_index: usize,
    feature_row_index: usize,
    label: &str,
    hover_text: Option<&str>,
    analytics_actions: &mut Vec<AnalyticsUiAction>,
) -> bool {
    let is_sel = inputs.selected_polygon == Some(polygon_index)
        || inputs.result_vector_id.is_some_and(|lid| {
            inputs.selected_feature
                == Some(FeatureRef {
                    layer_id: lid,
                    row_index: feature_row_index,
                })
        });
    let resp = ui
        .horizontal(|ui| {
            super::widgets::paint_color_swatch(ui, 7.0, 1.5, series_color(polygon_index));
            let lbl = ui.selectable_label(is_sel, egui::RichText::new(label).small());
            if let Some(tip) = hover_text {
                lbl.on_hover_text(tip)
            } else {
                lbl
            }
        })
        .inner;
    if resp.clicked() {
        let toggled = if is_sel { None } else { Some(polygon_index) };
        analytics_actions.push(AnalyticsUiAction::SelectPolygon(toggled));
    }
    resp.hovered()
}

#[cfg(test)]
#[path = "context_drawer_tests.rs"]
mod tests;
