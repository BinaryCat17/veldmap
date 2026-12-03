use eframe::egui;
use veldmap_core::clock::SceneTemporalMode;
use veldmap_core::domain::QaMaskSchema;
use veldmap_core::expr::DiffSign;

use crate::colormap::ColormapId;
use crate::layers::{
    BandMathSummary, CatalogMosaicCompareMode, CatalogMosaicLens, CatalogMosaicSummary, LayerId,
    LayerSummary, LayerSummaryKind,
};
use crate::storage::settings::BasemapSelection;
use crate::ui::WorkspaceCommand;
use crate::ui::test_harness::{
    HeadlessUiHarness, VIEWPORT_DESKTOP, VIEWPORT_NARROW, assert_finite_panel_rect,
    base_layer_summary, base_vector_summary, output_contains_text, sample_cop_dem_layer,
};
use crate::vectors::{VectorFormatKind, VectorLayerId};

use super::{
    LayerUiAction, LayersPanelInputs, LayersPanelState, count_visible_layers, show_layers_floating,
};

fn sample_sentinel2_layer(id: LayerId) -> LayerSummary {
    base_layer_summary(
        id,
        "Sentinel-2 L2A Live",
        LayerSummaryKind::CatalogMosaic(Box::new(CatalogMosaicSummary {
            sensor_profile_id: Some("sentinel-2-l2a".to_owned()),
            lens: CatalogMosaicLens::TrueColor,
            active_stream_kind: None,
            temporal_mode: SceneTemporalMode::SinglePass,
            epoch_b_date: "2026-07-15".to_owned(),
            epoch_a_date: None,
            winning_center_date: None,
            discovered_ticks: Vec::new(),
            max_cloud_cover: 20.0,
            compare: CatalogMosaicCompareMode::Single,
            has_clock_comparison: false,
            too_coarse: false,
            required_mpp: 150.0,
            max_tiles: 6,
            visible_mgrs_count: 2,
            visible_open_scenes: 2,
            loading_scenes: 0,
            discovering_pages: 0,
            hydrating_items: 0,
            failed_scenes: 0,
            last_error: None,
            diff_colormap: ColormapId::RdBu,
            diff_invert_colormap: false,
            diff_stretch_min: -0.5,
            diff_stretch_max: 0.5,
            band_math: BandMathSummary {
                width: 1024,
                height: 1024,
                recipe_label: "True Color".to_owned(),
                formula_display: String::new(),
                is_scalar: false,
                diff_sign: DiffSign::PostMinusPre,
                inputs: Vec::new(),
                qa_label: None,
                has_qa: true,
                qa_schema: QaMaskSchema::sentinel2_scl(),
                qa_mask_enabled: true,
                qa_mask_bits: 0,
                unit_warning: None,
                colormap: ColormapId::RdYlGn,
                invert_colormap: false,
                stretch_min: -0.2,
                stretch_max: 0.9,
                rgb_min: [0.0; 3],
                rgb_max: [0.3; 3],
                rgb_gamma: 1.0,
            },
        })),
    )
}

#[test]
fn empty_layers_card_renders_calm_zero_demo_state_and_pinned_footer() {
    for (mut harness, viewport) in [
        (HeadlessUiHarness::desktop(), VIEWPORT_DESKTOP),
        (HeadlessUiHarness::narrow(), VIEWPORT_NARROW),
    ] {
        let vp = egui::Rect::from_min_size(egui::Pos2::ZERO, viewport);
        let mut state = LayersPanelState::default();
        let settled = harness.run_two_frames(|ui| {
            show_layers_floating(
                ui.ctx(),
                vp,
                LayersPanelInputs {
                    active_basemap: BasemapSelection::BundledBlueMarble,
                    custom_xyz_configured: false,
                    layer_summaries: &[],
                    vector_summaries: &[],
                    xyz_overlays: &[],
                    xyz_profile_names: &[],
                    unavailable_notices: &[],
                    state: &mut state,
                },
            )
        });
        let rect = settled.value.1;
        assert_finite_panel_rect(rect, viewport);
        assert!(rect.width() <= 280.0);
        assert!(output_contains_text(
            &settled.output.shapes,
            "Open Local File…"
        ));
        assert!(output_contains_text(
            &settled.output.shapes,
            "Add Live Sentinel-2 (10 m)"
        ));
        assert!(output_contains_text(
            &settled.output.shapes,
            "Add Global Terrain (30 m)"
        ));
        assert!(output_contains_text(
            &settled.output.shapes,
            "BASEMAP & TERRAIN"
        ));

        let live_s2_act = harness.click_text("Add Live Sentinel-2 (10 m)", |ui| {
            show_layers_floating(
                ui.ctx(),
                vp,
                LayersPanelInputs {
                    active_basemap: BasemapSelection::BundledBlueMarble,
                    custom_xyz_configured: false,
                    layer_summaries: &[],
                    vector_summaries: &[],
                    xyz_overlays: &[],
                    xyz_profile_names: &[],
                    unavailable_notices: &[],
                    state: &mut state,
                },
            )
            .0
            .actions
            .into_iter()
            .next()
        });
        assert!(matches!(live_s2_act, Some(LayerUiAction::AddLiveSentinel2)));
    }
}

#[test]
fn unified_layers_card_renders_calm_status_vector_actions_and_honest_visible_count() {
    let s2_id = LayerId::from_raw_for_test(1);
    let dem_id = LayerId::from_raw_for_test(2);
    let vec_id = VectorLayerId::from_raw_for_test(3);

    let mut hidden_dem = sample_cop_dem_layer(dem_id);
    hidden_dem.visible = false;
    let layers = vec![sample_sentinel2_layer(s2_id), hidden_dem];

    let mut dirty_vec = base_vector_summary(vec_id, "Survey Parcels");
    dirty_vec.is_dirty = true;
    let vectors = vec![dirty_vec];

    assert_eq!(count_visible_layers(&layers, &vectors, &[]), 2);

    let mut harness = HeadlessUiHarness::desktop();
    let vp = egui::Rect::from_min_size(egui::Pos2::ZERO, VIEWPORT_DESKTOP);
    let mut state = LayersPanelState::default();

    let settled = harness.run_two_frames(|ui| {
        show_layers_floating(
            ui.ctx(),
            vp,
            LayersPanelInputs {
                active_basemap: BasemapSelection::BundledBlueMarble,
                custom_xyz_configured: false,
                layer_summaries: &layers,
                vector_summaries: &vectors,
                xyz_overlays: &[],
                xyz_profile_names: &[],
                unavailable_notices: &[],
                state: &mut state,
            },
        )
    });
    assert!(output_contains_text(
        &settled.output.shapes,
        "Ready · 10 m Sentinel-2"
    ));
    // Raw pool telemetry must NOT clutter the card surface (lives in tooltip).
    assert!(!output_contains_text(
        &settled.output.shapes,
        "2 open · 2 MGRS"
    ));
    assert!(output_contains_text(&settled.output.shapes, "● Unsaved"));
    assert!(output_contains_text(&settled.output.shapes, "Table"));
    assert!(output_contains_text(&settled.output.shapes, "Analyze"));
    assert!(output_contains_text(&settled.output.shapes, "Edit"));

    // Clicking `● Unsaved` emits SaveVectorLayer (.gpkg).
    let save_act = harness.click_text("● Unsaved", |ui| {
        show_layers_floating(
            ui.ctx(),
            vp,
            LayersPanelInputs {
                active_basemap: BasemapSelection::BundledBlueMarble,
                custom_xyz_configured: false,
                layer_summaries: &layers,
                vector_summaries: &vectors,
                xyz_overlays: &[],
                xyz_profile_names: &[],
                unavailable_notices: &[],
                state: &mut state,
            },
        )
        .0
        .actions
        .into_iter()
        .find(|a| matches!(a, LayerUiAction::SaveVectorLayer { .. }))
    });
    assert!(matches!(
        save_act,
        Some(LayerUiAction::SaveVectorLayer {
            id,
            format: VectorFormatKind::GeoPackage,
        }) if id == vec_id
    ));

    // Clicking `Table` emits OpenVectorTable(vec_id).
    let table_act = harness.click_text("Table", |ui| {
        show_layers_floating(
            ui.ctx(),
            vp,
            LayersPanelInputs {
                active_basemap: BasemapSelection::BundledBlueMarble,
                custom_xyz_configured: false,
                layer_summaries: &layers,
                vector_summaries: &vectors,
                xyz_overlays: &[],
                xyz_profile_names: &[],
                unavailable_notices: &[],
                state: &mut state,
            },
        )
        .0
        .actions
        .into_iter()
        .find(|a| matches!(a, LayerUiAction::OpenVectorTable(_)))
    });
    assert!(matches!(
        table_act,
        Some(LayerUiAction::OpenVectorTable(id)) if id == vec_id
    ));

    // Clicking `Analyze` emits WorkspaceCommand::AnalyzeVectorAoi(vec_id).
    let analyze_act = harness.click_text("Analyze", |ui| {
        show_layers_floating(
            ui.ctx(),
            vp,
            LayersPanelInputs {
                active_basemap: BasemapSelection::BundledBlueMarble,
                custom_xyz_configured: false,
                layer_summaries: &layers,
                vector_summaries: &vectors,
                xyz_overlays: &[],
                xyz_profile_names: &[],
                unavailable_notices: &[],
                state: &mut state,
            },
        )
        .0
        .actions
        .into_iter()
        .find(|a| {
            matches!(
                a,
                LayerUiAction::Workspace(WorkspaceCommand::AnalyzeVectorAoi(_))
            )
        })
    });
    assert!(matches!(
        analyze_act,
        Some(LayerUiAction::Workspace(WorkspaceCommand::AnalyzeVectorAoi(id))) if id == vec_id
    ));
}
