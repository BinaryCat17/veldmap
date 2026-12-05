use veldmap_core::clock::{SceneClock, SceneEpochComparison, SceneTemporalMode, UtcDate};
use veldmap_core::expr::DiffSign;

use crate::colormap::ColormapId;
use crate::export::{CartographicExportOptions, ExportMapLayout};
use crate::layers::{
    BandMathSummary, CatalogMosaicCompareMode, CatalogMosaicLens, CatalogMosaicSummary,
    CatalogStreamKind, DemMosaicPreset, DemMosaicSummary, LayerId, LayerSummary, LayerSummaryKind,
    ReliefSummary, TimelineCompareMode, TimelineEpochLoadState, TimelineEpochSummary,
    TimelineSummary,
};
use crate::storage::settings::BasemapSelection;
use crate::terrain::{ReliefBlendMode, ReliefMode};
use crate::vectors::{
    ParcelTableRow, ParcelTableView, VectorCategoryRule, VectorFillMode, VectorFormatKind,
    VectorLayerId, VectorLayerSummary, VectorStyle,
};

use super::*;

fn test_wakeup() -> Wakeup {
    Arc::new(|| {})
}

fn test_spec() -> CartographicOverlaySpec {
    CartographicOverlaySpec::from_options(
        &CartographicExportOptions::default(),
        1.0,
        10.0,
        0.0,
        None,
    )
}

fn sample_band_math_summary(diff_sign: DiffSign) -> BandMathSummary {
    BandMathSummary {
        width: 512,
        height: 512,
        is_scalar: true,
        formula_display: "(b0 - b1) / (b0 + b1)".to_owned(),
        diff_sign,
        recipe_label: "NDVI".to_owned(),
        colormap: ColormapId::RdYlGn,
        invert_colormap: false,
        stretch_min: -0.2,
        stretch_max: 0.9,
        rgb_min: [0.0; 3],
        rgb_max: [0.35; 3],
        rgb_gamma: 1.0,
        has_qa: true,
        qa_schema: veldmap_core::domain::QaMaskSchema::sentinel2_scl(),
        qa_mask_enabled: true,
        qa_mask_bits: 1 << 9,
        qa_default_mask_bits: veldmap_core::domain::QaMaskSchema::sentinel2_scl()
            .default_masked_bits_for_recipe("ndvi"),
        qa_snow_user_overridden: false,
        qa_dilation_px: 1,
        inputs: Vec::new(),
        qa_label: None,
        unit_warning: None,
    }
}

fn sample_dem_drape(id: u64, visible: bool) -> LayerSummary {
    LayerSummary {
        id: LayerId::from_raw_for_test(id),
        name: "COP-DEM GLO-30 (Terrain Drape)".to_owned(),
        is_remote: true,
        remote_url: None,
        visible,
        opacity: 0.5,
        source_pixel_size_m: Some((30.0, 30.0)),
        footprint: None,
        in_flight: 0,
        pass_active: false,
        crs_label: "EPSG:4326 (WGS84 / EGM2008)".to_owned(),
        datum_warning: None,
        sample_info: "Global DEM".to_owned(),
        detail_limit_level: 0,
        last_error: None,
        can_move_up: false,
        can_move_down: false,
        kind: LayerSummaryKind::DemMosaic(Box::new(DemMosaicSummary {
            preset: DemMosaicPreset::CopDemGlo30,
            relief: ReliefSummary {
                mode: ReliefMode::Hillshade,
                blend_mode: ReliefBlendMode::Multiply,
                sun_azimuth_deg: 315.0,
                sun_altitude_deg: 45.0,
                z_factor: 1.0,
                slope_max_deg: 45.0,
                colormap: ColormapId::Inferno,
                invert_colormap: false,
                elev_min_m: 0.0,
                elev_max_m: 4_500.0,
                elev_colormap: ColormapId::Terrain,
                elev_invert_colormap: false,
                scale: 1.0,
                offset: 0.0,
                vertical_label: Some("m EGM2008".to_owned()),
                gutter_fallback: false,
            },
            terrain_drape: true,
            open_geocells: 1,
            max_open_geocells: 72,
            loading_geocells: 0,
            failed_geocells: 0,
            ocean_geocells_cached: 0,
            visible_geocells: 1,
            visible_open_geocells: 1,
            visible_ocean_geocells: 0,
            regional_overview: false,
            too_coarse: false,
            last_error: None,
            is_offline: false,
            auto_stream_paused: false,
        })),
    }
}

fn sample_catalog_mosaic(
    id: u64,
    visible: bool,
    too_coarse: bool,
    temporal_mode: SceneTemporalMode,
    compare: CatalogMosaicCompareMode,
    diff_sign: DiffSign,
) -> LayerSummary {
    let has_cmp = compare != CatalogMosaicCompareMode::Single;
    LayerSummary {
        id: LayerId::from_raw_for_test(id),
        name: "Sentinel-2 L2A".to_owned(),
        is_remote: true,
        remote_url: None,
        visible,
        opacity: 1.0,
        source_pixel_size_m: Some((10.0, 10.0)),
        footprint: None,
        in_flight: 0,
        pass_active: false,
        crs_label: "MGRS UTM (Live STAC)".to_owned(),
        datum_warning: None,
        sample_info: "NDVI".to_owned(),
        detail_limit_level: 0,
        last_error: None,
        can_move_up: false,
        can_move_down: false,
        kind: LayerSummaryKind::CatalogMosaic(Box::new(CatalogMosaicSummary {
            sensor_profile_id: Some("sentinel-2-l2a".to_owned()),
            lens: CatalogMosaicLens::analytical("ndvi"),
            active_stream_kind: Some(CatalogStreamKind::BandMath("ndvi".to_owned())),
            too_coarse,
            viewport_mpp: if too_coarse { 400.0 } else { 20.0 },
            required_mpp: 120.0,
            visible_mgrs_count: 1,
            max_tiles: 6,
            visible_open_scenes: 1,
            loading_scenes: 0,
            primary_loading_scenes: 0,
            discovering_pages: 0,
            background_discovering_pages: 0,
            hydrating_items: 0,
            primary_hydrating_items: 0,
            failed_scenes: 0,
            max_cloud_cover: 35.0,
            compare,
            has_clock_comparison: has_cmp,
            epoch_a_date: has_cmp.then(|| "2024-06-01".to_owned()),
            epoch_b_date: "2024-07-15".to_owned(),
            temporal_mode,
            discovered_ticks: Vec::new(),
            winning_center_date: UtcDate::new(2024, 7, 14),
            no_clear_imagery: false,
            band_math: sample_band_math_summary(diff_sign),
            diff_colormap: ColormapId::RdBu,
            diff_invert_colormap: false,
            diff_stretch_min: -0.5,
            diff_stretch_max: 0.5,
            last_error: None,
            is_offline: false,
            auto_stream_paused: false,
        })),
    }
}

#[test]
fn abort_unsubmitted_capture_aborts_armed_only_and_ignores_submitted() {
    let mut ctrl = PngExportController::new(test_wakeup());
    assert!(ctrl.abort_unsubmitted_capture("collapsed").is_none());

    assert!(ctrl.begin_capture(PathBuf::from("out.png"), test_spec()));
    assert!(ctrl.is_busy());
    assert!(ctrl.needs_gpu_poll());

    let msg = ctrl
        .abort_unsubmitted_capture("Viewport is collapsed")
        .expect("armed capture must abort");
    assert!(msg.contains("Viewport is collapsed"));
    assert!(!ctrl.is_busy());
    assert!(!ctrl.needs_gpu_poll());
    assert_eq!(ctrl.last_notice(), Some(msg.as_str()));

    // Once submitted to the GPU paint callback, abort_unsubmitted_capture is a no-op.
    assert!(ctrl.begin_capture(PathBuf::from("out2.png"), test_spec()));
    let _bridge = ctrl
        .take_bridge_for_callback()
        .expect("first callback handoff");
    assert!(ctrl.abort_unsubmitted_capture("collapsed").is_none());
    assert!(ctrl.is_busy());
    assert!(ctrl.needs_gpu_poll());
}

#[test]
fn open_modal_refreshes_stale_auto_caption_but_preserves_user_edited_title() {
    let mut ctrl = PngExportController::new(test_wakeup());
    ctrl.open_modal("Sentinel-2 \u{00B7} Single Pass \u{00B7} 2024-07-14 UTC".to_owned());
    assert_eq!(
        ctrl.options().caption_text,
        "Sentinel-2 \u{00B7} Single Pass \u{00B7} 2024-07-14 UTC"
    );

    // Switching Site/date/Lens without editing the caption refreshes it cleanly.
    ctrl.open_modal("Forestry \u{00B7} Single Pass \u{00B7} 2024-08-20 UTC".to_owned());
    assert_eq!(
        ctrl.options().caption_text,
        "Forestry \u{00B7} Single Pass \u{00B7} 2024-08-20 UTC"
    );

    // User custom edit is preserved across reopen until explicitly reset or cleared.
    ctrl.modal_state_mut().1.caption_text = "My Custom Field Report".to_owned();
    ctrl.open_modal("Other Site \u{00B7} 2024-09-01 UTC".to_owned());
    assert_eq!(ctrl.options().caption_text, "My Custom Field Report");

    // Explicit Reset restores auto-caption tracking.
    ctrl.reset_caption("Other Site \u{00B7} 2024-09-01 UTC".to_owned());
    assert_eq!(
        ctrl.options().caption_text,
        "Other Site \u{00B7} 2024-09-01 UTC"
    );
    ctrl.open_modal("Next Date \u{00B7} 2024-10-01 UTC".to_owned());
    assert_eq!(
        ctrl.options().caption_text,
        "Next Date \u{00B7} 2024-10-01 UTC"
    );
}

#[test]
fn state_transitions_handle_modal_refresh_submission_and_bridge_errors() {
    let mut ctrl = PngExportController::new(test_wakeup());
    assert!(!ctrl.has_unsubmitted_capture());
    assert!(ctrl.begin_capture(PathBuf::from("scene.png"), test_spec()));
    assert!(ctrl.has_unsubmitted_capture());
    let sample_labels = vec![ExportVectorLabel {
        text: "Parcel A-1".to_owned(),
        norm_pos: [0.25, 0.5],
        font_size_pt: 11.0,
        accent_rgb: [96, 178, 92],
    }];
    let sample_swipe = Some(ExportSwipeDivider {
        split_t: 0.4,
        left_label: "2024-06-01".to_owned(),
        right_label: "2024-07-15".to_owned(),
    });
    ctrl.refresh_capture_metrics(2.0, 25.0, 45.0, sample_labels.clone(), sample_swipe.clone());
    // Duplicate begin_capture while busy returns false and is ignored.
    assert!(!ctrl.begin_capture(PathBuf::from("ignored.png"), test_spec()));
    assert_eq!(
        ctrl.active_capture.as_ref().map(|c| c.path.as_path()),
        Some(std::path::Path::new("scene.png"))
    );
    assert_eq!(
        ctrl.active_capture
            .as_ref()
            .map(|c| c.spec.pixels_per_point),
        Some(2.0)
    );
    assert_eq!(
        ctrl.active_capture
            .as_ref()
            .map(|c| c.spec.vector_labels.as_slice()),
        Some(sample_labels.as_slice())
    );
    assert_eq!(
        ctrl.active_capture
            .as_ref()
            .and_then(|c| c.spec.swipe_divider.clone()),
        sample_swipe
    );

    let bridge = ctrl
        .take_bridge_for_callback()
        .expect("bridge handed to callback");
    assert!(!ctrl.has_unsubmitted_capture());
    assert!(ctrl.take_bridge_for_callback().is_none());
    // Metrics, labels, and swipe divider are frozen after GPU submission.
    ctrl.refresh_capture_metrics(3.0, 99.0, 180.0, Vec::new(), None);
    assert_eq!(
        ctrl.active_capture
            .as_ref()
            .map(|c| c.spec.pixels_per_point),
        Some(2.0)
    );
    assert_eq!(
        ctrl.active_capture
            .as_ref()
            .map(|c| c.spec.vector_labels.len()),
        Some(1)
    );
    assert!(
        ctrl.active_capture
            .as_ref()
            .and_then(|c| c.spec.swipe_divider.as_ref())
            .is_some()
    );
    assert!(ctrl.advance_capture_state().is_none());
    assert!(ctrl.is_busy());

    // Capture error completes cleanly and clears busy state.
    lock_unpoisoned(&bridge).capture_error = Some("offscreen unavailable".to_owned());
    let done = ctrl.advance_capture_state().expect("capture error done");
    assert_eq!(done.path, PathBuf::from("scene.png"));
    assert!(done.result.is_err());
    assert!(!ctrl.is_busy());
    assert!(!ctrl.needs_gpu_poll());

    // Mapped error also completes cleanly.
    assert!(ctrl.begin_capture(PathBuf::from("scene2.png"), test_spec()));
    let bridge2 = ctrl.take_bridge_for_callback().expect("second bridge");
    lock_unpoisoned(&bridge2).mapped = Some(Err("buffer map failed".to_owned()));
    let done2 = ctrl.advance_capture_state().expect("mapped error done");
    assert_eq!(done2.path, PathBuf::from("scene2.png"));
    assert!(done2.result.is_err());
    assert!(!ctrl.is_busy());
}

#[test]
fn rearm_attempt_cap_rearms_twice_then_fails_cleanly() {
    let mut ctrl = PngExportController::new(test_wakeup());
    assert!(ctrl.begin_capture(PathBuf::from("capture.png"), test_spec()));

    let b0 = ctrl.take_bridge_for_callback().expect("handoff 0");
    drop(b0);
    assert!(ctrl.advance_capture_state().is_none());
    assert!(ctrl.is_busy());

    let b1 = ctrl.take_bridge_for_callback().expect("handoff 1");
    drop(b1);
    assert!(ctrl.advance_capture_state().is_none());
    assert!(ctrl.is_busy());

    let b2 = ctrl.take_bridge_for_callback().expect("handoff 2");
    drop(b2);
    let done = ctrl
        .advance_capture_state()
        .expect("must fail cleanly after 2 re-arm attempts");
    assert_eq!(done.path, PathBuf::from("capture.png"));
    let err = done.result.expect_err("expected skipped-callback error");
    assert!(err.contains("skipped"));
    assert!(!ctrl.is_busy());
    assert!(!ctrl.needs_gpu_poll());
    assert!(
        ctrl.last_notice()
            .is_some_and(|n| n.contains("Export failed"))
    );
}

#[test]
fn default_export_caption_skips_terrain_drape_gates_winning_date_and_gibs() {
    let mut clock = SceneClock::from_utc_date(UtcDate::new(2024, 7, 15).unwrap());
    clock.set_mode(SceneTemporalMode::SinglePass);

    // Terrain drape sits above optical mosaic in painter's order but MUST be skipped.
    let layers = vec![
        sample_catalog_mosaic(
            1,
            true,
            false,
            SceneTemporalMode::SinglePass,
            CatalogMosaicCompareMode::Single,
            DiffSign::PostMinusPre,
        ),
        sample_dem_drape(2, true),
    ];
    let (cap, prov) = build_default_export_caption_and_provenance(
        &layers,
        &clock,
        BasemapSelection::BundledBlueMarble,
        None,
    );
    assert!(cap.contains("Sentinel-2 L2A"), "got {cap}");
    assert!(cap.contains("Single Pass"), "got {cap}");
    assert!(cap.contains("2024-07-14 UTC"), "got {cap}");
    assert!(!cap.contains("COP-DEM"), "drape must be skipped: {cap}");
    assert!(prov.as_deref().is_some_and(|p| p.contains("2024-07-14")));

    // When `too_coarse == true`, `winning_center_date` must NOT be emitted;
    // falls back to `SceneClock` target date + Cloud-Free composite window.
    let coarse_layers = vec![sample_catalog_mosaic(
        1,
        true,
        true,
        SceneTemporalMode::cloud_free_composite(14),
        CatalogMosaicCompareMode::Single,
        DiffSign::PostMinusPre,
    )];
    let (coarse_cap, _) = build_default_export_caption_and_provenance(
        &coarse_layers,
        &clock,
        BasemapSelection::BundledBlueMarble,
        None,
    );
    assert!(coarse_cap.contains("Cloud-Free (14d)"), "got {coarse_cap}");
    assert!(
        !coarse_cap.contains("2024-07-14"),
        "winning_center_date must be gated when too_coarse: {coarse_cap}"
    );
    assert!(coarse_cap.contains("target 2024-07-15"), "got {coarse_cap}");

    // `dNBR` PreMinusPost scalar diff provenance respects `DiffSign::PreMinusPost`.
    let diff_layers = vec![sample_catalog_mosaic(
        1,
        true,
        false,
        SceneTemporalMode::SinglePass,
        CatalogMosaicCompareMode::ScalarDiff,
        DiffSign::PreMinusPost,
    )];
    clock.pin_comparison(SceneEpochComparison::new(1_717_200_000, 1_721_001_600));
    let (diff_cap, _) = build_default_export_caption_and_provenance(
        &diff_layers,
        &clock,
        BasemapSelection::BundledBlueMarble,
        None,
    );
    assert!(
        diff_cap.contains("2024-06-01 \u{2212} 2024-07-15"),
        "expected Pre - Post order: {diff_cap}"
    );

    // Intra-layer Swipe provenance.
    let (swipe_cap, _) = build_default_export_caption_and_provenance(
        &diff_layers,
        &clock,
        BasemapSelection::BundledBlueMarble,
        Some(AppSwipeTarget::IntraLayerEpochs {
            layer_id: LayerId::from_raw_for_test(1),
            swapped: false,
        }),
    );
    assert!(
        swipe_cap.contains("Swipe 2024-06-01 \u{2194} 2024-07-15"),
        "got {swipe_cap}"
    );

    // Timeline layer provenance.
    let tl_layer = LayerSummary {
        id: LayerId::from_raw_for_test(3),
        name: "Farm Timeline".to_owned(),
        is_remote: false,
        remote_url: None,
        visible: true,
        opacity: 1.0,
        source_pixel_size_m: Some((10.0, 10.0)),
        footprint: None,
        in_flight: 0,
        pass_active: false,
        crs_label: "EPSG:32615".to_owned(),
        datum_warning: None,
        sample_info: "Timeline".to_owned(),
        detail_limit_level: 0,
        last_error: None,
        can_move_up: false,
        can_move_down: false,
        kind: LayerSummaryKind::Timeline(Box::new(TimelineSummary {
            width: Some(256),
            height: Some(256),
            epochs: vec![
                TimelineEpochSummary {
                    label: "May".to_owned(),
                    date_label: "2024-05-10".to_owned(),
                    cloud_cover: Some(5.0),
                    load_state: TimelineEpochLoadState::Ready,
                    error: None,
                },
                TimelineEpochSummary {
                    label: "Jul".to_owned(),
                    date_label: "2024-07-18".to_owned(),
                    cloud_cover: Some(2.0),
                    load_state: TimelineEpochLoadState::Ready,
                    error: None,
                },
            ],
            filtered_indices: vec![0, 1],
            active_idx: 1,
            compare: TimelineCompareMode::EpochSwipe { ref_idx: 0 },
            max_cloud_cover: None,
            has_cloud_cover_data: true,
            supports_scalar_diff: true,
            supports_cross_fade: false,
            diff_colormap: ColormapId::RdBu,
            diff_invert_colormap: false,
            diff_stretch_min: -0.5,
            diff_stretch_max: 0.5,
            band_math: Some(sample_band_math_summary(DiffSign::PostMinusPre)),
            scientific: None,
            categorical: None,
            is_display: false,
            nodata_override: veldmap_core::tile::NodataOverride::Source,
            source_nodata: None,
        })),
    };
    let (tl_cap, _) = build_default_export_caption_and_provenance(
        &[tl_layer],
        &clock,
        BasemapSelection::BundledBlueMarble,
        None,
    );
    assert!(
        tl_cap.contains("Swipe 2024-05-10 \u{2194} 2024-07-18"),
        "got {tl_cap}"
    );

    // `SceneClock` UTC date is emitted STRICTLY when `active_basemap == BasemapSelection::NasaGibsViirs`.
    let (bm_blue, _) = build_default_export_caption_and_provenance(
        &[sample_dem_drape(2, true)],
        &clock,
        BasemapSelection::BundledBlueMarble,
        None,
    );
    assert_eq!(bm_blue, "VeldMap");

    let (bm_viirs, prov_viirs) = build_default_export_caption_and_provenance(
        &[sample_dem_drape(2, true)],
        &clock,
        BasemapSelection::NasaGibsViirs,
        None,
    );
    assert!(bm_viirs.contains("2024-07-15"), "got {bm_viirs}");
    assert!(
        prov_viirs
            .as_deref()
            .is_some_and(|p| p.contains("2024-07-15 UTC"))
    );

    // `SingleRaster` provenance must distinguish Remote COGs from Local Rasters.
    let make_single = |is_remote: bool, lens_label: Option<&str>| LayerSummary {
        id: LayerId::from_raw_for_test(9),
        name: "B04.tif".to_owned(),
        is_remote,
        remote_url: is_remote.then(|| "https://example.org/b04.tif".to_owned()),
        visible: true,
        opacity: 1.0,
        source_pixel_size_m: Some((10.0, 10.0)),
        footprint: None,
        in_flight: 0,
        pass_active: false,
        crs_label: "EPSG:32637".to_owned(),
        datum_warning: None,
        sample_info: "Float32 · 1 band".to_owned(),
        detail_limit_level: 0,
        last_error: None,
        can_move_up: false,
        can_move_down: false,
        kind: LayerSummaryKind::SingleRaster(crate::layers::SingleRasterSummary {
            path: PathBuf::new(),
            width: 512,
            height: 512,
            reloading: false,
            can_override_crs: false,
            has_crs_override: false,
            active_spec: veldmap_core::tile::TileStreamSpec::new(
                veldmap_core::tile::BandKey::Display,
                veldmap_core::tile::PixelFormat::Rgba8UnormSrgb,
                0,
                0,
            ),
            active_track: crate::layers::TrackKind::Display,
            nodata_override: veldmap_core::tile::NodataOverride::Source,
            source_nodata: None,
            band_options: Vec::new(),
            scientific: None,
            categorical: None,
            relief: None,
            vertical_geokey_label: None,
            local_lens: Box::new(crate::layers::LocalLensSummary {
                active_recipe_id: lens_label.map(|_| "ndvi".to_owned()),
                active_recipe_label: lens_label.map(str::to_owned),
                resolved_roles: Vec::new(),
                role_overrides: Vec::new(),
                available_recipe_ids: Vec::new(),
                style: None,
            }),
        }),
    };
    let (_, remote_prov) = build_default_export_caption_and_provenance(
        &[make_single(true, None)],
        &clock,
        BasemapSelection::BundledBlueMarble,
        None,
    );
    assert!(
        remote_prov
            .as_deref()
            .is_some_and(|p| p.starts_with("Remote COG")),
        "expected Remote COG provenance, got {remote_prov:?}"
    );
    let (_, remote_lens_prov) = build_default_export_caption_and_provenance(
        &[make_single(true, Some("NDVI"))],
        &clock,
        BasemapSelection::BundledBlueMarble,
        None,
    );
    assert!(
        remote_lens_prov
            .as_deref()
            .is_some_and(|p| p.starts_with("Remote COG Multispectral Lens")),
        "expected Remote COG lens provenance, got {remote_lens_prov:?}"
    );
    let (_, local_prov) = build_default_export_caption_and_provenance(
        &[make_single(false, None)],
        &clock,
        BasemapSelection::BundledBlueMarble,
        None,
    );
    assert!(
        local_prov
            .as_deref()
            .is_some_and(|p| p.starts_with("Local Raster")),
        "expected Local Raster provenance, got {local_prov:?}"
    );

    // Topmost *visible* layer wins (hidden layers are ignored), and opaque
    // COP-DEM Elevation/Slope is NOT a Multiply drape so it supplies the title!
    let mut hidden_s2 = sample_catalog_mosaic(
        10,
        false,
        false,
        SceneTemporalMode::SinglePass,
        CatalogMosaicCompareMode::Single,
        DiffSign::PostMinusPre,
    );
    hidden_s2.name = "Hidden Sentinel-2".to_owned();
    let mut visible_elev = sample_dem_drape(11, true);
    visible_elev.name = "COP-DEM GLO-30".to_owned();
    if let LayerSummaryKind::DemMosaic(ref mut dm) = visible_elev.kind {
        dm.relief.mode = ReliefMode::Elevation;
    }
    let (vis_cap, _) = build_default_export_caption_and_provenance(
        &[visible_elev, hidden_s2],
        &clock,
        BasemapSelection::BundledBlueMarble,
        None,
    );
    assert!(
        vis_cap.contains("COP-DEM GLO-30") && vis_cap.contains("Elevation"),
        "topmost visible opaque COP-DEM Elevation must supply PNG title when Sentinel-2 above it is hidden, got {vis_cap}"
    );
    assert!(
        !vis_cap.contains("Hidden Sentinel-2"),
        "hidden layer must never supply PNG title: {vis_cap}"
    );
}

#[test]
fn pending_png_export_freezes_template_options_kpi_legend_and_crs() {
    let parcels = ParcelTableView::from_test_rows(
        VectorLayerId::from_raw_for_test(7),
        "Demo Cadastral Parcels".to_owned(),
        Some("EPSG:32632".to_owned()),
        vec!["parcel_id".to_owned()],
        (0..20)
            .map(|i| ParcelTableRow {
                row_index: i,
                feature_id: format!("P-{:03}", 200 + i),
                feature_name: Some(format!("Parcel {}", i + 1)),
                geometry_kind: "Polygon",
                geodesic_area_m2: Some(12_500.0 + i as f64 * 100.0),
                planar_area_m2: Some(12_498.0 + i as f64 * 100.0),
                planar_warning: None,
                attributes: Vec::new(),
                bounds: None,
            })
            .collect(),
    );
    let kpi = build_export_kpi_table(ExportKpiInputs {
        is_parcel_table_active: true,
        analytics_result: None,
        ref_epoch_pos: None,
        alert_config: ZonalAlertConfig::default(),
        zonal_sort: (ZonalSortColumn::Mean, false),
        parcel_table: Some(&parcels),
    })
    .expect("parcel KPI table built");
    assert_eq!(kpi.rows.len(), MAX_EXPORT_KPI_ROWS);
    assert_eq!(kpi.total_rows, 20);
    assert_eq!(kpi.remaining_rows(kpi.rows.len()), 4);

    let vec_summary = VectorLayerSummary {
        id: VectorLayerId::from_raw_for_test(7),
        name: "Demo Cadastral Parcels".to_owned(),
        path: PathBuf::new(),
        format: VectorFormatKind::GeoPackage,
        source_crs_label: Some("EPSG:32632".to_owned()),
        datum_warning: None,
        is_web_mercator: false,
        visible: true,
        opacity: 0.9,
        outline_only: false,
        style: VectorStyle {
            fill_mode: VectorFillMode::Categorized {
                column: "zoning".to_owned(),
                rules: vec![VectorCategoryRule {
                    value: "Agricultural".to_owned(),
                    rgb: [96, 178, 92],
                }],
                fallback_rgb: [150, 150, 150],
                auto_assign: true,
            },
            ..VectorStyle::default()
        },
        columns: Vec::new(),
        feature_count: 20,
        triangle_count: 40,
        line_segment_count: 80,
        point_count: 0,
        truncated: Default::default(),
        footprint: None,
        has_polygons: true,
        is_dirty: false,
        color_rgb: [96, 178, 92],
    };
    let legend =
        build_export_legend(None, std::slice::from_ref(&vec_summary)).expect("vector legend built");
    assert_eq!(legend.swatches.len(), 1);
    let crs = build_export_crs_provenance(&[], &[vec_summary]);
    assert_eq!(crs.vector_crs_label.as_deref(), Some("EPSG:32632"));

    let mut opts = CartographicExportOptions {
        layout: ExportMapLayout::PrintableTemplate,
        caption_text: "Frozen Title".to_owned(),
        ..CartographicExportOptions::default()
    };
    let pending = freeze_pending_png_export(
        &opts,
        Some(legend),
        Some(kpi),
        Some("Frozen Provenance".to_owned()),
        crs,
    );

    // Subsequent mutations to live dialog options must not alter the frozen request.
    opts.layout = ExportMapLayout::ViewportOverlay;
    opts.caption_text = "Mutated Title".to_owned();
    let spec = CartographicOverlaySpec::from_pending(&pending, 2.0, 12.5, 30.0);
    assert_eq!(spec.layout, ExportMapLayout::PrintableTemplate);
    assert_eq!(spec.caption.as_deref(), Some("Frozen Title"));
    assert_eq!(spec.provenance.as_deref(), Some("Frozen Provenance"));
    assert!(spec.kpi_table.is_some());
    assert!(spec.legend.is_some());
}

#[test]
fn build_export_vector_labels_normalizes_viewport_coords_and_caps_at_160() {
    let viewport = [120.0_f32, 40.0, 800.0, 400.0];
    let mut raw = vec![
        // Blank and non-finite entries must be skipped cleanly before counting toward cap.
        ProjectedVectorLabel {
            text: "   ".to_owned(),
            screen_pos: [320.0, 140.0],
            font_size_pt: 11.0,
            accent_rgb: [10, 20, 30],
        },
        ProjectedVectorLabel {
            text: "NaN Pos".to_owned(),
            screen_pos: [f32::NAN, 140.0],
            font_size_pt: 11.0,
            accent_rgb: [10, 20, 30],
        },
    ];
    for i in 0..(MAX_EXPORT_VECTOR_LABELS + 25) {
        raw.push(ProjectedVectorLabel {
            text: format!("Parcel-{i}"),
            screen_pos: [120.0 + (i as f32) * 4.0, 40.0 + 100.0],
            font_size_pt: if i == 0 { f32::NAN } else { 12.5 },
            accent_rgb: [96, 178, 92],
        });
    }

    let exported = build_export_vector_labels(&raw, viewport);
    assert_eq!(exported.len(), MAX_EXPORT_VECTOR_LABELS);
    assert_eq!(exported[0].text, "Parcel-0");
    assert!((exported[0].norm_pos[0] - 0.0).abs() < 1e-6);
    assert!((exported[0].norm_pos[1] - 0.25).abs() < 1e-6);
    assert!((exported[0].font_size_pt - 11.0).abs() < 1e-6);
    assert_eq!(exported[10].text, "Parcel-10");
    assert!((exported[10].norm_pos[0] - (40.0 / 800.0)).abs() < 1e-6);
    assert!((exported[10].norm_pos[1] - 0.25).abs() < 1e-6);

    // Zero/invalid viewport returns empty without NaN/Inf.
    assert!(build_export_vector_labels(&raw, [0.0, 0.0, 0.0, 400.0]).is_empty());

    // Swipe divider helper clamps split_t and trims side labels.
    let clamped = build_export_swipe_divider(
        f32::NAN,
        " 2024-06-01 ".to_owned(),
        "  2024-07-15  ".to_owned(),
    );
    assert!((clamped.split_t - 0.5).abs() < 1e-6);
    assert_eq!(clamped.left_label, "2024-06-01");
    assert_eq!(clamped.right_label, "2024-07-15");

    let edge = build_export_swipe_divider(1.75, "Left".to_owned(), "Right".to_owned());
    assert!((edge.split_t - 1.0).abs() < 1e-6);
}

#[test]
fn build_export_kpi_table_switches_by_active_tab_and_zonal_terrain_severity_columns() {
    use crate::analytics::types_for_test::make_aoi_poly;
    use crate::analytics::{
        EpochRowStatus, PolygonEpochRow, PolygonZonalStats, SecondaryMetricPolygonRow,
        SecondaryZonalMetric, WeightMode, ZonalEpochInfo, ZonalSeriesResult,
    };

    let mut zonal = ZonalSeriesResult {
        layer_id: LayerId::from_raw_for_test(1),
        layer_name: "Sentinel-2 L2A".to_owned(),
        aoi_name: "AOI".to_owned(),
        formula_or_band: "NDVI".to_owned(),
        unit: None,
        crs: "EPSG:32637".to_owned(),
        weighting: WeightMode::Unweighted,
        qa_mask_bits: Some(1 << 9),
        epochs: vec![ZonalEpochInfo {
            epoch_index: 0,
            date_label: "2025-07-01".to_owned(),
            timestamp_utc: "2025-07-01T00:00:00Z".to_owned(),
        }],
        polygons: vec![make_aoi_poly(0, 0, "F-01", 100_000.0)],
        rows: vec![PolygonEpochRow {
            polygon_index: 0,
            polygon_id: "F-01".to_owned(),
            polygon_name: "Field 1".to_owned(),
            epoch_index: 0,
            date_label: "2025-07-01".to_owned(),
            timestamp_utc: "2025-07-01T00:00:00Z".to_owned(),
            scene_id: None,
            status: EpochRowStatus::Ok,
            stats: PolygonZonalStats {
                valid_px: 90,
                qa_masked_px: 10,
                area_m2: 100_000.0,
                mean: Some(0.65),
                ..PolygonZonalStats::default()
            },
            error: None,
        }],
        secondary_metrics: Vec::new(),
    };

    // Standard zonal results emit the standard zonal statistics columns.
    let res_std = AnalyticsResult::Zonal(zonal.clone());
    let tbl_std = build_export_kpi_table(ExportKpiInputs {
        is_parcel_table_active: false,
        analytics_result: Some(&res_std),
        ref_epoch_pos: None,
        alert_config: ZonalAlertConfig::default(),
        zonal_sort: (ZonalSortColumn::Mean, false),
        parcel_table: None,
    })
    .expect("standard zonal KPI table");
    assert_eq!(tbl_std.title, "Zonal Statistics Summary");
    assert!(tbl_std.columns.iter().any(|c| c.label == "Alert"));

    // Adding joined slope secondary metric switches automatically to terrain/severity columns.
    zonal.formula_or_band = "dNBR".to_owned();
    zonal.secondary_metrics.push(SecondaryZonalMetric {
        layer_id: Some(LayerId::from_raw_for_test(2)),
        layer_name: "COP-DEM GLO-30".to_owned(),
        metric_label: "Slope".to_owned(),
        unit: Some("°".to_owned()),
        crs: "EPSG:4326".to_owned(),
        weighting: WeightMode::CosLat,
        rows: vec![SecondaryMetricPolygonRow {
            polygon_index: 0,
            feature_row_index: 0,
            status: EpochRowStatus::Ok,
            stats: PolygonZonalStats {
                valid_px: 50,
                mean: Some(18.5),
                ..PolygonZonalStats::default()
            },
            error: None,
        }],
        error: None,
    });
    let res_slope = AnalyticsResult::Zonal(zonal);
    let tbl_slope = build_export_kpi_table(ExportKpiInputs {
        is_parcel_table_active: false,
        analytics_result: Some(&res_slope),
        ref_epoch_pos: None,
        alert_config: ZonalAlertConfig::default(),
        zonal_sort: (ZonalSortColumn::Mean, false),
        parcel_table: None,
    })
    .expect("terrain/severity KPI table");
    assert_eq!(tbl_slope.title, "Zonal Terrain & Severity Summary");
    assert!(tbl_slope.columns.iter().any(|c| c.label == "Slope"));
    assert_eq!(tbl_slope.rows[0][3], "18.5°");
    assert_eq!(tbl_slope.rows[0][4], "Mod-High");
}
