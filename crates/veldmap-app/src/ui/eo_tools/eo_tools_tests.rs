use std::path::PathBuf;

use veldmap_core::tile::{BandKey, NodataOverride, PixelFormat, TileStreamSpec};

use crate::layers::{
    DemMosaicPreset, DemMosaicSummary, LayerBandOption, LayerId, LayerSummary, LayerSummaryKind,
    LocalLensSummary, ReliefSummary, SingleRasterSummary, TrackKind,
};
use crate::terrain::{ReliefBlendMode, ReliefMode};
use crate::ui::layers::{LayerUiAction, LayersPanelState};
use crate::ui::stac::StacUiState;
use crate::ui::test_harness::{
    HeadlessUiHarness, VIEWPORT_DESKTOP, VIEWPORT_NARROW, assert_finite_panel_rect,
    output_contains_text,
};

use super::quick_help::show_quick_help_window;
use super::{
    EoToolKind, EoToolPlacement, EoToolsAction, EoToolsInputs, EoToolsState, show_eo_tools_docked,
    show_eo_tools_floating,
};

fn sample_dsm_layer(id: LayerId) -> LayerSummary {
    LayerSummary {
        id,
        name: "local_dsm.tif".to_owned(),
        is_remote: false,
        remote_url: None,
        visible: true,
        opacity: 1.0,
        source_pixel_size_m: Some((1.0, 1.0)),
        footprint: None,
        in_flight: 0,
        pass_active: false,
        crs_label: "EPSG:32611".to_owned(),
        datum_warning: None,
        sample_info: "1 ch, F32".to_owned(),
        detail_limit_level: 0,
        last_error: None,
        can_move_up: false,
        can_move_down: false,
        kind: LayerSummaryKind::SingleRaster(SingleRasterSummary {
            path: PathBuf::from("local_dsm.tif"),
            width: 512,
            height: 512,
            reloading: false,
            can_override_crs: true,
            has_crs_override: false,
            active_spec: TileStreamSpec::new(BandKey::Index(0), PixelFormat::R32Float, 0, 0),
            active_track: TrackKind::Scientific,
            nodata_override: NodataOverride::Source,
            source_nodata: None,
            band_options: vec![LayerBandOption {
                label: "Band 1 (DSM)".to_owned(),
                short_label: "B1".to_owned(),
                spec: TileStreamSpec::new(BandKey::Index(0), PixelFormat::R32Float, 0, 0),
                track: TrackKind::Scientific,
            }],
            scientific: None,
            categorical: None,
            relief: None,
            vertical_geokey_label: Some("m".to_owned()),
            local_lens: Box::new(LocalLensSummary {
                active_recipe_id: None,
                active_recipe_label: None,
                resolved_roles: Vec::new(),
                role_overrides: Vec::new(),
                available_recipe_ids: Vec::new(),
                style: None,
            }),
        }),
    }
}

fn sample_dem_mosaic_layer(id: LayerId) -> LayerSummary {
    LayerSummary {
        id,
        name: "COP-DEM GLO-30".to_owned(),
        is_remote: true,
        remote_url: None,
        visible: true,
        opacity: 0.45,
        source_pixel_size_m: Some((30.0, 30.0)),
        footprint: None,
        in_flight: 0,
        pass_active: false,
        crs_label: "EPSG:4326".to_owned(),
        datum_warning: None,
        sample_info: "COP-DEM 30 m".to_owned(),
        detail_limit_level: 0,
        last_error: None,
        can_move_up: false,
        can_move_down: false,
        kind: LayerSummaryKind::DemMosaic(Box::new(DemMosaicSummary {
            preset: DemMosaicPreset::CopDemGlo30,
            terrain_drape: true,
            open_geocells: 1,
            max_open_geocells: 16,
            visible_geocells: 1,
            loading_geocells: 0,
            ocean_geocells_cached: 0,
            failed_geocells: 0,
            last_error: None,
            too_coarse: false,
            relief: ReliefSummary {
                mode: ReliefMode::Hillshade,
                blend_mode: ReliefBlendMode::Multiply,
                sun_azimuth_deg: 315.0,
                sun_altitude_deg: 45.0,
                z_factor: 1.0,
                slope_max_deg: 45.0,
                colormap: crate::colormap::ColormapId::Inferno,
                invert_colormap: false,
                scale: 1.0,
                offset: 0.0,
                vertical_label: Some("m".to_owned()),
                gutter_fallback: false,
            },
        })),
    }
}

#[test]
fn eo_tools_floating_and_docked_smoke_chm_handoff_and_placement_toggle_at_both_viewports() {
    let dsm_id = LayerId::from_raw_for_test(41);
    let dem_id = LayerId::from_raw_for_test(42);
    let dsm_only = vec![sample_dsm_layer(dsm_id)];
    let dsm_and_dem = vec![sample_dsm_layer(dsm_id), sample_dem_mosaic_layer(dem_id)];

    for viewport in [VIEWPORT_DESKTOP, VIEWPORT_NARROW] {
        let mut harness = HeadlessUiHarness::new(viewport);
        let mut layers_state = LayersPanelState::default();
        let mut stac_state = StacUiState::default();
        let mut eo_state = EoToolsState::default();

        // 1. Open BandExpr Builder via CHM handoff without DEM present -> shows
        //    CHM banner and clicking "Attach COP-DEM GLO-30" emits AttachCopDemGlo30.
        layers_state.select_band_math_recipe("chm");
        eo_state.open_chm_builder();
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
        assert!(output_contains_text(
            &settled.output.shapes,
            "Attach COP-DEM GLO-30"
        ));

        let attach_act = harness.click_text("Attach COP-DEM GLO-30", |ui| {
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
        assert!(output_contains_text(&docked.output.shapes, "Create Layer"));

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
        assert!(output_contains_text(
            &settled.output.shapes,
            "Quick-Start Workflow"
        ));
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
