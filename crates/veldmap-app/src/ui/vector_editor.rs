//! Presentation-only floating Boundary Editor window and Unsaved Changes
//! confirmation modal driven strictly by plain DTOs ([`VectorEditorSummary`]
//! and [`UnsavedChangesPrompt`]).
//!
//! Strictly action-only: zero references to `VectorEditSession`,
//! `VectorManager`, `veldmap_storage`, or OS I/O.

use eframe::egui;
use veldmap_core::geo::{AttributeType, AttributeValue, PlanarAreaWarning};

use crate::format;
use crate::vectors::{
    EditSavePolicy, VectorEditTool, VectorEditorSummary, VectorLayerId, VectorLayerSummary,
};

use super::{ERROR_TEXT_COLOR, WARN_TEXT_COLOR, WorkspaceCommand};

/// Plain presentation DTO for the unsaved-changes confirmation modal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct UnsavedChangesPrompt {
    pub(crate) title: String,
    pub(crate) action_label: String,
    pub(crate) dirty_layer_names: Vec<String>,
}

/// User action emitted by the floating Boundary Editor window.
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

/// Transient text-edit buffer state for the Boundary Editor UI (kept strictly
/// presentation-side so typing never pushes per-keystroke Undo snapshots).
#[derive(Clone, Debug, Default)]
pub(crate) struct VectorEditorUiState {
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

/// Render the floating Boundary Editor window when `summary.active` is `true`,
/// returning emitted actions and the window rect (if painted).
pub(crate) fn show_vector_editor_window(
    ctx: &egui::Context,
    summary: &VectorEditorSummary,
    vector_layers: &[VectorLayerSummary],
    state: &mut VectorEditorUiState,
) -> (Vec<VectorEditorAction>, Option<egui::Rect>) {
    if !summary.active {
        return (Vec::new(), None);
    }
    state.sync_if_needed(summary);

    let mut actions = Vec::new();
    let mut open = true;
    let title = if summary.is_dirty {
        "Boundary Editor (Unsaved ●)"
    } else {
        "Boundary Editor"
    };

    let resp = egui::Window::new(title)
        .id(egui::Id::unique("vector_boundary_editor_window"))
        .open(&mut open)
        .resizable(true)
        .default_width(340.0)
        .max_width(420.0)
        .show(ctx, |ui| {
            // 1. Target layer picker + New Layer button.
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("Layer:").small());
                let selected_text = if summary.target_layer_name.is_empty() {
                    "(none)".to_owned()
                } else if summary.is_dirty {
                    format!("{} ●", summary.target_layer_name)
                } else {
                    summary.target_layer_name.clone()
                };
                egui::ComboBox::from_id_salt("vec_editor_target_layer")
                    .selected_text(selected_text)
                    .width(175.0)
                    .show_ui(ui, |ui| {
                        for layer in vector_layers.iter().rev() {
                            let is_cur = summary.target_layer_id == Some(layer.id);
                            let lbl = if layer.is_dirty {
                                format!("{} ● ({})", layer.name, layer.feature_count)
                            } else {
                                format!("{} ({})", layer.name, layer.feature_count)
                            };
                            if ui.selectable_label(is_cur, lbl).clicked() && !is_cur {
                                actions.push(VectorEditorAction::StartEditingLayer(layer.id));
                            }
                        }
                    });
                if ui
                    .small_button("+ New")
                    .on_hover_text("Create a new empty editable boundary layer (WGS 84)")
                    .clicked()
                {
                    actions.push(VectorEditorAction::StartNewLayer);
                }
            });

            ui.weak(
                egui::RichText::new(format!(
                    "CRS: {} · {} features",
                    summary.source_crs_label, summary.feature_count
                ))
                .small(),
            );
            ui.separator();

            // 2. Geometry authoring sub-tools.
            ui.horizontal_wrapped(|ui| {
                for tool in [
                    VectorEditTool::SelectAndEdit,
                    VectorEditTool::DrawPolygon,
                    VectorEditTool::DrawLine,
                    VectorEditTool::DrawPoint,
                ] {
                    if ui
                        .selectable_label(summary.tool == tool, tool.label())
                        .clicked()
                        && summary.tool != tool
                    {
                        actions.push(VectorEditorAction::SetTool(tool));
                    }
                }
            });

            let hint = match summary.tool {
                VectorEditTool::SelectAndEdit => {
                    "Click a feature to select; drag vertices, click + midpoints to insert, off-handle drags orbit globe."
                }
                VectorEditTool::DrawPolygon => {
                    "Click globe to place polygon vertices, then click Finish (or press Enter)."
                }
                VectorEditTool::DrawLine => {
                    "Click globe to place polyline vertices, then click Finish (or press Enter)."
                }
                VectorEditTool::DrawPoint => "Click globe to place a point feature.",
            };
            ui.weak(egui::RichText::new(hint).small());

            // Draft actions (DrawPolygon / DrawLine).
            if matches!(
                summary.tool,
                VectorEditTool::DrawPolygon | VectorEditTool::DrawLine
            ) {
                ui.horizontal(|ui| {
                    ui.monospace(format!("Draft vertices: {}", summary.draft_vertex_count));
                    if ui
                        .add_enabled(summary.can_finish_draft, egui::Button::new("Finish"))
                        .clicked()
                    {
                        actions.push(VectorEditorAction::FinishDraft);
                    }
                    if ui
                        .add_enabled(summary.draft_vertex_count > 0, egui::Button::new("Cancel"))
                        .clicked()
                    {
                        actions.push(VectorEditorAction::CancelDraft);
                    }
                });
            }

            // 3. Undo / Redo / Vertex & Feature Delete bar.
            ui.horizontal_wrapped(|ui| {
                if ui
                    .add_enabled(summary.can_undo, egui::Button::new("Undo").small())
                    .clicked()
                {
                    actions.push(VectorEditorAction::Undo);
                }
                if ui
                    .add_enabled(summary.can_redo, egui::Button::new("Redo").small())
                    .clicked()
                {
                    actions.push(VectorEditorAction::Redo);
                }
                if summary.tool == VectorEditTool::SelectAndEdit {
                    if ui
                        .add_enabled(
                            summary.can_delete_selected_vertex,
                            egui::Button::new("Delete Vertex").small(),
                        )
                        .on_hover_text("Delete the selected vertex (or press Delete/Backspace)")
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
                }
            });

            // 4. Live Karney + Planar metrics.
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
                    ui.monospace(format!(
                        "Geodesic: {} · Perim {}",
                        format::format_area_m2(area_m2),
                        format::format_distance_m(perim_m)
                    ));
                }
                if let (Some(p_area), Some(p_perim)) = (m.planar_area_m2, m.planar_perimeter_m) {
                    let line = format!(
                        "Planar:   {} · Perim {}",
                        format::format_area_m2(p_area),
                        format::format_distance_m(p_perim)
                    );
                    if m.planar_warning == Some(PlanarAreaWarning::WebMercatorDistortion) {
                        ui.colored_label(WARN_TEXT_COLOR, egui::RichText::new(line).monospace());
                        super::widgets::show_web_mercator_area_warning(ui);
                    } else {
                        ui.monospace(line);
                    }
                }
                if let Some(len_m) = m.geodesic_length_m {
                    ui.monospace(format!("Geodesic Length: {}", format::format_distance_m(len_m)));
                }
                if let Some(p_len_m) = m.planar_length_m {
                    ui.monospace(format!("Planar Length:   {}", format::format_distance_m(p_len_m)));
                }
                if let Some(pt) = m.point_coords {
                    ui.monospace(format!(
                        "WGS84: {}",
                        format::format_lat_lon(pt.lat, pt.lon)
                    ));
                }
            }

            // 5. Simple Attribute Editor for the selected feature.
            if let Some(row) = summary.selected_row {
                ui.separator();
                ui.horizontal(|ui| {
                    let id_lbl = summary
                        .selected_feature_id
                        .as_deref()
                        .unwrap_or("feature");
                    ui.label(
                        egui::RichText::new(format!("Attributes · #{row} ({id_lbl})"))
                            .small()
                            .strong(),
                    );
                    if ui.small_button("+ Field").clicked() {
                        state.show_add_col = !state.show_add_col;
                    }
                });

                if state.show_add_col {
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut state.new_col_name)
                                .desired_width(110.0)
                                .hint_text("field_name"),
                        );
                        let chosen = state.new_col_type.get_or_insert(AttributeType::Text);
                        egui::ComboBox::from_id_salt("vec_editor_new_col_ty")
                            .selected_text(attr_type_label(*chosen))
                            .width(76.0)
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
                    .id_salt("vec_editor_attrs_scroll")
                    .max_height(130.0)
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
                                            egui::TextEdit::singleline(draft).desired_width(150.0),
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
            }

            // 6. Save (.gpkg / .geojson) + Promotion to Zonal Analytics / STAC AOI.
            ui.separator();
            match &summary.save_policy {
                EditSavePolicy::InPlaceAllowed { format, .. } => {
                    ui.horizontal_wrapped(|ui| {
                        if ui
                            .add_enabled(
                                summary.is_dirty,
                                egui::Button::new(format!("Save ({})", format.label())),
                            )
                            .clicked()
                        {
                            actions.push(VectorEditorAction::SaveInPlace);
                        }
                        if ui.button("Save As .gpkg…").clicked() {
                            actions.push(VectorEditorAction::SaveAsGeoPackage);
                        }
                        if ui.button("Save As .geojson…").clicked() {
                            actions.push(VectorEditorAction::SaveAsGeoJson);
                        }
                    });
                }
                EditSavePolicy::RequireSaveAs { reason } => {
                    ui.colored_label(WARN_TEXT_COLOR, egui::RichText::new(reason).small());
                    ui.horizontal_wrapped(|ui| {
                        if ui.button("Save As .gpkg…").clicked() {
                            actions.push(VectorEditorAction::SaveAsGeoPackage);
                        }
                        if ui.button("Save As .geojson…").clicked() {
                            actions.push(VectorEditorAction::SaveAsGeoJson);
                        }
                    });
                }
            }

            if summary.has_polygons
                && let Some(target_id) = summary.target_layer_id
            {
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .small_button("Use in Zonal Analytics")
                        .on_hover_text(
                            "Promote this editable polygon layer directly into Right Context Drawer Zonal Analytics",
                        )
                        .clicked()
                    {
                        actions.push(VectorEditorAction::Workspace(
                            WorkspaceCommand::AnalyzeVectorAoi(target_id),
                        ));
                    }
                    if ui
                        .small_button("Use as STAC AOI")
                        .on_hover_text("Use this polygon layer as the Cloud / STAC search AOI")
                        .clicked()
                    {
                        actions.push(VectorEditorAction::Workspace(
                            WorkspaceCommand::UseVectorAsStacAoi(target_id),
                        ));
                    }
                });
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
        actions.push(VectorEditorAction::StopEditing);
    }
    (actions, resp.map(|r| r.response.rect))
}

/// Render the Unsaved Changes confirmation modal when `CloseGuard` intercepts
/// window close, Site switching, project loading, or dirty vector removal.
pub(crate) fn show_unsaved_changes_modal(
    ctx: &egui::Context,
    prompt: &UnsavedChangesPrompt,
) -> (Option<UnsavedPromptAction>, Option<egui::Rect>) {
    let mut action = None;
    let resp = egui::Window::new(&prompt.title)
        .id(egui::Id::unique("unsaved_boundary_changes_modal"))
        .collapsible(false)
        .resizable(false)
        .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
        .default_width(360.0)
        .show(ctx, |ui| {
            ui.label("The following vector boundary layers have unsaved edits:");
            ui.add_space(4.0);
            for name in &prompt.dirty_layer_names {
                ui.strong(format!("• {name}"));
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.button("Save…").clicked() {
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
    (action, resp.map(|r| r.response.rect))
}

#[cfg(test)]
#[path = "vector_editor_tests.rs"]
mod tests;
