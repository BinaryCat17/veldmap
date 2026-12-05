//! Virtualized Attribute `Table` tab inside the Right Floating Inspector card.
//!
//! Preserves `pre-v1-hardening`'s `O(visible_rows)` virtualized
//! `ParcelTableView` + `ParcelFilterCache` (`ROW_HEIGHT = 22.0`,
//! `item_spacing.y = 0.0`, `ScrollArea::vertical().auto_shrink([false, false]).show_rows(...)`,
//! and scroll offset reset on filter/layer change) so 100k+ feature tables
//! render smoothly at 60–120 FPS.

use eframe::egui;
use veldmap_core::geo::PlanarAreaWarning;

use crate::format;
use crate::ui::layers::LayerUiAction;
use crate::ui::theme;
use crate::ui::widgets::{
    WEB_MERCATOR_AREA_WARNING, elevated_card_frame, show_web_mercator_area_warning, small_mono,
};
use crate::ui::{BADGE_CLOUD_COLOR, WARN_TEXT_COLOR, WorkspaceCommand};
use crate::vectors::FeatureRef;

use super::{InspectorAction, InspectorInputs, InspectorState};

pub(super) const TABLE_COL_GAP_PT: f32 = 6.0;
pub(super) const TABLE_ZOOM_COL_W_PT: f32 = 24.0;
pub(super) const TABLE_SCROLLBAR_RESERVE_PT: f32 = 12.0;
const PLANAR_CRS_TOOLTIP: &str = "Planar area requires a projected CRS (e.g., UTM)";

/// Deterministic column widths shared identically between the sticky header
/// row and every virtualized table row (`planar` is `None` for geographic CRS
/// layers so `Feature` and `Attributes` receive the freed horizontal budget).
#[derive(Clone, Copy, Debug)]
pub(super) struct TableColumnWidths {
    pub(super) feature: f32,
    pub(super) zoom: f32,
    pub(super) geodesic: f32,
    pub(super) planar: Option<f32>,
    pub(super) attributes: f32,
}

impl TableColumnWidths {
    pub(super) fn content_width(self) -> f32 {
        let gap_count = if self.planar.is_some() { 4.0 } else { 3.0 };
        self.feature
            + self.zoom
            + self.geodesic
            + self.planar.unwrap_or(0.0)
            + self.attributes
            + TABLE_COL_GAP_PT * gap_count
    }

    #[cfg(test)]
    pub(super) fn total_with_gaps_and_scrollbar(self) -> f32 {
        self.content_width() + TABLE_SCROLLBAR_RESERVE_PT
    }
}

/// Compute deterministic column widths tailored to whether the active table
/// has a projected planar CRS (`has_projected_crs`): when geographic
/// (`EPSG:4326`), hide the `Planar` column completely so `Feature` (e.g.
/// `Boundary #1`) and `Attributes` display cleanly without needless truncation.
pub(super) fn compute_table_column_widths_for_crs(
    available_width: f32,
    has_projected_crs: bool,
) -> TableColumnWidths {
    let avail_w = (available_width - TABLE_SCROLLBAR_RESERVE_PT).max(240.0);
    let zoom = TABLE_ZOOM_COL_W_PT;
    if has_projected_crs {
        let geodesic = (avail_w * 0.20).clamp(56.0, 76.0);
        let planar = (avail_w * 0.20).clamp(52.0, 76.0);
        let remaining = (avail_w - zoom - geodesic - planar - TABLE_COL_GAP_PT * 4.0).max(96.0);
        let feature = (remaining * 0.54).clamp(64.0, 160.0);
        let attributes = (remaining - feature).max(36.0);
        TableColumnWidths {
            feature,
            zoom,
            geodesic,
            planar: Some(planar),
            attributes,
        }
    } else {
        let geodesic = (avail_w * 0.23).clamp(64.0, 84.0);
        let remaining = (avail_w - zoom - geodesic - TABLE_COL_GAP_PT * 3.0).max(120.0);
        let feature = (remaining * 0.52).clamp(96.0, 176.0);
        let attributes = (remaining - feature).max(52.0);
        TableColumnWidths {
            feature,
            zoom,
            geodesic,
            planar: None,
            attributes,
        }
    }
}

/// Fixed-width table cell forcing parent horizontal layout to advance by the
/// exact column width `width` regardless of shorter inner label text.
fn table_cell(
    ui: &mut egui::Ui,
    width: f32,
    height: f32,
    add_contents: impl FnOnce(&mut egui::Ui),
) {
    ui.allocate_ui_with_layout(
        egui::vec2(width, height),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.set_min_size(egui::vec2(width, height));
            ui.set_max_size(egui::vec2(width, height));
            add_contents(ui);
        },
    );
}

pub(super) fn show_table_tab(
    ui: &mut egui::Ui,
    inputs: &InspectorInputs<'_>,
    state: &mut InspectorState,
    actions: &mut Vec<InspectorAction>,
) {
    if inputs.vector_summaries.is_empty() {
        elevated_card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                egui::RichText::new("No Vector Layer Loaded")
                    .strong()
                    .color(theme::TEXT_PRIMARY),
            );
            ui.label(
                egui::RichText::new(
                    "Open a GeoPackage (.gpkg), Shapefile (.shp), or GeoJSON (.geojson) layer to inspect attributes, labels, and side-by-side Geodesic vs. Planar CRS areas.",
                )
                .small()
                .color(theme::TEXT_MUTED),
            );
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                if ui.small_button("Open Vector File…").clicked() {
                    actions.push(InspectorAction::Workspace(WorkspaceCommand::OpenFileDialog));
                }
                if ui.small_button("New Polygon / AOI").clicked() {
                    actions.push(InspectorAction::Workspace(WorkspaceCommand::DrawPolygonAoi));
                }
            });
        });
        return;
    }

    // Active vector layer picker.
    let active_summary = state
        .table_vector_id
        .and_then(|id| inputs.vector_summaries.iter().find(|v| v.id == id))
        .or_else(|| inputs.vector_summaries.last());
    let Some(summary) = active_summary else {
        return;
    };
    state.table_vector_id = Some(summary.id);

    ui.horizontal(|ui| {
        ui.label(egui::RichText::new("Layer:").small());
        egui::ComboBox::from_id_salt("inspector_table_vector_layer_combo")
            .selected_text(&summary.name)
            .width((ui.available_width() - 8.0).clamp(120.0, 290.0))
            .show_ui(ui, |ui| {
                for v in inputs.vector_summaries.iter().rev() {
                    let lbl = format!("{} ({})", v.name, v.feature_count);
                    if ui
                        .selectable_value(&mut state.table_vector_id, Some(v.id), lbl)
                        .changed()
                    {
                        state.table_filter_column = None;
                    }
                }
            });
    });

    // CRS provenance badge + datum / Web Mercator warnings + Edit Boundaries CTA.
    ui.horizontal_wrapped(|ui| {
        let crs_text = summary
            .source_crs_label
            .as_deref()
            .unwrap_or("EPSG:4326 (WGS84)");
        ui.colored_label(BADGE_CLOUD_COLOR, small_mono(format!("CRS: {crs_text}")));
        let feat_label = if summary.feature_count == 1 {
            "· 1 feature".to_owned()
        } else {
            format!("· {} features", summary.feature_count)
        };
        ui.label(
            egui::RichText::new(feat_label)
                .small()
                .color(theme::TEXT_MUTED),
        );
        if ui
            .small_button("Edit Boundaries")
            .on_hover_text("Enter Draw / Edit mode for this vector layer")
            .clicked()
        {
            actions.push(InspectorAction::Layer(Box::new(
                LayerUiAction::EditVectorLayer(summary.id),
            )));
        }
    });

    if let Some(warn_msg) = summary.datum_warning.as_deref() {
        ui.colored_label(WARN_TEXT_COLOR, egui::RichText::new(warn_msg).small());
    }
    if summary.is_web_mercator {
        show_web_mercator_area_warning(ui);
    }

    ui.separator();

    let Some(table) = inputs.parcel_table.filter(|t| t.layer_id == summary.id) else {
        ui.weak("Loading attribute table…");
        return;
    };
    if state
        .table_filter_column
        .as_deref()
        .is_some_and(|col| !table.columns.iter().any(|c| c == col))
    {
        state.table_filter_column = None;
    }

    // Search & optional column filter row.
    ui.horizontal(|ui| {
        let edit_w = (ui.available_width() - 104.0).max(96.0);
        ui.add(
            egui::TextEdit::singleline(&mut state.table_search)
                .desired_width(edit_w)
                .hint_text("Filter features / attributes…"),
        );
        let col_label = state.table_filter_column.as_deref().unwrap_or("All cols");
        egui::ComboBox::from_id_salt("inspector_table_filter_col")
            .selected_text(egui::RichText::new(col_label).small())
            .width(86.0)
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut state.table_filter_column, None, "All cols");
                for col in &table.columns {
                    ui.selectable_value(
                        &mut state.table_filter_column,
                        Some(col.clone()),
                        col.as_str(),
                    );
                }
            });
    });

    let needle_lower = state.table_search.trim().to_lowercase();
    let col_filter = state.table_filter_column.as_deref();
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

    let sample_limit = table.total_feature_count.min(64);
    let any_geo_area =
        (0..sample_limit).any(|i| table.row(i).is_some_and(|r| r.geodesic_area_m2.is_some()));
    let any_planar_area =
        (0..sample_limit).any(|i| table.row(i).is_some_and(|r| r.planar_area_m2.is_some()));
    let has_projected_crs = table.source_crs_label.is_some() && (!any_geo_area || any_planar_area);

    egui::Sides::new().shrink_left().show(
        ui,
        |ui| {
            let noun = if table.total_feature_count == 1 {
                "feature"
            } else {
                "features"
            };
            ui.label(
                egui::RichText::new(format!(
                    "Showing {visible_count} of {} {noun}",
                    table.total_feature_count
                ))
                .small()
                .color(theme::TEXT_MUTED),
            );
        },
        |ui| {
            if !has_projected_crs {
                ui.label(
                    egui::RichText::new("Geographic CRS (geodesic area)")
                        .small()
                        .color(theme::TEXT_MUTED),
                )
                .on_hover_text(PLANAR_CRS_TOOLTIP);
            }
        },
    );

    let planar_header = match table.source_crs_label.as_deref() {
        Some(crs) => format!("Planar ({crs})"),
        None => "Planar".to_owned(),
    };

    // Deterministic column widths shared identically between the sticky header
    // row and each virtualized row so columns stay pixel-aligned while scrolling.
    // Enforce a minimum horizontal table floor in BOTH CRS modes (`360 pt` for
    // 5-column projected CRS tables, `266 pt` for 4-column geographic CRS tables)
    // while keeping a SINGLE `ScrollArea::both()` body so BOTH scrollbars stay
    // pinned inside the visible card bounds (`278–326 pt`) and wheel events
    // never fight across nested scroll areas.
    const ROW_HEIGHT: f32 = 22.0;
    const HEADER_HEIGHT: f32 = 16.0;
    const COL_GAP: f32 = TABLE_COL_GAP_PT;
    const MIN_PROJECTED_TABLE_W: f32 = 360.0;
    const MIN_GEOGRAPHIC_TABLE_W: f32 = 266.0;
    let avail_w = ui.available_width();
    let min_cols_w = if has_projected_crs {
        MIN_PROJECTED_TABLE_W
    } else {
        MIN_GEOGRAPHIC_TABLE_W
    };
    let table_w = avail_w.max(min_cols_w);
    let cols = compute_table_column_widths_for_crs(table_w, has_projected_crs);
    let row_content_w = cols.content_width();

    let matching_rows = state.parcel_filter_cache.matching_rows.as_deref();
    let stripe_fill = ui.visuals().faint_bg_color;
    let h_offset = if filter_or_layer_changed {
        state.table_h_scroll_offset = 0.0;
        0.0
    } else {
        state.table_h_scroll_offset
    };

    // Sticky column header synced horizontally to the body `ScrollArea::both()`
    // offset without owning an interactive scrollbar or stealing wheel events.
    egui::ScrollArea::horizontal()
        .id_salt("inspector_parcel_table_header_hscroll")
        .scroll_source(egui::scroll_area::ScrollSource::NONE)
        .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
        .horizontal_scroll_offset(h_offset)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            ui.set_min_width(row_content_w);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = COL_GAP;
                table_cell(ui, cols.feature, HEADER_HEIGHT, |ui| {
                    ui.add(
                        egui::Label::new(egui::RichText::new("Name").small().strong()).truncate(),
                    );
                });
                table_cell(ui, cols.zoom, HEADER_HEIGHT, |_ui| {});
                table_cell(ui, cols.geodesic, HEADER_HEIGHT, |ui| {
                    ui.add(
                        egui::Label::new(egui::RichText::new("Area").small().strong()).truncate(),
                    )
                    .on_hover_text("Geodesic area (WGS84)");
                });
                if let Some(col_planar_w) = cols.planar {
                    table_cell(ui, col_planar_w, HEADER_HEIGHT, |ui| {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(planar_header.as_str()).small().strong(),
                            )
                            .truncate(),
                        );
                    });
                }
                table_cell(ui, cols.attributes, HEADER_HEIGHT, |ui| {
                    ui.add(
                        egui::Label::new(egui::RichText::new("Attributes").small().strong())
                            .truncate(),
                    );
                });
            });
        });
    ui.separator();

    // Set `item_spacing.y = 0.0` BEFORE `ScrollArea::show_rows` so its internal
    // `row_height_with_spacing` calculation matches our packed `ROW_HEIGHT` rows
    // with zero 3 pt popping or bottom gap.
    let body_out = ui
        .scope(|ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            let mut scroll = egui::ScrollArea::both()
                .id_salt("inspector_parcel_table_scroll")
                .auto_shrink([false, false]);
            if filter_or_layer_changed {
                scroll = scroll
                    .vertical_scroll_offset(0.0)
                    .horizontal_scroll_offset(0.0);
            }
            scroll.show_rows(ui, ROW_HEIGHT, visible_count, |ui, row_range| {
                ui.set_min_width(row_content_w);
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
                        egui::vec2(row_content_w, ROW_HEIGHT),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            if display_idx % 2 == 1 {
                                ui.painter().rect_filled(ui.max_rect(), 0.0, stripe_fill);
                            }
                            ui.spacing_mut().item_spacing.x = COL_GAP;

                            // 1. Left-aligned clickable feature title (0 px offset under `Name`).
                            table_cell(ui, cols.feature, ROW_HEIGHT, |ui| {
                                let cell_rect = ui.max_rect();
                                let cell_id = ui.scope_id().with((
                                    "parcel_name_cell",
                                    table.layer_id,
                                    row.row_index,
                                ));
                                let resp = ui.interact(cell_rect, cell_id, egui::Sense::click());
                                if is_sel {
                                    ui.painter().rect_filled(
                                        cell_rect.shrink2(egui::vec2(0.0, 1.0)),
                                        3.0,
                                        ui.visuals().selection.bg_fill,
                                    );
                                } else if resp.hovered() {
                                    ui.painter().rect_filled(
                                        cell_rect.shrink2(egui::vec2(0.0, 1.0)),
                                        3.0,
                                        ui.visuals().widgets.hovered.weak_bg_fill,
                                    );
                                }
                                let title_color = if is_sel {
                                    ui.visuals().selection.stroke.color
                                } else {
                                    theme::TEXT_PRIMARY
                                };
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(row.display_title())
                                            .small()
                                            .color(title_color),
                                    )
                                    .truncate()
                                    .selectable(false),
                                );
                                if resp.clicked() {
                                    let next = if is_sel { None } else { Some(fref) };
                                    actions.push(InspectorAction::SelectFeature(next));
                                }
                            });

                            // 2. Dedicated 24 pt Zoom button column.
                            table_cell(ui, cols.zoom, ROW_HEIGHT, |ui| {
                                if row.bounds.is_some()
                                    && ui
                                        .add_sized(
                                            [cols.zoom - 2.0, ROW_HEIGHT - 2.0],
                                            egui::Button::new(egui::RichText::new("◎").small())
                                                .small(),
                                        )
                                        .on_hover_text("Select and zoom to feature")
                                        .clicked()
                                {
                                    actions.push(InspectorAction::ZoomToFeature(fref));
                                }
                            });

                            // 3. Geodesic Area (uniform `small_mono` matching Inspector Analytics).
                            table_cell(ui, cols.geodesic, ROW_HEIGHT, |ui| {
                                if let Some(geo_m2) = row.geodesic_area_m2 {
                                    ui.add(
                                        egui::Label::new(small_mono(format::format_area_m2(
                                            geo_m2,
                                        )))
                                        .truncate(),
                                    );
                                } else {
                                    ui.weak(small_mono("—"));
                                }
                            });

                            // 4. Optional Planar CRS Area (only shown for projected CRS layers).
                            if let Some(col_planar_w) = cols.planar {
                                table_cell(ui, col_planar_w, ROW_HEIGHT, |ui| {
                                    if let Some(planar_m2) = row.planar_area_m2 {
                                        let txt = format::format_area_m2(planar_m2);
                                        if row.planar_warning
                                            == Some(PlanarAreaWarning::WebMercatorDistortion)
                                        {
                                            ui.add(
                                                egui::Label::new(
                                                    small_mono(txt).color(WARN_TEXT_COLOR),
                                                )
                                                .truncate(),
                                            )
                                            .on_hover_text(WEB_MERCATOR_AREA_WARNING);
                                        } else {
                                            ui.add(egui::Label::new(small_mono(txt)).truncate());
                                        }
                                    } else {
                                        ui.weak(small_mono("—")).on_hover_text(PLANAR_CRS_TOOLTIP);
                                    }
                                });
                            }

                            // 5. Attributes summary with full hover tooltip.
                            table_cell(ui, cols.attributes, ROW_HEIGHT, |ui| {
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
                            });
                        },
                    );
                    let _ = row_resp;
                }
            })
        })
        .inner;

    let next_h_offset = body_out.state.clamped_offset().x;
    if (next_h_offset - state.table_h_scroll_offset).abs() > 0.25 {
        state.table_h_scroll_offset = next_h_offset;
        ui.ctx().request_repaint();
    } else {
        state.table_h_scroll_offset = next_h_offset;
    }
}
