//! Unit tests for `crate::vectors` (`VectorLayerStack`, multi-polygon STAC AOI
//! unioning, ephemeral drawn AOI naming/persistence exclusion).

use super::*;
use veldmap_core::geo::{GeoJsonFeature, GeoJsonFeatureCollection, GeoJsonGeometry, GeoPoint};

fn sample_loaded(name: &str) -> LoadedVectorData {
    let fc = Arc::new(GeoJsonFeatureCollection {
        features: vec![GeoJsonFeature::new(
            Some(name.to_owned()),
            GeoJsonGeometry::Point(GeoPoint::new(47.2, 39.7)),
        )],
    });
    let resolved_ids = veldmap_core::geo::resolve_feature_ids(&fc.features);
    LoadedVectorData {
        path: PathBuf::from(format!("/tmp/{name}.geojson")),
        feature_count: 1,
        polygon_count: 0,
        mesh: Arc::new(VectorMesh::from_collection(
            &fc,
            DEFAULT_VECTOR_MAX_CHORD_DEG,
        )),
        resolved_ids,
        collection: fc,
    }
}

#[test]
fn is_geojson_path_matches_case_insensitively() {
    assert!(is_geojson_path(Path::new("parcels.geojson")));
    assert!(is_geojson_path(Path::new("PARCELS.GEOJSON")));
    assert!(is_geojson_path(Path::new("features.json")));
    assert!(!is_geojson_path(Path::new("ortho.tif")));
    assert!(!is_geojson_path(Path::new("no_extension")));
}

#[test]
fn vector_layer_stack_handles_ordering_visibility_opacity_palette_and_remove() {
    let mut stack = VectorLayerStack::default();
    assert_eq!(stack.len(), 0);

    // Push enough layers to verify painter's order AND palette wrap-around.
    let mut ids = Vec::new();
    for idx in 0..=VECTOR_PALETTE.len() {
        let (id, bounds) =
            stack.push_loaded(sample_loaded(&format!("layer_{idx}")), true, 1.0, false);
        assert!(bounds.is_some());
        ids.push(id);
    }
    assert_eq!(stack.len(), VECTOR_PALETTE.len() + 1);

    let summaries = stack.summaries();
    assert_eq!(summaries[0].name, "layer_0.geojson");
    assert_eq!(summaries[0].color_rgb, VECTOR_PALETTE[0].2);
    assert_eq!(summaries[1].color_rgb, VECTOR_PALETTE[1].2);
    // Entry at `VECTOR_PALETTE.len()` wraps back to palette index 0.
    assert_eq!(
        summaries[VECTOR_PALETTE.len()].color_rgb,
        VECTOR_PALETTE[0].2
    );
    // Outline-only mode zeroes fill alpha (reusing fill-skip in VectorRenderer).
    assert!(stack.set_outline_only(ids[0], true));
    assert!(!stack.set_outline_only(ids[0], true));
    let draw = stack.draw_layers();
    assert_eq!(draw[0].fill_color[3], 0.0);
    assert!(draw[1].fill_color[3] > 0.1);

    // Visibility transitions are idempotent and filter `draw_layers`.
    let first_id = ids[0];
    assert!(!stack.set_visible(first_id, true));
    assert!(stack.set_visible(first_id, false));
    assert!(!stack.set_visible(first_id, false));
    assert_eq!(stack.draw_layers().len(), VECTOR_PALETTE.len());

    // Opacity clamping & NaN guard; opacity <= 0.001 is skipped from draw_layers.
    let second_id = ids[1];
    assert!(stack.set_opacity(second_id, -2.0));
    assert!(!stack.set_opacity(second_id, 0.0));
    assert_eq!(stack.draw_layers().len(), VECTOR_PALETTE.len() - 1);
    assert!(stack.set_opacity(second_id, f32::NAN));
    let persisted: Vec<_> = stack.saved_entries_iter().collect();
    assert_eq!(persisted[1].opacity, 1.0);

    // Remove returns true once, false for missing IDs, preserving order of remaining layers.
    assert!(stack.remove(first_id));
    assert!(!stack.remove(first_id));
    assert_eq!(stack.len(), VECTOR_PALETTE.len());
    assert_eq!(stack.summaries()[0].id, second_id);
}

#[test]
fn combined_polygon_geometry_unions_multi_feature_geojson_and_skips_in_memory_persist() {
    use veldmap_core::geo::{Polygon, Ring};

    let make_poly = |lat0: f64, lon0: f64| Polygon {
        exterior: Ring {
            points: vec![
                GeoPoint::new(lat0, lon0),
                GeoPoint::new(lat0, lon0 + 0.1),
                GeoPoint::new(lat0 + 0.1, lon0 + 0.1),
                GeoPoint::new(lat0 + 0.1, lon0),
            ],
        },
        holes: Vec::new(),
    };
    let p1 = make_poly(47.0, 39.0);
    let p2 = make_poly(47.2, 39.2);
    let p3 = make_poly(47.4, 39.4);
    let p4 = make_poly(47.6, 39.6);
    let fc = Arc::new(GeoJsonFeatureCollection {
        features: vec![
            GeoJsonFeature::new(
                Some("pt".into()),
                GeoJsonGeometry::Point(GeoPoint::new(0.0, 0.0)),
            ),
            GeoJsonFeature::new(Some("f1".into()), GeoJsonGeometry::Polygon(p1.clone())),
            GeoJsonFeature::new(
                Some("f2".into()),
                GeoJsonGeometry::MultiPolygon(vec![p2, p3]),
            ),
            GeoJsonFeature::new(Some("f3".into()), GeoJsonGeometry::Polygon(p4)),
        ],
    });
    let resolved_ids = veldmap_core::geo::resolve_feature_ids(&fc.features);
    let loaded = LoadedVectorData {
        path: PathBuf::from("/tmp/parcels.geojson"),
        feature_count: 4,
        polygon_count: 3,
        mesh: Arc::new(VectorMesh::from_collection(
            &fc,
            DEFAULT_VECTOR_MAX_CHORD_DEG,
        )),
        resolved_ids,
        collection: fc,
    };
    let mut stack = VectorLayerStack::default();
    let (id, _) = stack.push_loaded(loaded, true, 1.0, false);
    assert!(stack.is_persisted(id));

    let (combined, count) = stack
        .combined_polygon_geometry(id)
        .expect("combined multipolygon");
    assert_eq!(count, 4);
    match combined {
        GeoJsonGeometry::MultiPolygon(polys) => assert_eq!(polys.len(), 4),
        other => panic!("expected MultiPolygon, got {other:?}"),
    }

    // In-memory drawn polygon is visible for analytics & STAC AOI, uses
    // monotonic naming across deletions, and never persists to session.json.
    let name1 = stack.alloc_drawn_aoi_name();
    let (drawn1, _) =
        stack.push_in_memory_polygon(name1.clone(), GeoJsonGeometry::Polygon(p1.clone()));
    assert_eq!(name1, "Drawn AOI #1");
    assert!(!stack.is_persisted(drawn1));
    assert_eq!(stack.polygon_aoi_options().len(), 2);
    assert_eq!(stack.polygon_aoi_options()[0].polygon_count, 3);
    assert_eq!(stack.polygon_aoi_options()[1].polygon_count, 1);
    assert_eq!(
        stack.combined_polygon_geometry(drawn1).map(|(_, c)| c),
        Some(1)
    );
    assert_eq!(stack.saved_entries_iter().count(), 1);

    assert!(stack.remove(drawn1));
    let name2 = stack.alloc_drawn_aoi_name();
    assert_eq!(name2, "Drawn AOI #2");
}

#[test]
fn inspect_at_respects_visibility_opacity_top_to_bottom_order_and_bounds() {
    let mut stack = VectorLayerStack::default();
    let (bottom_id, _) = stack.push_loaded(sample_loaded("bottom"), true, 1.0, false);
    let (top_id, _) = stack.push_loaded(sample_loaded("top"), true, 1.0, false);

    // Clicking on (47.2, 39.7) returns top-to-bottom order.
    let hits = stack.inspect_at(GeoPoint::new(47.2, 39.7), 100.0);
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0].layer_name, "top.geojson");
    assert_eq!(hits[1].layer_name, "bottom.geojson");

    // Clicking far away is rejected cleanly by bounds pre-filter.
    assert!(
        stack
            .inspect_at(GeoPoint::new(-30.0, -60.0), 100.0)
            .is_empty()
    );

    // Hidden or fully transparent layers are skipped (consistent with draw_layers).
    assert!(stack.set_opacity(top_id, 0.0));
    let hits_after_alpha = stack.inspect_at(GeoPoint::new(47.2, 39.7), 100.0);
    assert_eq!(hits_after_alpha.len(), 1);
    assert_eq!(hits_after_alpha[0].layer_name, "bottom.geojson");

    assert!(stack.set_visible(bottom_id, false));
    assert!(
        stack
            .inspect_at(GeoPoint::new(47.2, 39.7), 100.0)
            .is_empty()
    );
}
