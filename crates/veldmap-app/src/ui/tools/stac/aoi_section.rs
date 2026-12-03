//! Area of Interest (AOI) capture, draw-box toggle, vector layer picker
//! (`From Layer ▾`), and GeoJSON/WKT export controls inside the standalone STAC
//! Catalog Search dialog.

use eframe::egui;

use crate::stac::StacViewSnapshot;
use crate::ui::{WARN_TEXT_COLOR, WorkspaceCommand, theme};
use crate::vectors::VectorLayerSummary;

use super::{StacUiAction, StacUiState};

pub(super) fn show_aoi_section(
    ui: &mut egui::Ui,
    stac: &StacViewSnapshot<'_>,
    vectors: &[VectorLayerSummary],
    draw_aoi_active: bool,
    state: &mut StacUiState,
    actions: &mut Vec<StacUiAction>,
) {
    ui.strong("Area of Interest (AOI)");
    ui.add_space(2.0);
    ui.horizontal_wrapped(|ui| {
        if ui
            .small_button("Viewport")
            .on_hover_text("Use current visible globe extent as STAC search AOI")
            .clicked()
        {
            state.clear_copy_notice();
            actions.push(StacUiAction::CaptureViewportAoi);
        }
        if ui
            .selectable_label(draw_aoi_active, "Draw Box")
            .on_hover_text(
                "Hide this dialog and drag a search box on the globe (auto-restores when done or on Esc)",
            )
            .clicked()
        {
            state.clear_copy_notice();
            actions.push(StacUiAction::ToggleDrawAoiBox);
        }
        if vectors.iter().any(|v| v.has_polygons) {
            ui.menu_button("From Layer ▾", |ui| {
                for vec_layer in vectors.iter().filter(|v| v.has_polygons) {
                    if ui.button(&vec_layer.name).clicked() {
                        state.clear_copy_notice();
                        actions.push(StacUiAction::Workspace(
                            WorkspaceCommand::UseVectorAsStacAoi(vec_layer.id),
                        ));
                        ui.close();
                    }
                }
            });
        }
        if stac.has_aoi
            && ui
                .small_button("Clear")
                .on_hover_text("Clear active search AOI")
                .clicked()
        {
            state.clear_copy_notice();
            actions.push(StacUiAction::ClearAoi);
        }
    });

    if let Some(bbox) = stac.aoi_bbox {
        let label = stac.aoi_label.unwrap_or("Custom AOI");
        ui.label(
            egui::RichText::new(format!(
                "{label}: [{:.3}, {:.3}] → [{:.3}, {:.3}]",
                bbox[0], bbox[1], bbox[2], bbox[3]
            ))
            .small()
            .monospace()
            .color(theme::TEXT_MUTED),
        );
        ui.horizontal(|ui| {
            if ui
                .small_button("Copy GeoJSON")
                .on_hover_text("Copy active AOI polygon as RFC 7946 GeoJSON")
                .clicked()
            {
                actions.push(StacUiAction::CopyAoiGeoJson);
            }
            if ui
                .small_button("Copy WKT")
                .on_hover_text("Copy active AOI polygon as Well-Known Text (WKT)")
                .clicked()
            {
                actions.push(StacUiAction::CopyAoiWkt);
            }
        });
        if let Some(notice) = &state.copy_notice {
            ui.weak(egui::RichText::new(notice).small());
        }
    } else if draw_aoi_active {
        ui.colored_label(
            WARN_TEXT_COLOR,
            egui::RichText::new("Drag on the globe to draw an AOI box (Esc to cancel).").small(),
        );
    } else {
        ui.label(
            egui::RichText::new(
                "No AOI set — Search automatically uses the current viewport, or draw a box.",
            )
            .small()
            .color(theme::TEXT_MUTED),
        );
    }
}
