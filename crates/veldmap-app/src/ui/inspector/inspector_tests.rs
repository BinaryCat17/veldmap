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
                sum_w: 1200.0,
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
                    sum_w: 200.0,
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
            series_range: crate::analytics::SeriesRangePreset::Days90,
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

    // Header columns align pixel-for-pixel with row cells (including `Name` <-> `Boundary #1`)!
    let hdr_name = find_text_rect(&settled.output.shapes, "Name").expect("Name header");
    let row_name = find_text_rect(&settled.output.shapes, "Boundary #1").expect("Boundary #1 cell");
    assert!(
        (hdr_name.left() - row_name.left()).abs() <= 2.5,
        "Name header ({hdr_name:?}) and Boundary #1 ({row_name:?}) must share column X origin with zero stray indentation"
    );

    let hdr_area = find_text_rect(&settled.output.shapes, "Area").expect("Area header");
    let row_area = find_text_rect(&settled.output.shapes, "4.612 km²").expect("Area cell");
    assert!(
        (hdr_area.left() - row_area.left()).abs() <= 2.5,
        "Area header ({hdr_area:?}) and row cell ({row_area:?}) must share column X origin"
    );

    let hdr_attr = find_text_rect(&settled.output.shapes, "Attributes").expect("Attributes header");
    let row_attr = find_text_rect(&settled.output.shapes, "name=FieldA").expect("Attributes cell");
    assert!(
        (hdr_attr.left() - row_attr.left()).abs() <= 2.5,
        "Attributes header ({hdr_attr:?}) and row cell ({row_attr:?}) must share column X origin"
    );
    // Singular pluralization: 1 feature (never "1 features").
    assert!(output_contains_text(&settled.output.shapes, "1 feature"));
    assert!(!output_contains_text(&settled.output.shapes, "1 features"));
}

#[test]
fn inspector_zonal_defaults_current_date_toggles_time_series_presets_kpis_labels_and_legend() {
    use crate::analytics::{SeriesRangePreset, ZonalTemporalScope};
    use crate::colormap::ColormapId;
    use crate::layers::{
        BandMathSummary, CatalogMosaicCompareMode, CatalogMosaicLens, CatalogMosaicSummary,
    };
    use veldmap_core::clock::{SceneTemporalMode, UtcDate};
    use veldmap_core::domain::QaMaskSchema;
    use veldmap_core::expr::DiffSign;

    let s2_id = LayerId::from_raw_for_test(31);
    let vec_id = VectorLayerId::from_raw_for_test(32);

    let cm_summary = base_layer_summary(
        s2_id,
        "Sentinel-2 L2A",
        LayerSummaryKind::CatalogMosaic(Box::new(CatalogMosaicSummary {
            sensor_profile_id: Some("sentinel-2-l2a".to_owned()),
            lens: CatalogMosaicLens::analytical("ndvi"),
            active_stream_kind: None,
            too_coarse: false,
            viewport_mpp: 10.0,
            required_mpp: 150.0,
            visible_mgrs_count: 1,
            max_tiles: 4,
            visible_open_scenes: 1,
            loading_scenes: 0,
            primary_loading_scenes: 0,
            discovering_pages: 0,
            background_discovering_pages: 0,
            hydrating_items: 0,
            primary_hydrating_items: 0,
            failed_scenes: 0,
            max_cloud_cover: 20.0,
            compare: CatalogMosaicCompareMode::Single,
            has_clock_comparison: false,
            epoch_a_date: None,
            epoch_b_date: "2026-11-26".to_owned(),
            temporal_mode: SceneTemporalMode::CloudFreeComposite { window_days: 90 },
            discovered_ticks: Vec::new(),
            winning_center_date: UtcDate::new(2026, 11, 26),
            no_clear_imagery: false,
            band_math: BandMathSummary {
                width: 10980,
                height: 10980,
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
                qa_mask_bits: 1 << 9,
                qa_default_mask_bits: 1 << 9,
                qa_snow_user_overridden: false,
                qa_dilation_px: 1,
                inputs: Vec::new(),
                qa_label: None,
                unit_warning: None,
            },
            diff_colormap: ColormapId::RdBu,
            diff_invert_colormap: false,
            diff_stretch_min: -0.5,
            diff_stretch_max: 0.5,
            last_error: None,
            is_offline: false,
            auto_stream_paused: false,
        })),
    );
    let summaries = vec![cm_summary];
    let entries = vec![LayerListEntry {
        id: s2_id,
        name: "Sentinel-2 L2A".to_owned(),
        visible: true,
        supports_slope_metric: false,
        is_terrain_drape: false,
    }];
    let aois = vec![PolygonAoiOption {
        id: vec_id,
        name: "Boundary".to_owned(),
        polygon_count: 1,
    }];

    // Build a 3-epoch zonal result with Min/Max/Std and one QaMasked pass so chart legend & KPIs render.
    let mut poly = make_aoi_poly(0, 0, "B-1", 4_612_000.0);
    poly.name = "Boundary #1".to_owned();
    let zonal_series = AnalyticsResult::Zonal(ZonalSeriesResult {
        layer_id: s2_id,
        layer_name: "Sentinel-2 L2A".to_owned(),
        aoi_name: "Boundary".to_owned(),
        formula_or_band: "NDVI".to_owned(),
        unit: None,
        crs: "EPSG:32637".to_owned(),
        qa_mask_bits: Some(1 << 9),
        weighting: WeightMode::Unweighted,
        polygons: vec![poly],
        epochs: vec![
            ZonalEpochInfo {
                epoch_index: 0,
                date_label: "2026-09-10".to_owned(),
                timestamp_utc: "2026-09-10T08:00:00Z".to_owned(),
            },
            ZonalEpochInfo {
                epoch_index: 1,
                date_label: "2026-10-15".to_owned(),
                timestamp_utc: "2026-10-15T08:00:00Z".to_owned(),
            },
            ZonalEpochInfo {
                epoch_index: 2,
                date_label: "2026-11-26".to_owned(),
                timestamp_utc: "2026-11-26T08:00:00Z".to_owned(),
            },
        ],
        rows: vec![
            PolygonEpochRow {
                polygon_index: 0,
                polygon_id: "B-1".to_owned(),
                polygon_name: "Boundary #1".to_owned(),
                epoch_index: 0,
                date_label: "2026-09-10".to_owned(),
                timestamp_utc: "2026-09-10T08:00:00Z".to_owned(),
                scene_id: None,
                status: EpochRowStatus::Ok,
                stats: PolygonZonalStats {
                    valid_px: 1000,
                    qa_masked_px: 0,
                    nodata_px: 0,
                    area_m2: 4_612_000.0,
                    mean: Some(0.45),
                    min: Some(0.12),
                    max: Some(0.81),
                    std_dev: Some(0.11),
                    ..PolygonZonalStats::default()
                },
                error: None,
            },
            PolygonEpochRow {
                polygon_index: 0,
                polygon_id: "B-1".to_owned(),
                polygon_name: "Boundary #1".to_owned(),
                epoch_index: 1,
                date_label: "2026-10-15".to_owned(),
                timestamp_utc: "2026-10-15T08:00:00Z".to_owned(),
                scene_id: None,
                status: EpochRowStatus::QaMasked,
                stats: PolygonZonalStats {
                    valid_px: 0,
                    qa_masked_px: 1000,
                    nodata_px: 0,
                    area_m2: 4_612_000.0,
                    ..PolygonZonalStats::default()
                },
                error: None,
            },
            PolygonEpochRow {
                polygon_index: 0,
                polygon_id: "B-1".to_owned(),
                polygon_name: "Boundary #1".to_owned(),
                epoch_index: 2,
                date_label: "2026-11-26".to_owned(),
                timestamp_utc: "2026-11-26T08:00:00Z".to_owned(),
                scene_id: None,
                status: EpochRowStatus::Ok,
                stats: PolygonZonalStats {
                    valid_px: 950,
                    qa_masked_px: 50,
                    nodata_px: 0,
                    area_m2: 4_612_000.0,
                    mean: Some(0.542),
                    min: Some(0.185),
                    max: Some(0.842),
                    std_dev: Some(0.094),
                    ..PolygonZonalStats::default()
                },
                error: None,
            },
        ],
        secondary_metrics: Vec::new(),
    });

    let mut harness = HeadlessUiHarness::desktop();
    let vp = egui::Rect::from_min_size(egui::Pos2::ZERO, VIEWPORT_DESKTOP);
    let mut av = AnalyticsViewConfig::default();
    let mut state = InspectorState {
        open: true,
        tab: InspectorTab::Analytics,
        ..InspectorState::default()
    };
    state.analytics.mode = AnalyticsMode::ZonalAoi;
    state.analytics.selected_layer = Some(s2_id);
    state.analytics.selected_vector_id = Some(vec_id);

    // 1. Defaults: Current Date scope, 90d preset, plain-English labels, Min/Max/Std KPIs,
    //    consistent area formatting ("4.612 km²"), and chart legend.
    assert_eq!(state.analytics.zonal_scope, ZonalTemporalScope::CurrentDate);
    assert_eq!(state.analytics.series_range, SeriesRangePreset::Days90);

    let settled = harness.run_two_frames(|ui| {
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
                result: Some(&zonal_series),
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
    assert!(output_contains_text(
        &settled.output.shapes,
        "Active composite (latest 2026-11-26)"
    ));
    assert!(output_contains_text(
        &settled.output.shapes,
        "Uniform (per pixel)"
    ));
    assert!(output_contains_text(
        &settled.output.shapes,
        "Green–Red (NDVI)"
    ));
    assert!(!output_contains_text(
        &settled.output.shapes,
        "RdYlGn (NDVI)"
    ));
    assert!(output_contains_text(&settled.output.shapes, "4.612 km²"));
    assert!(output_contains_text(&settled.output.shapes, "0.185"));
    assert!(output_contains_text(&settled.output.shapes, "0.842"));
    assert!(output_contains_text(&settled.output.shapes, "0.094"));
    assert!(output_contains_text(
        &settled.output.shapes,
        "○ QA-masked / cloudy"
    ));

    // Clicking Run Analysis in default Current Date mode emits CurrentDate scope.
    let run_cur = harness.click_text("Run Analysis", |ui| {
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
                InspectorAction::Analytics(AnalyticsUiAction::RunZonal { .. })
            )
        })
    });
    assert!(matches!(
        run_cur,
        Some(InspectorAction::Analytics(AnalyticsUiAction::RunZonal {
            temporal_scope: ZonalTemporalScope::CurrentDate,
            series_range: SeriesRangePreset::Days90,
            ..
        }))
    ));

    // 2. Toggle to `Time Series` -> `[30d | 90d | 6M | 1Y]` appears with 90d default,
    //    clicking `30d` updates scope summary and emits Days30 on Run Analysis!
    let _ = harness.click_text("Time Series", |ui| {
        Some(show_inspector_floating(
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
        ))
    });
    assert_eq!(state.analytics.zonal_scope, ZonalTemporalScope::TimeSeries);
    let ts_90 = harness.run_two_frames(|ui| {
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
        &ts_90.output.shapes,
        "Last 90 days (up to 14 passes)"
    ));

    let _ = harness.click_text("30d", |ui| {
        Some(show_inspector_floating(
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
        ))
    });
    assert_eq!(state.analytics.series_range, SeriesRangePreset::Days30);
    let run_30d = harness.click_text("Run Analysis", |ui| {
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
                InspectorAction::Analytics(AnalyticsUiAction::RunZonal { .. })
            )
        })
    });
    assert!(matches!(
        run_30d,
        Some(InspectorAction::Analytics(AnalyticsUiAction::RunZonal {
            temporal_scope: ZonalTemporalScope::TimeSeries,
            series_range: SeriesRangePreset::Days30,
            ..
        }))
    ));

    // 3. Switching to 1D Pixel shows range presets AND chart legend on multi-pass pixel result.
    state.analytics.mode = AnalyticsMode::PixelSeries;
    let px_res = AnalyticsResult::Pixel(PixelSeriesResult {
        layer_id: s2_id,
        layer_name: "Sentinel-2 L2A".to_owned(),
        formula_or_band: "NDVI".to_owned(),
        unit: None,
        crs: "EPSG:32637".to_owned(),
        qa_mask_bits: Some(1 << 9),
        lat_deg: 47.0,
        lon_deg: 39.0,
        points: vec![
            PixelEpochPoint {
                epoch_index: 0,
                date_label: "2026-10-01".to_owned(),
                timestamp_utc: "2026-10-01T08:00:00Z".to_owned(),
                scene_id: None,
                status: EpochRowStatus::Ok,
                value: Some(0.61),
                qa_value: Some(4),
                qa_label: Some("Vegetation".to_owned()),
                cloud_cover: Some(5.0),
                error: None,
            },
            PixelEpochPoint {
                epoch_index: 1,
                date_label: "2026-10-11".to_owned(),
                timestamp_utc: "2026-10-11T08:00:00Z".to_owned(),
                scene_id: None,
                status: EpochRowStatus::QaMasked,
                value: None,
                qa_value: Some(9),
                qa_label: Some("Cloud High Prob.".to_owned()),
                cloud_cover: Some(85.0),
                error: None,
            },
        ],
    });
    let px_settled = harness.run_two_frames(|ui| {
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
                result: Some(&px_res),
                result_vector_id: None,
                last_error: None,
                picked_point: Some((47.0, 39.0)),
                selected_feature: None,
                selected_polygon: None,
                hovered_polygon: None,
            },
            &mut av,
            &mut state,
        )
    });
    assert!(output_contains_text(&px_settled.output.shapes, "Range:"));
    assert!(output_contains_text(
        &px_settled.output.shapes,
        "○ QA-masked / cloudy"
    ));

    // 4. Compare Δ Diff suppresses Scope/Range ONLY in ZonalAoi mode; 1D Pixel keeps
    //    [30d | 90d | 6M | 1Y] and its honest range summary!
    let mut diff_summaries = summaries;
    if let LayerSummaryKind::CatalogMosaic(ref mut cm) = diff_summaries[0].kind {
        cm.compare = CatalogMosaicCompareMode::ScalarDiff;
        cm.epoch_a_date = Some("2026-08-01".to_owned());
    }
    state.analytics.mode = AnalyticsMode::ZonalAoi;
    let diff_zonal = harness.run_two_frames(|ui| {
        show_inspector_floating(
            ui.ctx(),
            vp,
            InspectorInputs {
                offline_mode: false,
                layer_summaries: &diff_summaries,
                layers: &entries,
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
    });
    assert!(output_contains_text(
        &diff_zonal.output.shapes,
        "Active Compare diff (2026-08-01 vs 2026-11-26)"
    ));
    assert!(!output_contains_text(&diff_zonal.output.shapes, "Range:"));

    state.analytics.mode = AnalyticsMode::PixelSeries;
    state.analytics.series_range = SeriesRangePreset::Days90;
    let diff_pixel = harness.run_two_frames(|ui| {
        show_inspector_floating(
            ui.ctx(),
            vp,
            InspectorInputs {
                offline_mode: false,
                layer_summaries: &diff_summaries,
                layers: &entries,
                aois: &aois,
                vector_summaries: &[],
                parcel_table: None,
                running: false,
                progress: None,
                result: None,
                result_vector_id: None,
                last_error: None,
                picked_point: Some((47.0, 39.0)),
                selected_feature: None,
                selected_polygon: None,
                hovered_polygon: None,
            },
            &mut av,
            &mut state,
        )
    });
    assert!(
        output_contains_text(&diff_pixel.output.shapes, "Range:"),
        "1D Pixel mode must keep [30d | 90d | 6M | 1Y] even during Compare Δ Diff"
    );
    assert!(
        output_contains_text(&diff_pixel.output.shapes, "Last 90 days (up to 14 passes)"),
        "1D Pixel mode must display its honest seasonal range summary during Compare Δ Diff"
    );
    assert!(
        !output_contains_text(&diff_pixel.output.shapes, "Active Compare diff"),
        "1D Pixel mode must never claim it runs an Active Compare diff"
    );
}

#[test]
fn inspector_table_projected_crs_at_278pt_inner_width_keeps_vertical_scrollbar_inside_card() {
    let vec_id = VectorLayerId::from_raw_for_test(41);
    let parcel_table = sample_large_parcel_table(vec_id, 500);
    let mut vec_summary = base_vector_summary(vec_id, "Projected Parcels");
    vec_summary.source_crs_label = Some("EPSG:32632".to_owned());
    vec_summary.is_web_mercator = false;
    vec_summary.feature_count = 500;
    let vectors = vec![vec_summary];

    let mut harness = HeadlessUiHarness::desktop();
    let vp = egui::Rect::from_min_size(egui::Pos2::ZERO, VIEWPORT_DESKTOP);
    let mut av = AnalyticsViewConfig::default();
    let mut state = InspectorState {
        open: true,
        tab: InspectorTab::Table,
        // `INSPECTOR_MIN_WIDTH_PT = 300 pt` minus 22 pt floating_card_frame = exact 278 pt inner width!
        width_pt: INSPECTOR_MIN_WIDTH_PT,
        table_vector_id: Some(vec_id),
        ..InspectorState::default()
    };

    let settled = harness.run_two_frames(|ui| {
        // Use solid scrollbars so vertical & horizontal scrollbars are unconditionally
        // painted without requiring pointer hover, proving exact scrollbar placement.
        ui.ctx()
            .all_styles_mut(|s| s.spacing.scroll = egui::style::ScrollStyle::solid());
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
    let card_rect = settled.value.1.expect("open inspector rect");
    assert!(
        (card_rect.width() - INSPECTOR_MIN_WIDTH_PT).abs() <= 1.0,
        "expected exact 300 pt outer (278 pt inner) card width, got {:.1}",
        card_rect.width()
    );

    // Every visible clipped rect painted for the Inspector must stay within the card bounds,
    // AND the vertical scrollbar of `ScrollArea::both()` must be painted INSIDE the card's
    // right strip (not pushed out to +360 pt and clipped by an outer horizontal ScrollArea!).
    let mut found_vertical_scrollbar_inside_card = false;
    let mut found_horizontal_scrollbar_inside_card = false;
    fn inspect_shape(
        shape: &egui::epaint::Shape,
        clip_rect: egui::Rect,
        card_rect: egui::Rect,
        found_vscroll: &mut bool,
        found_hscroll: &mut bool,
    ) {
        match shape {
            egui::epaint::Shape::Vec(children) => {
                for ch in children {
                    inspect_shape(ch, clip_rect, card_rect, found_vscroll, found_hscroll);
                }
            }
            egui::epaint::Shape::Rect(rs) => {
                let r = rs.rect;
                let clipped = r.intersect(clip_rect);
                if clipped.is_positive() {
                    assert!(
                        clipped.right() <= card_rect.right() + 0.5,
                        "painted rect {clipped:?} escaped card right edge {:.1}",
                        card_rect.right()
                    );
                    // Vertical scrollbar track/handle: narrow tall rect positioned near the
                    // inner right edge of the 278 pt card.
                    if r.width() >= 2.0
                        && r.width() <= 14.0
                        && r.height() >= 10.0
                        && r.left() >= card_rect.right() - 28.0
                        && r.right() <= card_rect.right() + 0.5
                    {
                        *found_vscroll = true;
                    }
                    // Horizontal scrollbar track/handle: short wide rect along the bottom edge
                    // of the 278 pt card (since projected table_w=360 > 278).
                    if r.height() >= 2.0
                        && r.height() <= 14.0
                        && r.width() >= 40.0
                        && r.bottom() >= card_rect.bottom() - 28.0
                        && r.right() <= card_rect.right() + 0.5
                    {
                        *found_hscroll = true;
                    }
                }
            }
            _ => {}
        }
    }
    for cs in &settled.output.shapes {
        inspect_shape(
            &cs.shape,
            cs.clip_rect,
            card_rect,
            &mut found_vertical_scrollbar_inside_card,
            &mut found_horizontal_scrollbar_inside_card,
        );
    }
    assert!(
        found_vertical_scrollbar_inside_card,
        "vertical scrollbar must remain visibly painted inside the 278 pt inner card bounds ({card_rect:?})"
    );
    assert!(
        found_horizontal_scrollbar_inside_card,
        "horizontal scrollbar must remain visibly painted inside the 278 pt inner card bounds ({card_rect:?})"
    );
}

#[test]
fn inspector_zonal_hides_redundant_chart_for_single_epoch_single_polygon_and_keeps_for_multi_polygon()
 {
    let single_res = AnalyticsResult::Zonal(sample_zonal_with_slope_and_dnbr());
    let mut multi_zonal = sample_zonal_with_slope_and_dnbr();
    let mut poly2 = make_aoi_poly(1, 1, "S-2", 120_000.0);
    poly2.name = "Valley Stand 2".to_owned();
    multi_zonal.polygons.push(poly2);
    let mut row2 = multi_zonal.rows[0].clone();
    row2.polygon_index = 1;
    row2.polygon_id = "S-2".to_owned();
    row2.polygon_name = "Valley Stand 2".to_owned();
    multi_zonal.rows.push(row2);
    let multi_res = AnalyticsResult::Zonal(multi_zonal);

    let mut harness = HeadlessUiHarness::desktop();
    let vp = egui::Rect::from_min_size(egui::Pos2::ZERO, VIEWPORT_DESKTOP);
    let mut av = AnalyticsViewConfig::default();
    let mut state = InspectorState {
        open: true,
        tab: InspectorTab::Analytics,
        ..InspectorState::default()
    };

    let has_chart_frame = |shapes: &[egui::epaint::ClippedShape]| -> bool {
        output_contains_text(shapes, "0.360") && output_contains_text(shapes, "0.940")
    };

    let single_frame = harness.run_two_frames(|ui| {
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
                result: Some(&single_res),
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
    assert!(
        !has_chart_frame(&single_frame.output.shapes),
        "single-epoch single-polygon zonal result must hide the redundant 156 pt single-lane box chart"
    );

    let multi_frame = harness.run_two_frames(|ui| {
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
                result: Some(&multi_res),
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
    assert!(
        has_chart_frame(&multi_frame.output.shapes),
        "multi-polygon single-date zonal result must keep the 156 pt comparison box chart"
    );
}

#[test]
fn inspector_zonal_table_renders_std_column_unclipped_at_348pt_and_scrolls_at_300pt() {
    use crate::ui::shell::RIGHT_INSPECTOR_DEFAULT_WIDTH_PT;
    use crate::ui::theme::apply_veldmap_theme;

    fn collect_exact_text_clips(
        shapes: &[egui::epaint::ClippedShape],
        needle: &str,
    ) -> Vec<(egui::Rect, egui::Rect)> {
        fn walk(
            shape: &egui::epaint::Shape,
            clip_rect: egui::Rect,
            needle: &str,
            out: &mut Vec<(egui::Rect, egui::Rect)>,
        ) {
            match shape {
                egui::epaint::Shape::Text(ts) => {
                    if ts.galley.text().trim() == needle {
                        let rect = ts.galley.rect.translate(ts.pos.to_vec2());
                        out.push((rect, clip_rect));
                    }
                }
                egui::epaint::Shape::Vec(children) => {
                    for ch in children {
                        walk(ch, clip_rect, needle, out);
                    }
                }
                _ => {}
            }
        }
        let mut out = Vec::new();
        for cs in shapes {
            walk(&cs.shape, cs.clip_rect, needle, &mut out);
        }
        out.sort_by(|a, b| a.0.top().total_cmp(&b.0.top()));
        out
    }

    let s2_id = LayerId::from_raw_for_test(51);
    let vec_id = VectorLayerId::from_raw_for_test(52);
    let mut poly = make_aoi_poly(0, 0, "B-1", 4_612_000.0);
    poly.name = "Boundary #1".to_owned();
    let zonal = AnalyticsResult::Zonal(ZonalSeriesResult {
        layer_id: s2_id,
        layer_name: "Sentinel-2 L2A".to_owned(),
        aoi_name: "Drawn Boundaries".to_owned(),
        formula_or_band: "NDVI".to_owned(),
        unit: None,
        crs: "EPSG:32637".to_owned(),
        qa_mask_bits: Some(1 << 9),
        weighting: WeightMode::Unweighted,
        polygons: vec![poly],
        epochs: vec![ZonalEpochInfo {
            epoch_index: 0,
            date_label: "2026-11-26".to_owned(),
            timestamp_utc: "2026-11-26T08:00:00Z".to_owned(),
        }],
        rows: vec![PolygonEpochRow {
            polygon_index: 0,
            polygon_id: "B-1".to_owned(),
            polygon_name: "Boundary #1".to_owned(),
            epoch_index: 0,
            date_label: "2026-11-26".to_owned(),
            timestamp_utc: "2026-11-26T08:00:00Z".to_owned(),
            scene_id: Some("S2B_37TFM_20261126".to_owned()),
            status: EpochRowStatus::Ok,
            stats: PolygonZonalStats {
                valid_px: 1000,
                qa_masked_px: 0,
                nodata_px: 0,
                area_m2: 4_612_000.0,
                mean: Some(0.542),
                min: Some(-0.123),
                max: Some(0.842),
                std_dev: Some(0.211),
                ..PolygonZonalStats::default()
            },
            error: None,
        }],
        secondary_metrics: Vec::new(),
    });

    let mut harness = HeadlessUiHarness::desktop();
    let vp = egui::Rect::from_min_size(egui::Pos2::ZERO, VIEWPORT_DESKTOP);
    let mut av = AnalyticsViewConfig::default();
    let mut state = InspectorState {
        open: true,
        tab: InspectorTab::Analytics,
        width_pt: RIGHT_INSPECTOR_DEFAULT_WIDTH_PT,
        ..InspectorState::default()
    };

    // 1. At default 348 pt Inspector width under live VeldMap theme (7 pt global button_padding),
    //    BOTH the 3×2 KPI card AND the Zonal summary table below must render `Std` (`0.211`),
    //    `Min` (`-0.123`), `Max` (`0.842`), and `"Std"` header completely unclipped!
    let settled = harness.run_two_frames(|ui| {
        apply_veldmap_theme(ui.ctx());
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
                result: Some(&zonal),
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
    let card_rect = settled.value.1.expect("open 348 pt inspector rect");
    assert!(
        (card_rect.width() - RIGHT_INSPECTOR_DEFAULT_WIDTH_PT).abs() <= 1.0,
        "expected exact 348 pt Inspector card width, got {:.1}",
        card_rect.width()
    );

    for needle in ["Std", "0.211", "-0.123", "0.842"] {
        let hits = collect_exact_text_clips(&settled.output.shapes, needle);
        assert!(
            hits.len() >= 2,
            "expected '{needle}' in both KPI card and Zonal summary table, found {} hits",
            hits.len()
        );
        for (text_rect, clip_rect) in &hits {
            assert!(
                text_rect.left() >= clip_rect.left() - 0.5
                    && text_rect.right() <= clip_rect.right() + 0.5,
                "'{needle}' ({text_rect:?}) was horizontally clipped by {clip_rect:?} at 348 pt Inspector width"
            );
            assert!(
                text_rect.right() <= card_rect.right() + 0.5,
                "'{needle}' ({text_rect:?}) escaped 348 pt card right edge {:.1}",
                card_rect.right()
            );
        }
    }

    // 2. At narrow 300 pt Inspector width with extra columns (Slope ° + Severity),
    //    ScrollArea::both() activates horizontal scrolling cleanly inside card bounds
    //    without any painted rect escaping the card edge (and KPI card still shows `0.080`).
    let wide_zonal = AnalyticsResult::Zonal(sample_zonal_with_slope_and_dnbr());
    state.width_pt = INSPECTOR_MIN_WIDTH_PT;
    let narrow = harness.run_two_frames(|ui| {
        apply_veldmap_theme(ui.ctx());
        ui.ctx()
            .all_styles_mut(|s| s.spacing.scroll = egui::style::ScrollStyle::solid());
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
                result: Some(&wide_zonal),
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
    let narrow_card = narrow.value.1.expect("open 300 pt inspector rect");
    assert!((narrow_card.width() - INSPECTOR_MIN_WIDTH_PT).abs() <= 1.0);
    assert!(
        !collect_exact_text_clips(&narrow.output.shapes, "0.080").is_empty(),
        "KPI card must display Std '0.080' unclipped even at 300 pt Inspector width"
    );
    let mut found_hscroll = false;
    fn check_narrow_shapes(
        shape: &egui::epaint::Shape,
        clip_rect: egui::Rect,
        card_rect: egui::Rect,
        found_hscroll: &mut bool,
    ) {
        match shape {
            egui::epaint::Shape::Vec(children) => {
                for ch in children {
                    check_narrow_shapes(ch, clip_rect, card_rect, found_hscroll);
                }
            }
            egui::epaint::Shape::Rect(rs) => {
                let clipped = rs.rect.intersect(clip_rect);
                if clipped.is_positive() {
                    assert!(
                        clipped.right() <= card_rect.right() + 0.5,
                        "300 pt Inspector rect {clipped:?} escaped card right edge {:.1}",
                        card_rect.right()
                    );
                    if rs.rect.height() >= 1.0
                        && rs.rect.height() <= 14.0
                        && rs.rect.width() >= 40.0
                        && rs.rect.left() >= card_rect.left()
                        && rs.rect.right() <= card_rect.right() + 0.5
                    {
                        *found_hscroll = true;
                    }
                }
            }
            _ => {}
        }
    }
    for cs in &narrow.output.shapes {
        check_narrow_shapes(&cs.shape, cs.clip_rect, narrow_card, &mut found_hscroll);
    }
    assert!(
        found_hscroll,
        "300 pt Inspector wide Zonal table must expose a horizontal scrollbar inside card bounds ({narrow_card:?})"
    );

    // Horizontally scrolling the 300 pt wide Zonal table brings `Std` (`0.080`) cleanly
    // into the visible clip rect with zero clipping!
    let table_anchor = collect_exact_text_clips(&narrow.output.shapes, "Ridge Stand 1")
        .into_iter()
        .next()
        .expect("Ridge Stand 1 row visible in 300 pt wide table")
        .0
        .center();
    let wheel_events = vec![
        egui::Event::PointerMoved(table_anchor),
        egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(-240.0, 0.0),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Trackpad,
            modifiers: egui::Modifiers::NONE,
        },
    ];
    let mut scrolled = harness.run_frame(wheel_events, |ui| {
        apply_veldmap_theme(ui.ctx());
        ui.ctx()
            .all_styles_mut(|s| s.spacing.scroll = egui::style::ScrollStyle::solid());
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
                result: Some(&wide_zonal),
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
    for _ in 0..8 {
        scrolled = harness.run_frame(Vec::new(), |ui| {
            apply_veldmap_theme(ui.ctx());
            ui.ctx()
                .all_styles_mut(|s| s.spacing.scroll = egui::style::ScrollStyle::solid());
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
                    result: Some(&wide_zonal),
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
    }
    let std_after_scroll = collect_exact_text_clips(&scrolled.output.shapes, "0.080");
    assert!(
        std_after_scroll.len() >= 2,
        "scrolling 300 pt wide Zonal table right must reveal table Std cell '0.080', found {} hits",
        std_after_scroll.len()
    );
    for (text_rect, clip_rect) in &std_after_scroll {
        assert!(
            text_rect.left() >= clip_rect.left() - 0.5
                && text_rect.right() <= clip_rect.right() + 0.5,
            "scrolled Std cell '0.080' ({text_rect:?}) must render unclipped inside {clip_rect:?}"
        );
    }
}
