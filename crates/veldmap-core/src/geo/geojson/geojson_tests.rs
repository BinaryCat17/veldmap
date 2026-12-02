use super::*;
use crate::geo::geodesic::ring_signed_area_m2;
use crate::geo::geodesy::WGS84;
use crate::geo::shapes::{GeoPoint, Polygon, Ring};
use glam::Vec3;

#[test]
fn parses_feature_collection_with_holes_and_round_trips_rfc7946_winding() {
    // Exterior intentionally given CW, hole intentionally given CCW — exporter
    // must normalize exterior to CCW and hole to CW per RFC 7946.
    let raw = r#"{
        "type": "FeatureCollection",
        "features": [
            {
                "type": "Feature",
                "properties": { "name": "Donut Parcel" },
                "geometry": {
                    "type": "Polygon",
                    "coordinates": [
                        [[39.0, 47.0], [39.0, 48.0], [40.0, 48.0], [40.0, 47.0], [39.0, 47.0]],
                        [[39.3, 47.3], [39.7, 47.3], [39.7, 47.7], [39.3, 47.7], [39.3, 47.3]]
                    ]
                }
            }
        ]
    }"#;

    let fc = parse_geojson(raw).expect("valid geojson");
    assert_eq!(fc.features.len(), 1);
    assert_eq!(fc.features[0].name.as_deref(), Some("Donut Parcel"));
    let GeoJsonGeometry::Polygon(ref poly) = fc.features[0].geometry else {
        panic!("expected polygon");
    };
    assert_eq!(poly.exterior.points.len(), 5);
    assert_eq!(poly.holes.len(), 1);
    assert!(fc.bounds().is_some());

    let exported = export_geojson_feature_collection(&fc);
    let reparsed = parse_geojson(&exported).expect("reparse exported geojson");
    let GeoJsonGeometry::Polygon(ref poly2) = reparsed.features[0].geometry else {
        panic!("expected polygon");
    };
    assert_eq!(poly2.exterior.points.first(), poly2.exterior.points.last());
    assert!(ring_signed_area_m2(&poly2.exterior.points) > 0.0);
    assert_eq!(poly2.holes.len(), 1);
    assert_eq!(poly2.holes[0].points.first(), poly2.holes[0].points.last());
    assert!(ring_signed_area_m2(&poly2.holes[0].points) < 0.0);
}

#[test]
fn rejects_invalid_geojson_nesting_and_out_of_range_positions() {
    let nested_fc =
        r#"{"type":"FeatureCollection","features":[{"type":"FeatureCollection","features":[]}]}"#;
    assert!(matches!(
        parse_geojson(nested_fc),
        Err(GeoJsonError::Structure(_))
    ));

    let nested_feature = r#"{"type":"Feature","properties":{},"geometry":{"type":"Feature","properties":{},"geometry":null}}"#;
    assert!(matches!(
        parse_geojson(nested_feature),
        Err(GeoJsonError::Structure(_))
    ));

    let huge_lon = r#"{"type":"Point","coordinates":[1e200, 10.0]}"#;
    assert!(matches!(
        parse_geojson(huge_lon),
        Err(GeoJsonError::Structure(_))
    ));

    let tiny_ring = r#"{"type":"Polygon","coordinates":[[[0,0],[1,1]]]}"#;
    assert!(matches!(
        parse_geojson(tiny_ring),
        Err(GeoJsonError::Structure(_))
    ));
}

#[test]
fn tessellates_holed_concave_and_continental_polygons_with_subdivision_and_rtc_clusters() {
    let continental = Polygon::with_holes(
        Ring {
            points: vec![
                GeoPoint::new(20.0, -20.0),
                GeoPoint::new(20.0, 90.0),
                GeoPoint::new(75.0, 90.0),
                GeoPoint::new(50.0, 35.0), // concave indentation
                GeoPoint::new(75.0, -20.0),
            ],
        },
        vec![Ring {
            points: vec![
                GeoPoint::new(30.0, 10.0),
                GeoPoint::new(40.0, 10.0),
                GeoPoint::new(40.0, 25.0),
                GeoPoint::new(30.0, 25.0),
            ],
        }],
    );

    let fc = GeoJsonFeatureCollection {
        features: vec![GeoJsonFeature::new(
            Some("Continental".to_string()),
            GeoJsonGeometry::Polygon(continental),
        )],
    };

    let max_chord = 4.0;
    let mesh = VectorMesh::from_collection(&fc, max_chord);
    assert!(mesh.fill_triangle_count() > 100);
    assert!(mesh.line_segment_count() > 10);

    for cluster in &mesh.clusters {
        for tri in cluster.fill_indices.as_chunks::<3>().0 {
            let v0 = cluster.fill_vertices[tri[0] as usize];
            let v1 = cluster.fill_vertices[tri[1] as usize];
            let v2 = cluster.fill_vertices[tri[2] as usize];
            let p0 = Vec3::from_array(v0.rel_pos).as_dvec3();
            let p1 = Vec3::from_array(v1.rel_pos).as_dvec3();
            let p2 = Vec3::from_array(v2.rel_pos).as_dvec3();
            let n0 = Vec3::from_array(v0.normal).as_dvec3();
            let n1 = Vec3::from_array(v1.normal).as_dvec3();
            let n2 = Vec3::from_array(v2.normal).as_dvec3();
            assert!((n0.length() - 1.0).abs() < 1e-4);
            let face = (p1 - p0).cross(p2 - p0);
            assert!(face.dot(n0 + n1 + n2) >= 0.0, "inward triangle winding");

            let max_edge_m = p0.distance(p1).max(p1.distance(p2)).max(p2.distance(p0));
            assert!(
                max_edge_m < 550_000.0,
                "interior edge was not subdivided: {max_edge_m} m"
            );
        }
    }
}

#[test]
fn tessellates_polar_antimeridian_and_over_hemisphere_polygons_accurately() {
    let polar = Polygon::new(Ring {
        points: vec![
            GeoPoint::new(82.0, 0.0),
            GeoPoint::new(82.0, 90.0),
            GeoPoint::new(82.0, 180.0),
            GeoPoint::new(82.0, -90.0),
        ],
    });
    let antimeridian = Polygon::new(Ring {
        points: vec![
            GeoPoint::new(50.0, 172.0),
            GeoPoint::new(50.0, -172.0),
            GeoPoint::new(60.0, -172.0),
            GeoPoint::new(60.0, 172.0),
        ],
    });
    let polar_and_seam_fc = GeoJsonFeatureCollection {
        features: vec![
            GeoJsonFeature::new(Some("Polar".to_string()), GeoJsonGeometry::Polygon(polar)),
            GeoJsonFeature::new(
                Some("Antimeridian".to_string()),
                GeoJsonGeometry::Polygon(antimeridian),
            ),
        ],
    };
    let polar_and_seam_mesh = VectorMesh::from_collection(&polar_and_seam_fc, 5.0);
    assert!(polar_and_seam_mesh.fill_triangle_count() > 10);
    assert!(polar_and_seam_mesh.line_segment_count() > 10);

    // >hemisphere RFC 7946 CCW cap: boundary at lat = -20 deg going East,
    // enclosing the Northern Hemisphere + equatorial band down to -20 deg
    // (radius 110 deg > 90 deg, covering ~67% of Earth's surface).
    let over_hemisphere = Polygon::new(Ring {
        points: vec![
            GeoPoint::new(-20.0, 0.0),
            GeoPoint::new(-20.0, 90.0),
            GeoPoint::new(-20.0, 180.0),
            GeoPoint::new(-20.0, -90.0),
        ],
    });
    let fc = GeoJsonFeatureCollection {
        features: vec![GeoJsonFeature::new(
            Some("Over-hemisphere cap".to_string()),
            GeoJsonGeometry::Polygon(over_hemisphere),
        )],
    };
    let mesh = VectorMesh::from_collection(&fc, 10.0);
    assert!(mesh.fill_triangle_count() > 50);

    // Verify triangles cover the North Pole (z > 0) and NOT the South Pole (z < -0.95 R):
    // if complement inversion happened, triangles would cluster around z = -R instead.
    let mut max_z = f64::NEG_INFINITY;
    let mut min_z = f64::INFINITY;
    for c in &mesh.clusters {
        for v in &c.fill_vertices {
            assert!(v.rel_pos.iter().all(|x| x.is_finite()));
            assert!(v.normal.iter().all(|x| x.is_finite()));
            let wz = c.origin_ecef_m.z + f64::from(v.rel_pos[2]);
            max_z = max_z.max(wz);
            min_z = min_z.min(wz);
        }
    }
    assert!(
        max_z > 5_000_000.0,
        "expected >hemisphere cap to cover Northern Hemisphere, max_z={max_z}"
    );
    assert!(
        min_z > -3_000_000.0,
        "over-hemisphere cap leaked into South Polar complement, min_z={min_z}"
    );
}

#[test]
fn per_cluster_rtc_preserves_submillimetre_precision_across_continents_and_tiny_drone_polygons() {
    // Two tiny ~5 cm x 5 cm survey markers placed 6,400 km apart (Moscow & Vladivostok).
    let d_deg = 5e-7; // ~5.5 cm
    let marker = |lat: f64, lon: f64| {
        GeoJsonFeature::new(
            None,
            GeoJsonGeometry::Polygon(Polygon::new(Ring {
                points: vec![
                    GeoPoint::new(lat, lon),
                    GeoPoint::new(lat, lon + d_deg),
                    GeoPoint::new(lat + d_deg, lon + d_deg),
                    GeoPoint::new(lat + d_deg, lon),
                ],
            })),
        )
    };
    let fc = GeoJsonFeatureCollection {
        features: vec![marker(55.75, 37.62), marker(43.115, 131.885)],
    };
    let mesh = VectorMesh::from_collection(&fc, DEFAULT_VECTOR_MAX_CHORD_DEG);
    // Must separate into 2 localized RTC clusters, preserve all 4 triangles, and
    // deduplicate shared vertices inside each cluster (4 corners vs 6 indices).
    assert_eq!(mesh.clusters.len(), 2);
    assert_eq!(mesh.fill_triangle_count(), 4);
    for c in &mesh.clusters {
        assert_eq!(c.fill_indices.len(), 6);
        assert_eq!(c.fill_vertices.len(), 4);
        for v in &c.fill_vertices {
            let offset_m = Vec3::from_array(v.rel_pos).as_dvec3().length();
            assert!(
                offset_m < 10.0,
                "expected localized RTC offset < 10 m, got {offset_m} m"
            );
        }
        // Verify reconstructed f64 ECEF stays on WGS84 within < 1 mm.
        let p0 = c.origin_ecef_m + Vec3::from_array(c.fill_vertices[0].rel_pos).as_dvec3();
        let geo = WGS84.from_ecef(p0);
        assert!(
            geo.height_m.abs() < 1e-3,
            "height drift: {} m",
            geo.height_m
        );
    }
}

#[test]
fn feature_properties_bbox_and_wkt_export_round_trip() {
    let poly = Polygon {
        exterior: Ring {
            points: vec![
                GeoPoint {
                    lat: 55.0,
                    lon: 37.0,
                },
                GeoPoint {
                    lat: 55.0,
                    lon: 38.0,
                },
                GeoPoint {
                    lat: 56.0,
                    lon: 38.0,
                },
                GeoPoint {
                    lat: 56.0,
                    lon: 37.0,
                },
            ],
        },
        holes: Vec::new(),
    };
    let feat = GeoJsonFeature::new(
        Some("AOI".to_string()),
        GeoJsonGeometry::Polygon(poly.clone()),
    )
    .with_string_prop("sensor", "S2")
    .with_f64_prop("cloud", 12.5);
    assert_eq!(feat.geometry.bbox(), Some([37.0, 55.0, 38.0, 56.0]));

    let fc = GeoJsonFeatureCollection {
        features: vec![feat],
    };
    let exported_fc = export_geojson_feature_collection(&fc);
    assert!(exported_fc.contains("\"sensor\": \"S2\""));
    assert!(exported_fc.contains("\"cloud\": 12.5"));
    assert!(exported_fc.contains("\"name\": \"AOI\""));

    let wkt = export_wkt_geometry(&GeoJsonGeometry::Polygon(poly.clone()));
    assert!(wkt.starts_with("POLYGON (("));
    assert!(wkt.contains("37.00000000 55.00000000"));
    let geojson_geom = export_geojson_geometry(&GeoJsonGeometry::Polygon(poly));
    assert!(geojson_geom.contains("\"Polygon\""));
}

#[test]
fn wkt_export_handles_all_geometry_types_empty_non_finite_and_negative_zero() {
    let nan_pt = GeoPoint {
        lat: f64::NAN,
        lon: 10.0,
    };
    let neg_zero_pt = GeoPoint {
        lat: -0.0,
        lon: -1e-10,
    };
    assert_eq!(
        export_wkt_geometry(&GeoJsonGeometry::Point(neg_zero_pt)),
        "POINT (0.00000000 0.00000000)"
    );
    assert_eq!(
        export_wkt_geometry(&GeoJsonGeometry::Point(nan_pt)),
        "POINT EMPTY"
    );
    assert_eq!(
        export_wkt_geometry(&GeoJsonGeometry::MultiPoint(vec![nan_pt])),
        "MULTIPOINT EMPTY"
    );
    assert_eq!(
        export_wkt_geometry(&GeoJsonGeometry::MultiPoint(vec![
            nan_pt,
            GeoPoint {
                lat: 1.5,
                lon: 2.25
            }
        ])),
        "MULTIPOINT ((2.25000000 1.50000000))"
    );
    assert_eq!(
        export_wkt_geometry(&GeoJsonGeometry::LineString(vec![nan_pt])),
        "LINESTRING EMPTY"
    );
    assert_eq!(
        export_wkt_geometry(&GeoJsonGeometry::MultiLineString(vec![
            vec![],
            vec![nan_pt]
        ])),
        "MULTILINESTRING EMPTY"
    );
    assert_eq!(
        export_wkt_geometry(&GeoJsonGeometry::MultiLineString(vec![
            vec![nan_pt],
            vec![
                GeoPoint { lat: 0.0, lon: 1.0 },
                GeoPoint { lat: 2.0, lon: 3.0 },
            ]
        ])),
        "MULTILINESTRING ((1.00000000 0.00000000, 3.00000000 2.00000000))"
    );

    // Polygon with empty/non-finite exterior and a non-empty hole must emit POLYGON EMPTY.
    let orphan_hole_poly = Polygon {
        exterior: Ring {
            points: vec![nan_pt],
        },
        holes: vec![Ring {
            points: vec![
                GeoPoint { lat: 0.0, lon: 0.0 },
                GeoPoint { lat: 0.0, lon: 1.0 },
                GeoPoint { lat: 1.0, lon: 1.0 },
            ],
        }],
    };
    assert_eq!(
        export_wkt_geometry(&GeoJsonGeometry::Polygon(orphan_hole_poly.clone())),
        "POLYGON EMPTY"
    );
    assert_eq!(
        export_wkt_geometry(&GeoJsonGeometry::MultiPolygon(vec![orphan_hole_poly])),
        "MULTIPOLYGON EMPTY"
    );

    // Holed polygon: CW exterior is reversed to CCW, CCW hole is reversed to CW, empty hole skipped.
    let holed = Polygon {
        exterior: Ring {
            points: vec![
                GeoPoint { lat: 0.0, lon: 0.0 },
                GeoPoint { lat: 2.0, lon: 0.0 },
                GeoPoint { lat: 2.0, lon: 2.0 },
                GeoPoint { lat: 0.0, lon: 2.0 },
            ],
        },
        holes: vec![
            Ring { points: vec![] },
            Ring {
                points: vec![
                    GeoPoint { lat: 0.5, lon: 0.5 },
                    GeoPoint { lat: 0.5, lon: 1.5 },
                    GeoPoint { lat: 1.5, lon: 1.5 },
                    GeoPoint { lat: 1.5, lon: 0.5 },
                ],
            },
        ],
    };
    let holed_wkt = export_wkt_geometry(&GeoJsonGeometry::Polygon(holed));
    assert!(holed_wkt.starts_with("POLYGON (("));
    assert!(!holed_wkt.contains("()"));
    assert_eq!(holed_wkt.matches("), (").count(), 1);
}

#[test]
fn rfc7946_feature_id_numeric_properties_id_and_collision_free_resolution() {
    let raw = r#"{
        "type": "FeatureCollection",
        "features": [
            {
                "type": "Feature",
                "id": "parcel-alpha",
                "properties": {"name": "Alpha Field"},
                "geometry": {"type": "Point", "coordinates": [39.7, 47.2]}
            },
            {
                "type": "Feature",
                "id": 1042,
                "properties": {},
                "geometry": {"type": "Point", "coordinates": [39.8, 47.2]}
            },
            {
                "type": "Feature",
                "properties": {"id": 99},
                "geometry": {"type": "Point", "coordinates": [39.9, 47.2]}
            },
            {
                "type": "Feature",
                "properties": {"name": "Unnamed"},
                "geometry": {"type": "Point", "coordinates": [40.0, 47.2]}
            },
            {
                "type": "Feature",
                "id": "parcel-alpha",
                "properties": {},
                "geometry": {"type": "Point", "coordinates": [40.1, 47.2]}
            },
            {
                "type": "Feature",
                "properties": {},
                "geometry": {"type": "Point", "coordinates": [40.2, 47.2]}
            }
        ]
    }"#;

    let col = parse_geojson(raw).expect("valid RFC 7946 FeatureCollection");
    assert_eq!(col.features.len(), 6);
    assert_eq!(col.features[0].id.as_deref(), Some("parcel-alpha"));
    assert_eq!(col.features[0].name.as_deref(), Some("Alpha Field"));
    assert_eq!(col.features[1].id.as_deref(), Some("1042"));
    assert_eq!(col.features[2].id, None);
    assert_eq!(col.features[2].property_id().as_deref(), Some("99"));
    assert_eq!(col.features[2].name.as_deref(), Some("99"));

    let resolved = resolve_feature_ids(&col.features);
    assert_eq!(
        resolved,
        vec![
            "parcel-alpha",
            "1042",
            "99",
            "Unnamed",
            "parcel-alpha#2",
            "feature_5",
        ]
    );

    // Export preserves RFC 7946 top-level `id`.
    let exported = export_geojson_feature_collection(&col);
    assert!(exported.contains("\"id\": \"parcel-alpha\""));
    assert!(exported.contains("\"id\": \"1042\""));
    let reparsed = parse_geojson(&exported).expect("reparse exported");
    assert_eq!(reparsed.features[0].id.as_deref(), Some("parcel-alpha"));
    assert_eq!(reparsed.features[1].id.as_deref(), Some("1042"));

    // Generated `#<n>` suffixes must not clobber a later feature's explicit ID.
    let poly = GeoJsonGeometry::Point(GeoPoint::new(0.0, 0.0));
    let clobber_features = vec![
        GeoJsonFeature::new(None, poly.clone()).with_id("a"),
        GeoJsonFeature::new(None, poly.clone()).with_id("a"),
        GeoJsonFeature::new(None, poly).with_id("a#2"),
    ];
    assert_eq!(
        resolve_feature_ids(&clobber_features),
        vec!["a", "a#3", "a#2"]
    );
}

#[test]
fn point_in_geo_ring_handles_antimeridian_without_antipode_false_positive() {
    let poly = GeoJsonGeometry::Polygon(Polygon {
        exterior: Ring {
            points: vec![
                GeoPoint::new(-5.0, 178.0),
                GeoPoint::new(-5.0, -178.0),
                GeoPoint::new(5.0, -178.0),
                GeoPoint::new(5.0, 178.0),
            ],
        },
        holes: Vec::new(),
    });
    assert!(poly.contains_point(GeoPoint::new(0.0, 179.0)));
    assert!(poly.contains_point(GeoPoint::new(0.0, -179.0)));
    assert!(
        !poly.contains_point(GeoPoint::new(0.0, 0.0)),
        "antipodal point at lon=0 must not falsely hit antimeridian polygon"
    );
    assert!(!poly.contains_point(GeoPoint::new(10.0, 179.0)));
}

#[test]
fn polyline_hit_test_follows_surface_great_circle_on_long_segments() {
    // 20-degree equatorial segment (~2,226 km) has ~96 km ECEF chord sag at
    // its midpoint; clicking directly on the surface arc at (0, 5) or (0, 10)
    // must hit within a tight 50 m tolerance, while off-track / antipode points miss.
    let line = GeoJsonGeometry::LineString(vec![GeoPoint::new(0.0, 0.0), GeoPoint::new(0.0, 20.0)]);
    assert!(line.hit_test(GeoPoint::new(0.0, 10.0), 50.0));
    assert!(line.hit_test(GeoPoint::new(0.0, 5.0), 50.0));
    assert!(!line.hit_test(GeoPoint::new(0.01, 10.0), 50.0));
    assert!(!line.hit_test(GeoPoint::new(0.0, -170.0), 50.0));
    assert!(!line.hit_test(GeoPoint::new(0.0, -0.01), 50.0));
}

#[test]
fn adjacent_polygons_isolate_fill_vertices_by_feature_idx_and_deduplicate_shared_border_lines() {
    // Small adjacent parcels (~1 km wide) guaranteed to fall inside a single
    // 32 km RTC cluster so vertex-dedup sees the exact shared boundary vertices.
    let raw = r#"{
        "type": "FeatureCollection",
        "features": [
            {
                "type": "Feature",
                "id": "parcel_a",
                "properties": {"zone": "A"},
                "geometry": {
                    "type": "Polygon",
                    "coordinates": [[[39.00, 47.00], [39.01, 47.00], [39.01, 47.01], [39.00, 47.01], [39.00, 47.00]]]
                }
            },
            {
                "type": "Feature",
                "id": "parcel_b",
                "properties": {"zone": "B"},
                "geometry": {
                    "type": "Polygon",
                    "coordinates": [[[39.01, 47.00], [39.02, 47.00], [39.02, 47.01], [39.01, 47.01], [39.01, 47.00]]]
                }
            }
        ]
    }"#;
    let col = parse_geojson(raw).expect("parse adjacent parcels");
    let mesh = VectorMesh::from_collection(&col, DEFAULT_VECTOR_MAX_CHORD_DEG);
    assert!(!mesh.is_truncated());
    assert_eq!(mesh.clusters.len(), 1);
    let cluster = &mesh.clusters[0];
    assert_eq!(
        cluster.fill_vertices.len(),
        cluster.vertex_feature_ids.len()
    );

    // Two quads share 2 boundary vertices at lon=39.01; feature-ID-keyed dedup
    // must keep both parcels' vertices distinct (4 + 4 = 8, never merged to 6)
    // so per-vertex colors never bleed across parcel boundaries.
    assert_eq!(cluster.fill_vertices.len(), 8);
    assert_eq!(
        cluster
            .vertex_feature_ids
            .iter()
            .filter(|&&f| f == 0)
            .count(),
        4
    );
    assert_eq!(
        cluster
            .vertex_feature_ids
            .iter()
            .filter(|&&f| f == 1)
            .count(),
        4
    );

    // Every triangle's 3 vertices must belong to the exact same feature.
    for tri in cluster.fill_indices.as_chunks::<3>().0 {
        let f0 = cluster.vertex_feature_ids[tri[0] as usize];
        let f1 = cluster.vertex_feature_ids[tri[1] as usize];
        let f2 = cluster.vertex_feature_ids[tri[2] as usize];
        assert_eq!(f0, f1);
        assert_eq!(f1, f2);
    }

    // Two squares have 4 + 4 = 8 edges, with 1 shared border at lon=39.01
    // deduplicated -> exactly 7 unique line segments.
    assert_eq!(mesh.line_segment_count(), 7);
}

#[test]
fn from_feature_table_preserves_row_feature_ids_past_null_geometries() {
    use crate::geo::crs::CrsSpec;
    use crate::geo::vector::{AttributeType, AttributeValue, ColumnSchema, FeatureTableBuilder};

    let mut builder = FeatureTableBuilder::new(
        CrsSpec::wgs84(),
        vec![ColumnSchema::new("code", AttributeType::Text)],
    )
    .expect("builder");
    let poly0 = GeoJsonGeometry::Polygon(Polygon {
        exterior: Ring {
            points: vec![
                GeoPoint::new(47.00, 39.00),
                GeoPoint::new(47.00, 39.01),
                GeoPoint::new(47.01, 39.01),
                GeoPoint::new(47.01, 39.00),
            ],
        },
        holes: Vec::new(),
    });
    let poly2 = GeoJsonGeometry::Polygon(Polygon {
        exterior: Ring {
            points: vec![
                GeoPoint::new(47.00, 39.01),
                GeoPoint::new(47.00, 39.02),
                GeoPoint::new(47.01, 39.02),
                GeoPoint::new(47.01, 39.01),
            ],
        },
        holes: Vec::new(),
    });
    builder
        .push_row(
            Some("r0".into()),
            None,
            Some(poly0),
            vec![AttributeValue::Text("A".into())],
        )
        .expect("row 0");
    builder
        .push_row(
            Some("r1_null".into()),
            None,
            None,
            vec![AttributeValue::Text("B".into())],
        )
        .expect("row 1");
    builder
        .push_row(
            Some("r2".into()),
            None,
            Some(poly2),
            vec![AttributeValue::Text("C".into())],
        )
        .expect("row 2");

    let table = builder.finish();
    let mesh = VectorMesh::from_feature_table(&table, DEFAULT_VECTOR_MAX_CHORD_DEG);
    let all_fids: Vec<u32> = mesh
        .clusters
        .iter()
        .flat_map(|c| c.vertex_feature_ids.iter().copied())
        .collect();
    assert!(all_fids.contains(&0));
    assert!(!all_fids.contains(&1));
    assert!(all_fids.contains(&2));
}

#[test]
fn short_geodesic_edge_fast_path_handles_short_long_and_antimeridian_edges() {
    use crate::geo::geodesic::is_short_geodesic_edge;

    // Typical parcel edges (< 0.5 deg) take the fast path.
    assert!(is_short_geodesic_edge(
        GeoPoint::new(47.0, 39.0),
        GeoPoint::new(47.05, 39.05),
        DEFAULT_VECTOR_MAX_CHORD_DEG,
    ));
    // Antimeridian-crossing short edge (0.2 deg span) takes the fast path.
    assert!(is_short_geodesic_edge(
        GeoPoint::new(10.0, 179.9),
        GeoPoint::new(10.0, -179.9),
        DEFAULT_VECTOR_MAX_CHORD_DEG,
    ));
    // Edges >= 0.5 deg or exceeding a finer caller chord must run full Karney.
    assert!(!is_short_geodesic_edge(
        GeoPoint::new(47.0, 39.0),
        GeoPoint::new(47.6, 39.0),
        DEFAULT_VECTOR_MAX_CHORD_DEG,
    ));
    assert!(!is_short_geodesic_edge(
        GeoPoint::new(47.0, 39.0),
        GeoPoint::new(47.2, 39.0),
        0.1,
    ));
    // Non-finite coordinates must not take the short-edge fast path.
    assert!(!is_short_geodesic_edge(
        GeoPoint::new(f64::NAN, 39.0),
        GeoPoint::new(47.0, 39.0),
        DEFAULT_VECTOR_MAX_CHORD_DEG,
    ));
}

#[test]
fn raw_primitives_sets_explicit_truncation_flags_at_safety_caps() {
    use super::mesh::RawPrimitives;
    use glam::DVec3;

    let mut raw = RawPrimitives::default();
    assert!(!raw.truncated.any());
    let pt = (DVec3::new(6_378_137.0, 0.0, 0.0), DVec3::X);
    for _ in 0..MAX_POINT_VERTICES {
        assert!(raw.push_point(pt));
    }
    assert!(!raw.truncated.point_vertices);
    assert!(!raw.push_point(pt));
    assert!(raw.truncated.point_vertices);
    assert!(raw.truncated.any());
}
