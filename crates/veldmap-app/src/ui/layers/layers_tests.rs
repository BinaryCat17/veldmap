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
use crate::ui::shell::SHELL_MARGIN_PT;
use crate::ui::test_harness::{
    HeadlessUiHarness, VIEWPORT_DESKTOP, VIEWPORT_NARROW, assert_finite_panel_rect,
    base_layer_summary, base_single_raster_summary, base_vector_summary, output_contains_text,
    sample_cop_dem_layer,
};
use crate::vectors::{VectorFormatKind, VectorLayerId};

use super::band_math_card::format_semantic_formula;
use super::card::raster_card_is_loading;
use super::{
    LayerUiAction, LayersPanelInputs, LayersPanelState, count_visible_and_total_layers,
    show_layers_floating,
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
            no_clear_imagery: false,
            discovered_ticks: Vec::new(),
            max_cloud_cover: 20.0,
            compare: CatalogMosaicCompareMode::Single,
            has_clock_comparison: false,
            too_coarse: false,
            viewport_mpp: 20.0,
            required_mpp: 150.0,
            max_tiles: 6,
            visible_mgrs_count: 2,
            visible_open_scenes: 2,
            loading_scenes: 0,
            primary_loading_scenes: 0,
            discovering_pages: 0,
            background_discovering_pages: 0,
            hydrating_items: 0,
            primary_hydrating_items: 0,
            failed_scenes: 0,
            last_error: None,
            is_offline: false,
            auto_stream_paused: false,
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
                qa_default_mask_bits: QaMaskSchema::sentinel2_scl().default_masked_bits(),
                qa_snow_user_overridden: false,
                qa_dilation_px: 1,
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
                    show_graticule: true,
                    layer_summaries: &[],
                    vector_summaries: &[],
                    xyz_overlays: &[],
                    xyz_profile_names: &[],
                    unavailable_notices: &[],
                    timeline_zoom_cta_layer: None,
                    state: &mut state,
                },
            )
        });
        let rect = settled.value.1;
        assert_finite_panel_rect(rect, viewport);
        assert!(rect.width() <= 280.0);
        assert!(
            rect.bottom() <= vp.bottom() - SHELL_MARGIN_PT + 1.0,
            "pinned footer must never push Layers card past viewport bottom - SHELL_MARGIN_PT: rect={rect:?}, vp={vp:?}"
        );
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
            "Add Global Terrain (COP-DEM 30 m)"
        ));
        assert!(output_contains_text(&settled.output.shapes, "MAP BASE"));
        assert!(output_contains_text(&settled.output.shapes, "Graticule"));
        assert!(
            !output_contains_text(&settled.output.shapes, "3D Hillshade Relief (COP-DEM 30 m)"),
            "misleading 3D Hillshade Relief footer checkbox must be removed"
        );

        let live_s2_act = harness.click_text("Add Live Sentinel-2 (10 m)", |ui| {
            show_layers_floating(
                ui.ctx(),
                vp,
                LayersPanelInputs {
                    active_basemap: BasemapSelection::BundledBlueMarble,
                    custom_xyz_configured: false,
                    show_graticule: true,
                    layer_summaries: &[],
                    vector_summaries: &[],
                    xyz_overlays: &[],
                    xyz_profile_names: &[],
                    unavailable_notices: &[],
                    timeline_zoom_cta_layer: None,
                    state: &mut state,
                },
            )
            .0
            .actions
            .into_iter()
            .next()
        });
        assert!(matches!(live_s2_act, Some(LayerUiAction::AddLiveSentinel2)));

        let graticule_act = harness.click_text("Graticule", |ui| {
            show_layers_floating(
                ui.ctx(),
                vp,
                LayersPanelInputs {
                    active_basemap: BasemapSelection::BundledBlueMarble,
                    custom_xyz_configured: false,
                    show_graticule: true,
                    layer_summaries: &[],
                    vector_summaries: &[],
                    xyz_overlays: &[],
                    xyz_profile_names: &[],
                    unavailable_notices: &[],
                    timeline_zoom_cta_layer: None,
                    state: &mut state,
                },
            )
            .0
            .actions
            .into_iter()
            .find(|a| matches!(a, LayerUiAction::SetGraticule(_)))
        });
        assert!(matches!(
            graticule_act,
            Some(LayerUiAction::SetGraticule(false))
        ));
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

    assert_eq!(
        count_visible_and_total_layers(&layers, &vectors, &[]),
        (2, 3)
    );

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
                show_graticule: false,
                layer_summaries: &layers,
                vector_summaries: &vectors,
                xyz_overlays: &[],
                xyz_profile_names: &[],
                unavailable_notices: &[],
                timeline_zoom_cta_layer: None,
                state: &mut state,
            },
        )
    });
    assert!(output_contains_text(
        &settled.output.shapes,
        "Ready · 10 m Sentinel-2"
    ));
    assert!(output_contains_text(
        &settled.output.shapes,
        "Draped on top"
    ));
    assert!(output_contains_text(&settled.output.shapes, "Style"));
    assert!(
        !output_contains_text(&settled.output.shapes, "Overrides"),
        "Overrides disclosure must be replaced by Style + overflow menu"
    );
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
                show_graticule: false,
                layer_summaries: &layers,
                vector_summaries: &vectors,
                xyz_overlays: &[],
                xyz_profile_names: &[],
                unavailable_notices: &[],
                timeline_zoom_cta_layer: None,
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
                show_graticule: false,
                layer_summaries: &layers,
                vector_summaries: &vectors,
                xyz_overlays: &[],
                xyz_profile_names: &[],
                unavailable_notices: &[],
                timeline_zoom_cta_layer: None,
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
                show_graticule: false,
                layer_summaries: &layers,
                vector_summaries: &vectors,
                xyz_overlays: &[],
                xyz_profile_names: &[],
                unavailable_notices: &[],
                timeline_zoom_cta_layer: None,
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

#[test]
fn layers_pinned_footer_never_overflows_with_many_layers_and_shimmer_tracks_real_loading() {
    let mut s2_ready = sample_sentinel2_layer(LayerId::from_raw_for_test(10));
    s2_ready.in_flight = 0;
    s2_ready.pass_active = false;
    assert!(!raster_card_is_loading(&s2_ready));

    let mut s2_streaming = sample_sentinel2_layer(LayerId::from_raw_for_test(11));
    s2_streaming.in_flight = 2;
    assert!(raster_card_is_loading(&s2_streaming));

    let mut s2_coarse = sample_sentinel2_layer(LayerId::from_raw_for_test(12));
    s2_coarse.in_flight = 1;
    if let LayerSummaryKind::CatalogMosaic(ref mut cm) = s2_coarse.kind {
        cm.too_coarse = true;
    }
    assert!(
        !raster_card_is_loading(&s2_coarse),
        "zoomed-out too_coarse mosaic must never show loading shimmer"
    );

    // Background Priority-2 discovery / fallback stack opens must NOT leave
    // loading shimmer or `"Streaming 10 m Sentinel-2…"` stuck when primary is ready.
    let mut s2_bg_only = sample_sentinel2_layer(LayerId::from_raw_for_test(13));
    s2_bg_only.in_flight = 0;
    s2_bg_only.pass_active = false;
    if let LayerSummaryKind::CatalogMosaic(ref mut cm) = s2_bg_only.kind {
        cm.background_discovering_pages = 3;
        cm.loading_scenes = 2;
        cm.primary_loading_scenes = 0;
        cm.hydrating_items = 2;
        cm.primary_hydrating_items = 0;
        let (status_text, tooltip_text, _) =
            super::catalog_mosaic::catalog_mosaic_calm_status(cm, false);
        assert_eq!(status_text, "Ready · 10 m Sentinel-2");
        assert!(tooltip_text.contains("3 timeline bg"));
    }
    assert!(
        !raster_card_is_loading(&s2_bg_only),
        "background P2 discovery or fallback scene opens must not leave card loading stuck"
    );

    // Blocking Priority-1 discovery MUST show loading shimmer & Streaming status.
    let mut s2_p1 = sample_sentinel2_layer(LayerId::from_raw_for_test(14));
    s2_p1.in_flight = 0;
    s2_p1.pass_active = false;
    if let LayerSummaryKind::CatalogMosaic(ref mut cm) = s2_p1.kind {
        cm.discovering_pages = 1;
        let (status_text, _, _) = super::catalog_mosaic::catalog_mosaic_calm_status(cm, false);
        assert_eq!(status_text, "Streaming 10 m Sentinel-2…");
    }
    assert!(raster_card_is_loading(&s2_p1));

    // When visible_open_scenes == 0, surface error, offline, and paused cleanly.
    let mut s2_empty = sample_sentinel2_layer(LayerId::from_raw_for_test(15));
    if let LayerSummaryKind::CatalogMosaic(ref mut cm) = s2_empty.kind {
        cm.visible_open_scenes = 0;
        cm.last_error = Some("HTTP 503".to_owned());
        let (status_err, _, warn_err) =
            super::catalog_mosaic::catalog_mosaic_calm_status(cm, false);
        assert_eq!(status_err, "Scene load failed");
        assert!(warn_err);

        cm.last_error = None;
        cm.failed_scenes = 0;
        cm.is_offline = true;
        let (status_off, _, warn_off) =
            super::catalog_mosaic::catalog_mosaic_calm_status(cm, false);
        assert_eq!(status_off, "Offline · no cached scene");
        assert!(warn_off);

        cm.is_offline = false;
        cm.auto_stream_paused = true;
        let (status_paused, _, warn_paused) =
            super::catalog_mosaic::catalog_mosaic_calm_status(cm, false);
        assert_eq!(status_paused, "Streaming paused (Metered)");
        assert!(warn_paused);
    }

    // Tall stack of 8 layers to stress pinned footer reserve on narrow 900x700 viewport
    // (layers render in `.rev()` order, so place Sentinel-2 cards last so they sit above the fold).
    let mut stack = Vec::new();
    for raw in 20..25 {
        stack.push(sample_cop_dem_layer(LayerId::from_raw_for_test(raw)));
    }
    stack.push(s2_coarse);
    stack.push(s2_streaming);
    stack.push(s2_ready);
    let mut harness = HeadlessUiHarness::narrow();
    let vp = egui::Rect::from_min_size(egui::Pos2::ZERO, VIEWPORT_NARROW);
    let mut state = LayersPanelState::default();
    let settled = harness.run_two_frames(|ui| {
        show_layers_floating(
            ui.ctx(),
            vp,
            LayersPanelInputs {
                active_basemap: BasemapSelection::EoxSentinel2Cloudless,
                custom_xyz_configured: false,
                show_graticule: false,
                layer_summaries: &stack,
                vector_summaries: &[],
                xyz_overlays: &[],
                xyz_profile_names: &[],
                unavailable_notices: &[],
                timeline_zoom_cta_layer: None,
                state: &mut state,
            },
        )
    });
    let rect = settled.value.1;
    assert_finite_panel_rect(rect, VIEWPORT_NARROW);
    assert!(
        rect.bottom() <= vp.bottom() - SHELL_MARGIN_PT + 1.0,
        "tall layer stack must keep pinned footer inside viewport: rect={rect:?}, vp={vp:?}"
    );
    assert!(output_contains_text(
        &settled.output.shapes,
        "EOX Sentinel-2 Cloudless ▾"
    ));
    assert!(output_contains_text(
        &settled.output.shapes,
        "Streaming 10 m Sentinel-2…"
    ));
    assert!(output_contains_text(
        &settled.output.shapes,
        "Ready · 10 m Sentinel-2"
    ));
}

#[test]
fn layers_card_index_dropdown_rules_and_dem_adjust_omit_duplicate_relief_dropdown() {
    use crate::layers::{LayerBandOption, LocalLensSummary, SingleRasterSummary, TrackKind};
    use veldmap_core::tile::{BandKey, PixelFormat, TileStreamSpec};

    let s2_id = LayerId::from_raw_for_test(30);
    let single_id = LayerId::from_raw_for_test(31);
    let dem_id = LayerId::from_raw_for_test(32);

    let b0 = TileStreamSpec::new(BandKey::Index(0), PixelFormat::R32Float, 0, 0);
    let mk_opt = |idx: u16, lbl: &str| LayerBandOption {
        label: lbl.to_owned(),
        short_label: format!("B{}", idx + 1),
        spec: TileStreamSpec::new(BandKey::Index(idx), PixelFormat::R32Float, 0, 0),
        track: TrackKind::Scientific,
    };
    let multispectral_local = base_layer_summary(
        single_id,
        "drone_rgbn.tif",
        LayerSummaryKind::SingleRaster(SingleRasterSummary {
            band_options: vec![
                mk_opt(0, "Band 1 (Red)"),
                mk_opt(1, "Band 2 (Green)"),
                mk_opt(2, "Band 3 (Blue)"),
                mk_opt(3, "Band 4 (NIR)"),
            ],
            local_lens: Box::new(LocalLensSummary {
                active_recipe_id: None,
                active_recipe_label: None,
                available_recipe_ids: vec!["ndvi".to_owned()],
                resolved_roles: Vec::new(),
                role_overrides: Vec::new(),
                style: None,
            }),
            ..base_single_raster_summary("drone_rgbn.tif", b0, TrackKind::Scientific)
        }),
    );

    let vp = egui::Rect::from_min_size(egui::Pos2::ZERO, VIEWPORT_DESKTOP);

    // 1. CatalogMosaic inline Index ComboBox uses plain-English ProductRecipe::label
    //    in the open menu and omits "Custom Band Math…".
    {
        let mut harness = HeadlessUiHarness::desktop();
        let mut state = LayersPanelState::default();
        let layers = vec![sample_sentinel2_layer(s2_id)];
        let _ = harness.click_text("True Color", |ui| {
            let _ = show_layers_floating(
                ui.ctx(),
                vp,
                LayersPanelInputs {
                    active_basemap: BasemapSelection::BundledBlueMarble,
                    custom_xyz_configured: false,
                    show_graticule: false,
                    layer_summaries: &layers,
                    vector_summaries: &[],
                    xyz_overlays: &[],
                    xyz_profile_names: &[],
                    unavailable_notices: &[],
                    timeline_zoom_cta_layer: None,
                    state: &mut state,
                },
            );
            Option::<()>::None
        });
        let popup = harness.run_frame(Vec::new(), |ui| {
            show_layers_floating(
                ui.ctx(),
                vp,
                LayersPanelInputs {
                    active_basemap: BasemapSelection::BundledBlueMarble,
                    custom_xyz_configured: false,
                    show_graticule: false,
                    layer_summaries: &layers,
                    vector_summaries: &[],
                    xyz_overlays: &[],
                    xyz_profile_names: &[],
                    unavailable_notices: &[],
                    timeline_zoom_cta_layer: None,
                    state: &mut state,
                },
            )
        });
        assert!(output_contains_text(
            &popup.output.shapes,
            "NDVI (Vegetation)"
        ));
        assert!(
            !output_contains_text(&popup.output.shapes, "Custom Band Math…"),
            "CatalogMosaic inline Index dropdown must NOT include Custom Band Math…"
        );
    }

    // 2. SingleRaster (multispectral) inline Index ComboBox includes "Custom Band Math…".
    {
        let mut harness = HeadlessUiHarness::desktop();
        let mut state = LayersPanelState::default();
        let layers = vec![multispectral_local];
        let _ = harness.click_text("Raw / Native Bands", |ui| {
            let _ = show_layers_floating(
                ui.ctx(),
                vp,
                LayersPanelInputs {
                    active_basemap: BasemapSelection::BundledBlueMarble,
                    custom_xyz_configured: false,
                    show_graticule: false,
                    layer_summaries: &layers,
                    vector_summaries: &[],
                    xyz_overlays: &[],
                    xyz_profile_names: &[],
                    unavailable_notices: &[],
                    timeline_zoom_cta_layer: None,
                    state: &mut state,
                },
            );
            Option::<()>::None
        });
        let popup = harness.run_frame(Vec::new(), |ui| {
            show_layers_floating(
                ui.ctx(),
                vp,
                LayersPanelInputs {
                    active_basemap: BasemapSelection::BundledBlueMarble,
                    custom_xyz_configured: false,
                    show_graticule: false,
                    layer_summaries: &layers,
                    vector_summaries: &[],
                    xyz_overlays: &[],
                    xyz_profile_names: &[],
                    unavailable_notices: &[],
                    timeline_zoom_cta_layer: None,
                    state: &mut state,
                },
            )
        });
        assert!(
            output_contains_text(&popup.output.shapes, "NDVI (Vegetation)"),
            "SingleRaster multispectral Index menu must show plain-English recipe labels"
        );
        assert!(
            output_contains_text(&popup.output.shapes, "Custom Band Math…"),
            "SingleRaster multispectral Index dropdown must include Custom Band Math…"
        );
    }

    // 3. DEM Style section omits duplicate "Relief" mode dropdown (inline segmented pills handle it).
    {
        let mut harness = HeadlessUiHarness::desktop();
        let mut state = LayersPanelState::default();
        let layers = vec![sample_cop_dem_layer(dem_id)];
        let _ = harness.click_text("Style", |ui| {
            let _ = show_layers_floating(
                ui.ctx(),
                vp,
                LayersPanelInputs {
                    active_basemap: BasemapSelection::BundledBlueMarble,
                    custom_xyz_configured: false,
                    show_graticule: false,
                    layer_summaries: &layers,
                    vector_summaries: &[],
                    xyz_overlays: &[],
                    xyz_profile_names: &[],
                    unavailable_notices: &[],
                    timeline_zoom_cta_layer: None,
                    state: &mut state,
                },
            );
            Option::<()>::None
        });
        let expanded = harness.run_frame(Vec::new(), |ui| {
            show_layers_floating(
                ui.ctx(),
                vp,
                LayersPanelInputs {
                    active_basemap: BasemapSelection::BundledBlueMarble,
                    custom_xyz_configured: false,
                    show_graticule: false,
                    layer_summaries: &layers,
                    vector_summaries: &[],
                    xyz_overlays: &[],
                    xyz_profile_names: &[],
                    unavailable_notices: &[],
                    timeline_zoom_cta_layer: None,
                    state: &mut state,
                },
            )
        });
        assert!(output_contains_text(&expanded.output.shapes, "Azimuth"));
        assert!(
            !output_contains_text(&expanded.output.shapes, "Relief:"),
            "DEM Style section must omit duplicate Relief dropdown"
        );
    }

    // 4. Semantic formula replaces raw `(b0 - b1) / (b0 + b1)` with `(NIR − Red) / (NIR + Red)`.
    let ndvi_bm = BandMathSummary {
        width: 512,
        height: 512,
        is_scalar: true,
        formula_display: "(b0 - b1) / (b0 + b1)".to_owned(),
        diff_sign: DiffSign::PostMinusPre,
        recipe_label: "NDVI".to_owned(),
        colormap: ColormapId::RdYlGn,
        invert_colormap: false,
        stretch_min: -0.2,
        stretch_max: 0.9,
        rgb_min: [0.0; 3],
        rgb_max: [0.3; 3],
        rgb_gamma: 1.0,
        has_qa: true,
        qa_schema: QaMaskSchema::sentinel2_scl(),
        qa_mask_enabled: true,
        qa_mask_bits: 0,
        qa_default_mask_bits: QaMaskSchema::sentinel2_scl().default_masked_bits_for_recipe("ndvi"),
        qa_snow_user_overridden: false,
        qa_dilation_px: 1,
        inputs: Vec::new(),
        qa_label: None,
        unit_warning: None,
    };
    assert_eq!(
        format_semantic_formula(&ndvi_bm).as_deref(),
        Some("(NIR − Red) / (NIR + Red)")
    );
}

#[test]
fn empty_layers_welcome_card_map_base_strip_and_single_zoom_in_cta_suppression() {
    let vp = egui::Rect::from_min_size(egui::Pos2::ZERO, VIEWPORT_DESKTOP);

    // 1. 0-layer welcome card exposes 1-click Map Base strip options.
    {
        let mut harness = HeadlessUiHarness::desktop();
        let mut state = LayersPanelState::default();
        let settled = harness.run_two_frames(|ui| {
            show_layers_floating(
                ui.ctx(),
                vp,
                LayersPanelInputs {
                    active_basemap: BasemapSelection::BundledBlueMarble,
                    custom_xyz_configured: false,
                    show_graticule: false,
                    layer_summaries: &[],
                    vector_summaries: &[],
                    xyz_overlays: &[],
                    xyz_profile_names: &[],
                    unavailable_notices: &[],
                    timeline_zoom_cta_layer: None,
                    state: &mut state,
                },
            )
        });
        assert!(output_contains_text(
            &settled.output.shapes,
            "Offline Blue Marble"
        ));
        assert!(output_contains_text(&settled.output.shapes, "NASA Relief"));
        assert!(output_contains_text(
            &settled.output.shapes,
            "EOX Satellite (Non-Comm.)"
        ));

        let picked = harness.click_text("EOX Satellite (Non-Comm.)", |ui| {
            show_layers_floating(
                ui.ctx(),
                vp,
                LayersPanelInputs {
                    active_basemap: BasemapSelection::BundledBlueMarble,
                    custom_xyz_configured: false,
                    show_graticule: false,
                    layer_summaries: &[],
                    vector_summaries: &[],
                    xyz_overlays: &[],
                    xyz_profile_names: &[],
                    unavailable_notices: &[],
                    timeline_zoom_cta_layer: None,
                    state: &mut state,
                },
            )
            .0
            .actions
            .into_iter()
            .find(|a| matches!(a, LayerUiAction::SelectBasemap(_)))
        });
        assert!(matches!(
            picked,
            Some(LayerUiAction::SelectBasemap(
                BasemapSelection::EoxSentinel2Cloudless
            ))
        ));
    }

    // 2. When Timeline is displaying the `[Zoom in]` CTA for a `too_coarse`
    //    CatalogMosaic (`timeline_zoom_cta_layer == Some(s2_id)`), the Layer card
    //    suppresses its duplicate `[Zoom in]` button; when `None`, it shows it.
    let s2_id = LayerId::from_raw_for_test(77);
    let mut s2_coarse = sample_sentinel2_layer(s2_id);
    if let LayerSummaryKind::CatalogMosaic(ref mut cm) = s2_coarse.kind {
        cm.too_coarse = true;
    }
    let layers = vec![s2_coarse];

    {
        let mut harness = HeadlessUiHarness::desktop();
        let mut state = LayersPanelState::default();
        let suppressed = harness.run_two_frames(|ui| {
            show_layers_floating(
                ui.ctx(),
                vp,
                LayersPanelInputs {
                    active_basemap: BasemapSelection::BundledBlueMarble,
                    custom_xyz_configured: false,
                    show_graticule: false,
                    layer_summaries: &layers,
                    vector_summaries: &[],
                    xyz_overlays: &[],
                    xyz_profile_names: &[],
                    unavailable_notices: &[],
                    timeline_zoom_cta_layer: Some(s2_id),
                    state: &mut state,
                },
            )
        });
        assert!(output_contains_text(
            &suppressed.output.shapes,
            "Zoom in closer to stream 10 m"
        ));
        assert!(
            !output_contains_text(&suppressed.output.shapes, "Zoom in ↗")
                && !suppressed.output.shapes.iter().any(|s| {
                    matches!(&s.shape, egui::epaint::Shape::Text(t) if t.galley.text() == "Zoom in")
                }),
            "Layer card must suppress duplicate [Zoom in] button when Timeline shows it"
        );
    }

    {
        let mut harness = HeadlessUiHarness::desktop();
        let mut state = LayersPanelState::default();
        let shown = harness.run_two_frames(|ui| {
            show_layers_floating(
                ui.ctx(),
                vp,
                LayersPanelInputs {
                    active_basemap: BasemapSelection::BundledBlueMarble,
                    custom_xyz_configured: false,
                    show_graticule: false,
                    layer_summaries: &layers,
                    vector_summaries: &[],
                    xyz_overlays: &[],
                    xyz_profile_names: &[],
                    unavailable_notices: &[],
                    timeline_zoom_cta_layer: None,
                    state: &mut state,
                },
            )
        });
        assert!(
            shown.output.shapes.iter().any(|s| {
                matches!(&s.shape, egui::epaint::Shape::Text(t) if t.galley.text() == "Zoom in")
            }),
            "Layer card must display [Zoom in] when Timeline does not show one"
        );
    }
}

#[test]
fn at_most_one_zoom_in_cta_renders_across_timeline_dem_and_catalog_mosaics() {
    fn count_exact_text(shapes: &[egui::epaint::ClippedShape], needle: &str) -> usize {
        fn visit(shape: &egui::epaint::Shape, needle: &str) -> usize {
            match shape {
                egui::epaint::Shape::Text(t) => usize::from(t.galley.text().trim() == needle),
                egui::epaint::Shape::Vec(children) => {
                    children.iter().map(|c| visit(c, needle)).sum()
                }
                _ => 0,
            }
        }
        shapes.iter().map(|s| visit(&s.shape, needle)).sum()
    }

    let vp = egui::Rect::from_min_size(egui::Pos2::ZERO, VIEWPORT_DESKTOP);
    let s2_id = LayerId::from_raw_for_test(91);
    let dem_id = LayerId::from_raw_for_test(92);

    let mut s2_coarse = sample_sentinel2_layer(s2_id);
    if let LayerSummaryKind::CatalogMosaic(ref mut cm) = s2_coarse.kind {
        cm.too_coarse = true;
    }
    let mut dem_coarse = sample_cop_dem_layer(dem_id);
    if let LayerSummaryKind::DemMosaic(ref mut dm) = dem_coarse.kind {
        dm.too_coarse = true;
    }
    // `dem_coarse` is topmost (last in stack, rendered first in Layers panel).
    let layers = vec![s2_coarse, dem_coarse];

    // 1. When Timeline displays `[Zoom in]` (`timeline_zoom_cta_layer == Some(s2_id)`),
    //    BOTH `COP-DEM GLO-30` AND `Sentinel-2` must suppress `[Zoom in]` buttons in Layers.
    {
        let mut harness = HeadlessUiHarness::desktop();
        let mut state = LayersPanelState::default();
        let frame = harness.run_two_frames(|ui| {
            show_layers_floating(
                ui.ctx(),
                vp,
                LayersPanelInputs {
                    active_basemap: BasemapSelection::BundledBlueMarble,
                    custom_xyz_configured: false,
                    show_graticule: false,
                    layer_summaries: &layers,
                    vector_summaries: &[],
                    xyz_overlays: &[],
                    xyz_profile_names: &[],
                    unavailable_notices: &[],
                    timeline_zoom_cta_layer: Some(s2_id),
                    state: &mut state,
                },
            )
        });
        assert_eq!(
            count_exact_text(&frame.output.shapes, "Zoom in"),
            0,
            "zero [Zoom in] buttons may render in Layers when Timeline already displays one"
        );
        assert!(output_contains_text(
            &frame.output.shapes,
            "Zoom in closer to stream 10 m"
        ));
        assert!(output_contains_text(
            &frame.output.shapes,
            "Zoom in to stream 30 m"
        ));
    }

    // 2. When Timeline does NOT display `[Zoom in]` (`None`), AT MOST ONE `[Zoom in]`
    //    renders in Layers — exclusively on the topmost visible `too_coarse` card.
    {
        let mut harness = HeadlessUiHarness::desktop();
        let mut state = LayersPanelState::default();
        let frame = harness.run_two_frames(|ui| {
            show_layers_floating(
                ui.ctx(),
                vp,
                LayersPanelInputs {
                    active_basemap: BasemapSelection::BundledBlueMarble,
                    custom_xyz_configured: false,
                    show_graticule: false,
                    layer_summaries: &layers,
                    vector_summaries: &[],
                    xyz_overlays: &[],
                    xyz_profile_names: &[],
                    unavailable_notices: &[],
                    timeline_zoom_cta_layer: None,
                    state: &mut state,
                },
            )
        });
        assert_eq!(
            count_exact_text(&frame.output.shapes, "Zoom in"),
            1,
            "exactly one [Zoom in] button must render on the topmost visible too_coarse card"
        );
        let clicked = harness.click_text("Zoom in", |ui| {
            show_layers_floating(
                ui.ctx(),
                vp,
                LayersPanelInputs {
                    active_basemap: BasemapSelection::BundledBlueMarble,
                    custom_xyz_configured: false,
                    show_graticule: false,
                    layer_summaries: &layers,
                    vector_summaries: &[],
                    xyz_overlays: &[],
                    xyz_profile_names: &[],
                    unavailable_notices: &[],
                    timeline_zoom_cta_layer: None,
                    state: &mut state,
                },
            )
            .0
            .actions
            .into_iter()
            .find(|a| matches!(a, LayerUiAction::ZoomInToLayer(_)))
        });
        assert!(
            matches!(clicked, Some(LayerUiAction::ZoomInToLayer(id)) if id == dem_id),
            "single [Zoom in] CTA must target the topmost visible too_coarse card (COP-DEM)"
        );
    }

    // 3. When the topmost `too_coarse` card is hidden, the single `[Zoom in]` moves
    //    to the topmost *visible* `too_coarse` card below it.
    {
        let mut hidden_top = layers.clone();
        hidden_top[1].visible = false;
        let mut harness = HeadlessUiHarness::desktop();
        let mut state = LayersPanelState::default();
        let frame = harness.run_two_frames(|ui| {
            show_layers_floating(
                ui.ctx(),
                vp,
                LayersPanelInputs {
                    active_basemap: BasemapSelection::BundledBlueMarble,
                    custom_xyz_configured: false,
                    show_graticule: false,
                    layer_summaries: &hidden_top,
                    vector_summaries: &[],
                    xyz_overlays: &[],
                    xyz_profile_names: &[],
                    unavailable_notices: &[],
                    timeline_zoom_cta_layer: None,
                    state: &mut state,
                },
            )
        });
        assert_eq!(count_exact_text(&frame.output.shapes, "Zoom in"), 1);
        let clicked = harness.click_text("Zoom in", |ui| {
            show_layers_floating(
                ui.ctx(),
                vp,
                LayersPanelInputs {
                    active_basemap: BasemapSelection::BundledBlueMarble,
                    custom_xyz_configured: false,
                    show_graticule: false,
                    layer_summaries: &hidden_top,
                    vector_summaries: &[],
                    xyz_overlays: &[],
                    xyz_profile_names: &[],
                    unavailable_notices: &[],
                    timeline_zoom_cta_layer: None,
                    state: &mut state,
                },
            )
            .0
            .actions
            .into_iter()
            .find(|a| matches!(a, LayerUiAction::ZoomInToLayer(_)))
        });
        assert!(
            matches!(clicked, Some(LayerUiAction::ZoomInToLayer(id)) if id == s2_id),
            "hidden topmost too_coarse card must cede the single [Zoom in] CTA to the next visible card"
        );
    }
}

#[test]
fn vector_layer_card_pluralizes_singular_and_plural_feature_counts() {
    use crate::ui::test_harness::base_vector_summary;
    use crate::vectors::VectorLayerId;

    let vp = egui::Rect::from_min_size(egui::Pos2::ZERO, VIEWPORT_DESKTOP);
    let mut single = base_vector_summary(VectorLayerId::from_raw_for_test(1), "AOI One");
    single.feature_count = 1;
    let mut multi = base_vector_summary(VectorLayerId::from_raw_for_test(2), "AOI Many");
    multi.feature_count = 2;

    let mut harness = HeadlessUiHarness::desktop();
    let mut state = LayersPanelState::default();
    let settled = harness.run_two_frames(|ui| {
        show_layers_floating(
            ui.ctx(),
            vp,
            LayersPanelInputs {
                active_basemap: BasemapSelection::BundledBlueMarble,
                custom_xyz_configured: false,
                show_graticule: false,
                layer_summaries: &[],
                vector_summaries: &[single.clone(), multi.clone()],
                xyz_overlays: &[],
                xyz_profile_names: &[],
                unavailable_notices: &[],
                timeline_zoom_cta_layer: None,
                state: &mut state,
            },
        )
    });
    assert!(
        output_contains_text(&settled.output.shapes, "1 feature"),
        "single-feature vector card must format singular '1 feature'"
    );
    assert!(
        !output_contains_text(&settled.output.shapes, "1 features"),
        "single-feature vector card must never emit '1 features'"
    );
    assert!(
        output_contains_text(&settled.output.shapes, "2 features"),
        "multi-feature vector card must format plural '2 features'"
    );
}

#[test]
fn cop_dem_card_honest_drape_badge_elevation_pill_and_tile_progress() {
    use crate::layers::{DemMosaicEdit, OverlayEdit, ReliefEdit};
    use crate::terrain::{ReliefBlendMode, ReliefMode};

    let dem_id = LayerId::from_raw_for_test(42);
    let mut dem = sample_cop_dem_layer(dem_id);
    if let LayerSummaryKind::DemMosaic(ref mut dm) = dem.kind {
        dm.visible_geocells = 16;
        dm.visible_open_geocells = 12;
        dm.visible_ocean_geocells = 0;
        dm.loading_geocells = 4;
    }

    let mut harness = HeadlessUiHarness::desktop();
    let vp = egui::Rect::from_min_size(egui::Pos2::ZERO, VIEWPORT_DESKTOP);
    let mut state = LayersPanelState::default();

    // 1. Hillshade + Multiply -> shows "Draped on top", real progress "Loading 12/16 tiles…",
    //    and all 4 relief pills within <= 280 pt card width.
    let drape_frame = harness.run_two_frames(|ui| {
        show_layers_floating(
            ui.ctx(),
            vp,
            LayersPanelInputs {
                active_basemap: BasemapSelection::BundledBlueMarble,
                custom_xyz_configured: false,
                show_graticule: false,
                layer_summaries: std::slice::from_ref(&dem),
                vector_summaries: &[],
                xyz_overlays: &[],
                xyz_profile_names: &[],
                unavailable_notices: &[],
                timeline_zoom_cta_layer: None,
                state: &mut state,
            },
        )
    });
    assert!(drape_frame.value.1.width() <= 280.0);
    assert!(output_contains_text(
        &drape_frame.output.shapes,
        "Draped on top"
    ));
    assert!(output_contains_text(
        &drape_frame.output.shapes,
        "Loading 12/16 tiles…"
    ));
    assert!(output_contains_text(&drape_frame.output.shapes, "Elev"));

    // Clicking "Elev" emits ReliefEdit::Mode(ReliefMode::Elevation).
    let elev_act = harness.click_text("Elev", |ui| {
        show_layers_floating(
            ui.ctx(),
            vp,
            LayersPanelInputs {
                active_basemap: BasemapSelection::BundledBlueMarble,
                custom_xyz_configured: false,
                show_graticule: false,
                layer_summaries: std::slice::from_ref(&dem),
                vector_summaries: &[],
                xyz_overlays: &[],
                xyz_profile_names: &[],
                unavailable_notices: &[],
                timeline_zoom_cta_layer: None,
                state: &mut state,
            },
        )
        .0
        .actions
        .into_iter()
        .find(|a| {
            matches!(
                a,
                LayerUiAction::EditRaster {
                    edit: OverlayEdit::DemMosaic(DemMosaicEdit::Relief(ReliefEdit::Mode(
                        ReliefMode::Elevation
                    ))),
                    ..
                }
            )
        })
    });
    assert!(elev_act.is_some());

    // 2. Opaque modes (Slope, Elevation, Hillshade Normal) MUST hide "Draped on top"
    //    and show normal reorder arrows instead!
    for (mode, blend) in [
        (ReliefMode::Slope, ReliefBlendMode::Multiply),
        (ReliefMode::Elevation, ReliefBlendMode::Multiply),
        (ReliefMode::Hillshade, ReliefBlendMode::Normal),
    ] {
        let mut opaque_dem = dem.clone();
        if let LayerSummaryKind::DemMosaic(ref mut dm) = opaque_dem.kind {
            dm.relief.mode = mode;
            dm.relief.blend_mode = blend;
        }
        assert!(!opaque_dem.is_terrain_drape());
        let frame = harness.run_two_frames(|ui| {
            show_layers_floating(
                ui.ctx(),
                vp,
                LayersPanelInputs {
                    active_basemap: BasemapSelection::BundledBlueMarble,
                    custom_xyz_configured: false,
                    show_graticule: false,
                    layer_summaries: std::slice::from_ref(&opaque_dem),
                    vector_summaries: &[],
                    xyz_overlays: &[],
                    xyz_profile_names: &[],
                    unavailable_notices: &[],
                    timeline_zoom_cta_layer: None,
                    state: &mut state,
                },
            )
        });
        assert!(
            !output_contains_text(&frame.output.shapes, "Draped on top"),
            "opaque ({mode:?}, {blend:?}) must NOT display 'Draped on top' badge"
        );
    }
}

#[test]
fn relief_four_mode_segmented_control_fits_inside_240pt_left_layers_card_without_clipping() {
    use crate::layers::{DemMosaicEdit, OverlayEdit, ReliefEdit};
    use crate::terrain::ReliefMode;

    fn find_clipped_text(
        shapes: &[egui::epaint::ClippedShape],
        needle: &str,
    ) -> Option<(egui::Rect, egui::Rect)> {
        fn visit(shape: &egui::Shape, needle: &str) -> Option<egui::Rect> {
            match shape {
                egui::Shape::Text(t) if t.galley.text().trim() == needle => {
                    Some(t.galley.rect.translate(t.pos.to_vec2()))
                }
                egui::Shape::Vec(children) => children.iter().find_map(|c| visit(c, needle)),
                _ => None,
            }
        }
        shapes
            .iter()
            .find_map(|cs| visit(&cs.shape, needle).map(|text_rect| (text_rect, cs.clip_rect)))
    }

    // Viewport width 880 pt yields exact 240 pt floating Left Layers card (`880 * 0.27 = 237.6 -> max 240.0`).
    let narrow_vp = egui::vec2(880.0, 700.0);
    let mut harness = HeadlessUiHarness::new(narrow_vp);
    let vp = egui::Rect::from_min_size(egui::Pos2::ZERO, narrow_vp);
    let dem = sample_cop_dem_layer(LayerId::from_raw_for_test(77));
    let mut state = LayersPanelState::default();

    let settled = harness.run_two_frames(|ui| {
        show_layers_floating(
            ui.ctx(),
            vp,
            LayersPanelInputs {
                active_basemap: BasemapSelection::BundledBlueMarble,
                custom_xyz_configured: false,
                show_graticule: false,
                layer_summaries: std::slice::from_ref(&dem),
                vector_summaries: &[],
                xyz_overlays: &[],
                xyz_profile_names: &[],
                unavailable_notices: &[],
                timeline_zoom_cta_layer: None,
                state: &mut state,
            },
        )
    });
    let panel_rect = settled.value.1;
    assert!(
        (panel_rect.width() - 240.0).abs() <= 2.0,
        "expected ~240 pt narrow Left Layers card, got {:.1} pt ({panel_rect:?})",
        panel_rect.width()
    );

    let mut prev_right = panel_rect.left();
    for label in ["Hillshade", "Slope", "Aspect", "Elev"] {
        let (text_rect, clip_rect) = find_clipped_text(&settled.output.shapes, label)
            .unwrap_or_else(|| panic!("expected relief button '{label}' inside 240 pt card"));
        assert!(
            text_rect.left() >= prev_right - 0.5,
            "relief button '{label}' ({text_rect:?}) overlapped previous segment (prev_right={prev_right})"
        );
        assert!(
            text_rect.right() <= panel_rect.right() - 8.0,
            "relief button '{label}' ({text_rect:?}) overflowed 240 pt card right edge ({panel_rect:?})"
        );
        assert!(
            text_rect.left() >= clip_rect.left() - 0.5
                && text_rect.right() <= clip_rect.right() + 0.5,
            "relief button '{label}' ({text_rect:?}) was horizontally clipped by {clip_rect:?}"
        );
        prev_right = text_rect.right();
    }

    // Clicking "Elev" at 240 pt width remains interactive and emits ReliefMode::Elevation.
    let elev_act = harness.click_text("Elev", |ui| {
        show_layers_floating(
            ui.ctx(),
            vp,
            LayersPanelInputs {
                active_basemap: BasemapSelection::BundledBlueMarble,
                custom_xyz_configured: false,
                show_graticule: false,
                layer_summaries: std::slice::from_ref(&dem),
                vector_summaries: &[],
                xyz_overlays: &[],
                xyz_profile_names: &[],
                unavailable_notices: &[],
                timeline_zoom_cta_layer: None,
                state: &mut state,
            },
        )
        .0
        .actions
        .into_iter()
        .find(|a| {
            matches!(
                a,
                LayerUiAction::EditRaster {
                    edit: OverlayEdit::DemMosaic(DemMosaicEdit::Relief(ReliefEdit::Mode(
                        ReliefMode::Elevation
                    ))),
                    ..
                }
            )
        })
    });
    assert!(elev_act.is_some());
}

#[test]
fn dem_mosaic_calm_status_surfaces_honest_offline_paused_and_failed_states() {
    let mut dem = sample_cop_dem_layer(LayerId::from_raw_for_test(91));
    let LayerSummaryKind::DemMosaic(ref mut dm) = dem.kind else {
        panic!("expected DemMosaic summary");
    };

    // Cached/open geocell reports Ready cleanly (even while offline!).
    dm.visible_geocells = 4;
    dm.visible_open_geocells = 1;
    dm.open_geocells = 1;
    dm.is_offline = true;
    dm.regional_overview = true;
    let (ready_reg, _, warn_reg) = super::card::dem_mosaic_calm_status(dm, false);
    assert_eq!(ready_reg, "Ready · Regional overview");
    assert!(!warn_reg);

    // 0 open geocells while offline must NOT falsely claim "Ready · Regional overview".
    dm.open_geocells = 0;
    dm.visible_open_geocells = 0;
    let (status_off, _, warn_off) = super::card::dem_mosaic_calm_status(dm, false);
    assert_eq!(status_off, "Offline · no cached terrain");
    assert!(warn_off);

    // 0 visible open geocells while paused reports Paused honestly (even if an off-screen geocell is open).
    dm.open_geocells = 2;
    dm.visible_open_geocells = 0;
    dm.is_offline = false;
    dm.auto_stream_paused = true;
    dm.regional_overview = false;
    let (status_paused, _, warn_paused) = super::card::dem_mosaic_calm_status(dm, false);
    assert_eq!(status_paused, "Paused · no cached terrain");
    assert!(warn_paused);

    // 0 visible open geocells with failed geocells reports Terrain load failed.
    dm.auto_stream_paused = false;
    dm.failed_geocells = 1;
    let (status_err, _, warn_err) = super::card::dem_mosaic_calm_status(dm, false);
    assert_eq!(status_err, "Terrain load failed");
    assert!(warn_err);

    // Pure ocean viewport (all visible geocells negatively cached as ocean) stays Ready.
    dm.failed_geocells = 0;
    dm.is_offline = true;
    dm.visible_geocells = 4;
    dm.visible_ocean_geocells = 4;
    dm.visible_open_geocells = 0;
    let (status_ocean, _, warn_ocean) = super::card::dem_mosaic_calm_status(dm, false);
    assert_eq!(status_ocean, "Ready · 30 m terrain");
    assert!(!warn_ocean);
}
