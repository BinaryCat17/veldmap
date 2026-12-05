//! Universal Right Floating **`Inspector`** card (`348 pt` default width,
//! left-edge `6 pt` drag resize handle clamped `300..=440 pt`,
//! `Order::Background` + `.interactable(true)`).
//!
//! Single underlined top-level tab strip (`Analytics` | `Table`) — zero
//! double-nested pill tab bars and zero domain badges.
//!
//! Strictly presentation-only (`ui_forbidden`-compliant).

mod analytics;
pub(in crate::ui) mod charts;
mod table;

use eframe::egui;

use crate::analytics::{AnalyticsMode, AnalyticsProgress, AnalyticsResult, AnalyticsViewConfig};
use crate::layers::{LayerListEntry, LayerSummary, LayerSummaryKind};
use crate::ui::icons::IconKind;
use crate::ui::layers::LayerUiAction;
use crate::ui::shell::{
    RIGHT_INSPECTOR_DEFAULT_WIDTH_PT, SHELL_MARGIN_PT, TOP_CHROME_OFFSET_PT,
    floating_right_panel_max_width, floating_right_panel_width,
};
use crate::ui::theme;
use crate::ui::widgets::{elevated_card_frame, floating_card_frame, icon_button_sized};
use crate::ui::{BADGE_CLOUD_COLOR, WARN_TEXT_COLOR, WorkspaceCommand};
use crate::vectors::{
    FeatureRef, ParcelTableView, PolygonAoiOption, VectorLayerId, VectorLayerSummary,
};

pub(crate) use analytics::{AnalyticsPanelState, AnalyticsUiAction};

/// Minimum user-resizable width (logical points) for the floating Inspector card.
pub(crate) const INSPECTOR_MIN_WIDTH_PT: f32 = 300.0;
/// Maximum user-resizable width (logical points) for the floating Inspector card.
pub(crate) const INSPECTOR_MAX_WIDTH_PT: f32 = 440.0;
/// Hit-target width (logical points) of the left-edge drag resize handle.
const RESIZE_HANDLE_WIDTH_PT: f32 = 6.0;

/// Active top-level tab inside the universal Right Floating Inspector card.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum InspectorTab {
    /// Quantitative AOI Zonal & 1D Pixel Analytics.
    #[default]
    Analytics,
    /// Virtual-scrolled Vector Attribute Table with Geodesic & Planar CRS areas.
    Table,
}

impl InspectorTab {
    /// Canonical string identifier exposed over `dev_remote::PanelsSnapshot`.
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Analytics => "Analytics",
            Self::Table => "Table",
        }
    }
}

/// Memoized row-index filter cache for the virtual-scrolled Parcel Attribute
/// Table, preventing per-frame full-table scans when scrolling or hovering
/// 100k+ parcel datasets.
#[derive(Clone, Debug, Default)]
pub(super) struct ParcelFilterCache {
    pub(super) layer_id: Option<VectorLayerId>,
    pub(super) content_rev: u64,
    pub(super) needle_lower: String,
    pub(super) column_filter: Option<String>,
    /// `None` means unfiltered (all `0..total_feature_count` rows, zero alloc).
    pub(super) matching_rows: Option<Vec<usize>>,
}

/// Transient presentation state for the universal Right Floating Inspector card.
#[derive(Clone, Debug)]
pub(crate) struct InspectorState {
    pub(crate) open: bool,
    pub(crate) tab: InspectorTab,
    /// User-resizable card width in logical points (`300.0..=440.0`, default `348.0`).
    pub(crate) width_pt: f32,
    pub(crate) analytics: AnalyticsPanelState,
    pub(crate) include_dem_slope: bool,
    pub(crate) table_vector_id: Option<VectorLayerId>,
    pub(crate) table_search: String,
    pub(crate) table_filter_column: Option<String>,
    pub(super) table_h_scroll_offset: f32,
    pub(super) parcel_filter_cache: ParcelFilterCache,
}

impl Default for InspectorState {
    fn default() -> Self {
        Self {
            open: false,
            tab: InspectorTab::Analytics,
            width_pt: RIGHT_INSPECTOR_DEFAULT_WIDTH_PT,
            analytics: AnalyticsPanelState {
                mode: AnalyticsMode::ZonalAoi,
                ..AnalyticsPanelState::default()
            },
            include_dem_slope: false,
            table_vector_id: None,
            table_search: String::new(),
            table_filter_column: None,
            table_h_scroll_offset: 0.0,
            parcel_filter_cache: ParcelFilterCache::default(),
        }
    }
}

impl InspectorState {
    /// Clamp and apply a horizontal drag delta on the left-edge resize handle
    /// against the viewport's effective `max_width` (`300..=440 pt`) so dragging
    /// past the viewport cap never creates a dead-zone when dragging back right.
    pub(crate) fn apply_left_edge_drag_delta(&mut self, delta_x: f32, max_width: f32) {
        if delta_x.is_finite() {
            let effective_max = max_width.clamp(INSPECTOR_MIN_WIDTH_PT, INSPECTOR_MAX_WIDTH_PT);
            let base = self.width_pt.clamp(INSPECTOR_MIN_WIDTH_PT, effective_max);
            self.width_pt = (base - delta_x).clamp(INSPECTOR_MIN_WIDTH_PT, effective_max);
        }
    }

    /// Reconcile selected raster layer (preferring optical/index layers over
    /// elevation-only DEMs), AOI polygon layer, and vector table layer against
    /// the live stack.
    pub(crate) fn reconcile(
        &mut self,
        layer_summaries: &[LayerSummary],
        layers: &[LayerListEntry],
        aois: &[PolygonAoiOption],
        vectors: &[VectorLayerSummary],
    ) {
        self.analytics.reconcile(layer_summaries, layers, aois);
        if self
            .table_vector_id
            .is_none_or(|id| !vectors.iter().any(|v| v.id == id))
        {
            self.table_vector_id = vectors.last().map(|v| v.id);
        }
    }
}

/// Read-only snapshot passed into [`show_inspector_floating`].
pub(crate) struct InspectorInputs<'a> {
    pub(crate) offline_mode: bool,
    pub(crate) layer_summaries: &'a [LayerSummary],
    pub(crate) layers: &'a [LayerListEntry],
    pub(crate) aois: &'a [PolygonAoiOption],
    pub(crate) vector_summaries: &'a [VectorLayerSummary],
    pub(crate) parcel_table: Option<&'a ParcelTableView>,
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

/// Typed user actions emitted by the universal Right Floating Inspector card.
#[derive(Clone, Debug)]
pub(crate) enum InspectorAction {
    Close,
    Analytics(AnalyticsUiAction),
    Layer(Box<LayerUiAction>),
    Workspace(WorkspaceCommand),
    SelectFeature(Option<FeatureRef>),
    ZoomToFeature(FeatureRef),
    ChoroplethChanged,
}

fn show_underlined_tab(ui: &mut egui::Ui, label: &str, active: bool) -> bool {
    let text_color = if active {
        theme::TEXT_PRIMARY
    } else {
        theme::TEXT_MUTED
    };
    let resp = ui.add(
        egui::Button::new(egui::RichText::new(label).strong().color(text_color))
            .fill(egui::Color32::TRANSPARENT)
            .stroke(egui::Stroke::NONE),
    );
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    if active {
        let y = resp.rect.bottom() + 1.0;
        ui.painter().line_segment(
            [
                egui::pos2(resp.rect.left() + 2.0, y),
                egui::pos2(resp.rect.right() - 2.0, y),
            ],
            egui::Stroke::new(2.0, theme::ACCENT_PRIMARY),
        );
    }
    resp.clicked()
}

fn show_status_hints(ui: &mut egui::Ui, inputs: &InspectorInputs<'_>) {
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
        elevated_card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.colored_label(
                WARN_TEXT_COLOR,
                egui::RichText::new("Offline Mode · Local Cache Only")
                    .small()
                    .strong(),
            );
            ui.label(
                egui::RichText::new(
                    "Live satellite/terrain scenes use cached tiles while offline. Local rasters & vectors remain fully usable.",
                )
                .small()
                .color(theme::TEXT_MUTED),
            );
        });
        ui.add_space(4.0);
    } else if any_too_coarse {
        elevated_card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.colored_label(
                BADGE_CLOUD_COLOR,
                egui::RichText::new("Zoom In to Stream 10 m Imagery")
                    .small()
                    .strong(),
            );
            ui.label(
                egui::RichText::new(
                    "Live Sentinel-2 scenes stream automatically when zoomed in. Bounded AOI analysis can still run when online.",
                )
                .small()
                .color(theme::TEXT_MUTED),
            );
        });
        ui.add_space(4.0);
    }
}

fn show_inspector_inner(
    ui: &mut egui::Ui,
    inputs: &InspectorInputs<'_>,
    analytics_view: &mut AnalyticsViewConfig,
    state: &mut InspectorState,
    actions: &mut Vec<InspectorAction>,
) {
    // 1. Header (`egui::Sides::new().shrink_left()`): Inspector + × close icon.
    egui::Sides::new().shrink_left().show(
        ui,
        |ui| {
            ui.label(
                egui::RichText::new("Inspector")
                    .strong()
                    .color(theme::TEXT_PRIMARY),
            );
        },
        |ui| {
            if icon_button_sized(
                ui,
                IconKind::Close,
                22.0,
                false,
                true,
                "Close Inspector (I)",
            )
            .clicked()
            {
                actions.push(InspectorAction::Close);
            }
        },
    );

    ui.add_space(2.0);

    // 2. Single underlined top-level tab strip (`Analytics` | `Table`).
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 12.0;
        if show_underlined_tab(
            ui,
            InspectorTab::Analytics.label(),
            state.tab == InspectorTab::Analytics,
        ) {
            state.tab = InspectorTab::Analytics;
        }
        let table_base = InspectorTab::Table.label();
        let table_label = if inputs.vector_summaries.is_empty() {
            table_base.to_owned()
        } else {
            let total: usize = inputs
                .vector_summaries
                .iter()
                .map(|v| v.feature_count)
                .sum();
            format!("{table_base} ({total})")
        };
        if show_underlined_tab(ui, &table_label, state.tab == InspectorTab::Table) {
            state.tab = InspectorTab::Table;
        }
    });
    ui.separator();

    show_status_hints(ui, inputs);

    match state.tab {
        InspectorTab::Analytics => {
            analytics::show_analytics_tab(ui, inputs, analytics_view, state, actions);
        }
        InspectorTab::Table => {
            table::show_table_tab(ui, inputs, state, actions);
        }
    }
}

/// Render the universal Right Floating dark-glass **Inspector** card
/// (`348 pt` default width, left-edge `6 pt` drag resize handle clamped in
/// `300..=440 pt`, `Order::Background` + `.interactable(true)`).
pub(crate) fn show_inspector_floating(
    ctx: &egui::Context,
    viewport_rect: egui::Rect,
    inputs: InspectorInputs<'_>,
    analytics_view: &mut AnalyticsViewConfig,
    state: &mut InspectorState,
) -> (Vec<InspectorAction>, Option<egui::Rect>) {
    if !state.open {
        return (Vec::new(), None);
    }
    state.reconcile(
        inputs.layer_summaries,
        inputs.layers,
        inputs.aois,
        inputs.vector_summaries,
    );

    let max_w = floating_right_panel_max_width(viewport_rect.width());
    let width = floating_right_panel_width(viewport_rect.width(), state.width_pt);
    let top_y = viewport_rect.top() + TOP_CHROME_OFFSET_PT;
    let height = (viewport_rect.bottom() - top_y - SHELL_MARGIN_PT).max(160.0);
    let pos = egui::pos2(
        (viewport_rect.right() - SHELL_MARGIN_PT - width)
            .max(viewport_rect.left() + SHELL_MARGIN_PT),
        top_y,
    );

    let mut actions = Vec::new();
    let area_resp = egui::Area::new(egui::Id::unique("floating_right_inspector_card"))
        .order(egui::Order::Background)
        .fixed_pos(pos)
        .constrain_to(viewport_rect)
        .interactable(true)
        .show(ctx, |ui| {
            let card_rect = floating_card_frame()
                .show(ui, |ui| {
                    // `floating_card_frame()` adds 10 pt inner margin + 1 pt stroke per side (22 pt total).
                    let inner_w = (width - 22.0).max(240.0);
                    let inner_h = (height - 22.0).max(140.0);
                    ui.set_min_size(egui::vec2(inner_w, inner_h));
                    ui.set_max_size(egui::vec2(inner_w, inner_h));
                    show_inspector_inner(ui, &inputs, analytics_view, state, &mut actions);
                })
                .response
                .rect;

            // Left-edge 6 pt drag resize handle clamping `state.width_pt` in 300..=440 pt.
            let handle_rect = egui::Rect::from_min_max(
                card_rect.left_top(),
                egui::pos2(
                    (card_rect.left() + RESIZE_HANDLE_WIDTH_PT).min(card_rect.right()),
                    card_rect.bottom(),
                ),
            );
            let handle_resp = ui
                .interact(
                    handle_rect,
                    egui::Id::unique("inspector_left_resize_handle"),
                    egui::Sense::drag(),
                )
                .on_hover_cursor(egui::CursorIcon::ResizeHorizontal);
            let primary_drag = handle_resp.dragged_by(egui::PointerButton::Primary);
            if primary_drag {
                let prev_w = state.width_pt;
                state.apply_left_edge_drag_delta(handle_resp.drag_delta().x, max_w);
                if (state.width_pt - prev_w).abs() > f32::EPSILON {
                    ui.ctx().request_repaint();
                }
            }
            if handle_resp.hovered() || primary_drag {
                let x = card_rect.left() + 1.5;
                ui.painter().line_segment(
                    [
                        egui::pos2(x, card_rect.top() + 8.0),
                        egui::pos2(x, card_rect.bottom() - 8.0),
                    ],
                    egui::Stroke::new(2.0, theme::ACTIVE_BORDER),
                );
            }

            card_rect
        });

    (actions, Some(area_resp.inner))
}

#[cfg(test)]
#[path = "inspector_tests.rs"]
mod tests;
