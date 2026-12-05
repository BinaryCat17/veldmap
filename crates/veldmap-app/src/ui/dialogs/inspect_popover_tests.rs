use veldmap_core::geo::GeoPoint;

use super::*;
use crate::layers::{CursorReadout, CursorReadoutValue, LayerId, SceneProvenance};
use crate::ui::test_harness::{
    HeadlessUiHarness, VIEWPORT_DESKTOP, VIEWPORT_NARROW, assert_finite_panel_rect, find_text_rect,
    output_contains_text,
};
use crate::vectors::{FeatureRef, InspectedVectorHit, VectorLayerId};

fn sample_layer_entry(
    layer_id: LayerId,
    supports_scalar_time_series: bool,
) -> ClickInspectLayerEntry {
    ClickInspectLayerEntry {
        layer_id,
        supports_scalar_time_series,
        readout: CursorReadout {
            layer_name: "Sentinel-2 L2A · NDVI".to_owned(),
            is_remote: true,
            pixel: Some((42, 84)),
            source_pixel_size_m: Some((10.0, 10.0)),
            units: None,
            has_affine_scaling: false,
            log10_db: false,
            value: CursorReadoutValue::Scalar {
                raw: 0.742,
                physical: 0.742,
            },
            provenance: Some(SceneProvenance {
                scene_id: "S2A_15TVG_20240715_0_L2A".to_owned(),
                acquisition_utc: Some("2024-07-15T17:19:01Z".to_owned()),
                date_label: "2024-07-15".to_owned(),
                mgrs_tile: Some("15TVG".to_owned()),
                cloud_cover: Some(4.0),
            }),
        },
    }
}

fn sample_vector_hit(layer_id: VectorLayerId, row_index: usize, fid: &str) -> InspectedVectorHit {
    InspectedVectorHit {
        feature_ref: FeatureRef {
            layer_id,
            row_index,
        },
        layer_name: "Field Boundaries".to_owned(),
        feature_id: fid.to_owned(),
        feature_name: Some(format!("{fid} (Corn)")),
        geometry_kind: "Polygon",
        source_crs_label: None,
        geodesic_area_m2: Some(125_400.0),
        planar_area: None,
        properties: vec![
            ("field_id".to_owned(), fid.to_owned()),
            ("crop".to_owned(), "Corn".to_owned()),
        ],
        truncated_property_count: 0,
    }
}

#[test]
fn inspect_popover_clamps_inside_safe_rect_and_emits_plot_and_view_in_table() {
    let pt = GeoPoint::new(42.036, -93.628);
    let lid = LayerId::from_raw_for_test(7);
    let layers = vec![sample_layer_entry(lid, true)];
    let vectors = vec![
        sample_vector_hit(VectorLayerId::from_raw_for_test(1), 0, "F-101"),
        sample_vector_hit(VectorLayerId::from_raw_for_test(1), 1, "F-102"),
    ];
    let selected = Some(vectors[0].feature_ref);

    for viewport in [VIEWPORT_DESKTOP, VIEWPORT_NARROW] {
        let mut harness = HeadlessUiHarness::new(viewport);
        let safe_rect = egui::Rect::from_min_max(
            egui::pos2(294.0, 54.0),
            egui::pos2(viewport.x - 58.0, viewport.y - 24.0),
        );

        let settled = harness.run_two_frames(|ui| {
            show_inspect_popover(
                ui.ctx(),
                InspectPopoverView {
                    point: pt,
                    layers: &layers,
                    vectors: &vectors,
                    selected_feature: selected,
                    safe_rect,
                    avoid_top_rect: None,
                    avoid_bottom_left_rect: None,
                    anchor_pos: Some(egui::pos2(viewport.x - 10.0, viewport.y - 10.0)),
                },
            )
        });
        assert!(settled.value.is_none());
        assert!(output_contains_text(
            &settled.output.shapes,
            "S2A_15TVG_20240715_0_L2A"
        ));
        assert!(output_contains_text(
            &settled.output.shapes,
            "2024-07-15 17:19 UTC"
        ));
        assert!(output_contains_text(&settled.output.shapes, "Highlighted"));
        let btn_rect = find_text_rect(&settled.output.shapes, "Plot 1D Time-Series →")
            .expect("Plot 1D Time-Series → button must render");
        assert_finite_panel_rect(btn_rect, viewport);
        assert!(
            btn_rect.left() >= safe_rect.left() && btn_rect.right() <= safe_rect.right(),
            "inspect card must stay clamped inside safe_rect"
        );

        let emitted = harness.click_text("Plot 1D Time-Series →", |ui| {
            show_inspect_popover(
                ui.ctx(),
                InspectPopoverView {
                    point: pt,
                    layers: &layers,
                    vectors: &vectors,
                    selected_feature: selected,
                    safe_rect,
                    avoid_top_rect: None,
                    avoid_bottom_left_rect: None,
                    anchor_pos: None,
                },
            )
        });
        assert_eq!(
            emitted,
            Some(InspectPopoverAction::PlotTimeSeries {
                layer_id: lid,
                point: pt,
            })
        );

        let emitted_table = harness.click_text("View in Table →", |ui| {
            show_inspect_popover(
                ui.ctx(),
                InspectPopoverView {
                    point: pt,
                    layers: &layers,
                    vectors: &vectors,
                    selected_feature: selected,
                    safe_rect,
                    avoid_top_rect: None,
                    avoid_bottom_left_rect: None,
                    anchor_pos: None,
                },
            )
        });
        assert_eq!(
            emitted_table,
            Some(InspectPopoverAction::ViewInTable(vectors[0].feature_ref))
        );
    }
}

#[test]
fn inspect_popover_gates_plot_time_series_on_supports_scalar_time_series() {
    let pt = GeoPoint::new(42.036, -93.628);
    let rgb_layer = sample_layer_entry(LayerId::from_raw_for_test(11), false);
    let mut harness = HeadlessUiHarness::desktop();
    let safe_rect = egui::Rect::from_min_size(egui::pos2(294.0, 54.0), egui::vec2(900.0, 700.0));
    let settled = harness.run_two_frames(|ui| {
        show_inspect_popover(
            ui.ctx(),
            InspectPopoverView {
                point: pt,
                layers: std::slice::from_ref(&rgb_layer),
                vectors: &[],
                selected_feature: None,
                safe_rect,
                avoid_top_rect: None,
                avoid_bottom_left_rect: None,
                anchor_pos: None,
            },
        )
    });
    assert!(
        !output_contains_text(&settled.output.shapes, "Plot 1D Time-Series"),
        "Plot 1D Time-Series button must be gated off when supports_scalar_time_series is false"
    );
}

#[test]
fn inspect_popover_formats_timestamps_sampling_state_and_clears_bottom_left_colorbar() {
    assert_eq!(
        format_compact_utc_timestamp("2024-07-14T17:12:34.987654321Z"),
        "2024-07-14 17:12 UTC"
    );
    assert_eq!(
        format_compact_utc_timestamp("2024-07-15T17:19:01Z"),
        "2024-07-15 17:19 UTC"
    );
    assert_eq!(format_compact_utc_timestamp("2024-07-14"), "2024-07-14");

    let pt = GeoPoint::new(42.036, -93.628);
    let mut pending_entry = sample_layer_entry(LayerId::from_raw_for_test(12), false);
    pending_entry.readout.value = CursorReadoutValue::Pending;
    pending_entry.readout.pixel = Some((5181, 5064));

    let mut harness = HeadlessUiHarness::desktop();
    let safe_rect = egui::Rect::from_min_max(egui::pos2(294.0, 54.0), egui::pos2(1222.0, 776.0));
    let colorbar_rect =
        egui::Rect::from_min_max(egui::pos2(304.0, 620.0), egui::pos2(554.0, 766.0));

    let settled = harness.run_two_frames(|ui| {
        show_inspect_popover(
            ui.ctx(),
            InspectPopoverView {
                point: pt,
                layers: std::slice::from_ref(&pending_entry),
                vectors: &[],
                selected_feature: None,
                safe_rect,
                avoid_top_rect: None,
                avoid_bottom_left_rect: Some(colorbar_rect),
                anchor_pos: Some(egui::pos2(340.0, 660.0)),
            },
        )
    });
    assert!(output_contains_text(&settled.output.shapes, "Sampling…"));
    assert!(
        !output_contains_text(&settled.output.shapes, "@ (5181,5064)"),
        "raw pixel coordinates must live in hover tooltip, not pending readout body"
    );
    let title_rect = find_text_rect(&settled.output.shapes, "Point Readout").expect("title rect");
    let sampling_rect = find_text_rect(&settled.output.shapes, "Sampling…").expect("sampling rect");
    assert!(title_rect.top() >= safe_rect.top());
    assert!(
        sampling_rect.bottom() <= colorbar_rect.top(),
        "Point Readout ({sampling_rect:?}) must lift cleanly above bottom-left Colorbar ({colorbar_rect:?})"
    );
}

#[test]
fn inspect_popover_renders_human_readable_scl_qa_mask_reason() {
    use crate::layers::{BandChannelSample, BandMathReadout};

    let pt = GeoPoint::new(42.036, -93.628);
    let mut masked_entry = sample_layer_entry(LayerId::from_raw_for_test(19), true);
    masked_entry.readout.value = CursorReadoutValue::BandMath(BandMathReadout {
        formula_label: "NDVI".to_owned(),
        is_scalar: true,
        computed: None,
        channels: vec![
            ("NIR".to_owned(), BandChannelSample::Value(0.12)),
            ("Red".to_owned(), BandChannelSample::Value(0.09)),
        ],
        qa_value: Some(3),
        qa_label: Some("Cloud Shadows".to_owned()),
        qa_masked: true,
        qa_masked_by: Some(3),
        qa_masked_label: Some("Cloud Shadows".to_owned()),
        has_unavailable: false,
    });

    let mut dilated_entry = sample_layer_entry(LayerId::from_raw_for_test(20), true);
    dilated_entry.readout.value = CursorReadoutValue::BandMath(BandMathReadout {
        formula_label: "NDVI".to_owned(),
        is_scalar: true,
        computed: Some(0.65),
        channels: vec![
            ("NIR".to_owned(), BandChannelSample::Value(0.45)),
            ("Red".to_owned(), BandChannelSample::Value(0.10)),
        ],
        qa_value: Some(4),
        qa_label: Some("Vegetation".to_owned()),
        qa_masked: true,
        qa_masked_by: Some(9),
        qa_masked_label: Some("Cloud High Prob.".to_owned()),
        has_unavailable: false,
    });

    let entries = [masked_entry, dilated_entry];
    let mut harness = HeadlessUiHarness::desktop();
    let safe_rect = egui::Rect::from_min_max(egui::pos2(294.0, 54.0), egui::pos2(1222.0, 776.0));
    let settled = harness.run_two_frames(|ui| {
        show_inspect_popover(
            ui.ctx(),
            InspectPopoverView {
                point: pt,
                layers: &entries,
                vectors: &[],
                selected_feature: None,
                safe_rect,
                avoid_top_rect: None,
                avoid_bottom_left_rect: None,
                anchor_pos: None,
            },
        )
    });
    assert!(output_contains_text(
        &settled.output.shapes,
        "QA masked: Cloud shadow (SCL 3)"
    ));
    assert!(output_contains_text(
        &settled.output.shapes,
        "QA masked: Cloud edge (center: Vegetation, QA 4)"
    ));
    assert!(
        !output_contains_text(&settled.output.shapes, "Masked (Vegetation)"),
        "dilated cloud-edge readout must not claim Masked (Vegetation)"
    );
}

#[test]
fn format_compact_utc_timestamp_handles_multibyte_utf8_without_panicking() {
    // Byte index 5 in `time_part` falls inside multi-byte UTF-8 codepoints
    // (`'é'` = 2 bytes at 4..6, `'€'` = 3 bytes at 3..6, `'—'` = 3 bytes at 3..6).
    assert_eq!(
        format_compact_utc_timestamp("2024-07-15T12:3éZ"),
        "2024-07-15T12:3éZ"
    );
    assert_eq!(
        format_compact_utc_timestamp("2024-07-15T12:€Z"),
        "2024-07-15T12:€Z"
    );
    assert_eq!(
        format_compact_utc_timestamp("2024-07-15T—:00Z"),
        "2024-07-15T—:00Z"
    );
    // Standard RFC 3339 timestamps still format compactly.
    assert_eq!(
        format_compact_utc_timestamp("2024-07-15T17:19:01.123456Z"),
        "2024-07-15 17:19 UTC"
    );
}

#[test]
fn inspect_popover_stays_strictly_below_top_compare_bar() {
    let pt = GeoPoint::new(42.036, -93.628);
    let entry = sample_layer_entry(LayerId::from_raw_for_test(21), true);
    let mut harness = HeadlessUiHarness::desktop();
    let safe_rect = egui::Rect::from_min_max(egui::pos2(294.0, 54.0), egui::pos2(1222.0, 776.0));
    let compare_bar_rect =
        egui::Rect::from_min_max(egui::pos2(440.0, 54.0), egui::pos2(1060.0, 92.0));

    // Anchor right inside the Compare Bar area: popover must constrain strictly below it.
    let settled = harness.run_two_frames(|ui| {
        show_inspect_popover(
            ui.ctx(),
            InspectPopoverView {
                point: pt,
                layers: std::slice::from_ref(&entry),
                vectors: &[],
                selected_feature: None,
                safe_rect,
                avoid_top_rect: Some(compare_bar_rect),
                avoid_bottom_left_rect: None,
                anchor_pos: Some(egui::pos2(600.0, 62.0)),
            },
        )
    });
    let title_rect = find_text_rect(&settled.output.shapes, "Point Readout").expect("title rect");
    assert!(
        title_rect.top() >= compare_bar_rect.bottom(),
        "Point Readout ({title_rect:?}) must stay strictly below Top Compare Bar ({compare_bar_rect:?})"
    );
}

#[test]
fn inspect_popover_flips_clear_of_near_right_and_bottom_edge_clicks() {
    let pt = GeoPoint::new(42.036, -93.628);
    let entry = sample_layer_entry(LayerId::from_raw_for_test(22), true);

    for viewport in [VIEWPORT_DESKTOP, VIEWPORT_NARROW] {
        let safe_rect = egui::Rect::from_min_max(
            egui::pos2(294.0, 54.0),
            egui::pos2(viewport.x - 58.0, viewport.y - 24.0),
        );

        // 1. Near right edge: must flip horizontally to the left of `p` so the
        //    spawned card never sits directly under the clicked point.
        let near_right = egui::pos2(safe_rect.right() - 36.0, safe_rect.top() + 100.0);
        let (origin_r, _, card_w, _) =
            clamp_card_origin_and_bounds(safe_rect, None, None, Some(near_right));
        assert!(
            origin_r.x + card_w <= near_right.x - 10.0,
            "viewport {viewport:?}: near-right origin ({origin_r:?}, w={card_w}) must flip left of {near_right:?}"
        );
        assert!(origin_r.x >= safe_rect.left());

        let mut harness_r = HeadlessUiHarness::new(viewport);
        let mut card_rect_r = egui::Rect::NOTHING;
        let _ = harness_r.run_two_frames(|ui| {
            let _ = show_inspect_popover(
                ui.ctx(),
                InspectPopoverView {
                    point: pt,
                    layers: std::slice::from_ref(&entry),
                    vectors: &[],
                    selected_feature: None,
                    safe_rect,
                    avoid_top_rect: None,
                    avoid_bottom_left_rect: None,
                    anchor_pos: Some(near_right),
                },
            );
            if let Some(rect) = ui
                .ctx()
                .memory(|m| m.area_rect(egui::Id::unique("inspect_point_readout_card")))
            {
                card_rect_r = rect;
            }
        });
        assert!(card_rect_r.is_positive());
        assert!(
            !card_rect_r.contains(near_right) && card_rect_r.right() < near_right.x,
            "viewport {viewport:?}: rendered card ({card_rect_r:?}) must flip clear of near-right click {near_right:?}"
        );

        // 2. Near bottom edge: must flip vertically above `p`.
        let near_bottom = egui::pos2(safe_rect.left() + 80.0, safe_rect.bottom() - 32.0);
        let (origin_b, _, _, card_h) =
            clamp_card_origin_and_bounds(safe_rect, None, None, Some(near_bottom));
        assert!(
            origin_b.y + card_h <= near_bottom.y - 10.0,
            "viewport {viewport:?}: near-bottom origin ({origin_b:?}, h={card_h}) must flip above {near_bottom:?}"
        );
        assert!(origin_b.y >= safe_rect.top());

        let mut harness_b = HeadlessUiHarness::new(viewport);
        let mut card_rect_b = egui::Rect::NOTHING;
        let _ = harness_b.run_two_frames(|ui| {
            let _ = show_inspect_popover(
                ui.ctx(),
                InspectPopoverView {
                    point: pt,
                    layers: std::slice::from_ref(&entry),
                    vectors: &[],
                    selected_feature: None,
                    safe_rect,
                    avoid_top_rect: None,
                    avoid_bottom_left_rect: None,
                    anchor_pos: Some(near_bottom),
                },
            );
            if let Some(rect) = ui
                .ctx()
                .memory(|m| m.area_rect(egui::Id::unique("inspect_point_readout_card")))
            {
                card_rect_b = rect;
            }
        });
        assert!(card_rect_b.is_positive());
        assert!(
            !card_rect_b.contains(near_bottom) && card_rect_b.bottom() < near_bottom.y,
            "viewport {viewport:?}: rendered card ({card_rect_b:?}) must flip clear of near-bottom click {near_bottom:?}"
        );

        // 3. Near bottom-right corner: flips BOTH axes clear of `p` so Click 2 of a
        //    double-click is never swallowed by Point Readout.
        let near_corner = egui::pos2(safe_rect.right() - 24.0, safe_rect.bottom() - 24.0);
        let mut harness_c = HeadlessUiHarness::new(viewport);
        let mut card_rect_c = egui::Rect::NOTHING;
        let _ = harness_c.run_two_frames(|ui| {
            let _ = show_inspect_popover(
                ui.ctx(),
                InspectPopoverView {
                    point: pt,
                    layers: std::slice::from_ref(&entry),
                    vectors: &[],
                    selected_feature: None,
                    safe_rect,
                    avoid_top_rect: None,
                    avoid_bottom_left_rect: None,
                    anchor_pos: Some(near_corner),
                },
            );
            if let Some(rect) = ui
                .ctx()
                .memory(|m| m.area_rect(egui::Id::unique("inspect_point_readout_card")))
            {
                card_rect_c = rect;
            }
        });
        assert!(card_rect_c.is_positive());
        assert!(
            !card_rect_c.contains(near_corner)
                && card_rect_c.right() < near_corner.x
                && card_rect_c.bottom() < near_corner.y,
            "viewport {viewport:?}: rendered card ({card_rect_c:?}) must flip clear of corner click {near_corner:?}"
        );
    }
}
