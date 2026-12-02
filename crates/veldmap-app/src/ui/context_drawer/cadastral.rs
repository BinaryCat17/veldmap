//! Cadastral Domain Workspace view inside the Right Context Drawer:
//! - Prominent Local Orthophoto & Named BYOK XYZ overlay quick-action strip
//! - CRS badge + `datum_warning` and `EPSG:3857` `is_web_mercator` warning
//!   banners projected from [`crate::vectors::VectorLayerSummary`]
//! - Collapsible `▸ Style & Labels` controls reusing
//!   `ui/layers/vector_card.rs::show_style_and_label_controls`
//! - Searchable/filterable virtual-scrolled Parcel Attribute Table fed via
//!   opaque [`crate::vectors::ParcelTableView`] handles with side-by-side
//!   **Geodesic Area** and **Planar CRS Area**, unified `FeatureRef`
//!   highlighting, and Zoom-to-Parcel.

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
    let cache = &mut state.parcel_filter_cache;
    let filter_or_layer_changed = cache.layer_id != Some(table.layer_id)
        || cache.needle_lower != needle_lower
        || cache.column_filter.as_deref() != col_filter;
    let cache_valid = !filter_or_layer_changed && cache.content_rev == table.content_rev;
    if !cache_valid {
        cache.layer_id = Some(table.layer_id);
        cache.content_rev = table.content_rev;
        cache.needle_lower = needle_lower;
        cache.column_filter = col_filter.map(str::to_owned);
        cache.matching_rows = if cache.needle_lower.is_empty() {
            None
        } else {
            Some(table.filter_row_indices(&cache.needle_lower, cache.column_filter.as_deref()))
        };
    }
    let visible_count = cache
        .matching_rows
        .as_ref()
        .map_or(table.total_feature_count, Vec::len);

    ui.horizontal(|ui| {
        ui.weak(
            egui::RichText::new(format!(
                "Showing {visible_count} of {} parcels",
                table.total_feature_count
            ))
            .small(),
        );
    });

    let planar_header = match table.source_crs_label.as_deref() {
        Some(crs) => format!("Planar ({crs})"),
        None => "Planar".to_owned(),
    };

    // Deterministic column widths shared between the sticky header row and each
    // virtualized row so columns stay aligned while scrolling 100k+ rows.
    const ROW_HEIGHT: f32 = 22.0;
    const COL_GAP: f32 = 6.0;
    let avail_w = (ui.available_width() - 12.0).max(260.0);
    let col_parcel_w = (avail_w * 0.28).clamp(76.0, 140.0);
    let col_geo_w = (avail_w * 0.22).clamp(62.0, 96.0);
    let col_planar_w = (avail_w * 0.22).clamp(62.0, 104.0);
    let col_attr_w = (avail_w - col_parcel_w - col_geo_w - col_planar_w - COL_GAP * 3.0).max(60.0);

    // Left-aligned sticky column header outside the virtualized ScrollArea.
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = COL_GAP;
        for (width, label) in [
            (col_parcel_w, "Parcel"),
            (col_geo_w, "Geodesic"),
            (col_planar_w, planar_header.as_str()),
            (col_attr_w, "Attributes"),
        ] {
            ui.allocate_ui_with_layout(
                egui::vec2(width, 16.0),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.add(
                        egui::Label::new(egui::RichText::new(label).small().strong()).truncate(),
                    );
                },
            );
        }
    });
    ui.separator();

    let matching_rows = state.parcel_filter_cache.matching_rows.as_deref();
    let stripe_fill = ui.visuals().faint_bg_color;
    // Set `item_spacing.y = 0.0` BEFORE `ScrollArea::show_rows` so its internal
    // `row_height_with_spacing` calculation matches our packed `ROW_HEIGHT` rows
    // with zero 3 pt popping or bottom gap.
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing.y = 0.0;
        let mut scroll = egui::ScrollArea::vertical()
            .id_salt("cadastral_parcel_table_scroll")
            .auto_shrink([false, false]);
        if filter_or_layer_changed {
            scroll = scroll.vertical_scroll_offset(0.0);
        }
        scroll.show_rows(ui, ROW_HEIGHT, visible_count, |ui, row_range| {
            for display_idx in row_range {
                let actual_row_idx = matching_rows
                    .and_then(|indices| indices.get(display_idx).copied())
                    .unwrap_or(display_idx);
                let Some(row) = table.row(actual_row_idx) else {
                    continue;
                };
                let fref = FeatureRef {
                    layer_id: table.layer_id,
                    row_index: row.row_index,
                };
                let is_sel = inputs.selected_feature == Some(fref);

                let row_resp = ui.allocate_ui_with_layout(
                    egui::vec2(ui.available_width(), ROW_HEIGHT),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        if display_idx % 2 == 1 {
                            ui.painter().rect_filled(ui.max_rect(), 0.0, stripe_fill);
                        }
                        ui.spacing_mut().item_spacing.x = COL_GAP;

                        // 1. Parcel title + Zoom button.
                        ui.allocate_ui_with_layout(
                            egui::vec2(col_parcel_w, ROW_HEIGHT),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                ui.spacing_mut().item_spacing.x = 2.0;
                                let title_w = if row.bounds.is_some() {
                                    (col_parcel_w - 22.0).max(36.0)
                                } else {
                                    col_parcel_w
                                };
                                let resp = ui.add_sized(
                                    [title_w, ROW_HEIGHT - 2.0],
                                    egui::Button::selectable(
                                        is_sel,
                                        egui::RichText::new(row.display_title()).small(),
                                    )
                                    .truncate(),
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
                            },
                        );

                        // 2. Geodesic Area.
                        ui.allocate_ui_with_layout(
                            egui::vec2(col_geo_w, ROW_HEIGHT),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                if let Some(geo_m2) = row.geodesic_area_m2 {
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(format::format_area_m2(geo_m2))
                                                .monospace()
                                                .small(),
                                        )
                                        .truncate(),
                                    );
                                } else {
                                    ui.weak(egui::RichText::new("—").small());
                                }
                            },
                        );

                        // 3. Planar CRS Area.
                        ui.allocate_ui_with_layout(
                            egui::vec2(col_planar_w, ROW_HEIGHT),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                if let Some(planar_m2) = row.planar_area_m2 {
                                    let txt = format::format_area_m2(planar_m2);
                                    if row.planar_warning
                                        == Some(PlanarAreaWarning::WebMercatorDistortion)
                                    {
                                        ui.add(
                                            egui::Label::new(
                                                egui::RichText::new(txt)
                                                    .color(WARN_TEXT_COLOR)
                                                    .monospace()
                                                    .small(),
                                            )
                                            .truncate(),
                                        )
                                        .on_hover_text(
                                            super::super::widgets::WEB_MERCATOR_AREA_WARNING,
                                        );
                                    } else {
                                        ui.add(
                                            egui::Label::new(
                                                egui::RichText::new(txt).monospace().small(),
                                            )
                                            .truncate(),
                                        );
                                    }
                                } else {
                                    ui.weak(egui::RichText::new("—").small());
                                }
                            },
                        );

                        // 4. Attributes summary with full hover tooltip.
                        ui.allocate_ui_with_layout(
                            egui::vec2(col_attr_w, ROW_HEIGHT),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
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
                                        egui::Label::new(
                                            egui::RichText::new(&attr_summary).small(),
                                        )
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
                            },
                        );
                    },
                );
                let _ = row_resp;
            }
        });
    });
}
