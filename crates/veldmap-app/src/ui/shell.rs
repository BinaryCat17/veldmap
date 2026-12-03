//! Floating workstation shell primitives: [`SafeViewportInsets`],
//! [`PanelAutoCollapseState`] (`1180 pt` threshold), the Right-Edge Control
//! Column (North Compass + Floating Vertical Tool Rail), the Unified
//! Top-Center Mode Pill (`Measure` / `Swipe` / `Draw & Edit` / `Draw STAC Box`),
//! and the translucent drag-and-drop file ring.
//!
//! Strictly presentation-only (`ui_forbidden`-compliant).

use eframe::egui;

use crate::format;
use crate::layers::{LayerId, LayerListEntry};
use crate::measure::{MeasureMode, MeasureSummary};
use crate::vectors::{EditSavePolicy, VectorEditTool, VectorEditorSummary, VectorLayerSummary};

use super::hud::swipe::{
    SwipeHudAction, SwipeHudMode, format_swipe_layer_label, format_swipe_side_label,
    truncate_badge_label,
};
use super::icons::IconKind;
use super::theme;
use super::tools::vector_editor::VectorEditorAction;
use super::widgets::{floating_pill_frame, icon_button_sized, primary_button, segmented_control};
use super::{WARN_TEXT_COLOR, WorkspaceCommand};

/// Outer margin (logical points) between the viewport edge and floating chrome.
pub(crate) const SHELL_MARGIN_PT: f32 = 10.0;

/// Fixed logical height of the non-wrapping floating Top Bar.
pub(crate) const TOP_BAR_HEIGHT_PT: f32 = 38.0;

/// Vertical Y offset from `viewport_rect.top()` where upper floating controls
/// (Layers, Inspector, Compass, Mode Pill, Provenance Pill) align (`10 + 38 + 6`).
pub(crate) const TOP_CHROME_OFFSET_PT: f32 = 54.0;

/// Width of the right-edge Control Column (North Compass + Tool Rail).
pub(crate) const RIGHT_CONTROL_COLUMN_WIDTH_PT: f32 = 40.0;

/// Default width of the left floating Layers card.
pub(crate) const LEFT_LAYERS_DEFAULT_WIDTH_PT: f32 = 276.0;

/// Default width of the right floating Inspector card.
pub(crate) const RIGHT_INSPECTOR_DEFAULT_WIDTH_PT: f32 = 348.0;

/// Viewport width threshold (logical points) below which opening one side
/// panel or crossing narrow width auto-collapses the opposite side panel so
/// the 3D globe retains `>= 67%` unobstructed canvas (`1024×700` guarantees
/// single-side drawer).
pub(crate) const NARROW_VIEWPORT_COLLAPSE_WIDTH_PT: f32 = 1180.0;

const COMPASS_NEEDLE_NORTH: egui::Color32 = egui::Color32::from_rgb(225, 82, 70);
const COMPASS_NEEDLE_SOUTH: egui::Color32 = egui::Color32::from_rgb(210, 216, 224);

/// Unobstructed safe-area insets computed from currently open floating panels,
/// top bar, right-edge control column, and contextual bottom timeline.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct SafeViewportInsets {
    pub(crate) left: f32,
    pub(crate) right: f32,
    pub(crate) top: f32,
    pub(crate) bottom: f32,
}

impl SafeViewportInsets {
    /// Return the unobstructed globe rectangle inside `viewport_rect`,
    /// guaranteeing a valid non-inverted `egui::Rect` even on tiny viewports.
    pub(crate) fn safe_rect(&self, viewport_rect: egui::Rect) -> egui::Rect {
        let min_x = (viewport_rect.left() + self.left.max(0.0)).min(viewport_rect.right());
        let max_x = (viewport_rect.right() - self.right.max(0.0)).max(min_x);
        let min_y = (viewport_rect.top() + self.top.max(0.0)).min(viewport_rect.bottom());
        let max_y = (viewport_rect.bottom() - self.bottom.max(0.0)).max(min_y);
        egui::Rect::from_min_max(egui::pos2(min_x, min_y), egui::pos2(max_x, max_y))
    }
}

/// Compute clamped floating left-panel width for the given viewport width.
pub(crate) fn floating_left_panel_width(viewport_width: f32) -> f32 {
    LEFT_LAYERS_DEFAULT_WIDTH_PT.min((viewport_width * 0.27).max(240.0))
}

/// Compute clamped floating right-panel width for the given viewport width.
pub(crate) fn floating_right_panel_width(viewport_width: f32, desired: f32) -> f32 {
    let max_w = (viewport_width * 0.34).clamp(300.0, 440.0);
    desired.clamp(300.0, max_w)
}

/// Which lateral drawer opened most recently (tie-breaker when crossing below
/// [`NARROW_VIEWPORT_COLLAPSE_WIDTH_PT`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum PanelSide {
    #[default]
    Left,
    Right,
}

/// Stateful narrow-viewport opposite-sidebar auto-collapse coordinator.
///
/// Triggers **only** on open transitions (`false -> true`) or viewport width
/// crossings (`>= 1180 pt -> < 1180 pt`, or first narrow frame with both open)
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

/// Active primary tool highlighted on the floating Vertical Tool Rail.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ToolRailMode {
    #[default]
    Select,
    Measure,
    Edit,
    Swipe,
}

/// Action emitted by the Right-Edge Control Column (Compass + Tool Rail).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RightColumnAction {
    ResetNorth,
    SelectTool(ToolRailMode),
}

/// Read-only inputs for [`show_right_control_column`].
#[derive(Clone, Copy)]
pub(crate) struct RightColumnInputs {
    pub(crate) heading_deg: f64,
    pub(crate) active_tool: ToolRailMode,
    pub(crate) swipe_enabled: bool,
    pub(crate) has_unsaved_edits: bool,
}

/// Render the `40 pt` Right-Edge Control Column anchored at
/// `right_edge_x - 10 pt`:
/// - North Compass (`40×40` circular dark-glass button at `y = viewport.top() + 54..94`)
/// - Floating Vertical Tool Rail (`40 pt` wide capsule at `y = viewport.top() + 102..`)
///   with **Select (1)** · **Measure (2)** · **Draw/Edit (3)** · **Swipe (4)**.
///
/// Returns `(actions, hud_rects)` so both floating areas register in
/// `ViewportInteraction`'s `hud_rects`.
pub(crate) fn show_right_control_column(
    ctx: &egui::Context,
    viewport_rect: egui::Rect,
    right_edge_x: f32,
    inputs: RightColumnInputs,
) -> (Vec<RightColumnAction>, Vec<egui::Rect>) {
    let mut actions = Vec::new();
    let mut rects = Vec::with_capacity(2);

    let col_x = (right_edge_x - SHELL_MARGIN_PT - RIGHT_CONTROL_COLUMN_WIDTH_PT)
        .max(viewport_rect.left() + SHELL_MARGIN_PT);

    // 1. North Compass (`40×40`, `y = viewport.top() + 54..94`).
    let compass_pos = egui::pos2(col_x, viewport_rect.top() + TOP_CHROME_OFFSET_PT);
    let compass_area = egui::Area::new(egui::Id::unique("north_compass_overlay"))
        .order(egui::Order::Background)
        .fixed_pos(compass_pos)
        .constrain_to(viewport_rect)
        .interactable(true)
        .show(ctx, |ui| {
            let size = RIGHT_CONTROL_COLUMN_WIDTH_PT;
            let (rect, response) =
                ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::click());
            let response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
            let painter = ui.painter();
            let center = rect.center();
            let radius = size * 0.5;
            let bg = if response.hovered() {
                theme::SURFACE_HOVER
            } else {
                theme::GLASS_PANEL_BG
            };
            let border = if response.hovered() {
                theme::HAIRLINE_BORDER_STRONG
            } else {
                theme::HAIRLINE_BORDER
            };
            painter.circle_filled(center, radius, bg);
            painter.circle_stroke(center, radius, egui::Stroke::new(1.0, border));

            let angle = -(inputs.heading_deg as f32).to_radians();
            let (sin_a, cos_a) = angle.sin_cos();
            let rot = |dx: f32, dy: f32| {
                egui::pos2(
                    center.x + dx * cos_a - dy * sin_a,
                    center.y + dx * sin_a + dy * cos_a,
                )
            };

            let tip_n = rot(0.0, -radius * 0.48);
            let tip_s = rot(0.0, radius * 0.52);
            let left = rot(-3.5, 0.0);
            let right = rot(3.5, 0.0);

            painter.add(egui::Shape::convex_polygon(
                vec![tip_n, right, left],
                COMPASS_NEEDLE_NORTH,
                egui::Stroke::NONE,
            ));
            painter.add(egui::Shape::convex_polygon(
                vec![tip_s, left, right],
                COMPASS_NEEDLE_SOUTH,
                egui::Stroke::NONE,
            ));
            painter.text(
                rot(0.0, -radius * 0.72),
                egui::Align2::CENTER_CENTER,
                "N",
                egui::FontId::proportional(9.0),
                theme::TEXT_PRIMARY,
            );

            let clicked = response.clicked();
            response.on_hover_text(format!(
                "Heading: {:.1}°\nClick or press N to reset North",
                inputs.heading_deg
            ));
            (clicked, rect)
        });
    if compass_area.inner.0 {
        actions.push(RightColumnAction::ResetNorth);
    }
    rects.push(compass_area.inner.1);

    // 2. Floating Vertical Tool Rail (`40 pt` wide capsule at `y = viewport.top() + 102`).
    let rail_pos = egui::pos2(col_x, viewport_rect.top() + 102.0);
    let rail_area = egui::Area::new(egui::Id::unique("floating_tool_rail"))
        .order(egui::Order::Background)
        .fixed_pos(rail_pos)
        .constrain_to(viewport_rect)
        .interactable(true)
        .show(ctx, |ui| {
            egui::Frame::NONE
                .fill(theme::GLASS_PANEL_BG)
                .stroke(egui::Stroke::new(1.0, theme::HAIRLINE_BORDER))
                .corner_radius(theme::RADIUS_CARD)
                .inner_margin(egui::Margin::same(4))
                .show(ui, |ui| {
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 4.0;
                        let tools = [
                            (
                                ToolRailMode::Select,
                                IconKind::Select,
                                true,
                                "Select & Inspect (1)\nClick globe to inspect pixel values & features",
                            ),
                            (
                                ToolRailMode::Measure,
                                IconKind::Measure,
                                true,
                                "Geodesic Measure (2)\nWGS84 Karney distance & polygon area",
                            ),
                            (
                                ToolRailMode::Edit,
                                IconKind::Edit,
                                true,
                                if inputs.has_unsaved_edits {
                                    "Draw / Edit Boundaries (3) — Unsaved edits"
                                } else {
                                    "Draw / Edit Boundaries (3)\nDraw & edit polygons, lines, points, and attributes"
                                },
                            ),
                            (
                                ToolRailMode::Swipe,
                                IconKind::Swipe,
                                inputs.swipe_enabled,
                                if inputs.swipe_enabled {
                                    "Split-Screen Swipe (4)\nCompare layers or temporal epochs A↔B"
                                } else {
                                    "Split-Screen Swipe (4)\nLoad at least one raster layer to compare"
                                },
                            ),
                        ];
                        for (mode, icon, enabled, tip) in tools {
                            let active = inputs.active_tool == mode;
                            let resp = icon_button_sized(ui, icon, 32.0, active, enabled, tip);
                            if mode == ToolRailMode::Edit && inputs.has_unsaved_edits {
                                ui.painter().circle_filled(
                                    egui::pos2(resp.rect.right() - 5.0, resp.rect.top() + 5.0),
                                    3.0,
                                    WARN_TEXT_COLOR,
                                );
                            }
                            if enabled && resp.clicked() {
                                actions.push(RightColumnAction::SelectTool(mode));
                            }
                        }
                    });
                })
                .response
                .rect
        });
    rects.push(rail_area.inner);

    (actions, rects)
}

/// Action emitted by the unified Measure Mode Pill (replacing legacy
/// `ui/measure.rs` window).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MeasureAction {
    SetMode(MeasureMode),
    Undo,
    Clear,
    Close,
    ExportGeoJson,
    UseAsStacAoi,
    UseAsZonalAoi,
}

/// Transient UI state for geodesic measurement status notices.
#[derive(Default)]
pub(crate) struct MeasureUiState {
    notice: Option<String>,
}

impl MeasureUiState {
    pub(crate) fn set_notice(&mut self, msg: String) {
        self.notice = Some(msg);
    }

    pub(crate) fn clear_notice(&mut self) {
        self.notice = None;
    }

    pub(crate) fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }
}

/// Active mode payload rendered inside the unified Top-Center Mode Pill.
pub(crate) enum ActiveModePill<'a> {
    Measure {
        summary: MeasureSummary,
        notice: Option<&'a str>,
    },
    Swipe {
        mode: &'a SwipeHudMode,
        layers: &'a [LayerListEntry],
        primary_temporal_layer: Option<LayerId>,
    },
    EditVector {
        summary: &'a VectorEditorSummary,
        vector_layers: &'a [VectorLayerSummary],
        attributes_open: bool,
    },
    DrawAoiBox,
}

/// Action emitted by the unified Top-Center Mode Pill.
#[derive(Clone, Debug)]
pub(crate) enum ModePillAction {
    Measure(MeasureAction),
    Swipe(SwipeHudAction),
    Edit(VectorEditorAction),
    ToggleEditAttributes,
    CancelDrawAoiBox,
}

fn show_swipe_side_combo(
    ui: &mut egui::Ui,
    id_salt: &str,
    width: f32,
    selected: Option<LayerId>,
    layers: &[LayerListEntry],
    on_select: impl FnOnce(Option<LayerId>) -> SwipeHudAction,
) -> Option<SwipeHudAction> {
    let selected_text = truncate_badge_label(&format_swipe_side_label(selected, layers), 20);
    let mut picked: Option<Option<LayerId>> = None;
    egui::ComboBox::from_id_salt(id_salt)
        .width(width)
        .selected_text(selected_text)
        .show_ui(ui, |ui| {
            if ui
                .selectable_label(selected.is_none(), "Basemap")
                .on_hover_text("Show underlying basemap and unswiped layers")
                .clicked()
            {
                picked = Some(None);
            }
            for layer in layers.iter().rev() {
                let label = format_swipe_layer_label(layer);
                if ui
                    .selectable_label(selected == Some(layer.id), label)
                    .clicked()
                {
                    picked = Some(Some(layer.id));
                }
            }
        });
    picked.map(on_select)
}

fn show_measure_pill_contents(
    ui: &mut egui::Ui,
    summary: MeasureSummary,
    notice: Option<&str>,
    actions: &mut Vec<ModePillAction>,
) {
    let mode = summary.mode;
    if let Some(next_mode) = segmented_control(
        ui,
        mode,
        &[
            (MeasureMode::Distance, "Distance"),
            (MeasureMode::Area, "Area"),
        ],
    ) {
        actions.push(ModePillAction::Measure(MeasureAction::SetMode(next_mode)));
    }

    ui.separator();

    let metrics = summary.metrics.unwrap_or_default();
    let readout = match mode {
        MeasureMode::Distance => {
            if summary.point_count == 0 {
                "Click globe to place points".to_owned()
            } else {
                format!(
                    "{} ({} pts)",
                    format::format_distance_m(metrics.length_m),
                    summary.point_count
                )
            }
        }
        MeasureMode::Area => {
            if summary.point_count >= 3 {
                format!(
                    "{} · Perim {}",
                    format::format_area_m2(metrics.polygon.area_m2),
                    format::format_distance_m(metrics.polygon.perimeter_m)
                )
            } else if summary.point_count > 0 {
                format!(
                    "{} ({}/3 pts)",
                    format::format_distance_m(metrics.length_m),
                    summary.point_count
                )
            } else {
                "Click ≥3 points for area".to_owned()
            }
        }
        MeasureMode::Off => String::new(),
    };
    let readout_text = if summary.point_count == 0 {
        egui::RichText::new(readout)
            .small()
            .color(theme::TEXT_MUTED)
    } else {
        egui::RichText::new(readout)
            .small()
            .monospace()
            .strong()
            .color(theme::TEXT_PRIMARY)
    };
    ui.label(readout_text);

    ui.separator();

    if ui
        .add_enabled(summary.point_count > 0, egui::Button::new("Undo").small())
        .clicked()
    {
        actions.push(ModePillAction::Measure(MeasureAction::Undo));
    }
    if ui
        .add_enabled(summary.point_count > 0, egui::Button::new("Clear").small())
        .clicked()
    {
        actions.push(ModePillAction::Measure(MeasureAction::Clear));
    }

    let can_export = summary.point_count > 0;
    let can_promote = mode == MeasureMode::Area && summary.point_count >= 3;
    ui.add_enabled_ui(can_export, |ui| {
        ui.menu_button(egui::RichText::new("Export ▾").small(), |ui| {
            if ui.button("Export GeoJSON…").clicked() {
                actions.push(ModePillAction::Measure(MeasureAction::ExportGeoJson));
                ui.close();
            }
            ui.separator();
            if ui
                .add_enabled(can_promote, egui::Button::new("Use as STAC AOI"))
                .on_hover_text("Use measured polygon as STAC Catalog search AOI")
                .on_disabled_hover_text("Measure an Area with at least 3 vertices")
                .clicked()
            {
                actions.push(ModePillAction::Measure(MeasureAction::UseAsStacAoi));
                ui.close();
            }
            if ui
                .add_enabled(can_promote, egui::Button::new("Use as Zonal AOI"))
                .on_hover_text("Save measured polygon as an AOI layer and open Analytics")
                .on_disabled_hover_text("Measure an Area with at least 3 vertices")
                .clicked()
            {
                actions.push(ModePillAction::Measure(MeasureAction::UseAsZonalAoi));
                ui.close();
            }
        });
    });

    if let Some(note) = notice {
        ui.label(egui::RichText::new(note).small().color(WARN_TEXT_COLOR));
    }

    if ui
        .small_button("Done")
        .on_hover_text("Exit Measure mode (Esc)")
        .clicked()
    {
        actions.push(ModePillAction::Measure(MeasureAction::Close));
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SwipePillKind {
    Layers,
    Dates,
}

fn show_swipe_pill_contents(
    ui: &mut egui::Ui,
    mode: &SwipeHudMode,
    layers: &[LayerListEntry],
    primary_temporal_layer: Option<LayerId>,
    avail_w: f32,
    actions: &mut Vec<ModePillAction>,
) {
    let cur_kind = match mode {
        SwipeHudMode::BetweenLayers { .. } => SwipePillKind::Layers,
        SwipeHudMode::IntraLayerEpochs { .. } => SwipePillKind::Dates,
    };

    if let Some(temporal_id) = primary_temporal_layer {
        if let Some(next_kind) = segmented_control(
            ui,
            cur_kind,
            &[
                (SwipePillKind::Layers, "Layers"),
                (SwipePillKind::Dates, "Dates A↔B"),
            ],
        ) {
            match next_kind {
                SwipePillKind::Layers => {
                    actions.push(ModePillAction::Swipe(SwipeHudAction::SwitchToBetweenLayers));
                }
                SwipePillKind::Dates => {
                    actions.push(ModePillAction::Swipe(
                        SwipeHudAction::SwitchToIntraLayerEpochs(temporal_id),
                    ));
                }
            }
        }
        ui.separator();
    }

    match mode {
        SwipeHudMode::BetweenLayers { left, right } => {
            let combo_w = ((avail_w - 280.0) * 0.5).clamp(78.0, 136.0);
            ui.label(egui::RichText::new("L:").small().color(theme::TEXT_MUTED));
            if let Some(a) = show_swipe_side_combo(
                ui,
                "swipe_pill_left_combo",
                combo_w,
                *left,
                layers,
                SwipeHudAction::SetLeft,
            ) {
                actions.push(ModePillAction::Swipe(a));
            }
            if ui
                .small_button("⇄")
                .on_hover_text("Swap Left and Right layers")
                .clicked()
            {
                actions.push(ModePillAction::Swipe(SwipeHudAction::Swap));
            }
            ui.label(egui::RichText::new("R:").small().color(theme::TEXT_MUTED));
            if let Some(a) = show_swipe_side_combo(
                ui,
                "swipe_pill_right_combo",
                combo_w,
                *right,
                layers,
                SwipeHudAction::SetRight,
            ) {
                actions.push(ModePillAction::Swipe(a));
            }
        }
        SwipeHudMode::IntraLayerEpochs {
            layer_name,
            left_label,
            right_label,
            ..
        } => {
            if avail_w >= 460.0 {
                ui.label(
                    egui::RichText::new(truncate_badge_label(layer_name, 16))
                        .small()
                        .strong()
                        .color(theme::TEXT_PRIMARY),
                );
                ui.separator();
            }
            ui.label(
                egui::RichText::new(format!("L: {}", truncate_badge_label(left_label, 14)))
                    .small()
                    .monospace()
                    .color(theme::TEXT_PRIMARY),
            );
            if ui
                .small_button("⇄")
                .on_hover_text("Swap Epoch A and Epoch B sides")
                .clicked()
            {
                actions.push(ModePillAction::Swipe(SwipeHudAction::Swap));
            }
            ui.label(
                egui::RichText::new(format!("R: {}", truncate_badge_label(right_label, 14)))
                    .small()
                    .monospace()
                    .color(theme::TEXT_PRIMARY),
            );
            if ui
                .small_button("vs Basemap")
                .on_hover_text("Switch to layer-vs-basemap swipe")
                .clicked()
            {
                actions.push(ModePillAction::Swipe(SwipeHudAction::SwitchToBetweenLayers));
            }
        }
    }

    if ui
        .small_button("Done")
        .on_hover_text("Exit Swipe mode (Esc)")
        .clicked()
    {
        actions.push(ModePillAction::Swipe(SwipeHudAction::Close));
    }
}

fn format_compact_edit_metrics(summary: &VectorEditorSummary) -> Option<(String, String)> {
    let m = summary.live_metrics?;
    let short = if let Some(area_m2) = m.geodesic_area_m2 {
        format::format_area_m2(area_m2)
    } else if let Some(len_m) = m.geodesic_length_m {
        format::format_distance_m(len_m)
    } else if let Some(pt) = m.point_coords {
        format::format_lat_lon(pt.lat, pt.lon)
    } else {
        format!("{} pts", m.vertex_count)
    };
    let mut tip = format!("{} ({} vertices)", m.geometry_kind, m.vertex_count);
    if let (Some(a), Some(p)) = (m.geodesic_area_m2, m.geodesic_perimeter_m) {
        tip.push_str(&format!(
            "\nGeodesic: {} · Perim {}",
            format::format_area_m2(a),
            format::format_distance_m(p)
        ));
    }
    if let (Some(a), Some(p)) = (m.planar_area_m2, m.planar_perimeter_m) {
        tip.push_str(&format!(
            "\nPlanar ({}): {} · Perim {}",
            summary.source_crs_label,
            format::format_area_m2(a),
            format::format_distance_m(p)
        ));
    }
    if let Some(len) = m.geodesic_length_m {
        tip.push_str(&format!("\nLength: {}", format::format_distance_m(len)));
    }
    Some((short, tip))
}

fn show_edit_vector_pill_contents(
    ui: &mut egui::Ui,
    summary: &VectorEditorSummary,
    vector_layers: &[VectorLayerSummary],
    attributes_open: bool,
    actions: &mut Vec<ModePillAction>,
) {
    // 1. Target layer combo + New Layer.
    let selected_text = if summary.target_layer_name.is_empty() {
        "(none)".to_owned()
    } else {
        let base = truncate_badge_label(&summary.target_layer_name, 14);
        if summary.is_dirty {
            format!("{base} ●")
        } else {
            base
        }
    };
    egui::ComboBox::from_id_salt("edit_pill_target_layer")
        .selected_text(selected_text)
        .width(116.0)
        .show_ui(ui, |ui| {
            for layer in vector_layers.iter().rev() {
                let is_cur = summary.target_layer_id == Some(layer.id);
                let lbl = if layer.is_dirty {
                    format!("{} ● ({})", layer.name, layer.feature_count)
                } else {
                    format!("{} ({})", layer.name, layer.feature_count)
                };
                if ui.selectable_label(is_cur, lbl).clicked() && !is_cur {
                    actions.push(ModePillAction::Edit(VectorEditorAction::StartEditingLayer(
                        layer.id,
                    )));
                }
            }
        });
    if ui
        .small_button("+ New")
        .on_hover_text("Create a new empty editable boundary layer (WGS 84)")
        .clicked()
    {
        actions.push(ModePillAction::Edit(VectorEditorAction::StartNewLayer));
    }

    ui.separator();

    // 2. Sub-tools: Select | Polygon | Line | Point.
    if let Some(next_tool) = segmented_control(
        ui,
        summary.tool,
        &[
            (VectorEditTool::SelectAndEdit, "Select"),
            (VectorEditTool::DrawPolygon, "Polygon"),
            (VectorEditTool::DrawLine, "Line"),
            (VectorEditTool::DrawPoint, "Point"),
        ],
    ) {
        actions.push(ModePillAction::Edit(VectorEditorAction::SetTool(next_tool)));
    }

    ui.separator();

    // 3. Undo / Redo.
    if ui
        .add_enabled(summary.can_undo, egui::Button::new("Undo").small())
        .on_hover_text("Undo (Ctrl+Z)")
        .clicked()
    {
        actions.push(ModePillAction::Edit(VectorEditorAction::Undo));
    }
    if ui
        .add_enabled(summary.can_redo, egui::Button::new("Redo").small())
        .on_hover_text("Redo (Ctrl+Y)")
        .clicked()
    {
        actions.push(ModePillAction::Edit(VectorEditorAction::Redo));
    }

    // 4. Draft Finish / Cancel when drafting Polygon/Line.
    if matches!(
        summary.tool,
        VectorEditTool::DrawPolygon | VectorEditTool::DrawLine
    ) && summary.draft_vertex_count > 0
    {
        if summary.can_finish_draft {
            if primary_button(ui, "Finish")
                .on_hover_text("Finish draft (Enter or double-click on globe)")
                .clicked()
            {
                actions.push(ModePillAction::Edit(VectorEditorAction::FinishDraft));
            }
        } else {
            ui.label(
                egui::RichText::new(format!("{} pts", summary.draft_vertex_count))
                    .small()
                    .monospace()
                    .color(theme::TEXT_MUTED),
            );
        }
        if ui
            .small_button("Cancel")
            .on_hover_text("Discard current draft vertices (Esc)")
            .clicked()
        {
            actions.push(ModePillAction::Edit(VectorEditorAction::CancelDraft));
        }
    }

    // 5. Live area/length readout.
    if let Some((short, tip)) = format_compact_edit_metrics(summary) {
        ui.separator();
        ui.label(
            egui::RichText::new(short)
                .small()
                .monospace()
                .strong()
                .color(theme::TEXT_PRIMARY),
        )
        .on_hover_text(tip);
    }

    if let Some(notice) = summary.notice.as_deref() {
        ui.separator();
        ui.scope(|ui| {
            ui.set_max_width(180.0);
            ui.add(
                egui::Label::new(egui::RichText::new(notice).small().color(WARN_TEXT_COLOR))
                    .truncate(),
            )
            .on_hover_text(notice);
        });
    }

    ui.separator();

    // 6. Attributes drawer toggle.
    if ui
        .selectable_label(attributes_open, egui::RichText::new("Attributes").small())
        .on_hover_text("Show or hide Feature Properties & Attributes card")
        .clicked()
    {
        actions.push(ModePillAction::ToggleEditAttributes);
    }

    // 7. Save ▾ dropdown (In-place / .gpkg / .geojson / Promote to Analytics / STAC AOI).
    let save_lbl = if summary.is_dirty {
        egui::RichText::new("Save ● ▾")
            .small()
            .strong()
            .color(WARN_TEXT_COLOR)
    } else {
        egui::RichText::new("Save ▾").small()
    };
    ui.menu_button(save_lbl, |ui| {
        match &summary.save_policy {
            EditSavePolicy::InPlaceAllowed { format, .. } => {
                if ui
                    .add_enabled(
                        summary.is_dirty,
                        egui::Button::new(format!("Save ({})", format.label())),
                    )
                    .clicked()
                {
                    actions.push(ModePillAction::Edit(VectorEditorAction::SaveInPlace));
                    ui.close();
                }
            }
            EditSavePolicy::RequireSaveAs { reason } => {
                ui.colored_label(WARN_TEXT_COLOR, egui::RichText::new(reason).small());
            }
        }
        if ui.button("Save As GeoPackage (.gpkg)…").clicked() {
            actions.push(ModePillAction::Edit(VectorEditorAction::SaveAsGeoPackage));
            ui.close();
        }
        if ui.button("Save As GeoJSON (.geojson)…").clicked() {
            actions.push(ModePillAction::Edit(VectorEditorAction::SaveAsGeoJson));
            ui.close();
        }
        if summary.has_polygons
            && let Some(target_id) = summary.target_layer_id
        {
            ui.separator();
            if ui.button("Use in Zonal Analytics").clicked() {
                actions.push(ModePillAction::Edit(VectorEditorAction::Workspace(
                    WorkspaceCommand::AnalyzeVectorAoi(target_id),
                )));
                ui.close();
            }
            if ui.button("Use as STAC AOI").clicked() {
                actions.push(ModePillAction::Edit(VectorEditorAction::Workspace(
                    WorkspaceCommand::UseVectorAsStacAoi(target_id),
                )));
                ui.close();
            }
        }
    });

    // 8. Done.
    if ui
        .small_button("Done")
        .on_hover_text("Exit Draw / Edit mode (Esc)")
        .clicked()
    {
        actions.push(ModePillAction::Edit(VectorEditorAction::StopEditing));
    }
}

/// Render the Unified Top-Center Mode Pill (`Order::Background` +
/// `.interactable(true)`) centered inside `safe_rect` at
/// `y = viewport_rect.top() + 54.0` (clamped left of the right-edge Control
/// Column). Returns `(actions, pill_rect)`.
pub(crate) fn show_mode_pill(
    ctx: &egui::Context,
    viewport_rect: egui::Rect,
    safe_rect: egui::Rect,
    mode: ActiveModePill<'_>,
) -> (Vec<ModePillAction>, egui::Rect) {
    let mut actions = Vec::new();
    let min_left = safe_rect.left() + 8.0;
    let max_right = (safe_rect.right() - 8.0).max(min_left + 180.0);
    let avail_w = (max_right - min_left).max(180.0);
    let center_x = (min_left + max_right) * 0.5;
    let anchor_y = viewport_rect.top() + TOP_CHROME_OFFSET_PT;
    let constrain_rect = egui::Rect::from_min_max(
        egui::pos2(min_left, viewport_rect.top() + TOP_CHROME_OFFSET_PT),
        egui::pos2(max_right, viewport_rect.bottom() - 8.0),
    );

    let area_resp = egui::Area::new(egui::Id::unique("unified_top_center_mode_pill"))
        .order(egui::Order::Background)
        .pivot(egui::Align2::CENTER_TOP)
        .fixed_pos(egui::pos2(center_x, anchor_y))
        .constrain_to(constrain_rect)
        .interactable(true)
        .show(ctx, |ui| {
            ui.set_max_width(avail_w);
            floating_pill_frame()
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 5.0;
                        match mode {
                            ActiveModePill::Measure { summary, notice } => {
                                show_measure_pill_contents(ui, summary, notice, &mut actions);
                            }
                            ActiveModePill::Swipe {
                                mode,
                                layers,
                                primary_temporal_layer,
                            } => {
                                show_swipe_pill_contents(
                                    ui,
                                    mode,
                                    layers,
                                    primary_temporal_layer,
                                    avail_w,
                                    &mut actions,
                                );
                            }
                            ActiveModePill::EditVector {
                                summary,
                                vector_layers,
                                attributes_open,
                            } => {
                                show_edit_vector_pill_contents(
                                    ui,
                                    summary,
                                    vector_layers,
                                    attributes_open,
                                    &mut actions,
                                );
                            }
                            ActiveModePill::DrawAoiBox => {
                                ui.label(
                                    egui::RichText::new(
                                        "Draw STAC Search Box · Drag on globe · Esc to cancel",
                                    )
                                    .small()
                                    .strong()
                                    .color(theme::TEXT_PRIMARY),
                                );
                                if ui.small_button("Cancel").clicked() {
                                    actions.push(ModePillAction::CancelDrawAoiBox);
                                }
                            }
                        }
                    });
                })
                .response
                .rect
        });

    (actions, area_resp.inner)
}

/// Paint a subtle translucent drop-target ring inside `safe_rect` whenever the
/// user drags OS files over the VeldMap window.
pub(crate) fn paint_file_drop_overlay(ctx: &egui::Context, safe_rect: egui::Rect) {
    let hovered = ctx.input(|i| !i.raw.hovered_files.is_empty());
    if !hovered || !safe_rect.is_positive() {
        return;
    }
    let painter = ctx.layer_painter(egui::LayerId::new(
        egui::Order::Foreground,
        egui::Id::unique("file_drop_overlay_layer"),
    ));
    let ring = safe_rect.shrink(14.0);
    if ring.is_positive() {
        painter.rect_filled(
            ring,
            12.0,
            egui::Color32::from_rgba_unmultiplied_const(43, 127, 255, 28),
        );
        painter.rect_stroke(
            ring,
            12.0,
            egui::Stroke::new(2.0, theme::ACTIVE_BORDER),
            egui::StrokeKind::Inside,
        );
    }
    let label = "Drop GeoTIFF, GeoJSON, Shapefile, GeoPackage, or .veldmap.json to open";
    let font = egui::FontId::proportional(13.0);
    let galley = painter.layout_no_wrap(label.to_owned(), font, theme::TEXT_PRIMARY);
    let pill_size = galley.size() + egui::vec2(24.0, 14.0);
    let pill_rect = egui::Rect::from_center_size(safe_rect.center(), pill_size);
    theme::paint_glass_card(&painter, pill_rect, theme::RADIUS_CARD);
    painter.galley(
        pill_rect.min + egui::vec2(12.0, 7.0),
        galley,
        egui::Color32::WHITE,
    );
}

#[cfg(test)]
mod tests {
    use eframe::egui;

    use crate::measure::{MeasureMode, MeasureSummary};
    use crate::ui::hud::SwipeHudMode;
    use crate::ui::test_harness::{
        HeadlessUiHarness, VIEWPORT_DESKTOP, VIEWPORT_NARROW, assert_finite_panel_rect,
        output_contains_text,
    };

    use super::*;

    #[test]
    fn narrow_viewport_auto_collapse_triggers_at_1024_and_allows_both_at_1280() {
        let mut collapse = PanelAutoCollapseState::default();
        let mut left = true;
        let mut right = false;

        // 1280×800: opening Inspector keeps both open (`1280 >= 1180`).
        assert!(!collapse.reconcile(1280.0, &mut left, &mut right));
        right = true;
        assert!(!collapse.reconcile(1280.0, &mut left, &mut right));
        assert!(left && right);

        // Crossing down to 1024×700 (`1024 < 1180`) auto-collapses the older panel (Left).
        assert!(collapse.reconcile(1024.0, &mut left, &mut right));
        assert!(!left && right);

        // Re-opening Left at 1024 auto-collapses Right.
        left = true;
        assert!(collapse.reconcile(1024.0, &mut left, &mut right));
        assert!(left && !right);
    }

    #[test]
    fn safe_viewport_insets_clamps_cleanly_on_tiny_viewports() {
        let vp = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 776.0));
        let insets = SafeViewportInsets {
            left: 294.0,
            right: 58.0,
            top: 54.0,
            bottom: 0.0,
        };
        let safe = insets.safe_rect(vp);
        assert_eq!(safe.left(), 294.0);
        assert_eq!(safe.right(), 1222.0);
        assert_eq!(safe.top(), 54.0);
        assert_eq!(safe.bottom(), 776.0);

        let tiny = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(100.0, 40.0));
        let tiny_safe = insets.safe_rect(tiny);
        assert!(tiny_safe.left() <= tiny_safe.right());
        assert!(tiny_safe.top() <= tiny_safe.bottom());
    }

    #[test]
    fn right_control_column_and_mode_pills_render_cleanly_at_desktop_and_narrow() {
        for viewport in [VIEWPORT_DESKTOP, VIEWPORT_NARROW] {
            let mut harness = HeadlessUiHarness::new(viewport);
            let vp = egui::Rect::from_min_size(egui::Pos2::ZERO, viewport);
            let safe = SafeViewportInsets {
                left: 0.0,
                right: 58.0,
                top: 54.0,
                bottom: 0.0,
            }
            .safe_rect(vp);

            let col = harness.run_two_frames(|ui| {
                show_right_control_column(
                    ui.ctx(),
                    vp,
                    vp.right(),
                    RightColumnInputs {
                        heading_deg: 24.5,
                        active_tool: ToolRailMode::Select,
                        swipe_enabled: true,
                        has_unsaved_edits: false,
                    },
                )
            });
            assert_eq!(col.value.1.len(), 2);
            for rect in &col.value.1 {
                assert_finite_panel_rect(*rect, viewport);
            }
            assert!(output_contains_text(&col.output.shapes, "N"));

            // Measure mode pill.
            let measure = harness.run_two_frames(|ui| {
                show_mode_pill(
                    ui.ctx(),
                    vp,
                    safe,
                    ActiveModePill::Measure {
                        summary: MeasureSummary {
                            active: true,
                            mode: MeasureMode::Distance,
                            point_count: 2,
                            metrics: None,
                        },
                        notice: None,
                    },
                )
            });
            assert_finite_panel_rect(measure.value.1, viewport);
            assert!(output_contains_text(&measure.output.shapes, "Distance"));
            assert!(output_contains_text(&measure.output.shapes, "Done"));

            // Swipe mode pill (IntraLayerEpochs with Layers | Dates A↔B switch).
            let lid = LayerId::from_raw_for_test(1);
            let swipe_mode = SwipeHudMode::IntraLayerEpochs {
                layer_name: "Sentinel-2 L2A".to_owned(),
                left_label: "2024-06-01".to_owned(),
                right_label: "2024-07-01".to_owned(),
            };
            let swipe = harness.run_two_frames(|ui| {
                show_mode_pill(
                    ui.ctx(),
                    vp,
                    safe,
                    ActiveModePill::Swipe {
                        mode: &swipe_mode,
                        layers: &[],
                        primary_temporal_layer: Some(lid),
                    },
                )
            });
            assert_finite_panel_rect(swipe.value.1, viewport);
            assert!(output_contains_text(&swipe.output.shapes, "Dates A↔B"));
            assert!(output_contains_text(&swipe.output.shapes, "vs Basemap"));

            // Draw STAC Box mode pill.
            let aoi = harness.run_two_frames(|ui| {
                show_mode_pill(ui.ctx(), vp, safe, ActiveModePill::DrawAoiBox)
            });
            assert_finite_panel_rect(aoi.value.1, viewport);
            assert!(output_contains_text(
                &aoi.output.shapes,
                "Draw STAC Search Box"
            ));
        }
    }
}
