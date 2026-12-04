use eframe::egui;
use veldmap_core::geo::{FootprintBounds, PlanarAreaWarning};

use crate::analytics::{
    AnalyticsMetric, AnalyticsMode, AnalyticsResult, AnalyticsViewConfig, EpochRowStatus,
    PixelEpochPoint, PixelSeriesResult, PolygonEpochRow, PolygonZonalStats,
    SecondaryMetricPolygonRow, SecondaryZonalMetric, SecondaryZonalRequest, WeightMode,
    ZonalEpochInfo, ZonalSeriesResult, types_for_test::make_aoi_poly,
};
use crate::layers::{LayerId, LayerListEntry, LayerSummary, LayerSummaryKind};
use crate::ui::WorkspaceCommand;
use crate::ui::test_harness::{
    HeadlessUiHarness, VIEWPORT_DESKTOP, VIEWPORT_NARROW, assert_finite_panel_rect,
    base_layer_summary, base_vector_summary, output_contains_text, sample_cop_dem_layer,
};
use crate::vectors::{
    FeatureRef, ParcelTableRow, ParcelTableView, PolygonAoiOption, VectorLayerId,
};

use super::{
    AnalyticsUiAction, INSPECTOR_MAX_WIDTH_PT, INSPECTOR_MIN_WIDTH_PT, InspectorAction,
    InspectorInputs, InspectorState, InspectorTab, show_inspector_floating,
};

fn sample_optical_summary(id: LayerId) -> LayerSummary {
    use crate::layers::TrackKind;
    use crate::ui::test_harness::base_single_raster_summary;
    use veldmap_core::tile::{BandKey, PixelFormat, TileStreamSpec};

    let spec = TileStreamSpec::new(BandKey::Index(0), PixelFormat::R32Float, 0, 0);
    base_layer_summary(
        id,
        "Sentinel-2 dNBR",
        LayerSummaryKind::SingleRaster(base_single_raster_summary(
            "dnbr.tif",
            spec,
            TrackKind::Scientific,
        )),
    )
}

fn sample_large_parcel_table(vec_id: VectorLayerId, count: usize) -> ParcelTableView {
    let rows = (0..count)
        .map(|i| ParcelTableRow {
            row_index: i,
            feature_id: format!("P-{i:05}"),
            feature_name: Some(format!("Parcel {i:05}")),
            geometry_kind: "Polygon",
            geodesic_area_m2: Some(12_500.0 + i as f64),
            planar_area_m2: Some(25_000.0 + i as f64),
            planar_warning: Some(PlanarAreaWarning::WebMercatorDistortion),
            attributes: vec![(
                "owner".to_owned(),
                if i == 42 {
                    "SpecialOwner".to_owned()
                } else {
                    format!("Owner {i}")
                },
            )],
            bounds: Some(FootprintBounds {
                lat: 47.005,
                lon: 8.005,
                radius_deg: 0.01,
            }),
        })
        .collect();
    ParcelTableView::from_test_rows(
        vec_id,
        "National Parcels".to_owned(),
        Some("EPSG:3857".to_owned()),
        vec!["owner".to_owned()],
        rows,
    )
}

fn sample_zonal_with_slope_and_dnbr() -> ZonalSeriesResult {
    let primary_id = LayerId::from_raw_for_test(1);
    let dem_id = LayerId::from_raw_for_test(9);
    let mut poly = make_aoi_poly(0, 0, "S-1", 185_000.0);
    poly.name = "Ridge Stand 1".to_owned();
    ZonalSeriesResult {
        layer_id: primary_id,
        layer_name: "Sentinel-2 L2A".to_owned(),
        aoi_name: "Forest Stands".to_owned(),
        formula_or_band: "dNBR".to_owned(),
        unit: None,
        crs: "EPSG:32632".to_owned(),
        qa_mask_bits: None,
        weighting: WeightMode::Unweighted,
        polygons: vec![poly],
        epochs: vec![ZonalEpochInfo {
            epoch_index: 0,
            date_label: "2026-08-15".to_owned(),
            timestamp_utc: "2026-08-15T10:30:00Z".to_owned(),
        }],
        rows: vec![PolygonEpochRow {
            polygon_index: 0,
            polygon_id: "S-1".to_owned(),
            polygon_name: "Ridge Stand 1".to_owned(),
            epoch_index: 0,
            date_label: "2026-08-15".to_owned(),
            timestamp_utc: "2026-08-15T10:30:00Z".to_owned(),
            status: EpochRowStatus::Ok,
            stats: PolygonZonalStats {
                valid_px: 1200,
                nodata_px: 0,
                qa_masked_px: 50,
                area_m2: 185_000.0,
                mean: Some(0.68),
                std_dev: Some(0.08),
                min: Some(0.4),
                p10: Some(0.5),
                p25: Some(0.6),
                median: Some(0.67),
                p75: Some(0.74),
                p90: Some(0.8),
                max: Some(0.9),
                quantiles_approx: false,
            },
            scene_id: Some("S2A_32TMR_20260815".to_owned()),
            error: None,
        }],
        secondary_metrics: vec![SecondaryZonalMetric {
            layer_id: Some(dem_id),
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
                    valid_px: 200,
                    nodata_px: 0,
                    qa_masked_px: 0,
                    area_m2: 185_000.0,
                    mean: Some(24.5),
                    std_dev: Some(3.0),
                    min: Some(12.0),
                    p10: Some(18.0),
                    p25: Some(21.0),
                    median: Some(24.0),
                    p75: Some(28.0),
                    p90: Some(30.0),
                    max: Some(34.0),
                    quantiles_approx: false,
                },
                error: None,
            }],
            error: None,
        }],
    }
}

fn sample_pixel_result() -> PixelSeriesResult {
    PixelSeriesResult {
        layer_id: LayerId::from_raw_for_test(1),
        layer_name: "Sentinel-2 L2A".to_owned(),
        formula_or_band: "NDVI".to_owned(),
        unit: None,
        crs: "EPSG:32632".to_owned(),
        qa_mask_bits: None,
        lat_deg: 46.52,
        lon_deg: 7.98,
        points: (0..25)
            .map(|i| PixelEpochPoint {
                epoch_index: i,
                date_label: format!("2026-06-{:02}", (i % 28) + 1),
                timestamp_utc: format!("2026-06-{:02}T10:30:00Z", (i % 28) + 1),
                status: EpochRowStatus::Ok,
                value: Some(0.35 + (i as f64) * 0.015),
                qa_value: None,
                qa_label: None,
                cloud_cover: Some(5.0),
                scene_id: None,
                error: None,
            })
            .collect(),
    }
}

#[test]
fn inspector_virtualized_parcel_table_renders_10k_rows_cleanly_and_filters() {
    let vec_id = VectorLayerId::from_raw_for_test(7);
    let parcel_table = sample_large_parcel_table(vec_id, 10_000);
    let mut vec_summary = base_vector_summary(vec_id, "National Parcels");
    vec_summary.source_crs_label = Some("EPSG:3857".to_owned());
    vec_summary.is_web_mercator = true;
    vec_summary.feature_count = 10_000;
    let vectors = vec![vec_summary];

    let mut harness = HeadlessUiHarness::desktop();
    let vp = egui::Rect::from_min_size(egui::Pos2::ZERO, VIEWPORT_DESKTOP);
    let mut av = AnalyticsViewConfig::default();
    let mut state = InspectorState {
        open: true,
        tab: InspectorTab::Table,
        table_vector_id: Some(vec_id),
        ..InspectorState::default()
    };

    let settled = harness.run_two_frames(|ui| {
        show_inspector_floating(
            ui.ctx(),
            vp,
            InspectorInputs {
                offline_mode: false,
                layer_summaries: &[],
                layers: &[],
                aois: &[],
                vector_summaries: &vectors,
                parcel_table: Some(&parcel_table),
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
            &mut av,
            &mut state,
        )
    });
    let rect = settled.value.1.expect("open Inspector must return rect");
    assert_finite_panel_rect(rect, VIEWPORT_DESKTOP);
    assert!(output_contains_text(
        &settled.output.shapes,
        "Showing 10000 of 10000 features"
    ));
    assert!(output_contains_text(
        &settled.output.shapes,
        "EPSG:3857 planar area is distorted"
    ));
    // Must NOT carry over the old bulky Orthophotos & BYOK XYZ box.
    assert!(!output_contains_text(
        &settled.output.shapes,
        "Orthophotos & BYOK XYZ"
    ));

    // Apply search filter targeting row #42 (`SpecialOwner`) -> cache filters to 1 row.
    state.table_search = "SpecialOwner".to_owned();
    let filtered = harness.run_two_frames(|ui| {
        show_inspector_floating(
            ui.ctx(),
            vp,
            InspectorInputs {
                offline_mode: false,
                layer_summaries: &[],
                layers: &[],
                aois: &[],
                vector_summaries: &vectors,
                parcel_table: Some(&parcel_table),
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
            &mut av,
            &mut state,
        )
    });
    assert!(output_contains_text(
        &filtered.output.shapes,
        "Showing 1 of 10000 features"
    ));
    assert!(output_contains_text(
        &filtered.output.shapes,
        "Parcel 00042"
    ));

    // Clicking ◎ emits ZoomToFeature for row 42.
    let zoom_act = harness.click_text("◎", |ui| {
        show_inspector_floating(
            ui.ctx(),
            vp,
            InspectorInputs {
                offline_mode: false,
                layer_summaries: &[],
                layers: &[],
                aois: &[],
                vector_summaries: &vectors,
                parcel_table: Some(&parcel_table),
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
            &mut av,
            &mut state,
        )
        .0
        .into_iter()
        .find(|a| matches!(a, InspectorAction::ZoomToFeature(_)))
    });
    assert!(matches!(
        zoom_act,
        Some(InspectorAction::ZoomToFeature(FeatureRef {
            layer_id,
            row_index: 42
        })) if layer_id == vec_id
    ));
}

#[test]
fn inspector_analytics_auto_prefers_optical_joins_dem_slope_and_renders_1d_pixel() {
    let opt_id = LayerId::from_raw_for_test(1);
    let dem_id = LayerId::from_raw_for_test(2);
    let vec_id = VectorLayerId::from_raw_for_test(3);

    // Put DEM AFTER optical in stack to confirm auto-selection prefers optical over DEM.
    let summaries = vec![sample_optical_summary(opt_id), sample_cop_dem_layer(dem_id)];
    let entries = vec![
        LayerListEntry {
            id: opt_id,
            name: "Sentinel-2 dNBR".to_owned(),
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
        id: vec_id,
        name: "Forest Stands".to_owned(),
        polygon_count: 1,
    }];
    let zonal_result = AnalyticsResult::Zonal(sample_zonal_with_slope_and_dnbr());

    let mut harness = HeadlessUiHarness::desktop();
    let vp = egui::Rect::from_min_size(egui::Pos2::ZERO, VIEWPORT_DESKTOP);
    let mut av = AnalyticsViewConfig::default();
    let mut state = InspectorState {
        open: true,
        tab: InspectorTab::Analytics,
        include_dem_slope: true,
        ..InspectorState::default()
    };

    // Clicking "Run Analysis" emits RunZonal targeting opt_id + SecondaryZonalRequest::dem_slope(Some(dem_id)).
    let run_act = harness.click_text("Run Analysis", |ui| {
        show_inspector_floating(
            ui.ctx(),
            vp,
            InspectorInputs {
                offline_mode: false,
                layer_summaries: &summaries,
                layers: &entries,
                aois: &aois,
                vector_summaries: &[],
                parcel_table: None,
                running: false,
                progress: None,
                result: Some(&zonal_result),
                result_vector_id: Some(vec_id),
                last_error: None,
                picked_point: None,
                selected_feature: None,
                selected_polygon: None,
                hovered_polygon: None,
            },
            &mut av,
            &mut state,
        )
        .0
        .into_iter()
        .find(|a| {
            matches!(
                a,
                InspectorAction::Analytics(AnalyticsUiAction::RunZonal { .. })
            )
        })
    });
    assert_eq!(state.analytics.selected_layer, Some(opt_id));
    assert!(matches!(
        run_act,
        Some(InspectorAction::Analytics(AnalyticsUiAction::RunZonal {
            layer_id,
            vector_layer_id,
            secondary,
            ..
        })) if layer_id == opt_id
            && vector_layer_id == vec_id
            && secondary == vec![SecondaryZonalRequest::dem_slope(Some(dem_id))]
    ));

    // Verify BurnSeverityClass badge ("High") and Slope ° ("24.5°") render cleanly.
    let settled_zonal = harness.run_two_frames(|ui| {
        show_inspector_floating(
            ui.ctx(),
            vp,
            InspectorInputs {
                offline_mode: false,
                layer_summaries: &summaries,
                layers: &entries,
                aois: &aois,
                vector_summaries: &[],
                parcel_table: None,
                running: false,
                progress: None,
                result: Some(&zonal_result),
                result_vector_id: Some(vec_id),
                last_error: None,
                picked_point: None,
                selected_feature: None,
                selected_polygon: None,
                hovered_polygon: None,
            },
            &mut av,
            &mut state,
        )
    });
    assert!(output_contains_text(&settled_zonal.output.shapes, "24.5°"));
    assert!(output_contains_text(&settled_zonal.output.shapes, "High"));

    // Without DEM loaded, "+ Add COP-DEM 30 m" emits WorkspaceCommand::AttachCopDemGlo30.
    let opt_only_summaries = vec![sample_optical_summary(opt_id)];
    let opt_only_entries = vec![entries[0].clone()];
    let add_dem = harness.click_text("+ Add COP-DEM 30 m", |ui| {
        show_inspector_floating(
            ui.ctx(),
            vp,
            InspectorInputs {
                offline_mode: false,
                layer_summaries: &opt_only_summaries,
                layers: &opt_only_entries,
                aois: &aois,
                vector_summaries: &[],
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
            &mut av,
            &mut state,
        )
        .0
        .into_iter()
        .find(|a| {
            matches!(
                a,
                InspectorAction::Workspace(WorkspaceCommand::AttachCopDemGlo30)
            )
        })
    });
    assert!(add_dem.is_some());

    // 1D Pixel mode renders dense (> 20 epoch) chart + table + Re-run Pixel cleanly.
    state.analytics.mode = AnalyticsMode::PixelSeries;
    let px_result = AnalyticsResult::Pixel(sample_pixel_result());
    let rerun_act = harness.click_text("Re-run Pixel", |ui| {
        show_inspector_floating(
            ui.ctx(),
            vp,
            InspectorInputs {
                offline_mode: false,
                layer_summaries: &summaries,
                layers: &entries,
                aois: &aois,
                vector_summaries: &[],
                parcel_table: None,
                running: false,
                progress: None,
                result: Some(&px_result),
                result_vector_id: None,
                last_error: None,
                picked_point: Some((46.52, 7.98)),
                selected_feature: None,
                selected_polygon: None,
                hovered_polygon: None,
            },
            &mut av,
            &mut state,
        )
        .0
        .into_iter()
        .find(|a| {
            matches!(
                a,
                InspectorAction::Analytics(AnalyticsUiAction::RunPixel { .. })
            )
        })
    });
    assert!(matches!(
        rerun_act,
        Some(InspectorAction::Analytics(AnalyticsUiAction::RunPixel {
            layer_id,
            metric: AnalyticsMetric::Default,
        })) if layer_id == opt_id
    ));
}

#[test]
fn inspector_left_edge_resize_clamps_width_and_fits_narrow_viewport() {
    use crate::ui::inspector::table::compute_table_column_widths_for_crs;

    let mut state = InspectorState {
        open: true,
        ..InspectorState::default()
    };
    state.apply_left_edge_drag_delta(-500.0, INSPECTOR_MAX_WIDTH_PT);
    assert_eq!(state.width_pt, INSPECTOR_MAX_WIDTH_PT);
    state.apply_left_edge_drag_delta(500.0, INSPECTOR_MAX_WIDTH_PT);
    assert_eq!(state.width_pt, INSPECTOR_MIN_WIDTH_PT);

    // On a < 1294 pt viewport (e.g. 1024 pt -> effective max = 348.16 pt),
    // dragging left past the viewport cap must clamp to effective max so
    // dragging back right responds immediately with zero dead-zone.
    let narrow_max = crate::ui::shell::floating_right_panel_max_width(1024.0);
    state.apply_left_edge_drag_delta(-200.0, narrow_max);
    assert!((state.width_pt - narrow_max).abs() < 1e-3);
    state.apply_left_edge_drag_delta(20.0, narrow_max);
    assert!((state.width_pt - (narrow_max - 20.0)).abs() < 1e-3);

    // Minimum 300 pt Inspector width (`inner_w = 280 pt`): Table columns + gaps + scrollbar <= 280 pt
    // for both projected and geographic CRS tables.
    for projected in [true, false] {
        let cols = compute_table_column_widths_for_crs(INSPECTOR_MIN_WIDTH_PT - 20.0, projected);
        let total_w = cols.total_with_gaps_and_scrollbar();
        assert!(
            total_w <= INSPECTOR_MIN_WIDTH_PT - 20.0 + 0.01,
            "Table columns + gaps + scrollbar ({total_w:.1}, projected={projected}) must fit inside 280 pt inner width"
        );
    }

    let mut harness = HeadlessUiHarness::narrow();
    let vp = egui::Rect::from_min_size(egui::Pos2::ZERO, VIEWPORT_NARROW);
    let mut av = AnalyticsViewConfig::default();
    let settled = harness.run_two_frames(|ui| {
        show_inspector_floating(
            ui.ctx(),
            vp,
            InspectorInputs {
                offline_mode: false,
                layer_summaries: &[],
                layers: &[],
                aois: &[],
                vector_summaries: &[],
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
            &mut av,
            &mut state,
        )
    });
    let rect = settled.value.1.expect("narrow inspector rect");
    assert_finite_panel_rect(rect, VIEWPORT_NARROW);
}

#[test]
fn inspector_analytics_hides_stale_placeholder_while_running_and_emits_pick_point() {
    let mut harness = HeadlessUiHarness::desktop();
    let vp = egui::Rect::from_min_size(egui::Pos2::ZERO, VIEWPORT_DESKTOP);
    let mut av = AnalyticsViewConfig::default();
    let lid = LayerId::from_raw_for_test(4);
    let layers = vec![LayerListEntry {
        id: lid,
        name: "Sentinel-2 L2A".to_owned(),
        visible: true,
        is_terrain_drape: false,
        supports_slope_metric: false,
    }];
    let aois = vec![PolygonAoiOption {
        id: VectorLayerId::from_raw_for_test(1),
        name: "Fields".to_owned(),
        polygon_count: 2,
    }];

    // 1. While running == true with no result yet, show spinner without stale placeholder.
    let mut state = InspectorState {
        open: true,
        ..InspectorState::default()
    };
    let running_frame = harness.run_two_frames(|ui| {
        show_inspector_floating(
            ui.ctx(),
            vp,
            InspectorInputs {
                offline_mode: false,
                layer_summaries: &[],
                layers: &layers,
                aois: &aois,
                vector_summaries: &[],
                parcel_table: None,
                running: true,
                progress: None,
                result: None,
                result_vector_id: None,
                last_error: None,
                picked_point: None,
                selected_feature: None,
                selected_polygon: None,
                hovered_polygon: None,
            },
            &mut av,
            &mut state,
        )
    });
    assert!(output_contains_text(
        &running_frame.output.shapes,
        "Running analysis…"
    ));
    assert!(
        !output_contains_text(
            &running_frame.output.shapes,
            "Pick a Raster layer and polygon AOI above"
        ),
        "running indicator must replace stale empty placeholder"
    );

    // 2. In 1D Pixel mode, clicking 'Pick Point on Map' emits SetPickPoint(true).
    state.analytics.mode = AnalyticsMode::PixelSeries;
    let pick_act = harness.click_text("Pick Point on Map", |ui| {
        show_inspector_floating(
            ui.ctx(),
            vp,
            InspectorInputs {
                offline_mode: false,
                layer_summaries: &[],
                layers: &layers,
                aois: &aois,
                vector_summaries: &[],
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
            &mut av,
            &mut state,
        )
        .0
        .into_iter()
        .find(|a| {
            matches!(
                a,
                InspectorAction::Analytics(AnalyticsUiAction::SetPickPoint(true))
            )
        })
    });
    assert!(pick_act.is_some());
}

#[test]
fn inspector_table_aligns_header_and_row_columns_and_hides_planar_for_geographic_crs() {
    use crate::ui::test_harness::find_text_rect;

    let vec_id = VectorLayerId::from_raw_for_test(11);
    let geo_table = ParcelTableView::from_test_rows(
        vec_id,
        "Drawn Boundaries".to_owned(),
        None,
        vec!["name".to_owned()],
        vec![ParcelTableRow {
            row_index: 0,
            feature_id: "B-1".to_owned(),
            feature_name: Some("Boundary #1".to_owned()),
            geometry_kind: "Polygon",
            geodesic_area_m2: Some(4_612_000.0),
            planar_area_m2: None,
            planar_warning: None,
            attributes: vec![("name".to_owned(), "FieldA".to_owned())],
            bounds: Some(FootprintBounds {
                lat: 42.036,
                lon: -93.628,
                radius_deg: 0.02,
            }),
        }],
    );
    let mut vec_summary = base_vector_summary(vec_id, "Drawn Boundaries");
    vec_summary.source_crs_label = None;
    vec_summary.feature_count = 1;
    let vectors = vec![vec_summary];

    let mut harness = HeadlessUiHarness::desktop();
    let vp = egui::Rect::from_min_size(egui::Pos2::ZERO, VIEWPORT_DESKTOP);
    let mut av = AnalyticsViewConfig::default();
    let mut state = InspectorState {
        open: true,
        tab: InspectorTab::Table,
        table_vector_id: Some(vec_id),
        ..InspectorState::default()
    };

    let settled = harness.run_two_frames(|ui| {
        show_inspector_floating(
            ui.ctx(),
            vp,
            InspectorInputs {
                offline_mode: false,
                layer_summaries: &[],
                layers: &[],
                aois: &[],
                vector_summaries: &vectors,
                parcel_table: Some(&geo_table),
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
            &mut av,
            &mut state,
        )
    });

    // Geographic CRS hides Planar column completely and displays Boundary #1 untruncated.
    assert!(
        !output_contains_text(&settled.output.shapes, "Planar"),
        "Geographic CRS table must hide the Planar column"
    );
    assert!(output_contains_text(
        &settled.output.shapes,
        "Geographic CRS (geodesic area)"
    ));
    assert!(output_contains_text(&settled.output.shapes, "Boundary #1"));

    // Header columns align pixel-for-pixel with row cells!
    let hdr_geo = find_text_rect(&settled.output.shapes, "Geodesic").expect("Geodesic header");
    let row_geo = find_text_rect(&settled.output.shapes, "4.612 km²").expect("Geodesic cell");
    assert!(
        (hdr_geo.left() - row_geo.left()).abs() <= 2.5,
        "Geodesic header ({hdr_geo:?}) and row cell ({row_geo:?}) must share column X origin"
    );

    let hdr_attr = find_text_rect(&settled.output.shapes, "Attributes").expect("Attributes header");
    let row_attr = find_text_rect(&settled.output.shapes, "name=FieldA").expect("Attributes cell");
    assert!(
        (hdr_attr.left() - row_attr.left()).abs() <= 2.5,
        "Attributes header ({hdr_attr:?}) and row cell ({row_attr:?}) must share column X origin"
    );
}
