use std::path::PathBuf;

use veldmap_core::clock::{SceneTemporalMode, UtcDate};
use veldmap_core::domain::{QaMaskSchema, find_domain_pack};
use veldmap_core::expr::DiffSign;
use veldmap_core::tile::{BandKey, NodataOverride, PixelFormat, TileStreamSpec};

use crate::basemap::{LiveStreamStatus, XyzOverlayId, XyzOverlaySummary};
use crate::colormap::ColormapId;
use crate::layers::{
    BandMathSummary, CatalogMosaicCompareMode, CatalogMosaicEdit, CatalogMosaicLens,
    CatalogMosaicSummary, CatalogStreamKind, DemMosaicPreset, DemMosaicSummary, LayerBandOption,
    LayerId, LayerSummary, LayerSummaryKind, LocalLensSummary, OverlayEdit, ReliefEdit,
    ReliefSummary, SingleRasterSummary, TrackKind,
};
use crate::storage::sites::{SavedSite, builtin_starter_sites};
use crate::terrain::{ReliefBlendMode, ReliefMode};
use crate::ui::layers::{LayerUiAction, LayersPanelState};
use crate::ui::stac::StacUiState;
use crate::ui::test_harness::{
    HeadlessUiHarness, VIEWPORT_DESKTOP, VIEWPORT_NARROW, assert_finite_panel_rect, find_text_rect,
    output_contains_text,
};
use crate::vectors::{VectorFormatKind, VectorLayerId, VectorLayerSummary, VectorStyle};

use super::lens_filter::{LensTarget, resolve_domain_lenses};
use super::{SidebarAction, SidebarInputs, SidebarState, SidebarView, show_sidebar_panel};

fn sample_band_math_summary(recipe_label: &str, diff_sign: DiffSign) -> BandMathSummary {
    BandMathSummary {
        width: 10980,
        height: 10980,
        is_scalar: true,
        formula_display: "(b0 - b1) / (b0 + b1)".to_owned(),
        diff_sign,
        recipe_label: recipe_label.to_owned(),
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
        qa_mask_bits: QaMaskSchema::sentinel2_scl().default_masked_bits(),
        inputs: Vec::new(),
        qa_label: Some("Sentinel-2 SCL".to_owned()),
        unit_warning: None,
    }
}

fn sample_catalog_mosaic_layer(id: LayerId, lens: CatalogMosaicLens) -> LayerSummary {
    let is_nbr = matches!(&lens, CatalogMosaicLens::Analytical(rid) if rid == "nbr");
    LayerSummary {
        id,
        name: "Sentinel-2 L2A Live Mosaic".to_owned(),
        is_remote: true,
        remote_url: None,
        visible: true,
        opacity: 1.0,
        source_pixel_size_m: Some((10.0, 10.0)),
        footprint: None,
        in_flight: 0,
        pass_active: false,
        crs_label: "MGRS UTM (Live STAC)".to_owned(),
        datum_warning: None,
        sample_info: "Live S2".to_owned(),
        detail_limit_level: 0,
        last_error: None,
        can_move_up: false,
        can_move_down: false,
        kind: LayerSummaryKind::CatalogMosaic(Box::new(CatalogMosaicSummary {
            lens,
            active_stream_kind: Some(CatalogStreamKind::BandMath("ndvi".to_owned())),
            too_coarse: false,
            required_mpp: 150.0,
            visible_mgrs_count: 1,
            max_tiles: 6,
            visible_open_scenes: 1,
            loading_scenes: 0,
            discovering_pages: 0,
            hydrating_items: 0,
            failed_scenes: 0,
            max_cloud_cover: 35.0,
            compare: CatalogMosaicCompareMode::Single,
            has_clock_comparison: false,
            epoch_a_date: None,
            epoch_b_date: "2024-07-15".to_owned(),
            temporal_mode: SceneTemporalMode::SinglePass,
            discovered_ticks: vec![
                (UtcDate::new(2024, 7, 5).expect("date"), Some(8.0)),
                (UtcDate::new(2024, 7, 15).expect("date"), Some(4.0)),
            ],
            winning_center_date: UtcDate::new(2024, 7, 15),
            band_math: sample_band_math_summary(
                if is_nbr { "NBR" } else { "NDVI" },
                if is_nbr {
                    DiffSign::PreMinusPost
                } else {
                    DiffSign::PostMinusPre
                },
            ),
            diff_colormap: ColormapId::RdBu,
            diff_invert_colormap: false,
            diff_stretch_min: -0.5,
            diff_stretch_max: 0.5,
            last_error: None,
        })),
    }
}

fn sample_multispectral_local_layer(
    id: LayerId,
    active_recipe_id: Option<&str>,
    available: &[&str],
) -> LayerSummary {
    LayerSummary {
        id,
        name: "drone_rgbn.tif".to_owned(),
        is_remote: false,
        remote_url: None,
        visible: true,
        opacity: 1.0,
        source_pixel_size_m: Some((0.08, 0.08)),
        footprint: None,
        in_flight: 0,
        pass_active: false,
        crs_label: "EPSG:32637".to_owned(),
        datum_warning: None,
        sample_info: "4 ch, U16".to_owned(),
        detail_limit_level: 0,
        last_error: None,
        can_move_up: false,
        can_move_down: false,
        kind: LayerSummaryKind::SingleRaster(SingleRasterSummary {
            path: PathBuf::from("drone_rgbn.tif"),
            width: 4096,
            height: 4096,
            reloading: false,
            can_override_crs: true,
            has_crs_override: false,
            active_spec: TileStreamSpec::new(BandKey::Display, PixelFormat::Rgba8UnormSrgb, 0, 0),
            active_track: TrackKind::Display,
            nodata_override: NodataOverride::Source,
            source_nodata: None,
            band_options: vec![
                LayerBandOption {
                    label: "Display (RGB)".to_owned(),
                    short_label: "RGB".to_owned(),
                    spec: TileStreamSpec::new(BandKey::Display, PixelFormat::Rgba8UnormSrgb, 0, 0),
                    track: TrackKind::Display,
                },
                LayerBandOption {
                    label: "Band 1 (Red)".to_owned(),
                    short_label: "B1".to_owned(),
                    spec: TileStreamSpec::new(BandKey::Index(0), PixelFormat::R32Float, 0, 0),
                    track: TrackKind::Scientific,
                },
                LayerBandOption {
                    label: "Band 4 (NIR)".to_owned(),
                    short_label: "B4".to_owned(),
                    spec: TileStreamSpec::new(BandKey::Index(3), PixelFormat::R32Float, 0, 0),
                    track: TrackKind::Scientific,
                },
            ],
            scientific: None,
            categorical: None,
            relief: None,
            vertical_geokey_label: None,
            local_lens: Box::new(LocalLensSummary {
                active_recipe_id: active_recipe_id.map(str::to_owned),
                active_recipe_label: active_recipe_id.map(|r| r.to_ascii_uppercase()),
                resolved_roles: vec![
                    ("blue".to_owned(), BandKey::Index(2)),
                    ("green".to_owned(), BandKey::Index(1)),
                    ("nir".to_owned(), BandKey::Index(3)),
                    ("red".to_owned(), BandKey::Index(0)),
                ],
                role_overrides: Vec::new(),
                available_recipe_ids: available.iter().map(|s| (*s).to_owned()).collect(),
                style: None,
            }),
        }),
    }
}

fn sample_terrain_drape_layer(id: LayerId, visible: bool) -> LayerSummary {
    LayerSummary {
        id,
        name: "COP-DEM GLO-30 (Global 30 m)".to_owned(),
        is_remote: true,
        remote_url: None,
        visible,
        opacity: 0.55,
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
                scale: 1.0,
                offset: 0.0,
                vertical_label: Some("m EGM2008".to_owned()),
                gutter_fallback: false,
            },
            terrain_drape: true,
            open_geocells: 2,
            loading_geocells: 0,
            ocean_geocells_cached: 0,
            failed_geocells: 0,
            last_error: None,
            visible_geocells: 2,
            too_coarse: false,
            max_open_geocells: 16,
        })),
    }
}

fn sample_xyz_overlay() -> XyzOverlaySummary {
    XyzOverlaySummary {
        id: XyzOverlayId(1),
        name: "Cadastral Overlay".to_owned(),
        profile_name: Some("Cadastral".to_owned()),
        attribution: "Cadastral Map".to_owned(),
        max_level: 18,
        visible: true,
        opacity: 0.8,
        status: LiveStreamStatus::default(),
        config_error: None,
        offline_mode: false,
    }
}

fn sample_vector_layer() -> VectorLayerSummary {
    VectorLayerSummary {
        id: VectorLayerId::from_raw_for_test(1),
        name: "Demo Agronomy Fields".to_owned(),
        path: PathBuf::new(),
        format: VectorFormatKind::GeoJson,
        visible: true,
        opacity: 0.9,
        outline_only: true,
        color_rgb: [96, 178, 92],
        feature_count: 4,
        has_polygons: true,
        triangle_count: 8,
        line_segment_count: 16,
        point_count: 0,
        footprint: None,
        source_crs_label: Some("EPSG:4326".to_owned()),
        datum_warning: None,
        is_web_mercator: false,
        columns: Vec::new(),
        style: VectorStyle::default(),
        truncated: veldmap_core::geo::VectorMeshTruncation::default(),
    }
}

#[test]
fn lens_role_filtering_disables_chm_on_sentinel2_and_local_rasters() {
    let forestry = find_domain_pack("forestry").expect("forestry pack");
    let cadastral = find_domain_pack("cadastral").expect("cadastral pack");
    let agronomy = find_domain_pack("agronomy").expect("agronomy pack");

    let chm_recipe = veldmap_core::domain::find_product_recipe("chm").expect("chm recipe");
    assert!(chm_recipe.is_cross_layer());

    // 1. Live Sentinel-2 mosaic in Forestry pack: NBR active/enabled, CHM strictly disabled.
    let s2_id = LayerId::from_raw_for_test(10);
    let s2_layers = vec![sample_catalog_mosaic_layer(
        s2_id,
        CatalogMosaicLens::analytical("nbr"),
    )];
    let forestry_group = resolve_domain_lenses(&forestry, &s2_layers);
    assert_eq!(forestry_group.target, LensTarget::CatalogMosaic(s2_id));
    assert!(!forestry_group.show_raw_reset);
    let chm_opt = forestry_group
        .options
        .iter()
        .find(|o| o.recipe_id == "chm")
        .expect("forestry pack includes chm");
    assert!(
        !chm_opt.enabled && !chm_opt.active,
        "CHM must be disabled rather than dispatched onto Sentinel-2"
    );
    assert!(
        chm_opt
            .disabled_reason
            .as_deref()
            .is_some_and(|r| r.contains("Band Math Builder")),
        "CHM disabled reason should direct users to Band Math Builder: {:?}",
        chm_opt.disabled_reason
    );
    let nbr_opt = forestry_group
        .options
        .iter()
        .find(|o| o.recipe_id == "nbr")
        .expect("nbr option");
    assert!(nbr_opt.enabled && nbr_opt.active);

    // 2. Empty workspace (lazy Sentinel-2) in Cadastral pack: CHM disabled, True Color & NDVI enabled.
    let cadastral_group = resolve_domain_lenses(&cadastral, &[]);
    assert_eq!(cadastral_group.target, LensTarget::OpenCatalogMosaic);
    let cad_chm = cadastral_group
        .options
        .iter()
        .find(|o| o.recipe_id == "chm")
        .expect("cadastral includes chm");
    assert!(!cad_chm.enabled);
    let cad_ndvi = cadastral_group
        .options
        .iter()
        .find(|o| o.recipe_id == "ndvi")
        .expect("cadastral includes ndvi");
    assert!(cad_ndvi.enabled && !cad_ndvi.active);

    // 3. 4-band RGB+NIR local drone raster in Agronomy pack: NDVI/EVI enabled, NDRE/NDMI disabled.
    let local_id = LayerId::from_raw_for_test(20);
    let local_layers = vec![sample_multispectral_local_layer(
        local_id,
        Some("ndvi"),
        &["true_color", "ndvi", "evi", "savi", "msavi"],
    )];
    let agro_group = resolve_domain_lenses(&agronomy, &local_layers);
    assert_eq!(agro_group.target, LensTarget::LocalRaster(local_id));
    assert!(agro_group.show_raw_reset);
    assert!(!agro_group.raw_reset_active);
    assert!(
        agro_group
            .options
            .iter()
            .find(|o| o.recipe_id == "ndvi")
            .is_some_and(|o| o.enabled && o.active)
    );
    assert!(
        agro_group
            .options
            .iter()
            .find(|o| o.recipe_id == "ndre")
            .is_some_and(|o| !o.enabled && o.disabled_reason.is_some())
    );
    assert!(
        agro_group
            .options
            .iter()
            .find(|o| o.recipe_id == "ndmi")
            .is_some_and(|o| !o.enabled && o.disabled_reason.is_some())
    );

    // 4. Local raster in Forestry pack must also keep CHM disabled.
    let local_forestry = resolve_domain_lenses(&forestry, &local_layers);
    assert!(
        local_forestry
            .options
            .iter()
            .find(|o| o.recipe_id == "chm")
            .is_some_and(|o| !o.enabled)
    );
}

#[test]
fn sidebar_headless_smoke_and_actions_at_desktop_and_narrow_viewports() {
    let forestry = find_domain_pack("forestry").expect("forestry pack");
    let s2_id = LayerId::from_raw_for_test(11);
    let drape_id = LayerId::from_raw_for_test(12);
    let layers = vec![
        sample_catalog_mosaic_layer(s2_id, CatalogMosaicLens::analytical("nbr")),
        sample_terrain_drape_layer(drape_id, true),
    ];
    let vectors = vec![sample_vector_layer()];
    let xyz_overlays = vec![sample_xyz_overlay()];
    let xyz_profiles = vec!["Cadastral".to_owned()];
    let saved_sites: Vec<SavedSite> = builtin_starter_sites();

    for viewport in [VIEWPORT_DESKTOP, VIEWPORT_NARROW] {
        let mut harness = HeadlessUiHarness::new(viewport);
        let mut layers_state = LayersPanelState::default();
        let mut stac_state = StacUiState::default();
        let mut sidebar_state = SidebarState::default();

        // 2-frame settle & finite rect assertions.
        let settled = harness.run_two_frames(|ui| {
            let (out, rect) = show_sidebar_panel(
                ui,
                SidebarInputs {
                    active_domain_pack: &forestry,
                    saved_sites: &saved_sites,
                    offline_mode: false,
                    layer_summaries: &layers,
                    vector_summaries: &vectors,
                    xyz_overlays: &xyz_overlays,
                    xyz_profile_names: &xyz_profiles,
                    unavailable_notices: &[],
                    stac: None,
                    draw_aoi_active: false,
                    layers_state: &mut layers_state,
                    stac_state: &mut stac_state,
                    state: &mut sidebar_state,
                },
            );
            (out.close_requested, rect)
        });
        assert!(!settled.value.0);
        assert_finite_panel_rect(settled.value.1, viewport);
        assert!(settled.value.1.width() >= 239.0);
        assert!(output_contains_text(
            &settled.output.shapes,
            "Lenses & Sources"
        ));
        assert!(output_contains_text(
            &settled.output.shapes,
            "Terrain Drape"
        ));
        assert!(output_contains_text(
            &settled.output.shapes,
            "NDVI (Vegetation)"
        ));
        assert!(output_contains_text(
            &settled.output.shapes,
            "CHM (Canopy Height = DSM - DEM)"
        ));

        // 1. Clicking "Agronomy" Domain Pack pill emits SelectDomainPack("agronomy").
        let pack_act = harness.click_text("Agronomy", |ui| {
            let (out, _) = show_sidebar_panel(
                ui,
                SidebarInputs {
                    active_domain_pack: &forestry,
                    saved_sites: &saved_sites,
                    offline_mode: false,
                    layer_summaries: &layers,
                    vector_summaries: &vectors,
                    xyz_overlays: &xyz_overlays,
                    xyz_profile_names: &xyz_profiles,
                    unavailable_notices: &[],
                    stac: None,
                    draw_aoi_active: false,
                    layers_state: &mut layers_state,
                    stac_state: &mut stac_state,
                    state: &mut sidebar_state,
                },
            );
            out.sidebar_actions.into_iter().next()
        });
        assert_eq!(
            pack_act,
            Some(SidebarAction::SelectDomainPack("agronomy".to_owned()))
        );

        // 2. Clicking enabled "NDVI (Vegetation)" radio emits CatalogMosaicEdit::SetLens(NDVI).
        let lens_act = harness.click_text("NDVI (Vegetation)", |ui| {
            let (out, _) = show_sidebar_panel(
                ui,
                SidebarInputs {
                    active_domain_pack: &forestry,
                    saved_sites: &saved_sites,
                    offline_mode: false,
                    layer_summaries: &layers,
                    vector_summaries: &vectors,
                    xyz_overlays: &xyz_overlays,
                    xyz_profile_names: &xyz_profiles,
                    unavailable_notices: &[],
                    stac: None,
                    draw_aoi_active: false,
                    layers_state: &mut layers_state,
                    stac_state: &mut stac_state,
                    state: &mut sidebar_state,
                },
            );
            out.layer_actions.into_iter().next()
        });
        assert!(
            matches!(
                lens_act,
                Some(LayerUiAction::EditRaster {
                    id,
                    edit: OverlayEdit::CatalogMosaic(CatalogMosaicEdit::SetLens(
                        CatalogMosaicLens::Analytical(ref rid)
                    )),
                    ..
                }) if id == s2_id && rid == "ndvi"
            ),
            "expected SetLens(ndvi), got {lens_act:?}"
        );

        // 3. Clicking disabled "CHM (Canopy Height = DSM - DEM)" must emit ZERO actions.
        let chm_rect = find_text_rect(&settled.output.shapes, "CHM (Canopy Height = DSM - DEM)")
            .expect("CHM label must render");
        let (p_chm, r_chm) = harness.click_at(chm_rect.center(), |ui| {
            let (out, _) = show_sidebar_panel(
                ui,
                SidebarInputs {
                    active_domain_pack: &forestry,
                    saved_sites: &saved_sites,
                    offline_mode: false,
                    layer_summaries: &layers,
                    vector_summaries: &vectors,
                    xyz_overlays: &xyz_overlays,
                    xyz_profile_names: &xyz_profiles,
                    unavailable_notices: &[],
                    stac: None,
                    draw_aoi_active: false,
                    layers_state: &mut layers_state,
                    stac_state: &mut stac_state,
                    state: &mut sidebar_state,
                },
            );
            (out.layer_actions.len(), out.sidebar_actions.len())
        });
        assert_eq!(p_chm.value, (0, 0));
        assert_eq!(r_chm.value, (0, 0));

        // 4. Clicking "Slope" on Terrain Drape emits EditTerrainDrape(Mode(Slope)).
        let drape_act = harness.click_text("Slope", |ui| {
            let (out, _) = show_sidebar_panel(
                ui,
                SidebarInputs {
                    active_domain_pack: &forestry,
                    saved_sites: &saved_sites,
                    offline_mode: false,
                    layer_summaries: &layers,
                    vector_summaries: &vectors,
                    xyz_overlays: &xyz_overlays,
                    xyz_profile_names: &xyz_profiles,
                    unavailable_notices: &[],
                    stac: None,
                    draw_aoi_active: false,
                    layers_state: &mut layers_state,
                    stac_state: &mut stac_state,
                    state: &mut sidebar_state,
                },
            );
            out.sidebar_actions.into_iter().next()
        });
        assert_eq!(
            drape_act,
            Some(SidebarAction::EditTerrainDrape(ReliefEdit::Mode(
                ReliefMode::Slope
            )))
        );

        // 5. Clicking "Pin as Site" opens the inline form, and clicking "Pin" emits PinCurrentAsSite.
        let _ = harness.click_text("Pin as Site", |ui| {
            let _ = show_sidebar_panel(
                ui,
                SidebarInputs {
                    active_domain_pack: &forestry,
                    saved_sites: &saved_sites,
                    offline_mode: false,
                    layer_summaries: &layers,
                    vector_summaries: &vectors,
                    xyz_overlays: &xyz_overlays,
                    xyz_profile_names: &xyz_profiles,
                    unavailable_notices: &[],
                    stac: None,
                    draw_aoi_active: false,
                    layers_state: &mut layers_state,
                    stac_state: &mut stac_state,
                    state: &mut sidebar_state,
                },
            );
            Some(())
        });
        assert!(sidebar_state.pin_site_open);
        sidebar_state.pin_site_name = "North Block".to_owned();
        let pin_act = harness.click_text("Pin", |ui| {
            let (out, _) = show_sidebar_panel(
                ui,
                SidebarInputs {
                    active_domain_pack: &forestry,
                    saved_sites: &saved_sites,
                    offline_mode: false,
                    layer_summaries: &layers,
                    vector_summaries: &vectors,
                    xyz_overlays: &xyz_overlays,
                    xyz_profile_names: &xyz_profiles,
                    unavailable_notices: &[],
                    stac: None,
                    draw_aoi_active: false,
                    layers_state: &mut layers_state,
                    stac_state: &mut stac_state,
                    state: &mut sidebar_state,
                },
            );
            out.sidebar_actions.into_iter().next()
        });
        assert_eq!(
            pin_act,
            Some(SidebarAction::PinCurrentAsSite("North Block".to_owned()))
        );

        // 6. Opening Advanced / EO Tools reveals STAC Browser & Raw Layer Stack;
        //    clicking "Raw Layer Stack…" switches SidebarView cleanly.
        let compact_layers = vec![sample_catalog_mosaic_layer(
            s2_id,
            CatalogMosaicLens::analytical("nbr"),
        )];
        sidebar_state.advanced_open = true;
        let _ = harness.click_text("Raw Layer Stack…", |ui| {
            let _ = show_sidebar_panel(
                ui,
                SidebarInputs {
                    active_domain_pack: &forestry,
                    saved_sites: &saved_sites,
                    offline_mode: false,
                    layer_summaries: &compact_layers,
                    vector_summaries: &[],
                    xyz_overlays: &[],
                    xyz_profile_names: &xyz_profiles,
                    unavailable_notices: &[],
                    stac: None,
                    draw_aoi_active: false,
                    layers_state: &mut layers_state,
                    stac_state: &mut stac_state,
                    state: &mut sidebar_state,
                },
            );
            Some(())
        });
        assert_eq!(sidebar_state.view, SidebarView::RawLayerStack);
    }
}
