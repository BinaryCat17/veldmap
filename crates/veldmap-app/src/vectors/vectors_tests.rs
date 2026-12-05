//! Unit tests for `crate::vectors` (`VectorLayerStack`, `.gpkg` / `.shp`
//! loading, `FeatureTable`/`rstar` hit-testing & planar/geodesic areas,
//! `< 1 ms` `style_rev`-only restyling, and screen-space label projection &
//! de-collision).

use super::*;
use crate::colormap::ColormapId;
use veldmap_core::geo::{
    AttributeType, AttributeValue, ColumnSchema, CrsSpec, FeatureTableBuilder, GeoJsonFeature,
    GeoJsonFeatureCollection, GeoJsonGeometry, GeoPoint, Polygon, Ring,
};
use veldmap_storage::{GpkgWriteOptions, test_support::TestTempDir, write_gpkg};

fn sample_loaded(name: &str) -> LoadedVectorData {
    let fc = GeoJsonFeatureCollection {
        features: vec![GeoJsonFeature::new(
            Some(name.to_owned()),
            GeoJsonGeometry::Point(GeoPoint::new(47.2, 39.7)),
        )],
    };
    let table = FeatureTable::from_geojson(&fc);
    loader::finalize_loaded_table(
        PathBuf::from(format!("/tmp/{name}.geojson")),
        VectorFormatKind::GeoJson,
        table,
    )
    .expect("sample loaded")
}

fn make_rect_poly(lat0: f64, lon0: f64, dlat: f64, dlon: f64) -> Polygon {
    Polygon {
        exterior: Ring {
            points: vec![
                GeoPoint::new(lat0, lon0),
                GeoPoint::new(lat0, lon0 + dlon),
                GeoPoint::new(lat0 + dlat, lon0 + dlon),
                GeoPoint::new(lat0 + dlat, lon0),
            ],
        },
        holes: Vec::new(),
    }
}

/// Write a minimal valid WGS84 1-point ESRI Shapefile (`.shp` + `.prj`) so
/// `load_vector_file` exercises the real `.shp` reader path without external
/// fixture files.
fn write_minimal_point_shapefile(path: &Path, lon: f64, lat: f64) {
    let mut shp = Vec::with_capacity(128);
    // File header (100 bytes)
    shp.extend_from_slice(&9994_i32.to_be_bytes());
    shp.extend_from_slice(&[0u8; 20]);
    // File length in 16-bit words: 50 header words + 4 record-header words + 10 point words = 64
    shp.extend_from_slice(&64_i32.to_be_bytes());
    shp.extend_from_slice(&1000_i32.to_le_bytes());
    shp.extend_from_slice(&1_i32.to_le_bytes()); // ShapeType::Point
    shp.extend_from_slice(&lon.to_le_bytes());
    shp.extend_from_slice(&lat.to_le_bytes());
    shp.extend_from_slice(&lon.to_le_bytes());
    shp.extend_from_slice(&lat.to_le_bytes());
    shp.extend_from_slice(&[0u8; 32]); // Z/M bounds
    // Record 1 header (8 bytes): record number 1, content length = 10 16-bit words
    shp.extend_from_slice(&1_i32.to_be_bytes());
    shp.extend_from_slice(&10_i32.to_be_bytes());
    // Record 1 body (20 bytes): shape type 1 (Point) + X + Y
    shp.extend_from_slice(&1_i32.to_le_bytes());
    shp.extend_from_slice(&lon.to_le_bytes());
    shp.extend_from_slice(&lat.to_le_bytes());
    std::fs::write(path, &shp).expect("write .shp");
}

#[test]
fn is_vector_path_matches_supported_extensions_case_insensitively() {
    assert!(is_vector_path(Path::new("parcels.geojson")));
    assert!(is_vector_path(Path::new("PARCELS.GEOJSON")));
    assert!(is_vector_path(Path::new("features.json")));
    assert!(is_vector_path(Path::new("cadastre.gpkg")));
    assert!(is_vector_path(Path::new("cadastre.GPKG")));
    assert!(is_vector_path(Path::new("fields.shp")));
    assert!(is_vector_path(Path::new("FIELDS.SHP")));
    assert!(!is_vector_path(Path::new("ortho.tif")));
    assert!(!is_vector_path(Path::new("no_extension")));
}

#[test]
fn vector_layer_stack_handles_ordering_visibility_opacity_palette_and_remove() {
    let mut stack = VectorLayerStack::default();
    assert_eq!(stack.len(), 0);

    // Push enough layers to verify painter's order AND palette wrap-around.
    let mut ids = Vec::new();
    for idx in 0..=VECTOR_PALETTE.len() {
        let (id, bounds) = stack.push_loaded(
            sample_loaded(&format!("layer_{idx}")),
            true,
            1.0,
            false,
            VectorStyle::default(),
        );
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
    assert!(matches!(
        persisted[1],
        VectorPersistEntry::File { opacity, .. } if (opacity - 1.0).abs() <= f32::EPSILON
    ));

    // Remove returns true once, false for missing IDs, preserving order of remaining layers.
    assert!(stack.remove(first_id));
    assert!(!stack.remove(first_id));
    assert_eq!(stack.len(), VECTOR_PALETTE.len());
    assert_eq!(stack.summaries()[0].id, second_id);
}

#[test]
fn combined_polygon_geometry_unions_multi_feature_geojson_and_skips_in_memory_persist() {
    let p1 = make_rect_poly(47.0, 39.0, 0.1, 0.1);
    let p2 = make_rect_poly(47.2, 39.2, 0.1, 0.1);
    let p3 = make_rect_poly(47.4, 39.4, 0.1, 0.1);
    let p4 = make_rect_poly(47.6, 39.6, 0.1, 0.1);
    let fc = GeoJsonFeatureCollection {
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
    };
    let table = FeatureTable::from_geojson(&fc);
    let loaded = loader::finalize_loaded_table(
        PathBuf::from("/tmp/parcels.geojson"),
        VectorFormatKind::GeoJson,
        table,
    )
    .expect("finalize");
    let mut stack = VectorLayerStack::default();
    let (id, _) = stack.push_loaded(loaded, true, 1.0, false, VectorStyle::default());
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
    // monotonic naming across deletions, and persists inline as an InlineDraft!
    let name1 = stack.alloc_drawn_aoi_name();
    let (drawn1, _) = stack.push_in_memory_polygon(name1.clone(), GeoJsonGeometry::Polygon(p1));
    assert_eq!(name1, "Drawn AOI #1");
    assert!(stack.is_persisted(drawn1));
    assert_eq!(stack.polygon_aoi_options().len(), 2);
    assert_eq!(stack.polygon_aoi_options()[0].polygon_count, 3);
    assert_eq!(stack.polygon_aoi_options()[1].polygon_count, 1);
    assert_eq!(
        stack.combined_polygon_geometry(drawn1).map(|(_, c)| c),
        Some(1)
    );
    let saved_entries: Vec<_> = stack.saved_entries_iter().collect();
    assert_eq!(saved_entries.len(), 2);
    assert!(matches!(
        &saved_entries[1],
        VectorPersistEntry::InlineDraft { name, geojson, .. }
            if *name == "Drawn AOI #1" && geojson.contains("\"Polygon\"")
    ));

    assert!(stack.remove(drawn1));
    let name2 = stack.alloc_drawn_aoi_name();
    assert_eq!(name2, "Drawn AOI #2");
}

#[test]
fn inspect_at_respects_visibility_opacity_top_to_bottom_order_and_bounds() {
    let mut stack = VectorLayerStack::default();
    let (bottom_id, _) = stack.push_loaded(
        sample_loaded("bottom"),
        true,
        1.0,
        false,
        VectorStyle::default(),
    );
    let (top_id, _) = stack.push_loaded(
        sample_loaded("top"),
        true,
        1.0,
        false,
        VectorStyle::default(),
    );

    // Clicking on (47.2, 39.7) returns top-to-bottom order.
    let hits = stack.inspect_at(GeoPoint::new(47.2, 39.7), 100.0);
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0].layer_name, "top.geojson");
    assert_eq!(hits[1].layer_name, "bottom.geojson");

    // Clicking far away is rejected cleanly by bounds + rstar pre-filter.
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

#[test]
fn loads_projected_gpkg_and_shp_with_rstar_hit_test_and_planar_geodesic_areas() {
    let tmp = TestTempDir::new("vectors-gpkg-shp");
    let gpkg_path = tmp.path().join("cadastre.gpkg");
    let shp_path = tmp.path().join("markers.shp");

    let utm37 = CrsSpec::from_epsg(32637).expect("EPSG:32637");
    let mut builder = FeatureTableBuilder::new(
        utm37,
        vec![
            ColumnSchema::new("parcel_id", AttributeType::Text),
            ColumnSchema::new("yield_t_ha", AttributeType::Float),
        ],
    )
    .expect("builder")
    .with_layer_name("parcels");
    builder
        .push_row(
            Some("P-101".into()),
            Some("North Field".into()),
            Some(GeoJsonGeometry::Polygon(make_rect_poly(
                47.2, 39.7, 0.02, 0.02,
            ))),
            vec![
                AttributeValue::Text("P-101".into()),
                AttributeValue::Float(6.4),
            ],
        )
        .expect("push row");
    let src_table = builder.finish();
    write_gpkg(&gpkg_path, &src_table, &GpkgWriteOptions::default()).expect("write gpkg");
    write_minimal_point_shapefile(&shp_path, 39.71, 47.21);

    let gpkg_data = load_vector_file(&gpkg_path, Some("parcels")).expect("load .gpkg");
    assert_eq!(gpkg_data.format, VectorFormatKind::GeoPackage);
    assert_eq!(gpkg_data.feature_count, 1);
    assert_eq!(gpkg_data.polygon_count, 1);

    let missing_err = load_vector_file(&gpkg_path, Some("nonexistent_table"))
        .err()
        .expect("explicit missing gpkg layer_name must error");
    assert!(
        missing_err.contains("nonexistent_table"),
        "expected missing layer_name in error, got {missing_err}"
    );

    let shp_data = load_vector_file(&shp_path, None).expect("load .shp");
    assert_eq!(shp_data.format, VectorFormatKind::Shapefile);
    assert_eq!(shp_data.feature_count, 1);
    assert_eq!(shp_data.mesh.point_count(), 1);

    let mut stack = VectorLayerStack::default();
    let (_gpkg_id, _) = stack.push_loaded(gpkg_data, true, 1.0, false, VectorStyle::default());
    let (_shp_id, _) = stack.push_loaded(shp_data, true, 1.0, false, VectorStyle::default());

    let summaries = stack.summaries();
    assert_eq!(summaries[0].format, VectorFormatKind::GeoPackage);
    assert_eq!(summaries[0].source_crs_label.as_deref(), Some("EPSG:32637"));
    assert_eq!(summaries[1].format, VectorFormatKind::Shapefile);

    // Hit-test inside the projected parcel & on the shapefile marker via rstar.
    let hits = stack.inspect_at(GeoPoint::new(47.21, 39.71), 50.0);
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0].layer_name, "markers.shp");
    assert_eq!(hits[1].layer_name, "cadastre.gpkg");
    assert_eq!(hits[1].source_crs_label.as_deref(), Some("EPSG:32637"));
    let geo_m2 = hits[1].geodesic_area_m2.expect("geodesic area");
    let planar = hits[1].planar_area.expect("planar area");
    assert!(geo_m2 > 1.0e6);
    assert!(
        ((planar.area_m2 - geo_m2) / geo_m2).abs() < 0.01,
        "UTM 37N planar ({}) and WGS84 geodesic ({}) areas should closely match",
        planar.area_m2,
        geo_m2
    );
    assert!(
        hits[1]
            .properties
            .iter()
            .any(|(k, v)| k == "parcel_id" && v == "P-101")
    );
}

#[test]
fn style_edits_bump_only_style_rev_and_evaluate_categorized_and_graduated_colors() {
    let mut builder = FeatureTableBuilder::new(
        CrsSpec::wgs84(),
        vec![
            ColumnSchema::new("zone", AttributeType::Text),
            ColumnSchema::new("ndvi", AttributeType::Float),
        ],
    )
    .expect("builder");
    builder
        .push_row(
            Some("f0".into()),
            None,
            Some(GeoJsonGeometry::Polygon(make_rect_poly(
                47.0, 39.0, 0.1, 0.1,
            ))),
            vec![
                AttributeValue::Text("Wheat".into()),
                AttributeValue::Float(0.2),
            ],
        )
        .expect("row 0");
    builder
        .push_row(
            Some("f1".into()),
            None,
            Some(GeoJsonGeometry::Polygon(make_rect_poly(
                47.0, 39.1, 0.1, 0.1,
            ))),
            vec![
                AttributeValue::Text("Corn".into()),
                AttributeValue::Float(0.8),
            ],
        )
        .expect("row 1");
    let table = builder.finish();
    let loaded = loader::finalize_loaded_table(
        PathBuf::from("/tmp/fields.gpkg"),
        VectorFormatKind::GeoPackage,
        table,
    )
    .expect("finalize");

    let mut stack = VectorLayerStack::default();
    let (id, _) = stack.push_loaded(loaded, true, 1.0, false, VectorStyle::default());
    let draw0 = stack.draw_layers();
    assert_eq!(draw0[0].geometry_rev, 1);
    assert_eq!(draw0[0].style_rev, 1);
    assert!(draw0[0].feature_fill_colors.is_none());

    // Switch to Categorized rule styling: bumps style_rev ONLY (geometry_rev stays 1).
    let cat_style = VectorStyle {
        fill_mode: VectorFillMode::Categorized {
            column: "zone".to_owned(),
            rules: vec![VectorCategoryRule {
                value: "Wheat".to_owned(),
                rgb: [220, 180, 40],
            }],
            fallback_rgb: [100, 100, 100],
            auto_assign: true,
        },
        fill_alpha: 0.6,
        ..VectorStyle::default()
    };
    assert!(stack.set_style(id, cat_style));
    let draw1 = stack.draw_layers();
    assert_eq!(draw1[0].geometry_rev, 1);
    assert_eq!(draw1[0].style_rev, 2);
    assert_eq!(draw1[0].fill_color, [1.0, 1.0, 1.0, 1.0]);
    let colors1 = draw1[0]
        .feature_fill_colors
        .as_ref()
        .expect("categorized colors");
    assert_eq!(colors1.len(), 2);
    assert_eq!(&colors1[0][..3], &[220, 180, 40]);
    assert_ne!(&colors1[1][..3], &[220, 180, 40]);
    assert!((i16::from(colors1[0][3]) - 153).abs() <= 1);

    // Switch to Graduated RdYlGn choropleth: bumps style_rev to 3, geometry_rev stays 1.
    let grad_style = VectorStyle {
        fill_mode: VectorFillMode::Graduated {
            column: "ndvi".to_owned(),
            colormap: ColormapId::RdYlGn,
            invert_colormap: false,
            min_override: Some(0.0),
            max_override: Some(1.0),
            nodata_rgb: [128, 128, 128],
        },
        fill_alpha: 1.0,
        ..VectorStyle::default()
    };
    assert!(stack.set_style(id, grad_style.clone()));
    let draw2 = stack.draw_layers();
    assert_eq!(draw2[0].geometry_rev, 1);
    assert_eq!(draw2[0].style_rev, 3);
    let colors2 = draw2[0]
        .feature_fill_colors
        .as_ref()
        .expect("graduated colors");
    // Low NDVI (0.2) is reddish (R > G); high NDVI (0.8) is greenish (G > R).
    assert!(colors2[0][0] > colors2[0][1]);
    assert!(colors2[1][1] > colors2[1][0]);

    // Stroke-width or label-only edits must NOT bump style_rev (no slot-1 GPU upload).
    let mut stroke_and_label = grad_style.clone();
    stroke_and_label.stroke_width_px = 3.5;
    stroke_and_label.label.column = Some("zone".to_owned());
    assert!(stack.set_style(id, stroke_and_label));
    let draw2b = stack.draw_layers();
    assert_eq!(draw2b[0].geometry_rev, 1);
    assert_eq!(draw2b[0].style_rev, 3);
    assert_eq!(draw2b[0].stroke_width_px, 3.5);

    // One-sided min_override above data max (0.8) must clamp all rows to the low
    // end of RdYlGn (reddish), never invert the ramp via a negative span.
    let min_above_data = VectorStyle {
        fill_mode: VectorFillMode::Graduated {
            column: "ndvi".to_owned(),
            colormap: ColormapId::RdYlGn,
            invert_colormap: false,
            min_override: Some(1.5),
            max_override: None,
            nodata_rgb: [128, 128, 128],
        },
        fill_alpha: 1.0,
        ..VectorStyle::default()
    };
    assert!(stack.set_style(id, min_above_data));
    let draw2c = stack.draw_layers();
    assert_eq!(draw2c[0].style_rev, 4);
    let colors2c = draw2c[0]
        .feature_fill_colors
        .as_ref()
        .expect("min_above_data colors");
    assert_eq!(colors2c[0], colors2c[1]);
    assert!(
        colors2c[0][0] > colors2c[0][1],
        "values below min_override must map to bottom (red) of RdYlGn, got {:?}",
        colors2c[0]
    );

    // One-sided max_override below data min (0.2) must clamp all rows to the high
    // end of RdYlGn (greenish).
    let max_below_data = VectorStyle {
        fill_mode: VectorFillMode::Graduated {
            column: "ndvi".to_owned(),
            colormap: ColormapId::RdYlGn,
            invert_colormap: false,
            min_override: None,
            max_override: Some(-0.5),
            nodata_rgb: [128, 128, 128],
        },
        fill_alpha: 1.0,
        ..VectorStyle::default()
    };
    assert!(stack.set_style(id, max_below_data));
    let draw2d = stack.draw_layers();
    assert_eq!(draw2d[0].style_rev, 5);
    let colors2d = draw2d[0]
        .feature_fill_colors
        .as_ref()
        .expect("max_below_data colors");
    assert_eq!(colors2d[0], colors2d[1]);
    assert!(
        colors2d[0][1] > colors2d[0][0],
        "values above max_override must map to top (green) of RdYlGn, got {:?}",
        colors2d[0]
    );

    // Outline-only zeroes fill alpha even when per-feature fill colors exist.
    assert!(stack.set_outline_only(id, true));
    let draw3 = stack.draw_layers();
    assert_eq!(draw3[0].fill_color[3], 0.0);
}

#[test]
fn projected_labels_clip_behind_horizon_and_decollide_overlapping_boxes() {
    let mut builder = FeatureTableBuilder::new(
        CrsSpec::wgs84(),
        vec![ColumnSchema::new("label", AttributeType::Text)],
    )
    .expect("builder");
    // Row 0: large parcel centered at (47.0, 39.0) — highest priority.
    builder
        .push_row(
            Some("big".into()),
            None,
            Some(GeoJsonGeometry::Polygon(make_rect_poly(
                46.8, 38.8, 0.4, 0.4,
            ))),
            vec![AttributeValue::Text("BIG PARCEL".into())],
        )
        .expect("row 0");
    // Row 1: tiny parcel right at the same center (47.0, 39.0) — collides with BIG PARCEL.
    builder
        .push_row(
            Some("tiny".into()),
            None,
            Some(GeoJsonGeometry::Polygon(make_rect_poly(
                46.99, 38.99, 0.02, 0.02,
            ))),
            vec![AttributeValue::Text("TINY PARCEL".into())],
        )
        .expect("row 1");
    // Row 2: well-separated parcel at (47.8, 40.2) — must survive de-collision.
    builder
        .push_row(
            Some("east".into()),
            None,
            Some(GeoJsonGeometry::Polygon(make_rect_poly(
                47.7, 40.1, 0.2, 0.2,
            ))),
            vec![AttributeValue::Text("EAST FIELD".into())],
        )
        .expect("row 2");
    // Row 3: antipodal parcel behind the Earth horizon — must be clipped.
    builder
        .push_row(
            Some("antipode".into()),
            None,
            Some(GeoJsonGeometry::Polygon(make_rect_poly(
                -47.0, -141.0, 0.4, 0.4,
            ))),
            vec![AttributeValue::Text("FAR SIDE".into())],
        )
        .expect("row 3");

    let table = builder.finish();
    let loaded = loader::finalize_loaded_table(
        PathBuf::from("/tmp/labels.gpkg"),
        VectorFormatKind::GeoPackage,
        table,
    )
    .expect("finalize");

    let mut stack = VectorLayerStack::default();
    let style = VectorStyle {
        label: VectorLabelStyle {
            column: Some("label".to_owned()),
            font_size_pt: 12.0,
            max_camera_height_m: Some(500_000.0),
        },
        ..VectorStyle::default()
    };
    stack.push_loaded(loaded, true, 1.0, false, style);

    let cam = Camera::at(47.3, 39.5, 300_000.0);
    let labels = stack.project_labels(&cam, [0.0, 0.0, 1000.0, 800.0], 1000.0 / 800.0);
    let texts: Vec<&str> = labels.iter().map(|l| l.text.as_str()).collect();
    assert!(
        texts.contains(&"BIG PARCEL"),
        "higher-priority parcel label must survive: {texts:?}"
    );
    assert!(
        !texts.contains(&"TINY PARCEL"),
        "overlapping lower-priority parcel label must be de-collided: {texts:?}"
    );
    assert!(
        texts.contains(&"EAST FIELD"),
        "non-overlapping parcel label must survive: {texts:?}"
    );
    assert!(
        !texts.contains(&"FAR SIDE"),
        "behind-horizon parcel label must be clipped: {texts:?}"
    );

    // Camera above max_camera_height_m hides labels cleanly.
    let high_cam = Camera::at(47.3, 39.5, 800_000.0);
    assert!(
        stack
            .project_labels(&high_cam, [0.0, 0.0, 1000.0, 800.0], 1000.0 / 800.0)
            .is_empty()
    );
}

#[test]
fn antimeridian_polyline_label_anchor_unwinds_longitude() {
    let mut builder = FeatureTableBuilder::new(
        CrsSpec::wgs84(),
        vec![ColumnSchema::new("route", AttributeType::Text)],
    )
    .expect("builder");
    builder
        .push_row(
            Some("r0".into()),
            None,
            Some(GeoJsonGeometry::LineString(vec![
                GeoPoint::new(10.0, 179.0),
                GeoPoint::new(10.0, -179.0),
            ])),
            vec![AttributeValue::Text("DATELINE".into())],
        )
        .expect("row 0");
    let loaded = loader::finalize_loaded_table(
        PathBuf::from("/tmp/dateline.geojson"),
        VectorFormatKind::GeoJson,
        builder.finish(),
    )
    .expect("finalize");
    let mut stack = VectorLayerStack::default();
    let style = VectorStyle {
        label: VectorLabelStyle {
            column: Some("route".to_owned()),
            ..VectorLabelStyle::default()
        },
        ..VectorStyle::default()
    };
    stack.push_loaded(loaded, true, 1.0, false, style);

    let dateline_cam = Camera::at(10.0, 180.0, 400_000.0);
    let visible = stack.project_labels(&dateline_cam, [0.0, 0.0, 1000.0, 800.0], 1000.0 / 800.0);
    assert_eq!(visible.len(), 1);
    assert_eq!(visible[0].text, "DATELINE");

    let prime_meridian_cam = Camera::at(10.0, 0.0, 400_000.0);
    assert!(
        stack
            .project_labels(
                &prime_meridian_cam,
                [0.0, 0.0, 1000.0, 800.0],
                1000.0 / 800.0
            )
            .is_empty(),
        "antimeridian polyline midpoint must not project to prime meridian"
    );
}

fn make_test_polygon_table(
    crs: CrsSpec,
    rows: &[(&str, &str, &str, f64, f64, f64, f64)],
) -> FeatureTable {
    let mut builder =
        FeatureTableBuilder::new(crs, vec![ColumnSchema::new("zoning", AttributeType::Text)])
            .expect("test polygon builder");
    for &(fid, fname, zoning, lat0, lon0, dlat, dlon) in rows {
        builder
            .push_row(
                Some(fid.to_owned()),
                Some(fname.to_owned()),
                Some(GeoJsonGeometry::Polygon(make_rect_poly(
                    lat0, lon0, dlat, dlon,
                ))),
                vec![AttributeValue::Text(zoning.to_owned())],
            )
            .expect("push test polygon");
    }
    builder.finish()
}

#[test]
fn unified_click_feature_ref_selection_highlight_and_layer_persistence() {
    let shutdown = CancelToken::new();
    let mut mgr = VectorManager::new(Arc::new(|| {}), shutdown.clone());
    let table = make_test_polygon_table(
        CrsSpec::wgs84(),
        &[
            (
                "F-101",
                "Field 101",
                "Arable",
                42.032,
                -93.635,
                0.008,
                0.014,
            ),
            (
                "F-102",
                "Field 102",
                "Arable",
                42.042,
                -93.635,
                0.008,
                0.014,
            ),
        ],
    );
    let path = PathBuf::from("/tmp/fields_test.geojson");
    let (layer_id, bounds) =
        mgr.add_test_table(path.clone(), table, true, 0.9, true, VectorStyle::default());
    assert!(bounds.is_some());
    assert!(mgr.is_persisted(layer_id));

    // Persisted entries include the file path.
    let saved: Vec<_> = mgr.saved_entries_iter().collect();
    assert_eq!(saved.len(), 1);
    assert!(matches!(
        saved[0],
        VectorPersistEntry::File { path: p, .. } if p == path.as_path()
    ));

    // Clicking inside Field F-101 (42.032..42.040, -93.635..-93.621) yields a
    // hit carrying FeatureRef { layer_id, row_index: 0 }.
    let hits = mgr.inspect_at(GeoPoint::new(42.036, -93.628), 50.0);
    assert_eq!(hits.len(), 1);
    assert_eq!(
        hits[0].feature_ref,
        FeatureRef {
            layer_id,
            row_index: 0,
        }
    );
    assert_eq!(hits[0].feature_id, "F-101");

    // Selecting that FeatureRef produces a DrawVectorId::SelectedFeature highlight.
    assert!(mgr.select_feature(Some(hits[0].feature_ref)));
    assert_eq!(mgr.selected_feature(), Some(hits[0].feature_ref));
    let hl = mgr
        .selected_feature_draw_layer()
        .expect("selected highlight draw layer");
    assert_eq!(hl.id, DrawVectorId::SelectedFeature);

    // Hiding the vector layer automatically clears selected_feature & highlight.
    assert!(mgr.edit(layer_id, VectorEdit::SetVisible(false)));
    assert_eq!(mgr.selected_feature(), None);
    assert!(mgr.selected_feature_draw_layer().is_none());

    shutdown.cancel();
    mgr.begin_shutdown();
    mgr.finish_shutdown();
}

#[test]
fn analytics_color_override_honors_outline_only_and_restores_persisted_style() {
    let shutdown = CancelToken::new();
    let mut mgr = VectorManager::new(Arc::new(|| {}), shutdown.clone());
    let table = make_test_polygon_table(
        CrsSpec::wgs84(),
        &[
            (
                "F-101",
                "Field 101",
                "Arable",
                42.032,
                -93.635,
                0.008,
                0.014,
            ),
            (
                "F-102",
                "Field 102",
                "Arable",
                42.042,
                -93.635,
                0.008,
                0.014,
            ),
            (
                "F-103",
                "Field 103",
                "Pasture",
                42.052,
                -93.635,
                0.008,
                0.014,
            ),
        ],
    );
    let row_count = table.len();
    let (layer_id, _) = mgr.add_test_table(
        PathBuf::from("/tmp/fields_a.geojson"),
        table,
        true,
        0.9,
        true,
        VectorStyle::default(),
    );

    // Baseline: outline_only == true suppresses polygon fill (alpha == 0.0).
    let draw0 = mgr.draw_layers();
    assert_eq!(draw0[0].geometry_rev, 1);
    assert_eq!(draw0[0].style_rev, 1);
    assert_eq!(draw0[0].fill_color[3], 0.0);
    assert!(draw0[0].feature_fill_colors.is_none());

    // Applying an ephemeral analytics choropleth override renders fills even
    // when outline_only == true, bumping style_rev only (geometry_rev stays 1)
    // and leaving persisted VectorStyle untouched.
    let override_colors = Arc::new(vec![[40, 200, 90, 140]; row_count]);
    assert!(mgr.set_analytics_color_override(layer_id, Some(Arc::clone(&override_colors))));
    let draw1 = mgr.draw_layers();
    assert_eq!(draw1[0].geometry_rev, 1);
    assert_eq!(draw1[0].style_rev, 2);
    assert_eq!(draw1[0].fill_color, [1.0, 1.0, 1.0, 1.0]);
    assert_eq!(
        draw1[0].feature_fill_colors.as_deref().map(Vec::as_slice),
        Some(override_colors.as_slice())
    );
    let saved_after: Vec<_> = mgr.saved_entries_iter().collect();
    assert!(matches!(
        saved_after[0],
        VectorPersistEntry::File {
            outline_only: true,
            style,
            ..
        } if style.is_default()
    ));

    // Re-applying identical colors is a no-op (preserving style_rev == 2).
    assert!(!mgr.set_analytics_color_override(
        layer_id,
        Some(Arc::new(vec![[40, 200, 90, 140]; row_count]))
    ));
    assert_eq!(mgr.draw_layers()[0].style_rev, 2);

    // Applying a choropleth on a sibling layer clears the previous layer's
    // override in the same pass without mutating geometry_rev.
    let cad_table = make_test_polygon_table(
        CrsSpec::from_epsg(32632).expect("epsg 32632"),
        &[
            ("P-01", "Parcel 1", "Residential", 47.37, 8.54, 0.005, 0.005),
            ("P-02", "Parcel 2", "Alpine", 47.38, 8.54, 0.005, 0.005),
        ],
    );
    let cad_rows = cad_table.len();
    let (other_id, _) = mgr.add_test_table(
        PathBuf::from("/tmp/parcels_b.geojson"),
        cad_table,
        true,
        0.9,
        true,
        VectorStyle::default(),
    );
    assert!(mgr.set_analytics_color_override(
        other_id,
        Some(Arc::new(vec![[220, 80, 60, 150]; cad_rows]))
    ));
    let draw_pair = mgr.draw_layers();
    assert!(draw_pair[0].feature_fill_colors.is_none());
    assert_eq!(draw_pair[0].fill_color[3], 0.0);
    assert!(draw_pair[1].feature_fill_colors.is_some());

    // Clearing overrides restores outline_only == true cleanly across all layers.
    assert!(mgr.clear_all_analytics_color_overrides());
    let draw2 = mgr.draw_layers();
    assert_eq!(draw2[0].geometry_rev, 1);
    assert_eq!(draw2[0].style_rev, 3);
    assert_eq!(draw2[0].fill_color[3], 0.0);
    assert!(draw2[0].feature_fill_colors.is_none());
    assert_eq!(draw2[1].fill_color[3], 0.0);
    assert!(draw2[1].feature_fill_colors.is_none());

    shutdown.cancel();
    mgr.begin_shutdown();
    mgr.finish_shutdown();
}

#[test]
fn vector_layer_summary_projects_datum_warning_web_mercator_and_parcel_table() {
    let shutdown = CancelToken::new();
    let mut mgr = VectorManager::new(Arc::new(|| {}), shutdown.clone());

    // 1. Projected UTM parcel table (EPSG:32632): planar & geodesic side-by-side.
    let cad_table = make_test_polygon_table(
        CrsSpec::from_epsg(32632).expect("epsg 32632"),
        &[
            (
                "P-01",
                "Parcel 1",
                "Residential",
                47.370,
                8.540,
                0.004,
                0.004,
            ),
            (
                "P-02",
                "Parcel 2",
                "Commercial",
                47.375,
                8.540,
                0.004,
                0.004,
            ),
            ("P-03", "Parcel 3", "Alpine", 47.380, 8.540, 0.004, 0.004),
            ("P-04", "Parcel 4", "Forest", 47.385, 8.540, 0.004, 0.004),
            ("P-05", "Parcel 5", "Civic", 47.390, 8.540, 0.004, 0.004),
        ],
    );
    let (cad_id, _) = mgr.add_test_table(
        PathBuf::from("/tmp/parcels_utm32.geojson"),
        cad_table,
        true,
        0.85,
        false,
        VectorStyle::default(),
    );
    let view = mgr.parcel_table_view(cad_id).expect("parcel table view");
    assert_eq!(view.source_crs_label.as_deref(), Some("EPSG:32632"));
    assert_eq!(view.total_feature_count, 5);
    assert!(view.has_any_planar_area());
    let rows = view.take_rows(10);
    assert_eq!(rows.len(), 5);
    assert!(rows.iter().all(|r| r.geodesic_area_m2.is_some()));
    assert!(rows.iter().all(|r| r.planar_area_m2.is_some()));
    assert!(
        view.filter_row_indices("residential", Some("zoning"))
            .contains(&0)
    );
    assert!(
        !view
            .filter_row_indices("alpine", Some("zoning"))
            .contains(&0)
    );
    assert!(
        view.filter_row_indices("no_such_zoning", Some("zoning"))
            .is_empty()
    );

    // 2. EPSG:3857 Web Mercator & NAD83 EPSG:4269 datum warning summaries.
    let merc_table = make_test_polygon_table(
        CrsSpec::from_epsg(3857).expect("epsg 3857"),
        &[("M-1", "Mercator", "Test", 46.0, 9.0, 0.01, 0.01)],
    );
    let (merc_id, _) = mgr.add_test_table(
        PathBuf::from("/tmp/merc.geojson"),
        merc_table,
        true,
        1.0,
        false,
        VectorStyle::default(),
    );

    let nad_table = make_test_polygon_table(
        CrsSpec::from_epsg(4269).expect("epsg 4269"),
        &[("N-1", "NAD83", "Test", 42.0, -93.0, 0.01, 0.01)],
    );
    let (nad_id, _) = mgr.add_test_table(
        PathBuf::from("/tmp/nad83.geojson"),
        nad_table,
        true,
        1.0,
        false,
        VectorStyle::default(),
    );

    let sums = mgr.summaries();
    let merc_sum = sums.iter().find(|s| s.id == merc_id).expect("merc summary");
    assert!(merc_sum.is_web_mercator);
    assert_eq!(merc_sum.source_crs_label.as_deref(), Some("EPSG:3857"));

    let nad_sum = sums.iter().find(|s| s.id == nad_id).expect("nad summary");
    assert!(!nad_sum.is_web_mercator);
    assert!(
        nad_sum
            .datum_warning
            .as_deref()
            .is_some_and(|w| w.contains("NAD83")),
        "expected NAD83 datum warning, got {:?}",
        nad_sum.datum_warning
    );

    shutdown.cancel();
    mgr.begin_shutdown();
    mgr.finish_shutdown();
}

#[test]
fn parcel_table_view_supports_over_5000_rows_lazily_without_truncation() {
    use veldmap_core::geo::{AttributeType, AttributeValue, ColumnSchema};

    let shutdown = CancelToken::new();
    let mut mgr = VectorManager::new(Arc::new(|| {}), shutdown.clone());
    let mut builder = FeatureTableBuilder::new(
        CrsSpec::from_epsg(4326).expect("4326"),
        vec![ColumnSchema::new("code", AttributeType::Text)],
    )
    .expect("builder");
    for i in 0..5_500usize {
        builder
            .push_row(
                Some(format!("P-{i:05}")),
                Some(format!("Parcel {i}")),
                Some(GeoJsonGeometry::Point(GeoPoint::new(
                    45.0 + (i as f64) * 1e-4,
                    10.0,
                ))),
                vec![AttributeValue::Text(if i == 5_432 {
                    "TARGET_PARCEL".to_owned()
                } else {
                    "STD".to_owned()
                })],
            )
            .expect("push row");
    }
    let (id, _) = mgr.add_test_table(
        PathBuf::from("/tmp/large_parcels.geojson"),
        builder.finish(),
        true,
        1.0,
        false,
        VectorStyle::default(),
    );

    let view = mgr.parcel_table_view(id).expect("parcel table view");
    assert_eq!(view.total_feature_count, 5_500);
    let last = view.row(5_499).expect("row past former 5,000 cap");
    assert_eq!(last.feature_id, "P-05499");
    assert_eq!(
        view.filter_row_indices("target_parcel", Some("code")),
        vec![5_432]
    );
    assert_eq!(view.take_rows(16).len(), 16);

    shutdown.cancel();
    mgr.begin_shutdown();
    mgr.finish_shutdown();
}

#[test]
fn unpersisted_vector_predicates_treat_inline_drafts_and_oversized_aois_consistently() {
    let shutdown = CancelToken::new();
    let mut mgr = VectorManager::new(Arc::new(|| {}), shutdown.clone());

    // 1. Small in-memory DrawnAoi (<= 256 features, <= 256 KiB): auto-persisted inline!
    let poly = GeoJsonGeometry::Polygon(make_rect_poly(47.0, 8.0, 0.1, 0.1));
    let (small_id, _, _) = mgr.add_drawn_polygon(poly);
    assert!(mgr.can_persist_inline(small_id));
    assert!(
        !mgr.has_unpersisted_vector_edits(),
        "small inline DrawnAoi must NOT trigger unpersisted warnings before or after reload"
    );
    assert!(mgr.unpersisted_vector_names().is_empty());
    assert_eq!(mgr.first_unpersisted_vector_id(), None);

    // 2. Oversized DrawnAoi (> 256 features): cannot persist inline -> MUST trigger
    //    unpersisted predicates, names, and Ctrl+S Save-As routing!
    let big_id = mgr.create_editable_layer(None, CrsSpec::wgs84());
    let mut big_builder = FeatureTableBuilder::new(CrsSpec::wgs84(), Vec::new()).expect("builder");
    for i in 0..260usize {
        big_builder
            .push_row(
                Some(format!("pt_{i}")),
                Some(format!("Pt {i}")),
                Some(GeoJsonGeometry::Point(GeoPoint::new(
                    47.0 + (i as f64) * 1e-4,
                    8.0,
                ))),
                Vec::new(),
            )
            .expect("push pt");
    }
    assert!(mgr.replace_layer_table(big_id, big_builder.finish(), true));
    assert!(!mgr.can_persist_inline(big_id));
    assert!(mgr.has_unsaved_drawn_aoi());
    assert!(mgr.has_unpersisted_vector_edits());
    assert_eq!(mgr.first_unpersisted_vector_id(), Some(big_id));
    assert_eq!(mgr.unpersisted_vector_names().len(), 1);

    // 3. Clean file-backed layer does not add to unpersisted list; dirtying it does.
    let file_table = make_test_polygon_table(
        CrsSpec::wgs84(),
        &[("F-1", "Field 1", "Arable", 42.0, -93.6, 0.01, 0.01)],
    );
    let (file_id, _) = mgr.add_test_table(
        PathBuf::from("/tmp/parcels.geojson"),
        file_table.clone(),
        true,
        1.0,
        false,
        VectorStyle::default(),
    );
    assert!(!mgr.has_dirty_file_backed_layers());
    assert_eq!(mgr.unpersisted_vector_names().len(), 1);
    assert!(mgr.replace_layer_table(file_id, file_table, true));
    assert!(mgr.has_dirty_file_backed_layers());
    assert_eq!(mgr.unpersisted_vector_names().len(), 2);

    shutdown.cancel();
    mgr.begin_shutdown();
    mgr.finish_shutdown();
}

#[test]
fn layer_wgs84_bbox_computes_antimeridian_safe_minimal_circular_longitude_bounds() {
    let mut stack = VectorLayerStack::default();
    let push_geoms = |stack: &mut VectorLayerStack, name: &str, geoms: Vec<GeoJsonGeometry>| {
        let mut builder = FeatureTableBuilder::new(CrsSpec::wgs84(), Vec::new()).expect("builder");
        for (i, g) in geoms.into_iter().enumerate() {
            builder
                .push_row(Some(format!("f{i}")), None, Some(g), Vec::new())
                .expect("push row");
        }
        let loaded = loader::finalize_loaded_table(
            PathBuf::from(format!("/tmp/{name}.geojson")),
            VectorFormatKind::GeoJson,
            builder.finish(),
        )
        .expect("finalize");
        stack
            .push_loaded(loaded, true, 1.0, false, VectorStyle::default())
            .0
    };

    // 1. Single polygon crossing the ±180° antimeridian (179° E to 179° W = 2° span).
    let cross_poly = GeoJsonGeometry::Polygon(Polygon::new(Ring {
        points: vec![
            GeoPoint::new(-18.0, 179.0),
            GeoPoint::new(-18.0, -179.0),
            GeoPoint::new(-16.0, -179.0),
            GeoPoint::new(-16.0, 179.0),
        ],
    }));
    let id_cross = push_geoms(&mut stack, "fiji_cross", vec![cross_poly]);
    assert_eq!(
        stack.layer_wgs84_bbox(id_cross),
        Some([179.0, -18.0, -179.0, -16.0])
    );

    // 2. RFC 7946 split antimeridian MultiPolygon ([179.2..180] and [-180..-179.2]).
    let split_mp = GeoJsonGeometry::MultiPolygon(vec![
        Polygon::new(Ring {
            points: vec![
                GeoPoint::new(10.0, 179.2),
                GeoPoint::new(10.0, 180.0),
                GeoPoint::new(11.0, 180.0),
                GeoPoint::new(11.0, 179.2),
            ],
        }),
        Polygon::new(Ring {
            points: vec![
                GeoPoint::new(10.0, -180.0),
                GeoPoint::new(10.0, -179.2),
                GeoPoint::new(11.0, -179.2),
                GeoPoint::new(11.0, -180.0),
            ],
        }),
    ]);
    let id_split = push_geoms(&mut stack, "split_anti", vec![split_mp]);
    assert_eq!(
        stack.layer_wgs84_bbox(id_split),
        Some([179.2, 10.0, -179.2, 11.0])
    );

    // 3. Separate island features straddling ±180° -> compact antimeridian wrap.
    let id_islands = push_geoms(
        &mut stack,
        "islands",
        vec![
            GeoJsonGeometry::Polygon(make_rect_poly(5.0, 178.0, 0.5, 0.5)),
            GeoJsonGeometry::Polygon(make_rect_poly(5.0, -179.0, 0.5, 0.5)),
        ],
    );
    assert_eq!(
        stack.layer_wgs84_bbox(id_islands),
        Some([178.0, 5.0, -178.5, 5.5])
    );

    // 4. Wide prime-meridian polygon (-100..0..+100 = 200°) stays [-100, +100].
    let wide_poly = GeoJsonGeometry::Polygon(Polygon::new(Ring {
        points: vec![
            GeoPoint::new(0.0, -100.0),
            GeoPoint::new(0.0, 0.0),
            GeoPoint::new(0.0, 100.0),
            GeoPoint::new(10.0, 100.0),
            GeoPoint::new(10.0, 0.0),
            GeoPoint::new(10.0, -100.0),
        ],
    }));
    let id_wide = push_geoms(&mut stack, "wide_prime", vec![wide_poly]);
    assert_eq!(
        stack.layer_wgs84_bbox(id_wide),
        Some([-100.0, 0.0, 100.0, 10.0])
    );
}
