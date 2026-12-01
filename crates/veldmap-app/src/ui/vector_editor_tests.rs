use std::path::PathBuf;

use veldmap_core::geo::{AttributeType, AttributeValue, PlanarAreaWarning, VectorMeshTruncation};

use crate::ui::test_harness::{
    HeadlessUiHarness, VIEWPORT_DESKTOP, VIEWPORT_NARROW, assert_finite_panel_rect,
    output_contains_text,
};
use crate::vectors::{
    EditAttributeField, EditGeometryMetrics, EditSavePolicy, VectorEditTool, VectorEditorSummary,
    VectorFormatKind, VectorLayerId, VectorLayerSummary, VectorStyle,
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
        id: VectorLayerId::from_raw_for_test(3),
        name: "Cadastral Parcels".to_owned(),
        path: PathBuf::from("parcels.shp"),
        format: VectorFormatKind::Shapefile,
        source_crs_label: Some("EPSG:32632".to_owned()),
        datum_warning: None,
        is_web_mercator: false,
        visible: true,
        opacity: 1.0,
        outline_only: false,
        style: VectorStyle::default(),
        columns: Vec::new(),
        feature_count: 2,
        triangle_count: 4,
        line_segment_count: 8,
        point_count: 0,
        truncated: VectorMeshTruncation::default(),
        footprint: None,
        has_polygons: true,
        is_dirty: true,
        color_rgb: [72, 198, 255],
    }]
}

#[test]
fn vector_editor_window_renders_and_emits_actions_at_desktop_and_narrow_viewports() {
    let layers = sample_vector_layers();
    let shp_policy = EditSavePolicy::RequireSaveAs {
        reason: "ESRI Shapefiles (.shp) are read-only — use Save As .gpkg or .geojson.".to_owned(),
    };

    for (mut harness, viewport) in [
        (HeadlessUiHarness::desktop(), VIEWPORT_DESKTOP),
        (HeadlessUiHarness::narrow(), VIEWPORT_NARROW),
    ] {
        let mut ui_state = VectorEditorUiState::default();
        let summary = sample_editor_summary(shp_policy.clone(), VectorEditTool::SelectAndEdit);

        let settled = harness.run_two_frames(|ui| {
            show_vector_editor_window(ui.ctx(), &summary, &layers, &mut ui_state)
        });
        let (_, win_rect) = settled.value;
        let rect = win_rect.expect("Boundary Editor window must render");
        assert_finite_panel_rect(rect, viewport);
        assert!(output_contains_text(
            &settled.output.shapes,
            "Boundary Editor (Unsaved"
        ));
        assert!(output_contains_text(&settled.output.shapes, "Geodesic:"));
        assert!(output_contains_text(&settled.output.shapes, "Planar:"));
        assert!(output_contains_text(&settled.output.shapes, "read-only"));

        let draw_act = harness.click_text("Draw Polygon", |ui| {
            let (acts, _) = show_vector_editor_window(ui.ctx(), &summary, &layers, &mut ui_state);
            acts.into_iter().next()
        });
        assert_eq!(
            draw_act,
            Some(VectorEditorAction::SetTool(VectorEditTool::DrawPolygon))
        );

        let save_gpkg_act = harness.click_text("Save As .gpkg…", |ui| {
            let (acts, _) = show_vector_editor_window(ui.ctx(), &summary, &layers, &mut ui_state);
            acts.into_iter().next()
        });
        assert_eq!(save_gpkg_act, Some(VectorEditorAction::SaveAsGeoPackage));

        let zonal_act = harness.click_text("Use in Zonal Analytics", |ui| {
            let (acts, _) = show_vector_editor_window(ui.ctx(), &summary, &layers, &mut ui_state);
            acts.into_iter().next()
        });
        assert_eq!(
            zonal_act,
            Some(VectorEditorAction::Workspace(
                WorkspaceCommand::AnalyzeVectorAoi(VectorLayerId::from_raw_for_test(3))
            ))
        );

        let draft_summary = sample_editor_summary(shp_policy.clone(), VectorEditTool::DrawPolygon);
        let finish_act = harness.click_text("Finish", |ui| {
            let (acts, _) =
                show_vector_editor_window(ui.ctx(), &draft_summary, &layers, &mut ui_state);
            acts.into_iter().next()
        });
        assert_eq!(finish_act, Some(VectorEditorAction::FinishDraft));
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
