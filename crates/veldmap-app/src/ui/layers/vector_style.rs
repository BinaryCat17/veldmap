//! Shared per-feature vector styling & label controls (`Uniform`,
//! `Categorized`, `Choropleth`, `Labels`, `Stroke`) reused by both the
//! Left Floating `Layers` card (`▸ Adjust`) and the Right Floating `Inspector`
//! `Table` tab (`▸ Style & Labels`).

use eframe::egui;

use crate::colormap::ColormapId;
use crate::ui::widgets::track_response_drag_commit;
use crate::vectors::{
    LABEL_COL_FEATURE_ID, LABEL_COL_FEATURE_NAME, VectorEdit, VectorFillMode, VectorLayerSummary,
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
                .width(110.0)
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
                        .width(126.0)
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
                        .width(126.0)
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
                        .width(116.0)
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
            .width(126.0)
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
