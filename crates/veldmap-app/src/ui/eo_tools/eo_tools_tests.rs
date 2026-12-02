use veldmap_core::tile::{BandKey, PixelFormat, TileStreamSpec};

use crate::layers::{
    LayerBandOption, LayerId, LayerSummary, LayerSummaryKind, SingleRasterSummary, TrackKind,
};
use crate::ui::layers::{LayerUiAction, LayersPanelState};
use crate::ui::stac::StacUiState;
use crate::ui::test_harness::{
    HeadlessUiHarness, VIEWPORT_DESKTOP, VIEWPORT_NARROW, assert_finite_panel_rect,
    base_layer_summary, base_single_raster_summary, output_contains_text, sample_cop_dem_layer,
};

use super::quick_help::show_quick_help_window;
use super::{
    EoToolKind, EoToolPlacement, EoToolsAction, EoToolsInputs, EoToolsState, show_eo_tools_docked,
    show_eo_tools_floating,
};

fn sample_dsm_layer(id: LayerId) -> LayerSummary {
    let spec = TileStreamSpec::new(BandKey::Index(0), PixelFormat::R32Float, 0, 0);
    LayerSummary {
        source_pixel_size_m: Some((1.0, 1.0)),
        crs_label: "EPSG:32611".to_owned(),
        sample_info: "1 ch, F32".to_owned(),
        ..base_layer_summary(
            id,
            "local_dsm.tif",
            LayerSummaryKind::SingleRaster(SingleRasterSummary {
                band_options: vec![LayerBandOption {
                    label: "Band 1 (DSM)".to_owned(),
                    short_label: "B1".to_owned(),
                    spec,
                    track: TrackKind::Scientific,
                }],
                vertical_geokey_label: Some("m".to_owned()),
                ..base_single_raster_summary("local_dsm.tif", spec, TrackKind::Scientific)
            }),
        )
    }
}

#[test]
fn eo_tools_floating_and_docked_smoke_chm_handoff_and_placement_toggle_at_both_viewports() {
    let dsm_id = LayerId::from_raw_for_test(41);
    let dem_id = LayerId::from_raw_for_test(42);
    let dsm_only = vec![sample_dsm_layer(dsm_id)];
    let dsm_and_dem = vec![sample_dsm_layer(dsm_id), sample_cop_dem_layer(dem_id)];

    for viewport in [VIEWPORT_DESKTOP, VIEWPORT_NARROW] {
        let mut harness = HeadlessUiHarness::new(viewport);
        let mut layers_state = LayersPanelState::default();
        let mut stac_state = StacUiState::default();
        let mut eo_state = EoToolsState::default();

        // 1. Open BandExpr Builder on CHM recipe without DEM present -> shows
        //    single unified CHM helper and clicking "Add Global COP-DEM 30 m" emits AttachCopDemGlo30.
        layers_state.select_band_math_recipe("chm");
        eo_state.open_tool(EoToolKind::BandMathBuilder);
        assert_eq!(eo_state.active_tool, Some(EoToolKind::BandMathBuilder));
        assert_eq!(eo_state.placement, EoToolPlacement::Floating);

        let settled = harness.run_two_frames(|ui| {
            show_eo_tools_floating(
                ui.ctx(),
                EoToolsInputs {
                    layer_summaries: &dsm_only,
                    vector_summaries: &[],
                    xyz_overlays: &[],
                    xyz_profile_names: &[],
                    unavailable_notices: &[],
                    stac: None,
                    draw_aoi_active: false,
                    layers_state: &mut layers_state,
                    stac_state: &mut stac_state,
                    state: &mut eo_state,
                },
            )
            .map(|(_, rect)| rect)
        });
        let win_rect = settled.value.expect("floating EO Tools window rect");
        assert_finite_panel_rect(win_rect, viewport);
        assert!(output_contains_text(
            &settled.output.shapes,
            "CHM = Local DSM − DEM"
        ));
        assert!(
            !output_contains_text(&settled.output.shapes, "Attach COP-DEM GLO-30"),
            "duplicate legacy CHM banner must not render alongside unified inline helper"
        );

        let attach_act = harness.click_text("Add Global COP-DEM 30 m", |ui| {
            show_eo_tools_floating(
                ui.ctx(),
                EoToolsInputs {
                    layer_summaries: &dsm_only,
                    vector_summaries: &[],
                    xyz_overlays: &[],
                    xyz_profile_names: &[],
                    unavailable_notices: &[],
                    stac: None,
                    draw_aoi_active: false,
                    layers_state: &mut layers_state,
                    stac_state: &mut stac_state,
                    state: &mut eo_state,
                },
            )
            .and_then(|(out, _)| out.eo_actions.into_iter().next())
        });
        assert_eq!(attach_act, Some(EoToolsAction::AttachCopDemGlo30));

        // 1b. Switching away from CHM to NDVI immediately clears the CHM helper (no stale banner).
        layers_state.select_band_math_recipe("ndvi");
        let ndvi_frame = harness.run_two_frames(|ui| {
            show_eo_tools_floating(
                ui.ctx(),
                EoToolsInputs {
                    layer_summaries: &dsm_only,
                    vector_summaries: &[],
                    xyz_overlays: &[],
                    xyz_profile_names: &[],
                    unavailable_notices: &[],
                    stac: None,
                    draw_aoi_active: false,
                    layers_state: &mut layers_state,
                    stac_state: &mut stac_state,
                    state: &mut eo_state,
                },
            )
            .map(|(_, rect)| rect)
        });
        assert!(
            !output_contains_text(&ndvi_frame.output.shapes, "CHM = Local DSM − DEM"),
            "CHM helper must clear immediately when switching recipe to NDVI"
        );
        layers_state.select_band_math_recipe("chm");

        // 2. Clicking "Dock" switches placement to DockedLeft and renders as a
        //    finite left panel with DSM + COP-DEM GLO-30 ready.
        let _ = harness.click_text("Dock", |ui| {
            show_eo_tools_floating(
                ui.ctx(),
                EoToolsInputs {
                    layer_summaries: &dsm_and_dem,
                    vector_summaries: &[],
                    xyz_overlays: &[],
                    xyz_profile_names: &[],
                    unavailable_notices: &[],
                    stac: None,
                    draw_aoi_active: false,
                    layers_state: &mut layers_state,
                    stac_state: &mut stac_state,
                    state: &mut eo_state,
                },
            );
            Some(())
        });
        assert_eq!(eo_state.placement, EoToolPlacement::DockedLeft);

        let docked = harness.run_two_frames(|ui| {
            show_eo_tools_docked(
                ui,
                EoToolsInputs {
                    layer_summaries: &dsm_and_dem,
                    vector_summaries: &[],
                    xyz_overlays: &[],
                    xyz_profile_names: &[],
                    unavailable_notices: &[],
                    stac: None,
                    draw_aoi_active: false,
                    layers_state: &mut layers_state,
                    stac_state: &mut stac_state,
                    state: &mut eo_state,
                },
            )
            .map(|(_, rect)| rect)
        });
        let dock_rect = docked.value.expect("docked EO Tools rect");
        assert_finite_panel_rect(dock_rect, viewport);

        // 3. Clicking "Create Layer" with DSM + COP-DEM GLO-30 emits CreateBandMath for "chm".
        let create_act = harness.click_text("Create Layer", |ui| {
            show_eo_tools_docked(
                ui,
                EoToolsInputs {
                    layer_summaries: &dsm_and_dem,
                    vector_summaries: &[],
                    xyz_overlays: &[],
                    xyz_profile_names: &[],
                    unavailable_notices: &[],
                    stac: None,
                    draw_aoi_active: false,
                    layers_state: &mut layers_state,
                    stac_state: &mut stac_state,
                    state: &mut eo_state,
                },
            )
            .and_then(|(out, _)| out.layer_actions.into_iter().next())
        });
        assert!(
            matches!(
                create_act,
                Some(LayerUiAction::CreateBandMath(ref spec))
                    if spec.recipe_id.as_deref() == Some("chm")
                        && spec.requires_vertical_metres
                        && spec.inputs.len() == 2
                        && spec.inputs[0].layer_id == dsm_id
                        && spec.inputs[1].layer_id == dem_id
            ),
            "expected CHM CreateBandMath pairing (DSM, COP-DEM), got {create_act:?}"
        );

        // 4. Switching to "Raw Layer Stack" tab updates active_tool cleanly.
        let _ = harness.click_text("Raw Layer Stack", |ui| {
            show_eo_tools_docked(
                ui,
                EoToolsInputs {
                    layer_summaries: &dsm_and_dem,
                    vector_summaries: &[],
                    xyz_overlays: &[],
                    xyz_profile_names: &[],
                    unavailable_notices: &[],
                    stac: None,
                    draw_aoi_active: false,
                    layers_state: &mut layers_state,
                    stac_state: &mut stac_state,
                    state: &mut eo_state,
                },
            );
            Some(())
        });
        assert_eq!(eo_state.active_tool, Some(EoToolKind::RawLayerStack));
    }
}

#[test]
fn quick_help_popover_renders_shortcuts_and_closes_at_both_viewports() {
    for viewport in [VIEWPORT_DESKTOP, VIEWPORT_NARROW] {
        let mut harness = HeadlessUiHarness::new(viewport);
        let mut open = true;
        let settled = harness
            .run_two_frames(|ui| show_quick_help_window(ui.ctx(), "Test GPU (Vulkan)", &mut open));
        let rect = settled.value.expect("Quick-Start Help window rect");
        assert_finite_panel_rect(rect, viewport);
        assert!(output_contains_text(&settled.output.shapes, "F1"));
        assert!(output_contains_text(
            &settled.output.shapes,
            "Ctrl/Cmd + Shift + C"
        ));

        let _ = harness.click_text("Close", |ui| {
            let _ = show_quick_help_window(ui.ctx(), "Test GPU (Vulkan)", &mut open);
            Some(())
        });
        assert!(!open, "clicking Close must dismiss Quick-Start Help");
    }
}
