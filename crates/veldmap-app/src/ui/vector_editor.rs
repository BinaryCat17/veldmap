//! Presentation-only anchored right-side **Feature Properties** card (`280 pt`,
//! `Order::Middle`, paired with the Draw / Edit Mode Pill in `ui/shell.rs`) and
//! blocking **`egui::Modal` Unsaved Changes confirmation** (`Order::Foreground`
//! with dimmed backdrop).
//!
//! Strictly action-only: zero references to `VectorEditSession`,
//! `VectorManager`, `veldmap_storage`, or OS I/O.

use eframe::egui;
use veldmap_core::geo::{AttributeType, AttributeValue, PlanarAreaWarning};

use crate::format;
use crate::vectors::{EditSavePolicy, VectorEditTool, VectorEditorSummary, VectorLayerId};

use super::theme;
use super::widgets::primary_button;
use super::{ERROR_TEXT_COLOR, WARN_TEXT_COLOR, WorkspaceCommand};

const FEATURE_PROPERTIES_WIDTH_PT: f32 = 280.0;

/// Plain presentation DTO for the unsaved-changes confirmation modal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct UnsavedChangesPrompt {
    pub(crate) title: String,
    pub(crate) action_label: String,
    pub(crate) dirty_layer_names: Vec<String>,
}

/// User action emitted by the Draw / Edit Mode Pill and Feature Properties card.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum VectorEditorAction {
    Workspace(WorkspaceCommand),
    StartNewLayer,
    StartEditingLayer(VectorLayerId),
    StopEditing,
    SetTool(VectorEditTool),
    FinishDraft,
    CancelDraft,
    DeleteSelectedFeature,
    DeleteSelectedVertex,
    Undo,
    Redo,
    SetFeatureName(String),
    SetAttribute {
        column: String,
        value: AttributeValue,
    },
    AddColumn {
        name: String,
        data_type: AttributeType,
    },
    SaveInPlace,
    SaveAsGeoPackage,
    SaveAsGeoJson,
}

/// User action emitted by the Unsaved Changes confirmation modal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UnsavedPromptAction {
    Save,
    Discard,
    Cancel,
}

/// Transient text-edit buffer state for the Feature Properties card (kept
/// strictly presentation-side so typing never pushes per-keystroke Undo
/// snapshots).
#[derive(Clone, Debug, Default)]
pub(crate) struct VectorEditorUiState {
    pub(crate) attributes_open: bool,
    synced_key: Option<(VectorLayerId, Option<usize>)>,
    name_draft: String,
    attr_drafts: Vec<(String, String)>,
    new_col_name: String,
    new_col_type: Option<AttributeType>,
    show_add_col: bool,
}

impl VectorEditorUiState {
    fn sync_if_needed(&mut self, summary: &VectorEditorSummary) {
        let key = summary.target_layer_id.map(|id| (id, summary.selected_row));
        if self.synced_key != key {
            self.synced_key = key;
            self.name_draft = summary.selected_feature_name.clone();
            self.attr_drafts = summary
                .selected_attributes
                .iter()
                .map(|f| (f.name.clone(), attribute_to_edit_string(&f.value)))
                .collect();
        } else if self.attr_drafts.len() != summary.selected_attributes.len() {
            self.attr_drafts = summary
                .selected_attributes
                .iter()
                .map(|f| (f.name.clone(), attribute_to_edit_string(&f.value)))
                .collect();
        }
    }

    pub(crate) fn invalidate_drafts(&mut self) {
        self.synced_key = None;
    }
}

fn attribute_to_edit_string(v: &AttributeValue) -> String {
    match v {
        AttributeValue::Null => String::new(),
        AttributeValue::Bool(b) => b.to_string(),
        AttributeValue::Int(i) => i.to_string(),
        AttributeValue::Float(f) => f.to_string(),
        AttributeValue::Text(s) | AttributeValue::Date(s) | AttributeValue::DateTime(s) => {
            s.clone()
        }
    }
}

fn parse_attribute_edit(raw: &str, data_type: AttributeType) -> AttributeValue {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return AttributeValue::Null;
    }
    match data_type {
        AttributeType::Bool => match trimmed.to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "t" => AttributeValue::Bool(true),
            "false" | "0" | "no" | "f" => AttributeValue::Bool(false),
            _ => AttributeValue::Null,
        },
        AttributeType::Int => trimmed
            .parse::<i64>()
            .map_or(AttributeValue::Null, AttributeValue::Int),
        AttributeType::Float => trimmed
            .parse::<f64>()
            .ok()
            .filter(|f| f.is_finite())
            .map_or(AttributeValue::Null, AttributeValue::Float),
        AttributeType::Text => AttributeValue::Text(trimmed.to_owned()),
        AttributeType::Date => AttributeValue::Date(trimmed.to_owned()),
        AttributeType::DateTime => AttributeValue::DateTime(trimmed.to_owned()),
    }
}

const fn attr_type_label(ty: AttributeType) -> &'static str {
    match ty {
        AttributeType::Text => "Text",
        AttributeType::Int => "Integer",
        AttributeType::Float => "Float",
        AttributeType::Bool => "Bool",
        AttributeType::Date => "Date",
        AttributeType::DateTime => "DateTime",
    }
}

/// Render the compact anchored right-side **Feature Properties** card (`280 pt`,
/// `Order::Middle`, clamped inside `safe_rect`) when `summary.active` and
/// `state.attributes_open` are both `true`.
pub(crate) fn show_feature_properties_card(
    ctx: &egui::Context,
    safe_rect: egui::Rect,
    summary: &VectorEditorSummary,
    state: &mut VectorEditorUiState,
) -> (Vec<VectorEditorAction>, Option<egui::Rect>) {
    if !summary.active || !state.attributes_open {
        return (Vec::new(), None);
    }
    state.sync_if_needed(summary);

    let safe = if safe_rect.is_positive() {
        safe_rect
    } else {
        ctx.content_rect()
    };
    let card_w = FEATURE_PROPERTIES_WIDTH_PT.min((safe.width() - 16.0).max(220.0));
    let card_pos = egui::pos2(
        (safe.right() - card_w - 8.0).max(safe.left() + 8.0),
        safe.top() + 48.0,
    );

    let mut actions = Vec::new();
    let mut open = true;
    let title = if summary.is_dirty {
        "Feature Properties (Unsaved ●)"
    } else {
        "Feature Properties"
    };

    let resp = egui::Window::new(title)
        .id(egui::Id::unique("vector_feature_properties_card"))
        .order(egui::Order::Middle)
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .default_pos(card_pos)
        .constrain_to(safe)
        .fixed_size(egui::vec2(card_w, (safe.height() - 68.0).clamp(200.0, 440.0)))
        .frame(
            egui::Frame::NONE
                .fill(theme::POPUP_MENU_BG)
                .stroke(egui::Stroke::new(1.0, theme::HAIRLINE_BORDER_STRONG))
                .corner_radius(theme::RADIUS_CARD)
                .inner_margin(egui::Margin::same(10)),
        )
        .show(ctx, |ui| {
            ui.label(
                egui::RichText::new(format!(
                    "{} · {} · {} features",
                    summary.target_layer_name, summary.source_crs_label, summary.feature_count
                ))
                .small()
                .color(theme::TEXT_MUTED),
            );

            // Geometry editing actions for selected feature/vertex.
            if summary.tool == VectorEditTool::SelectAndEdit {
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .add_enabled(
                            summary.can_delete_selected_vertex,
                            egui::Button::new("Delete Vertex").small(),
                        )
                        .on_hover_text("Delete the selected vertex (Delete / Backspace)")
                        .clicked()
                    {
                        actions.push(VectorEditorAction::DeleteSelectedVertex);
                    }
                    if ui
                        .add_enabled(
                            summary.selected_row.is_some(),
                            egui::Button::new("Delete Feature").small(),
                        )
                        .clicked()
                    {
                        actions.push(VectorEditorAction::DeleteSelectedFeature);
                    }
                });
            }

            // Live Karney + Planar metrics.
            if let Some(m) = summary.live_metrics {
                ui.separator();
                ui.label(
                    egui::RichText::new(format!(
                        "{} ({} vertices)",
                        m.geometry_kind, m.vertex_count
                    ))
                    .small()
                    .strong(),
                );
                if let (Some(area_m2), Some(perim_m)) = (m.geodesic_area_m2, m.geodesic_perimeter_m)
                {
                    ui.label(
                        egui::RichText::new(format!(
                            "Geodesic: {} · Perim {}",
                            format::format_area_m2(area_m2),
                            format::format_distance_m(perim_m)
                        ))
                        .small()
                        .monospace(),
                    );
                }
                if let (Some(p_area), Some(p_perim)) = (m.planar_area_m2, m.planar_perimeter_m) {
                    let line = format!(
                        "Planar: {} · Perim {}",
                        format::format_area_m2(p_area),
                        format::format_distance_m(p_perim)
                    );
                    if m.planar_warning == Some(PlanarAreaWarning::WebMercatorDistortion) {
                        ui.colored_label(
                            WARN_TEXT_COLOR,
                            egui::RichText::new(line).small().monospace(),
                        );
                        super::widgets::show_web_mercator_area_warning(ui);
                    } else {
                        ui.label(egui::RichText::new(line).small().monospace());
                    }
                }
                if let Some(len_m) = m.geodesic_length_m {
                    ui.label(
                        egui::RichText::new(format!(
                            "Length: {}",
                            format::format_distance_m(len_m)
                        ))
                        .small()
                        .monospace(),
                    );
                }
                if let Some(pt) = m.point_coords {
                    ui.label(
                        egui::RichText::new(format!(
                            "WGS84: {}",
                            format::format_lat_lon(pt.lat, pt.lon)
                        ))
                        .small()
                        .monospace(),
                    );
                }
            }

            // Attribute Editor for the selected feature.
            ui.separator();
            if let Some(row) = summary.selected_row {
                ui.horizontal(|ui| {
                    let id_lbl = summary.selected_feature_id.as_deref().unwrap_or("feature");
                    ui.label(
                        egui::RichText::new(format!("Attributes · #{row} ({id_lbl})"))
                            .small()
                            .strong(),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("+ Field").clicked() {
                            state.show_add_col = !state.show_add_col;
                        }
                    });
                });

                if state.show_add_col {
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut state.new_col_name)
                                .desired_width(96.0)
                                .hint_text("field_name"),
                        );
                        let chosen = state.new_col_type.get_or_insert(AttributeType::Text);
                        egui::ComboBox::from_id_salt("vec_props_new_col_ty")
                            .selected_text(attr_type_label(*chosen))
                            .width(68.0)
                            .show_ui(ui, |ui| {
                                for ty in [
                                    AttributeType::Text,
                                    AttributeType::Int,
                                    AttributeType::Float,
                                    AttributeType::Bool,
                                    AttributeType::Date,
                                ] {
                                    ui.selectable_value(chosen, ty, attr_type_label(ty));
                                }
                            });
                        if ui.small_button("Add").clicked() {
                            let trimmed = state.new_col_name.trim().to_owned();
                            if !trimmed.is_empty() {
                                actions.push(VectorEditorAction::AddColumn {
                                    name: trimmed,
                                    data_type: *chosen,
                                });
                                state.new_col_name.clear();
                                state.show_add_col = false;
                            }
                        }
                    });
                }

                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("Name:").small());
                    let resp = ui.add(
                        egui::TextEdit::singleline(&mut state.name_draft).desired_width(180.0),
                    );
                    if (resp.lost_focus()
                        || ui.input(|i| i.key_pressed(egui::Key::Enter) && resp.has_focus()))
                        && state.name_draft.trim() != summary.selected_feature_name.trim()
                    {
                        actions.push(VectorEditorAction::SetFeatureName(
                            state.name_draft.trim().to_owned(),
                        ));
                    }
                });

                egui::ScrollArea::vertical()
                    .id_salt("vec_props_attrs_scroll")
                    .max_height(140.0)
                    .show(ui, |ui| {
                        for (idx, field) in summary.selected_attributes.iter().enumerate() {
                            if let Some((_, draft)) = state.attr_drafts.get_mut(idx) {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        egui::RichText::new(format!("{}:", field.name))
                                            .small()
                                            .monospace(),
                                    );
                                    if field.data_type == AttributeType::Bool {
                                        let mut checked = field.value.as_bool().unwrap_or(false);
                                        if ui.checkbox(&mut checked, "").changed() {
                                            *draft = checked.to_string();
                                            actions.push(VectorEditorAction::SetAttribute {
                                                column: field.name.clone(),
                                                value: AttributeValue::Bool(checked),
                                            });
                                        }
                                    } else {
                                        let resp = ui.add(
                                            egui::TextEdit::singleline(draft).desired_width(136.0),
                                        );
                                        let commit = resp.lost_focus()
                                            || (resp.has_focus()
                                                && ui.input(|i| i.key_pressed(egui::Key::Enter)));
                                        if commit {
                                            let parsed = parse_attribute_edit(draft, field.data_type);
                                            if parsed != field.value {
                                                actions.push(VectorEditorAction::SetAttribute {
                                                    column: field.name.clone(),
                                                    value: parsed,
                                                });
                                            }
                                        }
                                    }
                                });
                            }
                        }
                    });
            } else {
                ui.label(
                    egui::RichText::new(
                        "Click a feature on the globe in Select mode to inspect or edit its attributes.",
                    )
                    .small()
                    .color(theme::TEXT_MUTED),
                );
            }

            if let EditSavePolicy::RequireSaveAs { reason } = &summary.save_policy {
                ui.separator();
                ui.colored_label(WARN_TEXT_COLOR, egui::RichText::new(reason).small());
            }

            if let Some(note) = &summary.notice {
                ui.separator();
                let color = if note.to_ascii_lowercase().contains("failed")
                    || note.to_ascii_lowercase().contains("cannot")
                    || note.to_ascii_lowercase().contains("refusing")
                {
                    ERROR_TEXT_COLOR
                } else {
                    WARN_TEXT_COLOR
                };
                ui.colored_label(color, egui::RichText::new(note).small());
            }
        });

    if !open {
        state.attributes_open = false;
    }
    (actions, resp.map(|r| r.response.rect))
}

/// Render the blocking Unsaved Changes confirmation modal (`egui::Modal` on
/// `Order::Foreground` with dimmed backdrop) when `CloseGuard` intercepts
/// window close, project loading, or dirty vector removal.
pub(crate) fn show_unsaved_changes_modal(
    ctx: &egui::Context,
    prompt: &UnsavedChangesPrompt,
) -> (Option<UnsavedPromptAction>, Option<egui::Rect>) {
    let mut action = None;
    let modal = egui::Modal::new(egui::Id::unique("unsaved_boundary_changes_modal"))
        .backdrop_color(egui::Color32::from_black_alpha(155))
        .frame(
            egui::Frame::NONE
                .fill(theme::POPUP_MENU_BG)
                .stroke(egui::Stroke::new(1.0, theme::HAIRLINE_BORDER_STRONG))
                .corner_radius(theme::RADIUS_CARD)
                .inner_margin(egui::Margin::same(14)),
        );
    let resp = modal.show(ctx, |ui| {
        ui.set_width(340.0);
        ui.label(
            egui::RichText::new(&prompt.title)
                .strong()
                .color(theme::TEXT_PRIMARY),
        );
        ui.add_space(6.0);
        ui.label(
            egui::RichText::new("The following vector boundary layers have unsaved edits:")
                .small()
                .color(theme::TEXT_MUTED),
        );
        ui.add_space(4.0);
        for name in &prompt.dirty_layer_names {
            ui.strong(format!("• {name}"));
        }
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            if primary_button(ui, "Save…").clicked() {
                action = Some(UnsavedPromptAction::Save);
            }
            if ui.button(&prompt.action_label).clicked() {
                action = Some(UnsavedPromptAction::Discard);
            }
            if ui.button("Cancel").clicked() {
                action = Some(UnsavedPromptAction::Cancel);
            }
        });
    });
    if resp.should_close() && action.is_none() {
        action = Some(UnsavedPromptAction::Cancel);
    }
    (action, Some(resp.response.rect))
}

#[cfg(test)]
#[path = "vector_editor_tests.rs"]
mod tests;
