use super::*;
use crate::geo::{
    CrsSpec, GeoJsonFeature, GeoJsonFeatureCollection, GeoJsonGeometry, GeoPoint,
    PlanarAreaWarning, Polygon, Ring,
};

#[test]
fn feature_table_bridges_geojson_properties_with_type_promotion_and_round_trip() {
    let f0 = GeoJsonFeature::new(
        Some("North Field".to_owned()),
        GeoJsonGeometry::Polygon(Polygon::new(Ring {
            points: vec![
                GeoPoint::new(47.0, 39.0),
                GeoPoint::new(47.0, 39.1),
                GeoPoint::new(47.1, 39.1),
                GeoPoint::new(47.1, 39.0),
            ],
        })),
    )
    .with_id("F-01")
    .with_string_prop("crop", "Winter Wheat")
    .with_attribute("count", &AttributeValue::Int(10))
    .with_attribute("yield_t", &AttributeValue::Int(4))
    .with_attribute("irrigated", &AttributeValue::Bool(true));

    let f1 = GeoJsonFeature::new(
        Some("South Field".to_owned()),
        GeoJsonGeometry::Polygon(Polygon::new(Ring {
            points: vec![
                GeoPoint::new(46.8, 39.0),
                GeoPoint::new(46.8, 39.1),
                GeoPoint::new(46.9, 39.1),
                GeoPoint::new(46.9, 39.0),
            ],
        })),
    )
    .with_id("F-02")
    .with_string_prop("crop", "Sunflower")
    .with_attribute("count", &AttributeValue::Int(20))
    .with_attribute("yield_t", &AttributeValue::Float(5.5))
    .with_attribute("irrigated", &AttributeValue::Bool(false));

    assert_eq!(f0.properties_as_attributes().len(), 4);

    let collection = GeoJsonFeatureCollection {
        features: vec![f0, f1],
    };
    let table = FeatureTable::from_geojson(&collection);
    assert_eq!(table.len(), 2);
    assert_eq!(table.feature_id(0), Some("F-01"));
    assert_eq!(table.feature_id(1), Some("F-02"));

    // `yield_t` had Int in row 0 and Float in row 1 -> promoted to Float column.
    let yield_col = table.column("yield_t").expect("yield_t column");
    assert_eq!(yield_col.data_type(), AttributeType::Float);
    assert_eq!(yield_col.numeric_min_max(), Some((4.0, 5.5)));
    assert_eq!(
        table.attribute(0, "yield_t"),
        Some(AttributeValue::Float(4.0))
    );
    assert_eq!(
        table.attribute(1, "yield_t"),
        Some(AttributeValue::Float(5.5))
    );

    // `count` remained Int column.
    assert_eq!(
        table.column("count").expect("count").data_type(),
        AttributeType::Int
    );
    assert_eq!(
        table.column("irrigated").expect("irrigated").data_type(),
        AttributeType::Bool
    );

    // Round-trip back to GeoJSON preserves geometries, IDs, names, and attributes.
    let back = table.to_geojson();
    assert_eq!(back.features.len(), 2);
    assert_eq!(back.features[0].id.as_deref(), Some("F-01"));
    assert_eq!(back.features[0].name.as_deref(), Some("North Field"));
    assert_eq!(back.features[1].geometry, collection.features[1].geometry);
}

#[test]
fn rstar_3d_unit_sphere_index_handles_antimeridian_equator_holes_and_lines() {
    let mut builder = FeatureTableBuilder::new(
        CrsSpec::wgs84(),
        vec![ColumnSchema::new("zone", AttributeType::Text)],
    )
    .expect("builder");

    // Row 0: Antimeridian-crossing polygon spanning 178°E to -178°W, -5°S to +5°N
    // (contains the cardinal point (0°, 180°) = (-1, 0, 0) in its interior!).
    let antimeridian_poly = GeoJsonGeometry::Polygon(Polygon::new(Ring {
        points: vec![
            GeoPoint::new(-5.0, 178.0),
            GeoPoint::new(-5.0, -178.0),
            GeoPoint::new(5.0, -178.0),
            GeoPoint::new(5.0, 178.0),
        ],
    }));
    builder
        .push_row(
            Some("PAC-1".to_owned()),
            Some("Fiji Dateline".to_owned()),
            Some(antimeridian_poly),
            vec![AttributeValue::Text("dateline".to_owned())],
        )
        .expect("push row 0");

    // Row 1: Large polygon spanning [-10°, 10°] × [-10°, 10°] containing (0°, 0°) = (+1, 0, 0)
    // with an interior hole [-2°, 2°] × [-2°, 2°].
    let equator_poly = GeoJsonGeometry::Polygon(Polygon {
        exterior: Ring {
            points: vec![
                GeoPoint::new(-10.0, -10.0),
                GeoPoint::new(-10.0, 10.0),
                GeoPoint::new(10.0, 10.0),
                GeoPoint::new(10.0, -10.0),
            ],
        },
        holes: vec![Ring {
            points: vec![
                GeoPoint::new(-2.0, -2.0),
                GeoPoint::new(2.0, -2.0),
                GeoPoint::new(2.0, 2.0),
                GeoPoint::new(-2.0, 2.0),
            ],
        }],
    });
    builder
        .push_row(
            Some("EQ-1".to_owned()),
            Some("Null Island Ring".to_owned()),
            Some(equator_poly),
            vec![AttributeValue::Text("equator".to_owned())],
        )
        .expect("push row 1");

    // Row 2: Antimeridian-crossing polyline from (20°, 179°) to (20°, -179°).
    let antimeridian_line = GeoJsonGeometry::LineString(vec![
        GeoPoint::new(20.0, 179.0),
        GeoPoint::new(20.0, -179.0),
    ]);
    builder
        .push_row(
            Some("LINE-1".to_owned()),
            Some("Dateline Cable".to_owned()),
            Some(antimeridian_line),
            vec![AttributeValue::Text("cable".to_owned())],
        )
        .expect("push row 2");

    // Row 3: Null geometry row (attributes preserved, not indexed).
    builder
        .push_row(
            Some("NULL-1".to_owned()),
            None,
            None,
            vec![AttributeValue::Text("orphan".to_owned())],
        )
        .expect("push row 3");

    let table = builder.finish();
    assert_eq!(table.len(), 4);
    assert_eq!(table.spatial_index().len(), 3);

    // Hit-test right on the antimeridian at (0°, 180°) and (1°, -179°).
    assert_eq!(table.hit_test(GeoPoint::new(0.0, 180.0), 10.0), vec![0]);
    assert_eq!(table.hit_test(GeoPoint::new(1.0, -179.0), 10.0), vec![0]);
    assert_eq!(table.hit_test(GeoPoint::new(1.0, 179.0), 10.0), vec![0]);

    // Hit-test inside equator polygon outside hole hits row 1; inside hole misses!
    assert_eq!(table.hit_test(GeoPoint::new(5.0, 0.0), 10.0), vec![1]);
    assert!(table.hit_test(GeoPoint::new(0.0, 0.0), 10.0).is_empty());

    // Hit-test midpoint of antimeridian polyline at (20.006°, 180°) within 2 km tolerance.
    assert_eq!(
        table.hit_test(GeoPoint::new(20.005, 180.0), 2000.0),
        vec![2]
    );

    // Antimeridian bbox query (min_lon=177 > max_lon=-177) finds both row 0 and row 2.
    let bbox_hits = table.query_bbox_wgs84(-10.0, 177.0, 25.0, -177.0);
    assert!(bbox_hits.contains(&0));
    assert!(bbox_hits.contains(&2));
    assert!(!bbox_hits.contains(&1));
}

#[test]
fn feature_table_search_filter_and_planar_geodesic_area_helpers() {
    let wm = CrsSpec::from_epsg(3857).expect("EPSG:3857");
    let mut builder = FeatureTableBuilder::new(
        wm,
        vec![
            ColumnSchema::new("parcel_id", AttributeType::Text),
            ColumnSchema::new("area_ha", AttributeType::Float),
            ColumnSchema::new("owner", AttributeType::Text),
        ],
    )
    .expect("builder")
    .with_layer_name("parcels");

    let mk_poly = |lat: f64, lon: f64| {
        Some(GeoJsonGeometry::Polygon(Polygon::new(Ring {
            points: vec![
                GeoPoint::new(lat, lon),
                GeoPoint::new(lat, lon + 0.05),
                GeoPoint::new(lat + 0.05, lon + 0.05),
                GeoPoint::new(lat + 0.05, lon),
            ],
        })))
    };

    builder
        .push_row(
            Some("61:44:001".to_owned()),
            Some("Wheat Block A".to_owned()),
            mk_poly(47.0, 39.0),
            vec![
                AttributeValue::Text("61:44:001".to_owned()),
                AttributeValue::Float(42.5),
                AttributeValue::Text("Agro North".to_owned()),
            ],
        )
        .expect("row 0");
    builder
        .push_row(
            Some("61:44:002".to_owned()),
            Some("Corn Block B".to_owned()),
            mk_poly(47.1, 39.1),
            vec![
                AttributeValue::Text("61:44:002".to_owned()),
                AttributeValue::Float(120.0),
                AttributeValue::Null,
            ],
        )
        .expect("row 1");

    let table = builder.finish();
    assert_eq!(table.layer_name(), Some("parcels"));

    // Search by exact ID, name prefix, and attribute substring.
    assert_eq!(table.search_text("61:44:002", 5), vec![1]);
    assert_eq!(table.search_text("wheat", 5), vec![0]);
    assert_eq!(table.search_text("agro", 5), vec![0]);
    assert_eq!(table.search_text("61:44:", 5), vec![0, 1]);

    // Filter with Range, IsNull, ContainsIgnoreCase, And/Or.
    let big = table.filter(&AttributeFilter::Range {
        column: "area_ha".to_owned(),
        min: Some(100.0),
        max: None,
    });
    assert_eq!(big, vec![1]);

    let missing_owner = table.filter(&AttributeFilter::IsNull {
        column: "owner".to_owned(),
    });
    assert_eq!(missing_owner, vec![1]);

    let combined = table.filter(&AttributeFilter::And(vec![
        AttributeFilter::ContainsIgnoreCase {
            column: "owner".to_owned(),
            needle: "NORTH".to_owned(),
        },
        AttributeFilter::Equals {
            column: "area_ha".to_owned(),
            value: AttributeValue::Float(42.5),
        },
    ]));
    assert_eq!(combined, vec![0]);

    // Feature area helpers expose both Karney geodesic and planar (with 3857 warning).
    let geo_a = table.feature_geodesic_area_m2(0).expect("geodesic");
    let planar_a = table.feature_planar_area_m2(0).expect("planar");
    assert_eq!(
        planar_a.warning,
        Some(PlanarAreaWarning::WebMercatorDistortion)
    );
    assert!(planar_a.area_m2 > geo_a * 1.8);
}

#[test]
fn spatial_index_and_table_regression_edge_cases() {
    // 1. Diagonal unwound polygon edge where cos(lat)*sin(lon) peaks off-midpoint,
    //    plus a near-equator point within 1000 m ECEF distance (testing M(0) = a*(1-e²)).
    let mut builder = FeatureTableBuilder::new(
        CrsSpec::wgs84(),
        vec![ColumnSchema::new("big_id", AttributeType::Int)],
    )
    .expect("builder");

    let diagonal_tri = GeoJsonGeometry::Polygon(Polygon::new(Ring {
        points: vec![
            GeoPoint::new(0.0, 10.0),
            GeoPoint::new(60.0, 80.0),
            GeoPoint::new(60.0, 10.0),
        ],
    }));
    builder
        .push_row(
            Some("TRI".to_owned()),
            None,
            Some(diagonal_tri),
            vec![AttributeValue::Int(1_000_000_000_000_001)],
        )
        .expect("row 0");
    builder
        .push_row(
            Some("EQ_PT".to_owned()),
            None,
            Some(GeoJsonGeometry::Point(GeoPoint::new(0.009_043, 0.0))),
            vec![AttributeValue::Int(1_000_000_000_000_002)],
        )
        .expect("row 1");
    let table = builder.finish();

    // (37°, 51°) is strictly inside the diagonal triangle with unit_y > midpoint unit_y.
    assert_eq!(table.hit_test(GeoPoint::new(37.0, 51.0), 0.0), vec![0]);

    // Near-equator point ~999.92 m from (0°, 0°) must not be pruned by semi-minor radius.
    assert_eq!(table.hit_test(GeoPoint::new(0.0, 0.0), 1000.0), vec![1]);

    // Huge or inverted longitude ranges must terminate in O(1) and cover the full globe.
    assert_eq!(table.query_bbox_wgs84(-90.0, -1e9, 90.0, 1e9), vec![0, 1]);
    assert_eq!(table.query_bbox_wgs84(-90.0, 1e9, 90.0, -1e9), vec![0, 1]);

    // 2. Large i64 IDs must compare strictly, never via fuzzy f64 tolerance.
    let exact_id = table.filter(&AttributeFilter::Equals {
        column: "big_id".to_owned(),
        value: AttributeValue::Int(1_000_000_000_000_001),
    });
    assert_eq!(exact_id, vec![0]);

    // 3. `2^63` as f64 exceeds i64::MAX and must coerce to Null rather than saturating.
    let mut int_col = AttributeColumn::with_capacity(AttributeType::Int, 2);
    int_col.push(AttributeValue::Float(9_223_372_036_854_775_808.0));
    int_col.push(AttributeValue::Float(i64::MIN as f64));
    assert_eq!(int_col.get(0), AttributeValue::Null);
    assert_eq!(int_col.get(1), AttributeValue::Int(i64::MIN));
}

#[test]
fn feature_table_mutation_helpers_keep_columns_ids_and_rstar_in_sync() {
    let utm = CrsSpec::from_epsg(32632).expect("EPSG:32632");
    let mut table = FeatureTable::new_with_schema(
        utm.clone(),
        Some("fields".to_owned()),
        vec![
            ColumnSchema::new("name", AttributeType::Text),
            ColumnSchema::new("score", AttributeType::Int),
        ],
    )
    .expect("new_with_schema");
    assert_eq!(table.layer_name(), Some("fields"));
    assert!(table.is_empty());

    let p0 = GeoJsonGeometry::Polygon(Polygon::new(Ring {
        points: vec![
            GeoPoint::new(48.0, 11.0),
            GeoPoint::new(48.0, 11.1),
            GeoPoint::new(48.1, 11.1),
            GeoPoint::new(48.1, 11.0),
        ],
    }));
    let r0 = table
        .push_feature(
            Some("F1".to_owned()),
            Some("North Plot".to_owned()),
            Some(p0),
            &[(
                "name".to_owned(),
                AttributeValue::Text("North Plot".to_owned()),
            )],
        )
        .expect("push r0");
    assert_eq!(r0, 0);
    assert_eq!(table.feature_id(0), Some("F1"));
    assert_eq!(table.attribute(0, "score"), Some(AttributeValue::Null));
    assert_eq!(table.hit_test(GeoPoint::new(48.05, 11.05), 0.0), vec![0]);

    // Collision-free duplicate ID allocation.
    let r1 = table
        .push_feature(
            Some("F1".to_owned()),
            None,
            Some(GeoJsonGeometry::Point(GeoPoint::new(48.5, 11.5))),
            &[],
        )
        .expect("push r1");
    assert_eq!(r1, 1);
    assert_eq!(table.feature_id(1), Some("F1_2"));

    // Mutate geometry and verify rstar reflects the moved location.
    table
        .set_geometry(1, Some(GeoJsonGeometry::Point(GeoPoint::new(49.0, 12.0))))
        .expect("set_geometry");
    assert!(table.hit_test(GeoPoint::new(48.5, 11.5), 100.0).is_empty());
    assert_eq!(table.hit_test(GeoPoint::new(49.0, 12.0), 100.0), vec![1]);

    // Attribute updates and schema extension.
    table
        .set_attribute(0, "score", AttributeValue::Text("42".to_owned()))
        .expect("coerce text to int");
    assert_eq!(table.attribute(0, "score"), Some(AttributeValue::Int(42)));
    table
        .add_column(ColumnSchema::new("irrigated", AttributeType::Bool))
        .expect("add_column");
    assert_eq!(table.attribute(0, "irrigated"), Some(AttributeValue::Null));
    table
        .set_attribute(0, "irrigated", AttributeValue::Bool(true))
        .expect("set bool");
    assert_eq!(
        table.attribute(0, "irrigated"),
        Some(AttributeValue::Bool(true))
    );
    assert!(matches!(
        table.add_column(ColumnSchema::new("SCORE", AttributeType::Float)),
        Err(FeatureTableError::DuplicateColumn(_))
    ));

    // Removing row 0 shifts row 1 -> 0 and rebuilds rstar cleanly.
    table.remove_feature(0).expect("remove row 0");
    assert_eq!(table.len(), 1);
    assert_eq!(table.feature_id(0), Some("F1_2"));
    assert_eq!(table.hit_test(GeoPoint::new(49.0, 12.0), 100.0), vec![0]);
    assert!(table.hit_test(GeoPoint::new(48.05, 11.05), 0.0).is_empty());

    // Planar polyline length works on projected UTM and returns None on WGS84.
    let line = [GeoPoint::new(48.0, 11.0), GeoPoint::new(48.01, 11.0)];
    let planar_len = crate::geo::planar_polyline_length_m(&line, &utm).expect("utm line length");
    let geo_len = crate::geo::polyline_length_m(&line);
    assert!((planar_len - geo_len).abs() < 2.0);
    assert!(crate::geo::planar_polyline_length_m(&line, &CrsSpec::wgs84()).is_none());
}
