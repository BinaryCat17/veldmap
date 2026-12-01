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
        layer_name: "Demo Agronomy Fields".to_owned(),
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
fn inspect_popover_renders_provenance_and_emits_plot_time_series_and_select_feature() {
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

        let settled = harness.run_two_frames(|ui| {
            show_inspect_popover(
                ui.ctx(),
                InspectPopoverView {
                    point: pt,
                    layers: &layers,
                    vectors: &vectors,
                    selected_feature: selected,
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
            "2024-07-15T17:19:01Z"
        ));
        assert!(output_contains_text(&settled.output.shapes, "Highlighted"));
        let btn_rect = find_text_rect(&settled.output.shapes, "Plot 1D Time-Series")
            .expect("Plot 1D Time-Series button must render");
        assert_finite_panel_rect(btn_rect, viewport);

        // Synthetic 2-pass click on "Plot 1D Time-Series" emits PlotTimeSeries with exact LayerId + point.
        let emitted = harness.click_text("Plot 1D Time-Series", |ui| {
            show_inspect_popover(
                ui.ctx(),
                InspectPopoverView {
                    point: pt,
                    layers: &layers,
                    vectors: &vectors,
                    selected_feature: selected,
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

        // Synthetic 2-pass click on the second hit's "Highlight" button emits SelectFeature(F-102).
        let emitted_sel = harness.click_text("Highlight", |ui| {
            show_inspect_popover(
                ui.ctx(),
                InspectPopoverView {
                    point: pt,
                    layers: &layers,
                    vectors: &vectors,
                    selected_feature: selected,
                },
            )
        });
        assert_eq!(
            emitted_sel,
            Some(InspectPopoverAction::SelectFeature(vectors[1].feature_ref))
        );
    }
}

#[test]
fn inspect_popover_gates_plot_time_series_on_supports_scalar_time_series() {
    let pt = GeoPoint::new(42.036, -93.628);
    let rgb_layer = sample_layer_entry(LayerId::from_raw_for_test(11), false);
    let mut harness = HeadlessUiHarness::desktop();
    let settled = harness.run_two_frames(|ui| {
        show_inspect_popover(
            ui.ctx(),
            InspectPopoverView {
                point: pt,
                layers: std::slice::from_ref(&rgb_layer),
                vectors: &[],
                selected_feature: None,
            },
        )
    });
    assert!(
        !output_contains_text(&settled.output.shapes, "Plot 1D Time-Series"),
        "Plot 1D Time-Series button must be gated off when supports_scalar_time_series is false"
    );
}
