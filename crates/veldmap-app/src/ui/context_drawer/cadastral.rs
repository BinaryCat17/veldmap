//! Cadastral Domain Workspace view inside the Right Context Drawer:
//! - Prominent Local Orthophoto & Named BYOK XYZ overlay quick-action strip
//! - CRS badge + `datum_warning` and `EPSG:3857` `is_web_mercator` warning
//!   banners projected from [`crate::vectors::VectorLayerSummary`]
//! - Collapsible `▸ Style & Labels` controls reusing
//!   `ui/layers/vector_card.rs::show_style_and_label_controls`
//! - Searchable/filterable Parcel Attribute Table fed via plain
//!   [`crate::vectors::ParcelTableSnapshot`] DTOs with side-by-side **Geodesic Area** and
//!   **Planar CRS Area**, unified `FeatureRef` highlighting, and Zoom-to-Parcel.

use eframe::egui;
use veldmap_core::geo::PlanarAreaWarning;

use crate::format;
use crate::layers::LayerSummaryKind;
use crate::storage::sites::STARTER_SITE_CADASTRAL_ID;
use crate::vectors::FeatureRef;

use super::super::layers::LayerUiAction;
use super::super::layers::vector_card::show_style_and_label_controls;
use super::super::settings::SettingsTab;
use super::super::{BADGE_CLOUD_COLOR, WARN_TEXT_COLOR, WorkspaceCommand};
use super::{ContextDrawerAction, ContextDrawerInputs, ContextDrawerState};

fn show_orthophoto_and_byok_strip(
    ui: &mut egui::Ui,
    inputs: &ContextDrawerInputs<'_>,
    actions: &mut Vec<ContextDrawerAction>,
) {
    let local_raster_count = inputs
        .layer_summaries
        .iter()
        .filter(|l| matches!(l.kind, LayerSummaryKind::SingleRaster(_)) && !l.is_remote)
        .count();

    ui.group(|ui| {
        ui.horizontal_wrapped(|ui| {
            ui.label(
                egui::RichText::new("Orthophotos & BYOK XYZ")
                    .small()
                    .strong(),
            );
            ui.weak(
                egui::RichText::new(format!(
                    "{local_raster_count} local · {} XYZ",
                    inputs.xyz_overlays.len()
                ))
                .small(),
            );
        });
        ui.horizontal_wrapped(|ui| {
            if ui
                .small_button("Open Orthophoto / Parcels…")
                .on_hover_text("Open local GeoTIFF orthophoto, .gpkg, .shp, or .geojson")
                .clicked()
            {
                actions.push(ContextDrawerAction::Workspace(
                    WorkspaceCommand::OpenFileDialog,
                ));
            }
            if inputs.xyz_profile_names.is_empty() {
                if ui
                    .small_button("Configure BYOK XYZ…")
                    .on_hover_text(
                        "Add a named BYOK XYZ cadastral / reference tile overlay in Settings",
                    )
                    .clicked()
                {
                    actions.push(ContextDrawerAction::Workspace(
                        WorkspaceCommand::OpenSettings(SettingsTab::Basemap),
                    ));
                }
            } else {
                egui::ComboBox::from_id_salt("cadastral_byok_xyz_add")
                    .selected_text(egui::RichText::new("+ BYOK XYZ…").small())
                    .width(105.0)
                    .show_ui(ui, |ui| {
                        for name in inputs.xyz_profile_names {
                            if ui.button(name).clicked() {
                                actions
                                    .push(ContextDrawerAction::AddXyzOverlayProfile(name.clone()));
                                ui.close();
                            }
                        }
                        ui.separator();
                        if ui.button("Manage BYOK Profiles…").clicked() {
                            actions.push(ContextDrawerAction::Workspace(
                                WorkspaceCommand::OpenSettings(SettingsTab::Basemap),
                            ));
                            ui.close();
                        }
                    });
            }
        });
    });
}

pub(super) fn show_cadastral_section(
    ui: &mut egui::Ui,
    inputs: &ContextDrawerInputs<'_>,
    state: &mut ContextDrawerState,
    actions: &mut Vec<ContextDrawerAction>,
) {
    show_orthophoto_and_byok_strip(ui, inputs, actions);
    ui.add_space(4.0);

    if inputs.vector_summaries.is_empty() {
        ui.group(|ui| {
            ui.label(egui::RichText::new("No Parcel / Vector Layer Loaded").strong());
            ui.weak(
                egui::RichText::new(
                    "Open a GeoPackage (.gpkg), Shapefile (.shp), or GeoJSON (.geojson) layer to inspect attributes, labels, and side-by-side Planar vs. Geodesic areas.",
                )
                .small(),
            );
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                if ui.small_button("Open Vector File…").clicked() {
                    actions.push(ContextDrawerAction::Workspace(
                        WorkspaceCommand::OpenFileDialog,
                    ));
                }
                if ui.small_button("Load Cadastral Starter Site").clicked() {
                    actions.push(ContextDrawerAction::Workspace(
                        WorkspaceCommand::ActivateStarterSite(
                            STARTER_SITE_CADASTRAL_ID.to_owned(),
                        ),
                    ));
                }
            });
        });
        return;
    }

    // Active vector layer picker.
    let active_summary = state
        .cadastral_vector_id
        .and_then(|id| inputs.vector_summaries.iter().find(|v| v.id == id))
        .or_else(|| inputs.vector_summaries.last());
    let Some(summary) = active_summary else {
        return;
    };
    state.cadastral_vector_id = Some(summary.id);

    ui.horizontal(|ui| {
        ui.label(egui::RichText::new("Layer:").small());
        egui::ComboBox::from_id_salt("cadastral_vector_layer_combo")
            .selected_text(&summary.name)
            .width((ui.available_width() - 8.0).clamp(120.0, 260.0))
            .show_ui(ui, |ui| {
                for v in inputs.vector_summaries.iter().rev() {
                    let lbl = format!("{} ({})", v.name, v.feature_count);
                    if ui
                        .selectable_value(&mut state.cadastral_vector_id, Some(v.id), lbl)
                        .changed()
                    {
                        state.parcel_filter_column = None;
                    }
                }
            });
    });

    // CRS provenance & datum / Web Mercator warning banners.
    ui.horizontal_wrapped(|ui| {
        let crs_text = summary
            .source_crs_label
            .as_deref()
            .unwrap_or("EPSG:4326 (WGS84)");
        ui.colored_label(
            BADGE_CLOUD_COLOR,
            egui::RichText::new(format!("CRS: {crs_text}"))
                .small()
                .monospace(),
        );
        ui.weak(egui::RichText::new(format!("· {} features", summary.feature_count)).small());
        if ui
            .small_button("Edit Boundaries")
            .on_hover_text("Open Boundary Editor for this parcel layer (save as .gpkg / .geojson)")
            .clicked()
        {
            actions.push(ContextDrawerAction::Layer(Box::new(
                LayerUiAction::EditVectorLayer(summary.id),
            )));
        }
    });

    if let Some(warn_msg) = summary.datum_warning.as_deref() {
        ui.colored_label(WARN_TEXT_COLOR, egui::RichText::new(warn_msg).small());
    }
    if summary.is_web_mercator {
        super::super::widgets::show_web_mercator_area_warning(ui);
    }

    // Collapsible `▸ Style & Labels` reusing vector_card's controls directly.
    let style_chevron = if state.cadastral_style_open {
        "▾ Style & Labels"
    } else {
        "▸ Style & Labels"
    };
    if ui
        .selectable_label(
            state.cadastral_style_open,
            egui::RichText::new(style_chevron).small().strong(),
        )
        .clicked()
    {
        state.cadastral_style_open = !state.cadastral_style_open;
    }
    if state.cadastral_style_open {
        let mut layer_actions: Vec<LayerUiAction> = Vec::new();
        ui.group(|ui| {
            show_style_and_label_controls(ui, summary, &mut layer_actions);
        });
        for act in layer_actions {
            actions.push(ContextDrawerAction::Layer(Box::new(act)));
        }
    }

    ui.separator();

    let Some(table) = inputs.parcel_table.filter(|t| t.layer_id == summary.id) else {
        ui.weak("Loading parcel table…");
        return;
    };
    if state
        .parcel_filter_column
        .as_deref()
        .is_some_and(|col| !table.columns.iter().any(|c| c == col))
    {
        state.parcel_filter_column = None;
    }

    // Search & optional column filter row.
    ui.horizontal(|ui| {
        let edit_w = (ui.available_width() - 108.0).max(96.0);
        ui.add(
            egui::TextEdit::singleline(&mut state.parcel_search)
                .desired_width(edit_w)
                .hint_text("Filter parcels / attributes…"),
        );
        let col_label = state.parcel_filter_column.as_deref().unwrap_or("All cols");
        egui::ComboBox::from_id_salt("cadastral_filter_col")
            .selected_text(egui::RichText::new(col_label).small())
            .width(86.0)
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut state.parcel_filter_column, None, "All cols");
                for col in &table.columns {
                    ui.selectable_value(
                        &mut state.parcel_filter_column,
                        Some(col.clone()),
                        col.as_str(),
                    );
                }
            });
    });

    let needle_lower = state.parcel_search.trim().to_lowercase();
    let col_filter = state.parcel_filter_column.as_deref();
    let filtered_rows: Vec<_> = table
        .rows
        .iter()
        .filter(|r| r.matches_filter(&needle_lower, col_filter))
        .collect();

    ui.horizontal(|ui| {
        ui.weak(
            egui::RichText::new(format!(
                "Showing {} of {} parcels",
                filtered_rows.len(),
                table.total_feature_count
            ))
            .small(),
        );
        if table.truncated {
            ui.colored_label(
                WARN_TEXT_COLOR,
                egui::RichText::new("(table capped)").small(),
            );
        }
    });

    let planar_header = match table.source_crs_label.as_deref() {
        Some(crs) => format!("Planar ({crs})"),
        None => "Planar".to_owned(),
    };

    egui::ScrollArea::vertical()
        .id_salt("cadastral_parcel_table_scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            egui::Grid::new("cadastral_parcel_table_grid")
                .striped(true)
                .spacing([6.0, 3.0])
                .show(ui, |ui| {
                    ui.strong(egui::RichText::new("Parcel").small());
                    ui.strong(egui::RichText::new("Geodesic").small());
                    ui.strong(egui::RichText::new(&planar_header).small());
                    ui.strong(egui::RichText::new("Attributes").small());
                    ui.end_row();

                    for row in &filtered_rows {
                        let fref = FeatureRef {
                            layer_id: table.layer_id,
                            row_index: row.row_index,
                        };
                        let is_sel = inputs.selected_feature == Some(fref);

                        ui.horizontal(|ui| {
                            let resp = ui.selectable_label(
                                is_sel,
                                egui::RichText::new(row.display_title()).small(),
                            );
                            if resp.clicked() {
                                let next = if is_sel { None } else { Some(fref) };
                                actions.push(ContextDrawerAction::SelectFeature(next));
                            }
                            if row.bounds.is_some()
                                && ui
                                    .small_button("◎")
                                    .on_hover_text("Select and zoom to parcel")
                                    .clicked()
                            {
                                actions.push(ContextDrawerAction::ZoomToFeature(fref));
                            }
                        });

                        if let Some(geo_m2) = row.geodesic_area_m2 {
                            ui.monospace(
                                egui::RichText::new(format::format_area_m2(geo_m2)).small(),
                            );
                        } else {
                            ui.weak(egui::RichText::new("—").small());
                        }

                        if let Some(planar_m2) = row.planar_area_m2 {
                            let txt = format::format_area_m2(planar_m2);
                            if row.planar_warning == Some(PlanarAreaWarning::WebMercatorDistortion)
                            {
                                ui.colored_label(
                                    WARN_TEXT_COLOR,
                                    egui::RichText::new(txt).monospace().small(),
                                )
                                .on_hover_text(super::super::widgets::WEB_MERCATOR_AREA_WARNING);
                            } else {
                                ui.monospace(egui::RichText::new(txt).small());
                            }
                        } else {
                            ui.weak(egui::RichText::new("—").small());
                        }

                        let attr_summary = row
                            .attributes
                            .iter()
                            .take(3)
                            .map(|(k, v)| format!("{k}={v}"))
                            .collect::<Vec<_>>()
                            .join(" · ");
                        if attr_summary.is_empty() {
                            ui.weak(egui::RichText::new(row.geometry_kind).small());
                        } else {
                            ui.add(
                                egui::Label::new(egui::RichText::new(&attr_summary).small())
                                    .truncate(),
                            )
                            .on_hover_text(
                                row.attributes
                                    .iter()
                                    .map(|(k, v)| format!("{k}: {v}"))
                                    .collect::<Vec<_>>()
                                    .join("\n"),
                            );
                        }
                        ui.end_row();
                    }
                });
        });
}
