use std::path::PathBuf;

use veldmap_core::geo::{AttributeType, AttributeValue, PlanarAreaWarning};

use crate::ui::shell::{ActiveModePill, ModePillAction, show_mode_pill};
use crate::ui::test_harness::{
    HeadlessUiHarness, VIEWPORT_DESKTOP, VIEWPORT_NARROW, assert_finite_panel_rect,
    base_vector_summary, output_contains_text,
};
use crate::vectors::{
    EditAttributeField, EditGeometryMetrics, EditSavePolicy, VectorEditTool, VectorEditorSummary,
    VectorFormatKind, VectorLayerId, VectorLayerSummary,
};

use super::*;

fn sample_editor_summary(save_policy: EditSavePolicy, tool: VectorEditTool) -> VectorEditorSummary {
    VectorEditorSummary {
        active: true,
        target_layer_id: Some(VectorLayerId::from_raw_for_test(3)),
        target_layer_name: "Cadastral Parcels".to_owned(),
        source_crs_label: "EPSG:32632 (UTM 32N)".to_owned(),
        is_dirty: true,
        tool,
        save_policy,
        feature_count: 2,
        has_polygons: true,
        selected_row: Some(0),
        selected_feature_id: Some("P-001".to_owned()),
        selected_feature_name: "North Meadow".to_owned(),
        selected_attributes: vec![
            EditAttributeField {
                name: "owner".to_owned(),
                data_type: AttributeType::Text,
                value: AttributeValue::Text("A. Lindqvist".to_owned()),
            },
            EditAttributeField {
                name: "verified".to_owned(),
                data_type: AttributeType::Bool,
                value: AttributeValue::Bool(true),
            },
        ],
        selected_vertex_count: 4,
        selected_vertex_index: Some(1),
        can_delete_selected_vertex: true,
        draft_vertex_count: if matches!(tool, VectorEditTool::DrawPolygon) {
            3
        } else {
            0
        },
        can_finish_draft: matches!(tool, VectorEditTool::DrawPolygon),
        can_undo: true,
        can_redo: true,
        live_metrics: Some(EditGeometryMetrics {
            geometry_kind: "Polygon",
            vertex_count: 4,
            geodesic_length_m: None,
            planar_length_m: None,
            geodesic_perimeter_m: Some(1_240.0),
            geodesic_area_m2: Some(92_400.0),
            planar_perimeter_m: Some(1_241.0),
            planar_area_m2: Some(92_450.0),
            planar_warning: Some(PlanarAreaWarning::WebMercatorDistortion),
            point_coords: None,
        }),
        notice: None,
    }
}

fn sample_vector_layers() -> Vec<VectorLayerSummary> {
    vec![VectorLayerSummary {
        path: PathBuf::from("parcels.shp"),
        format: VectorFormatKind::Shapefile,
        source_crs_label: Some("EPSG:32632".to_owned()),
        is_dirty: true,
        ..base_vector_summary(VectorLayerId::from_raw_for_test(3), "Cadastral Parcels")
    }]
}

#[test]
fn draw_edit_mode_pill_and_feature_properties_card_render_and_emit_actions() {
    let layers = sample_vector_layers();
    let shp_policy = EditSavePolicy::RequireSaveAs {
        reason: "ESRI Shapefiles (.shp) are read-only — use Save As .gpkg or .geojson.".to_owned(),
    };

    for (mut harness, viewport) in [
        (HeadlessUiHarness::desktop(), VIEWPORT_DESKTOP),
        (HeadlessUiHarness::narrow(), VIEWPORT_NARROW),
    ] {
        let vp = egui::Rect::from_min_size(egui::Pos2::ZERO, viewport);
        let safe = egui::Rect::from_min_max(
            egui::pos2(10.0, 54.0),
            egui::pos2(viewport.x - 58.0, viewport.y - 24.0),
        );
        let mut ui_state = VectorEditorUiState {
            attributes_open: true,
            ..VectorEditorUiState::default()
        };
        let summary = sample_editor_summary(shp_policy.clone(), VectorEditTool::SelectAndEdit);

        // 1. Anchored Feature Properties card renders Geodesic + Planar metrics and read-only note.
        let settled = harness.run_two_frames(|ui| {
            show_feature_properties_card(ui.ctx(), safe, &summary, &mut ui_state)
        });
        let (_, card_rect) = settled.value;
        let rect = card_rect.expect("Feature Properties card must render when attributes_open");
        assert_finite_panel_rect(rect, viewport);
        assert!(rect.width() <= 290.0);
        assert!(output_contains_text(
            &settled.output.shapes,
            "Feature Properties (Unsaved"
        ));
        assert!(output_contains_text(&settled.output.shapes, "Geodesic:"));
        assert!(output_contains_text(&settled.output.shapes, "Planar:"));
        assert!(output_contains_text(&settled.output.shapes, "read-only"));

        // 2. Unified Draw/Edit Mode Pill switches to Polygon tool and emits FinishDraft.
        let draw_act = harness.click_text("Polygon", |ui| {
            let (acts, _) = show_mode_pill(
                ui.ctx(),
                vp,
                safe,
                ActiveModePill::EditVector {
                    summary: &summary,
                    vector_layers: &layers,
                    attributes_open: true,
                },
            );
            acts.into_iter().next()
        });
        assert!(matches!(
            draw_act,
            Some(ModePillAction::Edit(VectorEditorAction::SetTool(
                VectorEditTool::DrawPolygon
            )))
        ));

        let draft_summary = sample_editor_summary(shp_policy.clone(), VectorEditTool::DrawPolygon);
        let finish_act = harness.click_text("Finish", |ui| {
            let (acts, _) = show_mode_pill(
                ui.ctx(),
                vp,
                safe,
                ActiveModePill::EditVector {
                    summary: &draft_summary,
                    vector_layers: &layers,
                    attributes_open: true,
                },
            );
            acts.into_iter().next()
        });
        assert!(matches!(
            finish_act,
            Some(ModePillAction::Edit(VectorEditorAction::FinishDraft))
        ));
    }
}

#[test]
fn unsaved_changes_modal_renders_and_emits_save_discard_cancel_at_both_viewports() {
    let prompt = UnsavedChangesPrompt {
        title: "Unsaved Boundary Edits — Close VeldMap?".to_owned(),
        action_label: "Discard & Close".to_owned(),
        dirty_layer_names: vec!["Cadastral Parcels".to_owned()],
    };

    for (mut harness, viewport) in [
        (HeadlessUiHarness::desktop(), VIEWPORT_DESKTOP),
        (HeadlessUiHarness::narrow(), VIEWPORT_NARROW),
    ] {
        let settled = harness.run_two_frames(|ui| show_unsaved_changes_modal(ui.ctx(), &prompt));
        let (_, modal_rect) = settled.value;
        let rect = modal_rect.expect("Unsaved Changes modal must render");
        assert_finite_panel_rect(rect, viewport);
        assert!(output_contains_text(
            &settled.output.shapes,
            "Cadastral Parcels"
        ));

        let save = harness.click_text("Save…", |ui| {
            show_unsaved_changes_modal(ui.ctx(), &prompt).0
        });
        assert_eq!(save, Some(UnsavedPromptAction::Save));

        let discard = harness.click_text("Discard & Close", |ui| {
            show_unsaved_changes_modal(ui.ctx(), &prompt).0
        });
        assert_eq!(discard, Some(UnsavedPromptAction::Discard));

        let cancel = harness.click_text("Cancel", |ui| {
            show_unsaved_changes_modal(ui.ctx(), &prompt).0
        });
        assert_eq!(cancel, Some(UnsavedPromptAction::Cancel));
    }
}
