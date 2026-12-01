//! Multi-format vector overlay card rendering (GeoJSON, GeoPackage, Shapefile,
//! Drawn AOI) with compact collapsible per-feature styling & label controls.

use eframe::egui;

use crate::colormap::ColormapId;
use crate::ui::widgets::{show_opacity_slider, track_response_drag_commit};
use crate::vectors::{
    LABEL_COL_FEATURE_ID, LABEL_COL_FEATURE_NAME, VectorEdit, VectorFillMode, VectorFormatKind,
    VectorLayerSummary,
};

use super::LayerUiAction;

fn fill_mode_label(mode: &VectorFillMode) -> &'static str {
    match mode {
        VectorFillMode::Uniform => "Uniform",
        VectorFillMode::Categorized { .. } => "Categorized",
        VectorFillMode::Graduated { .. } => "Choropleth",
    }
}

fn label_column_display(col: Option<&str>) -> &str {
    match col {
        None => "Off",
        Some(LABEL_COL_FEATURE_ID) => "Feature ID",
        Some(LABEL_COL_FEATURE_NAME) => "Feature Name",
        Some(other) => other,
    }
}

pub(in crate::ui) fn show_style_and_label_controls(
    ui: &mut egui::Ui,
    layer: &VectorLayerSummary,
    actions: &mut Vec<LayerUiAction>,
) {
    let mut style = layer.style.clone();
    let mut changed = false;
    let mut commit_persist = true;

    if layer.has_polygons {
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("Color:").small());
            let current_mode = fill_mode_label(&style.fill_mode);
            egui::ComboBox::from_id_salt(("vec_fill_mode", layer.id))
                .selected_text(current_mode)
                .width(105.0)
                .show_ui(ui, |ui| {
                    if ui
                        .selectable_label(
                            matches!(style.fill_mode, VectorFillMode::Uniform),
                            "Uniform",
                        )
                        .clicked()
                        && !matches!(style.fill_mode, VectorFillMode::Uniform)
                    {
                        style.fill_mode = VectorFillMode::Uniform;
                        changed = true;
                    }
                    if let Some(first_col) = layer.columns.first() {
                        let is_cat = matches!(style.fill_mode, VectorFillMode::Categorized { .. });
                        if ui.selectable_label(is_cat, "Categorized").clicked() && !is_cat {
                            style.fill_mode = VectorFillMode::Categorized {
                                column: first_col.name.clone(),
                                rules: Vec::new(),
                                fallback_rgb: [148, 160, 174],
                                auto_assign: true,
                            };
                            changed = true;
                        }
                    }
                    if let Some(first_num) = layer.columns.iter().find(|c| c.is_numeric) {
                        let is_grad = matches!(style.fill_mode, VectorFillMode::Graduated { .. });
                        if ui.selectable_label(is_grad, "Choropleth").clicked() && !is_grad {
                            style.fill_mode = VectorFillMode::Graduated {
                                column: first_num.name.clone(),
                                colormap: ColormapId::Viridis,
                                invert_colormap: false,
                                min_override: None,
                                max_override: None,
                                nodata_rgb: [148, 160, 174],
                            };
                            changed = true;
                        }
                    }
                });
        });

        match &mut style.fill_mode {
            VectorFillMode::Uniform => {}
            VectorFillMode::Categorized { column, rules, .. } => {
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("Field:").small());
                    egui::ComboBox::from_id_salt(("vec_cat_col", layer.id))
                        .selected_text(column.as_str())
                        .width(130.0)
                        .show_ui(ui, |ui| {
                            for col_info in &layer.columns {
                                if ui
                                    .selectable_label(column == &col_info.name, &col_info.name)
                                    .clicked()
                                    && column != &col_info.name
                                {
                                    *column = col_info.name.clone();
                                    rules.clear();
                                    changed = true;
                                }
                            }
                        });
                });
            }
            VectorFillMode::Graduated {
                column,
                colormap,
                invert_colormap,
                min_override,
                max_override,
                ..
            } => {
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("Field:").small());
                    egui::ComboBox::from_id_salt(("vec_grad_col", layer.id))
                        .selected_text(column.as_str())
                        .width(130.0)
                        .show_ui(ui, |ui| {
                            for col_info in layer.columns.iter().filter(|c| c.is_numeric) {
                                if ui
                                    .selectable_label(column == &col_info.name, &col_info.name)
                                    .clicked()
                                    && column != &col_info.name
                                {
                                    *column = col_info.name.clone();
                                    *min_override = None;
                                    *max_override = None;
                                    changed = true;
                                }
                            }
                        });
                });
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("Ramp:").small());
                    egui::ComboBox::from_id_salt(("vec_grad_cmap", layer.id))
                        .selected_text(colormap.label())
                        .width(120.0)
                        .show_ui(ui, |ui| {
                            for id in ColormapId::ALL {
                                if ui.selectable_label(*colormap == id, id.label()).clicked()
                                    && *colormap != id
                                {
                                    *colormap = id;
                                    changed = true;
                                }
                            }
                        });
                    if ui.checkbox(invert_colormap, "Inv").changed() {
                        changed = true;
                    }
                });
            }
        }
    }

    ui.horizontal(|ui| {
        ui.label(egui::RichText::new("Labels:").small());
        let selected_label = label_column_display(style.label.column.as_deref()).to_owned();
        egui::ComboBox::from_id_salt(("vec_label_col", layer.id))
            .selected_text(selected_label)
            .width(130.0)
            .show_ui(ui, |ui| {
                if ui
                    .selectable_label(style.label.column.is_none(), "Off")
                    .clicked()
                    && style.label.column.is_some()
                {
                    style.label.column = None;
                    changed = true;
                }
                if ui
                    .selectable_label(
                        style.label.column.as_deref() == Some(LABEL_COL_FEATURE_ID),
                        "Feature ID",
                    )
                    .clicked()
                    && style.label.column.as_deref() != Some(LABEL_COL_FEATURE_ID)
                {
                    style.label.column = Some(LABEL_COL_FEATURE_ID.to_owned());
                    changed = true;
                }
                if ui
                    .selectable_label(
                        style.label.column.as_deref() == Some(LABEL_COL_FEATURE_NAME),
                        "Feature Name",
                    )
                    .clicked()
                    && style.label.column.as_deref() != Some(LABEL_COL_FEATURE_NAME)
                {
                    style.label.column = Some(LABEL_COL_FEATURE_NAME.to_owned());
                    changed = true;
                }
                for col_info in &layer.columns {
                    let selected = style.label.column.as_deref() == Some(col_info.name.as_str());
                    if ui.selectable_label(selected, &col_info.name).clicked() && !selected {
                        style.label.column = Some(col_info.name.clone());
                        changed = true;
                    }
                }
            });
    });

    ui.horizontal(|ui| {
        ui.label(egui::RichText::new("Stroke:").small());
        let stroke_resp = ui.add(
            egui::Slider::new(&mut style.stroke_width_px, 0.5..=6.0)
                .fixed_decimals(1)
                .suffix(" px"),
        );
        if let Some(stroke_commit) =
            track_response_drag_commit(ui, ("vec_stroke_drag", layer.id), &stroke_resp)
                .into_commit()
        {
            commit_persist = if changed {
                commit_persist || stroke_commit
            } else {
                stroke_commit
            };
            changed = true;
        }
    });

    if changed {
        actions.push(LayerUiAction::edit_vector_drag(
            layer.id,
            VectorEdit::SetStyle(style),
            commit_persist,
        ));
    }
}

pub(super) fn show_vector_card(
    ui: &mut egui::Ui,
    layer: &VectorLayerSummary,
    actions: &mut Vec<LayerUiAction>,
) {
    ui.push_id(("vec", layer.id), |ui| {
        ui.group(|ui| {
            ui.horizontal(|ui| {
                let mut visible = layer.visible;
                if ui.checkbox(&mut visible, "").changed() {
                    actions.push(LayerUiAction::edit_vector(
                        layer.id,
                        VectorEdit::SetVisible(visible),
                    ));
                }
                let swatch = egui::Color32::from_rgb(
                    layer.color_rgb[0],
                    layer.color_rgb[1],
                    layer.color_rgb[2],
                );
                crate::ui::widgets::paint_color_swatch(ui, 10.0, 2.0, swatch);
                let hover_tip = if layer.format == VectorFormatKind::DrawnAoi {
                    "Drawn AOI (session only; export to GeoJSON to keep across restarts)".to_owned()
                } else {
                    layer.path.display().to_string()
                };
                let label_text = if layer.is_dirty {
                    format!("{} ●", layer.name)
                } else {
                    layer.name.clone()
                };
                ui.add(egui::Label::new(egui::RichText::new(label_text).strong()).truncate())
                    .on_hover_text(hover_tip);
            });

            let kind_prefix = match &layer.source_crs_label {
                Some(crs) => format!("{} ({crs})", layer.format.label()),
                None => layer.format.label().to_owned(),
            };
            let summary_text = if layer.point_count > 0 {
                format!(
                    "{kind_prefix} · {} features ({} tris, {} segs, {} pts)",
                    layer.feature_count,
                    layer.triangle_count,
                    layer.line_segment_count,
                    layer.point_count
                )
            } else {
                format!(
                    "{kind_prefix} · {} features ({} tris, {} segs)",
                    layer.feature_count, layer.triangle_count, layer.line_segment_count
                )
            };
            ui.weak(egui::RichText::new(summary_text).small());

            if layer.truncated.any() {
                ui.colored_label(
                    crate::ui::WARN_TEXT_COLOR,
                    egui::RichText::new("Large dataset truncated at GPU mesh cap").small(),
                );
            }

            if let Some((opacity, commit)) =
                show_opacity_slider(ui, ("vector", layer.id), layer.opacity)
            {
                actions.push(LayerUiAction::edit_vector_drag(
                    layer.id,
                    VectorEdit::SetOpacity(opacity),
                    commit,
                ));
            }

            egui::CollapsingHeader::new(egui::RichText::new("Style & Labels").small())
                .id_salt(("vec_style", layer.id))
                .default_open(false)
                .show(ui, |ui| {
                    show_style_and_label_controls(ui, layer, actions);
                });

            ui.horizontal_wrapped(|ui| {
                if layer.has_polygons {
                    let mut outline_only = layer.outline_only;
                    if ui
                        .checkbox(&mut outline_only, "Outline only")
                        .on_hover_text("Render polygon strokes without interior fill")
                        .changed()
                    {
                        actions.push(LayerUiAction::edit_vector(
                            layer.id,
                            VectorEdit::SetOutlineOnly(outline_only),
                        ));
                    }
                }
                if let Some(bounds) = layer.footprint
                    && ui
                        .small_button("Zoom")
                        .on_hover_text("Fly camera to vector layer extent")
                        .clicked()
                {
                    actions.push(LayerUiAction::ZoomToExtent(bounds));
                }
                if layer.has_polygons
                    && ui
                        .small_button("STAC AOI")
                        .on_hover_text("Use this polygon layer as the Cloud / STAC search AOI")
                        .clicked()
                {
                    actions.push(LayerUiAction::Workspace(
                        crate::ui::WorkspaceCommand::UseVectorAsStacAoi(layer.id),
                    ));
                }
                if layer.has_polygons
                    && ui
                        .small_button("Zonal Stats")
                        .on_hover_text("Open Analytics zonal statistics for this polygon AOI")
                        .clicked()
                {
                    actions.push(LayerUiAction::Workspace(
                        crate::ui::WorkspaceCommand::AnalyzeVectorAoi(layer.id),
                    ));
                }
                if ui
                    .small_button("Edit")
                    .on_hover_text("Open lightweight Boundary Editor for this vector layer")
                    .clicked()
                {
                    actions.push(LayerUiAction::EditVectorLayer(layer.id));
                }
                if ui.small_button("Remove").clicked() {
                    actions.push(LayerUiAction::edit_vector(layer.id, VectorEdit::Remove));
                }
            });
        });
    });
    ui.add_space(4.0);
}
