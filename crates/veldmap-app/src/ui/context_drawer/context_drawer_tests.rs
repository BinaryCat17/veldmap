use veldmap_core::clock::SceneTemporalMode;
use veldmap_core::domain::find_domain_pack;
use veldmap_core::geo::{GeoJsonGeometry, GeoPoint, PlanarAreaWarning, Polygon, Ring};

use super::*;
use crate::analytics::{
    AnalyticsMetric, AnalyticsResult, EpochRowStatus, PolygonEpochRow, PolygonZonalStats,
    SecondaryMetricPolygonRow, SecondaryZonalMetric, WeightMode, ZonalEpochInfo, ZonalSeriesResult,
};
use crate::layers::{
    DemMosaicPreset, DemMosaicSummary, LayerId, LayerListEntry, LayerSummary, LayerSummaryKind,
    ReliefSummary,
};
use crate::terrain::{ReliefBlendMode, ReliefMode};
use crate::ui::test_harness::{
    HeadlessUiHarness, VIEWPORT_DESKTOP, VIEWPORT_NARROW, assert_finite_panel_rect,
    output_contains_text,
};
use crate::vectors::{
    FeatureRef, ParcelTableRow, ParcelTableSnapshot, PolygonAoiOption, VectorColumnInfo,
    VectorFormatKind, VectorLayerId, VectorLayerSummary, VectorStyle,
};

fn sample_poly() -> GeoJsonGeometry {
    GeoJsonGeometry::Polygon(Polygon::new(Ring {
        points: vec![
            GeoPoint::new(42.03, -93.63),
            GeoPoint::new(42.03, -93.62),
            GeoPoint::new(42.04, -93.62),
            GeoPoint::new(42.04, -93.63),
            GeoPoint::new(42.03, -93.63),
        ],
    }))
}

fn sample_zonal_result(layer_id: LayerId) -> AnalyticsResult {
    let mut poly0 = crate::analytics::types_for_test::make_aoi_poly(0, 1, "F-101", 120_000.0);
    poly0.name = "F-101 (Corn)".to_owned();
    let mut poly1 = crate::analytics::types_for_test::make_aoi_poly(1, 3, "F-102", 85_000.0);
    poly1.name = "F-102 (Soy)".to_owned();
    AnalyticsResult::Zonal(ZonalSeriesResult {
        layer_id,
        layer_name: "Sentinel-2 L2A · Crop Vigor".to_owned(),
        aoi_name: "Demo Agronomy Fields".to_owned(),
        formula_or_band: "NDVI".to_owned(),
        unit: None,
        crs: "EPSG:32615".to_owned(),
        qa_mask_bits: Some(0b1110),
        weighting: WeightMode::Unweighted,
        polygons: vec![poly0, poly1],
        epochs: vec![
            ZonalEpochInfo {
                epoch_index: 0,
                date_label: "2024-06-10".to_owned(),
                timestamp_utc: "2024-06-10T00:00:00Z".to_owned(),
            },
            ZonalEpochInfo {
                epoch_index: 1,
                date_label: "2024-07-15".to_owned(),
                timestamp_utc: "2024-07-15T00:00:00Z".to_owned(),
            },
        ],
        rows: vec![
            PolygonEpochRow {
                polygon_index: 0,
                polygon_id: "F-101".to_owned(),
                polygon_name: "F-101 (Corn)".to_owned(),
                epoch_index: 0,
                date_label: "2024-06-10".to_owned(),
                timestamp_utc: "2024-06-10T00:00:00Z".to_owned(),
                scene_id: Some("S2_A".to_owned()),
                status: EpochRowStatus::Ok,
                stats: PolygonZonalStats {
                    valid_px: 100,
                    qa_masked_px: 0,
                    area_m2: 120_000.0,
                    mean: Some(0.75),
                    median: Some(0.76),
                    ..PolygonZonalStats::default()
                },
                error: None,
            },
            PolygonEpochRow {
                polygon_index: 1,
                polygon_id: "F-102".to_owned(),
                polygon_name: "F-102 (Soy)".to_owned(),
                epoch_index: 0,
                date_label: "2024-06-10".to_owned(),
                timestamp_utc: "2024-06-10T00:00:00Z".to_owned(),
                scene_id: Some("S2_A".to_owned()),
                status: EpochRowStatus::Ok,
                stats: PolygonZonalStats {
                    valid_px: 100,
                    qa_masked_px: 0,
                    area_m2: 85_000.0,
                    mean: Some(0.60),
                    median: Some(0.61),
                    ..PolygonZonalStats::default()
                },
                error: None,
            },
            PolygonEpochRow {
                polygon_index: 0,
                polygon_id: "F-101".to_owned(),
                polygon_name: "F-101 (Corn)".to_owned(),
                epoch_index: 1,
                date_label: "2024-07-15".to_owned(),
                timestamp_utc: "2024-07-15T00:00:00Z".to_owned(),
                scene_id: Some("S2_B".to_owned()),
                status: EpochRowStatus::Ok,
                stats: PolygonZonalStats {
                    valid_px: 90,
                    qa_masked_px: 10,
                    area_m2: 120_000.0,
                    mean: Some(0.55),
                    median: Some(0.56),
                    ..PolygonZonalStats::default()
                },
                error: None,
            },
            PolygonEpochRow {
                polygon_index: 1,
                polygon_id: "F-102".to_owned(),
                polygon_name: "F-102 (Soy)".to_owned(),
                epoch_index: 1,
                date_label: "2024-07-15".to_owned(),
                timestamp_utc: "2024-07-15T00:00:00Z".to_owned(),
                scene_id: Some("S2_B".to_owned()),
                status: EpochRowStatus::Ok,
                stats: PolygonZonalStats {
                    valid_px: 100,
                    qa_masked_px: 0,
                    area_m2: 85_000.0,
                    mean: Some(0.68),
                    median: Some(0.68),
                    ..PolygonZonalStats::default()
                },
                error: None,
            },
        ],
        secondary_metrics: Vec::new(),
    })
}

fn sample_cadastral_summary(vec_id: VectorLayerId, is_merc: bool) -> VectorLayerSummary {
    VectorLayerSummary {
        id: vec_id,
        name: "Demo Cadastral Parcels".to_owned(),
        path: std::path::PathBuf::new(),
        format: VectorFormatKind::GeoJson,
        source_crs_label: Some(if is_merc {
            "EPSG:3857".to_owned()
        } else {
            "EPSG:32632".to_owned()
        }),
        datum_warning: Some("Datum (NAD83) uses a grid shift that is not bundled.".to_owned()),
        is_web_mercator: is_merc,
        visible: true,
        opacity: 0.85,
        outline_only: false,
        style: VectorStyle::default(),
        columns: vec![
            VectorColumnInfo {
                name: "parcel_id".to_owned(),
                is_numeric: false,
            },
            VectorColumnInfo {
                name: "zoning".to_owned(),
                is_numeric: false,
            },
        ],
        feature_count: 2,
        triangle_count: 4,
        line_segment_count: 8,
        point_count: 0,
        truncated: veldmap_core::geo::VectorMeshTruncation::default(),
        footprint: sample_poly().bounds(),
        has_polygons: true,
        is_dirty: false,
        color_rgb: [72, 198, 255],
    }
}

fn sample_parcel_table(vec_id: VectorLayerId, is_merc: bool) -> ParcelTableSnapshot {
    ParcelTableSnapshot {
        layer_id: vec_id,
        layer_name: "Demo Cadastral Parcels".to_owned(),
        source_crs_label: Some(if is_merc {
            "EPSG:3857".to_owned()
        } else {
            "EPSG:32632".to_owned()
        }),
        datum_warning: Some("Datum (NAD83) uses a grid shift that is not bundled.".to_owned()),
        is_web_mercator: is_merc,
        columns: vec!["parcel_id".to_owned(), "zoning".to_owned()],
        rows: vec![
            ParcelTableRow {
                row_index: 0,
                feature_id: "P-201".to_owned(),
                feature_name: Some("P-201 (Residential)".to_owned()),
                geometry_kind: "Polygon",
                geodesic_area_m2: Some(34_200.0),
                planar_area_m2: Some(34_218.0),
                planar_warning: is_merc.then_some(PlanarAreaWarning::WebMercatorDistortion),
                attributes: vec![
                    ("parcel_id".to_owned(), "P-201".to_owned()),
                    ("zoning".to_owned(), "Residential".to_owned()),
                ],
                bounds: sample_poly().bounds(),
            },
            ParcelTableRow {
                row_index: 1,
                feature_id: "P-202".to_owned(),
                feature_name: Some("P-202 (Agricultural)".to_owned()),
                geometry_kind: "Polygon",
                geodesic_area_m2: Some(51_000.0),
                planar_area_m2: Some(51_022.0),
                planar_warning: is_merc.then_some(PlanarAreaWarning::WebMercatorDistortion),
                attributes: vec![
                    ("parcel_id".to_owned(), "P-202".to_owned()),
                    ("zoning".to_owned(), "Agricultural".to_owned()),
                ],
                bounds: sample_poly().bounds(),
            },
        ],
        total_feature_count: 2,
        truncated: false,
    }
}

#[test]
fn panel_auto_collapse_triggers_on_width_crossing_and_open_transitions_only() {
    let mut harness = HeadlessUiHarness::desktop();
    let mut collapse = PanelAutoCollapseState::default();
    let mut left_open = true;
    let mut right_open = true;

    // At desktop 1440×900 both panels stay open cleanly.
    let _ = harness.run_two_frames(|ui| {
        let w = ui.ctx().content_rect().width();
        let collapsed = collapse.reconcile(w, &mut left_open, &mut right_open);
        assert!(!collapsed);
        if left_open {
            egui::Panel::left("test_left")
                .default_size(280.0)
                .show(ui, |ui| {
                    ui.label("Left");
                });
        }
        if right_open {
            egui::Panel::right("test_right")
                .default_size(340.0)
                .show(ui, |ui| {
                    ui.label("Right");
                });
        }
    });
    assert!(left_open && right_open);

    // Resize viewport from 1440×900 -> 900×700: width crossing collapses the opposite sidebar.
    harness.set_viewport(VIEWPORT_NARROW);
    let _ = harness.run_frame(Vec::new(), |ui| {
        let w = ui.ctx().content_rect().width();
        let collapsed = collapse.reconcile(w, &mut left_open, &mut right_open);
        assert!(
            collapsed,
            "crossing < 1000 pt with both open must auto-collapse"
        );
    });
    assert!(
        left_open ^ right_open,
        "exactly one panel must remain open after narrow crossing"
    );

    // Opening the closed panel at narrow width auto-collapses the opposite one.
    if !left_open {
        left_open = true;
        let _ = harness.run_frame(Vec::new(), |ui| {
            let w = ui.ctx().content_rect().width();
            assert!(collapse.reconcile(w, &mut left_open, &mut right_open));
        });
        assert!(left_open && !right_open);
    } else {
        right_open = true;
        let _ = harness.run_frame(Vec::new(), |ui| {
            let w = ui.ctx().content_rect().width();
            assert!(collapse.reconcile(w, &mut left_open, &mut right_open));
        });
        assert!(!left_open && right_open);
    }

    // Subsequent steady frame does not re-trigger or fight state.
    let _ = harness.run_frame(Vec::new(), |ui| {
        let w = ui.ctx().content_rect().width();
        assert!(!collapse.reconcile(w, &mut left_open, &mut right_open));
    });
}

#[test]
fn agronomy_context_drawer_renders_leaderboard_and_emits_actions_at_both_viewports() {
    let lid = LayerId::from_raw_for_test(1);
    let vid = VectorLayerId::from_raw_for_test(2);
    let pack = find_domain_pack("agronomy").expect("agronomy pack");
    let layers = vec![LayerListEntry {
        id: lid,
        name: "Sentinel-2 L2A · Crop Vigor".to_owned(),
        visible: true,
        supports_slope_metric: false,
        is_terrain_drape: false,
    }];
    let aois = vec![PolygonAoiOption {
        id: vid,
        name: "Demo Agronomy Fields".to_owned(),
        polygon_count: 2,
    }];
    let result = sample_zonal_result(lid);

    for viewport in [VIEWPORT_DESKTOP, VIEWPORT_NARROW] {
        let mut harness = HeadlessUiHarness::new(viewport);
        let mut analytics_view = AnalyticsViewConfig::default();
        analytics_view.apply_domain_pack_defaults("agronomy");
        let mut state = ContextDrawerState::default();
        state.apply_domain_pack_defaults("agronomy", true);

        let settled = harness.run_two_frames(|ui| {
            let (actions, rect) = show_context_drawer(
                ui,
                ContextDrawerInputs {
                    active_domain_pack: &pack,
                    temporal_mode: SceneTemporalMode::SinglePass,
                    offline_mode: false,
                    layer_summaries: &[],
                    layers: &layers,
                    aois: &aois,
                    vector_summaries: &[],
                    xyz_overlays: &[],
                    xyz_profile_names: &[],
                    parcel_table: None,
                    running: false,
                    progress: None,
                    result: Some(&result),
                    result_vector_id: Some(vid),
                    last_error: None,
                    picked_point: None,
                    selected_feature: None,
                    selected_polygon: None,
                    hovered_polygon: None,
                },
                &mut analytics_view,
                &mut state,
            );
            (actions, rect)
        });

        let panel_rect = settled.value.1.expect("context drawer must emit rect");
        assert_finite_panel_rect(panel_rect, viewport);
        assert!(panel_rect.width() >= 319.0 && panel_rect.width() <= 401.0);
        assert!(output_contains_text(
            &settled.output.shapes,
            "Agronomy Context"
        ));
        assert!(output_contains_text(&settled.output.shapes, "F-101 (Corn)"));
        assert!(output_contains_text(&settled.output.shapes, "10%"));

        // Synthetic click on "F-101 (Corn)" emits SelectPolygon(Some(0)).
        let emitted = harness.click_text("F-101 (Corn)", |ui| {
            let (actions, _) = show_context_drawer(
                ui,
                ContextDrawerInputs {
                    active_domain_pack: &pack,
                    temporal_mode: SceneTemporalMode::SinglePass,
                    offline_mode: false,
                    layer_summaries: &[],
                    layers: &layers,
                    aois: &aois,
                    vector_summaries: &[],
                    xyz_overlays: &[],
                    xyz_profile_names: &[],
                    parcel_table: None,
                    running: false,
                    progress: None,
                    result: Some(&result),
                    result_vector_id: Some(vid),
                    last_error: None,
                    picked_point: None,
                    selected_feature: None,
                    selected_polygon: None,
                    hovered_polygon: None,
                },
                &mut analytics_view,
                &mut state,
            );
            actions.into_iter().find_map(|a| match a {
                ContextDrawerAction::Analytics(AnalyticsUiAction::SelectPolygon(sel)) => Some(sel),
                _ => None,
            })
        });
        assert_eq!(emitted, Some(Some(0)));
    }
}

#[test]
fn cadastral_context_drawer_shows_areas_warnings_filters_and_selects_feature() {
    let vid = VectorLayerId::from_raw_for_test(5);
    let pack = find_domain_pack("cadastral").expect("cadastral pack");
    let summary = sample_cadastral_summary(vid, true);
    let table = sample_parcel_table(vid, true);

    for viewport in [VIEWPORT_DESKTOP, VIEWPORT_NARROW] {
        let mut harness = HeadlessUiHarness::new(viewport);
        let mut analytics_view = AnalyticsViewConfig::default();
        analytics_view.apply_domain_pack_defaults("cadastral");
        let mut state = ContextDrawerState::default();
        state.apply_domain_pack_defaults("cadastral", false);
        state.cadastral_vector_id = Some(vid);

        let settled = harness.run_two_frames(|ui| {
            show_context_drawer(
                ui,
                ContextDrawerInputs {
                    active_domain_pack: &pack,
                    temporal_mode: SceneTemporalMode::SinglePass,
                    offline_mode: false,
                    layer_summaries: &[],
                    layers: &[],
                    aois: &[],
                    vector_summaries: std::slice::from_ref(&summary),
                    xyz_overlays: &[],
                    xyz_profile_names: &[],
                    parcel_table: Some(&table),
                    running: false,
                    progress: None,
                    result: None,
                    result_vector_id: None,
                    last_error: None,
                    picked_point: None,
                    selected_feature: None,
                    selected_polygon: None,
                    hovered_polygon: None,
                },
                &mut analytics_view,
                &mut state,
            )
        });
        let panel_rect = settled.value.1.expect("cadastral drawer rect");
        assert_finite_panel_rect(panel_rect, viewport);
        assert!(output_contains_text(
            &settled.output.shapes,
            "Cadastral Context"
        ));
        assert!(output_contains_text(&settled.output.shapes, "EPSG:3857"));
        assert!(output_contains_text(&settled.output.shapes, "NAD83"));
        assert!(output_contains_text(
            &settled.output.shapes,
            "P-201 (Residential)"
        ));
        assert!(output_contains_text(
            &settled.output.shapes,
            "P-202 (Agricultural)"
        ));

        // Stale `parcel_filter_column` from another vector layer self-heals to
        // `None` instead of silently hiding all matching rows.
        state.parcel_filter_column = Some("nonexistent_column".to_owned());
        state.parcel_search = "Agricultural".to_owned();
        let filtered = harness.run_two_frames(|ui| {
            show_context_drawer(
                ui,
                ContextDrawerInputs {
                    active_domain_pack: &pack,
                    temporal_mode: SceneTemporalMode::SinglePass,
                    offline_mode: false,
                    layer_summaries: &[],
                    layers: &[],
                    aois: &[],
                    vector_summaries: std::slice::from_ref(&summary),
                    xyz_overlays: &[],
                    xyz_profile_names: &[],
                    parcel_table: Some(&table),
                    running: false,
                    progress: None,
                    result: None,
                    result_vector_id: None,
                    last_error: None,
                    picked_point: None,
                    selected_feature: None,
                    selected_polygon: None,
                    hovered_polygon: None,
                },
                &mut analytics_view,
                &mut state,
            )
        });
        assert!(
            state.parcel_filter_column.is_none(),
            "stale parcel_filter_column must self-heal to None"
        );
        assert!(!output_contains_text(
            &filtered.output.shapes,
            "P-201 (Residential)"
        ));
        assert!(output_contains_text(
            &filtered.output.shapes,
            "P-202 (Agricultural)"
        ));

        // Synthetic click on "P-202 (Agricultural)" emits unified FeatureRef(vid, 1).
        let sel = harness.click_text("P-202 (Agricultural)", |ui| {
            let (actions, _) = show_context_drawer(
                ui,
                ContextDrawerInputs {
                    active_domain_pack: &pack,
                    temporal_mode: SceneTemporalMode::SinglePass,
                    offline_mode: false,
                    layer_summaries: &[],
                    layers: &[],
                    aois: &[],
                    vector_summaries: std::slice::from_ref(&summary),
                    xyz_overlays: &[],
                    xyz_profile_names: &[],
                    parcel_table: Some(&table),
                    running: false,
                    progress: None,
                    result: None,
                    result_vector_id: None,
                    last_error: None,
                    picked_point: None,
                    selected_feature: None,
                    selected_polygon: None,
                    hovered_polygon: None,
                },
                &mut analytics_view,
                &mut state,
            );
            actions.into_iter().find_map(|a| match a {
                ContextDrawerAction::SelectFeature(f) => f,
                _ => None,
            })
        });
        assert_eq!(
            sel,
            Some(FeatureRef {
                layer_id: vid,
                row_index: 1
            })
        );
    }
}

#[test]
fn explore_drawer_updated_empty_copy_mentions_inspect_point_and_plot_button() {
    let pack = find_domain_pack("explore").expect("explore pack");
    let layers = vec![LayerListEntry {
        id: LayerId::from_raw_for_test(3),
        name: "DEM.tif".to_owned(),
        visible: true,
        supports_slope_metric: true,
        is_terrain_drape: false,
    }];
    let mut harness = HeadlessUiHarness::desktop();
    let mut analytics_view = AnalyticsViewConfig::default();
    let mut state = ContextDrawerState {
        open: true,
        ..Default::default()
    };
    state.analytics.mode = AnalyticsMode::PixelSeries;
    state.analytics.metric = AnalyticsMetric::Default;

    let settled = harness.run_two_frames(|ui| {
        show_context_drawer(
            ui,
            ContextDrawerInputs {
                active_domain_pack: &pack,
                temporal_mode: SceneTemporalMode::SinglePass,
                offline_mode: false,
                layer_summaries: &[],
                layers: &layers,
                aois: &[],
                vector_summaries: &[],
                xyz_overlays: &[],
                xyz_profile_names: &[],
                parcel_table: None,
                running: false,
                progress: None,
                result: None,
                result_vector_id: None,
                last_error: None,
                picked_point: None,
                selected_feature: None,
                selected_polygon: None,
                hovered_polygon: None,
            },
            &mut analytics_view,
            &mut state,
        )
    });
    assert!(output_contains_text(
        &settled.output.shapes,
        "Inspect Point"
    ));
    assert!(output_contains_text(
        &settled.output.shapes,
        "Plot 1D Time-Series"
    ));
}

#[test]
fn forestry_stand_table_join_and_missing_dem_degradation_at_both_viewports() {
    let pack = find_domain_pack("forestry").expect("forestry pack");
    let opt_id = LayerId::from_raw_for_test(21);
    let dem_id = LayerId::from_raw_for_test(22);
    let vid = VectorLayerId::from_raw_for_test(4);

    let dem_summary = LayerSummary {
        id: dem_id,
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
                colormap: ColormapId::Inferno,
                invert_colormap: false,
                scale: 1.0,
                offset: 0.0,
                vertical_label: Some("m".to_owned()),
                gutter_fallback: false,
            },
        })),
    };
    let layers = vec![
        LayerListEntry {
            id: opt_id,
            name: "Sentinel-2 L2A · Burn & Canopy (NBR)".to_owned(),
            visible: true,
            supports_slope_metric: false,
            is_terrain_drape: false,
        },
        LayerListEntry {
            id: dem_id,
            name: "COP-DEM GLO-30".to_owned(),
            visible: true,
            supports_slope_metric: true,
            is_terrain_drape: true,
        },
    ];
    let aois = vec![PolygonAoiOption {
        id: vid,
        name: "Demo Forest Stands".to_owned(),
        polygon_count: 2,
    }];

    let mut stand0 = crate::analytics::types_for_test::make_aoi_poly(0, 1, "S-01", 180_000.0);
    stand0.name = "S-01 Pine".to_owned();
    let mut stand1 = crate::analytics::types_for_test::make_aoi_poly(1, 3, "S-02", 95_000.0);
    stand1.name = "S-02 Fir".to_owned();

    let joined_result = AnalyticsResult::Zonal(ZonalSeriesResult {
        layer_id: opt_id,
        layer_name: "Sentinel-2 L2A · Burn & Canopy (NBR)".to_owned(),
        aoi_name: "Demo Forest Stands".to_owned(),
        formula_or_band: "dNBR".to_owned(),
        unit: None,
        crs: "EPSG:32611".to_owned(),
        qa_mask_bits: Some(0b1110),
        weighting: WeightMode::Unweighted,
        polygons: vec![stand0.clone(), stand1.clone()],
        epochs: vec![ZonalEpochInfo {
            epoch_index: 0,
            date_label: "2024-07-05 → 2024-08-20".to_owned(),
            timestamp_utc: "2024-08-20T10:25:00Z".to_owned(),
        }],
        rows: vec![
            PolygonEpochRow {
                polygon_index: 0,
                polygon_id: "S-01".to_owned(),
                polygon_name: "S-01 Pine".to_owned(),
                epoch_index: 0,
                date_label: "2024-07-05 → 2024-08-20".to_owned(),
                timestamp_utc: "2024-08-20T10:25:00Z".to_owned(),
                scene_id: Some("A: S2_PRE | B: S2_POST".to_owned()),
                status: EpochRowStatus::Ok,
                stats: PolygonZonalStats {
                    valid_px: 100,
                    qa_masked_px: 5,
                    area_m2: 180_000.0,
                    mean: Some(0.72),
                    median: Some(0.74),
                    ..PolygonZonalStats::default()
                },
                error: None,
            },
            PolygonEpochRow {
                polygon_index: 1,
                polygon_id: "S-02".to_owned(),
                polygon_name: "S-02 Fir".to_owned(),
                epoch_index: 0,
                date_label: "2024-07-05 → 2024-08-20".to_owned(),
                timestamp_utc: "2024-08-20T10:25:00Z".to_owned(),
                scene_id: Some("A: S2_PRE | B: S2_POST".to_owned()),
                status: EpochRowStatus::Ok,
                stats: PolygonZonalStats {
                    valid_px: 100,
                    qa_masked_px: 0,
                    area_m2: 95_000.0,
                    mean: Some(0.05),
                    median: Some(0.04),
                    ..PolygonZonalStats::default()
                },
                error: None,
            },
        ],
        secondary_metrics: vec![SecondaryZonalMetric {
            layer_id: Some(dem_id),
            layer_name: "COP-DEM GLO-30".to_owned(),
            metric_label: "Slope".to_owned(),
            unit: Some("°".to_owned()),
            crs: "EPSG:4326".to_owned(),
            weighting: WeightMode::CosLat,
            error: None,
            rows: vec![
                SecondaryMetricPolygonRow {
                    polygon_index: 0,
                    feature_row_index: 1,
                    status: EpochRowStatus::Ok,
                    stats: PolygonZonalStats {
                        valid_px: 64,
                        area_m2: 180_000.0,
                        mean: Some(24.5),
                        ..PolygonZonalStats::default()
                    },
                    error: None,
                },
                SecondaryMetricPolygonRow {
                    polygon_index: 1,
                    feature_row_index: 3,
                    status: EpochRowStatus::Ok,
                    stats: PolygonZonalStats {
                        valid_px: 64,
                        area_m2: 95_000.0,
                        mean: Some(8.2),
                        ..PolygonZonalStats::default()
                    },
                    error: None,
                },
            ],
        }],
    });

    for viewport in [VIEWPORT_DESKTOP, VIEWPORT_NARROW] {
        let mut harness = HeadlessUiHarness::new(viewport);
        let mut analytics_view = AnalyticsViewConfig::default();
        analytics_view.apply_domain_pack_defaults("forestry");
        let mut state = ContextDrawerState::default();
        state.apply_domain_pack_defaults("forestry", true);
        let summaries = vec![dem_summary.clone()];

        let settled = harness.run_two_frames(|ui| {
            show_context_drawer(
                ui,
                ContextDrawerInputs {
                    active_domain_pack: &pack,
                    temporal_mode: SceneTemporalMode::SinglePass,
                    offline_mode: false,
                    layer_summaries: &summaries,
                    layers: &layers,
                    aois: &aois,
                    vector_summaries: &[],
                    xyz_overlays: &[],
                    xyz_profile_names: &[],
                    parcel_table: None,
                    running: false,
                    progress: None,
                    result: Some(&joined_result),
                    result_vector_id: Some(vid),
                    last_error: None,
                    picked_point: None,
                    selected_feature: None,
                    selected_polygon: None,
                    hovered_polygon: None,
                },
                &mut analytics_view,
                &mut state,
            )
            .1
        });
        let rect = settled.value.expect("Forestry drawer rect");
        assert_finite_panel_rect(rect, viewport);
        assert!(output_contains_text(
            &settled.output.shapes,
            "Forestry Context"
        ));
        assert!(output_contains_text(
            &settled.output.shapes,
            "2024-07-05 → 2024-08-20"
        ));
        assert!(output_contains_text(&settled.output.shapes, "24.5°"));
        assert!(output_contains_text(&settled.output.shapes, "High"));
        assert!(output_contains_text(&settled.output.shapes, "Unburned"));

        // Clicking "Run Stand Join" emits RunZonal pairing optical + secondary DEM slope pass.
        let run_act = harness.click_text("Run Stand Join", |ui| {
            let (actions, _) = show_context_drawer(
                ui,
                ContextDrawerInputs {
                    active_domain_pack: &pack,
                    temporal_mode: SceneTemporalMode::SinglePass,
                    offline_mode: false,
                    layer_summaries: &summaries,
                    layers: &layers,
                    aois: &aois,
                    vector_summaries: &[],
                    xyz_overlays: &[],
                    xyz_profile_names: &[],
                    parcel_table: None,
                    running: false,
                    progress: None,
                    result: Some(&joined_result),
                    result_vector_id: Some(vid),
                    last_error: None,
                    picked_point: None,
                    selected_feature: None,
                    selected_polygon: None,
                    hovered_polygon: None,
                },
                &mut analytics_view,
                &mut state,
            );
            actions.into_iter().find_map(|a| match a {
                ContextDrawerAction::Analytics(act) => Some(act),
                _ => None,
            })
        });
        assert_eq!(
            run_act,
            Some(AnalyticsUiAction::RunZonal {
                layer_id: opt_id,
                vector_layer_id: vid,
                weighting: WeightMode::Unweighted,
                metric: crate::analytics::AnalyticsMetric::Default,
                secondary: vec![crate::analytics::SecondaryZonalRequest::dem_slope(Some(
                    dem_id
                ))],
            })
        );

        // Clicking "Slope (°)" in Globe Fill switches choropleth metric & emits ChoroplethChanged.
        let choro_act = harness.click_text("Slope (°)", |ui| {
            let (actions, _) = show_context_drawer(
                ui,
                ContextDrawerInputs {
                    active_domain_pack: &pack,
                    temporal_mode: SceneTemporalMode::SinglePass,
                    offline_mode: false,
                    layer_summaries: &summaries,
                    layers: &layers,
                    aois: &aois,
                    vector_summaries: &[],
                    xyz_overlays: &[],
                    xyz_profile_names: &[],
                    parcel_table: None,
                    running: false,
                    progress: None,
                    result: Some(&joined_result),
                    result_vector_id: Some(vid),
                    last_error: None,
                    picked_point: None,
                    selected_feature: None,
                    selected_polygon: None,
                    hovered_polygon: None,
                },
                &mut analytics_view,
                &mut state,
            );
            actions
                .into_iter()
                .find(|a| matches!(a, ContextDrawerAction::ChoroplethChanged))
        });
        assert!(matches!(
            choro_act,
            Some(ContextDrawerAction::ChoroplethChanged)
        ));
        assert_eq!(analytics_view.choropleth_metric, ChoroplethMetric::SlopeDeg);
    }

    // Missing-DEM degradation renders actionable "Enable COP-DEM 30 m" CTA alongside optical dNBR.
    let mut missing_dem_res = match joined_result {
        AnalyticsResult::Zonal(z) => z,
        AnalyticsResult::Pixel(_) => unreachable!(),
    };
    missing_dem_res.secondary_metrics = vec![SecondaryZonalMetric {
        layer_id: None,
        layer_name: "COP-DEM GLO-30".to_owned(),
        metric_label: "Slope".to_owned(),
        unit: Some("°".to_owned()),
        crs: String::new(),
        weighting: WeightMode::CosLat,
        error: Some("No DEM layer loaded".to_owned()),
        rows: Vec::new(),
    }];
    let degraded = AnalyticsResult::Zonal(missing_dem_res);
    let mut h_deg = HeadlessUiHarness::desktop();
    let mut av_deg = AnalyticsViewConfig::default();
    av_deg.apply_domain_pack_defaults("forestry");
    let mut s_deg = ContextDrawerState::default();
    s_deg.apply_domain_pack_defaults("forestry", true);
    let enable_act = h_deg.click_text("Enable COP-DEM 30 m", |ui| {
        let (actions, _) = show_context_drawer(
            ui,
            ContextDrawerInputs {
                active_domain_pack: &pack,
                temporal_mode: SceneTemporalMode::SinglePass,
                offline_mode: false,
                layer_summaries: &[],
                layers: &layers[..1],
                aois: &aois,
                vector_summaries: &[],
                xyz_overlays: &[],
                xyz_profile_names: &[],
                parcel_table: None,
                running: false,
                progress: None,
                result: Some(&degraded),
                result_vector_id: Some(vid),
                last_error: None,
                picked_point: None,
                selected_feature: None,
                selected_polygon: None,
                hovered_polygon: None,
            },
            &mut av_deg,
            &mut s_deg,
        );
        actions
            .into_iter()
            .find(|a| matches!(a, ContextDrawerAction::EnableHillshadeDrape))
    });
    assert!(matches!(
        enable_act,
        Some(ContextDrawerAction::EnableHillshadeDrape)
    ));

    // Cross-domain switches must normalize unsupported ChoroplethMetric and
    // ZonalSortColumn modes rather than leaving no active Globe Fill button or
    // sorting on a column hidden in the target Domain Pack.
    let mut xdom = AnalyticsViewConfig::default();
    xdom.apply_domain_pack_defaults("agronomy");
    xdom.choropleth_metric = ChoroplethMetric::DeltaVsRef;
    xdom.zonal_sort_col = ZonalSortColumn::Alert;
    xdom.zonal_sort_asc = true;
    xdom.apply_domain_pack_defaults("forestry");
    assert_eq!(xdom.choropleth_metric, ChoroplethMetric::Mean);
    assert_eq!(xdom.choropleth_colormap, ColormapId::RdBu);
    assert_eq!(xdom.zonal_sort_col, ZonalSortColumn::Mean);
    assert!(!xdom.zonal_sort_asc);

    xdom.choropleth_metric = ChoroplethMetric::SlopeDeg;
    xdom.choropleth_colormap = ColormapId::Inferno;
    xdom.zonal_sort_col = ZonalSortColumn::Severity;
    xdom.zonal_sort_asc = true;
    xdom.apply_domain_pack_defaults("agronomy");
    assert_eq!(xdom.choropleth_metric, ChoroplethMetric::Mean);
    assert_eq!(xdom.choropleth_colormap, ColormapId::RdYlGn);
    assert_eq!(xdom.zonal_sort_col, ZonalSortColumn::Mean);
    assert!(!xdom.zonal_sort_asc);

    xdom.choropleth_metric = ChoroplethMetric::SlopeDeg;
    xdom.apply_domain_pack_defaults("explore");
    assert_eq!(xdom.choropleth_metric, ChoroplethMetric::Mean);
    assert_eq!(xdom.choropleth_colormap, ColormapId::RdYlGn);
}
